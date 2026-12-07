//! Same-commit `TREE_FEED` delta encoding, bounded `changedSince`, and two-part pruning
//! (`api-decisions.md` §14).
//!
//! - Feed keys are `seq_to_be_bytes(seq) || entity_id_utf8`, giving strict `(Seq, entity_id)` order.
//! - Inside a lazy `transact()` catch-up unit, `changed_since_*` strictly bounds its scan at
//!   `<= BE(upper_seq)` so it never tracks the tail gap past the unit's snapshot `S`.
//! - Never calls `Db::changes()` inside `Db::write` (uses `meta["feed_deleted_through"]` plus the
//!   store's cached `known_trimmed_through` watermark).

use std::collections::{BTreeMap, HashSet};
use std::ops::Bound;

use hardwood::{Seq, Snap, Tx};

use crate::error::HardwoodError;
use crate::layout::{
    META_FEED_DELETED_THROUGH, TREE_FEED, TREE_META, seq_from_be_bytes, seq_to_be_bytes, seq_to_u64, u64_to_seq,
};
use crate::store::HardwoodStore;

const FLAG_DESTROYED: u8 = 0x01;
const FLAG_CHANGED: u8 = 0x02;
const FEED_SCAN_CHUNK: usize = 64;

/// A single entity delta recorded in `TREE_FEED` in the same commit as the mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedDeltaEntry {
    /// External entity ID (`ext_id`).
    pub entity_id: String,
    /// Entity type name (e.g. `"Collection"`, `"Note"`).
    pub type_name: String,
    /// `true` if the entity was destroyed in this commit; `false` for create/update/trash/restore/link.
    pub destroyed: bool,
}

/// Cursor position within `TREE_FEED` (`api-decisions.md` §14 `ChangedPosition`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedPosition {
    /// Commit sequence number (`Seq::NONE` = start of history).
    pub sequence: Seq,
    /// Optional in-commit entity ID continuation key when a single commit spans pages.
    pub key: Option<String>,
}

impl ChangedPosition {
    #[must_use]
    pub const fn at(sequence: Seq) -> Self {
        Self { sequence, key: None }
    }
}

/// Page returned by `changed_since` (`api-decisions.md` §14 `ChangedEntities`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedEntities {
    /// Non-destroyed mutated entity IDs in `(Seq, entity_id)` order.
    pub ids: Vec<String>,
    /// Commit `Seq` corresponding 1-to-1 with `ids`.
    pub sequences: Vec<Seq>,
    /// Destroyed entity IDs in `(Seq, entity_id)` order.
    pub destroyed: Vec<String>,
    /// `true` when no further matching changes exist up to the snapshot boundary.
    pub done: bool,
    /// Position to pass to the next `changed_since` call.
    pub next: ChangedPosition,
    /// `false` if history at/after `position` was pruned or fell behind `hardwood`'s journal.
    pub complete: bool,
}

/// Encodes a `TREE_FEED` key: `BE(seq)[8] || entity_id_utf8`.
#[must_use]
pub fn encode_feed_key(seq: Seq, entity_id: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(8 + entity_id.len());
    key.extend_from_slice(&seq_to_be_bytes(seq));
    key.extend_from_slice(entity_id.as_bytes());
    key
}

/// Decodes a `TREE_FEED` key into `(Seq, entity_id)`.
pub fn decode_feed_key(raw: &[u8]) -> Result<(Seq, String), HardwoodError> {
    if raw.len() < 8 {
        return Err(HardwoodError::Corrupted(format!("feed key too short ({} bytes, expected >= 8)", raw.len())));
    }
    let seq_bytes: [u8; 8] = raw[..8].try_into().expect("checked len >= 8");
    let entity_id = std::str::from_utf8(&raw[8..])
        .map_err(|e| HardwoodError::Corrupted(format!("invalid UTF-8 entity_id in feed key: {e}")))?
        .to_owned();
    Ok((seq_from_be_bytes(seq_bytes), entity_id))
}

