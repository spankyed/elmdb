use super::*;

// ---------------------------------------------------------------------------
// Query read helpers (consumed by `elmdb-query`)
// ---------------------------------------------------------------------------

/// Exact equality lookup returning all matching `EntityKey`s in ascending order.
pub fn lookup_eq<R: KvRead>(txn: &R, db: SubDbHandle, vals: &[&CanonicalValue]) -> Result<Vec<EntityKey>> {
    let ValueKeyClass::Indexed(payload) = encode_compound_values(vals) else {
        return Ok(Vec::new());
    };
    let prefix = main_key_prefix(&payload);
    let expected_len = prefix.len() + 8;
    let mut cur = txn.cursor(db)?;
    let mut out = Vec::new();
    let mut step = cur.seek_ge(&prefix)?;
    while let Some((k, _)) = step {
        if !k.starts_with(&prefix) {
            break;
        }
        if k.len() == expected_len {
            let ek = EntityKey::from_be_bytes(k[prefix.len()..].try_into().expect("8"));
            out.push(ek);
        }
        step = cur.next()?;
    }
    Ok(out)
}

/// Exact equality lookup returning `(EntityKey, Option<ext_id>)` pairs in ascending order (avoiding
/// primary-row lookups when `store_ext_id` is enabled on the index).
pub fn lookup_eq_with_ext_ids<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    vals: &[&CanonicalValue],
    is_covering: bool,
) -> Result<Vec<(EntityKey, Option<String>)>> {
    let ValueKeyClass::Indexed(payload) = encode_compound_values(vals) else {
        return Ok(Vec::new());
    };
    let prefix = main_key_prefix(&payload);
    let expected_len = prefix.len() + 8;
    let mut cur = txn.cursor(db)?;
    let mut out = Vec::new();
    let mut step = cur.seek_ge(&prefix)?;
    while let Some((k, v)) = step {
        if !k.starts_with(&prefix) {
            break;
        }
        if k.len() == expected_len {
            let ek = EntityKey::from_be_bytes(k[prefix.len()..].try_into().expect("8"));
            let ext_id = decode_ext_id_from_main_value(&v, is_covering)?;
            out.push((ek, ext_id));
        }
        step = cur.next()?;
    }
    Ok(out)
}

/// O(log N) exact equality count pushdown using `KvRead::count_in` (or bounded cursor fallback).
pub fn count_eq<R: KvRead>(txn: &R, db: SubDbHandle, vals: &[&CanonicalValue]) -> Result<u64> {
    let ValueKeyClass::Indexed(payload) = encode_compound_values(vals) else {
        return Ok(0);
    };
    let prefix = main_key_prefix(&payload);
    let end = next_prefix(&prefix).unwrap_or_else(|| vec![TAG_MAIN + 1]);
    count_range_headers(txn, db, &prefix, &end)
}

/// Returns the smallest byte vector strictly greater than every byte slice starting with `prefix`.
pub(super) fn next_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.pop() {
        if last < u8::MAX {
            out.push(last + 1);
            return Some(out);
        }
    }
    None
}

/// Returns whether any entry exists in `TAG_LONG` in O(1) via a single `seek_ge`.
pub fn has_long_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<bool> {
    has_aux_partition(txn, db, TAG_LONG)
}

/// Returns whether any entry exists in `TAG_WITHOUT` in O(1) via a single `seek_ge`.
pub fn has_without_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<bool> {
    has_aux_partition(txn, db, TAG_WITHOUT)
}

/// Returns whether any entry exists in `TAG_UNORDERED` in O(1) via a single `seek_ge`.
pub fn has_unordered_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<bool> {
    has_aux_partition(txn, db, TAG_UNORDERED)
}

/// Returns whether any entry exists across `TAG_WITHOUT` (0x02), `TAG_UNORDERED` (0x03), or
/// `TAG_LONG` (0x04) in a single O(log N) probe (replacing 3 separate `has_*_keys` descents).
pub fn has_any_aux_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<bool> {
    if let Some(rows) =
        txn.scan_range_bounded(db, Bound::Included(&[TAG_WITHOUT][..]), Bound::Excluded(&[TAG_LONG + 1][..]), false, 1)?
    {
        return Ok(!rows.is_empty());
    }
    let mut cur = txn.cursor(db)?;
    Ok(cur
        .seek_ge(&[TAG_WITHOUT])?
        .is_some_and(|(k, _)| matches!(k.first().copied(), Some(TAG_WITHOUT | TAG_UNORDERED | TAG_LONG))))
}

