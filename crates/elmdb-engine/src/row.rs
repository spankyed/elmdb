#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

//! Hybrid Packed-Row + 4 KiB out-of-line blob encoding (`PackedRow`) and `PackedEdge`.
//!
//! Layout guarantees:
//! - Single `MDB_INTEGERKEY` lookup reads all row metadata + inline fields (`<= 4 KiB` each,
//!   total inline payload capped at `16 KiB` by spilling largest fields first to `blobs`).
//! - `ExtraFields` (`additionalFields: true`) also respects the 4 KiB spill ceiling, spilling
//!   to `blobs` under the reserved `EXTRA_BLOB_FIELD_ID = FieldId(0)`.
//! - `FieldDir` is sorted ascending by `FieldId` for O(log F) single-field access without
//!   decoding sibling fields.
//! - Bounded streaming zstd decompression prevents 4 GiB upfront-allocation OOM bombs on
//!   corrupted length headers.

use std::cell::RefCell;
use std::collections::BTreeMap;

use elmdb_wire::{CanonicalValue, ElmdbError, ErrorCode, Result, decode_value, encode_value};

use crate::catalog::TypeDef;
use crate::ids::{EntityKey, FieldId, RelKey, RelKindId, TypeId};

/// Maximum UTF-8 byte length of an external entity ID (`ext_id` sub-DB ceiling).
pub const MAX_EXT_ID_BYTES: usize = 256;
/// Individual field values strictly larger than 4 KiB spill to the `blobs` sub-DB.
pub const INLINE_BLOB_THRESHOLD: usize = 4096;
/// Total inline payload ceiling per row; largest inline fields spill first if exceeded.
pub const MAX_INLINE_ROW_BYTES: usize = 16_384;
/// Whole-row zstd compression threshold.
pub const ROW_ZSTD_THRESHOLD: usize = 256;
/// Hard ceiling for any single decompressed row payload or out-of-line blob (64 MiB).
pub const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Reserved `FieldId(0)` used in `blobs` when `ExtraFields` exceeds `INLINE_BLOB_THRESHOLD`.
/// Declared `FieldId`s start at `1`, so `0` can never collide.
pub const EXTRA_BLOB_FIELD_ID: FieldId = FieldId(0);

const FLAG_TRASHED: u16 = 1 << 0;
const FLAG_ROW_ZSTD: u16 = 1 << 1;
const FLAG_HAS_BLOBS: u16 = 1 << 2;
const FLAG_HAS_EXTRA: u16 = 1 << 3;
const FLAG_EXTRA_SPILLED: u16 = 1 << 4;

const FIELD_FLAG_BLOB: u8 = 1 << 0;

/// Fixed 40-byte header at the front of every `PackedRow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowHeader {
    pub type_id: TypeId,
    pub flags: u16,
    pub field_count: u16,
    pub ext_id: String,
    pub updated_seq: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub trashed_at_ms: i64,
}

impl RowHeader {
    pub fn is_trashed(&self) -> bool {
        (self.flags & FLAG_TRASHED) != 0
    }

    pub fn has_blobs(&self) -> bool {
        (self.flags & FLAG_HAS_BLOBS) != 0
    }

    pub fn has_extra(&self) -> bool {
        (self.flags & FLAG_HAS_EXTRA) != 0
    }

    pub fn extra_spilled(&self) -> bool {
        (self.flags & FLAG_EXTRA_SPILLED) != 0
    }
}

/// Decoded logical representation of a stored entity row (declared + optional extra fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedRow {
    pub header: RowHeader,
    pub fields: BTreeMap<FieldId, CanonicalValue>,
    pub extra: BTreeMap<String, CanonicalValue>,
}

/// Output of encoding a `PackedRow`: compact inline row bytes plus any fields spilled to `blobs`.
#[derive(Debug, Clone)]
pub struct EncodedRow {
    pub row_bytes: Vec<u8>,
    pub blobs: Vec<(FieldId, Vec<u8>)>,
    pub blob_field_ids: Vec<FieldId>,
}