/// Encodes a `TREE_FEED` value: `flags(1) || type_len(2 LE) || type_name_utf8`.
pub fn encode_feed_value(destroyed: bool, type_name: &str) -> Result<Vec<u8>, HardwoodError> {
    let type_len = u16::try_from(type_name.len()).map_err(|_| {
        HardwoodError::InvalidArgument(format!("feed type_name length {} exceeds u16::MAX", type_name.len()))
    })?;
    let mut val = Vec::with_capacity(3 + type_name.len());
    val.push(if destroyed { FLAG_DESTROYED } else { FLAG_CHANGED });
    val.extend_from_slice(&type_len.to_le_bytes());
    val.extend_from_slice(type_name.as_bytes());
    Ok(val)
}

/// Decodes a `TREE_FEED` value into `(destroyed, type_name)`.
pub fn decode_feed_value(raw: &[u8]) -> Result<(bool, String), HardwoodError> {
    if raw.len() < 3 {
        return Err(HardwoodError::Corrupted(format!("feed value too short ({} bytes)", raw.len())));
    }
    let flags = raw[0];
    let type_len = u16::from_le_bytes([raw[1], raw[2]]) as usize;
    if raw.len() != 3 + type_len {
        return Err(HardwoodError::Corrupted(format!(
            "feed value length mismatch (expected {}, got {})",
            3 + type_len,
            raw.len()
        )));
    }
    let type_name = std::str::from_utf8(&raw[3..])
        .map_err(|e| HardwoodError::Corrupted(format!("invalid UTF-8 type_name in feed value: {e}")))?
        .to_owned();
    Ok(((flags & FLAG_DESTROYED) != 0, type_name))
}

/// Records same-commit entity deltas into `TREE_FEED` keyed by `(BE(commit_seq), entity_id)`.
///
/// Deduplicates multiple mutations to the same `entity_id` within one commit (`destroyed` wins if
/// the entity is destroyed in the same commit).
pub fn write_feed_entries_tx(
    tx: &mut Tx<'_>,
    commit_seq: Seq,
    entries: &[FeedDeltaEntry],
) -> Result<usize, HardwoodError> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut dedup: BTreeMap<&str, (&str, bool)> = BTreeMap::new();
    for entry in entries {
        dedup
            .entry(entry.entity_id.as_str())
            .and_modify(|(t, d)| {
                *t = entry.type_name.as_str();
                *d = *d || entry.destroyed;
            })
            .or_insert((entry.type_name.as_str(), entry.destroyed));
    }
    let count = dedup.len();
    for (entity_id, (type_name, destroyed)) in dedup {
        let k = encode_feed_key(commit_seq, entity_id);
        let v = encode_feed_value(destroyed, type_name)?;
        tx.put(TREE_FEED, &k, &v)?;
    }
    Ok(count)
}

/// Reads `meta["feed_deleted_through"]` from a `Snap` (`Seq::NONE` when absent).
pub fn read_feed_deleted_through_snap(snap: &mut Snap<'_>) -> Result<Seq, HardwoodError> {
    match snap.get(TREE_META, META_FEED_DELETED_THROUGH)? {
        Some(bytes) => decode_seq_meta(&bytes, "feed_deleted_through"),
        None => Ok(Seq::NONE),
    }
}

/// Reads `meta["feed_deleted_through"]` from a `Tx` (`Seq::NONE` when absent).
pub fn read_feed_deleted_through_tx(tx: &mut Tx<'_>) -> Result<Seq, HardwoodError> {
    match tx.get(TREE_META, META_FEED_DELETED_THROUGH)? {
        Some(bytes) => decode_seq_meta(&bytes, "feed_deleted_through"),
        None => Ok(Seq::NONE),
    }
}

fn decode_seq_meta(bytes: &[u8], label: &str) -> Result<Seq, HardwoodError> {
    let arr: [u8; 8] = bytes.try_into().map_err(|_| {
        HardwoodError::Corrupted(format!("meta key '{label}' has invalid length {} (expected 8 bytes)", bytes.len()))
    })?;
    Ok(seq_from_be_bytes(arr))
}

fn position_is_pruned(position: &ChangedPosition, feed_deleted_through: Seq) -> bool {
    if feed_deleted_through == Seq::NONE {
        return false;
    }
    match position.key {
        None => position.sequence < feed_deleted_through,
        Some(_) => position.sequence <= feed_deleted_through,
    }
}

type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

