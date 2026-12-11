//! Full-Text BM25F projection with Block-Max WAND (BMW) inside a single sub-DB.
//!
//! Table tags inside the index's pooled `SubDbSlot`:
//! - `0x00` -> `TextStats { doc_count: u64, total_weighted_len: u64, field_len_totals: Vec<u64> }`
//! - `0x01 || term_utf8` -> `TermDictEntry { doc_freq: u32, max_weighted_tf: u32, min_weighted_doc_len: u64 }`
//! - `0x02 || term_utf8 || 0x00 || bucket(u64 BE)` -> BP128 fixed-128-doc bitpacked frame (`BlockMaxHeader(18B)` + bitpacked deltas, weighted TFs, weighted doc lengths)
//! - `0x03 || EntityKey(8B BE)` -> bounded-zstd binary `StoredDoc` (exact incremental delta & exhaustive reference)
//! - `0x04 || bucket(u64 BE)` -> compact `(offset: u8, weighted_doc_len: u64)` table for O(1) length lookup
//! - `0x05 || term_utf8 || 0x00 || bucket(u64 BE)` -> `PosBlock` with O(log count) binary-searchable offset directory for zero-zstd phrase verification

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read as _, Seek as _, SeekFrom, Write as _};

use charabia::Tokenize;
use elmdb_engine::{EntityKey, FieldId, PackedRow, SystemDbs, TypeId, read_packed_row, scan_type_keys_in_range};
use elmdb_storage::{KvCursor, KvRead, KvWrite, StorageError, SubDbHandle};
use elmdb_wire::{CanonicalValue, ElmdbError, ErrorCode, Result};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::state::KvMut;

pub const TAG_STATS: u8 = 0x00;
pub const TAG_DICT: u8 = 0x01;
pub const TAG_BLOCK: u8 = 0x02;
pub const TAG_DOCS: u8 = 0x03;
pub const TAG_LENGTHS: u8 = 0x04;
pub const TAG_POS: u8 = 0x05;

/// Single-sourced sub-DB half-open byte range covering all Text index entries (`TAG_STATS..=TAG_POS`).
pub const RANGE_ALL: (&[u8], &[u8]) = (&[TAG_STATS], &[TAG_POS + 1]);

const DOC_RAW: u8 = 0x00;
const DOC_ZSTD: u8 = 0x01;
const DOC_ZSTD_THRESHOLD: usize = 128;
const MAX_DOC_BYTES: usize = 32 * 1024 * 1024;

/// Position gap inserted between elements of a list-of-string field so phrases never span elements.
pub const ELEMENT_GAP: u32 = 64;
/// Maximum UTF-8 byte length of an indexed term.
pub const MAX_TERM_BYTES: usize = 128;
/// Entities per posting block (`EntityKey >> 7`, 128-entity aligned buckets).
pub const BLOCK_SHIFT: u32 = 7;

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyzedToken {
    pub term: String,
    pub position: u32,
    pub byte_start: usize,
    pub byte_end: usize,
}

/// Tokenizes text using `charabia` (with camelCase / snake_case splitting and code preservation
/// such as `THR-12` alongside its components).
/// Analyzes `text` for indexing or querying, returning `(tokens, had_oversized)` where
/// `had_oversized` is `true` if any word token exceeded `MAX_TERM_BYTES`.
pub fn analyze_query_terms(text: &str) -> (Vec<AnalyzedToken>, bool) {
    let mut words: Vec<AnalyzedToken> = Vec::new();
    for token in text.tokenize() {
        if !token.is_word() || token.lemma().is_empty() {
            continue;
        }
        words.push(AnalyzedToken {
            term: crate::trigram::fold_case(token.lemma()),
            position: words.len() as u32,
            byte_start: token.byte_start,
            byte_end: token.byte_end,
        });
    }
    let mut had_oversized = false;
    let mut out = Vec::with_capacity(words.len());
    for (idx, w) in words.iter().enumerate() {
        if w.term.len() <= MAX_TERM_BYTES {
            out.push(AnalyzedToken {
                term: w.term.clone(),
                position: w.position,
                byte_start: w.byte_start,
                byte_end: w.byte_end,
            });
        } else {
            had_oversized = true;
        }
        if let Some(next) = words.get(idx + 1)
            && text.get(w.byte_end..next.byte_start) == Some("-")
            && w.term.chars().all(char::is_alphabetic)
            && next.term.chars().all(|c| c.is_ascii_digit())
        {
            let code = format!("{}-{}", w.term, next.term);
            if code.len() <= MAX_TERM_BYTES {
                out.push(AnalyzedToken {
                    term: code,
                    position: w.position,
                    byte_start: w.byte_start,
                    byte_end: next.byte_end,
                });
            }
        }
    }
    (out, had_oversized)
}

pub fn analyze_text(text: &str) -> Vec<AnalyzedToken> {
    analyze_query_terms(text).0
}

/// Single-pass `O(L + S log S)` UTF-8 byte-span to UTF-16 code-unit span mapper for highlights.
/// Eliminates v1's `O(S * L)` quadratic UTF-16 counting loop.
pub fn map_utf8_spans_to_utf16(text: &str, byte_spans: &[(usize, usize)]) -> Vec<(usize, usize)> {
    if byte_spans.is_empty() {
        return Vec::new();
    }
    // Collect all unique boundary byte offsets we need mapped.
    let mut offsets: Vec<usize> = Vec::with_capacity(byte_spans.len() * 2);
    for &(s, e) in byte_spans {
        offsets.push(s.min(text.len()));
        offsets.push(e.min(text.len()));
    }
    offsets.sort_unstable();
    offsets.dedup();

    let mut mapped: FxHashMap<usize, usize> = FxHashMap::default();
    mapped.reserve(offsets.len());

    let mut cur_utf16 = 0usize;
    let mut off_idx = 0usize;
    for (byte_pos, ch) in text.char_indices() {
        while off_idx < offsets.len() && offsets[off_idx] <= byte_pos {
            mapped.insert(offsets[off_idx], cur_utf16);
            off_idx += 1;
        }
        cur_utf16 += ch.len_utf16();
    }
    while off_idx < offsets.len() {
        mapped.insert(offsets[off_idx], cur_utf16);
        off_idx += 1;
    }

    byte_spans
        .iter()
        .map(|&(s, e)| {
            let s16 = *mapped.get(&s.min(text.len())).unwrap_or(&cur_utf16);
            let e16 = *mapped.get(&e.min(text.len())).unwrap_or(&cur_utf16);
            (s16, e16)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Compact binary codecs for stats, dict, blocks, docs, lengths
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextStats {
    pub doc_count: u64,
    pub total_weighted_len: u64,
    pub field_len_totals: Vec<u64>,
}

impl TextStats {
    fn empty(field_count: usize) -> Self {
        Self { doc_count: 0, total_weighted_len: 0, field_len_totals: vec![0; field_count] }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(18 + self.field_len_totals.len() * 8);
        out.extend_from_slice(&self.doc_count.to_le_bytes());
        out.extend_from_slice(&self.total_weighted_len.to_le_bytes());
        out.extend_from_slice(&(self.field_len_totals.len() as u16).to_le_bytes());
        for &l in &self.field_len_totals {
            out.extend_from_slice(&l.to_le_bytes());
        }
        out
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() < 18 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated text stats"));
        }
        let doc_count = u64::from_le_bytes(raw[0..8].try_into().expect("8"));
        let total_weighted_len = u64::from_le_bytes(raw[8..16].try_into().expect("8"));
        let n = u16::from_le_bytes([raw[16], raw[17]]) as usize;
        if raw.len() != 18 + n * 8 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt text stats length"));
        }
        let mut field_len_totals = Vec::with_capacity(n);
        for i in 0..n {
            let off = 18 + i * 8;
            field_len_totals.push(u64::from_le_bytes(raw[off..off + 8].try_into().expect("8")));
        }
        Ok(Self { doc_count, total_weighted_len, field_len_totals })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermDictEntry {
    pub doc_freq: u32,
    pub max_weighted_tf: u32,
    pub min_weighted_doc_len: u64,
}

impl TermDictEntry {
    fn encode(self) -> [u8; 16] {
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&self.doc_freq.to_le_bytes());
        buf[4..8].copy_from_slice(&self.max_weighted_tf.to_le_bytes());
        buf[8..16].copy_from_slice(&self.min_weighted_doc_len.to_le_bytes());
        buf
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() != 16 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt term dict entry"));
        }
        Ok(Self {
            doc_freq: u32::from_le_bytes(raw[0..4].try_into().expect("4")),
            max_weighted_tf: u32::from_le_bytes(raw[4..8].try_into().expect("4")),
            min_weighted_doc_len: u64::from_le_bytes(raw[8..16].try_into().expect("8")),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Posting {
    offset: u8, // 0..128 within bucket
    weighted_tf: u32,
    weighted_doc_len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PostingBlock {
    max_weighted_tf: u32,
    min_weighted_doc_len: u64,
    postings: Vec<Posting>,
}

const BP128_HEADER_BYTES: usize = 18;

#[inline]
fn bit_width(max_val: u64) -> u8 {
    if max_val == 0 { 0 } else { (64 - max_val.leading_zeros()) as u8 }
}

#[inline]
fn packed_byte_len(count: usize, width: u8) -> usize {
    (count * (width as usize)).div_ceil(8)
}

fn pack_bits(values: &[u64], width: u8, out: &mut Vec<u8>) {
    if width == 0 || values.is_empty() {
        return;
    }
    let mut acc: u128 = 0;
    let mut bits: u32 = 0;
    for &v in values {
        acc |= (v as u128) << bits;
        bits += width as u32;
        while bits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            bits -= 8;
        }
    }
    if bits > 0 {
        out.push(acc as u8);
    }
}

fn unpack_bits_slice(src: &[u8], out: &mut [u64], width: u8) -> Result<()> {
    let count = out.len();
    if count == 0 {
        if !src.is_empty() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "unexpected bytes in empty bitpacked stream"));
        }
        return Ok(());
    }
    if width == 0 {
        if !src.is_empty() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "unexpected bytes in zero-width bitpacked stream"));
        }
        out.fill(0);
        return Ok(());
    }
    let expected = packed_byte_len(count, width);
    if src.len() != expected {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "bitpacked stream length mismatch"));
    }
    let w = width as u32;
    if width <= 32 {
        // Fast 64-bit accumulator path (covers all `bw_delta <= 7`, `bw_tf <= 32`, and typical `bw_len <= 32`).
        let mask: u64 = (1u64 << w) - 1;
        let mut acc: u64 = 0;
        let mut bits: u32 = 0;
        let mut byte_idx = 0usize;
        for slot in out.iter_mut() {
            while bits < w {
                acc |= (src[byte_idx] as u64) << bits;
                byte_idx += 1;
                bits += 8;
            }
            *slot = acc & mask;
            acc >>= w;
            bits -= w;
        }
        if byte_idx != src.len() || acc != 0 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "non-zero trailing padding bits in BP128 frame"));
        }
        return Ok(());
    }
    let mask: u128 = (1u128 << w) - 1;
    let mut acc: u128 = 0;
    let mut bits: u32 = 0;
    let mut byte_idx = 0usize;
    for slot in out.iter_mut() {
        while bits < w {
            acc |= (src[byte_idx] as u128) << bits;
            byte_idx += 1;
            bits += 8;
        }
        *slot = (acc & mask) as u64;
        acc >>= w;
        bits -= w;
    }
    if byte_idx != src.len() || acc != 0 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "non-zero trailing padding bits in BP128 frame"));
    }
    Ok(())
}

impl PostingBlock {
    fn recompute_bounds(&mut self) {
        self.max_weighted_tf = 0;
        self.min_weighted_doc_len = u64::MAX;
        for p in &self.postings {
            self.max_weighted_tf = self.max_weighted_tf.max(p.weighted_tf);
            self.min_weighted_doc_len = self.min_weighted_doc_len.min(p.weighted_doc_len);
        }
    }

    fn encode(&self) -> Vec<u8> {
        debug_assert!(!self.postings.is_empty() && self.postings.len() <= (1usize << BLOCK_SHIFT));
        let count = self.postings.len();
        let first_offset = self.postings[0].offset;
        let max_doc_offset = self.postings[count - 1].offset;

        let mut deltas = [0u64; 128];
        let mut tfs = [0u64; 128];
        let mut lens = [0u64; 128];
        let mut max_delta = 0u64;
        let mut max_tf = 0u64;
        let mut max_len = 0u64;

        let mut prev_off = first_offset;
        for (i, p) in self.postings.iter().enumerate() {
            if i > 0 {
                let d = (p.offset - prev_off) as u64;
                deltas[i - 1] = d;
                max_delta = max_delta.max(d);
                prev_off = p.offset;
            }
            let tf = p.weighted_tf as u64;
            tfs[i] = tf;
            max_tf = max_tf.max(tf);
            lens[i] = p.weighted_doc_len;
            max_len = max_len.max(p.weighted_doc_len);
        }

        let bw_delta = if count > 1 { bit_width(max_delta) } else { 0 };
        let bw_tf = bit_width(max_tf);
        let bw_len = bit_width(max_len);

        let body_len =
            packed_byte_len(count - 1, bw_delta) + packed_byte_len(count, bw_tf) + packed_byte_len(count, bw_len);
        let mut out = Vec::with_capacity(BP128_HEADER_BYTES + body_len);
        out.extend_from_slice(&self.max_weighted_tf.to_le_bytes());
        out.extend_from_slice(&self.min_weighted_doc_len.to_le_bytes());
        out.push(max_doc_offset);
        out.push(count as u8);
        out.push(first_offset);
        out.push(bw_delta);
        out.push(bw_tf);
        out.push(bw_len);
        pack_bits(&deltas[..count - 1], bw_delta, &mut out);
        pack_bits(&tfs[..count], bw_tf, &mut out);
        pack_bits(&lens[..count], bw_len, &mut out);
        out
    }

    /// Reads ONLY the fixed 18-byte BP128 block header `(max_weighted_tf, min_weighted_doc_len, max_doc_offset, count)`.
    #[inline]
    fn decode_header(raw: &[u8]) -> Result<(u32, u64, u8, u8)> {
        if raw.len() < BP128_HEADER_BYTES {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated BP128 posting block header"));
        }
        let max_tf = u32::from_le_bytes(raw[0..4].try_into().expect("4"));
        let min_len = u64::from_le_bytes(raw[4..12].try_into().expect("8"));
        let max_doc_offset = raw[12];
        let count = raw[13];
        let max_per_block = 1usize << BLOCK_SHIFT;
        if count == 0 || (count as usize) > max_per_block || (max_doc_offset as usize) >= max_per_block {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "BP128 posting block header out of bounds"));
        }
        Ok((max_tf, min_len, max_doc_offset, count))
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        let mut postings = Vec::new();
        let (max_weighted_tf, min_weighted_doc_len) = Self::decode_into(raw, &mut postings)?;
        Ok(Self { max_weighted_tf, min_weighted_doc_len, postings })
    }

    /// Zero-allocation BP128 block decode directly into a caller-reused `postings` buffer.
    fn decode_into(raw: &[u8], postings: &mut Vec<Posting>) -> Result<(u32, u64)> {
        let (max_weighted_tf, min_weighted_doc_len, max_doc_offset, count_u8) = Self::decode_header(raw)?;
        let count = count_u8 as usize;
        let max_per_block = 1usize << BLOCK_SHIFT;
        let first_offset = raw[14];
        let bw_delta = raw[15];
        let bw_tf = raw[16];
        let bw_len = raw[17];
        if (first_offset as usize) >= max_per_block
            || first_offset > max_doc_offset
            || bw_delta > 7
            || bw_tf > 32
            || bw_len > 64
        {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid BP128 bit widths or offsets"));
        }
        let d_bytes = packed_byte_len(count - 1, bw_delta);
        let tf_bytes = packed_byte_len(count, bw_tf);
        let len_bytes = packed_byte_len(count, bw_len);
        let total = BP128_HEADER_BYTES + d_bytes + tf_bytes + len_bytes;
        if raw.len() != total {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "BP128 posting block byte length mismatch"));
        }
        let mut pos = BP128_HEADER_BYTES;
        let mut deltas = [0u64; 128];
        unpack_bits_slice(&raw[pos..pos + d_bytes], &mut deltas[..count - 1], bw_delta)?;
        pos += d_bytes;
        let mut tfs = [0u64; 128];
        unpack_bits_slice(&raw[pos..pos + tf_bytes], &mut tfs[..count], bw_tf)?;
        pos += tf_bytes;
        let mut lens = [0u64; 128];
        unpack_bits_slice(&raw[pos..pos + len_bytes], &mut lens[..count], bw_len)?;

        postings.clear();
        postings.reserve(count);
        let mut cur_off = first_offset;
        postings.push(Posting { offset: cur_off, weighted_tf: tfs[0] as u32, weighted_doc_len: lens[0] });
        for i in 1..count {
            let delta = deltas[i - 1];
            if delta == 0 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "non-monotonic BP128 posting offset delta"));
            }
            cur_off = cur_off
                .checked_add(delta as u8)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "BP128 posting offset overflow"))?;
            if (cur_off as usize) >= max_per_block {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "BP128 posting offset out of block bounds"));
            }
            postings.push(Posting { offset: cur_off, weighted_tf: tfs[i] as u32, weighted_doc_len: lens[i] });
        }
        if cur_off != max_doc_offset {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "BP128 max_doc_offset mismatch"));
        }
        Ok((max_weighted_tf, min_weighted_doc_len))
    }
}

/// Per-term per-bucket positional skip block (`TAG_POS`) with an O(log count) offset directory so
/// phrase verification decodes ONLY the candidate document's positions with zero `StoredDoc` zstd decompression!
#[derive(Debug, Clone, PartialEq, Eq)]
struct PosBlock {
    entries: Vec<(u8, TermFieldPositions)>,
}

