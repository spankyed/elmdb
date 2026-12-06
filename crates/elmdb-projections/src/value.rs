//! Value and Unique secondary index projection (1 sub-DB per index, 1-byte table tags).
//!
//! Layout inside the index's pooled `SubDbSlot`:
//! - `0x01 || encoded_compound_fields...` ->
//!   - Inline (`count <= 256`): `[0x00, count(u16 LE), EntityKey(u64 LE) * count]` (sorted ascending)
//!   - Bucketed (`count > 256`): `[0x01, total_count(u64 LE)]`
//! - `0x05 || encoded_compound_fields... || bucket(u64 BE)` -> sorted `u8` offsets inside `[bucket<<8, (bucket+1)<<8)`
//!   (100% history-independent canonical representation: `derived == rebuild(primary)` byte-for-byte!)
//! - `0x02 || EntityKey(8B BE)` -> `()` (`Without`: missing/null indexed field)
//! - `0x03 || EntityKey(8B BE)` -> `()` (`Unordered`: unorderable type like Object/Array/Bytes)
//! - `0x04 || EntityKey(8B BE)` -> `()` (`Long`: string field > `MAX_INDEXED_STRING` = 448 B)
//! - `0x06 || sha256(canonical_tuple)(32B) || EntityKey(8B BE)` -> `()` (`UniqueHash`: O(1) uniqueness
//!   enforcement on `Unordered` and `Long` values, backed by exact primary-row equality verification)

use elmdb_engine::{EntityKey, FieldId, PackedRow, SystemDbs, read_packed_row};
use elmdb_storage::{KvCursor, KvRead, SubDbHandle};
use elmdb_wire::{
    CanonicalValue, ElmdbError, ErrorCode, NUMERIC_INDEX_KEY_LEN, Result, decode_numeric_index_key,
    decode_numeric_index_key_as_int, encode_numeric_index_key,
};
use sha2::{Digest, Sha256};

use crate::state::KvMut;

/// Maximum indexed string byte length in a v2 value index (dedicated sub-DB leaves plenty of LMDB key headroom).
pub const MAX_INDEXED_STRING: usize = 448;
/// Maximum encoded payload length (excluding the 1-byte `TAG_MAIN` prefix) stored in `TAG_MAIN`.
pub const MAX_VALUE_INDEX_PAYLOAD_BYTES: usize = 502;
/// Maximum full `TAG_MAIN` key length (`1 B TAG_MAIN + MAX_VALUE_INDEX_PAYLOAD_BYTES`, leaving
/// 8 B headroom for `TAG_BUCKET` suffix inside LMDB's 511-byte key ceiling).
const MAX_VALUE_INDEX_KEY_BYTES: usize = 1 + MAX_VALUE_INDEX_PAYLOAD_BYTES;
/// Maximum posting list entries stored inline in `TAG_MAIN` before spilling to 256-entity `TAG_BUCKET` blocks.
pub const INLINE_POSTING_LIMIT: usize = 256;

const TAG_MAIN: u8 = 0x01;
const TAG_WITHOUT: u8 = 0x02;
const TAG_UNORDERED: u8 = 0x03;
const TAG_LONG: u8 = 0x04;
const TAG_BUCKET: u8 = 0x05;
const TAG_UNIQUE_HASH: u8 = 0x06;

const POSTING_INLINE: u8 = 0x00;
const POSTING_BUCKETED: u8 = 0x01;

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

fn main_key(payload: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + payload.len());
    k.push(TAG_MAIN);
    k.extend_from_slice(payload);
    k
}

fn bucket_key(payload: &[u8], bucket: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + payload.len() + 8);
    k.push(TAG_BUCKET);
    k.extend_from_slice(payload);
    k.extend_from_slice(&bucket.to_be_bytes());
    k
}

fn aux_key(tag: u8, key: EntityKey) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = tag;
    k[1..9].copy_from_slice(&key.to_be_bytes());
    k
}

fn encode_inline(keys: &[EntityKey]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(3 + keys.len() * 8);
    buf.push(POSTING_INLINE);
    buf.extend_from_slice(&(keys.len() as u16).to_le_bytes());
    for &ek in keys {
        buf.extend_from_slice(&ek.0.to_le_bytes());
    }
    buf
}

fn encode_bucketed_header(total_count: u64) -> [u8; 9] {
    let mut buf = [0u8; 9];
    buf[0] = POSTING_BUCKETED;
    buf[1..9].copy_from_slice(&total_count.to_le_bytes());
    buf
}

enum PostingHead {
    Inline(Vec<EntityKey>),
    Bucketed(u64),
}

fn decode_posting_head(raw: &[u8]) -> Result<PostingHead> {
    if raw.is_empty() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "empty value posting"));
    }
    match raw[0] {
        POSTING_INLINE => {
            if raw.len() < 3 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated inline posting"));
            }
            let count = u16::from_le_bytes([raw[1], raw[2]]) as usize;
            if raw.len() != 3 + count * 8 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt inline posting length"));
            }
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let off = 3 + i * 8;
                let k = u64::from_le_bytes(raw[off..off + 8].try_into().expect("8"));
                out.push(EntityKey(k));
            }
            Ok(PostingHead::Inline(out))
        }
        POSTING_BUCKETED => {
            if raw.len() != 9 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt bucketed posting header"));
            }
            let total = u64::from_le_bytes(raw[1..9].try_into().expect("8"));
            if total <= INLINE_POSTING_LIMIT as u64 {
                return Err(ElmdbError::new(
                    ErrorCode::Corrupted,
                    format!("corrupt bucketed posting total {total} <= {INLINE_POSTING_LIMIT}"),
                ));
            }
            Ok(PostingHead::Bucketed(total))
        }
        other => Err(ElmdbError::new(ErrorCode::Corrupted, format!("unknown posting mode {other}"))),
    }
}

