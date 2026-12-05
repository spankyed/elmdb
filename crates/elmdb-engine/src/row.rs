#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

//! Hybrid Packed-Row + 4 KiB out-of-line blob encoding (`PackedRow`) and `PackedEdge`.
//!
//! Layout guarantees:
//! - Single `MDB_INTEGERKEY` lookup reads all row metadata + inline fields (`<= 4 KiB` each,
//!   total inline payload capped at `16 KiB` by spilling largest fields first to `blobs`).
//! - `ExtraFields` (`additionalFields: true`) also respects the 4 KiB spill ceiling, spilling
//!   to `blobs` under the reserved `EXTRA_BLOB_FIELD_ID = FieldId(0)`.
//! - `FieldDir` is stored **uncompressed** and sorted ascending by `FieldId` for O(log F)
//!   single-field access without decompressing or decoding sibling fields.
//! - Large inline fields (`>= FIELD_ZSTD_THRESHOLD`) and large inline `ExtraFields` are
//!   zstd-compressed individually (`FIELD_FLAG_ZSTD` / `FLAG_EXTRA_ZSTD`) rather than
//!   compressing the whole row, so small/projected fields read directly from the mmap slice.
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
/// Per-field zstd compression threshold for inline declared fields and inline `ExtraFields`.
pub const FIELD_ZSTD_THRESHOLD: usize = 256;
/// Hard ceiling for any single decompressed field payload or out-of-line blob (64 MiB).
pub const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Reserved `FieldId(0)` used in `blobs` when `ExtraFields` exceeds `INLINE_BLOB_THRESHOLD`.
/// Declared `FieldId`s start at `1`, so `0` can never collide.
pub const EXTRA_BLOB_FIELD_ID: FieldId = FieldId(0);

const FLAG_TRASHED: u16 = 0x0001;
const FLAG_HAS_BLOBS: u16 = 0x0004;
const FLAG_HAS_EXTRA: u16 = 0x0008;
const FLAG_EXTRA_SPILLED: u16 = 0x0010;
const FLAG_EXTRA_ZSTD: u16 = 0x0020;
const KNOWN_ROW_FLAGS: u16 = 0x003D;

const FIELD_FLAG_BLOB: u8 = 0x01;
const FIELD_FLAG_ZSTD: u8 = 0x02;

fn validate_row_flags(flags: u16) -> Result<()> {
    if (flags & !KNOWN_ROW_FLAGS) != 0 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, format!("unknown PackedRow flags 0x{flags:04x}")));
    }
    if (flags & FLAG_EXTRA_ZSTD) != 0 && ((flags & FLAG_HAS_EXTRA) == 0 || (flags & FLAG_EXTRA_SPILLED) != 0) {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("invalid PackedRow extra_zstd flag combination 0x{flags:04x}"),
        ));
    }
    if (flags & FLAG_EXTRA_SPILLED) != 0 && ((flags & FLAG_HAS_EXTRA) == 0 || (flags & FLAG_HAS_BLOBS) == 0) {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("invalid PackedRow extra_spilled flag combination 0x{flags:04x}"),
        ));
    }
    Ok(())
}

fn validate_field_flags(fflags: u8) -> Result<()> {
    if fflags != 0 && fflags != FIELD_FLAG_BLOB && fflags != FIELD_FLAG_ZSTD {
        return Err(ElmdbError::new(ErrorCode::Corrupted, format!("invalid FieldDir flags 0x{fflags:02x}")));
    }
    Ok(())
}

fn should_store_zstd(raw_len: usize, compressed_len: usize, framing_bytes: usize) -> bool {
    compressed_len + framing_bytes < raw_len
}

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
        if fid == EXTRA_BLOB_FIELD_ID {
            return Err(ElmdbError::new(ErrorCode::InvalidArgument, "FieldId(0) is reserved for spilled ExtraFields"));
        }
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

    let mut extra_zstd = false;
    let inline_extra_stored = if !extra_buf.is_empty() && !extra_spilled {
        if extra_buf.len() >= FIELD_ZSTD_THRESHOLD
            && let Some(compressed) = compress_zstd_level1(&extra_buf)
            && should_store_zstd(extra_buf.len(), compressed.len(), 4)
        {
            extra_zstd = true;
            let orig = u32::try_from(extra_buf.len())
                .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "extra payload > u32"))?;
            let mut framed = Vec::with_capacity(4 + compressed.len());
            framed.extend_from_slice(&orig.to_le_bytes());
            framed.extend_from_slice(&compressed);
            framed
        } else {
            extra_buf
        }
    } else {
        Vec::new()
    };

    let dir_bytes = encoded_fields.len() * 8;
    let inline_extra_bytes = if !inline_extra_stored.is_empty() { 4 + inline_extra_stored.len() } else { 0 };
    let values_base = dir_bytes + inline_extra_bytes;

    // mutant-skip: delete ! in encode_row
    // Pre-allocation capacity hint only; `values_buf` grows automatically if misestimated.
    let inline_fields_cap: usize =
        encoded_fields.iter().filter(|(_, _, spilled)| !*spilled).map(|(_, b, _)| b.len()).sum();
    let mut values_buf = Vec::with_capacity(inline_fields_cap);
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
            let fflags = if bytes.len() >= FIELD_ZSTD_THRESHOLD
                && let Some(compressed) = compress_zstd_level1(&bytes)
                && should_store_zstd(bytes.len(), compressed.len(), 8)
            {
                let orig = u32::try_from(bytes.len())
                    .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "field value > u32"))?;
                let comp = u32::try_from(compressed.len())
                    .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "compressed field > u32"))?;
                values_buf.extend_from_slice(&orig.to_le_bytes());
                values_buf.extend_from_slice(&comp.to_le_bytes());
                values_buf.extend_from_slice(&compressed);
                FIELD_FLAG_ZSTD
            } else {
                values_buf.extend_from_slice(&bytes);
                0
            };
            dir_buf.extend_from_slice(&fid.0.to_le_bytes());
            dir_buf.push(0);
            dir_buf.push(fflags);
            dir_buf.extend_from_slice(&offset.to_le_bytes());
        }
    }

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
    if extra_zstd {
        flags |= FLAG_EXTRA_ZSTD;
    }

    let ext_bytes = row.header.ext_id.as_bytes();
    let mut row_bytes = Vec::with_capacity(40 + ext_bytes.len() + values_base + values_buf.len());
    row_bytes.extend_from_slice(&row.header.type_id.0.to_le_bytes());
    row_bytes.extend_from_slice(&flags.to_le_bytes());
    row_bytes.extend_from_slice(&field_count_u16.to_le_bytes());
    row_bytes.extend_from_slice(&(ext_bytes.len() as u16).to_le_bytes());
    row_bytes.extend_from_slice(&row.header.updated_seq.to_le_bytes());
    row_bytes.extend_from_slice(&row.header.created_at_ms.to_le_bytes());
    row_bytes.extend_from_slice(&row.header.updated_at_ms.to_le_bytes());
    row_bytes.extend_from_slice(&row.header.trashed_at_ms.to_le_bytes());
    row_bytes.extend_from_slice(ext_bytes);
    row_bytes.extend_from_slice(&dir_buf);
    if !inline_extra_stored.is_empty() {
        let elen = u32::try_from(inline_extra_stored.len())
            .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "extra payload > u32"))?;
        row_bytes.extend_from_slice(&elen.to_le_bytes());
        row_bytes.extend_from_slice(&inline_extra_stored);
    }
    row_bytes.extend_from_slice(&values_buf);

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
    if fid == EXTRA_BLOB_FIELD_ID {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "reserved FieldId(0) in FieldDir"));
    }
    if entry[2] != 0 {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("non-zero FieldDir reserved byte {:#04x}", entry[2]),
        ));
    }
    let fflags = entry[3];
    validate_field_flags(fflags)?;
    let val_off = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]) as usize;
    Ok((fid, fflags, val_off))
}