pub(super) fn has_aux_partition<R: KvRead>(txn: &R, db: SubDbHandle, tag: u8) -> Result<bool> {
    if let Some(rows) =
        txn.scan_range_bounded(db, Bound::Included(&[tag][..]), Bound::Excluded(&[tag + 1][..]), false, 1)?
    {
        return Ok(!rows.is_empty());
    }
    let mut cur = txn.cursor(db)?;
    Ok(cur.seek_ge(&[tag])?.is_some_and(|(k, _)| k.first() == Some(&tag)))
}

/// Returns all `EntityKey`s stored in the `TAG_LONG` partition (strings > 448 B / compound keys > 502 B)
/// so query executors never silently miss long-string matches.
pub fn scan_long_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<Vec<EntityKey>> {
    scan_aux_partition(txn, db, TAG_LONG)
}

/// Returns all `EntityKey`s stored in `TAG_WITHOUT` (missing/null indexed fields).
pub fn scan_without_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<Vec<EntityKey>> {
    scan_aux_partition(txn, db, TAG_WITHOUT)
}

/// Counts entries in `TAG_WITHOUT` in O(log N) via `KvRead::count_in` (with O(1)-memory cursor fallback).
pub fn count_without_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<u64> {
    if let Some(n) = txn.count_in(db, Bound::Included(&[TAG_WITHOUT][..]), Bound::Excluded(&[TAG_WITHOUT + 1][..]))? {
        return Ok(n);
    }
    let mut cur = txn.cursor(db)?;
    let mut count = 0u64;
    let mut step = cur.seek_ge(&[TAG_WITHOUT])?;
    while let Some((k, _)) = step {
        if k.first() != Some(&TAG_WITHOUT) {
            break;
        }
        if k.len() != 9 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt aux partition key length"));
        }
        count += 1;
        step = cur.next()?;
    }
    Ok(count)
}

/// Returns all `EntityKey`s stored in `TAG_UNORDERED`.
pub fn scan_unordered_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<Vec<EntityKey>> {
    scan_aux_partition(txn, db, TAG_UNORDERED)
}

pub(super) fn scan_aux_partition<R: KvRead>(txn: &R, db: SubDbHandle, tag: u8) -> Result<Vec<EntityKey>> {
    let mut cur = txn.cursor(db)?;
    let mut out = Vec::new();
    let mut step = cur.seek_ge(&[tag])?;
    while let Some((k, _)) = step {
        if k.first() != Some(&tag) {
            break;
        }
        if k.len() != 9 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt aux partition key length"));
        }
        out.push(EntityKey::from_be_bytes(k[1..9].try_into().expect("8")));
        step = cur.next()?;
    }
    Ok(out)
}

/// Range scan over `TAG_MAIN` returning matching `EntityKey`s in index order (ascending or descending).
///
/// - Handles both full-arity bounds and compound prefix bounds via self-delimiting `next_prefix`.
/// - When one bound is open (`None`) and the other is `Some`, clamps the open side to the provided
///   bound's first-field type tag (`PART_*`) so `Any` fields never bleed across distinct scalar types.
pub fn scan_range<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    low: Option<(&[&CanonicalValue], bool)>,
    high: Option<(&[&CanonicalValue], bool)>,
    reverse: bool,
    limit: Option<usize>,
) -> Result<Vec<EntityKey>> {
    let mut out = Vec::new();
    scan_range_inner(txn, db, low, high, reverse, limit, |ek, _v| {
        out.push(ek);
        Ok(())
    })?;
    Ok(out)
}

/// Range scan over `TAG_MAIN` returning `(EntityKey, Option<ext_id>)` pairs in index order.
pub fn scan_range_with_ext_ids<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    low: Option<(&[&CanonicalValue], bool)>,
    high: Option<(&[&CanonicalValue], bool)>,
    reverse: bool,
    limit: Option<usize>,
    is_covering: bool,
) -> Result<Vec<(EntityKey, Option<String>)>> {
    let mut out = Vec::new();
    scan_range_inner(txn, db, low, high, reverse, limit, |ek, v| {
        let ext_id = decode_ext_id_from_main_value(v, is_covering)?;
        out.push((ek, ext_id));
        Ok(())
    })?;
    Ok(out)
}

