//! Value and Unique secondary index projection (1 sub-DB per index, 1-byte table tags).
//!
//! Layout inside the index's pooled `SubDbSlot` (format v6 — 1 B-tree entry per entity):
//! - `0x01 || encoded_compound_fields... || EntityKey(8B BE)` ->
//!   - Inline-capped (`<= 900 B`) covering value (`[flags, ext_len, ext_id, field_count, fields...]`)
//!     when `!include.is_empty()` (`store_ext_id` is always `true`)
//!   - `ext_id` UTF-8 bytes when `include.is_empty() && store_ext_id == true`
//!   - `()` (empty) when `include.is_empty() && store_ext_id == false`
//!     (100% history-independent canonical representation: `derived == rebuild(primary)` byte-for-byte,
//!     enabling O(log N) `count_in`, `rank`/`select` offset jumps, 0-row-read `ids()`, and covering `rows()`!)
//! - `0x02 || EntityKey(8B BE)` -> `()` (`Without`: missing/null indexed field)
//! - `0x03 || EntityKey(8B BE)` -> `()` (`Unordered`: unorderable type like Object/Array/Bytes)
//! - `0x04 || EntityKey(8B BE)` -> `()` (`Long`: string field > `MAX_INDEXED_STRING` = 448 B)
//! - `0x06 || sha256(canonical_tuple)(32B) || EntityKey(8B BE)` -> `()` (`UniqueHash`: O(1) uniqueness
//!   enforcement on `Unordered` and `Long` values, backed by exact primary-row equality verification)

use std::ops::Bound;

use elmdb_engine::{EntityKey, FieldId, PackedRow, SystemDbs, read_packed_row};
use elmdb_storage::{KvCursor, KvRead, SubDbHandle};
use elmdb_wire::{
    CanonicalValue, ElmdbError, ErrorCode, NUMERIC_INDEX_KEY_LEN, Result, decode_numeric_index_key,
    decode_numeric_index_key_as_int, encode_numeric_index_key,
};
use sha2::{Digest, Sha256};

use crate::state::KvMut;

/// Maximum indexed string byte length in a value index.
pub const MAX_INDEXED_STRING: usize = 448;
/// Maximum encoded payload length (excluding the 1-byte `TAG_MAIN` prefix and 8-byte `EntityKey`
/// suffix) stored in `TAG_MAIN`.
pub const MAX_VALUE_INDEX_PAYLOAD_BYTES: usize = 502;
/// Maximum full `TAG_MAIN` prefix length (`1 B TAG_MAIN + MAX_VALUE_INDEX_PAYLOAD_BYTES`, leaving
/// 8 B headroom for `EntityKey(8B BE)` inside the 511-byte key ceiling).
const MAX_VALUE_INDEX_KEY_BYTES: usize = 1 + MAX_VALUE_INDEX_PAYLOAD_BYTES;

pub const TAG_MAIN: u8 = 0x01;
pub const TAG_WITHOUT: u8 = 0x02;
pub const TAG_UNORDERED: u8 = 0x03;
pub const TAG_LONG: u8 = 0x04;
pub const TAG_UNIQUE_HASH: u8 = 0x06;

/// Single-sourced sub-DB half-open byte ranges for watch invalidation & spillover checks.
pub const RANGE_MAIN: (&[u8], &[u8]) = (&[TAG_MAIN], &[TAG_WITHOUT]);
pub const RANGE_WITHOUT: (&[u8], &[u8]) = (&[TAG_WITHOUT], &[TAG_UNORDERED]);
pub const RANGE_WITHOUT_AND_UNORDERED: (&[u8], &[u8]) = (&[TAG_WITHOUT], &[TAG_LONG]);
pub const RANGE_LONG: (&[u8], &[u8]) = (&[TAG_LONG], &[TAG_LONG + 1]);
pub const RANGE_AUX_ALL: (&[u8], &[u8]) = (&[TAG_WITHOUT], &[TAG_LONG + 1]);
pub const RANGE_ALL_DATA: (&[u8], &[u8]) = (&[TAG_MAIN], &[TAG_LONG + 1]);

// Ordered field-part type tags (self-delimiting and lexicographically total-ordered).
const PART_BOOL: u8 = 0x01;
const PART_NUMERIC: u8 = 0x02; // Unified Int(i64) U finite Float(f64) (10 bytes!)
const PART_TIMESTAMP: u8 = 0x03; // i64 ms (ordered) + u32 ns (BE) = 12 bytes
const PART_ENTITY_REF: u8 = 0x04; // u64 BE = 8 bytes
const PART_STRING: u8 = 0x05; // zero-escaped bytes (`0x00 -> 0x00 0xFF`) + `0x00 0x00`
const PART_DANGLING_REF: u8 = 0x06; // zero-escaped bytes + `0x00 0x00`

/// Classification of an entity's compound key for a Value index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueKeyClass {
    Indexed(Vec<u8>),
    Without,
    Unordered,
    Long,
}

/// Encodes a single `CanonicalValue` as a self-delimiting, lexicographically ordered value-index part.
pub fn encode_value_part(val: &CanonicalValue, out: &mut Vec<u8>) -> ValuePartStatus {
    match val {
        CanonicalValue::Null => ValuePartStatus::Missing,
        CanonicalValue::Bool(b) => {
            out.push(PART_BOOL);
            out.push(u8::from(*b));
            ValuePartStatus::Ok
        }
        CanonicalValue::Int(_) | CanonicalValue::Float(_) => {
            let Some(num) = encode_numeric_index_key(val) else {
                return ValuePartStatus::Unordered;
            };
            out.push(PART_NUMERIC);
            out.extend_from_slice(&num);
            ValuePartStatus::Ok
        }
        CanonicalValue::Timestamp { ms, ns } => {
            out.push(PART_TIMESTAMP);
            let ordered_ms = (*ms as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered_ms.to_be_bytes());
            out.extend_from_slice(&ns.to_be_bytes());
            ValuePartStatus::Ok
        }
        CanonicalValue::EntityRef(k) => {
            out.push(PART_ENTITY_REF);
            out.extend_from_slice(&k.to_be_bytes());
            ValuePartStatus::Ok
        }
        CanonicalValue::DanglingRef(s) => {
            if s.len() > MAX_INDEXED_STRING {
                return ValuePartStatus::Long;
            }
            out.push(PART_DANGLING_REF);
            encode_order_preserving_bytes(s.as_bytes(), out);
            ValuePartStatus::Ok
        }
        CanonicalValue::String(s) => {
            if s.len() > MAX_INDEXED_STRING {
                return ValuePartStatus::Long;
            }
            out.push(PART_STRING);
            encode_order_preserving_bytes(s.as_bytes(), out);
            ValuePartStatus::Ok
        }
        CanonicalValue::Bytes(_) | CanonicalValue::Array(_) | CanonicalValue::Object(_) => ValuePartStatus::Unordered,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValuePartStatus {
    Ok,
    Missing,
    Unordered,
    Long,
}

/// Order-preserving, self-delimiting byte encoding:
/// escapes `0x00 -> 0x00 0xFF` and terminates with `0x00 0x00`.
pub(crate) fn encode_order_preserving_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}

/// Decodes one order-preserving, zero-escaped byte sequence (`0x00 0xFF -> 0x00`, terminated by `0x00 0x00`).
pub(crate) fn decode_order_preserving_bytes(bytes: &[u8]) -> Result<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x00 {
            if i + 1 >= bytes.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated escaped byte sequence"));
            }
            match bytes[i + 1] {
                0x00 => return Ok((out, i + 2)),
                0xFF => {
                    out.push(0x00);
                    i += 2;
                }
                other => {
                    return Err(ElmdbError::new(
                        ErrorCode::Corrupted,
                        format!("invalid escape byte 0x{other:02x} in value index key"),
                    ));
                }
            }
        } else {
            out.push(b);
            i += 1;
        }
    }
    Err(ElmdbError::new(ErrorCode::Corrupted, "unterminated escaped byte sequence"))
}

/// Skips one self-delimiting encoded value part, returning the byte length consumed.
fn skip_value_part(bytes: &[u8]) -> Result<usize> {
    let Some(&tag) = bytes.first() else {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "empty value index part"));
    };
    match tag {
        PART_BOOL => {
            if bytes.len() < 2 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated bool value part"));
            }
            Ok(2)
        }
        PART_NUMERIC => {
            if bytes.len() < 1 + NUMERIC_INDEX_KEY_LEN {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated numeric value part"));
            }
            Ok(1 + NUMERIC_INDEX_KEY_LEN)
        }
        PART_TIMESTAMP => {
            if bytes.len() < 13 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated timestamp value part"));
            }
            Ok(13)
        }
        PART_ENTITY_REF => {
            if bytes.len() < 9 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated ref value part"));
            }
            Ok(9)
        }
        PART_STRING | PART_DANGLING_REF => {
            let mut i = 1usize;
            while i < bytes.len() {
                if bytes[i] == 0x00 {
                    if i + 1 >= bytes.len() {
                        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated string value part"));
                    }
                    match bytes[i + 1] {
                        0x00 => return Ok(i + 2),
                        0xFF => i += 2,
                        _ => return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid string escape")),
                    }
                } else {
                    i += 1;
                }
            }
            Err(ElmdbError::new(ErrorCode::Corrupted, "unterminated string value part"))
        }
        other => Err(ElmdbError::new(ErrorCode::Corrupted, format!("unknown value part tag 0x{other:02x}"))),
    }
}

/// Static scalar type hint used for lossless covering-index key decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueDecodeHint {
    Bool,
    Int,
    Timestamp,
    Ref,
    String,
}

/// Decodes a single self-delimiting value part starting at `bytes[0]` given its concrete schema `hint`.
/// Returns `Ok(None)` if the encoded tag does not match `hint` (e.g. unexpected variant).
pub fn decode_value_part_with_hint(bytes: &[u8], hint: ValueDecodeHint) -> Result<(Option<CanonicalValue>, usize)> {
    let Some(&tag) = bytes.first() else {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "empty value index part"));
    };
    match (tag, hint) {
        (PART_BOOL, ValueDecodeHint::Bool) => {
            if bytes.len() < 2 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated bool value part"));
            }
            Ok((Some(CanonicalValue::Bool(bytes[1] != 0)), 2))
        }
        (PART_NUMERIC, ValueDecodeHint::Int) => {
            if bytes.len() < 1 + NUMERIC_INDEX_KEY_LEN {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated numeric value part"));
            }
            let arr: [u8; NUMERIC_INDEX_KEY_LEN] = bytes[1..1 + NUMERIC_INDEX_KEY_LEN].try_into().expect("10");
            Ok((decode_numeric_index_key_as_int(&arr).map(CanonicalValue::Int), 1 + NUMERIC_INDEX_KEY_LEN))
        }
        (PART_TIMESTAMP, ValueDecodeHint::Timestamp) => {
            if bytes.len() < 13 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated timestamp value part"));
            }
            let ordered_ms = u64::from_be_bytes(bytes[1..9].try_into().expect("8"));
            let ms = (ordered_ms ^ (1u64 << 63)) as i64;
            let ns = u32::from_be_bytes(bytes[9..13].try_into().expect("4"));
            Ok((Some(CanonicalValue::Timestamp { ms, ns }), 13))
        }
        (PART_ENTITY_REF, ValueDecodeHint::Ref) => {
            if bytes.len() < 9 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated ref value part"));
            }
            let k = u64::from_be_bytes(bytes[1..9].try_into().expect("8"));
            Ok((Some(CanonicalValue::EntityRef(k)), 9))
        }
        (PART_DANGLING_REF, ValueDecodeHint::Ref) => {
            let (raw, consumed) = decode_order_preserving_bytes(&bytes[1..])?;
            let s = String::from_utf8(raw)
                .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in dangling ref key"))?;
            Ok((Some(CanonicalValue::DanglingRef(s)), 1 + consumed))
        }
        (PART_STRING, ValueDecodeHint::String) => {
            let (raw, consumed) = decode_order_preserving_bytes(&bytes[1..])?;
            let s = String::from_utf8(raw)
                .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in string value key"))?;
            Ok((Some(CanonicalValue::String(s)), 1 + consumed))
        }
        _ => {
            let len = skip_value_part(bytes)?;
            Ok((None, len))
        }
    }
}

/// Decodes column `col_idx` from a `TAG_MAIN` key payload (without the leading `TAG_MAIN` byte).
pub fn decode_compound_column(payload: &[u8], col_idx: usize, hint: ValueDecodeHint) -> Result<Option<CanonicalValue>> {
    let mut off = 0usize;
    for _ in 0..col_idx {
        off += skip_value_part(&payload[off..])?;
    }
    let (val, _) = decode_value_part_with_hint(&payload[off..], hint)?;
    Ok(val)
}

/// Decodes a numeric column `col_idx` from a `TAG_MAIN` key payload as `(base_f64, int_delta)`
/// for lossless `ExactSum` accumulation (even on `Number`/`Any` fields!).
pub fn decode_compound_numeric_pair(payload: &[u8], col_idx: usize) -> Result<Option<(f64, i32)>> {
    let mut off = 0usize;
    for _ in 0..col_idx {
        off += skip_value_part(&payload[off..])?;
    }
    let slice = &payload[off..];
    if slice.first() != Some(&PART_NUMERIC) {
        return Ok(None);
    }
    if slice.len() < 1 + NUMERIC_INDEX_KEY_LEN {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated numeric value part"));
    }
    let arr: [u8; NUMERIC_INDEX_KEY_LEN] = slice[1..1 + NUMERIC_INDEX_KEY_LEN].try_into().expect("10");
    Ok(Some(decode_numeric_index_key(&arr)))
}