/// Encodes `row` into hybrid packed-row bytes + spilled `blobs` payloads.
pub fn encode_row(row: &PackedRow) -> Result<EncodedRow> {
    if row.header.ext_id.is_empty() || row.header.ext_id.len() > MAX_EXT_ID_BYTES {
        return Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            format!("external ID length {} out of 1..={MAX_EXT_ID_BYTES}", row.header.ext_id.len()),
        ));
    }

    let field_count_u16 = u16::try_from(row.fields.len())
        .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "declared field count > 65535"))?;

    // 1. Canonical-encode every declared field and identify initial > 4 KiB spills.
    let mut encoded_fields: Vec<(FieldId, Vec<u8>, bool)> = Vec::with_capacity(row.fields.len());
    let mut inline_total = 0usize;
    for (&fid, val) in &row.fields {
        let mut bytes = Vec::new();
        encode_value(val, &mut bytes);
        if bytes.len() > MAX_DECOMPRESSED_BYTES {
            return Err(ElmdbError::new(ErrorCode::ResourceLimit, "field value exceeds 64 MiB limit"));
        }
        let spill = bytes.len() > INLINE_BLOB_THRESHOLD;
        if !spill {
            inline_total = inline_total.saturating_add(bytes.len());
        }
        encoded_fields.push((fid, bytes, spill));
    }

    // 2. Encode ExtraFields and spill to `EXTRA_BLOB_FIELD_ID` if > 4 KiB.
    let mut extra_buf = Vec::new();
    let mut extra_spilled = false;
    if !row.extra.is_empty() {
        let extra_cnt = u32::try_from(row.extra.len())
            .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "extra field count overflow"))?;
        extra_buf.extend_from_slice(&extra_cnt.to_le_bytes());
        for (k, v) in &row.extra {
            let klen = u32::try_from(k.len())
                .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "extra key length overflow"))?;
            extra_buf.extend_from_slice(&klen.to_le_bytes());
            extra_buf.extend_from_slice(k.as_bytes());
            encode_value(v, &mut extra_buf);
        }
        if extra_buf.len() > MAX_DECOMPRESSED_BYTES {
            return Err(ElmdbError::new(ErrorCode::ResourceLimit, "extra fields exceed 64 MiB limit"));
        }
        if extra_buf.len() > INLINE_BLOB_THRESHOLD {
            extra_spilled = true;
        } else {
            inline_total = inline_total.saturating_add(extra_buf.len());
        }
    }

    // 3. Enforce 16 KiB total inline row cap by spilling largest inline declared fields first.
    if inline_total > MAX_INLINE_ROW_BYTES {
        let mut order: Vec<(usize, usize)> = encoded_fields
            .iter()
            .enumerate()
            .filter(|(_, (_, _, spilled))| !*spilled)
            .map(|(i, (_, bytes, _))| (i, bytes.len()))
            .collect();
        order.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (idx, len) in order {
            if let Some(slot) = encoded_fields.get_mut(idx) {
                inline_total = inline_total.saturating_sub(len);
                slot.2 = true;
            }
            if inline_total <= MAX_INLINE_ROW_BYTES {
                break;
            }
        }
        if inline_total > MAX_INLINE_ROW_BYTES && !extra_buf.is_empty() && !extra_spilled {
            extra_spilled = true;
        }
    }

    let mut blobs = Vec::new();
    let mut blob_field_ids = Vec::new();

    if extra_spilled {
        blobs.push((EXTRA_BLOB_FIELD_ID, compress_blob(&extra_buf)?));
        blob_field_ids.push(EXTRA_BLOB_FIELD_ID);
    }

    let dir_bytes = encoded_fields.len() * 8;
    let inline_extra_bytes = if !extra_buf.is_empty() && !extra_spilled { 4 + extra_buf.len() } else { 0 };
    let values_base = dir_bytes + inline_extra_bytes;

    let mut values_buf = Vec::with_capacity(inline_total);
    let mut dir_buf = Vec::with_capacity(dir_bytes);

    for (fid, bytes, spilled) in encoded_fields {
        if spilled {
            let blob_val = compress_blob(&bytes)?;
            blobs.push((fid, blob_val));
            blob_field_ids.push(fid);
            dir_buf.extend_from_slice(&fid.0.to_le_bytes());
            dir_buf.push(0);
            dir_buf.push(FIELD_FLAG_BLOB);
            let blen = u32::try_from(bytes.len())
                .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "blob length > u32"))?;
            dir_buf.extend_from_slice(&blen.to_le_bytes());
        } else {
            let offset = u32::try_from(values_base + values_buf.len())
                .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "inline row offset > u32"))?;
            values_buf.extend_from_slice(&bytes);
            dir_buf.extend_from_slice(&fid.0.to_le_bytes());
            dir_buf.push(0);
            dir_buf.push(0);
            dir_buf.extend_from_slice(&offset.to_le_bytes());
        }
    }

    let mut payload = Vec::with_capacity(values_base + values_buf.len());
    payload.extend_from_slice(&dir_buf);
    if !extra_buf.is_empty() && !extra_spilled {
        let elen = u32::try_from(extra_buf.len())
            .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "extra payload > u32"))?;
        payload.extend_from_slice(&elen.to_le_bytes());
        payload.extend_from_slice(&extra_buf);
    }
    payload.extend_from_slice(&values_buf);

    let mut flags = row.header.flags & FLAG_TRASHED;
    if !blobs.is_empty() {
        flags |= FLAG_HAS_BLOBS;
    }
    if !row.extra.is_empty() {
        flags |= FLAG_HAS_EXTRA;
    }
    if extra_spilled {
        flags |= FLAG_EXTRA_SPILLED;
    }

    let final_payload = if payload.len() >= ROW_ZSTD_THRESHOLD {
        match zstd::bulk::compress(&payload, 1) {
            Ok(compressed) if compressed.len() + 4 < payload.len() => {
                flags |= FLAG_ROW_ZSTD;
                let orig = u32::try_from(payload.len())
                    .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "row payload > u32"))?;
                let mut framed = Vec::with_capacity(4 + compressed.len());
                framed.extend_from_slice(&orig.to_le_bytes());
                framed.extend_from_slice(&compressed);
                framed
            }
            _ => payload,
        }
    } else {
        payload
    };

    let ext_bytes = row.header.ext_id.as_bytes();
    let mut row_bytes = Vec::with_capacity(40 + ext_bytes.len() + final_payload.len());
    row_bytes.extend_from_slice(&row.header.type_id.0.to_le_bytes());
    row_bytes.extend_from_slice(&flags.to_le_bytes());
    row_bytes.extend_from_slice(&field_count_u16.to_le_bytes());
    row_bytes.extend_from_slice(&(ext_bytes.len() as u16).to_le_bytes());
    row_bytes.extend_from_slice(&row.header.updated_seq.to_le_bytes());
    row_bytes.extend_from_slice(&row.header.created_at_ms.to_le_bytes());
    row_bytes.extend_from_slice(&row.header.updated_at_ms.to_le_bytes());
    row_bytes.extend_from_slice(&row.header.trashed_at_ms.to_le_bytes());
    row_bytes.extend_from_slice(ext_bytes);
    row_bytes.extend_from_slice(&final_payload);

    Ok(EncodedRow { row_bytes, blobs, blob_field_ids })
}

/// Checked cursor over untrusted row/edge/blob bytes (zero raw slice indexing).
struct ByteCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize, err_msg: &'static str) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, err_msg))?;
        let slice = self.buf.get(self.pos..end).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, err_msg))?;
        self.pos = end;
        Ok(slice)
    }

    fn take_array<const N: usize>(&mut self, err_msg: &'static str) -> Result<[u8; N]> {
        self.take(N, err_msg)?.try_into().map_err(|_| ElmdbError::new(ErrorCode::Corrupted, err_msg))
    }

    fn read_u8(&mut self, err_msg: &'static str) -> Result<u8> {
        let [b] = self.take_array::<1>(err_msg)?;
        Ok(b)
    }

    fn read_u16(&mut self, err_msg: &'static str) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take_array::<2>(err_msg)?))
    }

    fn read_u32(&mut self, err_msg: &'static str) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take_array::<4>(err_msg)?))
    }

    fn read_u64(&mut self, err_msg: &'static str) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take_array::<8>(err_msg)?))
    }

    fn read_i64(&mut self, err_msg: &'static str) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take_array::<8>(err_msg)?))
    }

    fn remaining(&self) -> &'a [u8] {
        self.buf.get(self.pos..).unwrap_or(&[])
    }
}

fn read_dir_entry(dir: &[u8], idx: usize) -> Result<(FieldId, u8, usize)> {
    let off = idx.checked_mul(8).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset overflow"))?;
    let entry: [u8; 8] = dir
        .get(off..off.saturating_add(8))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated FieldDir"))?;
    let fid = FieldId(u16::from_le_bytes([entry[0], entry[1]]));
    let fflags = entry[3];
    let val_off = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]) as usize;
    Ok((fid, fflags, val_off))
}