pub(super) fn scan_range_inner<R: KvRead, F>(
    txn: &R,
    db: SubDbHandle,
    low: Option<(&[&CanonicalValue], bool)>,
    high: Option<(&[&CanonicalValue], bool)>,
    reverse: bool,
    limit: Option<usize>,
    mut on_entry: F,
) -> Result<()>
where
    F: FnMut(EntityKey, &[u8]) -> Result<()>,
{
    let cap = limit.unwrap_or(usize::MAX);
    if cap == 0 {
        return Ok(());
    }
    let low_enc = match low {
        Some((vals, inc)) => match encode_compound_values(vals) {
            ValueKeyClass::Indexed(p) => Some((main_key_prefix(&p), inc)),
            _ => return Ok(()),
        },
        None => None,
    };
    let high_enc = match high {
        Some((vals, inc)) => match encode_compound_values(vals) {
            ValueKeyClass::Indexed(p) => Some((main_key_prefix(&p), inc)),
            _ => return Ok(()),
        },
        None => None,
    };

    // Convert (key, inclusive) into half-open `[start_inc, end_exc)` byte boundaries so compound
    // prefixes work identically to exact-arity bounds, and clamp open sides to the same first-field type tag!
    let start_inc: Vec<u8> = match (&low_enc, &high_enc) {
        (Some((lb, true)), _) => lb.clone(),
        (Some((lb, false)), _) => match next_prefix(lb) {
            Some(np) => np,
            None => return Ok(()),
        },
        (None, Some((hb, _))) if hb.len() >= 2 => vec![TAG_MAIN, hb[1]],
        (None, _) => vec![TAG_MAIN],
    };

    let end_exc: Vec<u8> = match (&high_enc, &low_enc) {
        (Some((hb, true)), _) => match next_prefix(hb) {
            Some(np) => np,
            None => vec![TAG_MAIN + 1],
        },
        (Some((hb, false)), _) => hb.clone(),
        (None, Some((lb, _))) if lb.len() >= 2 => {
            if lb[1] < u8::MAX {
                vec![TAG_MAIN, lb[1] + 1]
            } else {
                vec![TAG_MAIN + 1]
            }
        }
        (None, _) => vec![TAG_MAIN + 1],
    };

    if start_inc >= end_exc {
        return Ok(());
    }

    let mut count = 0usize;
    let mut cur = txn.cursor(db)?;
    let mut step = if !reverse {
        cur.seek_ge(&start_inc)?
    } else {
        match cur.seek_ge(&end_exc)? {
            Some(_) => cur.prev()?,
            None => cur.last()?,
        }
    };

    while let Some((k, v)) = step {
        if k.as_ref() < start_inc.as_slice() || k.as_ref() >= end_exc.as_slice() {
            break;
        }
        let (_, ek) = decode_main_entry_key(&k)?;
        on_entry(ek, &v)?;
        count += 1;
        if count >= cap {
            break;
        }
        step = if reverse { cur.prev()? } else { cur.next()? };
    }
    Ok(())
}

/// Scans entities whose first indexed string field starts with `prefix`.
pub fn scan_prefix_string<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    prefix: &str,
    limit: Option<usize>,
) -> Result<Vec<EntityKey>> {
    let mut out = Vec::new();
    scan_prefix_string_inner(txn, db, prefix, limit, |ek, _v| {
        out.push(ek);
        Ok(())
    })?;
    Ok(out)
}

/// Scans entities whose first indexed string field starts with `prefix`, returning `(EntityKey, Option<ext_id>)`.
pub fn scan_prefix_string_with_ext_ids<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    prefix: &str,
    limit: Option<usize>,
    is_covering: bool,
) -> Result<Vec<(EntityKey, Option<String>)>> {
    let mut out = Vec::new();
    scan_prefix_string_inner(txn, db, prefix, limit, |ek, v| {
        let ext_id = decode_ext_id_from_main_value(v, is_covering)?;
        out.push((ek, ext_id));
        Ok(())
    })?;
    Ok(out)
}

pub(super) fn scan_prefix_string_inner<R: KvRead, F>(
    txn: &R,
    db: SubDbHandle,
    prefix: &str,
    limit: Option<usize>,
    mut on_entry: F,
) -> Result<()>
where
    F: FnMut(EntityKey, &[u8]) -> Result<()>,
{
    if prefix.len() > MAX_INDEXED_STRING {
        return Ok(());
    }
    let cap = limit.unwrap_or(usize::MAX);
    if cap == 0 {
        return Ok(());
    }
    let mut key_prefix = Vec::with_capacity(2 + prefix.len());
    key_prefix.push(TAG_MAIN);
    key_prefix.push(PART_STRING);
    for &b in prefix.as_bytes() {
        if b == 0x00 {
            key_prefix.push(0x00);
            key_prefix.push(0xFF);
        } else {
            key_prefix.push(b);
        }
        // Respect the 511-byte key ceiling (1B TAG_MAIN + 502B payload ceiling = 503B).
        if key_prefix.len() > 503 {
            return Ok(());
        }
    }

    let mut count = 0usize;
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(&key_prefix)?;
    while let Some((k, v)) = step {
        if !k.starts_with(&key_prefix) {
            break;
        }
        let (_, ek) = decode_main_entry_key(&k)?;
        on_entry(ek, &v)?;
        count += 1;
        if count >= cap {
            break;
        }
        step = cur.next()?;
    }
    Ok(())
}