fn read_all_bucketed_keys<R: KvRead>(txn: &R, db: SubDbHandle, payload: &[u8]) -> Result<Vec<EntityKey>> {
    let mut prefix = Vec::with_capacity(1 + payload.len());
    prefix.push(TAG_BUCKET);
    prefix.extend_from_slice(payload);
    let expected_len = prefix.len() + 8;
    let mut cur = txn.cursor(db)?;
    let mut out = Vec::new();
    let mut entry = cur.seek_ge(&prefix)?;
    while let Some((k, v)) = entry {
        if k.len() != expected_len || !k.starts_with(&prefix) {
            break;
        }
        let bucket = u64::from_be_bytes(k[prefix.len()..expected_len].try_into().expect("8"));
        let base = bucket << 8;
        for &off in v.as_ref() {
            out.push(EntityKey(base | (off as u64)));
        }
        entry = cur.next()?;
    }
    Ok(out)
}

fn insert_posting<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    payload: &[u8],
    key: EntityKey,
    unique: bool,
    index_name: &str,
) -> Result<()> {
    let mk = main_key(payload);
    let existing = txn.get(db, &mk)?.map(std::borrow::Cow::into_owned);
    match existing {
        None => {
            txn.put(db, &mk, &encode_inline(&[key]))?;
        }
        Some(raw) => match decode_posting_head(&raw)? {
            PostingHead::Inline(mut keys) => {
                match keys.binary_search(&key) {
                    Ok(_) => return Ok(()),
                    Err(pos) => {
                        if unique && !keys.is_empty() {
                            return Err(ElmdbError::new(
                                ErrorCode::UniqueViolation,
                                format!("unique index '{index_name}' violation"),
                            ));
                        }
                        keys.insert(pos, key);
                    }
                }
                if keys.len() <= INLINE_POSTING_LIMIT {
                    txn.put(db, &mk, &encode_inline(&keys))?;
                } else {
                    // Spill to canonical 256-entity aligned buckets.
                    let mut i = 0;
                    while i < keys.len() {
                        let b = keys[i].0 >> 8;
                        let mut offs = Vec::new();
                        while i < keys.len() && (keys[i].0 >> 8) == b {
                            offs.push((keys[i].0 & 0xFF) as u8);
                            i += 1;
                        }
                        txn.put(db, &bucket_key(payload, b), &offs)?;
                    }
                    txn.put(db, &mk, &encode_bucketed_header(keys.len() as u64))?;
                }
            }
            PostingHead::Bucketed(total) => {
                if unique && total > 0 {
                    // Check whether `key` is already the only member (unlikely in bucketed mode).
                    return Err(ElmdbError::new(
                        ErrorCode::UniqueViolation,
                        format!("unique index '{index_name}' violation"),
                    ));
                }
                let b = key.0 >> 8;
                let off = (key.0 & 0xFF) as u8;
                let bk = bucket_key(payload, b);
                let mut offs = txn.get(db, &bk)?.map(std::borrow::Cow::into_owned).unwrap_or_default();
                match offs.binary_search(&off) {
                    Ok(_) => return Ok(()),
                    Err(pos) => offs.insert(pos, off),
                }
                txn.put(db, &bk, &offs)?;
                txn.put(db, &mk, &encode_bucketed_header(total + 1))?;
            }
        },
    }
    Ok(())
}

fn remove_posting<W: KvMut>(txn: &mut W, db: SubDbHandle, payload: &[u8], key: EntityKey) -> Result<()> {
    let mk = main_key(payload);
    let Some(raw) = txn.get(db, &mk)?.map(std::borrow::Cow::into_owned) else {
        return Ok(());
    };
    match decode_posting_head(&raw)? {
        PostingHead::Inline(mut keys) => {
            if let Ok(pos) = keys.binary_search(&key) {
                keys.remove(pos);
                if keys.is_empty() {
                    txn.del(db, &mk)?;
                } else {
                    txn.put(db, &mk, &encode_inline(&keys))?;
                }
            }
        }
        PostingHead::Bucketed(total) => {
            let b = key.0 >> 8;
            let off = (key.0 & 0xFF) as u8;
            let bk = bucket_key(payload, b);
            let Some(mut offs) = txn.get(db, &bk)?.map(std::borrow::Cow::into_owned) else {
                return Ok(());
            };
            let Ok(pos) = offs.binary_search(&off) else {
                return Ok(());
            };
            offs.remove(pos);
            if offs.is_empty() {
                txn.del(db, &bk)?;
            } else {
                txn.put(db, &bk, &offs)?;
            }
            let new_total = total.saturating_sub(1);
            if new_total == 0 {
                txn.del(db, &mk)?;
            } else if new_total <= INLINE_POSTING_LIMIT as u64 {
                // Promote back to canonical inline representation and delete all buckets!
                let remaining = read_all_bucketed_keys(txn, db, payload)?;
                let mut buckets_to_del = Vec::new();
                for ek in &remaining {
                    let eb = ek.0 >> 8;
                    if buckets_to_del.last() != Some(&eb) {
                        buckets_to_del.push(eb);
                    }
                }
                for eb in buckets_to_del {
                    txn.del(db, &bucket_key(payload, eb))?;
                }
                txn.put(db, &mk, &encode_inline(&remaining))?;
            } else {
                txn.put(db, &mk, &encode_bucketed_header(new_total))?;
            }
        }
    }
    Ok(())
}