/// Decodes ONLY the fixed header + `ext_id` of a `PackedRow` (zero decompression, zero field decoding!).
pub fn decode_row_header(bytes: &[u8]) -> Result<(RowHeader, usize)> {
    let mut cur = ByteCursor::new(bytes);
    let type_id = TypeId(cur.read_u16("truncated PackedRow header")?);
    let flags = cur.read_u16("truncated PackedRow header")?;
    validate_row_flags(flags)?;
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

/// Decodes ONLY `(flags, field_count, payload_offset)` without allocating `ext_id`.
fn decode_row_header_meta(bytes: &[u8]) -> Result<(u16, u16, usize)> {
    let mut cur = ByteCursor::new(bytes);
    let _type_id = cur.read_u16("truncated PackedRow header")?;
    let flags = cur.read_u16("truncated PackedRow header")?;
    validate_row_flags(flags)?;
    let field_count = cur.read_u16("truncated PackedRow header")?;
    let ext_len = usize::from(cur.read_u16("truncated PackedRow header")?);
    if ext_len == 0 || ext_len > MAX_EXT_ID_BYTES {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("corrupt external_id length {ext_len} in PackedRow"),
        ));
    }
    let _timestamps = cur.take(32, "truncated PackedRow header")?;
    let ext_bytes = cur.take(ext_len, "truncated PackedRow external_id")?;
    if std::str::from_utf8(ext_bytes).is_err() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid UTF-8 external_id in PackedRow"));
    }
    Ok((flags, field_count, cur.pos))
}

const ZSTD_CHUNK_CAP: usize = 65_536;

elmdb_storage::locks::sync::thread_local! {
    #[allow(clippy::missing_const_for_thread_local)]
    static ZSTD_RAW_DECODER: RefCell<Option<zstd::stream::raw::Decoder<'static>>> = RefCell::new(None);
    #[allow(clippy::missing_const_for_thread_local)]
    static ZSTD_COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> = RefCell::new(None);
}

/// Level-1 zstd compression reusing a thread-local `zstd::bulk::Compressor` (avoids per-field `ZSTD_CCtx` churn).
fn compress_zstd_level1(raw: &[u8]) -> Option<Vec<u8>> {
    ZSTD_COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let comp = match slot.as_mut() {
            Some(c) => c,
            None => slot.insert(zstd::bulk::Compressor::new(1).ok()?),
        };
        comp.compress(raw).ok()
    })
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
            let step = expected_len.saturating_sub(out.len()).min(ZSTD_CHUNK_CAP);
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

/// Computes `(values_base, inline_extra_slice)` past `FieldDir` and any inline `ExtraFields`.
fn inline_extra_bounds(flags: u16, payload: &[u8], dir_end: usize) -> Result<(usize, Option<&[u8]>)> {
    if (flags & FLAG_HAS_EXTRA) != 0 && (flags & FLAG_EXTRA_SPILLED) == 0 {
        let extra_tail = payload
            .get(dir_end..)
            .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated ExtraFields length"))?;
        let mut ecur = ByteCursor::new(extra_tail);
        let extra_len = ecur.read_u32("truncated ExtraFields length")? as usize;
        let extra_slice = ecur.take(extra_len, "truncated ExtraFields payload")?;
        let values_base = dir_end
            .checked_add(ecur.pos)
            .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "extra payload offset overflow"))?;
        Ok((values_base, Some(extra_slice)))
    } else {
        Ok((dir_end, None))
    }
}

fn decode_inline_field(payload: &[u8], fflags: u8, val_off: usize, min_off: usize) -> Result<(CanonicalValue, usize)> {
    if val_off < min_off {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset out of bounds"));
    }
    let val_slice = payload
        .get(val_off..)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset out of bounds"))?;
    if (fflags & FIELD_FLAG_ZSTD) != 0 {
        let mut cur = ByteCursor::new(val_slice);
        let orig_len = cur.read_u32("truncated compressed field header")? as usize;
        let comp_len = cur.read_u32("truncated compressed field header")? as usize;
        let comp_bytes = cur.take(comp_len, "truncated compressed field payload")?;
        // Inline declared fields never exceed `INLINE_BLOB_THRESHOLD` (4 KiB); larger values spill to `blobs`.
        let decompressed = decompress_zstd_bounded(comp_bytes, orig_len, INLINE_BLOB_THRESHOLD)?;
        let (val, consumed) = decode_value(&decompressed)?;
        if consumed != decompressed.len() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in compressed field value"));
        }
        Ok((val, cur.pos))
    } else {
        decode_value(val_slice)
    }
}