fn position_bounds(position: &ChangedPosition, upper_seq: Seq) -> Option<KeyRange> {
    let lower = match &position.key {
        Some(k) => Bound::Excluded(encode_feed_key(position.sequence, k)),
        None => {
            let next_u64 = seq_to_u64(position.sequence).checked_add(1)?;
            Bound::Included(next_u64.to_be_bytes().to_vec())
        }
    };
    let upper = match seq_to_u64(upper_seq).checked_add(1) {
        Some(next_u64) => Bound::Excluded(next_u64.to_be_bytes().to_vec()),
        None => Bound::Unbounded,
    };
    if position.sequence > upper_seq {
        return None;
    }
    Some((lower, upper))
}

/// Runs a bounded `changed_since` scan over `TREE_FEED` on a `Snap` (`<= BE(upper_seq)`).
pub fn changed_since_snap(
    snap: &mut Snap<'_>,
    types: &[&str],
    position: &ChangedPosition,
    upper_seq: Seq,
    limit: usize,
    known_trimmed_through: Option<Seq>,
) -> Result<ChangedEntities, HardwoodError> {
    if limit == 0 {
        return Err(HardwoodError::InvalidArgument("changedSince limit must be > 0".to_owned()));
    }
    let deleted_through = read_feed_deleted_through_snap(snap)?;
    if position_is_pruned(position, deleted_through)
        || known_trimmed_through.is_some_and(|trimmed| position.sequence <= trimmed)
    {
        return Ok(ChangedEntities {
            ids: Vec::new(),
            sequences: Vec::new(),
            destroyed: Vec::new(),
            done: true,
            next: position.clone(),
            complete: false,
        });
    }
    scan_feed_bounded(
        |range, chunk_limit| Ok(snap.scan(TREE_FEED, range, false, chunk_limit)?),
        types,
        position,
        upper_seq,
        limit,
    )
}

/// Runs a bounded `changed_since` scan over `TREE_FEED` inside an open `Tx` (`<= BE(upper_seq)`).
///
/// Never calls `Db::changes()` (avoids `RefCell<Hold>` double-borrow inside `Db::write`), relying
/// on `meta["feed_deleted_through"]` and the store's cached `known_trimmed_through`.
pub fn changed_since_tx(
    tx: &mut Tx<'_>,
    types: &[&str],
    position: &ChangedPosition,
    upper_seq: Seq,
    limit: usize,
    known_trimmed_through: Option<Seq>,
) -> Result<ChangedEntities, HardwoodError> {
    if limit == 0 {
        return Err(HardwoodError::InvalidArgument("changedSince limit must be > 0".to_owned()));
    }
    let deleted_through = read_feed_deleted_through_tx(tx)?;
    if position_is_pruned(position, deleted_through)
        || known_trimmed_through.is_some_and(|trimmed| position.sequence <= trimmed)
    {
        return Ok(ChangedEntities {
            ids: Vec::new(),
            sequences: Vec::new(),
            destroyed: Vec::new(),
            done: true,
            next: position.clone(),
            complete: false,
        });
    }
    scan_feed_bounded(
        |range, chunk_limit| Ok(tx.scan(TREE_FEED, range, false, chunk_limit)?),
        types,
        position,
        upper_seq,
        limit,
    )
}