/// Borrowed specification for a Value/Unique index delta application.
#[derive(Debug, Clone, Copy)]
pub struct ValueIndexSpec<'a> {
    pub db: SubDbHandle,
    pub index_name: &'a str,
    pub fields: &'a [FieldId],
    pub unique: bool,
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
        ValueKeyClass::Indexed(p) => insert_posting(txn, spec.db, &p, key, spec.unique, spec.index_name)?,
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

/// Applies an incremental `(before, after)` live-row delta to a Value/Unique index.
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

// ---------------------------------------------------------------------------
// Query read helpers (consumed by `elmdb-query`)
// ---------------------------------------------------------------------------

/// Exact equality lookup returning all matching `EntityKey`s in ascending order.
pub fn lookup_eq<R: KvRead>(txn: &R, db: SubDbHandle, vals: &[&CanonicalValue]) -> Result<Vec<EntityKey>> {
    let ValueKeyClass::Indexed(payload) = encode_compound_values(vals) else {
        return Ok(Vec::new());
    };
    let Some(raw) = txn.get(db, &main_key(&payload))? else {
        return Ok(Vec::new());
    };
    match decode_posting_head(&raw)? {
        PostingHead::Inline(keys) => Ok(keys),
        PostingHead::Bucketed(_) => read_all_bucketed_keys(txn, db, &payload),
    }
}

/// O(1) exact equality count pushdown (reads only the posting header, zero row/bucket reads!).
pub fn count_eq<R: KvRead>(txn: &R, db: SubDbHandle, vals: &[&CanonicalValue]) -> Result<u64> {
    let ValueKeyClass::Indexed(payload) = encode_compound_values(vals) else {
        return Ok(0);
    };
    let Some(raw) = txn.get(db, &main_key(&payload))? else {
        return Ok(0);
    };
    match decode_posting_head(&raw)? {
        PostingHead::Inline(keys) => Ok(keys.len() as u64),
        PostingHead::Bucketed(total) => Ok(total),
    }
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

/// Bounded bucketed-key reader (stops after `limit` keys, respecting `reverse` order!).
fn read_bucketed_keys_bounded<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    payload: &[u8],
    reverse: bool,
    limit: usize,
) -> Result<Vec<EntityKey>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut prefix = Vec::with_capacity(1 + payload.len());
    prefix.push(TAG_BUCKET);
    prefix.extend_from_slice(payload);
    let expected_len = prefix.len() + 8;
    let mut cur = txn.cursor(db)?;
    let mut out = Vec::with_capacity(limit.min(4096));

    let mut step = if !reverse {
        cur.seek_ge(&prefix)?
    } else {
        match next_prefix(&prefix) {
            Some(upper) => match cur.seek_ge(&upper)? {
                Some(_) => cur.prev()?,
                None => cur.last()?,
            },
            None => cur.last()?,
        }
    };

    while let Some((k, v)) = step {
        if k.len() != expected_len || !k.starts_with(&prefix) {
            break;
        }
        let bucket = u64::from_be_bytes(k[prefix.len()..expected_len].try_into().expect("8"));
        let base = bucket << 8;
        if !reverse {
            for &off in v.as_ref() {
                out.push(EntityKey(base | (off as u64)));
                if out.len() >= limit {
                    return Ok(out);
                }
            }
            step = cur.next()?;
        } else {
            for &off in v.iter().rev() {
                out.push(EntityKey(base | (off as u64)));
                if out.len() >= limit {
                    return Ok(out);
                }
            }
            step = cur.prev()?;
        }
    }
    Ok(out)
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