/// Returns `true` iff a single `CanonicalValue` encodes to [`ValueKeyClass::Indexed`] with zero
/// heap allocation (exact parity with `matches!(encode_compound_values(&[val]), ValueKeyClass::Indexed(_))`,
/// including NUL-byte escaping expansion against [`MAX_VALUE_INDEX_PAYLOAD_BYTES`]).
pub fn is_single_value_indexable(val: &CanonicalValue) -> bool {
    match val {
        CanonicalValue::Bool(_)
        | CanonicalValue::Int(_)
        | CanonicalValue::Timestamp { .. }
        | CanonicalValue::EntityRef(_) => true,
        CanonicalValue::Float(f) => f.is_finite(),
        CanonicalValue::String(s) | CanonicalValue::DanglingRef(s) => {
            s.len() <= MAX_INDEXED_STRING
                && s.len() + s.bytes().filter(|&b| b == 0).count() + 3 <= MAX_VALUE_INDEX_PAYLOAD_BYTES
        }
        CanonicalValue::Null | CanonicalValue::Bytes(_) | CanonicalValue::Array(_) | CanonicalValue::Object(_) => false,
    }
}

/// Encodes a compound tuple of values into the canonical index payload bytes (without table tag).
/// Deterministic precedence independent of field order: `Without > Unordered > Long > Indexed`.
pub fn encode_compound_values(vals: &[&CanonicalValue]) -> ValueKeyClass {
    let mut buf = Vec::with_capacity(vals.len() * 16);
    let mut has_unordered = false;
    let mut has_long = false;
    for v in vals {
        match encode_value_part(v, &mut buf) {
            ValuePartStatus::Ok => {}
            ValuePartStatus::Missing => return ValueKeyClass::Without,
            ValuePartStatus::Unordered => has_unordered = true,
            ValuePartStatus::Long => has_long = true,
        }
    }
    if has_unordered {
        return ValueKeyClass::Unordered;
    }
    if has_long || buf.len() > MAX_VALUE_INDEX_PAYLOAD_BYTES {
        return ValueKeyClass::Long;
    }
    ValueKeyClass::Indexed(buf)
}

/// Classifies a live `PackedRow` for a Value index on `fields`.
/// Deterministic precedence independent of field order: `Without > Unordered > Long > Indexed`.
pub fn classify_row(row: &PackedRow, fields: &[FieldId]) -> ValueKeyClass {
    let mut buf = Vec::with_capacity(fields.len() * 16);
    let mut has_unordered = false;
    let mut has_long = false;
    for &fid in fields {
        let Some(val) = row.fields.get(&fid) else {
            return ValueKeyClass::Without;
        };
        match encode_value_part(val, &mut buf) {
            ValuePartStatus::Ok => {}
            ValuePartStatus::Missing => return ValueKeyClass::Without,
            ValuePartStatus::Unordered => has_unordered = true,
            ValuePartStatus::Long => has_long = true,
        }
    }
    if has_unordered {
        return ValueKeyClass::Unordered;
    }
    if has_long || buf.len() > MAX_VALUE_INDEX_PAYLOAD_BYTES {
        return ValueKeyClass::Long;
    }
    ValueKeyClass::Indexed(buf)
}

fn main_key_prefix(payload: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + payload.len());
    k.push(TAG_MAIN);
    k.extend_from_slice(payload);
    k
}

fn main_entity_key(payload: &[u8], key: EntityKey) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + payload.len() + 8);
    k.push(TAG_MAIN);
    k.extend_from_slice(payload);
    k.extend_from_slice(&key.to_be_bytes());
    k
}

fn decode_main_entry_key(k: &[u8]) -> Result<(&[u8], EntityKey)> {
    if k.len() < 10 || k[0] != TAG_MAIN {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt value index TAG_MAIN key"));
    }
    let split = k.len() - 8;
    let ek = EntityKey::from_be_bytes(k[split..].try_into().expect("8"));
    Ok((&k[1..split], ek))
}

/// Maximum total byte length of a `TAG_MAIN` covering value.
///
/// Hardwood stores leaf values inline up to `page_size / 4` (`1,024 B` at 4 KiB pages); capping
/// covering values at `900 B` guarantees zero overflow-page spills on both writes and scans.
pub const COVERING_INLINE_LIMIT: usize = 900;

const COVERING_FLAG_V1: u8 = 0x01;
const COVERING_FLAG_HAS_DEFERRED: u8 = 0x02;
const COVERING_FLAG_HAS_EXTRA: u8 = 0x04;
const COVERING_FLAG_PREVIEW_TRIMMED: u8 = 0x08;
const COVERING_FLAGS_KNOWN: u8 =
    COVERING_FLAG_V1 | COVERING_FLAG_HAS_DEFERRED | COVERING_FLAG_HAS_EXTRA | COVERING_FLAG_PREVIEW_TRIMMED;

const COV_FIELD_ABSENT: u8 = 0x00;
const COV_FIELD_INLINE: u8 = 0x01;
const COV_FIELD_DEFERRED: u8 = 0x02;
const COV_FIELD_DEFERRED_PREVIEW: u8 = 0x03;

/// Decoded per-field value stored inside a `TAG_MAIN` covering `INCLUDE` entry.
#[derive(Debug, Clone, PartialEq)]
pub enum CoveringFieldValue {
    /// Field is absent on the entity row (or skipped during projected decoding).
    Absent,
    /// Full canonical value stored inline (`<= COVERING_INLINE_LIMIT`).
    Inline(CanonicalValue),
    /// Value omitted to keep total entry `<= COVERING_INLINE_LIMIT`; fetch from primary `dbs.entities`.
    Deferred,
    /// Value deferred to primary storage, with a bounded UTF-8 prefix stored inline for previews.
    DeferredWithPreview(String),
}

/// Decoded `TAG_MAIN` covering `INCLUDE` value.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedCoveringValue {
    pub ext_id: String,
    pub has_deferred: bool,
    pub has_extra: bool,
    /// `true` when `DeferredWithPreview` was trimmed shorter than the index's configured `max_bytes`
    /// so inline metadata fields could stay within `COVERING_INLINE_LIMIT`.
    pub preview_trimmed: bool,
    pub fields: Vec<CoveringFieldValue>,
}

/// Truncates `s` to the longest valid UTF-8 prefix whose byte length is `<= max_bytes`.
pub fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Encodes a `TAG_MAIN` covering value for `row`, strictly bounded to `<= COVERING_INLINE_LIMIT` (`900 B`).
///
/// - Oversized fields exceeding the single-field budget are rejected in O(1) with zero allocation
///   via [`elmdb_wire::encode_value_if_at_most`].
/// - Inline metadata fields are budgeted FIRST so a `DeferredPreview` never evicts live metadata.
/// - When `preview_field` is deferred, its UTF-8 prefix is fitted into the remaining slack
///   (setting `COVERING_FLAG_PREVIEW_TRIMMED` if trimmed below `max_bytes`).
pub fn encode_covering_value(row: &PackedRow, include: &[FieldId], preview_field: Option<(FieldId, u16)>) -> Vec<u8> {
    enum Slot<'a> {
        Absent,
        Inline(Vec<u8>),
        Deferred,
        DeferredPreview(&'a str),
    }

    impl Slot<'_> {
        fn encoded_len(&self) -> usize {
            match self {
                Self::Absent | Self::Deferred => 1,
                Self::Inline(b) => 1 + b.len(),
                Self::DeferredPreview(s) => 1 + 2 + s.len(),
            }
        }
    }

    let ext_bytes = row.header.ext_id.as_bytes();
    let header_len = 1 + 2 + ext_bytes.len() + 2;
    // mutant-skip: replace \+ with - in encode_covering_value
    // `max_single_value_bytes` is a zero-alloc pre-filter backed by Step 2's exact budget loop;
    // relaxing it still defers oversized fields identically in Step 2.
    let max_single_value_bytes = COVERING_INLINE_LIMIT.saturating_sub(header_len + include.len());
    let pf_slot: Option<(usize, u16)> =
        preview_field.and_then(|(pf_id, max_bytes)| include.iter().position(|&f| f == pf_id).map(|i| (i, max_bytes)));

    let mut slots: Vec<Slot<'_>> = Vec::with_capacity(include.len());
    let mut total = header_len;
    let mut has_deferred = false;
    let mut wants_preview: Option<(usize, &str, u16)> = None;

    for (idx, &fid) in include.iter().enumerate() {
        if let Some(val) = row.fields.get(&fid) {
            if let Some(buf) = elmdb_wire::encode_value_if_at_most(val, max_single_value_bytes) {
                total += 1 + buf.len();
                slots.push(Slot::Inline(buf));
            } else {
                total += 1;
                slots.push(Slot::Deferred);
                has_deferred = true;
                if let Some((pf_idx, max_bytes)) = pf_slot
                    && idx == pf_idx
                    && let CanonicalValue::String(s) = val
                {
                    wants_preview = Some((pf_idx, s.as_str(), max_bytes));
                }
            }
        } else {
            total += 1;
            slots.push(Slot::Absent);
        }
    }

    if total > COVERING_INLINE_LIMIT {
        // 1. Defer `preview_field` first ONLY when it is a string strictly exceeding `max_bytes`,
        //    so a different overflowing field never spuriously defers a short `preview_field`.
        if let Some((pf_idx, max_bytes)) = pf_slot
            && matches!(slots[pf_idx], Slot::Inline(_))
            && let Some(CanonicalValue::String(s)) = row.fields.get(&include[pf_idx])
            && s.len() > max_bytes as usize
        {
            let old_len = slots[pf_idx].encoded_len();
            total = total - old_len + 1;
            slots[pf_idx] = Slot::Deferred;
            has_deferred = true;
            wants_preview = Some((pf_idx, s.as_str(), max_bytes));
        }

        // 2. While still over `COVERING_INLINE_LIMIT`, defer the largest remaining inline field.
        while total > COVERING_INLINE_LIMIT {
            let mut best: Option<(usize, usize)> = None; // (encoded_len, idx)
            for (idx, slot) in slots.iter().enumerate() {
                if let Slot::Inline(_) = slot {
                    let len = slot.encoded_len();
                    if best.is_none_or(|(bl, bi)| len > bl || (len == bl && idx > bi)) {
                        best = Some((len, idx));
                    }
                }
            }
            if let Some((old_len, idx)) = best {
                total = total - old_len + 1;
                slots[idx] = Slot::Deferred;
                has_deferred = true;
            } else {
                break;
            }
        }
    }

    // 3. Fit `DeferredPreview` into remaining slack so inline metadata is never evicted for a preview.
    let mut preview_trimmed = false;
    if let Some((pf_idx, s, max_bytes)) = wants_preview {
        let slack = COVERING_INLINE_LIMIT.saturating_sub(total);
        let full_prefix = truncate_utf8_prefix(s, max_bytes as usize);
        if slack >= 2 + full_prefix.len() {
            if !full_prefix.is_empty() {
                slots[pf_idx] = Slot::DeferredPreview(full_prefix);
            }
        } else if let Some(avail) = slack.checked_sub(2) {
            let trimmed = truncate_utf8_prefix(s, avail);
            if !trimmed.is_empty() {
                slots[pf_idx] = Slot::DeferredPreview(trimmed);
                preview_trimmed = true;
            }
        }
    }

    let mut out = Vec::with_capacity(COVERING_INLINE_LIMIT.min(total));
    let has_extra = !row.extra.is_empty();
    let mut flags = COVERING_FLAG_V1;
    if has_deferred {
        flags += COVERING_FLAG_HAS_DEFERRED;
    }
    if has_extra {
        flags += COVERING_FLAG_HAS_EXTRA;
    }
    if preview_trimmed {
        flags += COVERING_FLAG_PREVIEW_TRIMMED;
    }
    out.push(flags);
    out.extend_from_slice(&(ext_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(ext_bytes);
    out.extend_from_slice(&(include.len() as u16).to_le_bytes());
    for slot in &slots {
        match slot {
            Slot::Absent => out.push(COV_FIELD_ABSENT),
            Slot::Inline(b) => {
                out.push(COV_FIELD_INLINE);
                out.extend_from_slice(b);
            }
            Slot::Deferred => out.push(COV_FIELD_DEFERRED),
            Slot::DeferredPreview(s) => {
                out.push(COV_FIELD_DEFERRED_PREVIEW);
                out.extend_from_slice(&(s.len() as u16).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
    debug_assert!(
        out.len() <= COVERING_INLINE_LIMIT,
        "covering value length {} exceeded COVERING_INLINE_LIMIT ({COVERING_INLINE_LIMIT})",
        out.len()
    );
    out
}

/// Fast O(1) extractor for `ext_id` from a `TAG_MAIN` covering value without decoding inline fields.
pub fn decode_covering_ext_id(v: &[u8]) -> Result<String> {
    if v.len() < 5 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated covering value header"));
    }
    let flags = v[0];
    if (flags & COVERING_FLAG_V1) == 0 || (flags & !COVERING_FLAGS_KNOWN) != 0 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid covering value flags"));
    }
    let ext_len = u16::from_le_bytes([v[1], v[2]]) as usize;
    if 3 + ext_len + 2 > v.len() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated covering value ext_id"));
    }
    let s = std::str::from_utf8(&v[3..3 + ext_len])
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in covering value ext_id"))?;
    Ok(s.to_owned())
}

/// Decodes and validates a full `TAG_MAIN` covering `INCLUDE` value.
pub fn decode_covering_value(v: &[u8], expected_include_len: usize) -> Result<DecodedCoveringValue> {
    decode_covering_value_inner(v, expected_include_len, None)
}

/// Decodes only the slots marked `true` in `wanted_slots` from a `TAG_MAIN` covering `INCLUDE`
/// value, skipping unrequested slots in O(1) via [`elmdb_wire::skip_value`] with zero heap
/// allocations while still validating the full entry fail-closed.
pub fn decode_covering_value_projected(
    v: &[u8],
    expected_include_len: usize,
    wanted_slots: &[bool],
) -> Result<DecodedCoveringValue> {
    if wanted_slots.len() != expected_include_len {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "wanted_slots length mismatch"));
    }
    decode_covering_value_inner(v, expected_include_len, Some(wanted_slots))
}