/// Decodes ONLY the fixed header + `ext_id` of a `PackedRow` (zero decompression, zero field decoding!).
pub fn decode_row_header(bytes: &[u8]) -> Result<(RowHeader, usize)> {
    let mut cur = ByteCursor::new(bytes);
    let type_id = TypeId(cur.read_u16("truncated PackedRow header")?);
    let flags = cur.read_u16("truncated PackedRow header")?;
    let field_count = cur.read_u16("truncated PackedRow header")?;
    let ext_len = usize::from(cur.read_u16("truncated PackedRow header")?);
    if ext_len == 0 || ext_len > MAX_EXT_ID_BYTES {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("corrupt external_id length {ext_len} in PackedRow"),
        ));
    }
    let updated_seq = cur.read_u64("truncated PackedRow header")?;
    let created_at_ms = cur.read_i64("truncated PackedRow header")?;
    let updated_at_ms = cur.read_i64("truncated PackedRow header")?;
    let trashed_at_ms = cur.read_i64("truncated PackedRow header")?;
    let ext_bytes = cur.take(ext_len, "truncated PackedRow external_id")?;
    let ext_id = std::str::from_utf8(ext_bytes)
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid UTF-8 external_id in PackedRow"))?
        .to_owned();

    Ok((
        RowHeader { type_id, flags, field_count, ext_id, updated_seq, created_at_ms, updated_at_ms, trashed_at_ms },
        cur.pos,
    ))
}

const ZSTD_CHUNK_CAP: usize = 65_536;

elmdb_storage::locks::sync::thread_local! {
    #[allow(clippy::missing_const_for_thread_local)]
    static ZSTD_RAW_DECODER: RefCell<Option<zstd::stream::raw::Decoder<'static>>> = RefCell::new(None);
}

/// Bounded streaming zstd decompression reusing a thread-local raw decoder: eliminates the ~256 KiB
/// per-row `BufReader` + stream buffer allocations of `zstd::stream::Decoder::new`, caps libzstd's
/// window allocation (`WindowLogMax(22)` = 4 MiB), never trusts `expected_len` for upfront allocation
/// above 64 KiB (defeating 4 GiB OOM bomb headers), and enforces `decompressed.len() == expected_len <= max_bytes`.
fn decompress_zstd_bounded(compressed: &[u8], expected_len: usize, max_bytes: usize) -> Result<Vec<u8>> {
    use zstd::stream::raw::{DParameter, Decoder, InBuffer, Operation, OutBuffer};
    if expected_len > max_bytes {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("zstd header length {expected_len} exceeds max {max_bytes}"),
        ));
    }
    if compressed.is_empty() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "empty zstd compressed payload"));
    }
    ZSTD_RAW_DECODER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let dec = match slot.as_mut() {
            Some(dec) => {
                dec.reinit()
                    .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, format!("zstd decoder reinit failed: {e}")))?;
                dec
            }
            None => {
                let mut fresh = Decoder::new()
                    .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, format!("zstd decoder init failed: {e}")))?;
                fresh
                    .set_parameter(DParameter::WindowLogMax(22))
                    .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, format!("zstd window_log_max failed: {e}")))?;
                slot.insert(fresh)
            }
        };
        let mut out = Vec::with_capacity(expected_len.min(ZSTD_CHUNK_CAP));
        let mut in_pos = 0usize;
        loop {
            let before = (in_pos, out.len());
            // Reserve only up to `expected_len` in bounded chunks so `out.capacity()` never
            // doubles past `expected_len`/`MAX_DECOMPRESSED_BYTES`, while still letting `dec.run`
            // consume trailing frame epilogue/checksum bytes once `out.len() == expected_len`
            // (and rejecting any extra decompressed byte via the no-progress guard below).
            let step = (expected_len - out.len()).min(ZSTD_CHUNK_CAP);
            out.reserve_exact(step);
            let in_slice = compressed
                .get(in_pos..)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "zstd input offset out of bounds"))?;
            let mut input = InBuffer::around(in_slice);
            let mut output = OutBuffer::around_pos(&mut out, before.1);
            let remaining = dec
                .run(&mut input, &mut output)
                .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, format!("zstd decompress failed: {e}")))?;
            in_pos += input.pos();
            if remaining == 0 {
                break;
            }
            if (in_pos, out.len()) == before {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "zstd frame truncated or exceeds header length"));
            }
        }
        if in_pos != compressed.len() || out.len() != expected_len {
            return Err(ElmdbError::new(
                ErrorCode::Corrupted,
                format!("zstd decompressed length {} != header {expected_len}", out.len()),
            ));
        }
        Ok(out)
    })
}

fn decompress_payload(flags: u16, raw: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    if (flags & FLAG_ROW_ZSTD) == 0 {
        return Ok(std::borrow::Cow::Borrowed(raw));
    }
    let mut cur = ByteCursor::new(raw);
    let orig_len = cur.read_u32("truncated zstd row payload")? as usize;
    let decompressed = decompress_zstd_bounded(cur.remaining(), orig_len, MAX_DECOMPRESSED_BYTES)?;
    Ok(std::borrow::Cow::Owned(decompressed))
}

/// Decodes a single declared field via O(log F) binary search in `FieldDir` without decoding siblings!
pub fn decode_single_field<F>(bytes: &[u8], target: FieldId, mut load_blob: F) -> Result<Option<CanonicalValue>>
where
    F: FnMut(FieldId) -> Result<Option<Vec<u8>>>,
{
    let (header, payload_offset) = decode_row_header(bytes)?;
    let raw_payload = bytes
        .get(payload_offset..)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated PackedRow payload"))?;
    let payload = decompress_payload(header.flags, raw_payload)?;
    let count = usize::from(header.field_count);
    let dir_end = count * 8;
    let dir = payload.get(..dir_end).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated FieldDir"))?;
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (fid, fflags, val_off) = read_dir_entry(dir, mid)?;
        match fid.0.cmp(&target.0) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                if (fflags & FIELD_FLAG_BLOB) != 0 {
                    let raw_blob = load_blob(target)?.ok_or_else(|| {
                        ElmdbError::new(ErrorCode::Corrupted, format!("missing blob for field {target:?}"))
                    })?;
                    let decompressed = decompress_blob(&raw_blob)?;
                    let (val, consumed) = decode_value(&decompressed)?;
                    if consumed != decompressed.len() {
                        return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in blob value"));
                    }
                    return Ok(Some(val));
                }
                if val_off < dir_end {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset out of bounds"));
                }
                let val_slice = payload
                    .get(val_off..)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset out of bounds"))?;
                let (val, _) = decode_value(val_slice)?;
                return Ok(Some(val));
            }
        }
    }
    Ok(None)
}

/// Decodes a complete `PackedRow`, loading any spilled blobs via `load_blob`.
pub fn decode_row<F>(bytes: &[u8], load_blob: F) -> Result<PackedRow>
where
    F: FnMut(FieldId) -> Result<Option<Vec<u8>>>,
{
    decode_row_filtered(bytes, true, |_| true, load_blob)
}