fn scan_feed_bounded(
    mut scan: impl FnMut(&KeyRange, usize) -> Result<Vec<hardwood::Row>, HardwoodError>,
    types: &[&str],
    position: &ChangedPosition,
    upper_seq: Seq,
    limit: usize,
) -> Result<ChangedEntities, HardwoodError> {
    let type_set: HashSet<&str> = types.iter().copied().collect();
    if type_set.is_empty() {
        return Ok(ChangedEntities {
            ids: Vec::new(),
            sequences: Vec::new(),
            destroyed: Vec::new(),
            done: true,
            next: ChangedPosition::at(upper_seq),
            complete: true,
        });
    }
    let Some((mut lower, upper)) = position_bounds(position, upper_seq) else {
        return Ok(ChangedEntities {
            ids: Vec::new(),
            sequences: Vec::new(),
            destroyed: Vec::new(),
            done: true,
            next: ChangedPosition::at(upper_seq),
            complete: true,
        });
    };

    let mut ids = Vec::new();
    let mut sequences = Vec::new();
    let mut destroyed = Vec::new();
    let mut emitted = 0usize;
    let mut last_emitted: Option<(Seq, String)> = None;
    let chunk_size = FEED_SCAN_CHUNK.max(limit.min(512));

    loop {
        let range = (lower, upper.clone());
        let rows = scan(&range, chunk_size)?;
        let got = rows.len();
        if got == 0 {
            break;
        }
        let last_raw_key = rows[got - 1].0.clone();
        for (raw_k, raw_v) in rows {
            let (seq, entity_id) = decode_feed_key(&raw_k)?;
            let (is_destroyed, type_name) = decode_feed_value(&raw_v)?;
            if !type_set.contains(type_name.as_str()) {
                continue;
            }
            if emitted >= limit {
                // At least one more matching entry exists beyond `limit`: return continuation key.
                let (next_seq, next_key) = last_emitted.expect("limit > 0 implies emitted >= 1");
                return Ok(ChangedEntities {
                    ids,
                    sequences,
                    destroyed,
                    done: false,
                    next: ChangedPosition { sequence: next_seq, key: Some(next_key) },
                    complete: true,
                });
            }
            if is_destroyed {
                destroyed.push(entity_id.clone());
            } else {
                ids.push(entity_id.clone());
                sequences.push(seq);
            }
            last_emitted = Some((seq, entity_id));
            emitted += 1;
        }
        if got < chunk_size {
            break;
        }
        lower = Bound::Excluded(last_raw_key);
    }

    Ok(ChangedEntities { ids, sequences, destroyed, done: true, next: ChangedPosition::at(upper_seq), complete: true })
}

/// Prunes all `TREE_FEED` entries strictly before `cursor_floor` (`< BE(cursor_floor)`) inside an
/// open write transaction and raises `meta["feed_deleted_through"]` to the highest `Seq` actually
/// deleted (no-op if no entries exist below `cursor_floor`).
///
/// Preserves any in-commit continuation entries at `cursor_floor` itself.
pub fn prune_feed_below_tx(tx: &mut Tx<'_>, cursor_floor: Seq) -> Result<Option<Seq>, HardwoodError> {
    if cursor_floor == Seq::NONE {
        return Ok(None);
    }
    let upper = Bound::Excluded(seq_to_be_bytes(cursor_floor).to_vec());
    let range = (Bound::Unbounded, upper);
    let highest = tx.scan(TREE_FEED, &range, true, 1)?;
    let Some((highest_raw_key, _)) = highest.into_iter().next() else {
        return Ok(None);
    };
    let (highest_deleted_seq, _) = decode_feed_key(&highest_raw_key)?;
    let deleted = tx.delete_range(TREE_FEED, &range)?;
    if deleted == 0 {
        return Ok(None);
    }
    let existing = read_feed_deleted_through_tx(tx)?;
    let new_watermark = existing.max(highest_deleted_seq);
    if new_watermark > existing {
        tx.put(TREE_META, META_FEED_DELETED_THROUGH, &seq_to_be_bytes(new_watermark))?;
    }
    Ok(Some(highest_deleted_seq))
}

impl HardwoodStore {
    /// Reads a bounded `changedSince` page outside `Db::write`, combining
    /// `meta["feed_deleted_through"]` with `hardwood`'s journal retention check (`Db::changes(P)`
    /// cached via `known_retained_floor` / `known_trimmed_through`).
    pub fn changed_since(
        &self,
        types: &[&str],
        position: &ChangedPosition,
        limit: usize,
    ) -> Result<ChangedEntities, HardwoodError> {
        if limit == 0 {
            return Err(HardwoodError::InvalidArgument("changedSince limit must be > 0".to_owned()));
        }
        // Check hardwood journal retention outside `Db::write` when `position.sequence` is non-zero
        // and below our cached retained floor.
        if position.sequence != Seq::NONE {
            let retained = self.check_journal_retains(position.sequence)?;
            if !retained {
                return Ok(ChangedEntities {
                    ids: Vec::new(),
                    sequences: Vec::new(),
                    destroyed: Vec::new(),
                    done: true,
                    next: position.clone(),
                    complete: false,
                });
            }
        }
        let trimmed = self.known_trimmed_through();
        let (mut page, snap_seq) = self.read(|snap| {
            // `snap` is already snapshot-isolated at `snap_seq`, so scanning up to `u64::MAX`
            // never exposes rows beyond `snap_seq`; we then stamp `next.sequence = snap_seq`.
            changed_since_snap(snap, types, position, u64_to_seq(u64::MAX), limit, trimmed)
        })?;
        if page.complete && page.done && page.next.key.is_none() {
            page.next.sequence = snap_seq;
        }
        Ok(page)
    }