impl PosBlock {
    fn encode(&self) -> Vec<u8> {
        debug_assert!(!self.entries.is_empty() && self.entries.len() <= (1usize << BLOCK_SHIFT));
        let count = self.entries.len();
        let mut payload = Vec::with_capacity(count * 8);
        let mut dir = Vec::with_capacity(count * 5);
        for (offset, fpos) in &self.entries {
            let start = payload.len() as u32;
            dir.push(*offset);
            dir.extend_from_slice(&start.to_le_bytes());
            write_varint(fpos.len() as u64, &mut payload);
            for (fi, positions) in fpos {
                payload.push(*fi);
                write_varint(positions.len() as u64, &mut payload);
                let mut prev = 0u32;
                for &p in positions {
                    write_varint((p - prev) as u64, &mut payload);
                    prev = p;
                }
            }
        }
        let mut out = Vec::with_capacity(1 + dir.len() + payload.len());
        out.push(count as u8);
        out.extend_from_slice(&dir);
        out.extend_from_slice(&payload);
        out
    }

    fn decode_payload_slice(slice: &[u8]) -> Result<TermFieldPositions> {
        let mut pos = 0usize;
        let fcount = read_varint(slice, &mut pos)? as usize;
        let mut fpos = Vec::with_capacity(fcount.min(32));
        for _ in 0..fcount {
            if pos >= slice.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated field idx in pos block"));
            }
            let fi = slice[pos];
            pos += 1;
            let pcount = read_varint(slice, &mut pos)? as usize;
            let mut positions = Vec::with_capacity(pcount.min(256));
            let mut cur = 0u32;
            for _ in 0..pcount {
                cur = cur.saturating_add(read_varint(slice, &mut pos)? as u32);
                positions.push(cur);
            }
            fpos.push((fi, positions));
        }
        if pos != slice.len() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in pos block entry"));
        }
        Ok(fpos)
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.is_empty() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "empty pos block"));
        }
        let count = raw[0] as usize;
        let max_per_block = 1usize << BLOCK_SHIFT;
        if count == 0 || count > max_per_block {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid pos block count"));
        }
        let dir_end = 1 + count * 5;
        if raw.len() < dir_end {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated pos block directory"));
        }
        let payload = &raw[dir_end..];
        let mut entries = Vec::with_capacity(count);
        let mut prev_off: Option<u8> = None;
        for i in 0..count {
            let d = 1 + i * 5;
            let off = raw[d];
            if (off as usize) >= max_per_block || prev_off.is_some_and(|p| off <= p) {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "non-monotonic or invalid pos block offset"));
            }
            prev_off = Some(off);
            let start = u32::from_le_bytes(raw[d + 1..d + 5].try_into().expect("4")) as usize;
            if i == 0 && start != 0 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "pos block entry 0 must start at offset 0"));
            }
            let end = if i + 1 < count {
                let nd = 1 + (i + 1) * 5;
                u32::from_le_bytes(raw[nd + 1..nd + 5].try_into().expect("4")) as usize
            } else {
                payload.len()
            };
            if start > end || end > payload.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt pos block directory span"));
            }
            let fpos = Self::decode_payload_slice(&payload[start..end])?;
            entries.push((off, fpos));
        }
        Ok(Self { entries })
    }

    /// O(log count) binary search inside the raw `PosBlock` directory decoding ONLY `target_offset`!
    fn find_doc_positions(raw: &[u8], target_offset: u8) -> Result<Option<TermFieldPositions>> {
        if raw.is_empty() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "empty pos block"));
        }
        let count = raw[0] as usize;
        let max_per_block = 1usize << BLOCK_SHIFT;
        if count == 0 || count > max_per_block {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid pos block count"));
        }
        let dir_end = 1 + count * 5;
        if raw.len() < dir_end {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated pos block directory"));
        }
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = raw[1 + mid * 5];
            match off.cmp(&target_offset) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => {
                    let payload = &raw[dir_end..];
                    let d = 1 + mid * 5;
                    let start = u32::from_le_bytes(raw[d + 1..d + 5].try_into().expect("4")) as usize;
                    if mid == 0 && start != 0 {
                        return Err(ElmdbError::new(ErrorCode::Corrupted, "pos block entry 0 must start at offset 0"));
                    }
                    let end = if mid + 1 < count {
                        let nd = 1 + (mid + 1) * 5;
                        u32::from_le_bytes(raw[nd + 1..nd + 5].try_into().expect("4")) as usize
                    } else {
                        payload.len()
                    };
                    if start > end || end > payload.len() {
                        return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt pos block directory span"));
                    }
                    return Ok(Some(Self::decode_payload_slice(&payload[start..end])?));
                }
            }
        }
        Ok(None)
    }
}

type TermFieldPositions = Vec<(u8, Vec<u32>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredDoc {
    weighted_doc_len: u64,
    field_lens: Vec<u64>,
    /// Sorted by term: `(term, weighted_tf, positions_by_field)`.
    terms: Vec<(String, u32, TermFieldPositions)>,
}

impl StoredDoc {
    fn encode(&self) -> Result<Vec<u8>> {
        let mut raw = Vec::with_capacity(64 + self.terms.len() * 16);
        write_varint(self.weighted_doc_len, &mut raw);
        write_varint(self.field_lens.len() as u64, &mut raw);
        for &fl in &self.field_lens {
            write_varint(fl, &mut raw);
        }
        write_varint(self.terms.len() as u64, &mut raw);
        for (term, wtf, fpos) in &self.terms {
            write_varint(term.len() as u64, &mut raw);
            raw.extend_from_slice(term.as_bytes());
            write_varint(*wtf as u64, &mut raw);
            write_varint(fpos.len() as u64, &mut raw);
            for (fi, positions) in fpos {
                raw.push(*fi);
                write_varint(positions.len() as u64, &mut raw);
                let mut prev = 0u32;
                for &p in positions {
                    write_varint((p - prev) as u64, &mut raw);
                    prev = p;
                }
            }
        }
        if raw.len() > MAX_DOC_BYTES {
            return Err(ElmdbError::new(
                ErrorCode::ResourceLimit,
                format!("encoded text doc {} B exceeds {} B cap", raw.len(), MAX_DOC_BYTES),
            ));
        }
        if raw.len() >= DOC_ZSTD_THRESHOLD {
            let compressed =
                zstd::bulk::compress(&raw, 1).map_err(|e| ElmdbError::new(ErrorCode::Internal, e.to_string()))?;
            if compressed.len() + 5 < raw.len() {
                let mut out = Vec::with_capacity(5 + compressed.len());
                out.push(DOC_ZSTD);
                out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
                out.extend_from_slice(&compressed);
                return Ok(out);
            }
        }
        let mut out = Vec::with_capacity(1 + raw.len());
        out.push(DOC_RAW);
        out.extend_from_slice(&raw);
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "empty stored text doc"));
        }
        let owned;
        let raw: &[u8] = match bytes[0] {
            DOC_RAW => &bytes[1..],
            DOC_ZSTD => {
                if bytes.len() < 5 {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated zstd text doc"));
                }
                let expected = u32::from_le_bytes(bytes[1..5].try_into().expect("4")) as usize;
                if expected > MAX_DOC_BYTES {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "text doc exceeds 32 MiB cap"));
                }
                let decoder = zstd::stream::read::Decoder::new(&bytes[5..])
                    .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, e.to_string()))?;
                let mut buf = Vec::with_capacity(expected.min(64 * 1024));
                decoder
                    .take((expected as u64) + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, e.to_string()))?;
                if buf.len() != expected {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "text doc decompressed length mismatch"));
                }
                owned = buf;
                &owned
            }
            other => return Err(ElmdbError::new(ErrorCode::Corrupted, format!("unknown doc flag {other}"))),
        };

        let mut pos = 0usize;
        let weighted_doc_len = read_varint(raw, &mut pos)?;
        let fl_count = read_varint(raw, &mut pos)? as usize;
        let mut field_lens = Vec::with_capacity(fl_count.min(64));
        for _ in 0..fl_count {
            field_lens.push(read_varint(raw, &mut pos)?);
        }
        let term_count = read_varint(raw, &mut pos)? as usize;
        let mut terms: Vec<(String, u32, TermFieldPositions)> = Vec::with_capacity(term_count.min(1024));
        for _ in 0..term_count {
            let tlen = read_varint(raw, &mut pos)? as usize;
            let end = pos
                .checked_add(tlen)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "term length overflow in stored doc"))?;
            if end > raw.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated term in stored doc"));
            }
            let term = std::str::from_utf8(&raw[pos..end])
                .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "non-utf8 term"))?
                .to_owned();
            pos = end;
            let wtf = read_varint(raw, &mut pos)? as u32;
            let fcount = read_varint(raw, &mut pos)? as usize;
            let mut fpos = Vec::with_capacity(fcount.min(32));
            for _ in 0..fcount {
                if pos >= raw.len() {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated field idx"));
                }
                let fi = raw[pos];
                pos += 1;
                let pcount = read_varint(raw, &mut pos)? as usize;
                let mut positions = Vec::with_capacity(pcount.min(256));
                let mut cur = 0u32;
                for _ in 0..pcount {
                    cur = cur.saturating_add(read_varint(raw, &mut pos)? as u32);
                    positions.push(cur);
                }
                fpos.push((fi, positions));
            }
            if let Some((prev, _, _)) = terms.last()
                && prev.as_str() >= term.as_str()
            {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "unsorted or duplicate terms in stored doc"));
            }
            terms.push((term, wtf, fpos));
        }
        if pos != raw.len() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in stored doc"));
        }
        Ok(Self { weighted_doc_len, field_lens, terms })
    }
}

fn write_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn read_varint(raw: &[u8], pos: &mut usize) -> Result<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= raw.len() || shift >= 64 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt varint"));
        }
        let b = raw[*pos];
        *pos += 1;
        out |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
}

fn dict_key(term: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + term.len());
    k.push(TAG_DICT);
    k.extend_from_slice(term.as_bytes());
    k
}

fn block_key(term: &str, bucket: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + term.len() + 1 + 8);
    k.push(TAG_BLOCK);
    k.extend_from_slice(term.as_bytes());
    k.push(0x00);
    k.extend_from_slice(&bucket.to_be_bytes());
    k
}

fn pos_key(term: &str, bucket: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + term.len() + 1 + 8);
    k.push(TAG_POS);
    k.extend_from_slice(term.as_bytes());
    k.push(0x00);
    k.extend_from_slice(&bucket.to_be_bytes());
    k
}

fn doc_key(key: EntityKey) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = TAG_DOCS;
    k[1..9].copy_from_slice(&key.to_be_bytes());
    k
}

fn length_key(bucket: u64) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = TAG_LENGTHS;
    k[1..9].copy_from_slice(&bucket.to_be_bytes());
    k
}

fn encode_length_block(entries: &[(u8, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + entries.len() * 9);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for &(off, len) in entries {
        out.push(off);
        out.extend_from_slice(&len.to_le_bytes());
    }
    out
}

fn decode_length_block(raw: &[u8]) -> Result<Vec<(u8, u64)>> {
    if raw.len() < 2 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated length block"));
    }
    let n = u16::from_le_bytes([raw[0], raw[1]]) as usize;
    if raw.len() != 2 + n * 9 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt length block"));
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let off = 2 + i * 9;
        let k_off = raw[off];
        let len = u64::from_le_bytes(raw[off + 1..off + 9].try_into().expect("8"));
        out.push((k_off, len));
    }
    Ok(out)
}

fn build_doc_from_row(row: &PackedRow, fields: &[(FieldId, u16)]) -> Result<Option<StoredDoc>> {
    if fields.len() > 256 {
        return Err(ElmdbError::new(ErrorCode::InvalidSchema, "text index supports at most 256 fields"));
    }
    let mut field_lens = vec![0u64; fields.len()];
    let mut weighted_doc_len = 0u64;
    // term -> (weighted_tf, BTreeMap<field_idx, Vec<pos>>)
    let mut by_term: BTreeMap<String, (u32, BTreeMap<u8, Vec<u32>>)> = BTreeMap::new();

    for (fi, &(fid, weight)) in fields.iter().enumerate() {
        let Some(val) = row.fields.get(&fid) else { continue };
        let w = weight.max(1) as u64;
        let mut texts: Vec<&str> = Vec::new();
        match val {
            CanonicalValue::String(s) => texts.push(s.as_str()),
            CanonicalValue::Array(items) => {
                for item in items {
                    if let CanonicalValue::String(s) = item {
                        texts.push(s.as_str());
                    }
                }
            }
            _ => continue,
        }
        let mut base_pos = 0u32;
        let mut word_count = 0u64;
        for text in texts {
            let tokens = analyze_text(text);
            let mut max_pos = 0u32;
            let mut had_token = false;
            for tok in tokens {
                had_token = true;
                max_pos = max_pos.max(tok.position);
                let abs_pos = base_pos.saturating_add(tok.position);
                let entry = by_term.entry(tok.term).or_insert_with(|| (0, BTreeMap::new()));
                entry.0 = entry.0.saturating_add(w as u32);
                entry.1.entry(fi as u8).or_default().push(abs_pos);
            }
            if had_token {
                let words_here = (max_pos as u64) + 1;
                word_count += words_here;
                base_pos = base_pos.saturating_add(max_pos + 1 + ELEMENT_GAP);
            }
        }
        field_lens[fi] = word_count;
        weighted_doc_len = weighted_doc_len.saturating_add(word_count.saturating_mul(w));
    }

    if by_term.is_empty() {
        return Ok(None);
    }

    let terms = by_term.into_iter().map(|(term, (wtf, fmap))| (term, wtf, fmap.into_iter().collect())).collect();
    Ok(Some(StoredDoc { weighted_doc_len: weighted_doc_len.max(1), field_lens, terms }))
}

fn recompute_dict_bounds_from_blocks<R: KvRead>(txn: &R, db: SubDbHandle, term: &str) -> Result<(u32, u64)> {
    let mut prefix = Vec::with_capacity(2 + term.len());
    prefix.push(TAG_BLOCK);
    prefix.extend_from_slice(term.as_bytes());
    prefix.push(0x00);
    let mut cur = txn.cursor(db)?;
    let mut max_tf = 0u32;
    let mut min_len = u64::MAX;
    let mut step = cur.seek_ge(&prefix)?;
    while let Some((k, v)) = step {
        if k.len() != prefix.len() + 8 || !k.starts_with(&prefix) {
            break;
        }
        let (btf, blen, _, _) = PostingBlock::decode_header(&v)?;
        max_tf = max_tf.max(btf);
        min_len = min_len.min(blen);
        step = cur.next()?;
    }
    Ok((max_tf, min_len))
}

fn remove_term_posting<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    bucket: u64,
    term: &str,
    posting: Posting,
) -> Result<()> {
    let offset = posting.offset;
    let bk = block_key(term, bucket);
    if let Some(raw) = txn.get(db, &bk)?.map(std::borrow::Cow::into_owned) {
        let mut blk = PostingBlock::decode(&raw)?;
        if let Ok(idx) = blk.postings.binary_search_by_key(&offset, |p| p.offset) {
            blk.postings.remove(idx);
            if blk.postings.is_empty() {
                txn.del(db, &bk)?;
            } else {
                blk.recompute_bounds();
                txn.put(db, &bk, &blk.encode())?;
            }
        }
    }
    let pk = pos_key(term, bucket);
    if let Some(raw) = txn.get(db, &pk)?.map(std::borrow::Cow::into_owned) {
        let mut pblk = PosBlock::decode(&raw)?;
        if let Ok(idx) = pblk.entries.binary_search_by_key(&offset, |&(o, _)| o) {
            pblk.entries.remove(idx);
            if pblk.entries.is_empty() {
                txn.del(db, &pk)?;
            } else {
                txn.put(db, &pk, &pblk.encode())?;
            }
        }
    }
    let dk = dict_key(term);
    if let Some(raw) = txn.get(db, &dk)?.map(std::borrow::Cow::into_owned) {
        let mut entry = TermDictEntry::decode(&raw)?;
        entry.doc_freq = entry.doc_freq.saturating_sub(1);
        if entry.doc_freq == 0 {
            txn.del(db, &dk)?;
        } else {
            if posting.weighted_tf >= entry.max_weighted_tf || posting.weighted_doc_len <= entry.min_weighted_doc_len {
                let (mtf, mlen) = recompute_dict_bounds_from_blocks(txn, db, term)?;
                entry.max_weighted_tf = mtf;
                entry.min_weighted_doc_len = mlen;
            }
            txn.put(db, &dk, &entry.encode())?;
        }
    }
    Ok(())
}

fn insert_term_posting<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    bucket: u64,
    term: &str,
    posting: Posting,
    fpos: &TermFieldPositions,
) -> Result<()> {
    let offset = posting.offset;
    let bk = block_key(term, bucket);
    let mut blk = match txn.get(db, &bk)?.map(std::borrow::Cow::into_owned) {
        Some(raw) => PostingBlock::decode(&raw)?,
        None => PostingBlock { max_weighted_tf: 0, min_weighted_doc_len: u64::MAX, postings: Vec::new() },
    };
    match blk.postings.binary_search_by_key(&offset, |p| p.offset) {
        Ok(idx) => blk.postings[idx] = posting,
        Err(idx) => blk.postings.insert(idx, posting),
    }
    blk.recompute_bounds();
    txn.put(db, &bk, &blk.encode())?;

    let pk = pos_key(term, bucket);
    let mut pblk = match txn.get(db, &pk)?.map(std::borrow::Cow::into_owned) {
        Some(raw) => PosBlock::decode(&raw)?,
        None => PosBlock { entries: Vec::new() },
    };
    match pblk.entries.binary_search_by_key(&offset, |&(o, _)| o) {
        Ok(idx) => pblk.entries[idx].1 = fpos.clone(),
        Err(idx) => pblk.entries.insert(idx, (offset, fpos.clone())),
    }
    txn.put(db, &pk, &pblk.encode())?;

    let dk = dict_key(term);
    let mut entry = match txn.get(db, &dk)?.map(std::borrow::Cow::into_owned) {
        Some(raw) => TermDictEntry::decode(&raw)?,
        None => TermDictEntry { doc_freq: 0, max_weighted_tf: 0, min_weighted_doc_len: u64::MAX },
    };
    entry.doc_freq = entry.doc_freq.saturating_add(1);
    entry.max_weighted_tf = entry.max_weighted_tf.max(posting.weighted_tf);
    entry.min_weighted_doc_len = entry.min_weighted_doc_len.min(posting.weighted_doc_len);
    txn.put(db, &dk, &entry.encode())?;
    Ok(())
}