/// Decodes only declared fields matching `include`, skipping unprojected fields, blobs, and `ExtraFields`.
pub fn decode_row_projected<F, P>(bytes: &[u8], include: P, load_blob: F) -> Result<PackedRow>
where
    F: FnMut(FieldId) -> Result<Option<Vec<u8>>>,
    P: Fn(FieldId) -> bool,
{
    decode_row_filtered(bytes, false, include, load_blob)
}

fn decode_row_filtered<F, P>(bytes: &[u8], include_extra: bool, include: P, mut load_blob: F) -> Result<PackedRow>
where
    F: FnMut(FieldId) -> Result<Option<Vec<u8>>>,
    P: Fn(FieldId) -> bool,
{
    let (header, payload_offset) = decode_row_header(bytes)?;
    let raw_payload = bytes
        .get(payload_offset..)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated PackedRow payload"))?;
    let payload = decompress_payload(header.flags, raw_payload)?;
    let count = usize::from(header.field_count);
    let dir_end = count * 8;
    let dir = payload.get(..dir_end).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated FieldDir"))?;

    let mut extra = BTreeMap::new();
    let values_base = if header.has_extra() {
        if header.extra_spilled() {
            if include_extra {
                let raw_blob = load_blob(EXTRA_BLOB_FIELD_ID)?
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "missing spilled ExtraFields blob"))?;
                let extra_slice = decompress_blob(&raw_blob)?;
                decode_extra_slice(&extra_slice, &mut extra)?;
            }
            dir_end
        } else {
            let extra_tail = payload
                .get(dir_end..)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated ExtraFields length"))?;
            let mut ecur = ByteCursor::new(extra_tail);
            let extra_len = ecur.read_u32("truncated ExtraFields length")? as usize;
            let extra_slice = ecur.take(extra_len, "truncated ExtraFields payload")?;
            if include_extra {
                decode_extra_slice(extra_slice, &mut extra)?;
            }
            dir_end
                .checked_add(ecur.pos)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "extra payload offset overflow"))?
        }
    } else {
        dir_end
    };

    let mut fields = BTreeMap::new();
    for i in 0..count {
        let (fid, fflags, val_off) = read_dir_entry(dir, i)?;
        if !include(fid) {
            continue;
        }
        let val = if (fflags & FIELD_FLAG_BLOB) != 0 {
            let raw_blob = load_blob(fid)?
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing blob for field {fid:?}")))?;
            let decompressed = decompress_blob(&raw_blob)?;
            let (v, consumed) = decode_value(&decompressed)?;
            if consumed != decompressed.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in blob value"));
            }
            v
        } else {
            if val_off < values_base {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset out of bounds"));
            }
            let val_slice = payload
                .get(val_off..)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset out of bounds"))?;
            decode_value(val_slice)?.0
        };
        fields.insert(fid, val);
    }

    Ok(PackedRow { header, fields, extra })
}

fn decode_extra_slice(extra_slice: &[u8], out: &mut BTreeMap<String, CanonicalValue>) -> Result<()> {
    let mut cur = ByteCursor::new(extra_slice);
    let extra_count = cur.read_u32("truncated ExtraFields count")? as usize;
    for _ in 0..extra_count {
        let klen = cur.read_u32("truncated extra key len")? as usize;
        let key_bytes = cur.take(klen, "truncated extra key")?;
        let key = std::str::from_utf8(key_bytes)
            .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid UTF-8 extra key"))?
            .to_owned();
        let (val, consumed) = decode_value(cur.remaining())?;
        cur.pos = cur
            .pos
            .checked_add(consumed)
            .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "extra value offset overflow"))?;
        out.insert(key, val);
    }
    if cur.pos != extra_slice.len() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in ExtraFields"));
    }
    Ok(())
}

/// Returns the list of `FieldId`s (including `EXTRA_BLOB_FIELD_ID` if spilled) stored in `blobs`.
pub fn blob_field_ids_of(bytes: &[u8]) -> Result<Vec<FieldId>> {
    let (header, payload_offset) = decode_row_header(bytes)?;
    if !header.has_blobs() {
        return Ok(Vec::new());
    }
    let raw_payload = bytes
        .get(payload_offset..)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated PackedRow payload"))?;
    let payload = decompress_payload(header.flags, raw_payload)?;
    let count = usize::from(header.field_count);
    let dir_end = count * 8;
    let dir = payload.get(..dir_end).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated FieldDir"))?;
    let mut out = Vec::new();
    if header.extra_spilled() {
        out.push(EXTRA_BLOB_FIELD_ID);
    }
    for i in 0..count {
        let (fid, fflags, _) = read_dir_entry(dir, i)?;
        if (fflags & FIELD_FLAG_BLOB) != 0 {
            out.push(fid);
        }
    }
    Ok(out)
}

pub fn blob_key(entity: EntityKey, field: FieldId) -> [u8; 10] {
    let e = entity.to_be_bytes();
    let f = field.0.to_be_bytes();
    [e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7], f[0], f[1]]
}

fn compress_blob(raw: &[u8]) -> Result<Vec<u8>> {
    if let Ok(compressed) = zstd::bulk::compress(raw, 1)
        && compressed.len() + 5 < raw.len() + 1
    {
        let orig =
            u32::try_from(raw.len()).map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "blob exceeds u32"))?;
        let mut out = Vec::with_capacity(5 + compressed.len());
        out.push(0x01);
        out.extend_from_slice(&orig.to_le_bytes());
        out.extend_from_slice(&compressed);
        return Ok(out);
    }
    let mut out = Vec::with_capacity(1 + raw.len());
    out.push(0x00);
    out.extend_from_slice(raw);
    Ok(out)
}

fn decompress_blob(stored: &[u8]) -> Result<Vec<u8>> {
    let mut cur = ByteCursor::new(stored);
    match cur.read_u8("empty blob record")? {
        0x00 => {
            let body = cur.remaining();
            if body.len() > MAX_DECOMPRESSED_BYTES {
                return Err(ElmdbError::new(
                    ErrorCode::Corrupted,
                    format!("uncompressed blob length {} exceeds max {MAX_DECOMPRESSED_BYTES}", body.len()),
                ));
            }
            Ok(body.to_vec())
        }
        0x01 => {
            let orig_len = cur.read_u32("truncated compressed blob")? as usize;
            decompress_zstd_bounded(cur.remaining(), orig_len, MAX_DECOMPRESSED_BYTES)
        }
        other => Err(ElmdbError::new(ErrorCode::Corrupted, format!("unknown blob tag {other}"))),
    }
}