/// Decodes a single declared field via O(log F) binary search in `FieldDir` without decompressing
/// or decoding sibling fields (zero `ext_id` or row-buffer allocation for uncompressed fields).
pub fn decode_single_field<F>(bytes: &[u8], target: FieldId, mut load_blob: F) -> Result<Option<CanonicalValue>>
where
    F: FnMut(FieldId) -> Result<Option<Vec<u8>>>,
{
    let (flags, field_count, payload_offset) = decode_row_header_meta(bytes)?;
    let payload = bytes
        .get(payload_offset..)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated PackedRow payload"))?;
    let count = usize::from(field_count);
    let dir_end = count * 8;
    let dir = payload.get(..dir_end).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated FieldDir"))?;
    let (values_base, _) = inline_extra_bounds(flags, payload, dir_end)?;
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
                    if (flags & FLAG_HAS_BLOBS) == 0 {
                        return Err(ElmdbError::new(
                            ErrorCode::Corrupted,
                            "FIELD_FLAG_BLOB set without row FLAG_HAS_BLOBS",
                        ));
                    }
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
                return Ok(Some(decode_inline_field(payload, fflags, val_off, values_base)?.0));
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
    decode_row_filtered(bytes, true, true, |_| true, load_blob)
}

/// Decodes only declared fields matching `include`, skipping unprojected fields, blobs, and `ExtraFields`.
pub fn decode_row_projected<F, P>(bytes: &[u8], include: P, load_blob: F) -> Result<PackedRow>
where
    F: FnMut(FieldId) -> Result<Option<Vec<u8>>>,
    P: Fn(FieldId) -> bool,
{
    decode_row_filtered(bytes, false, false, include, load_blob)
}