fn decode_covering_value_inner(
    v: &[u8],
    expected_include_len: usize,
    wanted_slots: Option<&[bool]>,
) -> Result<DecodedCoveringValue> {
    if v.len() < 5 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated covering value header"));
    }
    let flags = v[0];
    if (flags & COVERING_FLAG_V1) == 0 || (flags & !COVERING_FLAGS_KNOWN) != 0 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid covering value flags"));
    }
    let has_deferred = (flags & COVERING_FLAG_HAS_DEFERRED) != 0;
    let has_extra = (flags & COVERING_FLAG_HAS_EXTRA) != 0;
    let preview_trimmed = (flags & COVERING_FLAG_PREVIEW_TRIMMED) != 0;
    let ext_len = u16::from_le_bytes([v[1], v[2]]) as usize;
    let mut pos = 3 + ext_len;
    if pos + 2 > v.len() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated covering value ext_id"));
    }
    let ext_id = std::str::from_utf8(&v[3..pos])
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in covering value ext_id"))?
        .to_owned();
    let field_count = u16::from_le_bytes([v[pos], v[pos + 1]]) as usize;
    pos += 2;
    if field_count != expected_include_len {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "covering value field count mismatch"));
    }

    let mut fields = Vec::with_capacity(field_count);
    let mut saw_deferred = false;
    let mut saw_preview = false;
    for i in 0..field_count {
        if pos >= v.len() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated covering value field status"));
        }
        let want = wanted_slots.is_none_or(|ws| ws[i]);
        let status = v[pos];
        pos += 1;
        match status {
            COV_FIELD_ABSENT => fields.push(CoveringFieldValue::Absent),
            COV_FIELD_INLINE => {
                if want {
                    let (val, consumed) = elmdb_wire::decode_value(&v[pos..])
                        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt inline covering field value"))?;
                    pos += consumed;
                    fields.push(CoveringFieldValue::Inline(val));
                } else {
                    let consumed = elmdb_wire::skip_value(&v[pos..])
                        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt inline covering field value"))?;
                    pos += consumed;
                    fields.push(CoveringFieldValue::Absent);
                }
            }
            COV_FIELD_DEFERRED => {
                saw_deferred = true;
                fields.push(CoveringFieldValue::Deferred);
            }
            COV_FIELD_DEFERRED_PREVIEW => {
                saw_deferred = true;
                saw_preview = true;
                if pos + 2 > v.len() {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated covering preview length"));
                }
                let plen = u16::from_le_bytes([v[pos], v[pos + 1]]) as usize;
                pos += 2;
                if pos + plen > v.len() {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated covering preview bytes"));
                }
                let s = std::str::from_utf8(&v[pos..pos + plen])
                    .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in covering preview"))?;
                pos += plen;
                if want {
                    fields.push(CoveringFieldValue::DeferredWithPreview(s.to_owned()));
                } else {
                    fields.push(CoveringFieldValue::Absent);
                }
            }
            _ => return Err(ElmdbError::new(ErrorCode::Corrupted, "unknown covering field status byte")),
        }
    }
    if pos != v.len() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in covering value"));
    }
    if saw_deferred != has_deferred {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "covering value has_deferred flag mismatch"));
    }
    if preview_trimmed && !saw_preview {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "covering value preview_trimmed flag without preview"));
    }
    Ok(DecodedCoveringValue { ext_id, has_deferred, has_extra, preview_trimmed, fields })
}

fn decode_optional_ext_id(v: &[u8]) -> Result<Option<String>> {
    if v.is_empty() {
        return Ok(None);
    }
    let s = std::str::from_utf8(v)
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in value index ext_id"))?;
    Ok(Some(s.to_owned()))
}

fn decode_ext_id_from_main_value(v: &[u8], is_covering: bool) -> Result<Option<String>> {
    if is_covering { Ok(Some(decode_covering_ext_id(v)?)) } else { decode_optional_ext_id(v) }
}

fn aux_key(tag: u8, key: EntityKey) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = tag;
    k[1..9].copy_from_slice(&key.to_be_bytes());
    k
}

fn insert_posting<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    payload: &[u8],
    key: EntityKey,
    val_bytes: &[u8],
    unique: bool,
    index_name: &str,
) -> Result<()> {
    if unique {
        let prefix = main_key_prefix(payload);
        let expected_len = prefix.len() + 8;
        let conflict = {
            let mut cur = txn.cursor(db)?;
            let mut step = cur.seek_ge(&prefix)?;
            let mut found_other = false;
            while let Some((k, _)) = step {
                if !k.starts_with(&prefix) {
                    break;
                }
                if k.len() == expected_len {
                    let existing_ek = EntityKey::from_be_bytes(k[prefix.len()..].try_into().expect("8"));
                    if existing_ek != key {
                        found_other = true;
                        break;
                    }
                }
                step = cur.next()?;
            }
            found_other
        };
        if conflict {
            return Err(ElmdbError::new(ErrorCode::UniqueViolation, format!("unique index '{index_name}' violation")));
        }
    }
    let ek_key = main_entity_key(payload, key);
    txn.put(db, &ek_key, val_bytes)?;
    Ok(())
}

fn remove_posting<W: KvMut>(txn: &mut W, db: SubDbHandle, payload: &[u8], key: EntityKey) -> Result<()> {
    txn.del(db, &main_entity_key(payload, key))?;
    Ok(())
}

/// Borrowed specification for a Value/Unique (optionally covering) index delta application.
#[derive(Debug, Clone, Copy)]
pub struct ValueIndexSpec<'a> {
    pub db: SubDbHandle,
    pub index_name: &'a str,
    pub fields: &'a [FieldId],
    pub unique: bool,
    pub store_ext_id: bool,
    pub include: &'a [FieldId],
    pub preview_field: Option<(FieldId, u16)>,
}

fn encode_main_value(spec: ValueIndexSpec<'_>, row: &PackedRow) -> Vec<u8> {
    if !spec.include.is_empty() {
        encode_covering_value(row, spec.include, spec.preview_field)
    } else if spec.store_ext_id {
        row.header.ext_id.as_bytes().to_vec()
    } else {
        Vec::new()
    }
}

/// Removes `before`'s entry from a Value/Unique index (Pass 1 of atomic batch update).
pub fn remove_row<W: KvMut>(
    txn: &mut W,
    spec: ValueIndexSpec<'_>,
    key: EntityKey,
    before: Option<&PackedRow>,
) -> Result<()> {
    let Some(row) = before else {
        return Ok(());
    };
    let old = classify_row(row, spec.fields);
    match old {
        ValueKeyClass::Indexed(p) => remove_posting(txn, spec.db, &p, key)?,
        ValueKeyClass::Without => {
            txn.del(spec.db, &aux_key(TAG_WITHOUT, key))?;
        }
        ValueKeyClass::Unordered => {
            txn.del(spec.db, &aux_key(TAG_UNORDERED, key))?;
            if spec.unique {
                remove_unique_hash(txn, spec.db, spec.fields, key, row)?;
            }
        }
        ValueKeyClass::Long => {
            txn.del(spec.db, &aux_key(TAG_LONG, key))?;
            if spec.unique {
                remove_unique_hash(txn, spec.db, spec.fields, key, row)?;
            }
        }
    }
    Ok(())
}

/// Inserts `after`'s entry into a Value/Unique index (Pass 2 of atomic batch update, enforcing uniqueness).
pub fn insert_row<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    spec: ValueIndexSpec<'_>,
    key: EntityKey,
    after: Option<&PackedRow>,
) -> Result<()> {
    let Some(row) = after else {
        return Ok(());
    };
    let new = classify_row(row, spec.fields);
    match new {
        ValueKeyClass::Indexed(p) => {
            let val_bytes = encode_main_value(spec, row);
            insert_posting(txn, spec.db, &p, key, &val_bytes, spec.unique, spec.index_name)?
        }
        ValueKeyClass::Without => {
            txn.put(spec.db, &aux_key(TAG_WITHOUT, key), &[])?;
        }
        ValueKeyClass::Unordered => {
            if spec.unique {
                check_and_insert_unique_hash(txn, dbs, spec.db, spec.index_name, spec.fields, key, row)?;
            }
            txn.put(spec.db, &aux_key(TAG_UNORDERED, key), &[])?;
        }
        ValueKeyClass::Long => {
            if spec.unique {
                check_and_insert_unique_hash(txn, dbs, spec.db, spec.index_name, spec.fields, key, row)?;
            }
            txn.put(spec.db, &aux_key(TAG_LONG, key), &[])?;
        }
    }
    Ok(())
}

/// Applies an incremental `(before, after)` live-row delta to a Value/Unique (optionally covering) index.
pub fn apply_delta<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    spec: ValueIndexSpec<'_>,
    key: EntityKey,
    before: Option<&PackedRow>,
    after: Option<&PackedRow>,
) -> Result<()> {
    let old_cls = before.map(|r| classify_row(r, spec.fields));
    let new_cls = after.map(|r| classify_row(r, spec.fields));
    if old_cls == new_cls && !(spec.unique && matches!(new_cls, Some(ValueKeyClass::Long | ValueKeyClass::Unordered))) {
        if !spec.include.is_empty() {
            if let (Some(ValueKeyClass::Indexed(p)), Some(b), Some(a)) = (&new_cls, before, after) {
                let old_val = encode_covering_value(b, spec.include, spec.preview_field);
                let new_val = encode_covering_value(a, spec.include, spec.preview_field);
                if old_val != new_val {
                    txn.put(spec.db, &main_entity_key(p, key), &new_val)?;
                }
            }
            return Ok(());
        }
        let ext_id_changed =
            spec.store_ext_id && before.map(|r| r.header.ext_id.as_str()) != after.map(|r| r.header.ext_id.as_str());
        if !ext_id_changed {
            return Ok(());
        }
        if let (Some(ValueKeyClass::Indexed(p)), Some(a)) = (&new_cls, after) {
            txn.put(spec.db, &main_entity_key(p, key), a.header.ext_id.as_bytes())?;
            return Ok(());
        }
        return Ok(());
    }
    remove_row(txn, spec, key, before)?;
    insert_row(txn, dbs, spec, key, after)?;
    Ok(())
}

fn unique_hash_key(hash: &[u8; 32], key: EntityKey) -> [u8; 41] {
    let mut k = [0u8; 41];
    k[0] = TAG_UNIQUE_HASH;
    k[1..33].copy_from_slice(hash);
    k[33..41].copy_from_slice(&key.to_be_bytes());
    k
}

fn hash_canonical_value_for_unique(hasher: &mut Sha256, val: &CanonicalValue) {
    match val {
        CanonicalValue::Null => hasher.update([0x00]),
        CanonicalValue::Bool(b) => hasher.update([0x01, u8::from(*b)]),
        CanonicalValue::Int(_) | CanonicalValue::Float(_) => {
            if let Some(nk) = encode_numeric_index_key(val) {
                hasher.update([0x02]);
                hasher.update(nk);
            } else {
                // Non-finite floats (rejected at write boundaries) canonicalize to a single hash tag.
                hasher.update([0x03]);
            }
        }
        CanonicalValue::Timestamp { ms, ns } => {
            hasher.update([0x04]);
            hasher.update(ms.to_le_bytes());
            hasher.update(ns.to_le_bytes());
        }
        CanonicalValue::EntityRef(k) => {
            hasher.update([0x05]);
            hasher.update(k.to_le_bytes());
        }
        CanonicalValue::DanglingRef(s) => {
            hasher.update([0x06]);
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        CanonicalValue::String(s) => {
            hasher.update([0x07]);
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        CanonicalValue::Bytes(b) => {
            hasher.update([0x08]);
            hasher.update((b.len() as u64).to_le_bytes());
            hasher.update(b);
        }
        CanonicalValue::Array(items) => {
            hasher.update([0x09]);
            hasher.update((items.len() as u64).to_le_bytes());
            for item in items {
                hash_canonical_value_for_unique(hasher, item);
            }
        }
        CanonicalValue::Object(entries) => {
            hasher.update([0x0A]);
            hasher.update((entries.len() as u64).to_le_bytes());
            for (k, v) in entries {
                hasher.update((k.len() as u64).to_le_bytes());
                hasher.update(k.as_bytes());
                hash_canonical_value_for_unique(hasher, v);
            }
        }
    }
}

fn hash_row_unique_tuple(row: &PackedRow, fields: &[FieldId]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for fid in fields {
        let val = row.fields.get(fid).unwrap_or(&CanonicalValue::Null);
        hash_canonical_value_for_unique(&mut hasher, val);
    }
    hasher.finalize().into()
}

fn rows_equal_on_fields(a: &PackedRow, b: &PackedRow, fields: &[FieldId]) -> bool {
    fields.iter().all(|fid| {
        a.fields.get(fid).unwrap_or(&CanonicalValue::Null) == b.fields.get(fid).unwrap_or(&CanonicalValue::Null)
    })
}

fn remove_unique_hash<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    fields: &[FieldId],
    key: EntityKey,
    row: &PackedRow,
) -> Result<()> {
    let h = hash_row_unique_tuple(row, fields);
    txn.del(db, &unique_hash_key(&h, key))?;
    Ok(())
}

/// O(1)-amortized uniqueness check & index insertion for `Unordered` (`Bytes`/`List`/`Object`)
/// and `Long` (strings > 448 B / compound keys > 502 B) values, backed by exact primary-row
/// equality verification so hash collisions can never cause false conflicts.
fn check_and_insert_unique_hash<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    db: SubDbHandle,
    index_name: &str,
    fields: &[FieldId],
    key: EntityKey,
    row: &PackedRow,
) -> Result<()> {
    let h = hash_row_unique_tuple(row, fields);
    let mut prefix = [0u8; 33];
    prefix[0] = TAG_UNIQUE_HASH;
    prefix[1..33].copy_from_slice(&h);
    let mut candidates = Vec::new();
    {
        let mut cur = txn.cursor(db)?;
        let mut entry = cur.seek_ge(&prefix)?;
        while let Some((k, _)) = entry {
            if k.len() != 41 || !k.starts_with(&prefix) {
                break;
            }
            let other = EntityKey::from_be_bytes(k[33..41].try_into().expect("8"));
            if other != key {
                candidates.push(other);
            }
            entry = cur.next()?;
        }
    }
    for other in candidates {
        if let Some(other_row) = read_packed_row(txn, dbs, other)?
            && rows_equal_on_fields(row, &other_row, fields)
        {
            return Err(ElmdbError::new(ErrorCode::UniqueViolation, format!("unique index '{index_name}' violation")));
        }
    }
    txn.put(db, &unique_hash_key(&h, key), &[])?;
    Ok(())
}