/// Primary edge record stored in `relations` (`MDB_INTEGERKEY`: `RelKey(u64)`).
#[derive(Debug, Clone, PartialEq)]
pub struct PackedEdge {
    pub key: RelKey,
    pub kind: RelKindId,
    pub src: EntityKey,
    pub dst: EntityKey,
    pub weight: f64,
    pub created_at_ms: i64,
    pub info: Option<CanonicalValue>,
}

impl PackedEdge {
    pub fn encode(&self) -> Vec<u8> {
        let w = if self.weight == 0.0 { 0.0 } else { self.weight };
        let mut out = Vec::with_capacity(48);
        out.extend_from_slice(&self.kind.0.to_le_bytes());
        out.extend_from_slice(&self.src.0.to_le_bytes());
        out.extend_from_slice(&self.dst.0.to_le_bytes());
        out.extend_from_slice(&w.to_bits().to_le_bytes());
        out.extend_from_slice(&self.created_at_ms.to_le_bytes());
        match &self.info {
            Some(v) => {
                out.push(1);
                encode_value(v, &mut out);
            }
            None => out.push(0),
        }
        out
    }

    pub fn decode(key: RelKey, bytes: &[u8]) -> Result<Self> {
        let mut cur = ByteCursor::new(bytes);
        let kind = RelKindId(cur.read_u16("truncated PackedEdge")?);
        let src = EntityKey(cur.read_u64("truncated PackedEdge")?);
        let dst = EntityKey(cur.read_u64("truncated PackedEdge")?);
        let weight = f64::from_bits(cur.read_u64("truncated PackedEdge")?);
        if !weight.is_finite() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "non-finite weight in PackedEdge"));
        }
        let created_at_ms = cur.read_i64("truncated PackedEdge")?;
        let info = match cur.read_u8("truncated PackedEdge")? {
            0 => {
                if !cur.remaining().is_empty() {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in PackedEdge"));
                }
                None
            }
            1 => {
                let tail = cur.remaining();
                let (v, consumed) = decode_value(tail)?;
                if consumed != tail.len() {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in PackedEdge info"));
                }
                Some(v)
            }
            other => {
                return Err(ElmdbError::new(ErrorCode::Corrupted, format!("bad PackedEdge info tag {other}")));
            }
        };
        Ok(Self { key, kind, src, dst, weight, created_at_ms, info })
    }
}

trait FieldMapAccess {
    type Value;
    fn contains_id(&self, id: FieldId) -> bool;
    fn take_id(&mut self, id: FieldId) -> Option<Self::Value>;
}

impl FieldMapAccess for BTreeMap<FieldId, CanonicalValue> {
    type Value = CanonicalValue;
    fn contains_id(&self, id: FieldId) -> bool {
        self.contains_key(&id)
    }
    fn take_id(&mut self, id: FieldId) -> Option<CanonicalValue> {
        self.remove(&id)
    }
}

impl<'a> FieldMapAccess for &'a BTreeMap<FieldId, CanonicalValue> {
    type Value = &'a CanonicalValue;
    fn contains_id(&self, id: FieldId) -> bool {
        self.contains_key(&id)
    }
    fn take_id(&mut self, id: FieldId) -> Option<&'a CanonicalValue> {
        self.get(&id)
    }
}

trait ExtraMapAccess {
    type Key;
    type Value;
    fn contains_name(&self, name: &str) -> bool;
    fn key_str(k: &Self::Key) -> &str;
    fn key_into_string(k: Self::Key) -> String;
    fn into_entries(self) -> impl Iterator<Item = (Self::Key, Self::Value)>;
}

impl ExtraMapAccess for BTreeMap<String, CanonicalValue> {
    type Key = String;
    type Value = CanonicalValue;
    fn contains_name(&self, name: &str) -> bool {
        self.contains_key(name)
    }
    fn key_str(k: &String) -> &str {
        k.as_str()
    }
    fn key_into_string(k: String) -> String {
        k
    }
    fn into_entries(self) -> impl Iterator<Item = (String, CanonicalValue)> {
        self.into_iter()
    }
}