fn has_aux_partition<R: KvRead>(txn: &R, db: SubDbHandle, tag: u8) -> Result<bool> {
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

/// Counts entries in `TAG_WITHOUT` in O(1) memory without allocating a `Vec<EntityKey>`.
pub fn count_without_keys<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<u64> {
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
    let cap = limit.unwrap_or(usize::MAX);
    if cap == 0 {
        return Ok(Vec::new());
    }
    let low_enc = match low {
        Some((vals, inc)) => match encode_compound_values(vals) {
            ValueKeyClass::Indexed(p) => Some((main_key(&p), inc)),
            _ => return Ok(Vec::new()),
        },
        None => None,
    };
    let high_enc = match high {
        Some((vals, inc)) => match encode_compound_values(vals) {
            ValueKeyClass::Indexed(p) => Some((main_key(&p), inc)),
            _ => return Ok(Vec::new()),
        },
        None => None,
    };

    // Convert (key, inclusive) into half-open `[start_inc, end_exc)` byte boundaries so compound
    // prefixes work identically to exact-arity bounds, and clamp open sides to the same first-field type tag!
    let start_inc: Vec<u8> = match (&low_enc, &high_enc) {
        (Some((lb, true)), _) => lb.clone(),
        (Some((lb, false)), _) => match next_prefix(lb) {
            Some(np) => np,
            None => return Ok(Vec::new()),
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
        return Ok(Vec::new());
    }

    let mut entries: Vec<(Vec<u8>, PostingHead)> = Vec::new();
    let mut collected = 0usize;
    {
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
            let head = decode_posting_head(&v)?;
            let count = match &head {
                PostingHead::Inline(ks) => ks.len(),
                PostingHead::Bucketed(t) => (*t).min(usize::MAX as u64) as usize,
            };
            entries.push((k[1..].to_vec(), head));
            collected = collected.saturating_add(count);
            if collected >= cap {
                break;
            }
            step = if reverse { cur.prev()? } else { cur.next()? };
        }
    }

    let mut out = Vec::with_capacity(collected.min(cap).min(4096));
    for (payload, head) in entries {
        let remaining = cap - out.len();
        if remaining == 0 {
            break;
        }
        match head {
            PostingHead::Inline(mut ks) => {
                if reverse {
                    ks.reverse();
                }
                out.extend(ks.into_iter().take(remaining));
            }
            PostingHead::Bucketed(_) => {
                out.extend(read_bucketed_keys_bounded(txn, db, &payload, reverse, remaining)?);
            }
        }
    }
    Ok(out)
}

/// Scans entities whose first indexed string field starts with `prefix`.
pub fn scan_prefix_string<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    prefix: &str,
    limit: Option<usize>,
) -> Result<Vec<EntityKey>> {
    if prefix.len() > MAX_INDEXED_STRING {
        return Ok(Vec::new());
    }
    let cap = limit.unwrap_or(usize::MAX);
    if cap == 0 {
        return Ok(Vec::new());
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
        // Respect LMDB's 511-byte key ceiling (1B TAG_MAIN + 502B payload ceiling = 503B).
        if key_prefix.len() > 503 {
            return Ok(Vec::new());
        }
    }

    let mut entries = Vec::new();
    let mut total = 0usize;
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&key_prefix)?;
        while let Some((k, v)) = step {
            if !k.starts_with(&key_prefix) {
                break;
            }
            let head = decode_posting_head(&v)?;
            let count = match &head {
                PostingHead::Inline(ks) => ks.len(),
                PostingHead::Bucketed(t) => (*t).min(usize::MAX as u64) as usize,
            };
            entries.push((k[1..].to_vec(), head));
            total = total.saturating_add(count);
            if total >= cap {
                break;
            }
            step = cur.next()?;
        }
    }
    let mut out = Vec::with_capacity(total.min(cap).min(4096));
    for (payload, head) in entries {
        let remaining = cap - out.len();
        if remaining == 0 {
            break;
        }
        match head {
            PostingHead::Inline(ks) => out.extend(ks.into_iter().take(remaining)),
            PostingHead::Bucketed(_) => {
                out.extend(read_bucketed_keys_bounded(txn, db, &payload, false, remaining)?);
            }
        }
    }
    Ok(out)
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
/// Streams keys (and optionally their `TAG_MAIN` key payload bytes for covering scans) in bounded
/// batches without materializing large posting lists or holding an LMDB cursor open across calls.
#[derive(Debug, Clone)]
pub struct ValueIndexChunkCursor {
    start_inc: Vec<u8>,
    end_exc: Vec<u8>,
    reverse: bool,
    keyset_skip: Option<(Vec<u8>, EntityKey)>,
    started: bool,
    done: bool,
    cur_main_key: Vec<u8>,
    in_bucketed: bool,
    last_bucket: Option<u64>,
    buf: Vec<EntityKey>,
    buf_pos: usize,
}

impl ValueIndexChunkCursor {
    pub fn new(start_inc: Vec<u8>, end_exc: Vec<u8>, reverse: bool) -> Self {
        let done = start_inc >= end_exc;
        Self {
            start_inc,
            end_exc,
            reverse,
            keyset_skip: None,
            started: false,
            done,
            cur_main_key: Vec::new(),
            in_bucketed: false,
            last_bucket: None,
            buf: Vec::new(),
            buf_pos: 0,
        }
    }

    /// Creates a cursor over the full `TAG_MAIN` partition strictly after `(enc_val, after_key)`
    /// in ascending (`reverse = false`) or descending (`reverse = true`) order.
    pub fn new_after_value(enc_val: &[u8], after_key: EntityKey, reverse: bool) -> Self {
        let mut cursor_main_key = Vec::with_capacity(1 + enc_val.len());
        cursor_main_key.push(TAG_MAIN);
        cursor_main_key.extend_from_slice(enc_val);
        let (start_inc, end_exc) = if !reverse {
            (cursor_main_key.clone(), vec![TAG_MAIN + 1])
        } else {
            let mut end = Vec::with_capacity(cursor_main_key.len() + 1);
            end.extend_from_slice(&cursor_main_key);
            end.push(0x00);
            (vec![TAG_MAIN], end)
        };
        Self {
            start_inc,
            end_exc,
            reverse,
            keyset_skip: Some((cursor_main_key, after_key)),
            started: false,
            done: false,
            cur_main_key: Vec::new(),
            in_bucketed: false,
            last_bucket: None,
            buf: Vec::new(),
            buf_pos: 0,
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Current `TAG_MAIN` payload (without leading `TAG_MAIN` byte) for keys just yielded from the
    /// active main key.
    #[inline]
    pub fn current_payload(&self) -> &[u8] {
        // When `cur_main_key.len() == 1`, `&cur_main_key[1..]` is `&[]`, identical to the `else` branch.
        // mutant-skip: replace > with >= in ValueIndexChunkCursor::current_payload
        if self.cur_main_key.len() > 1 { &self.cur_main_key[1..] } else { &[] }
    }

    /// Pulls up to `demand` matching `EntityKey`s into `out`, returning the number of keys pushed.
    pub fn next_keys<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        out: &mut Vec<EntityKey>,
    ) -> Result<usize> {
        let start_len = out.len();
        while !self.done && (out.len() - start_len) < demand {
            if self.buf_pos < self.buf.len() {
                let take = (demand - (out.len() - start_len)).min(self.buf.len() - self.buf_pos);
                out.extend_from_slice(&self.buf[self.buf_pos..self.buf_pos + take]);
                self.buf_pos += take;
                continue;
            }
            if !self.refill(txn, db)? {
                break;
            }
        }
        Ok(out.len() - start_len)
    }

    /// Pulls up to `demand` matching `(EntityKey, payload_bytes)` pairs for covering-index scans.
    pub fn next_covered<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        demand: usize,
        out: &mut Vec<(EntityKey, Vec<u8>)>,
    ) -> Result<usize> {
        let start_len = out.len();
        while !self.done && (out.len() - start_len) < demand {
            if self.buf_pos < self.buf.len() {
                let take = (demand - (out.len() - start_len)).min(self.buf.len() - self.buf_pos);
                let payload = self.current_payload();
                for &ek in &self.buf[self.buf_pos..self.buf_pos + take] {
                    out.push((ek, payload.to_vec()));
                }
                self.buf_pos += take;
                continue;
            }
            if !self.refill(txn, db)? {
                break;
            }
        }
        Ok(out.len() - start_len)
    }