/// Trailing range or string-prefix constraint on column `m` immediately following an equality
/// prefix `eq_prefix[0..m]` in a compound `Value` index.
#[derive(Debug, Clone, Copy)]
pub enum TrailingBound<'a> {
    None,
    Range { low: Option<(&'a CanonicalValue, bool)>, high: Option<(&'a CanonicalValue, bool)> },
    StartsWith(&'a str),
}

/// Result of computing compound `TAG_MAIN` byte boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompoundBounds {
    /// Non-empty half-open `[start_inc, end_exc)` byte range over `TAG_MAIN`.
    Range(Vec<u8>, Vec<u8>),
    /// Bounds are valid but provably match zero `TAG_MAIN` keys (e.g. `low > high`).
    Empty,
    /// At least one bound cannot be represented in `TAG_MAIN` (null, unordered, or > 503 B).
    Unindexable,
}

/// Computes exact half-open `[start_inc, end_exc)` byte boundaries over `TAG_MAIN` for a compound
/// prefix `eq_prefix[0..m]` plus an optional [`TrailingBound`] on column `m`.
pub fn compute_compound_bounds(eq_prefix: &[&CanonicalValue], trailing: TrailingBound<'_>) -> CompoundBounds {
    let mut prefix = Vec::with_capacity(1 + eq_prefix.len() * 16);
    prefix.push(TAG_MAIN);
    for v in eq_prefix {
        match encode_value_part(v, &mut prefix) {
            ValuePartStatus::Ok => {}
            _ => return CompoundBounds::Unindexable,
        }
        if prefix.len() > MAX_VALUE_INDEX_KEY_BYTES {
            return CompoundBounds::Unindexable;
        }
    }

    let (start_inc, end_exc) = match trailing {
        TrailingBound::None => {
            if eq_prefix.is_empty() {
                (vec![TAG_MAIN], vec![TAG_MAIN + 1])
            } else {
                let end = next_prefix(&prefix).unwrap_or_else(|| vec![TAG_MAIN + 1]);
                (prefix, end)
            }
        }
        TrailingBound::Range { low, high } => {
            let low_part = match low {
                Some((v, inc)) => {
                    let mut buf = Vec::with_capacity(16);
                    if encode_value_part(v, &mut buf) != ValuePartStatus::Ok
                        || prefix.len() + buf.len() > MAX_VALUE_INDEX_KEY_BYTES
                    {
                        return CompoundBounds::Unindexable;
                    }
                    Some((buf, inc))
                }
                None => None,
            };
            let high_part = match high {
                Some((v, inc)) => {
                    let mut buf = Vec::with_capacity(16);
                    if encode_value_part(v, &mut buf) != ValuePartStatus::Ok
                        || prefix.len() + buf.len() > MAX_VALUE_INDEX_KEY_BYTES
                    {
                        return CompoundBounds::Unindexable;
                    }
                    Some((buf, inc))
                }
                None => None,
            };
            if let (Some((lp, _)), Some((hp, _))) = (&low_part, &high_part)
                && lp[0] != hp[0]
            {
                // Cross-type bounds (distinct `PART_*` scalar tags) can never satisfy both bounds!
                return CompoundBounds::Empty;
            }
            let start = match (&low_part, &high_part) {
                (Some((lp, true)), _) => {
                    let mut k = prefix.clone();
                    k.extend_from_slice(lp);
                    k
                }
                (Some((lp, false)), _) => {
                    let mut k = prefix.clone();
                    k.extend_from_slice(lp);
                    match next_prefix(&k) {
                        Some(np) => np,
                        None => return CompoundBounds::Empty,
                    }
                }
                (None, Some((hp, _))) => {
                    // Clamp open lower bound to the same `PART_*` tag as `high` within `prefix`!
                    let mut k = prefix.clone();
                    k.push(hp[0]);
                    k
                }
                (None, None) => prefix.clone(),
            };
            let end = match (&high_part, &low_part) {
                (Some((hp, true)), _) => {
                    let mut k = prefix.clone();
                    k.extend_from_slice(hp);
                    next_prefix(&k).unwrap_or_else(|| vec![TAG_MAIN + 1])
                }
                (Some((hp, false)), _) => {
                    let mut k = prefix.clone();
                    k.extend_from_slice(hp);
                    k
                }
                (None, Some((lp, _))) => {
                    // Clamp open upper bound to the same `PART_*` tag as `low` within `prefix`!
                    let mut k = prefix.clone();
                    k.push(lp[0]);
                    next_prefix(&k).unwrap_or_else(|| vec![TAG_MAIN + 1])
                }
                (None, None) => next_prefix(&prefix).unwrap_or_else(|| vec![TAG_MAIN + 1]),
            };
            (start, end)
        }
        TrailingBound::StartsWith(s) => {
            if s.len() > MAX_INDEXED_STRING {
                return CompoundBounds::Empty;
            }
            let mut start = prefix;
            start.push(PART_STRING);
            for &b in s.as_bytes() {
                if b == 0x00 {
                    start.push(0x00);
                    start.push(0xFF);
                } else {
                    start.push(b);
                }
                if start.len() > MAX_VALUE_INDEX_KEY_BYTES {
                    return CompoundBounds::Empty;
                }
            }
            let end = next_prefix(&start).unwrap_or_else(|| vec![TAG_MAIN + 1]);
            (start, end)
        }
    };

    if start_inc >= end_exc {
        return CompoundBounds::Empty;
    }
    CompoundBounds::Range(start_inc, end_exc)
}