fn decode_row_filtered<F, P>(
    bytes: &[u8],
    include_extra: bool,
    full_decode: bool,
    include: P,
    mut load_blob: F,
) -> Result<PackedRow>
where
    F: FnMut(FieldId) -> Result<Option<Vec<u8>>>,
    P: Fn(FieldId) -> bool,
{
    let (header, payload_offset) = decode_row_header(bytes)?;
    let payload = bytes
        .get(payload_offset..)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated PackedRow payload"))?;
    let count = usize::from(header.field_count);
    let dir_end = count * 8;
    let dir = payload.get(..dir_end).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated FieldDir"))?;

    let (values_base, inline_extra_slice) = inline_extra_bounds(header.flags, payload, dir_end)?;

    let mut extra = BTreeMap::new();
    if header.has_extra() {
        if header.extra_spilled() {
            if include_extra {
                let raw_blob = load_blob(EXTRA_BLOB_FIELD_ID)?
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "missing spilled ExtraFields blob"))?;
                let extra_slice = decompress_blob(&raw_blob)?;
                decode_extra_slice(&extra_slice, &mut extra)?;
            }
        } else if let Some(extra_slice) = inline_extra_slice
            && include_extra
        {
            if (header.flags & FLAG_EXTRA_ZSTD) != 0 {
                let mut zcur = ByteCursor::new(extra_slice);
                let orig_len = zcur.read_u32("truncated compressed ExtraFields header")? as usize;
                // Inline ExtraFields never exceed `INLINE_BLOB_THRESHOLD` (4 KiB); larger maps spill to `blobs`.
                let decompressed = decompress_zstd_bounded(zcur.remaining(), orig_len, INLINE_BLOB_THRESHOLD)?;
                decode_extra_slice(&decompressed, &mut extra)?;
            } else {
                decode_extra_slice(extra_slice, &mut extra)?;
            }
        }
    }

    let mut fields = BTreeMap::new();
    let mut prev_fid: Option<FieldId> = None;
    let mut prev_inline_off: Option<usize> = None;
    let mut prev_decoded_end = values_base;
    let mut saw_blob = header.extra_spilled();
    for i in 0..count {
        let (fid, fflags, val_off) = read_dir_entry(dir, i)?;
        if let Some(prev) = prev_fid
            && fid.0 <= prev.0
        {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "FieldDir entries not strictly ascending"));
        }
        prev_fid = Some(fid);
        let is_blob = (fflags & FIELD_FLAG_BLOB) != 0;
        if is_blob {
            if !header.has_blobs() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "FIELD_FLAG_BLOB set without row FLAG_HAS_BLOBS"));
            }
            saw_blob = true;
            if !include(fid) {
                continue;
            }
            let raw_blob = load_blob(fid)?
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing blob for field {fid:?}")))?;
            let decompressed = decompress_blob(&raw_blob)?;
            let (v, consumed) = decode_value(&decompressed)?;
            if consumed != decompressed.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in blob value"));
            }
            fields.insert(fid, v);
        } else {
            if val_off < values_base || val_off >= payload.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "FieldDir offset out of bounds"));
            }
            if let Some(prev_off) = prev_inline_off
                && val_off <= prev_off
            {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "FieldDir inline offsets not strictly increasing"));
            }
            if val_off < prev_decoded_end {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "overlapping inline field payload"));
            }
            prev_inline_off = Some(val_off);
            if !include(fid) {
                continue;
            }
            let (v, consumed) = decode_inline_field(payload, fflags, val_off, prev_decoded_end)?;
            prev_decoded_end = val_off
                .checked_add(consumed)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "inline field end offset overflow"))?;
            fields.insert(fid, v);
        }
    }
    if header.has_blobs() && !saw_blob {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "row FLAG_HAS_BLOBS set without any blob field"));
    }
    if full_decode && prev_decoded_end != payload.len() {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in PackedRow payload"));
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
    let (flags, field_count, payload_offset) = decode_row_header_meta(bytes)?;
    // mutant-skip: replace & with \| in blob_field_ids_of
    if (flags & FLAG_HAS_BLOBS) == 0 {
        return Ok(Vec::new());
    }
    let payload = bytes
        .get(payload_offset..)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated PackedRow payload"))?;
    let count = usize::from(field_count);
    let dir_end = count * 8;
    let dir = payload.get(..dir_end).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "truncated FieldDir"))?;
    let mut out = Vec::new();
    if (flags & FLAG_EXTRA_SPILLED) != 0 {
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
    if let Some(compressed) = compress_zstd_level1(raw)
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
    // present archived field with the same name. Select winning indices before mutating
    // `packed_fields` so owned and borrowed resolution are identical regardless of `tdef.fields` order.
    let mut archived_winners: Vec<&crate::FieldDef> = Vec::new();
    for fdef in &tdef.fields {
        if !fdef.archived {
            continue;
        }
        if !packed_fields.contains_id(fdef.id) {
            continue;
        }
        if tdef.field_by_name(&fdef.name).is_some() || extra.contains_name(&fdef.name) {
            continue;
        }
        let shadowed_by_higher_archived = tdef.fields.iter().any(|other| {
            other.archived && other.name == fdef.name && other.id > fdef.id && packed_fields.contains_id(other.id)
        });
        if !shadowed_by_higher_archived {
            archived_winners.push(fdef);
        }
    }
    for fdef in archived_winners {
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
    tdef.fields
        .iter()
        .filter(|fdef| fdef.archived && fdef.name == name)
        .filter_map(|fdef| packed.fields.get(&fdef.id).map(|v| (fdef.id, v)))
        .max_by_key(|(id, _)| *id)
        .map(|(_, v)| v.clone())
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
        assert_eq!(blob_field_ids_of(&encoded.row_bytes).unwrap(), vec![FieldId(2)]);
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
        assert_eq!(blob_field_ids_of(&encoded.row_bytes).unwrap(), vec![EXTRA_BLOB_FIELD_ID]);
        let (ehdr, _) = decode_row_header(&encoded.row_bytes).unwrap();
        assert_eq!(ehdr.flags & FLAG_EXTRA_ZSTD, 0, "spilled extra must not also be stored inline as zstd");
        assert!(encoded.row_bytes.len() < 128, "spilled extra must not bloat inline row bytes");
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

    fn make_row(
        ext_id: &str,
        fields: BTreeMap<FieldId, CanonicalValue>,
        extra: BTreeMap<String, CanonicalValue>,
    ) -> PackedRow {
        PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: fields.len() as u16,
                ext_id: ext_id.into(),
                updated_seq: 9,
                created_at_ms: 10,
                updated_at_ms: 20,
                trashed_at_ms: 0,
            },
            fields,
            extra,
        }
    }

    #[test]
    fn per_field_zstd_skips_corrupted_siblings_on_single_and_projected_reads() {
        let big_body = "repeated sentence for zstd compression. ".repeat(30); // ~1200 B (< 4 KiB)
        let mut incompressible = Vec::with_capacity(300);
        let mut x: u32 = 0x1234_5678;
        for _ in 0..300 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            incompressible.push((x & 0xff) as u8);
        }
        let mut fields = BTreeMap::new();
        fields.insert(FieldId(1), CanonicalValue::String("short-title".into()));
        fields.insert(FieldId(2), CanonicalValue::String(big_body.clone()));
        fields.insert(FieldId(3), CanonicalValue::Bytes(incompressible));
        let mut extra = BTreeMap::new();
        extra.insert("notes".into(), CanonicalValue::String("extra compressible text ".repeat(25)));

        let row = make_row("Msg-1", fields, extra);
        let enc = encode_row(&row).unwrap();
        assert!(enc.blobs.is_empty());
        let (hdr, payload_off) = decode_row_header(&enc.row_bytes).unwrap();
        assert_ne!(hdr.flags & FLAG_EXTRA_ZSTD, 0, "large compressible inline extra must be zstd-compressed");

        // Field 1 uncompressed, Field 2 FIELD_FLAG_ZSTD, Field 3 uncompressed (incompressible).
        let dir = &enc.row_bytes[payload_off..payload_off + 3 * 8];
        let (f1, fl1, _) = read_dir_entry(dir, 0).unwrap();
        let (f2, fl2, off2) = read_dir_entry(dir, 1).unwrap();
        let (f3, fl3, _) = read_dir_entry(dir, 2).unwrap();
        assert_eq!((f1, fl1), (FieldId(1), 0));
        assert_eq!((f2, fl2), (FieldId(2), FIELD_FLAG_ZSTD));
        assert_eq!((f3, fl3), (FieldId(3), 0));

        let dec = decode_row(&enc.row_bytes, |_| Ok(None)).unwrap();
        assert_eq!(dec.fields, row.fields);
        assert_eq!(dec.extra, row.extra);
        assert_eq!(
            decode_single_field(&enc.row_bytes, FieldId(2), |_| Ok(None)).unwrap(),
            Some(CanonicalValue::String(big_body))
        );

        // Corrupt Field 2's compressed bytes AND compressed inline ExtraFields:
        // reading Field 1 via decode_single_field OR decode_row_projected MUST STILL SUCCEED!
        let mut corrupted = enc.row_bytes.clone();
        corrupted[payload_off + off2 + 8] ^= 0xFF;
        corrupted[payload_off + off2 + 9] ^= 0xFF;
        corrupted[payload_off + 3 * 8 + 8] ^= 0xFF;

        assert_eq!(
            decode_single_field(&corrupted, FieldId(1), |_| Ok(None)).unwrap(),
            Some(CanonicalValue::String("short-title".into()))
        );
        let proj = decode_row_projected(&corrupted, |fid| fid == FieldId(1), |_| Ok(None)).unwrap();
        assert_eq!(proj.fields.get(&FieldId(1)), Some(&CanonicalValue::String("short-title".into())));
        assert!(proj.extra.is_empty());

        // Reading corrupted sibling or full row fails closed.
        assert_eq!(decode_single_field(&corrupted, FieldId(2), |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(decode_row(&corrupted, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
    }

    #[test]
    fn row_and_field_flags_reject_unknown_and_impossible_combinations() {
        let mut fields = BTreeMap::new();
        fields.insert(FieldId(1), CanonicalValue::String("short".into()));
        let row = make_row("F-1", fields, BTreeMap::new());
        let enc = encode_row(&row).unwrap();
        let (_, payload_off) = decode_row_header(&enc.row_bytes).unwrap();

        // Unknown row flag (legacy bit 1) and impossible flag combinations all fail closed everywhere.
        let bad_row_flags: &[u16] = &[
            1 << 1,                                                                 // legacy FLAG_ROW_ZSTD
            FLAG_EXTRA_ZSTD,                                                        // extra_zstd without has_extra
            FLAG_EXTRA_ZSTD | FLAG_HAS_EXTRA | FLAG_EXTRA_SPILLED | FLAG_HAS_BLOBS, // extra_zstd + extra_spilled
            FLAG_EXTRA_SPILLED | FLAG_HAS_BLOBS,                                    // extra_spilled without has_extra
            FLAG_EXTRA_SPILLED | FLAG_HAS_EXTRA,                                    // extra_spilled without has_blobs
        ];
        for &bad_flags in bad_row_flags {
            let mut bad = enc.row_bytes.clone();
            bad[2..4].copy_from_slice(&bad_flags.to_le_bytes());
            assert_eq!(decode_row_header(&bad).unwrap_err().code, ErrorCode::Corrupted, "flags=0x{bad_flags:04x}");
            assert_eq!(
                decode_single_field(&bad, FieldId(1), |_| Ok(None)).unwrap_err().code,
                ErrorCode::Corrupted,
                "flags=0x{bad_flags:04x}"
            );
            assert_eq!(blob_field_ids_of(&bad).unwrap_err().code, ErrorCode::Corrupted, "flags=0x{bad_flags:04x}");
        }

        // FieldDir impossible combination (0x03 = BLOB | ZSTD) and unknown bit (0x10) fail closed.
        for &bad_fflags in &[FIELD_FLAG_BLOB | FIELD_FLAG_ZSTD, 1u8 << 4] {
            let mut bad = enc.row_bytes.clone();
            bad[payload_off + 3] = bad_fflags;
            assert_eq!(
                decode_single_field(&bad, FieldId(1), |_| Ok(None)).unwrap_err().code,
                ErrorCode::Corrupted,
                "fflags=0x{bad_fflags:02x}"
            );
            assert_eq!(
                decode_row(&bad, |_| Ok(None)).unwrap_err().code,
                ErrorCode::Corrupted,
                "fflags=0x{bad_fflags:02x}"
            );
            assert_eq!(
                decode_row_projected(&bad, |_| true, |_| Ok(None)).unwrap_err().code,
                ErrorCode::Corrupted,
                "fflags=0x{bad_fflags:02x}"
            );
        }

        assert_eq!(
            KNOWN_ROW_FLAGS,
            FLAG_TRASHED | FLAG_HAS_BLOBS | FLAG_HAS_EXTRA | FLAG_EXTRA_SPILLED | FLAG_EXTRA_ZSTD
        );
        assert!(!should_store_zstd(256, 248, 8));
        assert!(should_store_zstd(256, 247, 8));
        assert!(!should_store_zstd(256, 252, 8));
        assert!(should_store_zstd(256, 100, 8));
        assert!(!should_store_zstd(256, 252, 4));
        assert!(should_store_zstd(256, 251, 4));
    }

    #[test]
    fn decode_row_header_meta_enforces_ext_id_utf8_and_length_bounds() {
        let row = make_row("Meta-1", BTreeMap::from([(FieldId(1), CanonicalValue::Int(7))]), BTreeMap::new());
        let enc = encode_row(&row).unwrap();

        let mut bad_utf8 = enc.row_bytes.clone();
        bad_utf8[40] = 0xFF;
        assert_eq!(decode_single_field(&bad_utf8, FieldId(1), |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);

        let mut zero_ext = enc.row_bytes.clone();
        zero_ext[6..8].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(decode_single_field(&zero_ext, FieldId(1), |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);

        let max_row = make_row(
            &"x".repeat(MAX_EXT_ID_BYTES),
            BTreeMap::from([(FieldId(1), CanonicalValue::Int(7))]),
            BTreeMap::new(),
        );
        let max_enc = encode_row(&max_row).unwrap();
        assert_eq!(
            decode_single_field(&max_enc.row_bytes, FieldId(1), |_| Ok(None)).unwrap(),
            Some(CanonicalValue::Int(7))
        );

        for over in [MAX_EXT_ID_BYTES + 1, MAX_EXT_ID_BYTES + 2] {
            let mut over_ext = vec![0u8; 40 + over];
            over_ext[0..2].copy_from_slice(&1u16.to_le_bytes());
            over_ext[6..8].copy_from_slice(&(over as u16).to_le_bytes());
            over_ext[40..40 + over].fill(b'x');
            assert_eq!(
                decode_single_field(&over_ext, FieldId(1), |_| Ok(None)).unwrap_err().code,
                ErrorCode::Corrupted
            );
        }
    }

    #[test]
    fn roundtrip_empty_null_vs_absent_extra_only_threshold_edges_and_16k_cap() {
        let roundtrip_all = |row: &PackedRow| {
            let enc = encode_row(row).unwrap();
            let blob_map: BTreeMap<FieldId, Vec<u8>> = enc.blobs.iter().cloned().collect();
            let dec = decode_row(&enc.row_bytes, |fid| Ok(blob_map.get(&fid).cloned())).unwrap();
            assert_eq!(dec.fields, row.fields);
            assert_eq!(dec.extra, row.extra);
            for (&fid, expected) in &row.fields {
                let got = decode_single_field(&enc.row_bytes, fid, |b| Ok(blob_map.get(&b).cloned())).unwrap();
                assert_eq!(got.as_ref(), Some(expected));
                let proj =
                    decode_row_projected(&enc.row_bytes, |f| f == fid, |b| Ok(blob_map.get(&b).cloned())).unwrap();
                assert_eq!(proj.fields.get(&fid), Some(expected));
                assert!(proj.extra.is_empty());
            }
            assert_eq!(decode_single_field(&enc.row_bytes, FieldId(999), |_| Ok(None)).unwrap(), None);
            enc
        };

        // 1. Empty row (0 fields, 0 extra).
        roundtrip_all(&make_row("empty", BTreeMap::new(), BTreeMap::new()));

        // 2. Explicit Null field vs absent field.
        let mut null_fields = BTreeMap::new();
        null_fields.insert(FieldId(1), CanonicalValue::Null);
        null_fields.insert(FieldId(2), CanonicalValue::String("héllo 🚀".into()));
        let enc_null = roundtrip_all(&make_row("null-vs-absent", null_fields, BTreeMap::new()));
        assert_eq!(
            decode_single_field(&enc_null.row_bytes, FieldId(1), |_| Ok(None)).unwrap(),
            Some(CanonicalValue::Null)
        );
        assert_eq!(decode_single_field(&enc_null.row_bytes, FieldId(3), |_| Ok(None)).unwrap(), None);

        // 3. Compressed extra-only row (0 declared fields, compressible inline extra >= 256 B).
        let extra_only = make_row(
            "extra-only",
            BTreeMap::new(),
            BTreeMap::from([("payload".into(), CanonicalValue::String("compressible extra ".repeat(30)))]),
        );
        let enc_extra = roundtrip_all(&extra_only);
        let (ehdr, _) = decode_row_header(&enc_extra.row_bytes).unwrap();
        assert_ne!(ehdr.flags & FLAG_EXTRA_ZSTD, 0);

        // 4. Exact 256 B (`FIELD_ZSTD_THRESHOLD`) and 4096 B (`INLINE_BLOB_THRESHOLD`) edges.
        // String wire framing is 5 B (1 B tag + 4 B len), so 250 B -> 255 B, 251 B -> 256 B,
        // 4091 B -> 4096 B (inline), 4092 B -> 4097 B (spilled to blob).
        for len in [250usize, 251, 252, 4091, 4092] {
            let r = make_row(
                &format!("edge-{len}"),
                BTreeMap::from([(FieldId(1), CanonicalValue::String("a".repeat(len)))]),
                BTreeMap::new(),
            );
            let enc = roundtrip_all(&r);
            if len >= 4092 {
                assert_eq!(enc.blob_field_ids, vec![FieldId(1)]);
            } else {
                assert!(enc.blob_field_ids.is_empty());
            }
        }

        // 5. 8 compressible fields (3 KiB each = 24 KiB > 16 KiB cap) spill cleanly and round-trip.
        let mut many = BTreeMap::new();
        for i in 1..=8u16 {
            many.insert(FieldId(i), CanonicalValue::String(format!("field-{i}-").repeat(350)));
        }
        let enc_many = roundtrip_all(&make_row("many-16k", many, BTreeMap::new()));
        assert!(!enc_many.blob_field_ids.is_empty());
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

    #[test]
    fn rejects_inline_zstd_exceeding_4kb_and_aliased_field_offsets() {
        // 1. Inline FIELD_FLAG_ZSTD decompressing > INLINE_BLOB_THRESHOLD (4 KiB) must be rejected.
        let mut oversized_val = Vec::new();
        encode_value(&CanonicalValue::Bytes(vec![0u8; INLINE_BLOB_THRESHOLD + 64]), &mut oversized_val);
        let compressed = compress_zstd_level1(&oversized_val).expect("zstd compress");
        let mut row_bytes = Vec::new();
        row_bytes.extend_from_slice(&TypeId(1).0.to_le_bytes());
        row_bytes.extend_from_slice(&0u16.to_le_bytes()); // flags
        row_bytes.extend_from_slice(&1u16.to_le_bytes()); // field_count = 1
        row_bytes.extend_from_slice(&1u16.to_le_bytes()); // ext_len = 1
        row_bytes.extend_from_slice(&1u64.to_le_bytes()); // updated_seq
        row_bytes.extend_from_slice(&0i64.to_le_bytes());
        row_bytes.extend_from_slice(&0i64.to_le_bytes());
        row_bytes.extend_from_slice(&0i64.to_le_bytes());
        row_bytes.extend_from_slice(b"a");
        // FieldDir: FieldId(1), reserved=0, FIELD_FLAG_ZSTD, val_off=8
        row_bytes.extend_from_slice(&1u16.to_le_bytes());
        row_bytes.push(0);
        row_bytes.push(FIELD_FLAG_ZSTD);
        row_bytes.extend_from_slice(&8u32.to_le_bytes());
        row_bytes.extend_from_slice(&(oversized_val.len() as u32).to_le_bytes());
        row_bytes.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        row_bytes.extend_from_slice(&compressed);

        let err = decode_row(&row_bytes, |_| Ok(None)).unwrap_err();
        assert_eq!(err.code, ErrorCode::Corrupted);
        let err_single = decode_single_field(&row_bytes, FieldId(1), |_| Ok(None)).unwrap_err();
        assert_eq!(err_single.code, ErrorCode::Corrupted);

        // 2. Inline FLAG_EXTRA_ZSTD decompressing a *valid* ExtraFields map > INLINE_BLOB_THRESHOLD
        // must be rejected specifically by the 4 KiB cap (not by decode_extra_slice).
        let mut valid_oversized_extra = Vec::new();
        valid_oversized_extra.extend_from_slice(&1u32.to_le_bytes()); // extra_count = 1
        valid_oversized_extra.extend_from_slice(&1u32.to_le_bytes()); // klen = 1
        valid_oversized_extra.extend_from_slice(b"k");
        encode_value(&CanonicalValue::Bytes(vec![0u8; INLINE_BLOB_THRESHOLD + 64]), &mut valid_oversized_extra);
        let compressed_extra = compress_zstd_level1(&valid_oversized_extra).expect("zstd compress extra");
        let mut extra_row = Vec::new();
        extra_row.extend_from_slice(&TypeId(1).0.to_le_bytes());
        extra_row.extend_from_slice(&(FLAG_HAS_EXTRA | FLAG_EXTRA_ZSTD).to_le_bytes());
        extra_row.extend_from_slice(&0u16.to_le_bytes());
        extra_row.extend_from_slice(&1u16.to_le_bytes());
        extra_row.extend_from_slice(&1u64.to_le_bytes());
        extra_row.extend_from_slice(&0i64.to_le_bytes());
        extra_row.extend_from_slice(&0i64.to_le_bytes());
        extra_row.extend_from_slice(&0i64.to_le_bytes());
        extra_row.extend_from_slice(b"a");
        let extra_frame_len = 4 + compressed_extra.len();
        extra_row.extend_from_slice(&(extra_frame_len as u32).to_le_bytes());
        extra_row.extend_from_slice(&(valid_oversized_extra.len() as u32).to_le_bytes());
        extra_row.extend_from_slice(&compressed_extra);
        let extra_err = decode_row(&extra_row, |_| Ok(None)).unwrap_err();
        assert_eq!(extra_err.code, ErrorCode::Corrupted);
        assert!(
            extra_err.message.contains("exceeds max 4096"),
            "expected inline 4 KiB zstd cap error, got: {}",
            extra_err.message
        );

        // 3. Aliased / identical FieldDir offsets (OOM multiplier) must be rejected in full decode,
        // projected decode including only FieldId(1), AND projected decode including only FieldId(2).
        let mut aliased = Vec::new();
        aliased.extend_from_slice(&TypeId(1).0.to_le_bytes());
        aliased.extend_from_slice(&0u16.to_le_bytes());
        aliased.extend_from_slice(&2u16.to_le_bytes());
        aliased.extend_from_slice(&1u16.to_le_bytes());
        aliased.extend_from_slice(&1u64.to_le_bytes());
        aliased.extend_from_slice(&0i64.to_le_bytes());
        aliased.extend_from_slice(&0i64.to_le_bytes());
        aliased.extend_from_slice(&0i64.to_le_bytes());
        aliased.extend_from_slice(b"a");
        for fid in [1u16, 2u16] {
            aliased.extend_from_slice(&fid.to_le_bytes());
            aliased.push(0);
            aliased.push(0);
            aliased.extend_from_slice(&16u32.to_le_bytes()); // both point to offset 16!
        }
        encode_value(&CanonicalValue::Bool(true), &mut aliased);
        assert_eq!(decode_row(&aliased, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(
            decode_row_projected(&aliased, |fid| fid == FieldId(1), |_| Ok(None)).unwrap_err().code,
            ErrorCode::Corrupted
        );
        assert_eq!(
            decode_row_projected(&aliased, |fid| fid == FieldId(2), |_| Ok(None)).unwrap_err().code,
            ErrorCode::Corrupted
        );

        // 4. Strictly-increasing yet *overlapping* inline offsets: FieldId(1) occupies bytes 16..25
        // (Int = 9 bytes), while FieldId(2) starts at offset 20 (20 > 16, 20 < 25).
        let mut overlapping = Vec::new();
        overlapping.extend_from_slice(&TypeId(1).0.to_le_bytes());
        overlapping.extend_from_slice(&0u16.to_le_bytes());
        overlapping.extend_from_slice(&2u16.to_le_bytes());
        overlapping.extend_from_slice(&1u16.to_le_bytes());
        overlapping.extend_from_slice(&1u64.to_le_bytes());
        overlapping.extend_from_slice(&0i64.to_le_bytes());
        overlapping.extend_from_slice(&0i64.to_le_bytes());
        overlapping.extend_from_slice(&0i64.to_le_bytes());
        overlapping.extend_from_slice(b"a");
        // FieldId(1) at offset 16, FieldId(2) at offset 20 (strictly > 16, overlaps FieldId(1)).
        overlapping.extend_from_slice(&1u16.to_le_bytes());
        overlapping.push(0);
        overlapping.push(0);
        overlapping.extend_from_slice(&16u32.to_le_bytes());
        overlapping.extend_from_slice(&2u16.to_le_bytes());
        overlapping.push(0);
        overlapping.push(0);
        overlapping.extend_from_slice(&20u32.to_le_bytes());
        encode_value(&CanonicalValue::Int(0x0102_0304_0506_0708), &mut overlapping);
        let overlap_err = decode_row_projected(&overlapping, |fid| fid == FieldId(1), |_| Ok(None)).unwrap_err();
        assert_eq!(overlap_err.code, ErrorCode::Corrupted);
        assert!(
            overlap_err.message.contains("overlapping inline field"),
            "expected overlapping inline field error, got: {}",
            overlap_err.message
        );
    }

    #[test]
    fn rejects_corrupt_field_dir_and_payload_invariants() {
        // 1. encode_row rejects reserved FieldId(0).
        let bad_row = PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 1,
                ext_id: "x".into(),
                updated_seq: 1,
                created_at_ms: 0,
                updated_at_ms: 0,
                trashed_at_ms: 0,
            },
            fields: BTreeMap::from([(EXTRA_BLOB_FIELD_ID, CanonicalValue::Int(1))]),
            extra: BTreeMap::new(),
        };
        assert_eq!(encode_row(&bad_row).unwrap_err().code, ErrorCode::InvalidArgument);

        // Build a valid base row with inline extra + 2 inline fields to mutate per case.
        let good = PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 2,
                ext_id: "x".into(),
                updated_seq: 1,
                created_at_ms: 0,
                updated_at_ms: 0,
                trashed_at_ms: 0,
            },
            fields: BTreeMap::from([(FieldId(1), CanonicalValue::Bool(true)), (FieldId(2), CanonicalValue::Int(7))]),
            extra: BTreeMap::from([("k".into(), CanonicalValue::Bool(false))]),
        };
        let encoded = encode_row(&good).unwrap();
        let (_, payload_off) = decode_row_header(&encoded.row_bytes).unwrap();

        // 2. decode_single_field & projected decode (even skipping all fields) reject val_off inside
        // inline ExtraFields (val_off < values_base) AND val_off >= payload.len().
        let mut in_extra = encoded.row_bytes.clone();
        let dir_end_u32 = 16u32;
        in_extra[payload_off + 4..payload_off + 8].copy_from_slice(&(dir_end_u32 + 4).to_le_bytes());
        assert_eq!(decode_single_field(&in_extra, FieldId(1), |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(decode_row(&in_extra, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(decode_row_projected(&in_extra, |_| false, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);

        let mut past_end = encoded.row_bytes.clone();
        let payload_len_u32 = (past_end.len() - payload_off) as u32;
        past_end[payload_off + 12..payload_off + 16].copy_from_slice(&payload_len_u32.to_le_bytes());
        assert_eq!(decode_row_projected(&past_end, |_| false, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);

        // 3. Unsorted FieldDir (FieldId(2) before FieldId(1)) AND duplicate FieldId (both FieldId(1)) rejected.
        let mut unsorted = encoded.row_bytes.clone();
        let e0 = unsorted[payload_off..payload_off + 8].to_vec();
        let e1 = unsorted[payload_off + 8..payload_off + 16].to_vec();
        unsorted[payload_off..payload_off + 8].copy_from_slice(&e1);
        unsorted[payload_off + 8..payload_off + 16].copy_from_slice(&e0);
        assert_eq!(decode_row(&unsorted, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);

        let mut dup_fid = encoded.row_bytes.clone();
        dup_fid[payload_off + 8..payload_off + 10].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(decode_row(&dup_fid, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);

        // 4. Non-zero reserved byte entry[2] rejected.
        let mut bad_reserved = encoded.row_bytes.clone();
        bad_reserved[payload_off + 2] = 0x01;
        assert_eq!(decode_row(&bad_reserved, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(
            decode_single_field(&bad_reserved, FieldId(1), |_| Ok(None)).unwrap_err().code,
            ErrorCode::Corrupted
        );

        // 5. FieldId(0) in FieldDir rejected.
        let mut zero_fid = encoded.row_bytes.clone();
        zero_fid[payload_off..payload_off + 2].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(decode_row(&zero_fid, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);

        // 6. FIELD_FLAG_BLOB without row FLAG_HAS_BLOBS rejected even when `load_blob` returns a valid blob.
        let mut valid_raw_blob = vec![0x00];
        encode_value(&CanonicalValue::Int(42), &mut valid_raw_blob);
        let mut blob_no_flag = encoded.row_bytes.clone();
        blob_no_flag[payload_off + 3] = FIELD_FLAG_BLOB;
        assert_eq!(
            decode_row(&blob_no_flag, |_| Ok(Some(valid_raw_blob.clone()))).unwrap_err().code,
            ErrorCode::Corrupted
        );
        assert_eq!(
            decode_single_field(&blob_no_flag, FieldId(1), |_| Ok(Some(valid_raw_blob.clone()))).unwrap_err().code,
            ErrorCode::Corrupted
        );

        // 6b. Row FLAG_HAS_BLOBS set with zero blob fields rejected by both decode_row and decode_row_projected.
        let mut flag_no_blob = encoded.row_bytes.clone();
        let cur_flags = u16::from_le_bytes([flag_no_blob[2], flag_no_blob[3]]);
        flag_no_blob[2..4].copy_from_slice(&(cur_flags | FLAG_HAS_BLOBS).to_le_bytes());
        assert_eq!(decode_row(&flag_no_blob, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(
            decode_row_projected(&flag_no_blob, |_| false, |_| Ok(None)).unwrap_err().code,
            ErrorCode::Corrupted
        );

        // 7. Trailing payload garbage rejected by decode_row.
        let mut trailing = encoded.row_bytes.clone();
        trailing.push(0xff);
        assert_eq!(decode_row(&trailing, |_| Ok(None)).unwrap_err().code, ErrorCode::Corrupted);
    }

    #[test]
    fn owned_and_borrowed_resolution_agree_on_unsorted_typedef_fields() {
        use crate::{FieldDef, FieldKind};
        let mk_fdef = |id: u16, name: &str, archived: bool| FieldDef {
            id: FieldId(id),
            name: name.into(),
            kind: FieldKind::String,
            optional: true,
            nullable: false,
            archived,
        };
        // Higher archived FieldId(8) precedes lower archived FieldId(7) in `tdef.fields`,
        // plus an unrelated higher archived FieldId(9) ("other") to guard `fdef.archived && fdef.name == name`.
        let tdef = TypeDef {
            id: TypeId(1),
            name: "Doc".into(),
            fields: vec![mk_fdef(9, "other", true), mk_fdef(8, "dup", true), mk_fdef(7, "dup", true)],
            next_field_id: 10,
            archived: false,
            additional_fields: true,
            short_code: None,
            change_order: false,
            declared_by: None,
        };
        let fields = BTreeMap::from([
            (FieldId(7), CanonicalValue::EntityRef(777)),
            (FieldId(8), CanonicalValue::String("high".into())),
            (FieldId(9), CanonicalValue::String("other-val".into())),
        ]);
        let extra = BTreeMap::new();
        let borrowed = resolve_row_fields_parts(&tdef, &fields, &extra);
        let mut owned = BTreeMap::new();
        let mut emit_count = 0usize;
        visit_resolved_row_fields_owned(&tdef, fields.clone(), extra.clone(), |k, v| {
            emit_count += 1;
            assert!(owned.insert(k, v).is_none(), "must not emit shadowed lower archived FieldId");
            Ok::<(), ()>(())
        })
        .unwrap();
        let packed = PackedRow {
            header: RowHeader {
                type_id: TypeId(1),
                flags: 0,
                field_count: 3,
                ext_id: "d".into(),
                updated_seq: 1,
                created_at_ms: 0,
                updated_at_ms: 0,
                trashed_at_ms: 0,
            },
            fields,
            extra,
        };
        let expected = BTreeMap::from([
            ("dup".into(), CanonicalValue::String("high".into())),
            ("other".into(), CanonicalValue::String("other-val".into())),
        ]);
        assert_eq!(borrowed, expected);
        assert_eq!(owned, expected);
        assert_eq!(emit_count, 2);
        assert_eq!(resolve_single_field(&tdef, &packed, "dup"), Some(CanonicalValue::String("high".into())));
        assert_eq!(resolve_single_field(&tdef, &packed, "absent"), None);
    }
}