/// O(1)-RAM streaming uniqueness verifier for a unique `Value` index sub-DB.
///
/// Scans `TAG_MAIN` for adjacent identical value prefixes and `TAG_UNIQUE_HASH` for hash groups
/// containing colliding primary rows, reporting violations as `IndexMismatch` without aborting.
pub fn check_unique_duplicates<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    db: SubDbHandle,
    fields: &[FieldId],
    index_id: elmdb_engine::IndexId,
    index_name: &str,
    max_mismatches: usize,
) -> Result<Vec<crate::IndexMismatch>> {
    let mut mismatches = Vec::new();
    if max_mismatches == 0 {
        return Ok(mismatches);
    }

    // 1. Scan `TAG_MAIN` for adjacent identical payload prefixes (keys are `TAG_MAIN || payload || ek(8B)`).
    {
        let mut cur = txn.cursor(db)?;
        let mut prev_prefix: Option<Vec<u8>> = None;
        let mut step = cur.seek_ge(&[TAG_MAIN])?;
        while let Some((k, _)) = step {
            if k.first() != Some(&TAG_MAIN) || mismatches.len() == max_mismatches {
                break;
            }
            if k.len() > 8 {
                let prefix = &k[..k.len() - 8];
                if prev_prefix.as_deref() == Some(prefix) {
                    mismatches.push(crate::IndexMismatch {
                        index_id,
                        index_name: index_name.to_owned(),
                        detail: "duplicate unique key in TAG_MAIN".into(),
                    });
                } else {
                    prev_prefix = Some(prefix.to_vec());
                }
            }
            step = cur.next()?;
        }
    }

    // 2. Scan `TAG_UNIQUE_HASH` (`TAG_UNIQUE_HASH || sha256(32B) || ek(8B)`) grouping by 32-byte hash.
    if mismatches.len() != max_mismatches {
        let mut cur = txn.cursor(db)?;
        let mut cur_hash: Option<[u8; 32]> = None;
        let mut group: Vec<EntityKey> = Vec::new();
        let flush_group = |group: &mut Vec<EntityKey>, mismatches: &mut Vec<crate::IndexMismatch>| -> Result<()> {
            if group.len() < 2 {
                group.clear();
                return Ok(());
            }
            let mut rows = Vec::with_capacity(group.len());
            for &ek in group.iter() {
                if let Some(r) = read_packed_row(txn, dbs, ek)? {
                    rows.push((ek, r));
                }
            }
            'outer: for i in 0..rows.len() {
                for j in (i + 1)..rows.len() {
                    if rows_equal_on_fields(&rows[i].1, &rows[j].1, fields) {
                        mismatches.push(crate::IndexMismatch {
                            index_id,
                            index_name: index_name.to_owned(),
                            detail: format!(
                                "duplicate unique value in TAG_UNIQUE_HASH ({:?} vs {:?})",
                                rows[i].0, rows[j].0
                            ),
                        });
                        if mismatches.len() == max_mismatches {
                            break 'outer;
                        }
                    }
                }
            }
            group.clear();
            Ok(())
        };

        let mut step = cur.seek_ge(&[TAG_UNIQUE_HASH])?;
        while let Some((k, _)) = step {
            if k.first() != Some(&TAG_UNIQUE_HASH) || mismatches.len() == max_mismatches {
                break;
            }
            if k.len() == 41 {
                let hash: [u8; 32] = k[1..33].try_into().expect("32");
                let ek = EntityKey::from_be_bytes(k[33..41].try_into().expect("8"));
                if cur_hash != Some(hash) {
                    flush_group(&mut group, &mut mismatches)?;
                    cur_hash = Some(hash);
                }
                group.push(ek);
            }
            step = cur.next()?;
        }
        flush_group(&mut group, &mut mismatches)?;
    }

    Ok(mismatches)
}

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
fn next_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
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