    fn refill<R: KvRead>(&mut self, txn: &R, db: SubDbHandle) -> Result<bool> {
        loop {
            if self.in_bucketed {
                if self.refill_next_bucket(txn, db)? {
                    return Ok(true);
                }
                self.in_bucketed = false;
                self.last_bucket = None;
            }
            if !self.advance_main_key(txn, db)? {
                self.done = true;
                return Ok(false);
            }
            // Returning Ok(true) with an empty buffer simply re-enters refill on the next iteration to load the first bucket.
            // mutant-skip: replace < with <= in ValueIndexChunkCursor::refill
            if self.buf_pos < self.buf.len() {
                return Ok(true);
            }
        }
    }

    fn refill_next_bucket<R: KvRead>(&mut self, txn: &R, db: SubDbHandle) -> Result<bool> {
        let payload = &self.cur_main_key[1..];
        let mut prefix = Vec::with_capacity(1 + payload.len());
        prefix.push(TAG_BUCKET);
        prefix.extend_from_slice(payload);
        let expected_len = prefix.len() + 8;

        let active_skip = if self.last_bucket.is_none()
            && let Some((ref mk, after_ek)) = self.keyset_skip
            && mk.as_slice() == self.cur_main_key.as_slice()
        {
            Some(after_ek)
        } else {
            None
        };

        let mut cur = txn.cursor(db)?;
        loop {
            let step = if !self.reverse {
                match self.last_bucket {
                    None => match active_skip {
                        None => cur.seek_ge(&prefix)?,
                        Some(after_ek) => {
                            let Some(min_ek) = after_ek.0.checked_add(1) else {
                                return Ok(false);
                            };
                            cur.seek_ge(&bucket_key(payload, min_ek >> 8))?
                        }
                    },
                    Some(lb) => {
                        let Some(next_b) = lb.checked_add(1) else {
                            return Ok(false);
                        };
                        cur.seek_ge(&bucket_key(payload, next_b))?
                    }
                }
            } else {
                match self.last_bucket {
                    None => match active_skip {
                        None => match next_prefix(&prefix) {
                            Some(upper) => match cur.seek_ge(&upper)? {
                                Some(_) => cur.prev()?,
                                None => cur.last()?,
                            },
                            None => cur.last()?,
                        },
                        Some(after_ek) => {
                            let Some(max_ek) = after_ek.0.checked_sub(1) else {
                                return Ok(false);
                            };
                            let seek = bucket_key(payload, max_ek >> 8);
                            match cur.seek_ge(&seek)? {
                                Some((k, v)) if k == seek.as_slice() => Some((k, v)),
                                Some(_) => cur.prev()?,
                                None => cur.last()?,
                            }
                        }
                    },
                    Some(lb) => match cur.seek_ge(&bucket_key(payload, lb))? {
                        Some(_) => cur.prev()?,
                        None => cur.last()?,
                    },
                }
            };

            let Some((k, v)) = step else {
                return Ok(false);
            };
            if k.len() != expected_len || !k.starts_with(&prefix) {
                return Ok(false);
            }
            let bucket = u64::from_be_bytes(k[prefix.len()..expected_len].try_into().expect("8"));
            let base = bucket << 8;
            self.buf.clear();
            self.buf_pos = 0;
            if !self.reverse {
                for &off in v.as_ref() {
                    // `base = bucket << 8` has disjoint bits from `off: u8`, so `|` and `^` are identical.
                    // mutant-skip: replace \| with \^ in ValueIndexChunkCursor::refill_next_bucket
                    let ek = EntityKey(base | (off as u64));
                    if active_skip.is_none_or(|after_ek| ek > after_ek) {
                        self.buf.push(ek);
                    }
                }
            } else {
                for &off in v.iter().rev() {
                    // `base = bucket << 8` has disjoint bits from `off: u8`, so `|` and `^` are identical.
                    // mutant-skip: replace \| with \^ in ValueIndexChunkCursor::refill_next_bucket
                    let ek = EntityKey(base | (off as u64));
                    if active_skip.is_none_or(|after_ek| ek < after_ek) {
                        self.buf.push(ek);
                    }
                }
            }
            self.last_bucket = Some(bucket);
            if !self.buf.is_empty() {
                return Ok(true);
            }
        }
    }