impl<'a> ExtraMapAccess for &'a BTreeMap<String, CanonicalValue> {
    type Key = &'a String;
    type Value = &'a CanonicalValue;
    fn contains_name(&self, name: &str) -> bool {
        self.contains_key(name)
    }
    fn key_str(k: &&'a String) -> &'a str {
        k.as_str()
    }
    fn key_into_string(k: &'a String) -> String {
        k.clone()
    }
    fn into_entries(self) -> impl Iterator<Item = (&'a String, &'a CanonicalValue)> {
        self.iter()
    }
}

/// Single authoritative 3-tier field resolution engine shared by `resolve_row_fields_parts`
/// and `visit_resolved_row_fields_owned`.
///
/// Precedence: **Active Declared (exclusively owns its name) > Extra > Archived Declared (highest `FieldId`)**.
/// Emits only winning `(name, value)` pairs — shadowed archived or extra values are never emitted.
fn visit_resolved_fields_impl<FMap, EMap, V, E>(
    tdef: &TypeDef,
    mut packed_fields: FMap,
    extra: EMap,
    mut emit: impl FnMut(String, V) -> std::result::Result<(), E>,
) -> std::result::Result<(), E>
where
    FMap: FieldMapAccess<Value = V>,
    EMap: ExtraMapAccess<Value = V>,
{
    // Tier 3 (lowest): Archived declared fields (highest `FieldId` wins), skipping any name
    // owned by an active declared field, shadowed by `extra`, or shadowed by a higher-`FieldId`
    // present archived field with the same name.
    for fdef in &tdef.fields {
        if !fdef.archived || tdef.field_by_name(&fdef.name).is_some() || extra.contains_name(&fdef.name) {
            continue;
        }
        let shadowed_by_higher_archived = tdef.fields.iter().any(|other| {
            other.archived && other.name == fdef.name && other.id > fdef.id && packed_fields.contains_id(other.id)
        });
        if shadowed_by_higher_archived {
            continue;
        }
        if let Some(v) = packed_fields.take_id(fdef.id) {
            emit(fdef.name.clone(), v)?;
        }
    }
    // Tier 2: Extra fields (override archived fields of the same name; excluded if an active
    // declared field owns the name).
    for (k, v) in extra.into_entries() {
        if tdef.field_by_name(EMap::key_str(&k)).is_none() {
            emit(EMap::key_into_string(k), v)?;
        }
    }
    // Tier 1 (highest): Active declared fields.
    for fdef in &tdef.fields {
        if !fdef.archived
            && let Some(v) = packed_fields.take_id(fdef.id)
        {
            emit(fdef.name.clone(), v)?;
        }
    }
    Ok(())
}

/// Visits only the winning `(name, value)` pairs of an owned row using the canonical 3-tier
/// precedence (`Active Declared > Extra > Archived Declared (highest FieldId)`), moving values
/// out of `packed_fields` and `extra` without cloning and without touching shadowed losers.
pub fn visit_resolved_row_fields_owned<F, E>(
    tdef: &TypeDef,
    packed_fields: BTreeMap<FieldId, CanonicalValue>,
    extra: BTreeMap<String, CanonicalValue>,
    emit: F,
) -> std::result::Result<(), E>
where
    F: FnMut(String, CanonicalValue) -> std::result::Result<(), E>,
{
    visit_resolved_fields_impl(tdef, packed_fields, extra, emit)
}

/// Single authoritative 3-tier field resolution across engine, query, and protocol layers.
///
/// Precedence: **Active Declared (exclusively owns its name) > Extra > Archived Declared (highest `FieldId`)**.
/// When a field name is actively declared on `tdef`, only its active `FieldId` value is visible
/// (so `get()`, `getField()`, `query(Rows)`, filters, and indexes always agree 100% and an unset
/// declared field never resurrects a stale shadowed `extra` or archived entry). When no active
/// declared field owns a name, `extra` beats archived declared fields, and among archived declared
/// fields the highest `FieldId` wins.
pub fn resolve_row_fields_parts(
    tdef: &TypeDef,
    packed_fields: &BTreeMap<FieldId, CanonicalValue>,
    extra: &BTreeMap<String, CanonicalValue>,
) -> BTreeMap<String, CanonicalValue> {
    let mut out = BTreeMap::new();
    let Ok(()) =
        visit_resolved_fields_impl::<_, _, _, std::convert::Infallible>(tdef, packed_fields, extra, |name, val| {
            let prev = out.insert(name, val.clone());
            debug_assert!(prev.is_none(), "visit_resolved_fields_impl must emit each winning field name at most once");
            Ok(())
        });
    out
}

/// Resolves all fields of a `PackedRow` using the canonical 3-tier precedence
/// (`Active Declared > Extra > Archived`).
pub fn resolve_row_fields(tdef: &TypeDef, packed: &PackedRow) -> BTreeMap<String, CanonicalValue> {
    resolve_row_fields_parts(tdef, &packed.fields, &packed.extra)
}

/// Resolves a single named field of a `PackedRow` using the canonical 3-tier precedence
/// (`Active Declared > Extra > Archived Declared (highest FieldId)`).
pub fn resolve_single_field(tdef: &TypeDef, packed: &PackedRow, name: &str) -> Option<CanonicalValue> {
    if let Some(fdef) = tdef.field_by_name(name) {
        return packed.fields.get(&fdef.id).cloned();
    }
    if let Some(v) = packed.extra.get(name) {
        return Some(v.clone());
    }
    for fdef in tdef.fields.iter().rev() {
        if fdef.archived
            && fdef.name == name
            && let Some(v) = packed.fields.get(&fdef.id)
        {
            return Some(v.clone());
        }
    }
    None
}

pub fn make_trashed_flags(trashed: bool) -> u16 {
    if trashed { FLAG_TRASHED } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_row_spills_blobs_over_4kb_and_supports_single_field_lookup() {
        let big = "x".repeat(5000);
        let mut fields = BTreeMap::new();
        fields.insert(FieldId(1), CanonicalValue::String("short".into()));
        fields.insert(FieldId(2), CanonicalValue::String(big.clone()));
        fields.insert(FieldId(3), CanonicalValue::Int(42));
        let mut extra = BTreeMap::new();
        extra.insert("dyn_key".into(), CanonicalValue::Bool(true));

        let row = PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 3,
                ext_id: "Doc-1".into(),
                updated_seq: 7,
                created_at_ms: 100,
                updated_at_ms: 200,
                trashed_at_ms: 0,
            },
            fields,
            extra,
        };

        let encoded = encode_row(&row).unwrap();
        assert_eq!(encoded.blob_field_ids, vec![FieldId(2)]);
        assert!(encoded.row_bytes.len() < 256);

        let blob_map: BTreeMap<FieldId, Vec<u8>> = encoded.blobs.into_iter().collect();
        let f3 = decode_single_field(&encoded.row_bytes, FieldId(3), |_| panic!("should not read blob")).unwrap();
        assert_eq!(f3, Some(CanonicalValue::Int(42)));

        let decoded = decode_row(&encoded.row_bytes, |fid| Ok(blob_map.get(&fid).cloned())).unwrap();
        assert_eq!(decoded.fields.get(&FieldId(2)), Some(&CanonicalValue::String(big)));
        assert_eq!(decoded.extra.get("dyn_key"), Some(&CanonicalValue::Bool(true)));