fn has_aux_partition<R: KvRead>(txn: &R, db: SubDbHandle, tag: u8) -> Result<bool> {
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

fn scan_aux_partition<R: KvRead>(txn: &R, db: SubDbHandle, tag: u8) -> Result<Vec<EntityKey>> {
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

fn scan_range_inner<R: KvRead, F>(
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

fn scan_prefix_string_inner<R: KvRead, F>(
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
    start_inc: Vec<u8>,
    end_exc: Vec<u8>,
    /// Optional exact initial seek key set by `skip_offset` (`<= 511 B` even in reverse mode).
    start_override: Option<Vec<u8>>,
    reverse: bool,
    started: bool,
    has_yielded: bool,
    done: bool,
    last_key: Vec<u8>,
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

    fn pull_entries<R: KvRead, F>(&mut self, txn: &R, db: SubDbHandle, demand: usize, mut on_entry: F) -> Result<usize>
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

#[cfg(test)]
mod phase2_unit_tests {
    use super::*;

    #[test]
    fn decode_compound_columns_roundtrips_all_scalar_hints() {
        let vals = [
            CanonicalValue::Bool(true),
            CanonicalValue::Int(i64::MIN + 3),
            CanonicalValue::Timestamp { ms: -123_456, ns: 987_654_321 },
            CanonicalValue::EntityRef(0x0102_0304_0506_0708),
            CanonicalValue::String("a\0b\0c".into()),
            CanonicalValue::DanglingRef("ext-99".into()),
        ];
        let refs: Vec<&CanonicalValue> = vals.iter().collect();
        let ValueKeyClass::Indexed(payload) = encode_compound_values(&refs) else {
            panic!("expected Indexed");
        };

        assert_eq!(decode_compound_column(&payload, 0, ValueDecodeHint::Bool).unwrap(), Some(vals[0].clone()));
        assert_eq!(decode_compound_column(&payload, 1, ValueDecodeHint::Int).unwrap(), Some(vals[1].clone()));
        assert_eq!(decode_compound_column(&payload, 2, ValueDecodeHint::Timestamp).unwrap(), Some(vals[2].clone()));
        assert_eq!(decode_compound_column(&payload, 3, ValueDecodeHint::Ref).unwrap(), Some(vals[3].clone()));
        assert_eq!(decode_compound_column(&payload, 4, ValueDecodeHint::String).unwrap(), Some(vals[4].clone()));
        assert_eq!(decode_compound_column(&payload, 5, ValueDecodeHint::Ref).unwrap(), Some(vals[5].clone()));
        // Hint mismatch returns Ok(None) cleanly without error.
        assert_eq!(decode_compound_column(&payload, 0, ValueDecodeHint::Int).unwrap(), None);
        // Numeric pair decoder round-trips exact i64 > 2^53.
        let (hi, delta) = decode_compound_numeric_pair(&payload, 1).unwrap().unwrap();
        assert_eq!((hi as i128) + i128::from(delta), i128::from(i64::MIN + 3));
        assert_eq!(decode_compound_numeric_pair(&payload, 0).unwrap(), None);
    }

    #[test]
    fn compute_compound_bounds_handles_ranges_prefixes_and_empty_cases() {
        let p0 = CanonicalValue::String("t01".into());
        let lo = CanonicalValue::Int(10);
        let hi = CanonicalValue::Int(20);

        let CompoundBounds::Range(s1, e1) =
            compute_compound_bounds(&[&p0], TrailingBound::Range { low: Some((&lo, true)), high: Some((&hi, false)) })
        else {
            panic!("expected Range");
        };
        assert!(s1 < e1);

        // Inverted range is Empty.
        assert_eq!(
            compute_compound_bounds(&[&p0], TrailingBound::Range { low: Some((&hi, true)), high: Some((&lo, true)) }),
            CompoundBounds::Empty
        );
        // Exclusive equal bounds are Empty.
        assert_eq!(
            compute_compound_bounds(&[&p0], TrailingBound::Range { low: Some((&lo, false)), high: Some((&lo, true)) }),
            CompoundBounds::Empty
        );
        // Cross-type bounds (Int vs String -> distinct PART_* tags) are Empty.
        let s_hi = CanonicalValue::String("z".into());
        assert_eq!(
            compute_compound_bounds(&[&p0], TrailingBound::Range { low: Some((&lo, true)), high: Some((&s_hi, true)) }),
            CompoundBounds::Empty
        );
        // Null prefix is Unindexable.
        assert_eq!(compute_compound_bounds(&[&CanonicalValue::Null], TrailingBound::None), CompoundBounds::Unindexable);
        // StartsWith with NUL byte produces valid non-empty range with exact 0x00 0xFF escaping.
        let CompoundBounds::Range(sp_s, sp_e) = compute_compound_bounds(&[], TrailingBound::StartsWith("a\0b")) else {
            panic!("expected StartsWith Range");
        };
        assert_eq!(sp_s, vec![TAG_MAIN, PART_STRING, b'a', 0x00, 0xFF, b'b']);
        assert!(sp_s < sp_e);

        // Exact boundary: `prefix.len() + high_buf.len() == 503` must remain Range (not Unindexable).
        let p400 = CanonicalValue::String("p".repeat(400)); // prefix len = 1 + (1 + 400 + 2) = 404
        let h96 = CanonicalValue::String("h".repeat(96)); // buf len = 1 + 96 + 2 = 99 -> 404 + 99 = 503
        assert!(matches!(
            compute_compound_bounds(&[&p400], TrailingBound::Range { low: None, high: Some((&h96, true)) }),
            CompoundBounds::Range(_, _)
        ));

        // Exact boundary: `StartsWith` of length `MAX_INDEXED_STRING` must remain Range (not Empty).
        let max_prefix = "x".repeat(MAX_INDEXED_STRING);
        assert!(matches!(
            compute_compound_bounds(&[], TrailingBound::StartsWith(&max_prefix)),
            CompoundBounds::Range(_, _)
        ));
    }

    #[test]
    fn value_part_decoders_and_skip_exact_boundaries() {
        // `i = 1`: `i + 2 = 3 != i * 2 = 2`.
        assert_eq!(decode_order_preserving_bytes(b"a\0\0").unwrap(), (b"a".to_vec(), 3));

        // Exact-length and truncated checks for `skip_value_part`.
        let num_exact = [PART_NUMERIC; 1 + NUMERIC_INDEX_KEY_LEN];
        assert_eq!(skip_value_part(&num_exact).unwrap(), 1 + NUMERIC_INDEX_KEY_LEN);
        assert!(skip_value_part(&num_exact[..NUMERIC_INDEX_KEY_LEN]).is_err());

        let ts_exact = [PART_TIMESTAMP; 13];
        assert_eq!(skip_value_part(&ts_exact).unwrap(), 13);
        assert!(skip_value_part(&ts_exact[..12]).is_err());

        let ref_exact = [PART_ENTITY_REF; 9];
        assert_eq!(skip_value_part(&ref_exact).unwrap(), 9);
        assert!(skip_value_part(&ref_exact[..7]).is_err());

        // Exact-length and truncated checks for `decode_value_part_with_hint`.
        assert_eq!(
            decode_value_part_with_hint(&[PART_BOOL, 1], ValueDecodeHint::Bool).unwrap(),
            (Some(CanonicalValue::Bool(true)), 2)
        );
        let mut num_buf = Vec::new();
        assert_eq!(encode_value_part(&CanonicalValue::Int(42), &mut num_buf), ValuePartStatus::Ok);
        assert_eq!(
            decode_value_part_with_hint(&num_buf, ValueDecodeHint::Int).unwrap(),
            (Some(CanonicalValue::Int(42)), 1 + NUMERIC_INDEX_KEY_LEN)
        );
        assert!(decode_value_part_with_hint(&[PART_TIMESTAMP, 0, 0, 0, 0], ValueDecodeHint::Timestamp).is_err());
        // Exact 13-byte positive timestamp roundtrip (kills `<` -> `<=` at line 239 and `^` -> `|` at line 243).
        let mut ts_buf = Vec::new();
        let ts_val = CanonicalValue::Timestamp { ms: 1_700_000_000_000, ns: 42 };
        assert_eq!(encode_value_part(&ts_val, &mut ts_buf), ValuePartStatus::Ok);
        assert_eq!(ts_buf.len(), 13);
        assert_eq!(decode_value_part_with_hint(&ts_buf, ValueDecodeHint::Timestamp).unwrap(), (Some(ts_val), 13));

        // Exact-length, truncated, and consumed-length checks (kills lines 132, 163, 188, 190, 232, 248, 258, 264, 294).
        assert!(decode_order_preserving_bytes(&[b'a', 0x00]).is_err());
        assert!(skip_value_part(&[PART_BOOL]).is_err());
        assert_eq!(skip_value_part(&[PART_BOOL, 1]).unwrap(), 2);
        assert!(skip_value_part(&[PART_STRING, b'a']).is_err());
        assert!(skip_value_part(&[PART_STRING, b'a', 0x00]).is_err());
        assert!(decode_value_part_with_hint(&[PART_NUMERIC; 10], ValueDecodeHint::Int).is_err());
        assert!(decode_compound_numeric_pair(&[PART_NUMERIC; 10], 0).is_err());
        assert!(decode_value_part_with_hint(&[PART_ENTITY_REF; 8], ValueDecodeHint::Ref).is_err());
        let ref_9 = [PART_ENTITY_REF, 0, 0, 0, 0, 0, 0, 0, 7];
        assert_eq!(
            decode_value_part_with_hint(&ref_9, ValueDecodeHint::Ref).unwrap(),
            (Some(CanonicalValue::EntityRef(7)), 9)
        );
        let mut s_buf = Vec::new();
        assert_eq!(encode_value_part(&CanonicalValue::String("abc".into()), &mut s_buf), ValuePartStatus::Ok);
        assert_eq!(
            decode_value_part_with_hint(&s_buf, ValueDecodeHint::String).unwrap(),
            (Some(CanonicalValue::String("abc".into())), 6)
        );
        let mut dr_buf = Vec::new();
        assert_eq!(encode_value_part(&CanonicalValue::DanglingRef("abc".into()), &mut dr_buf), ValuePartStatus::Ok);
        assert_eq!(
            decode_value_part_with_hint(&dr_buf, ValueDecodeHint::Ref).unwrap(),
            (Some(CanonicalValue::DanglingRef("abc".into())), 6)
        );

        // `compute_compound_bounds` exact 503-byte boundaries (kills lines 1087, 1105, 1115, 1184).
        let s246 = CanonicalValue::String("a".repeat(246));
        let s250 = CanonicalValue::String("b".repeat(250));
        let s260 = CanonicalValue::String("c".repeat(260));
        let s300 = CanonicalValue::String("d".repeat(300));
        // `prefix.len() = 1 + (1+250+2) + (1+246+2) = 503` exact -> Range; `> 503` -> Unindexable.
        assert!(matches!(compute_compound_bounds(&[&s250, &s246], TrailingBound::None), CompoundBounds::Range(_, _)));
        assert_eq!(compute_compound_bounds(&[&s300, &s300], TrailingBound::None), CompoundBounds::Unindexable);
        // Trailing Range `low`/`high`: `254 + 249 = 503` exact -> Range; `> 503` -> Unindexable.
        assert!(matches!(
            compute_compound_bounds(
                &[&s250],
                TrailingBound::Range { low: Some((&s246, true)), high: Some((&s246, true)) }
            ),
            CompoundBounds::Range(_, _)
        ));
        assert_eq!(
            compute_compound_bounds(&[&s260], TrailingBound::Range { low: Some((&s260, true)), high: None }),
            CompoundBounds::Unindexable
        );
        assert_eq!(
            compute_compound_bounds(&[&s260], TrailingBound::Range { low: None, high: Some((&s260, true)) }),
            CompoundBounds::Unindexable
        );
        // Trailing StartsWith: `254 + 1 + 248 = 503` exact -> Range; `> 503` -> Empty.
        let p248 = "e".repeat(248);
        let p260 = "f".repeat(260);
        assert!(matches!(
            compute_compound_bounds(&[&s250], TrailingBound::StartsWith(&p248)),
            CompoundBounds::Range(_, _)
        ));
        assert_eq!(compute_compound_bounds(&[&s260], TrailingBound::StartsWith(&p260)), CompoundBounds::Empty);
    }

    #[test]
    fn probe_range_cardinality_and_scan_string_keys_guided_boundaries() {
        use elmdb_sim::{SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvStore, KvWrite};

        let store = SimKvStore::new(SimKvConfig::default());
        let mut rw = store.begin_write().unwrap();
        let db = rw.open_subdb("vidx_probe_test", DbFlags::DEFAULT).unwrap();
        for i in 0u64..5 {
            let ValueKeyClass::Indexed(p) = encode_compound_values(&[&CanonicalValue::String(format!("s{i}"))]) else {
                panic!("indexed");
            };
            insert_posting(&mut rw, db, &p, EntityKey(i + 1), format!("e{i}").as_bytes(), false, "vidx_probe_test")
                .unwrap();
        }
        // Add a `PART_DANGLING_REF` entry (`[TAG_MAIN, 0x06, ...]`) directly after `PART_STRING` (`0x05`)
        // to test `k[0] == TAG_MAIN && k[1] != PART_STRING` (kills second `|| -> &&` in `scan_string_keys_guided`).
        let ValueKeyClass::Indexed(dr) = encode_compound_values(&[&CanonicalValue::DanglingRef("dangling".into())])
        else {
            panic!("indexed");
        };
        insert_posting(&mut rw, db, &dr, EntityKey(99), b"e99", false, "vidx_probe_test").unwrap();
        rw.commit().unwrap();

        let ro = store.begin_read().unwrap();
        // Empty range (`start_inc >= end_exc`) with `max_probe_keys > 0` returns `(0, true)`,
        // while valid range with `max_probe_keys == 0` returns `(0, false)` (kills 1486 `|| -> &&` & 1487 `>= -> <`).
        assert_eq!(
            probe_range_cardinality(&ro, db, &[TAG_MAIN, PART_STRING], &[TAG_MAIN, PART_STRING], 4).unwrap(),
            (0, true)
        );
        assert_eq!(
            probe_range_cardinality(&ro, db, &[TAG_MAIN, PART_STRING], &[TAG_MAIN, PART_STRING + 1], 0).unwrap(),
            (0, false)
        );
        // `max_probe_keys = 2` on 5 distinct keys must stop early (`exact == false`, kills `+=` -> `*=`).
        let (count, exact) =
            probe_range_cardinality(&ro, db, &[TAG_MAIN, PART_STRING], &[TAG_MAIN, PART_STRING + 1], 2).unwrap();
        assert!(!exact, "probe must stop after max_probe_keys=2");
        assert_eq!(count, 2);

        let hits = scan_string_keys_guided(&ro, db, |_s| Ok(GuidedAction::Accept(1.0))).unwrap();
        assert_eq!(hits.len(), 5, "DanglingRef partition must not be scanned as PART_STRING");
        drop(ro);

        // Second sub-DB with ONLY a string key + raw `[0x05, PART_STRING, 0xFF]` (invalid UTF-8)
        // so `k[0] != TAG_MAIN && k[1] == PART_STRING` kills first `|| -> &&` in `scan_string_keys_guided`!
        let mut rw2 = store.begin_write().unwrap();
        let db2 = rw2.open_subdb("vidx_probe_test2", DbFlags::DEFAULT).unwrap();
        let ValueKeyClass::Indexed(p0) = encode_compound_values(&[&CanonicalValue::String("only".into())]) else {
            panic!("indexed");
        };
        insert_posting(&mut rw2, db2, &p0, EntityKey(1), b"only-1", false, "vidx_probe_test2").unwrap();
        rw2.put(db2, &[0x05, PART_STRING, 0xFF, 0x00, 0x00], &[0u8; 4]).unwrap();
        rw2.commit().unwrap();

        let ro2 = store.begin_read().unwrap();
        let hits2 = scan_string_keys_guided(&ro2, db2, |_s| Ok(GuidedAction::Accept(1.0))).unwrap();
        assert_eq!(hits2, vec![(EntityKey(1), 1.0)]);
        assert_eq!(count_without_keys(&ro2, db2).unwrap(), 0);
        drop(ro2);

        // `count_without_keys` with 2 TAG_WITHOUT keys + 1 TAG_MAIN key (kills lines 835, 842, 845).
        let mut rw2b = store.begin_write().unwrap();
        let mut wk1 = vec![TAG_WITHOUT];
        wk1.extend_from_slice(&EntityKey(10).to_be_bytes());
        let mut wk2 = vec![TAG_WITHOUT];
        wk2.extend_from_slice(&EntityKey(20).to_be_bytes());
        rw2b.put(db2, &wk1, &[]).unwrap();
        rw2b.put(db2, &wk2, &[]).unwrap();
        rw2b.commit().unwrap();
        let ro2b = store.begin_read().unwrap();
        assert_eq!(count_without_keys(&ro2b, db2).unwrap(), 2);
        drop(ro2b);

        // Third sub-DB: corrupt 2-byte `[TAG_MAIN, PART_STRING]` key kills `< -> ==` and `< -> <=` at line 1534!
        let mut rw3 = store.begin_write().unwrap();
        let db3 = rw3.open_subdb("vidx_probe_test3", DbFlags::DEFAULT).unwrap();
        rw3.put(db3, &[TAG_MAIN, PART_STRING], &[0u8; 4]).unwrap();
        rw3.commit().unwrap();
        let ro3 = store.begin_read().unwrap();
        assert_eq!(
            scan_string_keys_guided(&ro3, db3, |_| Ok(GuidedAction::Accept(1.0))).unwrap_err().code,
            ErrorCode::Corrupted
        );
        drop(ro3);

        // Fourth sub-DB: `GuidedAction::SeekTo` forward jump (skipping `"ab"`), embedded NUL (`"b\0c"`),
        // backward seek (`"a"` -> `cur.next()`), and >503-byte target truncation (kills 1553, 1559, 1565)!
        let mut rw4 = store.begin_write().unwrap();
        let db4 = rw4.open_subdb("vidx_probe_test4", DbFlags::DEFAULT).unwrap();
        for (i, s) in ["aa", "ab", "az", "b\0c", "zz"].into_iter().enumerate() {
            let ValueKeyClass::Indexed(p) = encode_compound_values(&[&CanonicalValue::String(s.into())]) else {
                panic!("indexed");
            };
            insert_posting(&mut rw4, db4, &p, EntityKey((i + 1) as u64), b"", false, "vidx_probe_test4").unwrap();
        }
        rw4.commit().unwrap();
        let ro4 = store.begin_read().unwrap();
        let mut visited = Vec::new();
        let hits4 = scan_string_keys_guided(&ro4, db4, |s| {
            visited.push(s.to_string());
            match s {
                "aa" => Ok(GuidedAction::SeekTo(b"az".to_vec())),
                "az" => Ok(GuidedAction::SeekTo(b"b\0c".to_vec())),
                "b\0c" => Ok(GuidedAction::SeekTo(b"a".to_vec())), // backward -> must use cur.next() to "zz"
                "zz" => Ok(GuidedAction::SeekTo(vec![b'z'; 600])), // >503 bytes -> breaks cleanly at cap
                _ => Ok(GuidedAction::Accept(1.0)),
            }
        })
        .unwrap();
        assert!(hits4.is_empty());
        assert_eq!(visited, vec!["aa", "az", "b\0c", "zz"], "SeekTo must skip \"ab\", handle NUL, and advance cleanly");
    }

    #[test]
    fn value_index_chunk_cursor_next_covered_tracks_buf_pos_and_is_done() {
        use elmdb_sim::{SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvStore, KvWrite};

        let store = SimKvStore::new(SimKvConfig::default());
        let mut rw = store.begin_write().unwrap();
        let db = rw.open_subdb("vidx_cov_test", DbFlags::DEFAULT).unwrap();
        let ValueKeyClass::Indexed(payload) = encode_compound_values(&[&CanonicalValue::Int(7)]) else {
            panic!("indexed");
        };
        for k in 1u64..=3 {
            insert_posting(&mut rw, db, &payload, EntityKey(k), format!("ext-{k}").as_bytes(), false, "vidx_cov_test")
                .unwrap();
        }
        rw.commit().unwrap();

        let ro = store.begin_read().unwrap();
        let mut cur = ValueIndexChunkCursor::new(vec![TAG_MAIN], vec![TAG_MAIN + 1], false);
        assert!(!cur.is_done());

        // Pre-populate `out` with 1 sentinel entry so `start_len > 0` tests `out.len() - start_len`.
        let mut out = vec![(EntityKey(999), Vec::new())];
        let n1 = cur.next_covered(&ro, db, 1, &mut out).unwrap();
        assert_eq!(n1, 1);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].0, EntityKey(1));
        assert!(!cur.is_done());

        // Pull remaining 2 entries with `demand = 5 > buf.len() - buf_pos` (kills `-` -> `+` at line 1279!).
        let n2 = cur.next_covered(&ro, db, 5, &mut out).unwrap();
        assert_eq!(n2, 2);
        assert_eq!(out.len(), 4);
        assert_eq!(out[2].0, EntityKey(2));
        assert_eq!(out[3].0, EntityKey(3));

        // Exhausting cursor flips `is_done()` to true.
        assert_eq!(cur.next_covered(&ro, db, 4, &mut out).unwrap(), 0);
        assert!(cur.is_done());

        // Same boundary checks for `next_keys` with pre-populated `out` (`start_len == 2`, kills lines 1253-1265!).
        let mut kcur = ValueIndexChunkCursor::new(vec![TAG_MAIN], vec![TAG_MAIN + 1], false);
        assert_eq!(kcur.last_entry(), None);
        let mut kout = vec![EntityKey(998), EntityKey(999)];
        assert_eq!(kcur.next_keys(&ro, db, 1, &mut kout).unwrap(), 1);
        assert_eq!(kout.len(), 3);
        assert_eq!(kcur.next_keys(&ro, db, 5, &mut kout).unwrap(), 2);
        assert_eq!(kout, vec![EntityKey(998), EntityKey(999), EntityKey(1), EntityKey(2), EntityKey(3)]);
        assert_eq!(kcur.next_keys(&ro, db, 4, &mut kout).unwrap(), 0);
        assert!(kcur.is_done());

        // Regression M2: fallback `skip_offset` must leave `last_entry() == None` until a post-offset
        // entry is actually yielded (matching the `rank`/`select` fast path identically).
        let mut scur = ValueIndexChunkCursor::new(vec![TAG_MAIN], vec![TAG_MAIN + 1], false);
        scur.skip_offset(&ro, db, 3).unwrap();
        assert_eq!(scur.last_entry(), None, "skipped entries must not appear as last_entry()");
        let mut sout = Vec::new();
        assert_eq!(scur.next_keys(&ro, db, 4, &mut sout).unwrap(), 0);
        assert_eq!(scur.last_entry(), None);

        let mut scur2 = ValueIndexChunkCursor::new(vec![TAG_MAIN], vec![TAG_MAIN + 1], true);
        scur2.skip_offset(&ro, db, 1).unwrap();
        assert_eq!(scur2.last_entry(), None);
        let mut sout2 = Vec::new();
        assert_eq!(scur2.next_keys(&ro, db, 1, &mut sout2).unwrap(), 1);
        assert_eq!(sout2, vec![EntityKey(2)]);
        assert_eq!(scur2.last_entry().map(|(ek, _)| ek), Some(EntityKey(2)));
    }

    #[test]
    fn stack3_unique_hash_apply_delta_collision_and_all_value_variants() {
        use elmdb_engine::{RowHeader, SystemDbs, TypeId};
        use elmdb_sim::{SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvStore};
        use std::collections::BTreeMap;

        // 1. `hash_canonical_value_for_unique` exercises every `CanonicalValue` variant & Int/Float parity!
        let h_of = |v: &CanonicalValue| {
            let mut h = Sha256::new();
            hash_canonical_value_for_unique(&mut h, v);
            let out: [u8; 32] = h.finalize().into();
            out
        };
        assert_eq!(h_of(&CanonicalValue::Int(5)), h_of(&CanonicalValue::Float(5.0)));
        assert_ne!(h_of(&CanonicalValue::Null), h_of(&CanonicalValue::Bool(false)));
        assert_ne!(h_of(&CanonicalValue::Bool(false)), h_of(&CanonicalValue::Bool(true)));
        assert_ne!(h_of(&CanonicalValue::Float(f64::NAN)), h_of(&CanonicalValue::Float(1.0)));
        assert_ne!(
            h_of(&CanonicalValue::Timestamp { ms: 100, ns: 1 }),
            h_of(&CanonicalValue::Timestamp { ms: 100, ns: 2 })
        );
        assert_ne!(h_of(&CanonicalValue::EntityRef(7)), h_of(&CanonicalValue::Int(7)));
        assert_ne!(h_of(&CanonicalValue::DanglingRef("a".into())), h_of(&CanonicalValue::String("a".into())));
        assert_ne!(h_of(&CanonicalValue::Bytes(vec![1, 2])), h_of(&CanonicalValue::String("\x01\x02".into())));
        assert_ne!(
            h_of(&CanonicalValue::Array(vec![CanonicalValue::String("ab".into()), CanonicalValue::String("c".into())])),
            h_of(&CanonicalValue::Array(vec![CanonicalValue::String("a".into()), CanonicalValue::String("bc".into())]))
        );

        // 2. Direct `apply_delta` on unique `Long -> Long` & `Unordered -> Unordered` (non-short-circuit!)
        //    + `remove_row` freeing a unique `Long` string + synthetic `TAG_UNIQUE_HASH` collision proving
        //    `rows_equal_on_fields` rejects false hash-prefix collisions!
        let store = SimKvStore::new(SimKvConfig::default());
        let mut txn = store.begin_write().unwrap();
        let dbs = SystemDbs::open_or_create(&mut txn).unwrap();
        let db = txn.open_subdb("idx_uniq_test", DbFlags::DEFAULT).unwrap();
        let fid = FieldId(1);
        let spec = ValueIndexSpec {
            db,
            index_name: "u_test",
            fields: &[fid],
            unique: true,
            store_ext_id: true,
            include: &[],
            preview_field: None,
        };

        let mk_row = |ext: &str, v: CanonicalValue| PackedRow {
            header: RowHeader::new(TypeId(1), 1, ext.into(), 1, 1, 1, 0),
            fields: BTreeMap::from([(fid, v)]),
            extra: BTreeMap::new(),
        };
        let store_row = |txn: &mut <SimKvStore as KvStore>::RwTxn, ek: EntityKey, row: &PackedRow| {
            let enc = elmdb_engine::row::encode_row(row).unwrap();
            for (bfid, b) in enc.blobs {
                txn.put(dbs.blobs, &elmdb_engine::row::blob_key(ek, bfid), &b).unwrap();
            }
            txn.put(dbs.entities, &ek.to_ne_bytes(), &enc.row_bytes).unwrap();
        };

        let long_a = "A".repeat(500);
        let long_b = "B".repeat(500);
        let r1_a = mk_row("r1", CanonicalValue::String(long_a.clone()));
        let r2_b = mk_row("r2", CanonicalValue::String(long_b.clone()));
        store_row(&mut txn, EntityKey(1), &r1_a);
        store_row(&mut txn, EntityKey(2), &r2_b);
        apply_delta(&mut txn, &dbs, spec, EntityKey(1), None, Some(&r1_a)).unwrap();
        apply_delta(&mut txn, &dbs, spec, EntityKey(2), None, Some(&r2_b)).unwrap();

        // Direct `apply_delta` Long -> Long colliding with r2 fails UniqueViolation!
        let r1_b = mk_row("r1", CanonicalValue::String(long_b.clone()));
        assert_eq!(
            apply_delta(&mut txn, &dbs, spec, EntityKey(1), Some(&r1_a), Some(&r1_b)).unwrap_err().code,
            ErrorCode::UniqueViolation
        );
        // Updating r1 to `long_c` removes old `long_a` hash so r3 can now take `long_a`!
        let r1_c = mk_row("r1", CanonicalValue::String("C".repeat(500)));
        store_row(&mut txn, EntityKey(1), &r1_c);
        apply_delta(&mut txn, &dbs, spec, EntityKey(1), Some(&r1_a), Some(&r1_c)).unwrap();
        let r3_a = mk_row("r3", CanonicalValue::String(long_a));
        store_row(&mut txn, EntityKey(3), &r3_a);
        apply_delta(&mut txn, &dbs, spec, EntityKey(3), None, Some(&r3_a)).unwrap();

        // Direct `apply_delta` Unordered -> Unordered colliding fails, non-colliding succeeds!
        let u1 = mk_row("u1", CanonicalValue::Bytes(vec![1, 2]));
        let u2 = mk_row("u2", CanonicalValue::Bytes(vec![3, 4]));
        store_row(&mut txn, EntityKey(4), &u1);
        store_row(&mut txn, EntityKey(5), &u2);
        apply_delta(&mut txn, &dbs, spec, EntityKey(4), None, Some(&u1)).unwrap();
        apply_delta(&mut txn, &dbs, spec, EntityKey(5), None, Some(&u2)).unwrap();
        assert_eq!(
            apply_delta(&mut txn, &dbs, spec, EntityKey(4), Some(&u1), Some(&u2)).unwrap_err().code,
            ErrorCode::UniqueViolation
        );

        // Synthetic hash-collision test: inject a fake `TAG_UNIQUE_HASH` pointing to `EntityKey(5)` (`[3,4]`)
        // under the exact hash of `[9, 9]` -> inserting `EntityKey(6)` with `[9, 9]` MUST succeed because
        // `rows_equal_on_fields` compares actual primary rows!
        let u6 = mk_row("u6", CanonicalValue::Bytes(vec![9, 9]));
        let fake_hash = hash_row_unique_tuple(&u6, &[fid]);
        txn.put(db, &unique_hash_key(&fake_hash, EntityKey(5)), &[]).unwrap();
        store_row(&mut txn, EntityKey(6), &u6);
        insert_row(&mut txn, &dbs, spec, EntityKey(6), Some(&u6)).unwrap();
    }

    #[test]
    fn value_index_chunk_cursor_keyset_seek_inline_and_bucketed_asc_desc() {
        use elmdb_engine::{RowHeader, SystemDbs, TypeId};
        use elmdb_sim::{SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvStore, KvWrite};
        use std::collections::BTreeMap;

        let store = SimKvStore::new(SimKvConfig::default());
        let mut txn = store.begin_write().unwrap();
        let dbs = SystemDbs::open_or_create(&mut txn).unwrap();
        let db = txn.open_subdb("idx_keyset", DbFlags::DEFAULT).unwrap();
        let fid = FieldId(1);
        let spec = ValueIndexSpec {
            db,
            index_name: "idx_keyset",
            fields: &[fid],
            unique: false,
            store_ext_id: true,
            include: &[],
            preview_field: None,
        };

        let mk_row = |id: &str, v: i64| PackedRow {
            header: RowHeader::new(TypeId(1), 1, id.into(), 1, 1, 1, 0),
            fields: BTreeMap::from([(fid, CanonicalValue::Int(v))]),
            extra: BTreeMap::new(),
        };

        // Value 10: inline duplicates (3 keys: 1, 5, 9).
        // Value 20: bucketed duplicates (300 keys > INLINE_POSTING_LIMIT = 256) spanning
        //           bucket 0 (keys 10..110), bucket 2 (keys 520..620), and bucket 3 (keys 780..880),
        //           with bucket 1 intentionally absent to test gap-bucket seeks!
        // Value 30: inline duplicates (2 keys: 1000, 1005).
        let mut expected_asc: Vec<(i64, EntityKey)> = Vec::new();
        for &ek_u64 in &[1u64, 5, 9] {
            let ek = EntityKey(ek_u64);
            let r = mk_row(&format!("a{ek_u64}"), 10);
            insert_row(&mut txn, &dbs, spec, ek, Some(&r)).unwrap();
            expected_asc.push((10, ek));
        }
        for ek_u64 in (10u64..110).chain(520u64..620).chain(780u64..880) {
            let ek = EntityKey(ek_u64);
            let r = mk_row(&format!("b{ek_u64}"), 20);
            insert_row(&mut txn, &dbs, spec, ek, Some(&r)).unwrap();
            expected_asc.push((20, ek));
        }
        for &ek_u64 in &[1000u64, 1005] {
            let ek = EntityKey(ek_u64);
            let r = mk_row(&format!("c{ek_u64}"), 30);
            insert_row(&mut txn, &dbs, spec, ek, Some(&r)).unwrap();
            expected_asc.push((30, ek));
        }
        txn.commit().unwrap();

        let rtxn = store.begin_read().unwrap();
        let ValueKeyClass::Indexed(enc20) = encode_compound_values(&[&CanonicalValue::Int(20)]) else {
            panic!("expected indexed");
        };
        assert_eq!(
            rtxn.get(db, &main_entity_key(&enc20, EntityKey(10))).unwrap().as_deref(),
            Some(b"b10".as_slice()),
            "value 20 entry must carry ext_id when store_ext_id=true"
        );

        let drain_after = |val: i64, after_ek: EntityKey, reverse: bool| -> Vec<EntityKey> {
            let ValueKeyClass::Indexed(enc) = encode_compound_values(&[&CanonicalValue::Int(val)]) else {
                panic!("expected indexed");
            };
            let mut cur = ValueIndexChunkCursor::new_after_value(&enc, after_ek, reverse);
            let mut out = Vec::new();
            let mut tmp = Vec::new();
            while cur.next_keys(&rtxn, db, 17, &mut tmp).unwrap() > 0 {
                out.extend_from_slice(&tmp);
                tmp.clear();
            }
            out
        };

        let ref_after = |val: i64, after_ek: EntityKey, reverse: bool| -> Vec<EntityKey> {
            let mut v = expected_asc.clone();
            if reverse {
                v.reverse();
            }
            v.into_iter()
                .filter(|&(x, ek)| if !reverse { (x, ek) > (val, after_ek) } else { (x, ek) < (val, after_ek) })
                .map(|(_, ek)| ek)
                .collect()
        };

        let probes: &[(i64, u64)] = &[
            (5, 0),         // before all values
            (10, 0),        // inline exact value, before first key
            (10, 1),        // inline exact key (first)
            (10, 5),        // inline exact key (middle)
            (10, 9),        // inline exact key (last -> advances to next value)
            (10, 50),       // inline past last key
            (15, 100),      // nonexistent value between 10 and 20
            (20, 0),        // bucketed exact value, key 0 (tests checked_sub(1) None in Desc!)
            (20, 10),       // bucketed first key of bucket 0
            (20, 55),       // bucketed middle of bucket 0
            (20, 109),      // bucketed last key of bucket 0 (tests empty-bucket loop in Asc!)
            (20, 255),      // bucketed offset 255 -> skips directly to bucket 1+
            (20, 300),      // bucketed gap bucket 1 (nonexistent -> tests k != seek in Desc!)
            (20, 520),      // bucketed first key of bucket 2 (tests empty-bucket loop in Desc!)
            (20, 570),      // bucketed middle of bucket 2
            (20, 619),      // bucketed last key of bucket 2 (tests crossing to bucket 3 in Asc!)
            (20, 780),      // bucketed first key of bucket 3
            (20, 830),      // bucketed middle of bucket 3
            (20, 879),      // bucketed last key of bucket 3
            (20, 900),      // bucketed past all buckets (tests seek_ge == None / last in Desc!)
            (20, u64::MAX), // bucketed u64::MAX (tests checked_add(1) None in Asc!)
            (30, 1000),     // last value inline exact
            (30, 1005),     // very last entry
            (40, 9999),     // past all values
        ];

        for &(val, ek_u64) in probes {
            let ek = EntityKey(ek_u64);
            assert_eq!(
                drain_after(val, ek, false),
                ref_after(val, ek, false),
                "Asc keyset mismatch at ({val}, {ek_u64})"
            );
            assert_eq!(
                drain_after(val, ek, true),
                ref_after(val, ek, true),
                "Desc keyset mismatch at ({val}, {ek_u64})"
            );
        }
    }

    #[test]
    fn is_single_value_indexable_matches_encode_compound_values_exactly() {
        let mut s_448_51_nuls = "a".repeat(448 - 51);
        s_448_51_nuls.push_str(&"\0".repeat(51)); // 448 + 51 + 3 = 502 (exact fit!)
        let mut s_448_52_nuls = "a".repeat(448 - 52);
        s_448_52_nuls.push_str(&"\0".repeat(52)); // 448 + 52 + 3 = 503 (overflow!)
        let samples: Vec<CanonicalValue> = vec![
            CanonicalValue::Null,
            CanonicalValue::Bool(false),
            CanonicalValue::Bool(true),
            CanonicalValue::Int(-1),
            CanonicalValue::Int(i64::MAX),
            CanonicalValue::Float(0.0),
            CanonicalValue::Float(f64::NAN),
            CanonicalValue::Float(f64::INFINITY),
            CanonicalValue::Float(f64::NEG_INFINITY),
            CanonicalValue::Timestamp { ms: 1_000, ns: 99 },
            CanonicalValue::EntityRef(42),
            CanonicalValue::Bytes(vec![1, 2, 3]),
            CanonicalValue::Array(vec![]),
            CanonicalValue::Object(Default::default()),
            CanonicalValue::String("".into()),
            CanonicalValue::String("x".repeat(MAX_INDEXED_STRING)),
            CanonicalValue::String("x".repeat(MAX_INDEXED_STRING + 1)),
            CanonicalValue::String("\0".repeat(249)), // 249 + 249 + 3 = 501 <= 502
            CanonicalValue::String("\0".repeat(250)), // 250 + 250 + 3 = 503 > 502
            CanonicalValue::String(s_448_51_nuls.clone()),
            CanonicalValue::String(s_448_52_nuls.clone()),
            CanonicalValue::DanglingRef("x".repeat(MAX_INDEXED_STRING)),
            CanonicalValue::DanglingRef("x".repeat(MAX_INDEXED_STRING + 1)),
            CanonicalValue::DanglingRef(s_448_51_nuls),
            CanonicalValue::DanglingRef(s_448_52_nuls),
        ];
        for v in &samples {
            let expected = matches!(encode_compound_values(&[v]), ValueKeyClass::Indexed(_));
            assert_eq!(is_single_value_indexable(v), expected, "mismatch for {v:?}");
        }

        // Exact `classify_row` boundary at `MAX_VALUE_INDEX_PAYLOAD_BYTES` (502 ok, 503 & 504 Long):
        // kills `buf.len() > MAX_VALUE_INDEX_PAYLOAD_BYTES` (`>` -> `>=` and `>` -> `==`).
        let mk_pair_row = |a_len: usize, b_len: usize| {
            let mut fields = std::collections::BTreeMap::new();
            fields.insert(FieldId(1), CanonicalValue::String("a".repeat(a_len)));
            fields.insert(FieldId(2), CanonicalValue::String("b".repeat(b_len)));
            PackedRow {
                header: elmdb_engine::RowHeader::new(elmdb_engine::TypeId(1), 2, "r".into(), 1, 1, 1, 0),
                fields,
                extra: Default::default(),
            }
        };
        let fids = [FieldId(1), FieldId(2)];
        // Each ASCII string encodes as `1 + len + 2 = len + 3`, so 2 fields = a_len + b_len + 6.
        assert!(matches!(classify_row(&mk_pair_row(248, 248), &fids), ValueKeyClass::Indexed(b) if b.len() == 502));
        assert_eq!(classify_row(&mk_pair_row(248, 249), &fids), ValueKeyClass::Long);
        assert_eq!(classify_row(&mk_pair_row(249, 249), &fids), ValueKeyClass::Long);
    }

    #[test]
    fn covering_value_inline_cap_preview_and_corruption_checks() {
        let mk_row = |ext_id: &str, entries: Vec<(FieldId, CanonicalValue)>| {
            let mut fields = std::collections::BTreeMap::new();
            for (fid, v) in entries {
                fields.insert(fid, v);
            }
            PackedRow {
                header: elmdb_engine::RowHeader::new(
                    elmdb_engine::TypeId(1),
                    fields.len() as u16,
                    ext_id.into(),
                    1,
                    1,
                    1,
                    0,
                ),
                fields,
                extra: Default::default(),
            }
        };

        let inc = [FieldId(1), FieldId(2), FieldId(3), FieldId(4)];

        // 1. Short row: all present fields fit inline (`has_deferred == false`), absent field preserved.
        let short_row = mk_row(
            "msg-01HZYX1234567890ABCDEFGH",
            vec![
                (FieldId(1), CanonicalValue::String("assistant".into())),
                (FieldId(2), CanonicalValue::Float(-0.0)),
                (FieldId(4), CanonicalValue::String("short reply".into())),
            ],
        );
        let enc_short = encode_covering_value(&short_row, &inc, Some((FieldId(4), 256)));
        assert!(enc_short.len() <= COVERING_INLINE_LIMIT);
        assert_eq!(decode_covering_ext_id(&enc_short).unwrap(), "msg-01HZYX1234567890ABCDEFGH");
        let dec_short = decode_covering_value(&enc_short, inc.len()).unwrap();
        assert!(!dec_short.has_deferred);
        assert_eq!(dec_short.ext_id, "msg-01HZYX1234567890ABCDEFGH");
        assert_eq!(dec_short.fields[0], CoveringFieldValue::Inline(CanonicalValue::String("assistant".into())));
        assert_eq!(dec_short.fields[1], CoveringFieldValue::Inline(CanonicalValue::Float(-0.0)));
        assert_eq!(dec_short.fields[2], CoveringFieldValue::Absent);
        assert_eq!(dec_short.fields[3], CoveringFieldValue::Inline(CanonicalValue::String("short reply".into())));

        // 2. Median 2 KiB message with multi-byte UTF-8 right on the 256-byte preview boundary:
        //    metadata stays inline, `text` becomes `DeferredWithPreview` <= 256 B on valid char boundary,
        //    total encoded bytes <= COVERING_INLINE_LIMIT (900 B).
        let emoji_boundary = format!("{}🦀{}", "x".repeat(254), "y".repeat(2000));
        let long_row = mk_row(
            "msg-01HZYX1234567890ABCDEFGH",
            vec![
                (FieldId(1), CanonicalValue::String("assistant".into())),
                (FieldId(2), CanonicalValue::Int(42)),
                (FieldId(3), CanonicalValue::Bool(true)),
                (FieldId(4), CanonicalValue::String(emoji_boundary)),
            ],
        );
        let enc_long = encode_covering_value(&long_row, &inc, Some((FieldId(4), 256)));
        assert!(enc_long.len() <= COVERING_INLINE_LIMIT);
        let dec_long = decode_covering_value(&enc_long, inc.len()).unwrap();
        assert!(dec_long.has_deferred);
        assert_eq!(dec_long.fields[0], CoveringFieldValue::Inline(CanonicalValue::String("assistant".into())));
        assert_eq!(dec_long.fields[1], CoveringFieldValue::Inline(CanonicalValue::Int(42)));
        assert_eq!(dec_long.fields[2], CoveringFieldValue::Inline(CanonicalValue::Bool(true)));
        match &dec_long.fields[3] {
            CoveringFieldValue::DeferredWithPreview(p) => {
                assert_eq!(p.len(), 254, "4-byte emoji at byte 254 must not be split");
                assert!(p.chars().all(|c| c == 'x'));
            }
            other => panic!("expected DeferredWithPreview, got {other:?}"),
        }

        // 3. Extreme row: max 256 B ext_id + 64 large fields + 512 B preview -> MUST still stay <= 900 B!
        let extreme_inc: Vec<FieldId> = (1u16..=64).map(FieldId).collect();
        let extreme_entries: Vec<(FieldId, CanonicalValue)> =
            extreme_inc.iter().map(|&fid| (fid, CanonicalValue::String("v".repeat(200)))).collect();
        let extreme_row = mk_row(&"e".repeat(256), extreme_entries);
        let enc_extreme = encode_covering_value(&extreme_row, &extreme_inc, Some((FieldId(1), 512)));
        assert!(
            enc_extreme.len() <= COVERING_INLINE_LIMIT,
            "extreme covering value len {} exceeded {COVERING_INLINE_LIMIT}",
            enc_extreme.len()
        );
        let dec_extreme = decode_covering_value(&enc_extreme, extreme_inc.len()).unwrap();
        assert!(dec_extreme.has_deferred);
        assert_eq!(dec_extreme.ext_id.len(), 256);

        // 4. Corruption detection: bad flags, bad field count, trailing bytes, flag mismatch, invalid UTF-8.
        let mut bad_flags = enc_short.clone();
        bad_flags[0] = 0x80;
        assert_eq!(decode_covering_value(&bad_flags, inc.len()).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(decode_covering_ext_id(&bad_flags).unwrap_err().code, ErrorCode::Corrupted);

        assert_eq!(decode_covering_value(&enc_short, inc.len() + 1).unwrap_err().code, ErrorCode::Corrupted);

        let mut trailing = enc_short.clone();
        trailing.push(0x00);
        assert_eq!(decode_covering_value(&trailing, inc.len()).unwrap_err().code, ErrorCode::Corrupted);

        let mut bad_deferred_flag = enc_short.clone();
        bad_deferred_flag[0] |= COVERING_FLAG_HAS_DEFERRED;
        assert_eq!(decode_covering_value(&bad_deferred_flag, inc.len()).unwrap_err().code, ErrorCode::Corrupted);

        // 5. Regression L2: when ANOTHER included field causes > 900 B overflow while `preview_field`
        //    is already short (`<= max_bytes`), `preview_field` stays `Inline` (no spurious deferral!).
        let other_overflow_row = mk_row(
            "msg-l2",
            vec![
                (FieldId(1), CanonicalValue::String("Z".repeat(1500))),
                (FieldId(4), CanonicalValue::String("hi".into())),
            ],
        );
        let enc_l2 = encode_covering_value(&other_overflow_row, &inc, Some((FieldId(4), 256)));
        assert!(enc_l2.len() <= COVERING_INLINE_LIMIT);
        let dec_l2 = decode_covering_value(&enc_l2, inc.len()).unwrap();
        assert!(dec_l2.has_deferred);
        assert!(!dec_l2.has_extra);
        assert_eq!(dec_l2.fields[0], CoveringFieldValue::Deferred);
        assert_eq!(dec_l2.fields[3], CoveringFieldValue::Inline(CanonicalValue::String("hi".into())));

        // 6. Regression H1: `COVERING_FLAG_HAS_EXTRA` round-trips `row.extra.is_empty()`.
        let mut with_extra = short_row.clone();
        with_extra.extra.insert("note".into(), CanonicalValue::String("persisted".into()));
        let enc_extra = encode_covering_value(&with_extra, &inc, Some((FieldId(4), 256)));
        let dec_extra = decode_covering_value(&enc_extra, inc.len()).unwrap();
        assert!(dec_extra.has_extra);
        assert!(!dec_extra.has_deferred);
        assert!(!dec_extra.preview_trimmed);
        assert_eq!(decode_covering_ext_id(&enc_extra).unwrap(), "msg-01HZYX1234567890ABCDEFGH");

        // 7. Metadata-first budgeting + slack-trimmed preview + projected decode:
        //    Metadata fills ~760 B, preview_field is 4 KiB with 256 B max preview.
        //    All 3 metadata fields MUST stay inline (never evicted for preview!), and preview
        //    fits into remaining slack with `preview_trimmed == true`.
        let meta_heavy = mk_row(
            "msg-heavy",
            vec![
                (FieldId(1), CanonicalValue::String("a".repeat(250))),
                (FieldId(2), CanonicalValue::String("b".repeat(250))),
                (FieldId(3), CanonicalValue::String("c".repeat(250))),
                (FieldId(4), CanonicalValue::String("p".repeat(4096))),
            ],
        );
        let enc_heavy = encode_covering_value(&meta_heavy, &inc, Some((FieldId(4), 256)));
        assert!(enc_heavy.len() <= COVERING_INLINE_LIMIT);
        let dec_heavy = decode_covering_value(&enc_heavy, inc.len()).unwrap();
        assert!(dec_heavy.has_deferred);
        assert!(dec_heavy.preview_trimmed);
        assert_eq!(dec_heavy.fields[0], CoveringFieldValue::Inline(CanonicalValue::String("a".repeat(250))));
        assert_eq!(dec_heavy.fields[1], CoveringFieldValue::Inline(CanonicalValue::String("b".repeat(250))));
        assert_eq!(dec_heavy.fields[2], CoveringFieldValue::Inline(CanonicalValue::String("c".repeat(250))));
        match &dec_heavy.fields[3] {
            CoveringFieldValue::DeferredWithPreview(p) => {
                // Header = 1+2+9+2 = 14 B; 3 inline fields = 3*(1+1+4+250) = 768 B; slot 3 tag = 1 B -> total = 783 B
                // slack = 900 - 783 = 117 B -> avail = slack - 2 = 115 B (exact, kills `- -> /`!).
                assert_eq!(p.len(), 115, "expected exact slack-2 trimmed preview (115 B), got {}", p.len());
            }
            other => panic!("expected trimmed DeferredWithPreview, got {other:?}"),
        }
        assert_eq!(enc_heavy.len(), COVERING_INLINE_LIMIT);

        // 8. Exact boundary cases killing every arithmetic/comparison mutant in `encode_covering_value`:
        //    8a. Single inline field right at `max_single_value_bytes` stays `Inline` (kills `header_len + include.len()` `+ -> *`).
        //        ext_id = "e1" (2 B) -> header_len = 7 B, include.len() = 4 -> max_single = 900 - 11 = 889 B -> string len = 884 B (5 + 884 = 889).
        let exact_single = mk_row("e1", vec![(FieldId(1), CanonicalValue::String("s".repeat(884)))]);
        let enc_exact_single = encode_covering_value(&exact_single, &inc, None);
        assert_eq!(enc_exact_single.len(), COVERING_INLINE_LIMIT);
        let dec_exact_single = decode_covering_value(&enc_exact_single, inc.len()).unwrap();
        assert!(!dec_exact_single.has_deferred);
        assert_eq!(dec_exact_single.fields[0], CoveringFieldValue::Inline(CanonicalValue::String("s".repeat(884))));

        //    8b. Step 1 entry: `preview_field` starts `Slot::Inline` (<= max_single) with `total > 900`:
        //        - `s.len() == max_bytes` (200 B) stays `Inline` while sibling overflows (kills `s.len() > max_bytes` `> -> >=`).
        let step1_eq = mk_row(
            "e1",
            vec![
                (FieldId(1), CanonicalValue::String("a".repeat(720))),
                (FieldId(4), CanonicalValue::String("p".repeat(200))),
            ],
        );
        let enc_step1_eq = encode_covering_value(&step1_eq, &inc, Some((FieldId(4), 200)));
        let dec_step1_eq = decode_covering_value(&enc_step1_eq, inc.len()).unwrap();
        assert_eq!(dec_step1_eq.fields[0], CoveringFieldValue::Deferred);
        assert_eq!(dec_step1_eq.fields[3], CoveringFieldValue::Inline(CanonicalValue::String("p".repeat(200))));

        //        - `s.len() > max_bytes` (600 B > 100 B, still <= max_single) enters Step 1, frees full 606 B
        //          and leaves exact `slack == 2 + 100` (kills `total = total - old_len + 1` AND `slack >= 2 + full_prefix.len()` `>= -> >` and `+ -> *`!).
        //          ext_id = "e1" -> header_len = 7 B; f1 = 783 B string (1+5+783 = 789 B); f2 absent (1 B); f3 absent (1 B);
        //          f4 deferred tag (1 B) -> total after Step 1 = 7 + 789 + 1 + 1 + 1 = 799 B? Wait: want slack == 102 -> total = 798 B -> f1 string len = 782 B (1+5+782=788 B).
        let step1_gt = mk_row(
            "e1",
            vec![
                (FieldId(1), CanonicalValue::String("a".repeat(782))),
                (FieldId(4), CanonicalValue::String("p".repeat(600))),
            ],
        );
        let enc_step1_gt = encode_covering_value(&step1_gt, &inc, Some((FieldId(4), 100)));
        assert_eq!(enc_step1_gt.len(), COVERING_INLINE_LIMIT);
        let dec_step1_gt = decode_covering_value(&enc_step1_gt, inc.len()).unwrap();
        assert!(dec_step1_gt.has_deferred);
        assert!(!dec_step1_gt.preview_trimmed, "exact slack == 2 + full_prefix.len() must NOT set preview_trimmed");
        assert_eq!(dec_step1_gt.fields[0], CoveringFieldValue::Inline(CanonicalValue::String("a".repeat(782))));
        assert_eq!(dec_step1_gt.fields[3], CoveringFieldValue::DeferredWithPreview("p".repeat(100)));

        //        - 1 B larger (`f1 = 783 B`): real `total = 799`, `slack = 101 < 102` -> `preview_trimmed == true`, `p.len() == 99`
        //          (kills `total = total - old_len + 1` `+ -> -` and `+ -> *`, which would leave `slack >= 102` and overflow 900 B!).
        let step1_gt_trimmed = mk_row(
            "e1",
            vec![
                (FieldId(1), CanonicalValue::String("a".repeat(783))),
                (FieldId(4), CanonicalValue::String("p".repeat(600))),
            ],
        );
        let enc_step1_gt_trim = encode_covering_value(&step1_gt_trimmed, &inc, Some((FieldId(4), 100)));
        assert_eq!(enc_step1_gt_trim.len(), COVERING_INLINE_LIMIT);
        let dec_step1_gt_trim = decode_covering_value(&enc_step1_gt_trim, inc.len()).unwrap();
        assert!(dec_step1_gt_trim.has_deferred);
        assert!(dec_step1_gt_trim.preview_trimmed, "slack=101 < 102 must trim preview by 1 B");
        assert_eq!(dec_step1_gt_trim.fields[3], CoveringFieldValue::DeferredWithPreview("p".repeat(99)));

        // Projected decode skips unrequested inline & preview slots while preserving wanted ones.
        let proj = decode_covering_value_projected(&enc_heavy, inc.len(), &[false, true, false, false]).unwrap();
        assert_eq!(proj.fields[0], CoveringFieldValue::Absent);
        assert_eq!(proj.fields[1], CoveringFieldValue::Inline(CanonicalValue::String("b".repeat(250))));
        assert_eq!(proj.fields[2], CoveringFieldValue::Absent);
        assert_eq!(proj.fields[3], CoveringFieldValue::Absent);
        assert_eq!(
            decode_covering_value_projected(&enc_heavy, inc.len(), &[true]).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        // `COVERING_FLAG_PREVIEW_TRIMMED` without any preview slot fails closed as Corrupted.
        let mut bad_trim = enc_short.clone();
        bad_trim[0] |= COVERING_FLAG_PREVIEW_TRIMMED;
        assert_eq!(decode_covering_value(&bad_trim, inc.len()).unwrap_err().code, ErrorCode::Corrupted);
    }

    #[test]
    fn stage3b_check_unique_duplicates_caps_and_non_duplicate_hash_group() {
        use std::collections::BTreeMap;

        use elmdb_engine::{Engine, IndexId, RowHeader, TypeId};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::DbFlags;

        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
        let dbs = eng.dbs();
        let db = eng
            .run_maintenance_write(|rw, _sc, dbs| {
                let db = rw.open_subdb("idx_uniq_test", DbFlags::DEFAULT)?;
                let mut mk_entity = |ek: EntityKey, ext: &str, val: &str| {
                    let mut fields = BTreeMap::new();
                    fields.insert(FieldId(1), CanonicalValue::String(val.to_owned()));
                    let row = PackedRow {
                        header: RowHeader::new(TypeId(1), 0, ext.to_owned(), 1, 1, 0, 0),
                        fields,
                        extra: BTreeMap::new(),
                    };
                    let enc = elmdb_engine::row::encode_row(&row).unwrap();
                    rw.put(dbs.entities, &ek.to_ne_bytes(), &enc.row_bytes).unwrap();
                };
                mk_entity(EntityKey(1), "e1", "dup");
                mk_entity(EntityKey(2), "e2", "dup");
                mk_entity(EntityKey(3), "e3", "dup");
                mk_entity(EntityKey(4), "e4", "distinct-a");
                mk_entity(EntityKey(5), "e5", "distinct-b");
                mk_entity(EntityKey(6), "e6", "hash-dup");
                mk_entity(EntityKey(7), "e7", "hash-dup");
                mk_entity(EntityKey(8), "e8", "hash-dup");

                // Two corrupt 8-byte `TAG_MAIN` keys (no payload, len == 8): must be skipped by `k.len() > 8`!
                rw.put(db, &[TAG_MAIN, 0, 0, 0, 0, 0, 0, 1], &[])?;
                rw.put(db, &[TAG_MAIN, 0, 0, 0, 0, 0, 0, 2], &[])?;
                // 3 identical `TAG_MAIN` prefixes (2 duplicate pairs).
                let ValueKeyClass::Indexed(payload) = encode_compound_values(&[&CanonicalValue::String("dup".into())])
                else {
                    panic!("expected Indexed");
                };
                for ek in [EntityKey(1), EntityKey(2), EntityKey(3)] {
                    let mut k = Vec::with_capacity(1 + payload.len() + 8);
                    k.push(TAG_MAIN);
                    k.extend_from_slice(&payload);
                    k.extend_from_slice(&ek.to_be_bytes());
                    rw.put(db, &k, &[])?;
                }
                // Synthetic hash collision group (different values, same hash): MUST produce 0 mismatches!
                let fake_hash_a = [0x11u8; 32];
                for ek in [EntityKey(4), EntityKey(5)] {
                    let mut k = Vec::with_capacity(41);
                    k.push(TAG_UNIQUE_HASH);
                    k.extend_from_slice(&fake_hash_a);
                    k.extend_from_slice(&ek.to_be_bytes());
                    rw.put(db, &k, &[])?;
                }
                // True duplicate hash group (3 equal rows -> 3 pairs), followed by a 3rd hash group
                // and a trailing tag 0x07 key so mid-loop flush & `k.first() != Some(&TAG_UNIQUE_HASH)` both run!
                let fake_hash_b = [0x22u8; 32];
                for ek in [EntityKey(6), EntityKey(7), EntityKey(8)] {
                    let mut k = Vec::with_capacity(41);
                    k.push(TAG_UNIQUE_HASH);
                    k.extend_from_slice(&fake_hash_b);
                    k.extend_from_slice(&ek.to_be_bytes());
                    rw.put(db, &k, &[])?;
                }
                let fake_hash_c = [0x33u8; 32];
                for ek in [EntityKey(1), EntityKey(2)] {
                    let mut k = Vec::with_capacity(41);
                    k.push(TAG_UNIQUE_HASH);
                    k.extend_from_slice(&fake_hash_c);
                    k.extend_from_slice(&ek.to_be_bytes());
                    rw.put(db, &k, &[])?;
                }
                // Singleton 4th hash group with the same field value ("dup") as `fake_hash_c`:
                // stays 0 mismatches on its own, whereas mutating `cur_hash != Some(hash)` to `==`
                // merges it with `fake_hash_c` and inflates total mismatches from 6 to 8!
                let fake_hash_d = [0x44u8; 32];
                {
                    let mut k = Vec::with_capacity(41);
                    k.push(TAG_UNIQUE_HASH);
                    k.extend_from_slice(&fake_hash_d);
                    k.extend_from_slice(&EntityKey(3).to_be_bytes());
                    rw.put(db, &k, &[])?;
                }
                rw.put(db, &[0x07, 0x01], &[])?;
                Ok(db)
            })
            .unwrap()
            .0;

        eng.with_read_pinned(|ro, _sc| {
            // Cap = 0 -> 0 mismatches.
            assert_eq!(check_unique_duplicates(ro, &dbs, db, &[FieldId(1)], IndexId(1), "u", 0)?.len(), 0);
            // Cap = 1 -> stops after 1 TAG_MAIN mismatch (never enters TAG_UNIQUE_HASH).
            let m1 = check_unique_duplicates(ro, &dbs, db, &[FieldId(1)], IndexId(1), "u", 1)?;
            assert_eq!(m1.len(), 1);
            assert!(m1[0].detail.contains("TAG_MAIN"));
            // Cap = 2 -> stops after 2 TAG_MAIN mismatches (exact boundary before TAG_UNIQUE_HASH).
            let m2 = check_unique_duplicates(ro, &dbs, db, &[FieldId(1)], IndexId(1), "u", 2)?;
            assert_eq!(m2.len(), 2);
            // Cap = 3 -> 2 TAG_MAIN + 1 TAG_UNIQUE_HASH (stops inside `fake_hash_b` mid-loop flush!).
            let m3 = check_unique_duplicates(ro, &dbs, db, &[FieldId(1)], IndexId(1), "u", 3)?;
            assert_eq!(m3.len(), 3);
            assert!(m3[2].detail.contains("EntityKey(6) vs EntityKey(7)"), "got {:?}", m3[2]);
            // Cap = 5 -> 2 TAG_MAIN + 3 TAG_UNIQUE_HASH from `fake_hash_b`, stopping BEFORE `fake_hash_c`!
            let m5 = check_unique_duplicates(ro, &dbs, db, &[FieldId(1)], IndexId(1), "u", 5)?;
            assert_eq!(m5.len(), 5);
            // Cap = 16 -> 2 TAG_MAIN + 3 (`fake_hash_b`) + 1 (`fake_hash_c`) = 6 total.
            let m_all = check_unique_duplicates(ro, &dbs, db, &[FieldId(1)], IndexId(1), "u", 16)?;
            assert_eq!(m_all.len(), 6, "expected 2 TAG_MAIN + 4 TAG_UNIQUE_HASH, got {m_all:?}");
            Ok(())
        })
        .unwrap();
    }
}