/// Resumable, pull-based forward/reverse cursor over a `TAG_MAIN` byte range `[start_inc, end_exc)`.
///
/// Streams 1-entry-per-entity `(EntityKey, payload, ext_id)` items directly from `TAG_MAIN` in
/// bounded batches, supporting O(log N) `rank`/`select` offset jumps on counted B-trees.
#[derive(Debug, Clone)]
pub struct ValueIndexChunkCursor {
    pub(super) start_inc: Vec<u8>,
    pub(super) end_exc: Vec<u8>,
    /// Optional exact initial seek key set by `skip_offset` (`<= 511 B` even in reverse mode).
    pub(super) start_override: Option<Vec<u8>>,
    pub(super) reverse: bool,
    pub(super) started: bool,
    pub(super) has_yielded: bool,
    pub(super) done: bool,
    pub(super) last_key: Vec<u8>,
}

impl ValueIndexChunkCursor {
    pub fn new(start_inc: Vec<u8>, end_exc: Vec<u8>, reverse: bool) -> Self {
        let done = start_inc >= end_exc;
        Self {
            start_inc,
            end_exc,
            start_override: None,
            reverse,
            started: false,
            has_yielded: false,
            done,
            last_key: Vec::new(),
        }
    }

    /// Creates a cursor over the full `TAG_MAIN` partition strictly after `(enc_val, after_key)`
    /// in ascending (`reverse = false`) or descending (`reverse = true`) order.
    pub fn new_after_value(enc_val: &[u8], after_key: EntityKey, reverse: bool) -> Self {
        let (start_inc, end_exc) = if !reverse {
            let start = match after_key.0.checked_add(1) {
                Some(next_ek) => main_entity_key(enc_val, EntityKey(next_ek)),
                None => match next_prefix(&main_key_prefix(enc_val)) {
                    Some(np) => np,
                    None => vec![TAG_MAIN + 1],
                },
            };
            (start, vec![TAG_MAIN + 1])
        } else {
            let end = main_entity_key(enc_val, after_key);
            (vec![TAG_MAIN], end)
        };
        Self::new(start_inc, end_exc, reverse)
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Returns `(EntityKey, encoded_payload)` for the most recently yielded `TAG_MAIN` entry, if any.
    pub fn last_entry(&self) -> Option<(EntityKey, &[u8])> {
        if !self.has_yielded || self.last_key.len() < 10 || self.last_key[0] != TAG_MAIN {
            return None;
        }
        let split = self.last_key.len() - 8;
        let ek = EntityKey::from_be_bytes(self.last_key[split..].try_into().ok()?);
        Some((ek, &self.last_key[1..split]))
    }

    /// Advances the cursor's starting position by `offset` matching entries in O(log N) using
    /// `KvRead::rank` + `KvRead::select` when supported by the backend (with cursor-skip fallback).
    pub fn skip_offset<R: KvRead>(&mut self, txn: &R, db: SubDbHandle, offset: u64) -> Result<()> {
        if self.done || offset == 0 {
            return Ok(());
        }
        debug_assert!(!self.started, "skip_offset must be called before pulling entries");
        if let (Some(base_rank), Some(end_rank)) = (txn.rank(db, &self.start_inc)?, txn.rank(db, &self.end_exc)?) {
            let total = end_rank.saturating_sub(base_rank);
            if offset >= total {
                self.done = true;
                return Ok(());
            }
            let target_rank = if !self.reverse { base_rank + offset } else { end_rank - 1 - offset };
            let Some(Some((k, _))) = txn.select(db, target_rank)? else {
                self.done = true;
                return Ok(());
            };
            let k_owned = k.into_owned();
            if k_owned.as_slice() < self.start_inc.as_slice() || k_owned.as_slice() >= self.end_exc.as_slice() {
                self.done = true;
                return Ok(());
            }
            // Store the exact selected key (<= 511 B) rather than extending `end_exc` with `0x00`
            // so initial `seek_ge` never exceeds LMDB/SimKvStore's 511-byte key ceiling.
            self.start_override = Some(k_owned);
            return Ok(());
        }

        // Fallback for backends without counted B-trees (e.g. SimKvStore / LMDB): skip via cursor.
        let mut remaining = offset;
        let mut sink = Vec::with_capacity(256);
        while !self.done && remaining > 0 {
            sink.clear();
            let want = remaining.min(256) as usize;
            let got = self.next_keys(txn, db, want, &mut sink)?;
            if got == 0 {
                break;
            }
            remaining -= got as u64;
        }
        // Skipped entries were never yielded to the caller; keep `last_entry() == None` until a
        // post-offset entry is pulled (matching the `rank`/`select` fast path identically).
        self.has_yielded = false;
        Ok(())
    }

    pub(super) fn pull_entries<R: KvRead, F>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        mut on_entry: F,
    ) -> Result<usize>
    where
        F: FnMut(EntityKey, &[u8], &[u8]) -> Result<()>,
    {
        if self.done || demand == 0 {
            return Ok(0);
        }
        // Single-call bounded range scan fast path (Hardwood: 1 `Snap::scan`, 0 prefetch overshoot).
        let (start_b, end_b) = if !self.started {
            if let Some(ref start_k) = self.start_override {
                if !self.reverse {
                    (Bound::Included(start_k.as_slice()), Bound::Excluded(self.end_exc.as_slice()))
                } else {
                    (Bound::Included(self.start_inc.as_slice()), Bound::Included(start_k.as_slice()))
                }
            } else {
                (Bound::Included(self.start_inc.as_slice()), Bound::Excluded(self.end_exc.as_slice()))
            }
        } else if !self.reverse {
            (Bound::Excluded(self.last_key.as_slice()), Bound::Excluded(self.end_exc.as_slice()))
        } else {
            if self.last_key.as_slice() <= self.start_inc.as_slice() {
                self.done = true;
                return Ok(0);
            }
            (Bound::Included(self.start_inc.as_slice()), Bound::Excluded(self.last_key.as_slice()))
        };
        if let Some(rows) = txn.scan_range_bounded(db, start_b, end_b, self.reverse, demand)? {
            self.started = true;
            let count = rows.len();
            for (k, v) in rows {
                let (payload, ek) = decode_main_entry_key(&k)?;
                on_entry(ek, payload, &v)?;
                self.last_key = k;
                self.has_yielded = true;
            }
            if count < demand {
                self.done = true;
            }
            return Ok(count);
        }

        let mut cur = txn.cursor(db)?;
        let mut step = if !self.started {
            self.started = true;
            if let Some(ref start_k) = self.start_override {
                cur.seek_ge(start_k)?
            } else if !self.reverse {
                cur.seek_ge(&self.start_inc)?
            } else {
                match cur.seek_ge(&self.end_exc)? {
                    Some(_) => cur.prev()?,
                    None => cur.last()?,
                }
            }
        } else if !self.reverse {
            match cur.seek_ge(&self.last_key)? {
                Some((k, _)) if k.as_ref() == self.last_key.as_slice() => cur.next()?,
                other => other,
            }
        } else {
            match cur.seek_ge(&self.last_key)? {
                Some(_) => cur.prev()?,
                None => cur.last()?,
            }
        };

        let mut count = 0usize;
        while let Some((k, v)) = step {
            if k.as_ref() < self.start_inc.as_slice() || k.as_ref() >= self.end_exc.as_slice() {
                self.done = true;
                return Ok(count);
            }
            let (payload, ek) = decode_main_entry_key(&k)?;
            on_entry(ek, payload, &v)?;
            self.last_key.clear();
            self.last_key.extend_from_slice(&k);
            self.has_yielded = true;
            count += 1;
            if count >= demand {
                return Ok(count);
            }
            step = if self.reverse { cur.prev()? } else { cur.next()? };
        }
        self.done = true;
        Ok(count)
    }