    /// Checks whether `hardwood`'s retained journal still covers commits after `since`, using
    /// per-handle cached watermarks so hot calls avoid scanning journal segments from disk.
    pub(crate) fn check_journal_retains(&self, since: Seq) -> Result<bool, HardwoodError> {
        if since == Seq::NONE {
            return Ok(true);
        }
        if self.known_trimmed_through().is_some_and(|t| since <= t) {
            return Ok(false);
        }
        if self.known_retained_floor().is_some_and(|f| since >= f) {
            return Ok(true);
        }
        match self.changes(since)? {
            Some(_) => {
                self.record_retained_floor(since);
                Ok(true)
            }
            None => {
                self.record_trimmed_through(since);
                Ok(false)
            }
        }
    }

    /// Part-2 maintenance pruner (`api-decisions.md` §14 item 4): removes `TREE_FEED` entries
    /// whose commits have fallen behind `hardwood`'s retained journal (or exceeds
    /// `unpinned_max_rows` when zero active cursors exist) inside a **`Tx::maintains()`** write.
    pub fn prune_unretained_feed_maint(&self, unpinned_max_rows: Option<u64>) -> Result<Option<Seq>, HardwoodError> {
        // 1. Inspect oldest feed entry and active cursor count outside `Db::write`.
        let ((oldest_opt, total_rows, has_active_cursors), _) = self.read(|snap| {
            let oldest = snap.scan(TREE_FEED, &(Bound::Unbounded, Bound::Unbounded), false, 1)?;
            let oldest_seq = match oldest.into_iter().next() {
                Some((k, _)) => Some(decode_feed_key(&k)?.0),
                None => None,
            };
            let count = snap.count(TREE_FEED)?;
            let has_cursors = crate::cursors::min_active_cursor_pin_snap(snap)?.is_some();
            Ok::<_, HardwoodError>((oldest_seq, count, has_cursors))
        })?;

        let Some(oldest_seq) = oldest_opt else {
            return Ok(None);
        };

        // 2. Determine prune cutoff outside `Db::write` (so `self.changes()` never runs inside `write`).
        let mut cutoff_exclusive: Option<Seq> = None;
        if !self.check_journal_retains(oldest_seq)? {
            // Find the oldest still-retained sequence from `known_retained_floor`, or prune the
            // unretained `oldest_seq` prefix up to `oldest_seq + 1` (bounded step per maintenance pass).
            let step_upper =
                self.known_retained_floor().unwrap_or_else(|| u64_to_seq(seq_to_u64(oldest_seq).saturating_add(1)));
            cutoff_exclusive = Some(step_upper);
        } else if !has_active_cursors
            && let Some(max_rows) = unpinned_max_rows
            && total_rows > max_rows
        {
            // Zero active cursors & feed exceeded safety cap: find the (total_rows - max_rows)-th key.
            let drop_count = total_rows - max_rows;
            let (pivot_opt, _) = self.read(|snap| {
                let row = snap.select(TREE_FEED, drop_count)?;
                match row {
                    Some((k, _)) => Ok::<_, HardwoodError>(Some(decode_feed_key(&k)?.0)),
                    None => Ok(None),
                }
            })?;
            cutoff_exclusive = pivot_opt;
        }

        let Some(cutoff) = cutoff_exclusive else {
            return Ok(None);
        };

        // 3. Apply prune inside a `Tx::maintains()` write (never wakes `onFoundElsewhere` or
        //    spurious `WRITE_CONFLICT`s; TOCTOU-safe against concurrent `advanceCursor`).
        let (pruned, _commit) = self.write(|tx| {
            tx.maintains()?;
            // Respect any active cursor if one was registered concurrently and is still retained.
            let effective_cutoff = if !self.known_trimmed_through().is_some_and(|t| cutoff <= t)
                && let Some(floor) = crate::cursors::min_active_cursor_pin_tx(tx)?
            {
                cutoff.min(floor)
            } else {
                cutoff
            };
            prune_feed_below_tx(tx, effective_cutoff)
        })?;
        Ok(pruned)
    }
}