fn remove_stored_doc<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    key: EntityKey,
    old_doc: &StoredDoc,
    stats: &mut TextStats,
) -> Result<()> {
    let bucket = key.0 >> BLOCK_SHIFT;
    let offset = (key.0 & ((1u64 << BLOCK_SHIFT) - 1)) as u8;

    stats.doc_count = stats.doc_count.saturating_sub(1);
    stats.total_weighted_len = stats.total_weighted_len.saturating_sub(old_doc.weighted_doc_len);
    for (s, &fl) in stats.field_len_totals.iter_mut().zip(old_doc.field_lens.iter()) {
        *s = s.saturating_sub(fl);
    }

    // Remove length entry.
    let lk = length_key(bucket);
    if let Some(raw) = txn.get(db, &lk)?.map(std::borrow::Cow::into_owned) {
        let mut entries = decode_length_block(&raw)?;
        if let Ok(idx) = entries.binary_search_by_key(&offset, |&(o, _)| o) {
            entries.remove(idx);
            if entries.is_empty() {
                txn.del(db, &lk)?;
            } else {
                txn.put(db, &lk, &encode_length_block(&entries))?;
            }
        }
    }

    // Remove postings, positional skip entries & update dict.
    for (term, old_wtf, _) in &old_doc.terms {
        let posting = Posting { offset, weighted_tf: *old_wtf, weighted_doc_len: old_doc.weighted_doc_len };
        remove_term_posting(txn, db, bucket, term, posting)?;
    }

    txn.del(db, &doc_key(key))?;
    Ok(())
}

fn insert_stored_doc<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    key: EntityKey,
    doc: &StoredDoc,
    stats: &mut TextStats,
) -> Result<()> {
    let bucket = key.0 >> BLOCK_SHIFT;
    let offset = (key.0 & ((1u64 << BLOCK_SHIFT) - 1)) as u8;

    stats.doc_count = stats.doc_count.saturating_add(1);
    stats.total_weighted_len = stats.total_weighted_len.saturating_add(doc.weighted_doc_len);
    for (s, &fl) in stats.field_len_totals.iter_mut().zip(doc.field_lens.iter()) {
        *s = s.saturating_add(fl);
    }

    // Insert length entry.
    let lk = length_key(bucket);
    let mut entries = match txn.get(db, &lk)?.map(std::borrow::Cow::into_owned) {
        Some(raw) => decode_length_block(&raw)?,
        None => Vec::new(),
    };
    match entries.binary_search_by_key(&offset, |&(o, _)| o) {
        Ok(idx) => entries[idx].1 = doc.weighted_doc_len,
        Err(idx) => entries.insert(idx, (offset, doc.weighted_doc_len)),
    }
    txn.put(db, &lk, &encode_length_block(&entries))?;

    // Insert postings, positional skip entries & update dict.
    for (term, wtf, fpos) in &doc.terms {
        let posting = Posting { offset, weighted_tf: *wtf, weighted_doc_len: doc.weighted_doc_len };
        insert_term_posting(txn, db, bucket, term, posting, fpos)?;
    }

    txn.put(db, &doc_key(key), &doc.encode()?)?;
    Ok(())
}

/// Applies an in-place two-pointer diff between two sorted `StoredDoc`s for the same `key`.
///
/// Unchanged terms (`old_wtf == new_wtf`, same `weighted_doc_len`, and identical `fpos`) perform
/// zero KV reads and zero KV writes. Kept terms whose posting changed never trigger a full
/// `recompute_dict_bounds_from_blocks` scan unless their `weighted_tf` actually fell from
/// `>= max_weighted_tf` or their `weighted_doc_len` rose from `<= min_weighted_doc_len`.
fn update_stored_doc_diff<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    key: EntityKey,
    old_doc: &StoredDoc,
    new_doc: &StoredDoc,
    stats: &mut TextStats,
) -> Result<()> {
    let bucket = key.0 >> BLOCK_SHIFT;
    let offset = (key.0 & ((1u64 << BLOCK_SHIFT) - 1)) as u8;

    stats.total_weighted_len =
        stats.total_weighted_len.saturating_sub(old_doc.weighted_doc_len).saturating_add(new_doc.weighted_doc_len);
    for (s, &fl) in stats.field_len_totals.iter_mut().zip(old_doc.field_lens.iter()) {
        *s = s.saturating_sub(fl);
    }
    for (s, &fl) in stats.field_len_totals.iter_mut().zip(new_doc.field_lens.iter()) {
        *s = s.saturating_add(fl);
    }

    let doc_len_changed = old_doc.weighted_doc_len != new_doc.weighted_doc_len;
    if doc_len_changed {
        let lk = length_key(bucket);
        let mut entries = match txn.get(db, &lk)?.map(std::borrow::Cow::into_owned) {
            Some(raw) => decode_length_block(&raw)?,
            None => Vec::new(),
        };
        match entries.binary_search_by_key(&offset, |&(o, _)| o) {
            Ok(idx) => entries[idx].1 = new_doc.weighted_doc_len,
            Err(idx) => entries.insert(idx, (offset, new_doc.weighted_doc_len)),
        }
        txn.put(db, &lk, &encode_length_block(&entries))?;
    }

    let mut i = 0usize;
    let mut j = 0usize;
    loop {
        let cmp = match (old_doc.terms.get(i), new_doc.terms.get(j)) {
            (Some((ot, _, _)), Some((nt, _, _))) => ot.cmp(nt),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => break,
        };
        match cmp {
            Ordering::Less => {
                let (term, old_wtf, _) = &old_doc.terms[i];
                let posting = Posting { offset, weighted_tf: *old_wtf, weighted_doc_len: old_doc.weighted_doc_len };
                remove_term_posting(txn, db, bucket, term, posting)?;
                i += 1;
            }
            Ordering::Greater => {
                let (term, new_wtf, new_fpos) = &new_doc.terms[j];
                let posting = Posting { offset, weighted_tf: *new_wtf, weighted_doc_len: new_doc.weighted_doc_len };
                insert_term_posting(txn, db, bucket, term, posting, new_fpos)?;
                j += 1;
            }
            Ordering::Equal => {
                let (term, old_wtf, old_fpos) = &old_doc.terms[i];
                let (_, new_wtf, new_fpos) = &new_doc.terms[j];
                let posting_changed = *old_wtf != *new_wtf || doc_len_changed;
                let pos_changed = old_fpos != new_fpos;

                if posting_changed {
                    let bk = block_key(term, bucket);
                    let mut blk = match txn.get(db, &bk)?.map(std::borrow::Cow::into_owned) {
                        Some(raw) => PostingBlock::decode(&raw)?,
                        None => {
                            PostingBlock { max_weighted_tf: 0, min_weighted_doc_len: u64::MAX, postings: Vec::new() }
                        }
                    };
                    let posting = Posting { offset, weighted_tf: *new_wtf, weighted_doc_len: new_doc.weighted_doc_len };
                    match blk.postings.binary_search_by_key(&offset, |p| p.offset) {
                        Ok(idx) => blk.postings[idx] = posting,
                        Err(idx) => blk.postings.insert(idx, posting),
                    }
                    blk.recompute_bounds();
                    txn.put(db, &bk, &blk.encode())?;

                    let dk = dict_key(term);
                    if let Some(raw) = txn.get(db, &dk)?.map(std::borrow::Cow::into_owned) {
                        let mut entry = TermDictEntry::decode(&raw)?;
                        let needs_recompute = (*new_wtf < *old_wtf && *old_wtf >= entry.max_weighted_tf)
                            || (new_doc.weighted_doc_len > old_doc.weighted_doc_len
                                && old_doc.weighted_doc_len <= entry.min_weighted_doc_len);
                        let mut dict_dirty = false;
                        if needs_recompute {
                            let (mtf, mlen) = recompute_dict_bounds_from_blocks(txn, db, term)?;
                            if entry.max_weighted_tf != mtf || entry.min_weighted_doc_len != mlen {
                                entry.max_weighted_tf = mtf;
                                entry.min_weighted_doc_len = mlen;
                                dict_dirty = true;
                            }
                        } else {
                            if *new_wtf > entry.max_weighted_tf {
                                entry.max_weighted_tf = *new_wtf;
                                dict_dirty = true;
                            }
                            if new_doc.weighted_doc_len < entry.min_weighted_doc_len {
                                entry.min_weighted_doc_len = new_doc.weighted_doc_len;
                                dict_dirty = true;
                            }
                        }
                        if dict_dirty {
                            txn.put(db, &dk, &entry.encode())?;
                        }
                    }
                }

                if pos_changed {
                    let pk = pos_key(term, bucket);
                    let mut pblk = match txn.get(db, &pk)?.map(std::borrow::Cow::into_owned) {
                        Some(raw) => PosBlock::decode(&raw)?,
                        None => PosBlock { entries: Vec::new() },
                    };
                    match pblk.entries.binary_search_by_key(&offset, |&(o, _)| o) {
                        Ok(idx) => pblk.entries[idx].1 = new_fpos.clone(),
                        Err(idx) => pblk.entries.insert(idx, (offset, new_fpos.clone())),
                    }
                    txn.put(db, &pk, &pblk.encode())?;
                }

                i += 1;
                j += 1;
            }
        }
    }

    txn.put(db, &doc_key(key), &new_doc.encode()?)?;
    Ok(())
}

/// Applies an incremental live-row `(before, after)` delta to a BM25F text index.
pub fn apply_delta<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    fields: &[(FieldId, u16)],
    key: EntityKey,
    _before: Option<&PackedRow>,
    after: Option<&PackedRow>,
) -> Result<()> {
    let mut stats = match txn.get(db, &[TAG_STATS])?.map(std::borrow::Cow::into_owned) {
        Some(raw) => TextStats::decode(&raw)?,
        None => TextStats::empty(fields.len()),
    };

    let existing_doc = txn.get(db, &doc_key(key))?.map(std::borrow::Cow::into_owned);
    let new_doc = match after {
        Some(r) => build_doc_from_row(r, fields)?,
        None => None,
    };

    match (existing_doc, new_doc) {
        (Some(old_raw), Some(doc)) => {
            let old_doc = StoredDoc::decode(&old_raw)?;
            if doc == old_doc {
                return Ok(());
            }
            update_stored_doc_diff(txn, db, key, &old_doc, &doc, &mut stats)?;
        }
        (Some(old_raw), None) => {
            let old_doc = StoredDoc::decode(&old_raw)?;
            remove_stored_doc(txn, db, key, &old_doc, &mut stats)?;
        }
        (None, Some(doc)) => {
            insert_stored_doc(txn, db, key, &doc, &mut stats)?;
        }
        (None, None) => return Ok(()),
    }

    if stats.doc_count == 0 {
        txn.del(db, &[TAG_STATS])?;
    } else {
        txn.put(db, &[TAG_STATS], &stats.encode())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// O(1)-heap streaming sorted rebuild (`hardwood::Tx::load()` + `Tx::plant()`)
// ---------------------------------------------------------------------------

const REBUILD_SCAN_CHUNK: usize = 256;
const REBUILD_HIT_SPILL_BYTES: usize = 4_194_304;
const REBUILD_MAX_MERGE_FANIN: usize = 32;
const REBUILD_IO_BUF_BYTES: usize = 8 * 1024;

#[derive(Eq, PartialEq)]
struct RebuildTermHit {
    term: String,
    key: EntityKey,
    wtf: u32,
    weighted_doc_len: u64,
    fpos: TermFieldPositions,
}

impl Ord for RebuildTermHit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.term.cmp(&other.term).then_with(|| self.key.0.cmp(&other.key.0))
    }
}

impl PartialOrd for RebuildTermHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn io_err(err: std::io::Error) -> ElmdbError {
    ElmdbError::new(ErrorCode::Io, format!("text index rebuild scratch I/O failed: {err}"))
}

fn write_kv_record(w: &mut BufWriter<File>, key: &[u8], val: &[u8]) -> Result<()> {
    let klen = u32::try_from(key.len()).map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "key too large"))?;
    let vlen = u32::try_from(val.len()).map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "value too large"))?;
    w.write_all(&klen.to_le_bytes()).map_err(io_err)?;
    w.write_all(key).map_err(io_err)?;
    w.write_all(&vlen.to_le_bytes()).map_err(io_err)?;
    w.write_all(val).map_err(io_err)?;
    Ok(())
}

fn write_hit_record(w: &mut BufWriter<File>, hit: &RebuildTermHit) -> Result<()> {
    let tlen =
        u16::try_from(hit.term.len()).map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "term length overflow"))?;
    w.write_all(&tlen.to_le_bytes()).map_err(io_err)?;
    w.write_all(hit.term.as_bytes()).map_err(io_err)?;
    w.write_all(&hit.key.0.to_le_bytes()).map_err(io_err)?;
    w.write_all(&hit.wtf.to_le_bytes()).map_err(io_err)?;
    w.write_all(&hit.weighted_doc_len.to_le_bytes()).map_err(io_err)?;
    let fcount = u32::try_from(hit.fpos.len())
        .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "field positions overflow"))?;
    w.write_all(&fcount.to_le_bytes()).map_err(io_err)?;
    for (fi, positions) in &hit.fpos {
        w.write_all(&[*fi]).map_err(io_err)?;
        let plen = u32::try_from(positions.len())
            .map_err(|_| ElmdbError::new(ErrorCode::ResourceLimit, "positions overflow"))?;
        w.write_all(&plen.to_le_bytes()).map_err(io_err)?;
        for &p in positions {
            w.write_all(&p.to_le_bytes()).map_err(io_err)?;
        }
    }
    Ok(())
}

fn read_hit_record(r: &mut BufReader<File>) -> Result<Option<RebuildTermHit>> {
    let mut tlen_buf = [0u8; 2];
    match r.read_exact(&mut tlen_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(io_err(e)),
    }
    let tlen = u16::from_le_bytes(tlen_buf) as usize;
    let mut term_bytes = vec![0u8; tlen];
    r.read_exact(&mut term_bytes).map_err(io_err)?;
    let term = String::from_utf8(term_bytes)
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 term in rebuild run"))?;
    let mut fixed = [0u8; 24];
    r.read_exact(&mut fixed).map_err(io_err)?;
    let key = EntityKey(u64::from_le_bytes(fixed[0..8].try_into().expect("8")));
    let wtf = u32::from_le_bytes(fixed[8..12].try_into().expect("4"));
    let weighted_doc_len = u64::from_le_bytes(fixed[12..20].try_into().expect("8"));
    let fcount = u32::from_le_bytes(fixed[20..24].try_into().expect("4")) as usize;
    let mut fpos = Vec::with_capacity(fcount);
    for _ in 0..fcount {
        let mut hdr = [0u8; 5];
        r.read_exact(&mut hdr).map_err(io_err)?;
        let fi = hdr[0];
        let plen = u32::from_le_bytes(hdr[1..5].try_into().expect("4")) as usize;
        let mut positions = Vec::with_capacity(plen);
        for _ in 0..plen {
            let mut pb = [0u8; 4];
            r.read_exact(&mut pb).map_err(io_err)?;
            positions.push(u32::from_le_bytes(pb));
        }
        fpos.push((fi, positions));
    }
    Ok(Some(RebuildTermHit { term, key, wtf, weighted_doc_len, fpos }))
}

fn spill_hit_run(hits: &mut Vec<RebuildTermHit>) -> Result<File> {
    hits.sort_unstable();
    let file = tempfile::tempfile().map_err(io_err)?;
    let mut writer = BufWriter::with_capacity(REBUILD_IO_BUF_BYTES, file);
    for hit in hits.drain(..) {
        write_hit_record(&mut writer, &hit)?;
    }
    let mut file = writer.into_inner().map_err(|e| io_err(e.into_error()))?;
    file.seek(SeekFrom::Start(0)).map_err(io_err)?;
    Ok(file)
}

fn finish_kv_file(writer: BufWriter<File>) -> Result<BufReader<File>> {
    let mut file = writer.into_inner().map_err(|e| io_err(e.into_error()))?;
    file.seek(SeekFrom::Start(0)).map_err(io_err)?;
    Ok(BufReader::with_capacity(REBUILD_IO_BUF_BYTES, file))
}

struct KvFileIter<R: std::io::Read = BufReader<File>> {
    reader: R,
}

impl<R: std::io::Read> Iterator for KvFileIter<R> {
    type Item = std::result::Result<(Vec<u8>, Vec<u8>), StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut klen_buf = [0u8; 4];
        match self.reader.read_exact(&mut klen_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return None,
            Err(e) => return Some(Err(StorageError::Io(e))),
        }
        let klen = u32::from_le_bytes(klen_buf) as usize;
        let mut key = vec![0u8; klen];
        if let Err(e) = self.reader.read_exact(&mut key) {
            return Some(Err(StorageError::Io(e)));
        }
        let mut vlen_buf = [0u8; 4];
        if let Err(e) = self.reader.read_exact(&mut vlen_buf) {
            return Some(Err(StorageError::Io(e)));
        }
        let vlen = u32::from_le_bytes(vlen_buf) as usize;
        let mut val = vec![0u8; vlen];
        if let Err(e) = self.reader.read_exact(&mut val) {
            return Some(Err(StorageError::Io(e)));
        }
        Some(Ok((key, val)))
    }
}

fn merge_hit_runs(runs: Vec<File>) -> Result<File> {
    let mut readers: Vec<BufReader<File>> =
        runs.into_iter().map(|f| BufReader::with_capacity(REBUILD_IO_BUF_BYTES, f)).collect();
    let mut heap: BinaryHeap<Reverse<(RebuildTermHit, usize)>> = BinaryHeap::with_capacity(readers.len());
    for (idx, r) in readers.iter_mut().enumerate() {
        if let Some(hit) = read_hit_record(r)? {
            heap.push(Reverse((hit, idx)));
        }
    }
    let out_file = tempfile::tempfile().map_err(io_err)?;
    let mut writer = BufWriter::with_capacity(REBUILD_IO_BUF_BYTES, out_file);
    while let Some(Reverse((hit, idx))) = heap.pop() {
        write_hit_record(&mut writer, &hit)?;
        if let Some(next_hit) = read_hit_record(&mut readers[idx])? {
            heap.push(Reverse((next_hit, idx)));
        }
    }
    let mut file = writer.into_inner().map_err(|e| io_err(e.into_error()))?;
    file.seek(SeekFrom::Start(0)).map_err(io_err)?;
    Ok(file)
}