    /// Pulls up to `demand` matching `EntityKey`s into `out`, returning the number of keys pushed.
    pub fn next_keys<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        out: &mut Vec<EntityKey>,
    ) -> Result<usize> {
        self.pull_entries(txn, db, demand, |ek, _payload, _v| {
            out.push(ek);
            Ok(())
        })
    }

    /// Pulls up to `demand` matching `(EntityKey, Option<ext_id>)` pairs into `out`.
    pub fn next_keys_with_ext_ids<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        is_covering: bool,
        out: &mut Vec<(EntityKey, Option<String>)>,
    ) -> Result<usize> {
        self.pull_entries(txn, db, demand, |ek, _payload, v| {
            let ext_id = decode_ext_id_from_main_value(v, is_covering)?;
            out.push((ek, ext_id));
            Ok(())
        })
    }

    /// Pulls up to `demand` matching `(EntityKey, payload_bytes)` pairs for covering-index scans.
    pub fn next_covered<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        out: &mut Vec<(EntityKey, Vec<u8>)>,
    ) -> Result<usize> {
        self.pull_entries(txn, db, demand, |ek, payload, _v| {
            out.push((ek, payload.to_vec()));
            Ok(())
        })
    }

    /// Pulls up to `demand` matching `(EntityKey, key_payload_bytes, raw_value_bytes)` tuples for
    /// zero-entity-get covering-index scans (supporting both plain `ext_id` and covering `INCLUDE` values).
    pub fn next_covered_raw<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        out: &mut Vec<(EntityKey, Vec<u8>, Vec<u8>)>,
    ) -> Result<usize> {
        self.pull_entries(txn, db, demand, |ek, payload, v| {
            out.push((ek, payload.to_vec(), v.to_vec()));
            Ok(())
        })
    }

    /// Pulls up to `demand` matching `(EntityKey, payload_bytes, Option<ext_id>)` tuples for
    /// zero-entity-get covering-index scans.
    pub fn next_covered_with_ext_ids<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        is_covering: bool,
        out: &mut Vec<(EntityKey, Vec<u8>, Option<String>)>,
    ) -> Result<usize> {
        self.pull_entries(txn, db, demand, |ek, payload, v| {
            let ext_id = decode_ext_id_from_main_value(v, is_covering)?;
            out.push((ek, payload.to_vec(), ext_id));
            Ok(())
        })
    }
}