        // Projected decode must skip unprojected blobs and inline extra fields completely.
        let projected =
            decode_row_projected(&encoded.row_bytes, |fid| fid == FieldId(3), |_| panic!("must not read blob"))
                .unwrap();
        assert_eq!(projected.fields.len(), 1);
        assert_eq!(projected.fields.get(&FieldId(3)), Some(&CanonicalValue::Int(42)));
        assert!(projected.extra.is_empty());
    }

    #[test]
    fn large_extra_fields_spill_and_zstd_bomb_header_is_rejected_without_oom() {
        let mut extra = BTreeMap::new();
        extra.insert("huge".into(), CanonicalValue::String("Z".repeat(6000)));
        let row = PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 0,
                ext_id: "Doc-2".into(),
                updated_seq: 1,
                created_at_ms: 0,
                updated_at_ms: 0,
                trashed_at_ms: 0,
            },
            fields: BTreeMap::new(),
            extra,
        };
        let encoded = encode_row(&row).unwrap();
        assert!(encoded.blob_field_ids.contains(&EXTRA_BLOB_FIELD_ID));
        let blob_map: BTreeMap<FieldId, Vec<u8>> = encoded.blobs.into_iter().collect();
        let decoded = decode_row(&encoded.row_bytes, |fid| Ok(blob_map.get(&fid).cloned())).unwrap();
        assert_eq!(decoded.extra.get("huge"), Some(&CanonicalValue::String("Z".repeat(6000))));
        // Projected decode must skip spilled ExtraFields blob completely.
        let projected_extra =
            decode_row_projected(&encoded.row_bytes, |_| false, |_| panic!("must not read spilled extra")).unwrap();
        assert!(projected_extra.fields.is_empty());
        assert!(projected_extra.extra.is_empty());

        // Corrupt zstd length header to u32::MAX -> rejected cleanly with Corrupted (never OOMs!).
        let fake_bomb = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
        let err = decompress_blob(&fake_bomb).unwrap_err();
        assert_eq!(err.code, ErrorCode::Corrupted);

        // Multi-chunk (> 64 KiB) streaming decompression, exact-max boundary, zip-bomb truncation,
        // short-output mismatch, truncated frame, and empty compressed payload.
        let large_plain: Vec<u8> = (0..(96 * 1024)).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        let large_comp = zstd::bulk::compress(&large_plain, 1).unwrap();
        let large_out = decompress_zstd_bounded(&large_comp, large_plain.len(), large_plain.len()).unwrap();
        assert_eq!(large_out, large_plain, "multi-chunk >64KiB blob must roundtrip at exact max_bytes boundary");
        assert!(
            large_out.capacity() <= large_plain.len(),
            "reserve_exact must never double capacity past expected_len: cap={} len={}",
            large_out.capacity(),
            large_plain.len()
        );
        // Header claims 1 byte smaller than actual decompressed output (zip-bomb boundary).
        assert_eq!(
            decompress_zstd_bounded(&large_comp, large_plain.len() - 1, MAX_DECOMPRESSED_BYTES).unwrap_err().code,
            ErrorCode::Corrupted
        );
        // Header claims smaller length than actual decompressed output (zip bomb).
        assert_eq!(
            decompress_zstd_bounded(&large_comp, 100, MAX_DECOMPRESSED_BYTES).unwrap_err().code,
            ErrorCode::Corrupted
        );
        // Header claims larger length than actual decompressed output.
        assert_eq!(
            decompress_zstd_bounded(&large_comp, large_plain.len() + 10, MAX_DECOMPRESSED_BYTES).unwrap_err().code,
            ErrorCode::Corrupted
        );
        // Truncated zstd frame.
        assert_eq!(
            decompress_zstd_bounded(&large_comp[..large_comp.len() / 2], large_plain.len(), MAX_DECOMPRESSED_BYTES)
                .unwrap_err()
                .code,
            ErrorCode::Corrupted
        );
        // Trailing garbage after a valid zstd frame.
        let mut with_trailing = large_comp.clone();
        with_trailing.push(0xAA);
        assert_eq!(
            decompress_zstd_bounded(&with_trailing, large_plain.len(), MAX_DECOMPRESSED_BYTES).unwrap_err().code,
            ErrorCode::Corrupted
        );
        // Highly compressible > 128 KiB payload ensures multi-chunk draining after all input is consumed.
        let repeat_plain = vec![b'A'; 160 * 1024];
        let repeat_comp = zstd::bulk::compress(&repeat_plain, 1).unwrap();
        assert_eq!(
            decompress_zstd_bounded(&repeat_comp, repeat_plain.len(), MAX_DECOMPRESSED_BYTES).unwrap(),
            repeat_plain
        );
        // Checksummed frame whose payload equals `ZSTD_CHUNK_CAP` verifies trailing epilogue
        // consumption when `out.len() == expected_len` without extra allocation.
        let mut comp_with_cksum = zstd::bulk::Compressor::new(1).unwrap();
        comp_with_cksum.include_checksum(true).unwrap();
        let cksum_plain: Vec<u8> = (0..ZSTD_CHUNK_CAP).map(|i| ((i * 17 + 3) & 0xff) as u8).collect();
        let cksum_comp = comp_with_cksum.compress(&cksum_plain).unwrap();
        let cksum_out = decompress_zstd_bounded(&cksum_comp, cksum_plain.len(), MAX_DECOMPRESSED_BYTES).unwrap();
        assert_eq!(cksum_out, cksum_plain);
        assert!(cksum_out.capacity() <= cksum_plain.len());
        // Empty compressed payload.
        assert_eq!(decompress_zstd_bounded(&[], 0, MAX_DECOMPRESSED_BYTES).unwrap_err().code, ErrorCode::Corrupted);
    }

    #[test]
    fn golden_bytes_packed_row_and_edge_v2() {
        let mut fields = BTreeMap::new();
        fields.insert(FieldId(1), CanonicalValue::Int(42));
        let row = PackedRow {
            header: RowHeader {
                type_id: TypeId(2),
                flags: 0,
                field_count: 1,
                ext_id: "e1".into(),
                updated_seq: 3,
                created_at_ms: 100,
                updated_at_ms: 200,
                trashed_at_ms: 0,
            },
            fields,
            extra: BTreeMap::new(),
        };
        let encoded = encode_row(&row).unwrap();
        let expected_row: &[u8] = &[
            2, 0, // type_id = 2
            0, 0, // flags = 0
            1, 0, // field_count = 1
            2, 0, // ext_len = 2
            3, 0, 0, 0, 0, 0, 0, 0, // updated_seq = 3
            100, 0, 0, 0, 0, 0, 0, 0, // created_at_ms = 100
            200, 0, 0, 0, 0, 0, 0, 0, // updated_at_ms = 200
            0, 0, 0, 0, 0, 0, 0, 0, // trashed_at_ms = 0
            b'e', b'1', // ext_id = "e1"
            1, 0, 0, 0, 8, 0, 0, 0, // FieldDir[0]: fid=1, res=0, fflags=0, val_off=8
            0x03, 42, 0, 0, 0, 0, 0, 0, 0, // Int(42)
        ];
        assert_eq!(encoded.row_bytes.as_slice(), expected_row);
        let decoded = decode_row(expected_row, |_| Ok(None)).unwrap();
        assert_eq!(decoded, row);

        let edge = PackedEdge {
            key: RelKey(5),
            kind: RelKindId(1),
            src: EntityKey(10),
            dst: EntityKey(20),
            weight: 1.5,
            created_at_ms: 300,
            info: Some(CanonicalValue::Bool(true)),
        };
        let edge_bytes = edge.encode();
        let expected_edge: &[u8] = &[
            1, 0, // kind = 1
            10, 0, 0, 0, 0, 0, 0, 0, // src = 10
            20, 0, 0, 0, 0, 0, 0, 0, // dst = 20
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF8, 0x3F, // weight = 1.5
            0x2C, 0x01, 0, 0, 0, 0, 0, 0,    // created_at_ms = 300
            1,    // has_info = 1
            0x02, // Bool(true)
        ];
        assert_eq!(edge_bytes.as_slice(), expected_edge);
        assert_eq!(PackedEdge::decode(RelKey(5), expected_edge).unwrap(), edge);
    }

    #[test]
    fn inline_row_cap_spilling_blob_field_ids_and_uncompressed_blob_limit() {
        // 1. Row with total inline <= MAX_INLINE_ROW_BYTES spills nothing; > MAX_INLINE_ROW_BYTES
        //    spills only the largest inline fields (skipping already-spilled fields).
        let mut fields = BTreeMap::new();
        fields.insert(FieldId(1), CanonicalValue::String("a".repeat(3500)));
        fields.insert(FieldId(2), CanonicalValue::String("b".repeat(3500)));
        fields.insert(FieldId(3), CanonicalValue::String("c".repeat(3500)));
        fields.insert(FieldId(4), CanonicalValue::String("d".repeat(3500)));
        fields.insert(FieldId(5), CanonicalValue::String("e".repeat(3500)));
        fields.insert(FieldId(6), CanonicalValue::String("f".repeat(5000))); // individually spilled > 4 KiB
        fields.insert(FieldId(7), CanonicalValue::Int(7)); // small inline
        let row = PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: fields.len() as u16,
                ext_id: "r1".into(),
                updated_seq: 1,
                created_at_ms: 1,
                updated_at_ms: 1,
                trashed_at_ms: 0,
            },
            fields,
            extra: BTreeMap::new(),
        };
        let enc = encode_row(&row).unwrap();
        // Field 6 was already spilled, plus at least one 3500-byte inline field spilled to stay <= 16 KiB,
        // while small inline Field 7 remained inline!
        let blob_ids = blob_field_ids_of(&enc.row_bytes).unwrap();
        assert!(blob_ids.contains(&FieldId(6)));
        assert!(blob_ids.len() >= 2 && blob_ids.len() < 7);
        assert!(!blob_ids.contains(&FieldId(7)));
        let blob_map: BTreeMap<FieldId, Vec<u8>> = enc.blobs.into_iter().collect();
        let dec = decode_row(&enc.row_bytes, |fid| Ok(blob_map.get(&fid).cloned())).unwrap();
        assert_eq!(dec.fields, row.fields);
        assert_eq!(dec.extra, row.extra);

        // Exact boundary check for `inline_total == MAX_INLINE_ROW_BYTES`: must NOT spill!
        let mut exact_fields = BTreeMap::new();
        // 4 fields * 4096 bytes each = 16384 == MAX_INLINE_ROW_BYTES (no individual field > 4096).
        // Each String has 5-byte wire header -> 4091-byte string encodes to 4096 bytes.
        for i in 1..=4u16 {
            exact_fields.insert(FieldId(i), CanonicalValue::String("x".repeat(4091)));
        }
        let exact_row = PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 4,
                ext_id: "exact".into(),
                updated_seq: 1,
                created_at_ms: 1,
                updated_at_ms: 1,
                trashed_at_ms: 0,
            },
            fields: exact_fields,
            extra: BTreeMap::new(),
        };
        let exact_enc = encode_row(&exact_row).unwrap();
        assert!(exact_enc.blobs.is_empty(), "inline_total == MAX_INLINE_ROW_BYTES must not spill");

        // 2. Uncompressed blob length limit: exact MAX_DECOMPRESSED_BYTES ok, > MAX_DECOMPRESSED_BYTES rejected!
        let mut at_max = vec![0u8; 1 + MAX_DECOMPRESSED_BYTES];
        at_max[0] = 0x00;
        assert_eq!(decompress_blob(&at_max).unwrap().len(), MAX_DECOMPRESSED_BYTES);
        at_max.extend_from_slice(&[0u8; 2]);
        assert_eq!(decompress_blob(&at_max).unwrap_err().code, ErrorCode::Corrupted);
    }

    #[test]
    fn three_tier_field_resolution_owned_and_borrowed_match_and_skip_losers() {
        use crate::catalog::{FieldDef, FieldKind};

        let mk_fdef = |id: u16, name: &str, archived: bool| FieldDef {
            id: FieldId(id),
            name: name.into(),
            kind: FieldKind::String,
            optional: true,
            nullable: true,
            archived,
        };
        let tdef = TypeDef {
            id: TypeId(1),
            name: "Item".into(),
            fields: vec![
                mk_fdef(1, "s", false),
                mk_fdef(2, "unset_active", false),
                mk_fdef(3, "s", true),
                mk_fdef(4, "unset_active", true),
                mk_fdef(5, "extra_wins", true),
                mk_fdef(6, "only_archived", true),
                mk_fdef(7, "dup_both", true),
                mk_fdef(8, "dup_both", true),
                mk_fdef(9, "dup_lower_only", true),
                mk_fdef(10, "dup_lower_only", true),
                mk_fdef(11, "unset_active_no_extra", false),
                mk_fdef(12, "unset_active_no_extra", true),
            ],
            next_field_id: 13,
            archived: false,
            additional_fields: true,
            short_code: None,
            change_order: false,
            declared_by: None,
        };

        let mut fields = BTreeMap::new();
        fields.insert(FieldId(1), CanonicalValue::String("active-s".into()));
        fields.insert(FieldId(3), CanonicalValue::String("archived-s".into()));
        fields.insert(FieldId(4), CanonicalValue::String("archived-unset".into()));
        fields.insert(FieldId(5), CanonicalValue::String("archived-extra-wins".into()));
        fields.insert(FieldId(6), CanonicalValue::String("archived-only".into()));
        fields.insert(FieldId(7), CanonicalValue::String("dup-low".into()));
        fields.insert(FieldId(8), CanonicalValue::String("dup-high".into()));
        // Only lower FieldId(9) is present while higher FieldId(10) is absent.
        fields.insert(FieldId(9), CanonicalValue::String("lower-present".into()));
        // Archived value shadowed by an unset active field with NO entry in `extra`.
        fields.insert(FieldId(12), CanonicalValue::String("archived-unset-no-extra".into()));

        let mut extra = BTreeMap::new();
        extra.insert("s".into(), CanonicalValue::String("extra-s".into()));
        extra.insert("unset_active".into(), CanonicalValue::String("extra-unset".into()));
        extra.insert("extra_wins".into(), CanonicalValue::String("extra-val".into()));
        extra.insert("only_extra".into(), CanonicalValue::String("extra-only".into()));

        let borrowed = resolve_row_fields_parts(&tdef, &fields, &extra);

        let mut owned = BTreeMap::new();
        let mut emit_count = 0usize;
        visit_resolved_row_fields_owned(&tdef, fields.clone(), extra.clone(), |k, v| {
            emit_count += 1;
            assert!(owned.insert(k, v).is_none(), "owned visitor must never emit shadowed duplicate names");
            Ok::<(), ()>(())
        })
        .unwrap();

        let expected = BTreeMap::from([
            ("s".into(), CanonicalValue::String("active-s".into())),
            ("extra_wins".into(), CanonicalValue::String("extra-val".into())),
            ("only_extra".into(), CanonicalValue::String("extra-only".into())),
            ("only_archived".into(), CanonicalValue::String("archived-only".into())),
            ("dup_both".into(), CanonicalValue::String("dup-high".into())),
            ("dup_lower_only".into(), CanonicalValue::String("lower-present".into())),
        ]);
        assert_eq!(borrowed, expected);
        assert_eq!(owned, expected);
        assert_eq!(emit_count, expected.len());
    }
}