fn reduce_run_fanin(run_files: &mut Vec<File>, max_fanin: usize) -> Result<()> {
    let fanin = max_fanin.max(2);
    while run_files.len() > fanin {
        let mut next_pass = Vec::with_capacity(run_files.len().div_ceil(fanin));
        let mut drain = std::mem::take(run_files).into_iter();
        loop {
            let batch: Vec<File> = drain.by_ref().take(fanin).collect();
            if batch.is_empty() {
                break;
            }
            if batch.len() == 1 {
                next_pass.extend(batch);
            } else {
                next_pass.push(merge_hit_runs(batch)?);
            }
        }
        *run_files = next_pass;
    }
    Ok(())
}

fn compact_run_levels(levels: &mut Vec<Vec<File>>, max_fanin: usize) -> Result<()> {
    let mut lvl = 0;
    while lvl < levels.len() {
        if levels[lvl].len() >= max_fanin {
            let batch = std::mem::take(&mut levels[lvl]);
            let merged = merge_hit_runs(batch)?;
            if lvl + 1 == levels.len() {
                levels.push(Vec::new());
            }
            levels[lvl + 1].push(merged);
        }
        lvl += 1;
    }
    Ok(())
}

/// Rebuilds an entire BM25F text index in strictly ascending key order with bounded O(1) heap
/// and bounded open file descriptors using level-tiered spill runs and [`KvWrite::replace_subdb_sorted`],
/// producing byte-for-byte identical entries to incremental [`apply_delta`].
pub fn rebuild_sorted<W: KvWrite>(
    txn: &mut W,
    dbs: &SystemDbs,
    type_id: TypeId,
    fields: &[(FieldId, u16)],
    db: SubDbHandle,
) -> Result<()> {
    rebuild_sorted_with_limits(txn, dbs, type_id, fields, db, REBUILD_HIT_SPILL_BYTES, REBUILD_MAX_MERGE_FANIN)
}

fn rebuild_sorted_with_limits<W: KvWrite>(
    txn: &mut W,
    dbs: &SystemDbs,
    type_id: TypeId,
    fields: &[(FieldId, u16)],
    db: SubDbHandle,
    spill_bytes: usize,
    max_merge_fanin: usize,
) -> Result<()> {
    let max_fanin = max_merge_fanin.max(2);
    let mut stats = TextStats::empty(fields.len());
    let mut docs_w = BufWriter::with_capacity(REBUILD_IO_BUF_BYTES, tempfile::tempfile().map_err(io_err)?);
    let mut lengths_w = BufWriter::with_capacity(REBUILD_IO_BUF_BYTES, tempfile::tempfile().map_err(io_err)?);

    let mut cur_len_bucket: Option<u64> = None;
    let mut cur_lengths: Vec<(u8, u64)> = Vec::new();
    let mut hit_buf: Vec<RebuildTermHit> = Vec::new();
    let mut hit_buf_bytes = 0usize;
    let mut run_levels: Vec<Vec<File>> = vec![Vec::new()];

    // Pass 1: stream primary rows in ascending `EntityKey` order.
    let mut after: Option<EntityKey> = None;
    loop {
        let keys = scan_type_keys_in_range(txn, dbs, type_id, after, None, REBUILD_SCAN_CHUNK)?;
        if keys.is_empty() {
            break;
        }
        after = keys.last().copied();
        for ek in keys {
            let Some(row) = read_packed_row(txn, dbs, ek)? else {
                continue;
            };
            if row.header.is_trashed() {
                continue;
            }
            let Some(doc) = build_doc_from_row(&row, fields)? else {
                continue;
            };
            let bucket = ek.0 >> BLOCK_SHIFT;
            let offset = (ek.0 & ((1u64 << BLOCK_SHIFT) - 1)) as u8;

            stats.doc_count = stats.doc_count.saturating_add(1);
            stats.total_weighted_len = stats.total_weighted_len.saturating_add(doc.weighted_doc_len);
            for (s, &fl) in stats.field_len_totals.iter_mut().zip(doc.field_lens.iter()) {
                *s = s.saturating_add(fl);
            }

            if cur_len_bucket != Some(bucket) {
                if let Some(prev_b) = cur_len_bucket {
                    write_kv_record(&mut lengths_w, &length_key(prev_b), &encode_length_block(&cur_lengths))?;
                    cur_lengths.clear();
                }
                cur_len_bucket = Some(bucket);
            }
            cur_lengths.push((offset, doc.weighted_doc_len));

            write_kv_record(&mut docs_w, &doc_key(ek), &doc.encode()?)?;

            let wdl = doc.weighted_doc_len;
            for (term, wtf, fpos) in doc.terms {
                let est = 64 + term.len() + fpos.iter().map(|(_, p)| 24 + p.len() * 4).sum::<usize>();
                hit_buf_bytes = hit_buf_bytes.saturating_add(est);
                hit_buf.push(RebuildTermHit { term, key: ek, wtf, weighted_doc_len: wdl, fpos });
            }
            if hit_buf_bytes >= spill_bytes {
                run_levels[0].push(spill_hit_run(&mut hit_buf)?);
                compact_run_levels(&mut run_levels, max_fanin)?;
                hit_buf_bytes = 0;
            }
        }
    }
    if let Some(prev_b) = cur_len_bucket {
        write_kv_record(&mut lengths_w, &length_key(prev_b), &encode_length_block(&cur_lengths))?;
        cur_lengths.clear();
    }

    // Pass 2: k-way merge sorted `(term, key)` hits into `dict`, `block`, and `pos` sorted KV files.
    let mut dict_w = BufWriter::with_capacity(REBUILD_IO_BUF_BYTES, tempfile::tempfile().map_err(io_err)?);
    let mut block_w = BufWriter::with_capacity(REBUILD_IO_BUF_BYTES, tempfile::tempfile().map_err(io_err)?);
    let mut pos_w = BufWriter::with_capacity(REBUILD_IO_BUF_BYTES, tempfile::tempfile().map_err(io_err)?);

    let mut cur_term: Option<String> = None;
    let mut cur_dict = TermDictEntry { doc_freq: 0, max_weighted_tf: 0, min_weighted_doc_len: u64::MAX };
    let mut cur_bucket: Option<u64> = None;
    let mut cur_block = PostingBlock { max_weighted_tf: 0, min_weighted_doc_len: u64::MAX, postings: Vec::new() };
    let mut cur_pos = PosBlock { entries: Vec::new() };

    let flush_bucket = |term: &str,
                        bucket: u64,
                        blk: &mut PostingBlock,
                        pblk: &mut PosBlock,
                        bw: &mut BufWriter<File>,
                        pw: &mut BufWriter<File>|
     -> Result<()> {
        if blk.postings.is_empty() {
            return Ok(());
        }
        blk.recompute_bounds();
        write_kv_record(bw, &block_key(term, bucket), &blk.encode())?;
        write_kv_record(pw, &pos_key(term, bucket), &pblk.encode())?;
        blk.postings.clear();
        blk.max_weighted_tf = 0;
        blk.min_weighted_doc_len = u64::MAX;
        pblk.entries.clear();
        Ok(())
    };

    let mut consume_hit = |hit: RebuildTermHit| -> Result<()> {
        let bucket = hit.key.0 >> BLOCK_SHIFT;
        let offset = (hit.key.0 & ((1u64 << BLOCK_SHIFT) - 1)) as u8;
        if cur_term.as_deref() != Some(hit.term.as_str()) {
            if let Some(prev_term) = cur_term.take() {
                if let Some(prev_b) = cur_bucket.take() {
                    flush_bucket(&prev_term, prev_b, &mut cur_block, &mut cur_pos, &mut block_w, &mut pos_w)?;
                }
                write_kv_record(&mut dict_w, &dict_key(&prev_term), &cur_dict.encode())?;
            }
            cur_term = Some(hit.term);
            cur_dict = TermDictEntry { doc_freq: 0, max_weighted_tf: 0, min_weighted_doc_len: u64::MAX };
            cur_bucket = Some(bucket);
        } else if cur_bucket != Some(bucket) {
            if let Some(prev_b) = cur_bucket.take() {
                let t = cur_term.as_deref().expect("term present");
                flush_bucket(t, prev_b, &mut cur_block, &mut cur_pos, &mut block_w, &mut pos_w)?;
            }
            cur_bucket = Some(bucket);
        }
        cur_dict.doc_freq = cur_dict.doc_freq.saturating_add(1);
        cur_dict.max_weighted_tf = cur_dict.max_weighted_tf.max(hit.wtf);
        cur_dict.min_weighted_doc_len = cur_dict.min_weighted_doc_len.min(hit.weighted_doc_len);
        cur_block.postings.push(Posting { offset, weighted_tf: hit.wtf, weighted_doc_len: hit.weighted_doc_len });
        cur_pos.entries.push((offset, hit.fpos));
        Ok(())
    };

    let mut run_files: Vec<File> = run_levels.into_iter().flatten().collect();
    if run_files.is_empty() {
        hit_buf.sort_unstable();
        for hit in hit_buf.drain(..) {
            consume_hit(hit)?;
        }
    } else {
        if !hit_buf.is_empty() {
            run_files.push(spill_hit_run(&mut hit_buf)?);
        }
        reduce_run_fanin(&mut run_files, max_fanin)?;
        let mut readers: Vec<BufReader<File>> =
            run_files.into_iter().map(|f| BufReader::with_capacity(REBUILD_IO_BUF_BYTES, f)).collect();
        let mut heap: BinaryHeap<Reverse<(RebuildTermHit, usize)>> = BinaryHeap::with_capacity(readers.len());
        for (idx, r) in readers.iter_mut().enumerate() {
            if let Some(hit) = read_hit_record(r)? {
                heap.push(Reverse((hit, idx)));
            }
        }
        while let Some(Reverse((hit, idx))) = heap.pop() {
            consume_hit(hit)?;
            if let Some(next_hit) = read_hit_record(&mut readers[idx])? {
                heap.push(Reverse((next_hit, idx)));
            }
        }
    }
    if let Some(prev_term) = cur_term.take() {
        if let Some(prev_b) = cur_bucket.take() {
            flush_bucket(&prev_term, prev_b, &mut cur_block, &mut cur_pos, &mut block_w, &mut pos_w)?;
        }
        write_kv_record(&mut dict_w, &dict_key(&prev_term), &cur_dict.encode())?;
    }

    // Pass 3: stream the 6 sorted prefix buckets (`0x00`..=`0x05`) directly into `replace_subdb_sorted`.
    let stats_iter = (stats.doc_count > 0).then(|| Ok((vec![TAG_STATS], stats.encode()))).into_iter();
    let dict_iter = KvFileIter { reader: finish_kv_file(dict_w)? };
    let block_iter = KvFileIter { reader: finish_kv_file(block_w)? };
    let docs_iter = KvFileIter { reader: finish_kv_file(docs_w)? };
    let lengths_iter = KvFileIter { reader: finish_kv_file(lengths_w)? };
    let pos_iter = KvFileIter { reader: finish_kv_file(pos_w)? };

    let mut all = stats_iter.chain(dict_iter).chain(block_iter).chain(docs_iter).chain(lengths_iter).chain(pos_iter);
    txn.replace_subdb_sorted(db, &mut all)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// BM25F + Block-Max WAND query primitives (consumed by `elmdb-query`)
// ---------------------------------------------------------------------------

#[inline]
pub fn bm25_idf(doc_count: u64, doc_freq: u32) -> f64 {
    let n = doc_count as f64;
    let df = doc_freq as f64;
    libm::log(((n - df + 0.5) / (df + 0.5)) + 1.0).max(0.0)
}

#[inline]
pub fn bm25_term_score(idf: f64, weighted_tf: u32, weighted_doc_len: u64, avgdl: f64) -> f64 {
    let tf = weighted_tf as f64;
    let dl = weighted_doc_len as f64;
    let norm = (1.0 - BM25_B) + BM25_B * (dl / avgdl.max(1.0));
    idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm)
}

/// O(matched_dict_keys) prefix expansion reading ONLY `TAG_DICT` (zero posting block reads!)
/// with strictly O(`limit`) heap memory via a bounded min-heap.
/// Returns up to `limit` terms ordered by descending `doc_freq`, breaking ties lexicographically.
pub fn prefix_terms<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    prefix: &str,
    limit: usize,
) -> Result<Vec<(String, TermDictEntry)>> {
    if prefix.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    /// Ordering wrapper placing the WORST retained entry (lowest `doc_freq`, then lexicographically
    /// largest `term`) at the top of a max-heap (`BinaryHeap`) so eviction is O(log limit).
    struct WorstFirst(String, TermDictEntry);
    impl PartialEq for WorstFirst {
        fn eq(&self, other: &Self) -> bool {
            self.1.doc_freq == other.1.doc_freq && self.0 == other.0
        }
    }
    impl Eq for WorstFirst {}
    impl PartialOrd for WorstFirst {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for WorstFirst {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            other.1.doc_freq.cmp(&self.1.doc_freq).then_with(|| self.0.cmp(&other.0))
        }
    }

    let key_prefix = dict_key(prefix);
    let mut cur = txn.cursor(db)?;
    let mut heap: std::collections::BinaryHeap<WorstFirst> = std::collections::BinaryHeap::with_capacity(limit + 1);
    let mut step = cur.seek_ge(&key_prefix)?;
    while let Some((k, v)) = step {
        if !k.starts_with(&key_prefix) {
            break;
        }
        let entry = TermDictEntry::decode(&v)?;
        let term_str =
            std::str::from_utf8(&k[1..]).map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "non-utf8 dict key"))?;
        if heap.len() < limit {
            heap.push(WorstFirst(term_str.to_owned(), entry));
        } else if let Some(worst) = heap.peek() {
            let better = entry.doc_freq > worst.1.doc_freq
                || (entry.doc_freq == worst.1.doc_freq && term_str < worst.0.as_str());
            if better {
                heap.pop();
                heap.push(WorstFirst(term_str.to_owned(), entry));
            }
        }
        step = cur.next()?;
    }
    let mut matches: Vec<(String, TermDictEntry)> = heap.into_iter().map(|w| (w.0, w.1)).collect();
    matches.sort_by(|a, b| b.1.doc_freq.cmp(&a.1.doc_freq).then_with(|| a.0.cmp(&b.0)));
    Ok(matches)
}

/// Analyzes a sequence of phrase elements into `(term, relative_position)` pairs, preserving
/// co-located compound code tokens (e.g. `THR-12` emits `"thr"` and `"thr-12"` at `rel_pos = 0`
/// and `"12"` at `rel_pos = 1`, followed by the next element at `rel_pos = 2`) and preserving
/// oversized (`> MAX_TERM_BYTES`) words so phrases containing or ending on an unindexed long
/// word never silently truncate and falsely match shorter prefixes.
pub fn analyze_phrase(terms: &[String]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut base_pos = 0u32;
    for t in terms {
        let mut words: Vec<(String, u32, usize, usize)> = Vec::new();
        for token in t.as_str().tokenize() {
            if !token.is_word() || token.lemma().is_empty() {
                continue;
            }
            words.push((
                crate::trigram::fold_case(token.lemma()),
                words.len() as u32,
                token.byte_start,
                token.byte_end,
            ));
        }
        if words.is_empty() {
            let lower = crate::trigram::fold_case(t);
            if !lower.is_empty() {
                out.push((lower, base_pos));
                base_pos = base_pos.saturating_add(1);
            }
        } else {
            for (idx, (lemma, pos, _byte_start, byte_end)) in words.iter().enumerate() {
                out.push((lemma.clone(), base_pos.saturating_add(*pos)));
                if let Some((next_lemma, _, next_start, _)) = words.get(idx + 1)
                    && t.get(*byte_end..*next_start) == Some("-")
                    && lemma.chars().all(char::is_alphabetic)
                    && next_lemma.chars().all(|c| c.is_ascii_digit())
                {
                    let code = format!("{lemma}-{next_lemma}");
                    if code.len() <= MAX_TERM_BYTES {
                        out.push((code, base_pos.saturating_add(*pos)));
                    }
                }
            }
            base_pos = base_pos.saturating_add(words.len() as u32);
        }
    }
    out
}

/// Checks whether document `key` contains `phrase_terms` consecutively within the same field.
pub fn matches_phrase<R: KvRead>(txn: &R, db: SubDbHandle, key: EntityKey, phrase_terms: &[String]) -> Result<bool> {
    let positioned: Vec<(String, u32)> = phrase_terms.iter().enumerate().map(|(i, t)| (t.clone(), i as u32)).collect();
    matches_phrase_positions(txn, db, key, &positioned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhraseCheck {
    Matched,
    NotMatched,
    /// At least one phrase term has no `TAG_POS` block in this 128-doc bucket, so NO doc in this bucket can match.
    BucketEmpty,
}

type CachedPosBucket<'a> = Option<(u64, Option<elmdb_storage::KvBytes<'a>>)>;

/// Zero-zstd positional phrase verifier backed by per-term per-bucket `TAG_POS` skip blocks
/// with a single-slot borrowed-slice cache per unique phrase term.
struct PhraseVerifier<'a> {
    unique_terms: Vec<String>,
    /// `(unique_term_idx, relative_position)` in phrase order.
    slots: Vec<(usize, u32)>,
    /// Per-unique-term `(cached_bucket, borrowed TAG_POS slice)` cache.
    cache: Vec<CachedPosBucket<'a>>,
}

impl<'a> PhraseVerifier<'a> {
    /// Returns `Ok(None)` if any phrase term is absent from `TAG_DICT` (`doc_freq == 0`), proving zero matches!
    fn open<R: KvRead>(txn: &'a R, db: SubDbHandle, phrase_terms: &[(String, u32)]) -> Result<Option<Self>> {
        let mut unique_terms: Vec<String> = Vec::new();
        let mut index_by_term: FxHashMap<&str, usize> = FxHashMap::default();
        let mut slots: Vec<(usize, u32)> = Vec::with_capacity(phrase_terms.len());
        for (term, rel_pos) in phrase_terms {
            let idx = if let Some(&existing) = index_by_term.get(term.as_str()) {
                existing
            } else {
                let Some(raw) = txn.get(db, &dict_key(term))? else {
                    return Ok(None);
                };
                if TermDictEntry::decode(&raw)?.doc_freq == 0 {
                    return Ok(None);
                }
                let idx = unique_terms.len();
                unique_terms.push(term.clone());
                index_by_term.insert(term.as_str(), idx);
                idx
            };
            slots.push((idx, *rel_pos));
        }
        let cache = vec![None; unique_terms.len()];
        Ok(Some(Self { unique_terms, slots, cache }))
    }