/// Counts total matching entities across `[start_inc, end_exc)` in `TAG_MAIN` in O(log N) via
/// `KvRead::count_in` (with cursor fallback on uncounted backends).
pub fn count_range_headers<R: KvRead>(txn: &R, db: SubDbHandle, start_inc: &[u8], end_exc: &[u8]) -> Result<u64> {
    if start_inc >= end_exc {
        return Ok(0);
    }
    if let Some(n) = txn.count_in(db, Bound::Included(start_inc), Bound::Excluded(end_exc))? {
        return Ok(n);
    }
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(start_inc)?;
    let mut total = 0u64;
    while let Some((k, _)) = step {
        if k.as_ref() >= end_exc {
            break;
        }
        let _ = decode_main_entry_key(&k)?;
        total = total.saturating_add(1);
        step = cur.next()?;
    }
    Ok(total)
}

/// Visits every distinct `(payload, count)` group in `[start_inc, end_exc)` over `TAG_MAIN` —
/// ideal for zero-entity covering `Sum`, `MinMax`, and `GroupBy(counts_only)`!
pub fn for_each_range_header<R: KvRead, F>(
    txn: &R,
    db: SubDbHandle,
    start_inc: &[u8],
    end_exc: &[u8],
    mut f: F,
) -> Result<()>
where
    F: FnMut(&[u8], u64) -> Result<()>,
{
    if start_inc >= end_exc {
        return Ok(());
    }
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(start_inc)?;
    let mut cur_payload: Vec<u8> = Vec::new();
    let mut cur_count: u64 = 0;
    while let Some((k, _)) = step {
        if k.as_ref() >= end_exc {
            break;
        }
        let (payload, _) = decode_main_entry_key(&k)?;
        if cur_count > 0 && payload == cur_payload.as_slice() {
            cur_count = cur_count.saturating_add(1);
        } else {
            if cur_count > 0 {
                f(&cur_payload, cur_count)?;
            }
            cur_payload.clear();
            cur_payload.extend_from_slice(payload);
            cur_count = 1;
        }
        step = cur.next()?;
    }
    if cur_count > 0 {
        f(&cur_payload, cur_count)?;
    }
    Ok(())
}