    fn advance_main_key<R: KvRead>(&mut self, txn: &R, db: SubDbHandle) -> Result<bool> {
        let mut cur = txn.cursor(db)?;
        let step = if !self.started {
            self.started = true;
            if !self.reverse {
                cur.seek_ge(&self.start_inc)?
            } else {
                match cur.seek_ge(&self.end_exc)? {
                    Some(_) => cur.prev()?,
                    None => cur.last()?,
                }
            }
        } else if !self.reverse {
            match cur.seek_ge(&self.cur_main_key)? {
                // Within a single immutable MVCC snapshot, `cur_main_key` always exists so seek_ge lands on it.
                // mutant-skip: replace match guard k == self\.cur_main_key\.as_slice\(\) with true in ValueIndexChunkCursor::advance_main_key
                Some((k, _)) if k == self.cur_main_key.as_slice() => cur.next()?,
                other => other,
            }
        } else {
            match cur.seek_ge(&self.cur_main_key)? {
                Some(_) => cur.prev()?,
                None => cur.last()?,
            }
        };

        let Some((k, v)) = step else {
            return Ok(false);
        };
        if k.as_ref() < self.start_inc.as_slice() || k.as_ref() >= self.end_exc.as_slice() {
            return Ok(false);
        }
        self.cur_main_key.clear();
        self.cur_main_key.extend_from_slice(&k);
        self.buf.clear();
        self.buf_pos = 0;
        match decode_posting_head(&v)? {
            PostingHead::Inline(mut ks) => {
                if self.reverse {
                    ks.reverse();
                }
                let skip_pos = if let Some((ref mk, after_ek)) = self.keyset_skip
                    && mk.as_slice() == self.cur_main_key.as_slice()
                {
                    if !self.reverse {
                        ks.partition_point(|&ek| ek <= after_ek)
                    } else {
                        ks.partition_point(|&ek| ek >= after_ek)
                    }
                } else {
                    0
                };
                self.buf = ks;
                self.buf_pos = skip_pos;
                self.in_bucketed = false;
                self.last_bucket = None;
            }
            PostingHead::Bucketed(_) => {
                self.in_bucketed = true;
                self.last_bucket = None;
            }
        }
        Ok(true)
    }
}

/// Counts total matching entities across `[start_inc, end_exc)` in `TAG_MAIN` using ONLY posting
/// headers (zero `TAG_BUCKET` or `entities` reads!).
pub fn count_range_headers<R: KvRead>(txn: &R, db: SubDbHandle, start_inc: &[u8], end_exc: &[u8]) -> Result<u64> {
    if start_inc >= end_exc {
        return Ok(0);
    }
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(start_inc)?;
    let mut total = 0u64;
    while let Some((k, v)) = step {
        if k.as_ref() >= end_exc {
            break;
        }
        let n = match decode_posting_head(&v)? {
            PostingHead::Inline(ks) => ks.len() as u64,
            PostingHead::Bucketed(t) => t,
        };
        total = total.saturating_add(n);
        step = cur.next()?;
    }
    Ok(total)
}

/// Visits every `(payload, count)` entry in `[start_inc, end_exc)` over `TAG_MAIN` using ONLY
/// posting headers — ideal for zero-entity covering `Sum`, `MinMax`, and `GroupBy(counts_only)`!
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
    while let Some((k, v)) = step {
        if k.as_ref() >= end_exc {
            break;
        }
        let n = match decode_posting_head(&v)? {
            PostingHead::Inline(ks) => ks.len() as u64,
            PostingHead::Bucketed(t) => t,
        };
        f(&k[1..], n)?;
        step = cur.next()?;
    }
    Ok(())
}