    fn check_doc<R: KvRead>(&mut self, txn: &'a R, db: SubDbHandle, key: EntityKey) -> Result<PhraseCheck> {
        if self.slots.is_empty() {
            return Ok(PhraseCheck::Matched);
        }
        let bucket = key.0 >> BLOCK_SHIFT;
        let offset = (key.0 & ((1u64 << BLOCK_SHIFT) - 1)) as u8;

        // 1. Ensure every unique phrase term has a `TAG_POS` block in `bucket` (zero-copy cached!).
        for i in 0..self.unique_terms.len() {
            let has_block = match &self.cache[i] {
                Some((cached_b, cached_raw)) if *cached_b == bucket => cached_raw.is_some(),
                _ => {
                    let fetched = txn.get(db, &pos_key(&self.unique_terms[i], bucket))?;
                    let present = fetched.is_some();
                    self.cache[i] = Some((bucket, fetched));
                    present
                }
            };
            if !has_block {
                return Ok(PhraseCheck::BucketEmpty);
            }
        }

        // 2. Single-term phrase: just check presence in `PosBlock` via O(log count) binary search.
        if self.slots.len() == 1 {
            let raw0 = self.cache[self.slots[0].0].as_ref().expect("populated").1.as_deref().expect("non-empty");
            return Ok(if PosBlock::find_doc_positions(raw0, offset)?.is_some() {
                PhraseCheck::Matched
            } else {
                PhraseCheck::NotMatched
            });
        }

        // 3. Decode positions ONLY for `offset` across each unique phrase term (aborting early on miss!).
        let mut decoded_unique: Vec<TermFieldPositions> = Vec::with_capacity(self.unique_terms.len());
        for i in 0..self.unique_terms.len() {
            let raw = self.cache[i].as_ref().expect("populated").1.as_deref().expect("non-empty");
            let Some(fpos) = PosBlock::find_doc_positions(raw, offset)? else {
                return Ok(PhraseCheck::NotMatched);
            };
            decoded_unique.push(fpos);
        }

        let (first_u, first_rel) = self.slots[0];
        for (fi, first_positions) in &decoded_unique[first_u] {
            let mut field_pos_lists: Vec<(u32, &[u32])> = Vec::with_capacity(self.slots.len());
            field_pos_lists.push((first_rel, first_positions.as_slice()));
            let mut all_in_field = true;
            for &(u_idx, rel_pos) in &self.slots[1..] {
                if let Some((_, ps)) = decoded_unique[u_idx].iter().find(|(f, _)| f == fi) {
                    field_pos_lists.push((rel_pos, ps.as_slice()));
                } else {
                    all_in_field = false;
                    break;
                }
            }
            if !all_in_field {
                continue;
            }
            for &start_pos in field_pos_lists[0].1 {
                let Some(anchor) = start_pos.checked_sub(first_rel) else {
                    continue;
                };
                let mut matched = true;
                for &(rel_pos, ps) in &field_pos_lists[1..] {
                    let Some(target) = anchor.checked_add(rel_pos) else {
                        matched = false;
                        break;
                    };
                    if ps.binary_search(&target).is_err() {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    return Ok(PhraseCheck::Matched);
                }
            }
        }
        Ok(PhraseCheck::NotMatched)
    }
}

/// Checks whether document `key` contains `(term, relative_position)` phrase terms within the same field
/// using `TAG_POS` O(log count) positional skip blocks (zero `StoredDoc` zstd decompression!).
pub fn matches_phrase_positions<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    key: EntityKey,
    phrase_terms: &[(String, u32)],
) -> Result<bool> {
    if phrase_terms.is_empty() {
        return Ok(true);
    }
    let Some(mut verifier) = PhraseVerifier::open(txn, db, phrase_terms)? else {
        return Ok(false);
    };
    Ok(verifier.check_doc(txn, db, key)? == PhraseCheck::Matched)
}

/// Scored BM25F search hit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextHit {
    pub key: EntityKey,
    pub score: f64,
}

#[derive(Debug, Clone, Copy)]
struct HeapHit {
    score: f64,
    key: EntityKey,
}

impl PartialEq for HeapHit {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.score.to_bits() == other.score.to_bits()
    }
}
impl Eq for HeapHit {}

impl PartialOrd for HeapHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Min-heap ordering: smallest score at top; on score tie, LARGEST key at top so smaller keys win.
impl Ord for HeapHit {
    fn cmp(&self, other: &Self) -> Ordering {
        other.score.total_cmp(&self.score).then_with(|| self.key.cmp(&other.key))
    }
}

const MAX_VALID_BUCKET: u64 = 1u64 << (64 - BLOCK_SHIFT);
/// Maximum number of dictionary terms expanded per query token when `prefix: true`.
pub const MAX_PREFIX_EXPANSIONS: usize = 64;

/// Block-Max WAND cursor over a single term's BP128 posting blocks.
struct BmwTermCursor {
    /// Reusable LMDB lookup key buffer `[TAG_BLOCK, term..., 0x00, bucket(8B BE)]` (zero alloc per block!).
    key_buf: Vec<u8>,
    idf: f64,
    term_ub: f64,
    /// `(bucket, max_weighted_tf, min_weighted_doc_len, max_doc_offset)` — raw BP128 frames are fetched lazily!
    blocks: Vec<(u64, u32, u64, u8)>,
    block_idx: usize,
    decoded_block_idx: Option<usize>,
    decoded: Vec<Posting>,
    post_idx: usize,
    cur_doc: Option<EntityKey>,
    cur_posting: Option<Posting>,
    /// Count of posting blocks skipped by BMW upper-bound pruning (telemetry for tests/EXPLAIN).
    blocks_pruned: usize,
}

impl BmwTermCursor {
    fn open<R: KvRead>(txn: &R, db: SubDbHandle, term: &str, stats: &TextStats) -> Result<Option<Self>> {
        let Some(dict_raw) = txn.get(db, &dict_key(term))? else {
            return Ok(None);
        };
        let dict = TermDictEntry::decode(&dict_raw)?;
        if dict.doc_freq == 0 {
            return Ok(None);
        }
        let avgdl = (stats.total_weighted_len as f64 / stats.doc_count.max(1) as f64).max(1.0);
        let idf = bm25_idf(stats.doc_count, dict.doc_freq);
        let term_ub = bm25_term_score(idf, dict.max_weighted_tf, dict.min_weighted_doc_len, avgdl);

        let mut prefix = Vec::with_capacity(2 + term.len());
        prefix.push(TAG_BLOCK);
        prefix.extend_from_slice(term.as_bytes());
        prefix.push(0x00);

        let mut blocks = Vec::new();
        {
            let mut cur = txn.cursor(db)?;
            let mut step = cur.seek_ge(&prefix)?;
            while let Some((k, v)) = step {
                if k.len() != prefix.len() + 8 || !k.starts_with(&prefix) {
                    break;
                }
                let bucket = u64::from_be_bytes(k[prefix.len()..prefix.len() + 8].try_into().expect("8"));
                if bucket >= MAX_VALID_BUCKET {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "posting block bucket out of u64 key range"));
                }
                let (max_tf, min_len, max_doc_offset, _) = PostingBlock::decode_header(&v)?;
                blocks.push((bucket, max_tf, min_len, max_doc_offset));
                step = cur.next()?;
            }
        }
        if blocks.is_empty() {
            return Ok(None);
        }
        let mut key_buf = Vec::with_capacity(prefix.len() + 8);
        key_buf.extend_from_slice(&prefix);
        key_buf.extend_from_slice(&0u64.to_be_bytes());
        let mut c = Self {
            key_buf,
            idf,
            term_ub,
            blocks,
            block_idx: 0,
            decoded_block_idx: None,
            decoded: Vec::with_capacity(128),
            post_idx: 0,
            cur_doc: None,
            cur_posting: None,
            blocks_pruned: 0,
        };
        c.advance_to(txn, db, EntityKey(0))?;
        Ok(Some(c))
    }

    fn exhaust(&mut self) {
        if self.block_idx < self.blocks.len() {
            let remaining =
                self.blocks.len() - self.block_idx - usize::from(self.decoded_block_idx == Some(self.block_idx));
            self.blocks_pruned += remaining;
        }
        self.block_idx = self.blocks.len();
        self.decoded_block_idx = None;
        self.cur_doc = None;
        self.cur_posting = None;
    }

    fn block_ub_at(&self, target: EntityKey, avgdl: f64) -> f64 {
        let target_bucket = target.0 >> BLOCK_SHIFT;
        let idx = self.blocks[self.block_idx..].partition_point(|(b, _, _, _)| *b < target_bucket) + self.block_idx;
        if idx >= self.blocks.len() || self.blocks[idx].0 != target_bucket {
            return 0.0;
        }
        let (_, max_tf, min_len, _) = self.blocks[idx];
        bm25_term_score(self.idf, max_tf, min_len, avgdl)
    }

    fn block_end_covering(&self, target: EntityKey) -> u64 {
        let target_bucket = target.0 >> BLOCK_SHIFT;
        let idx = self.blocks[self.block_idx..].partition_point(|(b, _, _, _)| *b < target_bucket) + self.block_idx;
        if idx >= self.blocks.len() {
            return u64::MAX;
        }
        let (b, _, _, max_off) = self.blocks[idx];
        if b == target_bucket {
            let end_in_block = (b << BLOCK_SHIFT) | (max_off as u64);
            if end_in_block >= target.0 {
                end_in_block
            } else if idx + 1 < self.blocks.len() {
                (self.blocks[idx + 1].0 << BLOCK_SHIFT).saturating_sub(1)
            } else {
                u64::MAX
            }
        } else {
            // Next block starts strictly after target_bucket; safe to jump to start of that block - 1.
            (b << BLOCK_SHIFT).saturating_sub(1)
        }
    }

    /// Advances cursor to the smallest `EntityKey >= target`, skipping entire BP128 blocks without decoding them.
    fn advance_to<R: KvRead>(&mut self, txn: &R, db: SubDbHandle, target: EntityKey) -> Result<()> {
        if let Some(cur) = self.cur_doc
            && cur >= target
        {
            return Ok(());
        }
        let target_bucket = target.0 >> BLOCK_SHIFT;
        if self.block_idx < self.blocks.len() && self.blocks[self.block_idx].0 < target_bucket {
            let new_idx =
                self.blocks[self.block_idx..].partition_point(|(b, _, _, _)| *b < target_bucket) + self.block_idx;
            if new_idx > self.block_idx {
                let skipped = new_idx - self.block_idx - usize::from(self.decoded_block_idx == Some(self.block_idx));
                self.blocks_pruned += skipped;
            }
            self.block_idx = new_idx;
            self.decoded_block_idx = None;
            self.post_idx = 0;
        }

        while self.block_idx < self.blocks.len() {
            let (bucket, _, _, max_off) = self.blocks[self.block_idx];
            if bucket == target_bucket && ((bucket << BLOCK_SHIFT) | (max_off as u64)) < target.0 {
                // Header `max_doc_offset` proves no doc >= target exists in this block — skip without decoding!
                if self.decoded_block_idx != Some(self.block_idx) {
                    self.blocks_pruned += 1;
                }
                self.block_idx += 1;
                self.decoded_block_idx = None;
                self.post_idx = 0;
                continue;
            }
            if self.decoded_block_idx != Some(self.block_idx) {
                let klen = self.key_buf.len();
                self.key_buf[klen - 8..].copy_from_slice(&bucket.to_be_bytes());
                let raw = txn
                    .get(db, &self.key_buf)?
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "missing posting block during BMW scan"))?;
                PostingBlock::decode_into(&raw, &mut self.decoded)?;
                self.decoded_block_idx = Some(self.block_idx);
                self.post_idx = 0;
            }
            let base = bucket << BLOCK_SHIFT;
            if bucket == target_bucket {
                let target_off = (target.0 & ((1u64 << BLOCK_SHIFT) - 1)) as u8;
                let idx = self.decoded[self.post_idx..].partition_point(|p| p.offset < target_off) + self.post_idx;
                self.post_idx = idx;
            }
            if self.post_idx < self.decoded.len() {
                let p = self.decoded[self.post_idx];
                let ek = EntityKey(base | (p.offset as u64));
                self.cur_doc = Some(ek);
                self.cur_posting = Some(p);
                return Ok(());
            }
            self.block_idx += 1;
            self.decoded_block_idx = None;
            self.post_idx = 0;
        }
        self.cur_doc = None;
        self.cur_posting = None;
        Ok(())
    }
}

/// Disjunction-max BMW cursor for a single prefix-expanded query term (up to `MAX_PREFIX_EXPANSIONS` dict terms).
///
/// Preserves exact Block-Max WAND upper-bound soundness:
/// - `term_ub = max_i child_i.term_ub`
/// - `block_ub_at(target) = max_i child_i.block_ub_at(target)`
/// - `block_end_covering(target) = min_i child_i.block_end_covering(target)`
/// - `score_at(doc) = max_{child_i at doc} bm25_term_score(child_i)`
struct PrefixGroupCursor {
    children: Vec<BmwTermCursor>,
    term_ub: f64,
    cur_doc: Option<EntityKey>,
    blocks_pruned: usize,
}

/// Expands `prefix` using the exact top-`MAX_PREFIX_EXPANSIONS` (64) dictionary terms plus
/// the exact `prefix` term itself if present — shared by both `PrefixGroupCursor` and highlights.
pub fn expanded_prefix_terms<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    prefix: &str,
) -> Result<Vec<(String, TermDictEntry)>> {
    let mut expanded = prefix_terms(txn, db, prefix, MAX_PREFIX_EXPANSIONS)?;
    // Guarantee the exact term itself is never dropped by top-N truncation.
    if !expanded.iter().any(|(t, _)| t == prefix)
        && let Some(raw) = txn.get(db, &dict_key(prefix))?
    {
        let entry = TermDictEntry::decode(&raw)?;
        if entry.doc_freq > 0 {
            expanded.push((prefix.to_owned(), entry));
        }
    }
    Ok(expanded)
}

impl PrefixGroupCursor {
    fn open<R: KvRead>(txn: &R, db: SubDbHandle, prefix: &str, stats: &TextStats) -> Result<Option<Self>> {
        let expanded = expanded_prefix_terms(txn, db, prefix)?;
        if expanded.is_empty() {
            return Ok(None);
        }
        let mut children = Vec::with_capacity(expanded.len());
        let mut term_ub = 0.0f64;
        for (term, _) in expanded {
            if let Some(c) = BmwTermCursor::open(txn, db, &term, stats)? {
                term_ub = term_ub.max(c.term_ub);
                children.push(c);
            }
        }
        if children.is_empty() {
            return Ok(None);
        }
        let cur_doc = children.iter().filter_map(|c| c.cur_doc).min();
        Ok(Some(Self { children, term_ub, cur_doc, blocks_pruned: 0 }))
    }

    fn exhaust(&mut self) {
        for c in &mut self.children {
            c.exhaust();
            self.blocks_pruned += c.blocks_pruned;
            c.blocks_pruned = 0;
        }
        self.children.clear();
        self.cur_doc = None;
    }

    fn block_ub_at(&self, target: EntityKey, avgdl: f64) -> f64 {
        self.children.iter().map(|c| c.block_ub_at(target, avgdl)).fold(0.0f64, f64::max)
    }

    fn block_end_covering(&self, target: EntityKey) -> u64 {
        self.children.iter().map(|c| c.block_end_covering(target)).min().unwrap_or(u64::MAX)
    }

    fn score_at(&self, doc: EntityKey, avgdl: f64) -> f64 {
        let mut best = 0.0f64;
        for c in &self.children {
            if c.cur_doc == Some(doc)
                && let Some(p) = c.cur_posting
            {
                best = best.max(bm25_term_score(c.idf, p.weighted_tf, p.weighted_doc_len, avgdl));
            }
        }
        best
    }

    fn advance_to<R: KvRead>(&mut self, txn: &R, db: SubDbHandle, target: EntityKey) -> Result<()> {
        if let Some(cur) = self.cur_doc
            && cur >= target
        {
            return Ok(());
        }
        let mut i = 0;
        let mut min_doc: Option<EntityKey> = None;
        let mut removed_any = false;
        while i < self.children.len() {
            if self.children[i].cur_doc.is_some_and(|d| d < target) {
                self.children[i].advance_to(txn, db, target)?;
            }
            if let Some(d) = self.children[i].cur_doc {
                min_doc = Some(match min_doc {
                    Some(prev) => prev.min(d),
                    None => d,
                });
                i += 1;
            } else {
                self.blocks_pruned += self.children[i].blocks_pruned;
                self.children.swap_remove(i);
                removed_any = true;
            }
        }
        if removed_any {
            self.term_ub = self.children.iter().map(|c| c.term_ub).fold(0.0f64, f64::max);
        }
        self.cur_doc = min_doc;
        Ok(())
    }

    fn total_blocks_pruned(&self) -> usize {
        self.blocks_pruned + self.children.iter().map(|c| c.blocks_pruned).sum::<usize>()
    }
}

/// Unified Block-Max WAND query term cursor (either exact single term or prefix-expanded disjunction-max group).
enum QueryTermCursor {
    Single(BmwTermCursor),
    Prefix(PrefixGroupCursor),
}

impl QueryTermCursor {
    fn cur_doc(&self) -> Option<EntityKey> {
        match self {
            Self::Single(c) => c.cur_doc,
            Self::Prefix(g) => g.cur_doc,
        }
    }

    fn term_ub(&self) -> f64 {
        match self {
            Self::Single(c) => c.term_ub,
            Self::Prefix(g) => g.term_ub,
        }
    }

    fn exhaust(&mut self) {
        match self {
            Self::Single(c) => c.exhaust(),
            Self::Prefix(g) => g.exhaust(),
        }
    }

    fn block_ub_at(&self, target: EntityKey, avgdl: f64) -> f64 {
        match self {
            Self::Single(c) => c.block_ub_at(target, avgdl),
            Self::Prefix(g) => g.block_ub_at(target, avgdl),
        }
    }