/// Bounded O(log N) / O(1) cardinality probe over `[start_inc, end_exc)`.
///
/// Uses exact `KvRead::count_in` when supported by the backend (`exact == true`), or samples up
/// to `max_probe_keys` entries on uncounted backends.
pub fn probe_range_cardinality<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    start_inc: &[u8],
    end_exc: &[u8],
    max_probe_keys: usize,
) -> Result<(u64, bool)> {
    if start_inc >= end_exc || max_probe_keys == 0 {
        return Ok((0, start_inc >= end_exc));
    }
    if let Some(n) = txn.count_in(db, Bound::Included(start_inc), Bound::Excluded(end_exc))? {
        return Ok((n, true));
    }
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(start_inc)?;
    let mut total = 0u64;
    while let Some((k, _)) = step {
        if k.as_ref() >= end_exc {
            return Ok((total, true));
        }
        if total as usize >= max_probe_keys {
            return Ok((total, false));
        }
        let _ = decode_main_entry_key(&k)?;
        total = total.saturating_add(1);
        step = cur.next()?;
    }
    Ok((total, true))
}

/// Control decision returned by a caller's DFA/automaton during [`scan_string_keys_guided`].
#[derive(Debug, Clone, PartialEq)]
pub enum GuidedAction {
    Accept(f64),
    Skip,
    SeekTo(Vec<u8>),
    Stop,
}

/// DFA-guided sorted B+Tree scan over the `PART_STRING` partition of a single-field `Value` index.
///
/// The caller's `decide(&str)` callback can accept a key, skip it, stop scanning, or jump the
/// cursor directly to the next lexicographically viable UTF-8 key via `GuidedAction::SeekTo`.
/// Strictly enforces forward cursor progress so no callback can ever cause an infinite loop.
pub fn scan_string_keys_guided<R: KvRead, F>(txn: &R, db: SubDbHandle, mut decide: F) -> Result<Vec<(EntityKey, f64)>>
where
    F: FnMut(&str) -> Result<GuidedAction>,
{
    let mut out: Vec<(EntityKey, f64)> = Vec::new();
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(&[TAG_MAIN, PART_STRING])?;
    let mut last_payload: Vec<u8> = Vec::new();
    let mut last_accept: Option<f64> = None;
    let mut last_skip = false;
    while let Some((k, _)) = step {
        if k.len() < 2 || k[0] != TAG_MAIN || k[1] != PART_STRING {
            break;
        }
        let (payload, ek) = decode_main_entry_key(&k)?;
        if !last_payload.is_empty() && payload == last_payload.as_slice() {
            if let Some(score) = last_accept {
                out.push((ek, score));
                step = cur.next()?;
                continue;
            }
            if last_skip {
                step = cur.next()?;
                continue;
            }
        }
        let (raw_str, _) = decode_order_preserving_bytes(&payload[1..])?;
        let s = String::from_utf8(raw_str)
            .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in string value index key"))?;
        last_payload.clear();
        last_payload.extend_from_slice(payload);
        last_accept = None;
        last_skip = false;
        match decide(&s)? {
            GuidedAction::Accept(score) => {
                last_accept = Some(score);
                out.push((ek, score));
                step = cur.next()?;
            }
            GuidedAction::Skip => {
                last_skip = true;
                step = cur.next()?;
            }
            GuidedAction::SeekTo(target_bytes) => {
                let mut seek_key = Vec::with_capacity(2 + target_bytes.len());
                seek_key.push(TAG_MAIN);
                seek_key.push(PART_STRING);
                for &b in &target_bytes {
                    if b == 0x00 {
                        seek_key.push(0x00);
                        seek_key.push(0xFF);
                    } else {
                        seek_key.push(b);
                    }
                    if seek_key.len() >= MAX_VALUE_INDEX_KEY_BYTES {
                        break;
                    }
                }
                if seek_key.as_slice() > k.as_ref() {
                    step = cur.seek_ge(&seek_key)?;
                } else {
                    last_skip = true;
                    step = cur.next()?;
                }
            }
            GuidedAction::Stop => break,
        }
    }
    Ok(out)
}
