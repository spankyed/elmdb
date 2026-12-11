use super::*;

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
pub(super) fn skip_value_part(bytes: &[u8]) -> Result<usize> {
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

pub(super) fn main_key_prefix(payload: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + payload.len());
    k.push(TAG_MAIN);
    k.extend_from_slice(payload);
    k
}

pub(super) fn main_entity_key(payload: &[u8], key: EntityKey) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + payload.len() + 8);
    k.push(TAG_MAIN);
    k.extend_from_slice(payload);
    k.extend_from_slice(&key.to_be_bytes());
    k
}

pub(super) fn decode_main_entry_key(k: &[u8]) -> Result<(&[u8], EntityKey)> {
    if k.len() < 10 || k[0] != TAG_MAIN {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt value index TAG_MAIN key"));
    }
    let split = k.len() - 8;
    let ek = EntityKey::from_be_bytes(k[split..].try_into().expect("8"));
    Ok((&k[1..split], ek))
}