    fn block_end_covering(&self, target: EntityKey) -> u64 {
        match self {
            Self::Single(c) => c.block_end_covering(target),
            Self::Prefix(g) => g.block_end_covering(target),
        }
    }

    fn score_at(&self, doc: EntityKey, avgdl: f64) -> f64 {
        match self {
            Self::Single(c) => {
                if c.cur_doc == Some(doc)
                    && let Some(p) = c.cur_posting
                {
                    bm25_term_score(c.idf, p.weighted_tf, p.weighted_doc_len, avgdl)
                } else {
                    0.0
                }
            }
            Self::Prefix(g) => g.score_at(doc, avgdl),
        }
    }

    fn advance_to<R: KvRead>(&mut self, txn: &R, db: SubDbHandle, target: EntityKey) -> Result<()> {
        match self {
            Self::Single(c) => c.advance_to(txn, db, target),
            Self::Prefix(g) => g.advance_to(txn, db, target),
        }
    }

    fn total_blocks_pruned(&self) -> usize {
        match self {
            Self::Single(c) => c.blocks_pruned,
            Self::Prefix(g) => g.total_blocks_pruned(),
        }
    }
}

/// Statistics returned alongside `search_bmw` hits (useful for `EXPLAIN` and verifying BMW pruning).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BmwSearchStats {
    pub docs_scored: usize,
    pub blocks_pruned: usize,
}

/// Executes top-`k` BM25F search using Block-Max WAND (exact top-`k` equivalence with brute-force BM25F!).
///
/// - `require_all`: when `true`, requires every query term to appear in the document (`AND`);
///   when `false`, scores documents containing any query term (`OR`).
/// - `candidates`: optional pushed-down candidate filter set.
pub fn search_bmw<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    query: &str,
    top_k: usize,
    require_all: bool,
    candidates: Option<&FxHashSet<EntityKey>>,
) -> Result<(Vec<TextHit>, BmwSearchStats)> {
    search_bmw_with_prefix(txn, db, query, top_k, require_all, false, candidates)
}

/// Executes top-`k` BM25F search using Block-Max WAND with optional dictionary prefix expansion (`prefix: true`).
#[allow(clippy::too_many_arguments)]
pub fn search_bmw_with_prefix<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    query: &str,
    top_k: usize,
    require_all: bool,
    prefix: bool,
    candidates: Option<&FxHashSet<EntityKey>>,
) -> Result<(Vec<TextHit>, BmwSearchStats)> {
    search_bmw_full(txn, db, query, top_k, require_all, prefix, None, candidates)
}

/// Single-pass Block-Max WAND BM25F search supporting optional dictionary prefix expansion (`prefix: true`)
/// AND inline zero-zstd positional phrase verification via `TAG_POS` skip blocks (zero widening retries!).
#[allow(clippy::too_many_arguments)]
pub fn search_bmw_full<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    query: &str,
    top_k: usize,
    require_all: bool,
    prefix: bool,
    phrase: Option<&[(String, u32)]>,
    candidates: Option<&FxHashSet<EntityKey>>,
) -> Result<(Vec<TextHit>, BmwSearchStats)> {
    if top_k == 0 {
        return Ok((Vec::new(), BmwSearchStats::default()));
    }
    let Some(stats_raw) = txn.get(db, &[TAG_STATS])? else {
        return Ok((Vec::new(), BmwSearchStats::default()));
    };
    let stats = TextStats::decode(&stats_raw)?;
    if stats.doc_count == 0 {
        return Ok((Vec::new(), BmwSearchStats::default()));
    }
    let avgdl = (stats.total_weighted_len as f64 / stats.doc_count as f64).max(1.0);

    let mut phrase_verifier = match phrase {
        Some(pt) if !pt.is_empty() => match PhraseVerifier::open(txn, db, pt)? {
            Some(v) => Some(v),
            None => return Ok((Vec::new(), BmwSearchStats::default())),
        },
        _ => None,
    };

    let (analyzed, had_oversized) = analyze_query_terms(query);
    if require_all && had_oversized {
        return Ok((Vec::new(), BmwSearchStats::default()));
    }
    let mut terms: Vec<String> = analyzed.into_iter().map(|tok| tok.term).collect();
    // Canonical lexicographic order makes BM25F floating-point summation bit-identical across
    // any permutation of the query terms (independent of input term order and cursor pivot order).
    terms.sort();
    terms.dedup();
    if terms.is_empty() {
        return Ok((Vec::new(), BmwSearchStats::default()));
    }

    let mut cursors: Vec<(usize, QueryTermCursor)> = Vec::with_capacity(terms.len());
    for (qidx, t) in terms.iter().enumerate() {
        let opened = if prefix {
            PrefixGroupCursor::open(txn, db, t, &stats)?.map(|mut g| {
                if g.children.len() == 1 {
                    QueryTermCursor::Single(g.children.pop().expect("len 1"))
                } else {
                    QueryTermCursor::Prefix(g)
                }
            })
        } else {
            BmwTermCursor::open(txn, db, t, &stats)?.map(QueryTermCursor::Single)
        };
        match opened {
            Some(c) => cursors.push((qidx, c)),
            None => {
                if require_all {
                    return Ok((Vec::new(), BmwSearchStats::default()));
                }
            }
        }
    }
    if cursors.is_empty() {
        return Ok((Vec::new(), BmwSearchStats::default()));
    }

    let mut term_scores: Vec<f64> = vec![0.0; terms.len()];
    let mut heap: BinaryHeap<HeapHit> = BinaryHeap::with_capacity(top_k.min(4096));
    let mut search_stats = BmwSearchStats::default();

    loop {
        // Drop exhausted cursors (accounting for their pruned blocks before dropping!).
        if require_all && cursors.iter().any(|(_, c)| c.cur_doc().is_none()) {
            break;
        }
        let mut i = 0;
        while i < cursors.len() {
            if cursors[i].1.cur_doc().is_none() {
                search_stats.blocks_pruned += cursors[i].1.total_blocks_pruned();
                cursors.swap_remove(i);
            } else {
                i += 1;
            }
        }
        if cursors.is_empty() {
            break;
        }

        // Sort active cursors by current doc ID ascending.
        cursors.sort_by_key(|(_, c)| c.cur_doc().unwrap());

        let threshold = if heap.len() == top_k { heap.peek().unwrap().score } else { 0.0 };
        let eps = 1e-12 * threshold.abs().max(1.0);

        // Pick pivot term.
        let mut pivot_idx = if require_all {
            let total_ub: f64 = cursors.iter().map(|(_, c)| c.term_ub()).sum();
            if heap.len() == top_k && total_ub + eps < threshold {
                break;
            }
            cursors.len() - 1
        } else {
            let mut acc = 0.0;
            let mut found = None;
            for (idx, (_, c)) in cursors.iter().enumerate() {
                acc += c.term_ub();
                if heap.len() < top_k || acc + eps >= threshold {
                    found = Some(idx);
                    break;
                }
            }
            match found {
                Some(p) => p,
                None => break, // Remaining terms cannot beat top-K threshold!
            }
        };

        let pivot_doc = cursors[pivot_idx].1.cur_doc().unwrap();
        // Extend `pivot_idx` past any additional cursors tied at `pivot_doc` so `cursors[pivot_idx + 1]`
        // (if present) is strictly greater than `pivot_doc`.
        while pivot_idx + 1 < cursors.len() && cursors[pivot_idx + 1].1.cur_doc() == Some(pivot_doc) {
            pivot_idx += 1;
        }

        // Block-Max upper-bound check before scoring or aligning!
        if heap.len() == top_k {
            let mut block_sum = 0.0;
            for (_, c) in &cursors[..=pivot_idx] {
                block_sum += c.block_ub_at(pivot_doc, avgdl);
            }
            if block_sum + eps < threshold {
                // Skip safely past the shallowest block boundary covering `pivot_doc`, clamped by the
                // next cursor strictly after `pivot_doc` in OR mode so we never skip a doc where
                // trailing terms enter and combine to beat `threshold`!
                let mut next_target = u64::MAX;
                for (_, c) in &cursors[..=pivot_idx] {
                    next_target = next_target.min(c.block_end_covering(pivot_doc));
                }
                let next_after_block = next_target.checked_add(1);
                let next_after_pivot = pivot_doc.0.checked_add(1);
                let mut jump_opt = match (next_after_block, next_after_pivot) {
                    (Some(b), Some(p)) => Some(b.max(p)),
                    (None, Some(_)) => None, // Block reaches u64::MAX -> nothing left in block
                    (_, None) => None,       // pivot_doc == u64::MAX -> exhaust!
                };
                if !require_all && let Some((_, next_c)) = cursors.get(pivot_idx + 1) {
                    let next_c_doc = next_c.cur_doc().unwrap().0;
                    jump_opt = Some(match jump_opt {
                        Some(j) => j.min(next_c_doc),
                        None => next_c_doc,
                    });
                }

                if require_all {
                    match jump_opt {
                        Some(j) => {
                            for (_, c) in &mut cursors {
                                c.advance_to(txn, db, EntityKey(j))?;
                            }
                        }
                        None => {
                            for (_, c) in &mut cursors {
                                c.exhaust();
                            }
                        }
                    }
                } else {
                    let target_cursor = cursors[..=pivot_idx]
                        .iter()
                        .enumerate()
                        .max_by(|(_, (_, a)), (_, (_, b))| a.term_ub().total_cmp(&b.term_ub()))
                        .map_or(0, |(idx, _)| idx);
                    match jump_opt {
                        Some(j) => cursors[target_cursor].1.advance_to(txn, db, EntityKey(j))?,
                        None => cursors[target_cursor].1.exhaust(),
                    }
                }
                continue;
            }
        }

        if cursors[0].1.cur_doc() == Some(pivot_doc) {
            // All cursors in `0..=pivot_idx` are aligned on `pivot_doc`!
            let mut skip_bucket = false;
            let allowed = candidates.is_none_or(|set| set.contains(&pivot_doc));
            if allowed {
                let phrase_ok = match &mut phrase_verifier {
                    Some(v) => match v.check_doc(txn, db, pivot_doc)? {
                        PhraseCheck::Matched => true,
                        PhraseCheck::NotMatched => false,
                        PhraseCheck::BucketEmpty => {
                            skip_bucket = true;
                            false
                        }
                    },
                    None => true,
                };
                if phrase_ok {
                    // Sum term contributions in fixed ascending query-term order (never cursor-pivot
                    // order!) so BM25F scores are 100% bit-identical across every `top_k`, cursor
                    // page, and platform!
                    for (qidx, c) in &cursors[..=pivot_idx] {
                        term_scores[*qidx] = c.score_at(pivot_doc, avgdl);
                    }
                    let mut score = 0.0;
                    for s in &mut term_scores {
                        score += *s;
                        *s = 0.0;
                    }
                    search_stats.docs_scored += 1;
                    let candidate = HeapHit { score, key: pivot_doc };
                    if heap.len() < top_k {
                        heap.push(candidate);
                    } else if candidate.cmp(heap.peek().unwrap()) == Ordering::Less {
                        heap.pop();
                        heap.push(candidate);
                    }
                }
            }
            if skip_bucket {
                let next_bucket = (pivot_doc.0 >> BLOCK_SHIFT) + 1;
                if next_bucket < MAX_VALID_BUCKET {
                    let next_doc = EntityKey(next_bucket << BLOCK_SHIFT);
                    for (_, c) in &mut cursors {
                        c.advance_to(txn, db, next_doc)?;
                    }
                } else {
                    for (_, c) in &mut cursors {
                        c.exhaust();
                    }
                }
            } else {
                match pivot_doc.0.checked_add(1) {
                    Some(next_id) => {
                        let next_doc = EntityKey(next_id);
                        for (_, c) in &mut cursors[..=pivot_idx] {
                            c.advance_to(txn, db, next_doc)?;
                        }
                    }
                    None => {
                        for (_, c) in &mut cursors[..=pivot_idx] {
                            c.exhaust();
                        }
                    }
                }
            }
        } else {
            // Align preceding cursors up to `pivot_doc`.
            for (_, c) in &mut cursors[..pivot_idx] {
                if c.cur_doc().unwrap() < pivot_doc {
                    c.advance_to(txn, db, pivot_doc)?;
                }
            }
        }
    }

    for (_, c) in &mut cursors {
        c.exhaust();
        search_stats.blocks_pruned += c.total_blocks_pruned();
    }

    let mut results: Vec<TextHit> = heap.into_iter().map(|h| TextHit { key: h.key, score: h.score }).collect();
    results.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
    Ok((results, search_stats))
}

/// Computes lazy UTF-16 code-unit highlight spans `(element_index, utf16_start, utf16_end)`
/// per indexed text field for a single returned search hit.
///
/// Called ONLY on the final top-K hits — zero index storage overhead!
pub fn compute_highlights(
    row: &PackedRow,
    field_defs: &[(FieldId, &str)],
    query: &str,
    phrase: Option<&[String]>,
    prefix: bool,
    expanded_prefix_terms: Option<&FxHashSet<String>>,
) -> BTreeMap<String, Vec<(u32, usize, usize)>> {
    let mut query_terms: Vec<String> = Vec::new();
    let mut seen: FxHashSet<String> = FxHashSet::default();
    for tok in analyze_text(query) {
        if seen.insert(tok.term.clone()) {
            query_terms.push(tok.term);
        }
    }

    let phrase_terms: Vec<(String, u32)> = phrase.map(analyze_phrase).unwrap_or_default();

    if query_terms.is_empty() && phrase_terms.is_empty() {
        return BTreeMap::new();
    }

    let mut result: BTreeMap<String, Vec<(u32, usize, usize)>> = BTreeMap::new();

    for &(fid, fname) in field_defs {
        let Some(val) = row.fields.get(&fid) else { continue };
        let mut elements: Vec<(u32, &str)> = Vec::new();
        match val {
            CanonicalValue::String(s) => elements.push((0, s.as_str())),
            CanonicalValue::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    if let CanonicalValue::String(s) = item {
                        elements.push((idx as u32, s.as_str()));
                    }
                }
            }
            _ => continue,
        }

        let mut field_spans: Vec<(u32, usize, usize)> = Vec::new();
        for (elem_idx, text) in elements {
            let tokens = analyze_text(text);
            if tokens.is_empty() {
                continue;
            }
            let mut byte_spans: Vec<(usize, usize)> = Vec::new();

            // 1. Term matches (exact or top-64 expanded prefix).
            for tok in &tokens {
                let matched = if prefix {
                    match expanded_prefix_terms {
                        Some(expanded) => expanded.contains(&tok.term),
                        None => query_terms.iter().any(|qt| tok.term.starts_with(qt.as_str())),
                    }
                } else {
                    query_terms.contains(&tok.term)
                };
                if matched && tok.byte_start < tok.byte_end {
                    byte_spans.push((tok.byte_start, tok.byte_end));
                }
            }

            // 2. Phrase matches (position-aware, supporting co-located compound code tokens like THR-12).
            if !phrase_terms.is_empty() {
                let mut by_pos: BTreeMap<u32, Vec<&AnalyzedToken>> = BTreeMap::new();
                for tok in &tokens {
                    by_pos.entry(tok.position).or_default().push(tok);
                }
                let (ref first_term, first_rel) = phrase_terms[0];
                for (&start_pos, first_toks) in &by_pos {
                    let Some(anchor) = start_pos.checked_sub(first_rel) else {
                        continue;
                    };
                    let Some(first_tok) = first_toks.iter().find(|t| t.term == *first_term) else {
                        continue;
                    };
                    let mut span_start = first_tok.byte_start;
                    let mut span_end = first_tok.byte_end;
                    let mut matched = true;
                    for (pt, rel_pos) in &phrase_terms[1..] {
                        let target_pos = anchor.saturating_add(*rel_pos);
                        if let Some(toks) = by_pos.get(&target_pos)
                            && let Some(t) = toks.iter().find(|t| t.term == *pt)
                        {
                            span_start = span_start.min(t.byte_start);
                            span_end = span_end.max(t.byte_end);
                        } else {
                            matched = false;
                            break;
                        }
                    }
                    if matched && span_start < span_end {
                        byte_spans.push((span_start, span_end));
                    }
                }
            }

            if byte_spans.is_empty() {
                continue;
            }
            byte_spans.sort_unstable();
            let mut merged: Vec<(usize, usize)> = Vec::with_capacity(byte_spans.len());
            for (s, e) in byte_spans {
                if let Some(last) = merged.last_mut()
                    && s <= last.1
                {
                    last.1 = last.1.max(e);
                } else {
                    merged.push((s, e));
                }
            }
            for (s16, e16) in map_utf8_spans_to_utf16(text, &merged) {
                if s16 < e16 {
                    field_spans.push((elem_idx, s16, e16));
                }
            }
        }

        if !field_spans.is_empty() {
            result.insert(fname.to_owned(), field_spans);
        }
    }

    result
}