/// Bounded O(1) cardinality probe over `[start_inc, end_exc)` sampling at most `max_probe_keys`
/// distinct `TAG_MAIN` keys. Returns `(count_seen, exact)` where `exact == true` iff the entire
/// range was exhausted within `max_probe_keys`.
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
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(start_inc)?;
    let mut total = 0u64;
    let mut keys_seen = 0usize;
    while let Some((k, v)) = step {
        if k.as_ref() >= end_exc {
            return Ok((total, true));
        }
        if keys_seen >= max_probe_keys {
            return Ok((total, false));
        }
        let n = match decode_posting_head(&v)? {
            PostingHead::Inline(ks) => ks.len() as u64,
            PostingHead::Bucketed(t) => t,
        };
        total = total.saturating_add(n);
        keys_seen += 1;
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
/// LMDB cursor directly to the next lexicographically viable UTF-8 key via `GuidedAction::SeekTo`.
/// Strictly enforces forward cursor progress so no callback can ever cause an infinite loop.
pub fn scan_string_keys_guided<R: KvRead, F>(txn: &R, db: SubDbHandle, mut decide: F) -> Result<Vec<(EntityKey, f64)>>
where
    F: FnMut(&str) -> Result<GuidedAction>,
{
    let mut accepted: Vec<(Vec<u8>, PostingHead, f64)> = Vec::new();
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&[TAG_MAIN, PART_STRING])?;
        while let Some((k, v)) = step {
            if k.len() < 2 || k[0] != TAG_MAIN || k[1] != PART_STRING {
                break;
            }
            let (raw_str, _) = decode_order_preserving_bytes(&k[2..])?;
            let s = String::from_utf8(raw_str)
                .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in string value index key"))?;
            match decide(&s)? {
                GuidedAction::Accept(score) => {
                    accepted.push((k[1..].to_vec(), decode_posting_head(&v)?, score));
                    step = cur.next()?;
                }
                GuidedAction::Skip => {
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
                    // Encoded PART_STRING keys always end with 0x00 0x00 while seek_key omits the terminator, so seek_key == k is unreachable.
                    // mutant-skip: replace > with >= in scan_string_keys_guided
                    if seek_key.as_slice() > k.as_ref() {
                        step = cur.seek_ge(&seek_key)?;
                    } else {
                        step = cur.next()?;
                    }
                }
                GuidedAction::Stop => break,
            }
        }
    }

    let mut out = Vec::new();
    for (payload, head, score) in accepted {
        match head {
            PostingHead::Inline(ks) => {
                for ek in ks {
                    out.push((ek, score));
                }
            }
            PostingHead::Bucketed(_) => {
                for ek in read_all_bucketed_keys(txn, db, &payload)? {
                    out.push((ek, score));
                }
            }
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
        use elmdb_sim::{SimKvConfig, SimKvStore, SimVfs};
        use elmdb_storage::{BootId, DbFlags, DurabilityGate, DurabilityMode};
        use std::path::Path;

        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([0x22; 16]));
        let (gate, _) = DurabilityGate::open(store, vfs, Path::new("/vidx_probe"), DurabilityMode::Unsafe).unwrap();
        let mut rw = gate.begin_write().unwrap();
        let db = rw.open_subdb("vidx_probe_test", DbFlags::DEFAULT).unwrap();
        for i in 0u64..5 {
            let ValueKeyClass::Indexed(p) = encode_compound_values(&[&CanonicalValue::String(format!("s{i}"))]) else {
                panic!("indexed");
            };
            insert_posting(&mut rw, db, &p, EntityKey(i + 1), false, "vidx_probe_test").unwrap();
        }
        // Add a `PART_DANGLING_REF` entry (`[TAG_MAIN, 0x06, ...]`) directly after `PART_STRING` (`0x05`)
        // to test `k[0] == TAG_MAIN && k[1] != PART_STRING` (kills second `|| -> &&` in `scan_string_keys_guided`).
        let ValueKeyClass::Indexed(dr) = encode_compound_values(&[&CanonicalValue::DanglingRef("dangling".into())])
        else {
            panic!("indexed");
        };
        insert_posting(&mut rw, db, &dr, EntityKey(99), false, "vidx_probe_test").unwrap();
        rw.commit().unwrap();

        let ro = gate.begin_read().unwrap();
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

        // Second sub-DB with ONLY a string key + raw `[TAG_BUCKET, PART_STRING, 0xFF]` (invalid UTF-8)
        // so `k[0] != TAG_MAIN && k[1] == PART_STRING` kills first `|| -> &&` in `scan_string_keys_guided`!
        let mut rw2 = gate.begin_write().unwrap();
        let db2 = rw2.open_subdb("vidx_probe_test2", DbFlags::DEFAULT).unwrap();
        let ValueKeyClass::Indexed(p0) = encode_compound_values(&[&CanonicalValue::String("only".into())]) else {
            panic!("indexed");
        };
        insert_posting(&mut rw2, db2, &p0, EntityKey(1), false, "vidx_probe_test2").unwrap();
        rw2.put(db2, &[TAG_BUCKET, PART_STRING, 0xFF, 0x00, 0x00], &[0u8; 4]).unwrap();
        rw2.commit().unwrap();

        let ro2 = gate.begin_read().unwrap();
        let hits2 = scan_string_keys_guided(&ro2, db2, |_s| Ok(GuidedAction::Accept(1.0))).unwrap();
        assert_eq!(hits2, vec![(EntityKey(1), 1.0)]);
        assert_eq!(count_without_keys(&ro2, db2).unwrap(), 0);
        drop(ro2);

        // `count_without_keys` with 2 TAG_WITHOUT keys + 1 TAG_MAIN key (kills lines 835, 842, 845).
        let mut rw2b = gate.begin_write().unwrap();
        let mut wk1 = vec![TAG_WITHOUT];
        wk1.extend_from_slice(&EntityKey(10).to_be_bytes());
        let mut wk2 = vec![TAG_WITHOUT];
        wk2.extend_from_slice(&EntityKey(20).to_be_bytes());
        rw2b.put(db2, &wk1, &[]).unwrap();
        rw2b.put(db2, &wk2, &[]).unwrap();
        rw2b.commit().unwrap();
        let ro2b = gate.begin_read().unwrap();
        assert_eq!(count_without_keys(&ro2b, db2).unwrap(), 2);
        drop(ro2b);

        // Third sub-DB: corrupt 2-byte `[TAG_MAIN, PART_STRING]` key kills `< -> ==` and `< -> <=` at line 1534!
        let mut rw3 = gate.begin_write().unwrap();
        let db3 = rw3.open_subdb("vidx_probe_test3", DbFlags::DEFAULT).unwrap();
        rw3.put(db3, &[TAG_MAIN, PART_STRING], &[0u8; 4]).unwrap();
        rw3.commit().unwrap();
        let ro3 = gate.begin_read().unwrap();
        assert_eq!(
            scan_string_keys_guided(&ro3, db3, |_| Ok(GuidedAction::Accept(1.0))).unwrap_err().code,
            ErrorCode::Corrupted
        );
        drop(ro3);

        // Fourth sub-DB: `GuidedAction::SeekTo` forward jump (skipping `"ab"`), embedded NUL (`"b\0c"`),
        // backward seek (`"a"` -> `cur.next()`), and >503-byte target truncation (kills 1553, 1559, 1565)!
        let mut rw4 = gate.begin_write().unwrap();
        let db4 = rw4.open_subdb("vidx_probe_test4", DbFlags::DEFAULT).unwrap();
        for (i, s) in ["aa", "ab", "az", "b\0c", "zz"].into_iter().enumerate() {
            let ValueKeyClass::Indexed(p) = encode_compound_values(&[&CanonicalValue::String(s.into())]) else {
                panic!("indexed");
            };
            insert_posting(&mut rw4, db4, &p, EntityKey((i + 1) as u64), false, "vidx_probe_test4").unwrap();
        }
        rw4.commit().unwrap();
        let ro4 = gate.begin_read().unwrap();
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
        use elmdb_sim::{SimKvConfig, SimKvStore, SimVfs};
        use elmdb_storage::{BootId, DbFlags, DurabilityGate, DurabilityMode};
        use std::path::Path;

        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([0x11; 16]));
        let (gate, _) = DurabilityGate::open(store, vfs, Path::new("/vidx_cov"), DurabilityMode::Unsafe).unwrap();
        let mut rw = gate.begin_write().unwrap();
        let db = rw.open_subdb("vidx_cov_test", DbFlags::DEFAULT).unwrap();
        let ValueKeyClass::Indexed(payload) = encode_compound_values(&[&CanonicalValue::Int(7)]) else {
            panic!("indexed");
        };
        for k in 1u64..=3 {
            insert_posting(&mut rw, db, &payload, EntityKey(k), false, "vidx_cov_test").unwrap();
        }
        rw.commit().unwrap();

        let ro = gate.begin_read().unwrap();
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
        assert_eq!(kcur.current_payload(), &[] as &[u8]);
        let mut kout = vec![EntityKey(998), EntityKey(999)];
        assert_eq!(kcur.next_keys(&ro, db, 1, &mut kout).unwrap(), 1);
        assert_eq!(kout.len(), 3);
        assert_eq!(kcur.next_keys(&ro, db, 5, &mut kout).unwrap(), 2);
        assert_eq!(kout, vec![EntityKey(998), EntityKey(999), EntityKey(1), EntityKey(2), EntityKey(3)]);
        assert_eq!(kcur.next_keys(&ro, db, 4, &mut kout).unwrap(), 0);
        assert!(kcur.is_done());
    }

    #[test]
    fn stack3_unique_hash_apply_delta_collision_and_all_value_variants() {
        use elmdb_engine::{RowHeader, SystemDbs, TypeId};
        use elmdb_sim::{SimKvConfig, SimKvStore, SimVfs};
        use elmdb_storage::{BootId, DbFlags, DurabilityGate, DurabilityMode};
        use std::collections::BTreeMap;
        use std::path::PathBuf;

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
        let vfs = SimVfs::new(BootId([0x44; 16]));
        let (gate, _) =
            DurabilityGate::open(store, vfs, PathBuf::from("/sim-val-uniq"), DurabilityMode::Unsafe).unwrap();
        let mut txn = gate.begin_write().unwrap();
        let dbs = SystemDbs::open_or_create(&mut txn).unwrap();
        let db = txn.open_subdb("idx_uniq_test", DbFlags::DEFAULT).unwrap();
        let fid = FieldId(1);
        let spec = ValueIndexSpec { db, index_name: "u_test", fields: &[fid], unique: true };

        let mk_row = |ext: &str, v: CanonicalValue| PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 1,
                ext_id: ext.into(),
                updated_seq: 1,
                created_at_ms: 1,
                updated_at_ms: 1,
                trashed_at_ms: 0,
            },
            fields: BTreeMap::from([(fid, v)]),
            extra: BTreeMap::new(),
        };
        let store_row =
            |txn: &mut elmdb_storage::GatedWriteTxn<'_, SimKvStore, SimVfs>, ek: EntityKey, row: &PackedRow| {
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
        use elmdb_sim::{SimKvConfig, SimKvStore, SimVfs};
        use elmdb_storage::{BootId, DbFlags, DurabilityGate, DurabilityMode};
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([0x45; 16]));
        let (gate, _) =
            DurabilityGate::open(store, vfs, PathBuf::from("/sim-val-keyset"), DurabilityMode::Unsafe).unwrap();
        let mut txn = gate.begin_write().unwrap();
        let dbs = SystemDbs::open_or_create(&mut txn).unwrap();
        let db = txn.open_subdb("idx_keyset", DbFlags::DEFAULT).unwrap();
        let fid = FieldId(1);
        let spec = ValueIndexSpec { db, index_name: "idx_keyset", fields: &[fid], unique: false };

        let mk_row = |id: &str, v: i64| PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 1,
                ext_id: id.into(),
                updated_seq: 1,
                created_at_ms: 1,
                updated_at_ms: 1,
                trashed_at_ms: 0,
            },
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

        let rtxn = gate.begin_read().unwrap();
        let ValueKeyClass::Indexed(enc20) = encode_compound_values(&[&CanonicalValue::Int(20)]) else {
            panic!("expected indexed");
        };
        let main20 = rtxn.get(db, &main_key(&enc20)).unwrap().expect("value 20 main key");
        assert_eq!(main20[0], POSTING_BUCKETED, "value 20 must spill into TAG_BUCKET postings");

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
                header: elmdb_engine::RowHeader {
                    type_id: elmdb_engine::TypeId(1),
                    flags: 0,
                    field_count: 2,
                    ext_id: "r".into(),
                    updated_seq: 1,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                },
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
}