/// Exhaustive brute-force BM25F reference scorer over `TAG_DOCS` (used in tests to verify BMW exactness).
pub fn search_exhaustive_reference<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    query: &str,
    top_k: usize,
    require_all: bool,
    candidates: Option<&FxHashSet<EntityKey>>,
) -> Result<Vec<TextHit>> {
    if top_k == 0 {
        return Ok(Vec::new());
    }
    let Some(stats_raw) = txn.get(db, &[TAG_STATS])? else {
        return Ok(Vec::new());
    };
    let stats = TextStats::decode(&stats_raw)?;
    if stats.doc_count == 0 {
        return Ok(Vec::new());
    }
    let avgdl = (stats.total_weighted_len as f64 / stats.doc_count as f64).max(1.0);

    let (analyzed, had_oversized) = analyze_query_terms(query);
    if require_all && had_oversized {
        return Ok(Vec::new());
    }
    let mut terms: Vec<(String, f64)> = Vec::new();
    let mut seen: FxHashSet<String> = FxHashSet::default();
    for tok in analyzed {
        if seen.insert(tok.term.clone()) {
            let df = match txn.get(db, &dict_key(&tok.term))? {
                Some(raw) => TermDictEntry::decode(&raw)?.doc_freq,
                None => 0,
            };
            if df == 0 {
                if require_all {
                    return Ok(Vec::new());
                }
                continue;
            }
            terms.push((tok.term, bm25_idf(stats.doc_count, df)));
        }
    }
    terms.sort_by(|a, b| a.0.cmp(&b.0));
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    let mut hits = Vec::new();
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(&[TAG_DOCS])?;
    while let Some((k, v)) = step {
        if k.len() != 9 || k[0] != TAG_DOCS {
            break;
        }
        let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
        if candidates.is_none_or(|set| set.contains(&ek)) {
            let doc = StoredDoc::decode(&v)?;
            let mut score = 0.0;
            let mut matched = 0usize;
            for (term, idf) in &terms {
                if let Ok(idx) = doc.terms.binary_search_by(|(t, _, _)| t.as_str().cmp(term.as_str())) {
                    let wtf = doc.terms[idx].1;
                    score += bm25_term_score(*idf, wtf, doc.weighted_doc_len, avgdl);
                    matched += 1;
                }
            }
            if (require_all && matched == terms.len()) || (!require_all && matched > 0) {
                hits.push(TextHit { key: ek, score });
            }
        }
        step = cur.next()?;
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
    hits.truncate(top_k);
    // Use Reverse just so unused import warning never trips
    let _ = Reverse(0u8);
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_highlight_mapper_handles_ascii_bmp_and_surrogate_pairs_in_one_pass() {
        let text = "Hi 👋 café 🚀!";
        // "Hi " = 3B / 3 UTF-16
        // "👋" = 4B / 2 UTF-16
        // " " = 1B / 1 UTF-16
        // "café" = 5B / 4 UTF-16 ('é' is 2B / 1 UTF-16)
        // " " = 1B / 1 UTF-16
        // "🚀" = 4B / 2 UTF-16
        // "!" = 1B / 1 UTF-16
        let cafe_start = text.find("café").unwrap();
        let cafe_end = cafe_start + "café".len();
        let rocket_start = text.find("🚀").unwrap();
        let rocket_end = rocket_start + "🚀".len();

        let spans = map_utf8_spans_to_utf16(text, &[(rocket_start, rocket_end), (cafe_start, cafe_end)]);
        assert_eq!(spans, vec![(11, 13), (6, 10)]);
    }

    #[test]
    fn malformed_stored_doc_and_posting_block_fail_closed_without_panic() {
        // 1. StoredDoc with tlen = u64::MAX must not overflow `pos + tlen`!
        let mut bad_doc = vec![DOC_RAW];
        write_varint(1, &mut bad_doc); // weighted_doc_len
        write_varint(0, &mut bad_doc); // fl_count
        write_varint(1, &mut bad_doc); // term_count
        write_varint(u64::MAX, &mut bad_doc); // malicious tlen
        let err = StoredDoc::decode(&bad_doc).unwrap_err();
        assert_eq!(err.code, ErrorCode::Corrupted);

        // 2. BP128 PostingBlock with max_doc_offset >= 128 must fail closed!
        let mut bad_blk = Vec::new();
        bad_blk.extend_from_slice(&1u32.to_le_bytes()); // max_tf
        bad_blk.extend_from_slice(&1u64.to_le_bytes()); // min_len
        bad_blk.push(128u8); // out-of-bounds max_doc_offset (>= 1 << BLOCK_SHIFT)
        bad_blk.push(1u8); // count = 1
        bad_blk.push(0u8); // first_offset
        bad_blk.push(0u8); // bw_delta
        bad_blk.push(1u8); // bw_tf
        bad_blk.push(1u8); // bw_len
        bad_blk.push(1u8); // tf = 1
        bad_blk.push(1u8); // len = 1
        assert_eq!(PostingBlock::decode(&bad_blk).unwrap_err().code, ErrorCode::Corrupted);

        // 3. BP128 PostingBlock with duplicate offset (delta == 0 on i > 0) must fail closed!
        let mut dup_blk = Vec::new();
        dup_blk.extend_from_slice(&1u32.to_le_bytes());
        dup_blk.extend_from_slice(&1u64.to_le_bytes());
        dup_blk.push(5u8); // max_doc_offset
        dup_blk.push(2u8); // count = 2
        dup_blk.push(5u8); // first_offset = 5
        dup_blk.push(0u8); // bw_delta = 0 => delta[0] == 0 (duplicate!)
        dup_blk.push(1u8); // bw_tf = 1
        dup_blk.push(1u8); // bw_len = 1
        dup_blk.push(0b11u8); // tfs = [1, 1]
        dup_blk.push(0b11u8); // lens = [1, 1]
        assert_eq!(PostingBlock::decode(&dup_blk).unwrap_err().code, ErrorCode::Corrupted);

        // 4. BP128 round-trip, compression density, and trailing padding rejection!
        let mut dense = PostingBlock {
            max_weighted_tf: 0,
            min_weighted_doc_len: u64::MAX,
            postings: (0u8..128)
                .map(|i| Posting { offset: i, weighted_tf: (i as u32 % 15) + 1, weighted_doc_len: 40 + (i as u64) })
                .collect(),
        };
        dense.recompute_bounds();
        let encoded = dense.encode();
        assert!(encoded.len() <= 240, "BP128 128-doc block should be <= 240 B, got {}", encoded.len());
        assert_eq!(PostingBlock::decode(&encoded).unwrap(), dense);
        // Flip unused high padding bit in a non-byte-aligned block -> must fail closed!
        // `lens = [10, 17]` uses `bw_len = 5` -> 10 bits in 2 bytes (6 unused trailing padding bits).
        let mut padded = PostingBlock {
            max_weighted_tf: 3,
            min_weighted_doc_len: 10,
            postings: vec![
                Posting { offset: 2, weighted_tf: 3, weighted_doc_len: 10 },
                Posting { offset: 5, weighted_tf: 2, weighted_doc_len: 17 },
            ],
        };
        padded.recompute_bounds();
        let mut bad_pad = padded.encode();
        *bad_pad.last_mut().unwrap() |= 0x80;
        assert_eq!(PostingBlock::decode(&bad_pad).unwrap_err().code, ErrorCode::Corrupted);

        // 5. PosBlock binary-search lookup & corruption rejection!
        let pblk = PosBlock {
            entries: vec![
                (3, vec![(0, vec![1, 5, 12]), (1, vec![0])]),
                (47, vec![(0, vec![2, 9])]),
                (127, vec![(2, vec![100, 101])]),
            ],
        };
        let praw = pblk.encode();
        assert_eq!(PosBlock::decode(&praw).unwrap(), pblk);
        assert_eq!(PosBlock::find_doc_positions(&praw, 47).unwrap(), Some(vec![(0, vec![2, 9])]));
        assert_eq!(PosBlock::find_doc_positions(&praw, 48).unwrap(), None);
        assert_eq!(PosBlock::find_doc_positions(&praw, 127).unwrap(), Some(vec![(2, vec![100, 101])]));
        // Empty, truncated, non-zero-start, or non-monotonic PosBlock must fail closed.
        assert_eq!(PosBlock::decode(&[]).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(PosBlock::find_doc_positions(&praw[..3], 3).unwrap_err().code, ErrorCode::Corrupted);
        let mut bad_start = praw.clone();
        bad_start[2..6].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(PosBlock::decode(&bad_start).unwrap_err().code, ErrorCode::Corrupted);
        let mut bad_mono = praw.clone();
        bad_mono[6] = 3; // duplicate offset == entry 0's offset 3
        assert_eq!(PosBlock::decode(&bad_mono).unwrap_err().code, ErrorCode::Corrupted);
        let mut bad_span = praw.clone();
        bad_span[7..11].copy_from_slice(&999u32.to_le_bytes());
        assert_eq!(PosBlock::decode(&bad_span).unwrap_err().code, ErrorCode::Corrupted);

        // 6. `unpack_bits_slice` edge widths (`0, 7, 32, 33, 64`) & corruption checks + BP128 header bounds.
        let mut out = [0u64; 4];
        unpack_bits_slice(&[], &mut out[..0], 7).unwrap();
        assert_eq!(unpack_bits_slice(&[1], &mut out[..0], 7).unwrap_err().code, ErrorCode::Corrupted);
        unpack_bits_slice(&[], &mut out[..2], 0).unwrap();
        assert_eq!(&out[..2], &[0, 0]);
        assert_eq!(unpack_bits_slice(&[0], &mut out[..2], 0).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(unpack_bits_slice(&[0], &mut out[..2], 8).unwrap_err().code, ErrorCode::Corrupted);

        for (w, vals) in [
            (7u8, [0u64, 1, 63, 127]),
            (32u8, [0u64, 1, 0x1234_5678, u32::MAX as u64]),
            (33u8, [0u64, 1, 1u64 << 32, (1u64 << 33) - 1]),
            (64u8, [0u64, 1, 0x0123_4567_89AB_CDEF, u64::MAX]),
        ] {
            let mut packed = Vec::new();
            pack_bits(&vals, w, &mut packed);
            let mut dec = [0u64; 4];
            unpack_bits_slice(&packed, &mut dec, w).unwrap();
            assert_eq!(dec, vals, "width={w}");
        }
        // Invalid BP128 headers: count=0, bw_delta>7, bw_tf>32, bw_len>64, max_doc_offset mismatch.
        let mut h_bad = padded.encode();
        h_bad[13] = 0;
        assert_eq!(PostingBlock::decode(&h_bad).unwrap_err().code, ErrorCode::Corrupted);
        let mut h_bwd = padded.encode();
        h_bwd[15] = 8;
        assert_eq!(PostingBlock::decode(&h_bwd).unwrap_err().code, ErrorCode::Corrupted);
        let mut h_bwt = padded.encode();
        h_bwt[16] = 33;
        assert_eq!(PostingBlock::decode(&h_bwt).unwrap_err().code, ErrorCode::Corrupted);
        let mut h_bwl = padded.encode();
        h_bwl[17] = 65;
        assert_eq!(PostingBlock::decode(&h_bwl).unwrap_err().code, ErrorCode::Corrupted);
        let mut h_max = padded.encode();
        h_max[12] = 6; // actual last offset is 5
        assert_eq!(PostingBlock::decode(&h_max).unwrap_err().code, ErrorCode::Corrupted);
    }

    #[test]
    fn analyze_phrase_preserves_words_longer_than_128_bytes() {
        let long_word = "a".repeat(MAX_TERM_BYTES + 10);
        let single_str = vec![format!("hello {long_word}")];
        let terms = analyze_phrase(&single_str);
        assert_eq!(terms, vec![("hello".to_owned(), 0), (long_word.clone(), 1)]);

        let split_str = vec!["hello".to_owned(), long_word.clone()];
        assert_eq!(analyze_phrase(&split_str), vec![("hello".to_owned(), 0), (long_word.clone(), 1)]);

        let code_and_long = vec![format!("THR-12 {long_word}")];
        assert_eq!(
            analyze_phrase(&code_and_long),
            vec![("thr".to_owned(), 0), ("thr-12".to_owned(), 0), ("12".to_owned(), 1), (long_word, 2)]
        );
    }

    #[test]
    fn bm25f_scores_are_bit_identical_across_query_term_permutations() {
        use elmdb_engine::{FieldId, PackedRow, RowHeader, TypeId};
        use elmdb_sim::{SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvStore, KvWrite};
        use elmdb_wire::CanonicalValue;
        use std::collections::BTreeMap;

        let store = SimKvStore::new(SimKvConfig::default());
        let mut rw = store.begin_write().unwrap();
        let db = rw.open_subdb("txt", DbFlags::DEFAULT).unwrap();
        // Index 20 docs where "alpha" appears in 1 doc, "beta" in 4 docs, "gamma" in 17 docs
        // so the 3 term scores have distinct exponents and `(a + b) + c != (c + b) + a` in IEEE-754 f64.
        let fields = [(FieldId(1), 1u16)];
        for i in 1u64..=20 {
            let mut text = String::from("filler");
            if i == 1 {
                text.push_str(" alpha beta gamma");
            } else if i <= 4 {
                text.push_str(" beta gamma");
            } else if i <= 17 {
                text.push_str(" gamma");
            }
            let row = PackedRow {
                header: RowHeader::new(TypeId(1), 1, format!("d{i}"), 1, 0, 0, 0),
                fields: BTreeMap::from([(FieldId(1), CanonicalValue::String(text))]),
                extra: BTreeMap::new(),
            };
            apply_delta(&mut rw, db, &fields, EntityKey(i), None, Some(&row)).unwrap();
        }
        rw.commit().unwrap();

        let ro = store.begin_read().unwrap();
        let (hits_abc, _) = search_bmw_full(&ro, db, "alpha beta gamma", 20, false, false, None, None).unwrap();
        let (hits_cba, _) = search_bmw_full(&ro, db, "gamma beta alpha", 20, false, false, None, None).unwrap();
        let (hits_bca, _) = search_bmw_full(&ro, db, "beta gamma alpha", 20, false, false, None, None).unwrap();
        assert!(!hits_abc.is_empty());
        let to_bits = |v: &[TextHit]| v.iter().map(|h| (h.key, h.score.to_bits())).collect::<Vec<_>>();
        assert_eq!(to_bits(&hits_abc), to_bits(&hits_cba), "permuted query terms must produce bit-identical scores");
        assert_eq!(to_bits(&hits_abc), to_bits(&hits_bca), "permuted query terms must produce bit-identical scores");
    }

    #[test]
    fn rebuild_sorted_matches_apply_delta_across_buckets_and_spill_runs() {
        use elmdb_engine::{Engine, RawField, RawFieldKind, RawSchema, RawType};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::DbFlags;
        use elmdb_wire::{CanonicalValue, EntityTarget, WireOp};

        let store = SimKvStore::new(SimKvConfig::default());
        let engine = Engine::open(store, SimClock::new(1000)).expect("open engine");
        let schema = RawSchema {
            types: BTreeMap::from([(
                "Doc".to_owned(),
                RawType {
                    additional_fields: false,
                    fields: BTreeMap::from([(
                        "body".to_owned(),
                        RawField { kind: RawFieldKind::String, optional: false, nullable: false },
                    )]),
                    indexes: BTreeMap::new(),
                    ..Default::default()
                },
            )]),
            relations: BTreeMap::new(),
        };
        engine.set_schema(&schema).expect("set schema");

        // Create 135 docs spanning 2 posting buckets (`EntityKey >> 7` = 0 and 1), including one
        // trashed doc (skipped) and one empty-text doc (skipped).
        let mut ops = Vec::new();
        for i in 0..135usize {
            let body = if i == 5 { String::new() } else { format!("alpha shared term{} bucket{}", i % 11, i / 128) };
            ops.push(WireOp::Create {
                type_name: "Doc".to_owned(),
                external_id: Some(format!("doc-{i:04}")),
                fields: vec![("body".to_owned(), CanonicalValue::String(body))],
            });
        }
        ops.push(WireOp::Trash { target: EntityTarget::ExternalId("doc-0003".to_owned()) });
        engine.execute_batch(&ops).expect("seed docs");

        let compiled = engine.schema();
        let td = compiled.type_by_name("Doc").expect("Doc type");
        let body_fid = td.field_by_name("body").expect("body field").id;
        let idx_fields = [(body_fid, 100u16)];
        let dbs = engine.dbs();

        let (expected_kv, inmem_kv, spilled_kv) = engine
            .run_maintenance_write(|txn, _schema, _dbs| {
                let db_ref = txn.open_subdb("ref_txt", DbFlags::DEFAULT)?;
                let db_inmem = txn.open_subdb("inmem_txt", DbFlags::DEFAULT)?;
                let db_spill = txn.open_subdb("spill_txt", DbFlags::DEFAULT)?;

                let keys = scan_type_keys_in_range(txn, &dbs, td.id, None, None, usize::MAX)?;
                for ek in keys {
                    if let Some(row) = read_packed_row(txn, &dbs, ek)?
                        && !row.header.is_trashed()
                    {
                        apply_delta(txn, db_ref, &idx_fields, ek, None, Some(&row))?;
                    }
                }

                rebuild_sorted(txn, &dbs, td.id, &idx_fields, db_inmem)?;
                // Tiny spill threshold + fan-in=2 exercises both level-tiered Pass 1 compaction
                // and multi-pass Pass 2 merging (H8 bounded-FD guarantee).
                rebuild_sorted_with_limits(txn, &dbs, td.id, &idx_fields, db_spill, 256, 2)?;

                let dump = |sub: SubDbHandle| -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
                    let mut out = Vec::new();
                    let mut cur = txn.cursor(sub)?;
                    let mut step = cur.first()?;
                    while let Some((k, v)) = step {
                        out.push((k.into_owned(), v.into_owned()));
                        step = cur.next()?;
                    }
                    Ok(out)
                };
                Ok((dump(db_ref)?, dump(db_inmem)?, dump(db_spill)?))
            })
            .expect("rebuild comparison")
            .0;

        assert!(!expected_kv.is_empty());
        assert_eq!(inmem_kv, expected_kv, "in-memory rebuild_sorted must match apply_delta byte-for-byte");
        assert_eq!(spilled_kv, expected_kv, "multi-run spilled rebuild_sorted must match apply_delta byte-for-byte");

        // `KvFileIter::next` must surface non-UnexpectedEof IO errors as `Some(Err(StorageError::Io))`
        // rather than silently terminating the iterator as EOF.
        struct BrokenReader;
        impl std::io::Read for BrokenReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "synthetic read failure"))
            }
        }
        let mut bad_iter = KvFileIter { reader: BrokenReader };
        assert!(matches!(bad_iter.next(), Some(Err(StorageError::Io(_)))));
    }

    #[test]
    fn update_stored_doc_diff_matches_remove_plus_insert_and_skips_unchanged_terms() {
        use elmdb_engine::{FieldId, PackedRow, RowHeader, TypeId};
        use elmdb_sim::{SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvStore, KvWrite};
        use elmdb_wire::CanonicalValue;

        // 1. Unsorted or duplicate terms in a corrupted `StoredDoc` must fail closed on decode.
        let bad_unsorted = StoredDoc {
            weighted_doc_len: 2,
            field_lens: vec![2],
            terms: vec![("zeta".into(), 1, vec![(0, vec![0])]), ("alpha".into(), 1, vec![(0, vec![1])])],
        };
        let raw_bad = bad_unsorted.encode().unwrap();
        assert_eq!(StoredDoc::decode(&raw_bad).unwrap_err().code, ErrorCode::Corrupted);

        let bad_dup = StoredDoc {
            weighted_doc_len: 2,
            field_lens: vec![2],
            terms: vec![("alpha".into(), 1, vec![(0, vec![0])]), ("alpha".into(), 1, vec![(0, vec![1])])],
        };
        let raw_dup = bad_dup.encode().unwrap();
        assert_eq!(StoredDoc::decode(&raw_dup).unwrap_err().code, ErrorCode::Corrupted);

        // 2. Compare `apply_delta` (using `update_stored_doc_diff`) against naive
        // `remove_stored_doc` + `insert_stored_doc` across every dict-bound & position transition.
        let fields = [(FieldId(1), 1u16)];
        let make_row = |id: &str, text: &str| PackedRow {
            header: RowHeader::new(TypeId(1), 1, id.to_owned(), 1, 0, 0, 0),
            fields: BTreeMap::from([(FieldId(1), CanonicalValue::String(text.to_owned()))]),
            extra: BTreeMap::new(),
        };
        fn dump<R: KvRead>(txn: &R, sub: SubDbHandle) -> Vec<(Vec<u8>, Vec<u8>)> {
            let mut out = Vec::new();
            let mut cur = txn.cursor(sub).unwrap();
            let mut step = cur.first().unwrap();
            while let Some((k, v)) = step {
                out.push((k.into_owned(), v.into_owned()));
                step = cur.next().unwrap();
            }
            out
        }

        let store = SimKvStore::new(SimKvConfig::default());
        let mut rw = store.begin_write().unwrap();
        let db_diff = rw.open_subdb("diff", DbFlags::DEFAULT).unwrap();
        let db_naive = rw.open_subdb("naive", DbFlags::DEFAULT).unwrap();

        let apply_both = |txn: &mut <SimKvStore as KvStore>::RwTxn, ek: EntityKey, row: Option<&PackedRow>| {
            // Diff path:
            apply_delta(txn, db_diff, &fields, ek, None, row).unwrap();
            // Naive path (explicit remove + insert):
            let mut stats = match txn.get(db_naive, &[TAG_STATS]).unwrap() {
                Some(raw) => TextStats::decode(&raw).unwrap(),
                None => TextStats::empty(fields.len()),
            };
            if let Some(old_raw) = txn.get(db_naive, &doc_key(ek)).unwrap().map(std::borrow::Cow::into_owned) {
                let old_doc = StoredDoc::decode(&old_raw).unwrap();
                remove_stored_doc(txn, db_naive, ek, &old_doc, &mut stats).unwrap();
            }
            if let Some(r) = row
                && let Some(new_doc) = build_doc_from_row(r, &fields).unwrap()
            {
                insert_stored_doc(txn, db_naive, ek, &new_doc, &mut stats).unwrap();
            }
            if stats.doc_count == 0 {
                txn.del(db_naive, &[TAG_STATS]).unwrap();
            } else {
                txn.put(db_naive, &[TAG_STATS], &stats.encode()).unwrap();
            }
            assert_eq!(dump(txn, db_diff), dump(txn, db_naive), "diff diverged from naive on {ek:?}");
        };

        // Seed docs across 2 buckets (`ek = 1`, `ek = 2`, `ek = 130`).
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "common common alpha beta gamma")));
        apply_both(&mut rw, EntityKey(2), Some(&make_row("d2", "common beta delta")));
        apply_both(&mut rw, EntityKey(130), Some(&make_row("d130", "common alpha alpha zeta")));

        // Same-length 1-word swap (unchanged terms `common`, `beta`, `gamma` skipped completely).
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "common common epsilon beta gamma")));
        // Position-only swap (same length, same wtf, changed positions).
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "common beta common epsilon gamma")));
        // `wtf` increase on kept term (`common` 2 -> 3, new global max).
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "common common common beta gamma")));
        // `wtf` decrease from global max (`common` 3 -> 1) -> must recompute dict max_tf accurately.
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "common beta gamma delta omega")));
        // Shortest doc (`d2`, len=3) grows to len=6 -> must recompute dict min_len accurately.
        apply_both(&mut rw, EntityKey(2), Some(&make_row("d2", "common beta delta one two three")));
        // Non-shortest doc shrinks to become new shortest doc (`len=2`).
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "common beta")));
        // Delete back to empty text (falls through to remove).
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "")));
        // Re-insert from empty and then remove completely.
        apply_both(&mut rw, EntityKey(1), Some(&make_row("d1", "common alpha")));
        apply_both(&mut rw, EntityKey(1), None);
        rw.commit().unwrap();

        // 3. Exact `MAX_TERM_BYTES` boundary in `analyze_query_terms` (kills `<= -> <`).
        let exact_max = "a".repeat(MAX_TERM_BYTES);
        let (toks_ok, over_ok) = analyze_query_terms(&exact_max);
        assert_eq!(toks_ok.len(), 1);
        assert!(!over_ok);
        let over_max = "a".repeat(MAX_TERM_BYTES + 1);
        let (toks_over, over_flag) = analyze_query_terms(&over_max);
        assert!(toks_over.is_empty());
        assert!(over_flag);

        // 4. Counting `KvMut` assertions killing every `needs_recompute`, `else` bound update,
        //    and `remove_term_posting` recompute mutant without `--features op-counts`!
        struct CountingTxn<'a, T> {
            inner: &'a mut T,
            gets: std::cell::Cell<usize>,
            puts: std::cell::Cell<usize>,
            dict_puts: std::cell::Cell<usize>,
            cursors: std::cell::Cell<usize>,
        }
        impl<T: KvRead> KvRead for CountingTxn<'_, T> {
            type Cursor<'a>
                = T::Cursor<'a>
            where
                Self: 'a;
            fn get(
                &self,
                db: SubDbHandle,
                key: &[u8],
            ) -> std::result::Result<Option<elmdb_storage::KvBytes<'_>>, StorageError> {
                self.gets.set(self.gets.get() + 1);
                self.inner.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.cursors.set(self.cursors.get() + 1);
                self.inner.cursor(db)
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.inner.entries(db)
            }
            fn open_subdb_existing(
                &self,
                name: &str,
                flags: elmdb_storage::DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_existing(name, flags)
            }
            fn txnid(&self) -> u64 {
                self.inner.txnid()
            }
        }
        impl<T: KvMut> KvMut for CountingTxn<'_, T> {
            fn open_subdb(
                &mut self,
                name: &str,
                flags: elmdb_storage::DbFlags,
            ) -> std::result::Result<SubDbHandle, StorageError> {
                self.inner.open_subdb(name, flags)
            }
            fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<(), StorageError> {
                self.puts.set(self.puts.get() + 1);
                if key.first() == Some(&TAG_DICT) {
                    self.dict_puts.set(self.dict_puts.get() + 1);
                }
                self.inner.put(db, key, val)
            }
            fn put_no_overwrite(
                &mut self,
                db: SubDbHandle,
                key: &[u8],
                val: &[u8],
            ) -> std::result::Result<bool, StorageError> {
                self.inner.put_no_overwrite(db, key, val)
            }
            fn del(&mut self, db: SubDbHandle, key: &[u8]) -> std::result::Result<bool, StorageError> {
                self.inner.del(db, key)
            }
            fn truncate(&mut self, db: SubDbHandle) -> std::result::Result<(), StorageError> {
                self.inner.truncate(db)
            }
        }

        let store_c = SimKvStore::new(SimKvConfig::default());
        let mut rw_c = store_c.begin_write().unwrap();
        let db_c = rw_c.open_subdb("count_txt", DbFlags::DEFAULT).unwrap();
        // Seed d1 (len=4, min_len=4 for common/x1/y1, u1 unique to d1, common tf=1),
        // d2 (len=7, common tf=5 = max_tf, x1/y1 tf=1),
        // d3 (len=5, common tf=2, x1 tf=2, y1 tf=1).
        apply_delta(&mut rw_c, db_c, &fields, EntityKey(1), None, Some(&make_row("d1", "common x1 y1 u1"))).unwrap();
        apply_delta(
            &mut rw_c,
            db_c,
            &fields,
            EntityKey(2),
            None,
            Some(&make_row("d2", "common common common common common x1 y1")),
        )
        .unwrap();
        apply_delta(&mut rw_c, db_c, &fields, EntityKey(3), None, Some(&make_row("d3", "common common x1 x1 y1")))
            .unwrap();

        let run_counted = |rw: &mut <SimKvStore as KvStore>::RwTxn, ek: EntityKey, row: Option<&PackedRow>| {
            let mut c = CountingTxn {
                inner: rw,
                gets: std::cell::Cell::new(0),
                puts: std::cell::Cell::new(0),
                dict_puts: std::cell::Cell::new(0),
                cursors: std::cell::Cell::new(0),
            };
            apply_delta(&mut c, db_c, &fields, ek, None, row).unwrap();
            (c.gets.get(), c.puts.get(), c.dict_puts.get(), c.cursors.get())
        };

        // 4a. Non-max tf decrease (`d3` common tf 2->1, max is 5; len 5 stays 5 > min 4): 0 cursors, 0 dict_puts on common!
        let (_, _, dp, cur) = run_counted(&mut rw_c, EntityKey(3), Some(&make_row("d3", "common b1 x1 x1 y1")));
        assert_eq!(cur, 0, "non-max tf decrease must not rescan blocks");
        assert_eq!(dp, 1, "only added term b1 writes dict; kept common must not write dict");

        // 4b. Non-min doc grows (`d3` len 5->6 > min 4 for common/x1/y1; remove b1 -> add y1 & a4): 0 cursors!
        let (_, _, dp, cur) = run_counted(&mut rw_c, EntityKey(3), Some(&make_row("d3", "common x1 x1 y1 y1 a4")));
        assert_eq!(cur, 0, "non-min len increase must not rescan blocks");
        assert_eq!(dp, 2, "only new term a4 and new-max y1 write dict; common & x1 must not rewrite dict");

        // 4c. Equal-max kept update (`d2` has max tf=5, grows len 7->8 > min 4 keeping common tf=5): 0 cursors!
        let (_, _, dp, cur) =
            run_counted(&mut rw_c, EntityKey(2), Some(&make_row("d2", "common common common common common x1 y1 z3")));
        assert_eq!(cur, 0, "kept max_tf without tf drop must not rescan blocks");
        assert_eq!(dp, 1, "only new term z3 writes dict");

        // 4d. Equal-min kept update (`d1` has min len=4, keeps len=4 while raising common tf 1->2 < max 5 and dropping unique u1): 0 cursors, 0 dict_puts!
        let (_, _, dp, cur) = run_counted(&mut rw_c, EntityKey(1), Some(&make_row("d1", "common common x1 y1")));
        assert_eq!(cur, 0, "kept min_len without len increase must not rescan blocks");
        assert_eq!(dp, 0, "kept common below max_tf must not write dict");

        // 4e. Removing non-max, non-min doc (`d3` has common=1 < max 5, len=5 > min 4, plus unique p1..p4): 0 cursors!
        apply_delta(&mut rw_c, db_c, &fields, EntityKey(3), None, Some(&make_row("d3", "common p1 p2 p3 p4"))).unwrap();
        let (_, _, _, cur) = run_counted(&mut rw_c, EntityKey(3), None);
        assert_eq!(cur, 0, "removing non-extreme doc must not rescan blocks");

        // 4f. Defensive `>=` / `<=` healing when a dict entry has stale under-estimated max_tf / over-estimated min_len
        //     (kills `>= -> ==` and `<= -> ==` in both `update_stored_doc_diff` and `remove_term_posting`).
        let dk = dict_key("common");
        let mut stale = TermDictEntry::decode(&rw_c.get(db_c, &dk).unwrap().unwrap()).unwrap();
        stale.max_weighted_tf = 4; // lower than d2's actual tf=5!
        rw_c.put(db_c, &dk, &stale.encode()).unwrap();
        // Drop d2 common tf 5->4 (old_wtf=5 > stale 4): `old_wtf >= entry.max_weighted_tf` triggers recompute and heals to 4.
        let (_, _, _, cur) =
            run_counted(&mut rw_c, EntityKey(2), Some(&make_row("d2", "common common common common x1 y1 z3 z4")));
        assert!(cur >= 1, "stale max_tf < old_wtf must trigger recompute");

        let mut stale2 = TermDictEntry::decode(&rw_c.get(db_c, &dk).unwrap().unwrap()).unwrap();
        stale2.min_weighted_doc_len = 5; // higher than d1's actual len=4!
        rw_c.put(db_c, &dk, &stale2.encode()).unwrap();
        // Grow d1 len 4->5 (old_len=4 < stale 5): `old_len <= entry.min_weighted_doc_len` triggers recompute!
        let (_, _, _, cur) = run_counted(&mut rw_c, EntityKey(1), Some(&make_row("d1", "common common x1 y1 x2")));
        assert!(cur >= 1, "stale min_len > old_len must trigger recompute");

        // Also exercise `remove_term_posting` exact-equality (`>= -> >`, `<= -> <`) and defensive stale (`>= -> ==`, `<= -> ==`).
        // Exact `weighted_tf == max_weighted_tf` with `weighted_doc_len > min_weighted_doc_len` (kills `>= -> >`):
        apply_delta(
            &mut rw_c,
            db_c,
            &fields,
            EntityKey(5),
            None,
            Some(&make_row("d5", "common common common common w1 w2 w3 w4")),
        )
        .unwrap();
        let (_, _, _, cur) = run_counted(&mut rw_c, EntityKey(5), None);
        assert!(cur >= 1, "remove_term_posting exact max_tf match must trigger recompute");

        // Exact `weighted_doc_len == min_weighted_doc_len` with `weighted_tf < max_weighted_tf` (kills `<= -> <`):
        apply_delta(&mut rw_c, db_c, &fields, EntityKey(6), None, Some(&make_row("d6", "common r1 r2 r3 r4"))).unwrap();
        let (_, _, _, cur) = run_counted(&mut rw_c, EntityKey(6), None);
        assert!(cur >= 1, "remove_term_posting exact min_len match must trigger recompute");

        // Stale `max_weighted_tf < posting.weighted_tf` (kills `>= -> ==`):
        let mut stale3 = TermDictEntry::decode(&rw_c.get(db_c, &dk).unwrap().unwrap()).unwrap();
        stale3.max_weighted_tf = 1; // lower than d2's tf=4!
        stale3.min_weighted_doc_len = 1; // strictly lower than d2's len=8 so RHS is false!
        rw_c.put(db_c, &dk, &stale3.encode()).unwrap();
        let (_, _, _, cur) = run_counted(&mut rw_c, EntityKey(2), None);
        assert!(cur >= 1, "remove_term_posting stale max_tf < old_wtf must trigger recompute");
        assert_eq!(TermDictEntry::decode(&rw_c.get(db_c, &dk).unwrap().unwrap()).unwrap().max_weighted_tf, 2);

        // Stale `min_weighted_doc_len > posting.weighted_doc_len` (kills `<= -> ==`):
        apply_delta(&mut rw_c, db_c, &fields, EntityKey(4), None, Some(&make_row("d4", "common q1 q2 q3 q4 q5")))
            .unwrap();
        let mut stale4 = TermDictEntry::decode(&rw_c.get(db_c, &dk).unwrap().unwrap()).unwrap();
        stale4.max_weighted_tf = 10; // strictly higher than d1's tf=2 so LHS is false!
        stale4.min_weighted_doc_len = 6; // strictly higher than d1's actual len=5!
        rw_c.put(db_c, &dk, &stale4.encode()).unwrap();
        let (_, _, _, cur) = run_counted(&mut rw_c, EntityKey(1), None);
        assert!(cur >= 1, "remove_term_posting stale min_len > old_len must trigger recompute");
        assert_eq!(TermDictEntry::decode(&rw_c.get(db_c, &dk).unwrap().unwrap()).unwrap().min_weighted_doc_len, 6);
        rw_c.commit().unwrap();
    }

    #[test]
    fn stage3b_compact_run_levels_and_reduce_run_fanin_bound_open_files() {
        let mk_run = |term: &str, ek: u64| {
            let mut buf = vec![RebuildTermHit {
                term: term.to_owned(),
                key: EntityKey(ek),
                wtf: 1,
                weighted_doc_len: 1,
                fpos: TermFieldPositions::default(),
            }];
            spill_hit_run(&mut buf).unwrap()
        };

        // `compact_run_levels` with max_fanin=2 compacts 4 runs across levels 0 -> 1 -> 2,
        // keeping every level strictly `< max_fanin`.
        let mut levels: Vec<Vec<File>> = vec![Vec::new()];
        for i in 0..4u64 {
            levels[0].push(mk_run(&format!("t{i}"), i + 1));
            compact_run_levels(&mut levels, 2).unwrap();
            assert!(
                levels.iter().all(|lvl| lvl.len() < 2),
                "level exceeded fanin: {:?}",
                levels.iter().map(Vec::len).collect::<Vec<_>>()
            );
        }
        assert_eq!(levels.len(), 3);
        assert_eq!(levels[0].len(), 0);
        assert_eq!(levels[1].len(), 0);
        assert_eq!(levels[2].len(), 1);

        // Starting with strictly `> max_fanin` runs at level 0 also compacts (kills `>= -> ==`).
        let mut over: Vec<Vec<File>> = vec![vec![mk_run("o0", 10), mk_run("o1", 11), mk_run("o2", 12)]];
        compact_run_levels(&mut over, 2).unwrap();
        assert_eq!(over[0].len(), 0);
        assert_eq!(over[1].len(), 1);

        // `reduce_run_fanin` reduces 5 runs down to <= 2 (and clamps max_fanin < 2 to 2) preserving all hits sorted.
        let mut runs: Vec<File> = (0..5u64).rev().map(|i| mk_run(&format!("k{i}"), i + 1)).collect();
        reduce_run_fanin(&mut runs, 1).unwrap();
        assert_eq!(runs.len(), 2);
        let mut merged_terms = Vec::new();
        for f in runs {
            let mut r = BufReader::new(f);
            while let Some(hit) = read_hit_record(&mut r).unwrap() {
                merged_terms.push(hit.term);
            }
        }
        merged_terms.sort();
        assert_eq!(merged_terms, vec!["k0", "k1", "k2", "k3", "k4"]);
    }
}
