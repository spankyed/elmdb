//! Owned Hardwood-backed HNSW vector engine (`#![forbid(unsafe_code)]`).
//!
//! Single sub-DB layout per vector index:
//! - `0x00` -> `HnswMeta`
//! - `0x01 || NodeId(4B BE)` -> `PackedHnswNode` (per-vector SQ8 default; Hardwood's 4 KiB leaf
//!   inline ceiling is `page / 4 = 1,024 B`, so `<= 768`-dim SQ8 nodes fit inline while larger
//!   nodes such as 1536-dim SQ8 `~1.7 KiB` spill cleanly to overflow pages)
//! - `0x02 || EntityKey(8B BE) || chunk(4B BE)` -> `PendingUpsert(vec_gen: u64)` (`PENDING_UPSERT || vec_gen`)
//! - `0x03 || EntityKey(8B BE) || chunk(4B BE)` -> `LiveMapping { node_id: Option<u32>, vec_gen: u64 }`
//!
//! Primary exact F32 vectors live in `dbs.embeddings`:
//! - `IndexId(4B BE) || EntityKey(8B BE) || chunk(4B BE)` -> `vec_gen(8B LE) || dims(4B LE) || f32_le * dims`

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

use elmdb_engine::{
    CompiledSchema, EdgeDelta, Engine, EntityDelta, EntityKey, IndexDef, IndexId, IndexKind, MaintReceipt, SystemDbs,
    read_packed_row,
};
use elmdb_projections::{BuildState, ExternalProjection, IndexMismatch};
use elmdb_storage::{Clock, DbFlags, KvBytes, KvCursor, KvMut, KvRead, KvStore, KvWrite, StorageError, SubDbHandle};
use elmdb_wire::{ElmdbError, ErrorCode, Result};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::quant::{
    PreparedQuery, QuantVec, QuantVecRef, Quantization, cosine_distance_owned_vs_ref,
    cosine_distance_prepared_vs_quant_ref, cosine_similarity_prepared_vs_f32_le,
};

pub const TAG_META: u8 = 0x00;
pub const TAG_NODES: u8 = 0x01;
pub const TAG_PENDING: u8 = 0x02;
pub const TAG_LIVE_MAP: u8 = 0x03;

/// Single-sourced sub-DB half-open byte range covering all HNSW vector index entries (`TAG_META..=TAG_LIVE_MAP`).
pub const RANGE_ALL: (&[u8], &[u8]) = (&[TAG_META], &[TAG_LIVE_MAP + 1]);

const PENDING_UPSERT: u8 = 0x01;

/// HNSW graph structural constants.
pub const HNSW_M: usize = 16;
pub const HNSW_M0: usize = 32;
pub const HNSW_EF_CONSTRUCTION: usize = 64;
pub const HNSW_MAX_LEVEL: u8 = 16;

/// Bounded per-commit pending drain batch size (spec budget: 32–64 vectors/commit).
pub const DEFAULT_DRAIN_BATCH: usize = 48;
/// Pending-queue length above which callers receive adaptive backpressure signaling.
pub const PENDING_BACKPRESSURE_THRESHOLD: u64 = 1024;
/// Tight filter candidate cardinality threshold below which exact F32 scan beats HNSW.
pub const EXACT_SCAN_THRESHOLD: usize = 2048;
/// Lazy ping-pong compaction trigger: > 1,024 total nodes and >= 25% tombstones.
pub const COMPACT_MIN_NODES: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HnswMeta {
    pub dims: u32,
    pub quantization: Quantization,
    pub seed: u64,
    pub next_node_id: u32,
    pub next_vec_gen: u64,
    pub entry_point: Option<u32>,
    pub max_level: u8,
    pub live_nodes: u64,
    pub dead_nodes: u64,
    pub pending_count: u64,
}

impl HnswMeta {
    pub fn new(dims: u32, quantization: Quantization, seed: u64) -> Self {
        Self {
            dims,
            quantization,
            seed,
            next_node_id: 0,
            next_vec_gen: 1,
            entry_point: None,
            max_level: 0,
            live_nodes: 0,
            dead_nodes: 0,
            pending_count: 0,
        }
    }

    pub fn should_compact(&self) -> bool {
        let total = self.live_nodes.saturating_add(self.dead_nodes);
        total > COMPACT_MIN_NODES && self.dead_nodes.saturating_mul(4) >= total
    }

    fn encode(self) -> [u8; 55] {
        let mut buf = [0u8; 55];
        buf[0..4].copy_from_slice(&self.dims.to_le_bytes());
        buf[4] = self.quantization.tag();
        buf[5..13].copy_from_slice(&self.seed.to_le_bytes());
        buf[13..17].copy_from_slice(&self.next_node_id.to_le_bytes());
        buf[17..25].copy_from_slice(&self.next_vec_gen.to_le_bytes());
        match self.entry_point {
            Some(ep) => {
                buf[25] = 1;
                buf[26..30].copy_from_slice(&ep.to_le_bytes());
            }
            None => {
                buf[25] = 0;
            }
        }
        buf[30] = self.max_level;
        buf[31..39].copy_from_slice(&self.live_nodes.to_le_bytes());
        buf[39..47].copy_from_slice(&self.dead_nodes.to_le_bytes());
        buf[47..55].copy_from_slice(&self.pending_count.to_le_bytes());
        buf
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() != 55 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt hnsw meta"));
        }
        let dims = u32::from_le_bytes(raw[0..4].try_into().expect("4"));
        let quantization = Quantization::from_tag(raw[4])?;
        let seed = u64::from_le_bytes(raw[5..13].try_into().expect("8"));
        let next_node_id = u32::from_le_bytes(raw[13..17].try_into().expect("4"));
        let next_vec_gen = u64::from_le_bytes(raw[17..25].try_into().expect("8"));
        let entry_point = match raw[25] {
            0 => None,
            1 => Some(u32::from_le_bytes(raw[26..30].try_into().expect("4"))),
            other => return Err(ElmdbError::new(ErrorCode::Corrupted, format!("corrupt ep flag {other}"))),
        };
        let max_level = raw[30];
        let live_nodes = u64::from_le_bytes(raw[31..39].try_into().expect("8"));
        let dead_nodes = u64::from_le_bytes(raw[39..47].try_into().expect("8"));
        let pending_count = u64::from_le_bytes(raw[47..55].try_into().expect("8"));
        if dims == 0 || dims > 16_384 || max_level > HNSW_MAX_LEVEL || next_vec_gen == 0 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "hnsw meta bounds check failed"));
        }
        Ok(Self {
            dims,
            quantization,
            seed,
            next_node_id,
            next_vec_gen,
            entry_point,
            max_level,
            live_nodes,
            dead_nodes,
            pending_count,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
struct PackedHnswNode {
    entity: EntityKey,
    chunk: u32,
    vec_gen: u64,
    level: u8,
    vec: QuantVec,
    neighbors: Vec<Vec<u32>>,
}

impl PackedHnswNode {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.vec.encoded_len());
        out.extend_from_slice(&self.entity.0.to_le_bytes());
        out.extend_from_slice(&self.chunk.to_le_bytes());
        out.extend_from_slice(&self.vec_gen.to_le_bytes());
        out.push(self.level);
        self.vec.encode(&mut out);
        out.push(self.neighbors.len() as u8);
        for layer in &self.neighbors {
            out.extend_from_slice(&(layer.len() as u16).to_le_bytes());
            for &nid in layer {
                out.extend_from_slice(&nid.to_le_bytes());
            }
        }
        out
    }

    fn decode(raw: &[u8], expected_dims: usize) -> Result<Self> {
        let view = BorrowedHnswNode::decode(raw, expected_dims)?;
        let mut neighbors = Vec::with_capacity((view.level as usize) + 1);
        for l in 0..=(view.level as usize) {
            let layer_bytes = view.layer_bytes(l).expect("validated layer");
            let mut layer = Vec::with_capacity(layer_bytes.len() / 4);
            for &c in layer_bytes.as_chunks::<4>().0 {
                layer.push(u32::from_le_bytes(c));
            }
            neighbors.push(layer);
        }
        Ok(Self {
            entity: view.entity,
            chunk: view.chunk,
            vec_gen: view.vec_gen,
            level: view.level,
            vec: view.vec.to_owned_quant(),
            neighbors,
        })
    }
}

/// Zero-copy borrowed view of an encoded `PackedHnswNode` directly in an LMDB mmap page.
#[derive(Debug, Clone, Copy)]
struct BorrowedHnswNode<'a> {
    entity: EntityKey,
    chunk: u32,
    vec_gen: u64,
    level: u8,
    vec: QuantVecRef<'a>,
    /// Raw bytes starting at the first layer's `u16` neighbor count.
    layers_raw: &'a [u8],
    /// Direct slice of Layer-0 neighbor LE `u32` bytes (O(1) access on the hot beam path).
    layer0_raw: &'a [u8],
}

impl<'a> BorrowedHnswNode<'a> {
    fn decode(raw: &'a [u8], expected_dims: usize) -> Result<Self> {
        if raw.len() < 21 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated hnsw node"));
        }
        let entity = EntityKey(u64::from_le_bytes(raw[0..8].try_into().expect("8")));
        let chunk = u32::from_le_bytes(raw[8..12].try_into().expect("4"));
        let vec_gen = u64::from_le_bytes(raw[12..20].try_into().expect("8"));
        let level = raw[20];
        if level > HNSW_MAX_LEVEL {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "hnsw node level exceeds max"));
        }
        let mut pos = 21usize;
        let vec = QuantVecRef::decode(raw, &mut pos, expected_dims)?;
        if pos >= raw.len() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated hnsw layer count"));
        }
        let layer_count = raw[pos] as usize;
        pos += 1;
        if layer_count != (level as usize) + 1 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "hnsw layer count does not match node level"));
        }
        let layers_raw = &raw[pos..];
        let mut layer0_raw: &'a [u8] = &[];
        for l in 0..layer_count {
            if pos + 2 > raw.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated hnsw neighbor count"));
            }
            let n = u16::from_le_bytes([raw[pos], raw[pos + 1]]) as usize;
            pos += 2;
            let bytes =
                n.checked_mul(4).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "neighbor len overflow"))?;
            let end =
                pos.checked_add(bytes).ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "neighbor pos overflow"))?;
            if end > raw.len() {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated hnsw neighbors"));
            }
            if l == 0 {
                layer0_raw = &raw[pos..end];
            }
            pos = end;
        }
        if pos != raw.len() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "trailing bytes in hnsw node"));
        }
        Ok(Self { entity, chunk, vec_gen, level, vec, layers_raw, layer0_raw })
    }

    /// Fast O(1) decode of ONLY the quantized vector payload at fixed offset `21` without walking
    /// neighbor layers (used inside `select_neighbors_heuristic`'s inner comparison loop).
    #[inline]
    fn decode_vec_ref(raw: &'a [u8], expected_dims: usize) -> Result<QuantVecRef<'a>> {
        if raw.len() < 21 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated hnsw node"));
        }
        let mut pos = 21usize;
        QuantVecRef::decode(raw, &mut pos, expected_dims)
    }

    #[inline]
    fn layer_bytes(&self, layer: usize) -> Option<&'a [u8]> {
        if layer == 0 {
            return Some(self.layer0_raw);
        }
        if layer > self.level as usize {
            return None;
        }
        let mut pos = 0usize;
        for l in 0..=layer {
            let n = u16::from_le_bytes([self.layers_raw[pos], self.layers_raw[pos + 1]]) as usize;
            pos += 2;
            let bytes = n * 4;
            if l == layer {
                return Some(&self.layers_raw[pos..pos + bytes]);
            }
            pos += bytes;
        }
        None
    }

    #[inline]
    fn layer_neighbors(&self, layer: usize) -> impl Iterator<Item = u32> + 'a {
        let slice = self.layer_bytes(layer).unwrap_or(&[]);
        slice.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c))
    }

    #[inline]
    fn layer0_neighbors(&self) -> impl Iterator<Item = u32> + 'a {
        self.layer0_raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c))
    }
}

/// Ultra-fast 8-byte header peek for 2-hop predicate pre-filtering without decoding the vector payload.
#[inline]
fn peek_node_entity(raw: &[u8]) -> Result<EntityKey> {
    if raw.len() < 21 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated hnsw node"));
    }
    Ok(EntityKey(u64::from_le_bytes(raw[0..8].try_into().expect("8"))))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveMapping {
    node_id: Option<u32>,
    vec_gen: u64,
}

impl LiveMapping {
    fn encode(self) -> [u8; 13] {
        let mut buf = [0u8; 13];
        match self.node_id {
            Some(id) => {
                buf[0] = 1;
                buf[1..5].copy_from_slice(&id.to_le_bytes());
            }
            None => {
                buf[0] = 0;
            }
        }
        buf[5..13].copy_from_slice(&self.vec_gen.to_le_bytes());
        buf
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() != 13 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt live_map entry"));
        }
        let node_id = match raw[0] {
            0 => None,
            1 => Some(u32::from_le_bytes(raw[1..5].try_into().expect("4"))),
            other => return Err(ElmdbError::new(ErrorCode::Corrupted, format!("corrupt live_map flag {other}"))),
        };
        let vec_gen = u64::from_le_bytes(raw[5..13].try_into().expect("8"));
        Ok(Self { node_id, vec_gen })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingUpsert(u64);

impl PendingUpsert {
    fn encode(self) -> [u8; 9] {
        let mut buf = [0u8; 9];
        buf[0] = PENDING_UPSERT;
        buf[1..9].copy_from_slice(&self.0.to_le_bytes());
        buf
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() != 9 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt vec_pending op"));
        }
        match raw[0] {
            PENDING_UPSERT => Ok(Self(u64::from_le_bytes(raw[1..9].try_into().expect("8")))),
            other => Err(ElmdbError::new(ErrorCode::Corrupted, format!("unknown pending op {other}"))),
        }
    }
}

/// Deterministic level assignment seeded by `(seed, entity_key, chunk)` using SplitMix64 mixing.
pub fn deterministic_level(seed: u64, entity: EntityKey, chunk: u32) -> u8 {
    let mut z =
        seed ^ entity.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ ((chunk as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Map to open interval (0, 1] using top 53 bits.
    let u = ((z >> 11) as f64 + 1.0) / ((1u64 << 53) as f64);
    let m_l = 1.0 / (HNSW_M as f64).ln();
    let lvl = (-u.ln() * m_l).floor() as u32;
    lvl.min(HNSW_MAX_LEVEL as u32) as u8
}

// Key builders
fn node_key(id: u32) -> [u8; 5] {
    let mut k = [0u8; 5];
    k[0] = TAG_NODES;
    k[1..5].copy_from_slice(&id.to_be_bytes());
    k
}

fn pending_key(entity: EntityKey, chunk: u32) -> [u8; 13] {
    let mut k = [0u8; 13];
    k[0] = TAG_PENDING;
    k[1..9].copy_from_slice(&entity.to_be_bytes());
    k[9..13].copy_from_slice(&chunk.to_be_bytes());
    k
}

fn live_map_key(entity: EntityKey, chunk: u32) -> [u8; 13] {
    let mut k = [0u8; 13];
    k[0] = TAG_LIVE_MAP;
    k[1..9].copy_from_slice(&entity.to_be_bytes());
    k[9..13].copy_from_slice(&chunk.to_be_bytes());
    k
}

fn primary_emb_key(index_id: IndexId, entity: EntityKey, chunk: u32) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..4].copy_from_slice(&index_id.0.to_be_bytes());
    k[4..12].copy_from_slice(&entity.to_be_bytes());
    k[12..16].copy_from_slice(&chunk.to_be_bytes());
    k
}

fn encode_primary_emb(vec_gen: u64, vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + vec.len() * 4);
    out.extend_from_slice(&vec_gen.to_le_bytes());
    out.extend_from_slice(&(vec.len() as u32).to_le_bytes());
    for &f in vec {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

fn decode_primary_emb_ref(raw: &[u8], expected_dims: usize) -> Result<(u64, &[u8])> {
    if raw.len() < 12 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated primary embedding"));
    }
    let vec_gen = u64::from_le_bytes(raw[0..8].try_into().expect("8"));
    let dims = u32::from_le_bytes(raw[8..12].try_into().expect("4")) as usize;
    let expected_bytes = dims
        .checked_mul(4)
        .and_then(|b| b.checked_add(12))
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "primary embedding byte size overflow"))?;
    if dims != expected_dims || raw.len() != expected_bytes {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "primary embedding length/dims mismatch"));
    }
    let body = &raw[12..];
    for &c in body.as_chunks::<4>().0 {
        if !f32::from_le_bytes(c).is_finite() {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "non-finite primary embedding"));
        }
    }
    Ok((vec_gen, body))
}

fn decode_primary_emb(raw: &[u8], expected_dims: usize) -> Result<(u64, Vec<f32>)> {
    let (vec_gen, body) = decode_primary_emb_ref(raw, expected_dims)?;
    let mut vec = Vec::with_capacity(expected_dims);
    for &c in body.as_chunks::<4>().0 {
        vec.push(f32::from_le_bytes(c));
    }
    Ok((vec_gen, vec))
}

fn validate_vector(vec: &[f32], expected_dims: u32) -> Result<()> {
    if vec.len() != expected_dims as usize {
        return Err(ElmdbError::new(
            ErrorCode::ValidationFailed,
            format!("vector dimension mismatch: expected {expected_dims}, got {}", vec.len()),
        ));
    }
    if vec.iter().any(|f| !f.is_finite()) {
        return Err(ElmdbError::new(ErrorCode::ValidationFailed, "vector contains non-finite float"));
    }
    Ok(())
}

fn load_meta_or_init<R: KvRead>(txn: &R, db: SubDbHandle, def: &IndexDef) -> Result<HnswMeta> {
    let IndexKind::Vector { dims, quantization, .. } = &def.kind else {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "index is not a Vector index"));
    };
    let expected_q = Quantization::parse(quantization)?;
    if let Some(raw) = txn.get(db, &[TAG_META])? {
        let meta = HnswMeta::decode(&raw)?;
        if meta.dims != *dims || meta.quantization != expected_q {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "hnsw meta does not match index definition"));
        }
        return Ok(meta);
    }
    Ok(HnswMeta::new(*dims, expected_q, 0xE1ED_B200_0000_0000 ^ (def.id.0 as u64)))
}

/// Returned by embedding writes so callers can apply adaptive backpressure when `pending_count > 1024`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackpressureHint {
    pub pending_count: u64,
    pub backpressure: bool,
}

/// Scored vector search hit (`score` is exact F32 cosine similarity in `[-1.0, 1.0]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorHit {
    pub key: EntityKey,
    pub chunk: u32,
    pub score: f32,
}

/// Diagnostic stats for a vector index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorStats {
    pub dims: u32,
    pub quantization: Quantization,
    pub live_nodes: u64,
    pub dead_nodes: u64,
    pub pending_count: u64,
    pub needs_compaction: bool,
}

// ---------------------------------------------------------------------------
// O(1) Commit-Time Embedding Writes (Zero Commit-Time HNSW Graph Stall!)
// ---------------------------------------------------------------------------

/// Reads all primary exact F32 embedding chunks stored for `(index_id, entity)` inside `ro`.
pub fn read_entity_embeddings<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    index_id: IndexId,
    entity: EntityKey,
    dims: usize,
) -> Result<Vec<Vec<f32>>> {
    let mut prefix = [0u8; 12];
    prefix[0..4].copy_from_slice(&index_id.0.to_be_bytes());
    prefix[4..12].copy_from_slice(&entity.to_be_bytes());
    let mut cur = txn.cursor(dbs.embeddings)?;
    let mut item = cur.seek_ge(&prefix)?;
    let mut out = Vec::new();
    while let Some((k, v)) = item {
        if k.len() != 16 || !k.starts_with(&prefix) {
            break;
        }
        let (_, vec) = decode_primary_emb(&v, dims)?;
        out.push(vec);
        item = cur.next()?;
    }
    Ok(out)
}

/// Atomically stores exact F32 embedding chunk(s) for `entity` in `dbs.embeddings`, updates
/// `TAG_LIVE_MAP`, and enqueues `TAG_PENDING` inside any caller-owned write transaction (`W: KvMut`).
pub fn set_entity_embeddings_in_txn<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    def: &IndexDef,
    db: SubDbHandle,
    entity: EntityKey,
    chunks: &[Vec<f32>],
) -> Result<BackpressureHint> {
    let IndexKind::Vector { dims, .. } = &def.kind else {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "index is not a Vector index"));
    };
    for c in chunks {
        validate_vector(c, *dims)?;
    }
    // Verify entity exists, matches index type, and is live (not trashed).
    let row = read_packed_row(txn, dbs, entity)?
        .ok_or_else(|| ElmdbError::new(ErrorCode::EntityNotFound, format!("entity {entity:?} not found")))?;
    if row.header.type_id != def.type_id {
        return Err(ElmdbError::new(ErrorCode::EndpointMismatch, "entity type does not match vector index"));
    }
    if row.header.is_trashed() {
        return Err(ElmdbError::new(ErrorCode::EntityTrashed, "cannot embed trashed entity"));
    }

    let mut meta = load_meta_or_init(txn, db, def)?;

    // Collect existing chunks for this entity so removed trailing chunks are cleaned up.
    let old_chunks = list_live_chunks_for_entity(txn, db, entity)?;

    for (chunk_idx, vec) in chunks.iter().enumerate() {
        let chunk = chunk_idx as u32;
        let vec_gen = meta.next_vec_gen;
        meta.next_vec_gen = meta
            .next_vec_gen
            .checked_add(1)
            .ok_or_else(|| ElmdbError::new(ErrorCode::StorageFull, "vector generation counter exhausted"))?;

        // Persist exact F32 vector in primary `dbs.embeddings`.
        txn.put(dbs.embeddings, &primary_emb_key(def.id, entity, chunk), &encode_primary_emb(vec_gen, vec))?;

        // Update `TAG_LIVE_MAP`: if an HNSW node already existed for `(entity, chunk)`, retire it to `dead_nodes`!
        let lmk = live_map_key(entity, chunk);
        if let Some(old_raw) = txn.get(db, &lmk)? {
            let old_map = LiveMapping::decode(&old_raw)?;
            if old_map.node_id.is_some() {
                meta.live_nodes = meta.live_nodes.saturating_sub(1);
                meta.dead_nodes = meta.dead_nodes.saturating_add(1);
            }
        }
        txn.put(db, &lmk, &LiveMapping { node_id: None, vec_gen }.encode())?;

        // Enqueue into persisted `TAG_PENDING`.
        let pk = pending_key(entity, chunk);
        let existed_pending = txn.get(db, &pk)?.is_some();
        txn.put(db, &pk, &PendingUpsert(vec_gen).encode())?;
        if !existed_pending {
            meta.pending_count = meta.pending_count.saturating_add(1);
        }
    }

    // Remove any trailing chunks that no longer exist.
    let new_len = chunks.len() as u32;
    for (old_chunk, old_map) in old_chunks {
        if old_chunk >= new_len {
            remove_single_chunk(txn, dbs, db, (def.id, entity, old_chunk), old_map, &mut meta, true)?;
        }
    }

    txn.put(db, &[TAG_META], &meta.encode())?;
    Ok(BackpressureHint {
        pending_count: meta.pending_count,
        backpressure: meta.pending_count > PENDING_BACKPRESSURE_THRESHOLD,
    })
}

/// Atomically stores exact F32 embedding chunk(s) for `entity` in `dbs.embeddings` and enqueues them
/// into `TAG_PENDING` in O(chunks) — zero HNSW graph mutation on the commit critical path!
pub fn set_entity_embeddings<S: KvStore, C: Clock>(
    engine: &Engine<S, C>,
    index_id: IndexId,
    entity: EntityKey,
    chunks: &[Vec<f32>],
) -> Result<BackpressureHint> {
    let (hint, _) = engine.run_maintenance_write(|txn, schema, dbs| {
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        let db = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
        set_entity_embeddings_in_txn(txn, dbs, def, db, entity, chunks)
    })?;
    Ok(hint)
}

/// Atomically resolves `ext_id` and its type-scoped vector `index_name` (supporting both
/// unqualified `"emb"` scoped to the entity's own `TypeId` and `"TypeName.emb"`) inside ONE
/// write transaction so there is zero TOCTOU race and zero cross-type index ambiguity!
/// Returns `(index_id, active_slot, backpressure_hint, maint_receipt)` captured atomically in the write txn.
pub fn set_entity_embeddings_by_ext_id<S: KvStore, C: Clock>(
    engine: &Engine<S, C>,
    index_name: &str,
    ext_id: &str,
    chunks: &[Vec<f32>],
) -> Result<(IndexId, BackpressureHint, MaintReceipt)> {
    let ((index_id, hint), mr) = engine.run_maintenance_write(|txn, schema, dbs| {
        let entity = elmdb_engine::lookup_ext_id_in_txn(txn, dbs, ext_id)?
            .ok_or_else(|| ElmdbError::new(ErrorCode::EntityNotFound, format!("entity '{ext_id}' not found")))?;
        let row = read_packed_row(txn, dbs, entity)?
            .ok_or_else(|| ElmdbError::new(ErrorCode::EntityNotFound, format!("entity '{ext_id}' not found")))?;
        if row.header.is_trashed() {
            return Err(ElmdbError::new(ErrorCode::EntityTrashed, "cannot embed trashed entity"));
        }

        // Check exact unqualified index name on this entity's type first (supports dotted index names like `v1.emb`),
        // then fall back to `TypeName.indexName` qualification.
        let def = if let Some(exact) =
            schema.indexes.iter().find(|i| i.type_id == row.header.type_id && i.name == index_name)
        {
            exact
        } else {
            let (req_type_name, short_name) = match index_name.split_once('.') {
                Some((t, n)) => (Some(t), n),
                None => (None, index_name),
            };
            if let Some(tn) = req_type_name {
                let td = schema
                    .type_by_id(row.header.type_id)
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "row references unknown TypeId"))?;
                if td.name != tn {
                    return Err(ElmdbError::new(
                        ErrorCode::EndpointMismatch,
                        format!("entity '{ext_id}' has type '{}', not '{tn}'", td.name),
                    ));
                }
            }
            schema.indexes.iter().find(|i| i.type_id == row.header.type_id && i.name == short_name).ok_or_else(
                || {
                    if schema.indexes.iter().any(|i| i.name == short_name || i.name == index_name) {
                        ElmdbError::new(ErrorCode::EndpointMismatch, "entity type does not match vector index")
                    } else {
                        ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index '{index_name}'"))
                    }
                },
            )?
        };
        let IndexKind::Vector { dims, .. } = &def.kind else {
            return Err(ElmdbError::new(
                ErrorCode::InvalidArgument,
                format!("index '{index_name}' is not a vector index"),
            ));
        };
        for c in chunks {
            validate_vector(c, *dims)?;
        }

        let index_id = def.id;
        let db = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
        let mut meta = load_meta_or_init(txn, db, def)?;
        let old_chunks = list_live_chunks_for_entity(txn, db, entity)?;

        for (chunk_idx, vec) in chunks.iter().enumerate() {
            let chunk = chunk_idx as u32;
            let vec_gen = meta.next_vec_gen;
            meta.next_vec_gen = meta
                .next_vec_gen
                .checked_add(1)
                .ok_or_else(|| ElmdbError::new(ErrorCode::StorageFull, "vector generation counter exhausted"))?;

            txn.put(dbs.embeddings, &primary_emb_key(index_id, entity, chunk), &encode_primary_emb(vec_gen, vec))?;

            let lmk = live_map_key(entity, chunk);
            if let Some(old_raw) = txn.get(db, &lmk)? {
                let old_map = LiveMapping::decode(&old_raw)?;
                if old_map.node_id.is_some() {
                    meta.live_nodes = meta.live_nodes.saturating_sub(1);
                    meta.dead_nodes = meta.dead_nodes.saturating_add(1);
                }
            }
            txn.put(db, &lmk, &LiveMapping { node_id: None, vec_gen }.encode())?;

            let pk = pending_key(entity, chunk);
            let existed_pending = txn.get(db, &pk)?.is_some();
            txn.put(db, &pk, &PendingUpsert(vec_gen).encode())?;
            if !existed_pending {
                meta.pending_count = meta.pending_count.saturating_add(1);
            }
        }

        let new_len = chunks.len() as u32;
        for (old_chunk, old_map) in old_chunks {
            if old_chunk >= new_len {
                remove_single_chunk(txn, dbs, db, (index_id, entity, old_chunk), old_map, &mut meta, true)?;
            }
        }

        txn.put(db, &[TAG_META], &meta.encode())?;
        Ok((
            index_id,
            BackpressureHint {
                pending_count: meta.pending_count,
                backpressure: meta.pending_count > PENDING_BACKPRESSURE_THRESHOLD,
            },
        ))
    })?;
    Ok((index_id, hint, mr))
}

/// Removes all embeddings for `entity` in `index_id` cleanly (both primary and derived).
pub fn delete_entity_embeddings<S: KvStore, C: Clock>(
    engine: &Engine<S, C>,
    index_id: IndexId,
    entity: EntityKey,
) -> Result<()> {
    engine.run_maintenance_write(|txn, schema, dbs| {
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        if !matches!(def.kind, IndexKind::Vector { .. }) {
            return Err(ElmdbError::new(ErrorCode::InvalidArgument, "index is not a Vector index"));
        }
        let db = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
        remove_all_chunks_for_entity(txn, dbs, db, def, entity, true)
    })?;
    Ok(())
}

fn list_live_chunks_for_entity<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    entity: EntityKey,
) -> Result<Vec<(u32, LiveMapping)>> {
    let mut prefix = [0u8; 9];
    prefix[0] = TAG_LIVE_MAP;
    prefix[1..9].copy_from_slice(&entity.to_be_bytes());
    let mut cur = txn.cursor(db)?;
    let mut out = Vec::new();
    let mut step = cur.seek_ge(&prefix)?;
    while let Some((k, v)) = step {
        if k.len() != 13 || !k.starts_with(&prefix) {
            break;
        }
        let chunk = u32::from_be_bytes(k[9..13].try_into().expect("4"));
        out.push((chunk, LiveMapping::decode(&v)?));
        step = cur.next()?;
    }
    Ok(out)
}

fn remove_single_chunk<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    db: SubDbHandle,
    target: (IndexId, EntityKey, u32),
    old_map: LiveMapping,
    meta: &mut HnswMeta,
    delete_primary: bool,
) -> Result<()> {
    let (index_id, entity, chunk) = target;
    if delete_primary {
        txn.del(dbs.embeddings, &primary_emb_key(index_id, entity, chunk))?;
    }
    txn.del(db, &live_map_key(entity, chunk))?;
    if old_map.node_id.is_some() {
        meta.live_nodes = meta.live_nodes.saturating_sub(1);
        meta.dead_nodes = meta.dead_nodes.saturating_add(1);
    }
    let pk = pending_key(entity, chunk);
    if txn.del(db, &pk)? {
        meta.pending_count = meta.pending_count.saturating_sub(1);
    }
    Ok(())
}

fn remove_all_chunks_for_entity<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    db: SubDbHandle,
    def: &IndexDef,
    entity: EntityKey,
    delete_primary: bool,
) -> Result<()> {
    let chunks = list_live_chunks_for_entity(txn, db, entity)?;
    let mut meta = load_meta_or_init(txn, db, def)?;
    let mut touched = false;
    for (chunk, map) in chunks {
        remove_single_chunk(txn, dbs, db, (def.id, entity, chunk), map, &mut meta, delete_primary)?;
        touched = true;
    }
    if delete_primary {
        // Also purge any primary embeddings preserved while entity was trashed!
        let mut prefix = [0u8; 12];
        prefix[0..4].copy_from_slice(&def.id.0.to_be_bytes());
        prefix[4..12].copy_from_slice(&entity.to_be_bytes());
        let mut to_del = Vec::new();
        {
            let mut cur = txn.cursor(dbs.embeddings)?;
            let mut step = cur.seek_ge(&prefix)?;
            while let Some((k, _)) = step {
                if k.len() != 16 || !k.starts_with(&prefix) {
                    break;
                }
                to_del.push(k.to_vec());
                step = cur.next()?;
            }
        }
        for k in to_del {
            txn.del(dbs.embeddings, &k)?;
        }
    }
    if touched {
        txn.put(db, &[TAG_META], &meta.encode())?;
    }
    Ok(())
}

/// Re-enqueues preserved primary embeddings for a restored entity back into `TAG_LIVE_MAP` + `TAG_PENDING`.
fn restore_chunks_for_entity<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    db: SubDbHandle,
    def: &IndexDef,
    entity: EntityKey,
) -> Result<()> {
    let mut meta = load_meta_or_init(txn, db, def)?;
    let dims = meta.dims as usize;
    let mut prefix = [0u8; 12];
    prefix[0..4].copy_from_slice(&def.id.0.to_be_bytes());
    prefix[4..12].copy_from_slice(&entity.to_be_bytes());
    let mut restored: Vec<(u32, Vec<f32>)> = Vec::new();
    {
        let mut cur = txn.cursor(dbs.embeddings)?;
        let mut step = cur.seek_ge(&prefix)?;
        while let Some((k, v)) = step {
            if k.len() != 16 || !k.starts_with(&prefix) {
                break;
            }
            let chunk = u32::from_be_bytes(k[12..16].try_into().expect("4"));
            let (_, vec) = decode_primary_emb(&v, dims)?;
            restored.push((chunk, vec));
            step = cur.next()?;
        }
    }
    if restored.is_empty() {
        return Ok(());
    }
    for (chunk, vec) in restored {
        let vec_gen = meta.next_vec_gen;
        meta.next_vec_gen = meta
            .next_vec_gen
            .checked_add(1)
            .ok_or_else(|| ElmdbError::new(ErrorCode::StorageFull, "vector generation counter exhausted"))?;
        txn.put(dbs.embeddings, &primary_emb_key(def.id, entity, chunk), &encode_primary_emb(vec_gen, &vec))?;
        txn.put(db, &live_map_key(entity, chunk), &LiveMapping { node_id: None, vec_gen }.encode())?;
        let pk = pending_key(entity, chunk);
        let existed = txn.get(db, &pk)?.is_some();
        txn.put(db, &pk, &PendingUpsert(vec_gen).encode())?;
        if !existed {
            meta.pending_count = meta.pending_count.saturating_add(1);
        }
    }
    txn.put(db, &[TAG_META], &meta.encode())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// HNSW Insertion & Search Algorithms
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct DistNode {
    dist: f32,
    id: u32,
}

impl PartialEq for DistNode {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for DistNode {}

/// Max-heap ordering (largest distance at top, used for bounded `ef` result set).
impl PartialOrd for DistNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for DistNode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist.total_cmp(&other.dist).then_with(|| self.id.cmp(&other.id))
    }
}

/// Min-heap ordering (smallest distance at top, used for candidate exploration queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MinDistNode(DistNode);

impl PartialOrd for MinDistNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MinDistNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.dist.total_cmp(&self.0.dist).then_with(|| other.0.id.cmp(&self.0.id))
    }
}

fn load_node<R: KvRead>(txn: &R, db: SubDbHandle, id: u32, dims: usize) -> Result<PackedHnswNode> {
    let raw = txn
        .get(db, &node_key(id))?
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing hnsw node {id}")))?;
    PackedHnswNode::decode(&raw, dims)
}

#[inline]
fn load_node_raw<'a, R: KvRead>(txn: &'a R, db: SubDbHandle, id: u32) -> Result<KvBytes<'a>> {
    txn.get(db, &node_key(id))?.ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing hnsw node {id}")))
}

fn greedy_search_layer<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    mut curr_id: u32,
    mut curr_dist: f32,
    layer: usize,
) -> Result<(u32, f32)> {
    let dims = q.dims();
    loop {
        let node_raw = load_node_raw(txn, db, curr_id)?;
        let node = BorrowedHnswNode::decode(&node_raw, dims)?;
        let mut improved = false;
        for nid in node.layer_neighbors(layer) {
            let n_raw = load_node_raw(txn, db, nid)?;
            let n = BorrowedHnswNode::decode(&n_raw, dims)?;
            let d = cosine_distance_prepared_vs_quant_ref(q, n.vec);
            if d < curr_dist {
                curr_dist = d;
                curr_id = nid;
                improved = true;
            }
        }
        if !improved {
            return Ok((curr_id, curr_dist));
        }
    }
}

fn search_layer_beam<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    entry_id: u32,
    ef: usize,
    layer: usize,
) -> Result<Vec<DistNode>> {
    let dims = q.dims();
    let ef = ef.max(1);
    let ep_raw = load_node_raw(txn, db, entry_id)?;
    let ep_node = BorrowedHnswNode::decode(&ep_raw, dims)?;
    let ep_dist = cosine_distance_prepared_vs_quant_ref(q, ep_node.vec);

    let mut visited: FxHashSet<u32> = FxHashSet::default();
    visited.insert(entry_id);

    let mut candidates: BinaryHeap<MinDistNode> = BinaryHeap::new();
    let mut results: BinaryHeap<DistNode> = BinaryHeap::new();
    let ep = DistNode { dist: ep_dist, id: entry_id };
    candidates.push(MinDistNode(ep));
    results.push(ep);

    while let Some(MinDistNode(curr)) = candidates.pop() {
        let worst = results.peek().map_or(f32::INFINITY, |r| r.dist);
        if curr.dist > worst && results.len() >= ef {
            break;
        }
        let node_raw = load_node_raw(txn, db, curr.id)?;
        let node = BorrowedHnswNode::decode(&node_raw, dims)?;
        for nid in node.layer_neighbors(layer) {
            if !visited.insert(nid) {
                continue;
            }
            let n_raw = load_node_raw(txn, db, nid)?;
            let n = BorrowedHnswNode::decode(&n_raw, dims)?;
            let d = cosine_distance_prepared_vs_quant_ref(q, n.vec);
            let worst_now = results.peek().map_or(f32::INFINITY, |r| r.dist);
            if d < worst_now || results.len() < ef {
                let dn = DistNode { dist: d, id: nid };
                candidates.push(MinDistNode(dn));
                results.push(dn);
                if results.len() > ef {
                    results.pop();
                }
            }
        }
    }

    let mut out = results.into_vec();
    out.sort_by(|a, b| a.dist.total_cmp(&b.dist).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// Layer-0 HNSW beam search with **ACORN-style predicate-aware 2-hop expansion**, selectivity-adaptive
/// beam sizing, and inline tombstone & entity-dedup filtering:
/// - Traverses tombstoned and predicate-unmatched nodes transparently as graph bridges (bounded by
///   `max_visits`) AND performs bounded 2-hop Layer-0 expansion through unmatched/tombstoned nodes,
///   pre-filtering 2-hop neighbors by their 8-byte `EntityKey` header before touching vector bytes!
/// - Counts ONLY live, candidate-matching nodes (and, when `best_chunk_per_entity` is true, distinct
///   `EntityKey`s!) toward `ef` and `worst` termination so a single multi-chunk document can never
///   monopolize the HNSW beam!
#[inline]
fn acorn_two_hop_caps(ef: usize, max_visits: usize) -> (usize, usize, usize) {
    let max_visits = max_visits.max(ef.saturating_mul(32)).max(4096);
    let max_two_hop = max_visits / 2;
    let max_two_hop_probes = max_visits.saturating_mul(2);
    (max_visits, max_two_hop, max_two_hop_probes)
}

#[allow(clippy::too_many_arguments)]
fn search_layer_beam_filtered<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    entry_id: u32,
    ef: usize,
    max_visits: usize,
    allowed: Option<&FxHashSet<EntityKey>>,
    best_chunk_per_entity: bool,
    enable_two_hop: bool,
) -> Result<Vec<(EntityKey, u32, f32)>> {
    let ef = ef.max(1);
    let (max_visits, max_two_hop, max_two_hop_probes) = acorn_two_hop_caps(ef, max_visits);
    search_layer_beam_filtered_with_caps(
        txn,
        db,
        q,
        entry_id,
        ef,
        max_visits,
        max_two_hop,
        max_two_hop_probes,
        allowed,
        best_chunk_per_entity,
        enable_two_hop,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_layer_beam_filtered_with_caps<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    entry_id: u32,
    ef: usize,
    max_visits: usize,
    max_two_hop: usize,
    max_two_hop_probes: usize,
    allowed: Option<&FxHashSet<EntityKey>>,
    best_chunk_per_entity: bool,
    enable_two_hop: bool,
) -> Result<Vec<(EntityKey, u32, f32)>> {
    let dims = q.dims();
    let ef = ef.max(1);

    let ep_raw = load_node_raw(txn, db, entry_id)?;
    let ep_node = BorrowedHnswNode::decode(&ep_raw, dims)?;
    let ep_dist = cosine_distance_prepared_vs_quant_ref(q, ep_node.vec);

    let mut visited: FxHashSet<u32> = FxHashSet::default();
    visited.insert(entry_id);

    let mut candidates: BinaryHeap<MinDistNode> = BinaryHeap::new();
    let mut results: BinaryHeap<DistNode> = BinaryHeap::new();
    let mut accepted: FxHashMap<u32, (EntityKey, u32, f32)> = FxHashMap::default();
    // When `best_chunk_per_entity` is true, tracks `(node_id, chunk_id, best_dist)` per distinct live EntityKey.
    let mut best_by_entity: FxHashMap<EntityKey, (u32, u32, f32)> = FxHashMap::default();

    let prune_stale_top = |results: &mut BinaryHeap<DistNode>,
                           accepted: &FxHashMap<u32, (EntityKey, u32, f32)>,
                           best_by_entity: &FxHashMap<EntityKey, (u32, u32, f32)>| {
        if !best_chunk_per_entity {
            return;
        }
        while let Some(top) = results.peek() {
            let is_current = accepted
                .get(&top.id)
                .and_then(|&(ek, _, _)| best_by_entity.get(&ek))
                .is_some_and(|&(best_id, _, _)| best_id == top.id);
            if is_current {
                break;
            }
            results.pop();
        }
    };

    let is_live = |node: &BorrowedHnswNode<'_>| -> Result<bool> {
        let Some(lm_raw) = txn.get(db, &live_map_key(node.entity, node.chunk))? else {
            return Ok(false);
        };
        let lm = LiveMapping::decode(&lm_raw)?;
        Ok(lm.vec_gen == node.vec_gen)
    };

    let admit_live_match = |nid: u32,
                            entity: EntityKey,
                            chunk: u32,
                            d: f32,
                            results: &mut BinaryHeap<DistNode>,
                            accepted: &mut FxHashMap<u32, (EntityKey, u32, f32)>,
                            best_by_entity: &mut FxHashMap<EntityKey, (u32, u32, f32)>| {
        let dn = DistNode { dist: d, id: nid };
        if best_chunk_per_entity {
            if let Some(&(prev_nid, prev_chunk, prev_dist)) = best_by_entity.get(&entity) {
                let better_tie = d.to_bits() == prev_dist.to_bits()
                    // At most one live node per `(entity, chunk)` exists in `TAG_LIVE_MAP`, so `chunk == prev_chunk` is unreachable.
                    // mutant-skip: replace < with <= in search_layer_beam_filtered_with_caps
                    && chunk < prev_chunk;
                if d < prev_dist || better_tie {
                    accepted.remove(&prev_nid);
                    accepted.insert(nid, (entity, chunk, d));
                    best_by_entity.insert(entity, (nid, chunk, d));
                    results.push(dn);
                }
            } else {
                accepted.insert(nid, (entity, chunk, d));
                best_by_entity.insert(entity, (nid, chunk, d));
                results.push(dn);
                if best_by_entity.len() > ef {
                    prune_stale_top(results, accepted, best_by_entity);
                    if let Some(evicted) = results.pop()
                        && let Some((ev_ek, _, _)) = accepted.remove(&evicted.id)
                    {
                        best_by_entity.remove(&ev_ek);
                    }
                }
            }
        } else {
            results.push(dn);
            accepted.insert(nid, (entity, chunk, d));
            if results.len() > ef
                && let Some(evicted) = results.pop()
            {
                accepted.remove(&evicted.id);
            }
        }
    };

    let ep = DistNode { dist: ep_dist, id: entry_id };
    candidates.push(MinDistNode(ep));
    if allowed.is_none_or(|set| set.contains(&ep_node.entity)) && is_live(&ep_node)? {
        admit_live_match(
            entry_id,
            ep_node.entity,
            ep_node.chunk,
            ep_dist,
            &mut results,
            &mut accepted,
            &mut best_by_entity,
        );
    }

    let mut two_hop_expansions = 0usize;
    let mut two_hop_probes = 0usize;

    while let Some(MinDistNode(curr)) = candidates.pop() {
        prune_stale_top(&mut results, &accepted, &best_by_entity);
        let result_count = if best_chunk_per_entity { best_by_entity.len() } else { results.len() };
        let worst = results.peek().map_or(f32::INFINITY, |r| r.dist);
        if result_count >= ef && curr.dist > worst {
            break;
        }
        if visited.len() >= max_visits {
            break;
        }
        let node_raw = load_node_raw(txn, db, curr.id)?;
        let node = BorrowedHnswNode::decode(&node_raw, dims)?;
        for nid in node.layer0_neighbors() {
            if !visited.insert(nid) {
                continue;
            }
            let n_raw = load_node_raw(txn, db, nid)?;
            let n = BorrowedHnswNode::decode(&n_raw, dims)?;
            let d = cosine_distance_prepared_vs_quant_ref(q, n.vec);
            prune_stale_top(&mut results, &accepted, &best_by_entity);
            let cur_count = if best_chunk_per_entity { best_by_entity.len() } else { results.len() };
            let worst_now = results.peek().map_or(f32::INFINITY, |r| r.dist);
            // mutant-skip: replace < with <= in search_layer_beam_filtered_with_caps
            // Beam tie-breaking on exact boundary `cur_count == ef` or `d == worst_now`; `admit_live_match` enforces `<= ef` and exact tie-breaking.
            let in_beam = cur_count < ef || d < worst_now;
            let pred_match = allowed.is_none_or(|set| set.contains(&n.entity));
            let live_match = pred_match && is_live(&n)?;

            if in_beam {
                candidates.push(MinDistNode(DistNode { dist: d, id: nid }));
                if live_match {
                    admit_live_match(nid, n.entity, n.chunk, d, &mut results, &mut accepted, &mut best_by_entity);
                }
            }

            // ACORN-style bounded 2-hop Layer-0 expansion: when a 1-hop neighbor is filtered out or
            // tombstoned under low effective selectivity, inspect its Layer-0 neighbors by 8-byte
            // `EntityKey` header first and score only predicate-matching 2-hop nodes so filtered
            // bridges never trap the beam in a local minimum!
            if enable_two_hop && !live_match && two_hop_expansions < max_two_hop {
                two_hop_expansions += 1;
                for nid2 in n.layer0_neighbors() {
                    if visited.len() >= max_visits || two_hop_probes >= max_two_hop_probes {
                        break;
                    }
                    if visited.contains(&nid2) {
                        continue;
                    }
                    two_hop_probes += 1;
                    let raw2 = txn
                        .get(db, &node_key(nid2))?
                        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing hnsw node {nid2}")))?;
                    let ek2 = peek_node_entity(&raw2)?;
                    if allowed.is_some_and(|set| !set.contains(&ek2)) {
                        continue;
                    }
                    let n2 = BorrowedHnswNode::decode(&raw2, dims)?;
                    if !is_live(&n2)? {
                        continue;
                    }
                    visited.insert(nid2);
                    let d2 = cosine_distance_prepared_vs_quant_ref(q, n2.vec);
                    prune_stale_top(&mut results, &accepted, &best_by_entity);
                    let c2 = if best_chunk_per_entity { best_by_entity.len() } else { results.len() };
                    let w2 = results.peek().map_or(f32::INFINITY, |r| r.dist);
                    // mutant-skip: replace < with <= in search_layer_beam_filtered_with_caps
                    // Beam tie-breaking on exact boundary `c2 == ef` or `d2 == w2`; `admit_live_match` enforces `<= ef` and exact tie-breaking.
                    if c2 < ef || d2 < w2 {
                        candidates.push(MinDistNode(DistNode { dist: d2, id: nid2 }));
                        admit_live_match(
                            nid2,
                            n2.entity,
                            n2.chunk,
                            d2,
                            &mut results,
                            &mut accepted,
                            &mut best_by_entity,
                        );
                    }
                }
            }

            if visited.len() >= max_visits {
                break;
            }
        }
    }

    let mut out: Vec<(EntityKey, u32, f32)> = if best_chunk_per_entity {
        best_by_entity.into_iter().map(|(ek, (_, chunk, dist))| (ek, chunk, dist)).collect()
    } else {
        results.into_vec().into_iter().filter_map(|dn| accepted.get(&dn.id).copied()).collect()
    };
    out.sort_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(&b.0)).then_with(|| a.1.cmp(&b.1)));
    Ok(out)
}

/// Standard HNSW diversity heuristic (`SELECT-NEIGHBORS-HEURISTIC`) using zero-copy borrowed nodes
/// and pure-integer SQ8/SQ4 pairwise kernels to prevent hub collapse and accelerate graph builds.
fn select_neighbors_heuristic<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    dims: usize,
    candidates: &[DistNode],
    max_conn: usize,
) -> Result<Vec<u32>> {
    let mut selected: Vec<(u32, KvBytes<'_>)> = Vec::with_capacity(max_conn);
    let mut pruned: Vec<u32> = Vec::new();
    for cand in candidates {
        if selected.len() >= max_conn {
            break;
        }
        let craw = load_node_raw(txn, db, cand.id)?;
        let cvec = BorrowedHnswNode::decode_vec_ref(&craw, dims)?;
        let mut closer_to_selected = false;
        for (_, sraw) in &selected {
            let svec = BorrowedHnswNode::decode_vec_ref(sraw, dims)?;
            if crate::quant::cosine_distance_quant_ref(cvec, svec) < cand.dist {
                closer_to_selected = true;
                break;
            }
        }
        if !closer_to_selected {
            selected.push((cand.id, craw));
        } else {
            pruned.push(cand.id);
        }
    }
    let mut out: Vec<u32> = selected.into_iter().map(|(id, _)| id).collect();
    for pid in pruned {
        if out.len() >= max_conn {
            break;
        }
        out.push(pid);
    }
    Ok(out)
}

fn insert_hnsw_node<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    meta: &mut HnswMeta,
    entity: EntityKey,
    chunk: u32,
    vec_gen: u64,
    f32_vec: &[f32],
) -> Result<u32> {
    let dims = meta.dims as usize;
    let new_id = meta.next_node_id;
    meta.next_node_id = meta
        .next_node_id
        .checked_add(1)
        .ok_or_else(|| ElmdbError::new(ErrorCode::StorageFull, "HNSW NodeId u32 space exhausted; compact required"))?;
    let level = deterministic_level(meta.seed, entity, chunk);
    let quant_vec = QuantVec::from_f32(f32_vec, meta.quantization);
    let mut neighbors: Vec<Vec<u32>> = vec![Vec::new(); (level as usize) + 1];

    let Some(ep_id) = meta.entry_point else {
        // First node in graph!
        let node = PackedHnswNode { entity, chunk, vec_gen, level, vec: quant_vec, neighbors };
        txn.put(db, &node_key(new_id), &node.encode())?;
        meta.entry_point = Some(new_id);
        meta.max_level = level;
        meta.live_nodes = meta.live_nodes.saturating_add(1);
        return Ok(new_id);
    };

    let q = PreparedQuery::new(f32_vec);
    let mut curr_id = ep_id;
    let mut curr_dist = {
        let ep_raw = load_node_raw(txn, db, ep_id)?;
        let ep_node = BorrowedHnswNode::decode(&ep_raw, dims)?;
        cosine_distance_prepared_vs_quant_ref(&q, ep_node.vec)
    };

    // Phase 1: Greedy descent from `max_level` down to `level + 1`.
    // Phase 1 is an entry-point heuristic; running an extra greedy step at `l = level` still yields a valid HNSW entry point.
    let max_l = meta.max_level as usize;
    // mutant-skip: replace \+ with \* in insert_hnsw_node
    for l in ((level as usize) + 1..=max_l).rev() {
        let (nid, nd) = greedy_search_layer(txn, db, &q, curr_id, curr_dist, l)?;
        curr_id = nid;
        curr_dist = nd;
    }

    // Phase 2: Beam search & bidirectional wiring from `min(level, max_level)` down to 0.
    let top_connect = (level as usize).min(max_l);
    let mut to_link: Vec<(usize, Vec<u32>)> = Vec::with_capacity(top_connect + 1);
    for l in (0..=top_connect).rev() {
        let cands = search_layer_beam(txn, db, &q, curr_id, HNSW_EF_CONSTRUCTION, l)?;
        if let Some(best) = cands.first() {
            curr_id = best.id;
        }
        let max_conn = if l == 0 { HNSW_M0 } else { HNSW_M };
        let chosen = select_neighbors_heuristic(txn, db, dims, &cands, max_conn)?;
        neighbors[l] = chosen.clone();
        to_link.push((l, chosen));
    }

    // Store new node BEFORE updating back-links so neighbor pruning can load `new_id`.
    let new_node = PackedHnswNode { entity, chunk, vec_gen, level, vec: quant_vec, neighbors };
    txn.put(db, &node_key(new_id), &new_node.encode())?;

    // Wire reciprocal edges and prune any neighbor exceeding `max_conn`.
    for (l, chosen) in to_link {
        let max_conn = if l == 0 { HNSW_M0 } else { HNSW_M };
        for nb_id in chosen {
            let mut nb = load_node(txn, db, nb_id, dims)?;
            if nb.neighbors.len() <= l {
                continue;
            }
            if !nb.neighbors[l].contains(&new_id) {
                nb.neighbors[l].push(new_id);
                // Running the diversity heuristic at exact `max_conn` still produces a valid degree-capped neighbor list.
                // mutant-skip: replace > with >= in insert_hnsw_node
                if nb.neighbors[l].len() > max_conn {
                    let mut scored: Vec<DistNode> = Vec::with_capacity(nb.neighbors[l].len());
                    for &cid in &nb.neighbors[l] {
                        let cn_raw = load_node_raw(txn, db, cid)?;
                        let cn = BorrowedHnswNode::decode(&cn_raw, dims)?;
                        let d = cosine_distance_owned_vs_ref(&nb.vec, cn.vec);
                        scored.push(DistNode { dist: d, id: cid });
                    }
                    scored.sort_by(|a, b| a.dist.total_cmp(&b.dist).then_with(|| a.id.cmp(&b.id)));
                    nb.neighbors[l] = select_neighbors_heuristic(txn, db, dims, &scored, max_conn)?;
                }
                txn.put(db, &node_key(nb_id), &nb.encode())?;
            }
        }
    }

    if level > meta.max_level {
        meta.entry_point = Some(new_id);
        meta.max_level = level;
    }
    meta.live_nodes = meta.live_nodes.saturating_add(1);
    Ok(new_id)
}

// ---------------------------------------------------------------------------
// Bounded-Batch Drain, Flush, and Ping-Pong Compaction
// ---------------------------------------------------------------------------

/// Result of one bounded `drain_pending_batch` step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainResult {
    pub processed: usize,
    pub needs_compaction: bool,
}

/// Drains up to `batch_size` (default `DEFAULT_DRAIN_BATCH = 48`) entries from `TAG_PENDING`
/// into the HNSW graph in **one strictly bounded commit** so interactive writes are never starved.
/// Does NOT synchronously run full-index compaction inside this commit; inspect `needs_compaction`
/// or call `compact_now` / `flush` separately!
pub fn drain_pending_batch<S: KvStore, C: Clock>(
    engine: &Engine<S, C>,
    index_id: IndexId,
    batch_size: usize,
) -> Result<DrainResult> {
    Ok(drain_pending_batch_with_receipt(engine, index_id, batch_size)?.0)
}

/// Like `drain_pending_batch`, also returning `Some(maint_receipt)` whenever a
/// maintenance write actually committed (returning `None` without bumping `maint_seq` on 0-work races!).
pub fn drain_pending_batch_with_receipt<S: KvStore, C: Clock>(
    engine: &Engine<S, C>,
    index_id: IndexId,
    batch_size: usize,
) -> Result<(DrainResult, Option<MaintReceipt>)> {
    // Fast RO pre-check validating IndexKind::Vector and inspecting both pending queue and compaction state.
    {
        let (ro, schema) = engine.begin_read_pinned()?;
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        if !matches!(def.kind, IndexKind::Vector { .. }) {
            return Err(ElmdbError::new(ErrorCode::InvalidArgument, "index is not a Vector index"));
        }
        let Some(db) = ro.open_subdb_existing(&def.tree_name(), DbFlags::DEFAULT)? else {
            return Ok((DrainResult { processed: 0, needs_compaction: false }, None));
        };
        let meta = load_meta_or_init(&ro, db, def)?;
        if batch_size == 0 {
            return Ok((DrainResult { processed: 0, needs_compaction: meta.should_compact() }, None));
        }
        let mut cur = ro.cursor(db)?;
        let has_pending = cur.seek_ge(&[TAG_PENDING])?.is_some_and(|(k, _)| k.first() == Some(&TAG_PENDING));
        if !has_pending {
            return Ok((DrainResult { processed: 0, needs_compaction: meta.should_compact() }, None));
        }
    }
    let limit = batch_size;

    let mut empty_needs_compaction = false;
    let committed = engine.run_maintenance_write_opt(|txn, schema, dbs| {
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        let db = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
        let (res, did_work) = drain_pending_in_txn(txn, dbs, def, db, limit)?;
        if !did_work {
            // Concurrent drainer already emptied `TAG_PENDING`: abort cleanly without bumping `maint_seq`.
            empty_needs_compaction = res.needs_compaction;
            return Ok(None);
        }
        Ok(Some(res))
    })?;
    match committed {
        Some((result, mr)) => Ok((result, Some(mr))),
        None => Ok((DrainResult { processed: 0, needs_compaction: empty_needs_compaction }, None)),
    }
}

/// Drains up to `limit` pending vector entries into the HNSW graph inside any caller-owned write
/// transaction (`W: KvMut`). Returns `(DrainResult, did_work)`.
pub fn drain_pending_in_txn<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    def: &IndexDef,
    db: SubDbHandle,
    limit: usize,
) -> Result<(DrainResult, bool)> {
    let mut meta = load_meta_or_init(txn, db, def)?;
    if limit == 0 {
        return Ok((DrainResult { processed: 0, needs_compaction: meta.should_compact() }, false));
    }

    let mut items: Vec<(EntityKey, u32, PendingUpsert)> = Vec::with_capacity(limit.min(128));
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&[TAG_PENDING])?;
        while let Some((k, v)) = step {
            if k.first() != Some(&TAG_PENDING) {
                break;
            }
            if k.len() != 13 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt vec_pending key"));
            }
            let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
            let chunk = u32::from_be_bytes(k[9..13].try_into().expect("4"));
            items.push((ek, chunk, PendingUpsert::decode(&v)?));
            if items.len() >= limit {
                break;
            }
            step = cur.next()?;
        }
    }
    if items.is_empty() {
        return Ok((DrainResult { processed: 0, needs_compaction: meta.should_compact() }, false));
    }

    let dims = meta.dims as usize;
    for &(ek, chunk, PendingUpsert(gen_id)) in &items {
        let pk = pending_key(ek, chunk);
        if txn.del(db, &pk)? {
            meta.pending_count = meta.pending_count.saturating_sub(1);
        }
        let lmk = live_map_key(ek, chunk);
        let Some(lm_raw) = txn.get(db, &lmk)? else {
            continue;
        };
        let lm = LiveMapping::decode(&lm_raw)?;
        if lm.vec_gen != gen_id || lm.node_id.is_some() {
            continue;
        }
        let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(def.id, ek, chunk))? else {
            continue;
        };
        let (emb_gen, vec) = decode_primary_emb(&emb_raw, dims)?;
        if emb_gen != gen_id {
            continue;
        }
        let node_id = insert_hnsw_node(txn, db, &mut meta, ek, chunk, gen_id, &vec)?;
        txn.put(db, &lmk, &LiveMapping { node_id: Some(node_id), vec_gen: gen_id }.encode())?;
    }

    txn.put(db, &[TAG_META], &meta.encode())?;
    Ok((DrainResult { processed: items.len(), needs_compaction: meta.should_compact() }, true))
}

/// Drains ALL pending vectors in bounded `DEFAULT_DRAIN_BATCH` commits and compacts via ping-pong
/// slot swap if the tombstone ratio exceeds 25% (> 1,024 total nodes) — including delete-only workloads!
pub fn flush<S: KvStore, C: Clock>(engine: &Engine<S, C>, index_id: IndexId) -> Result<usize> {
    let mut total = 0usize;
    let should_compact = loop {
        let res = drain_pending_batch(engine, index_id, DEFAULT_DRAIN_BATCH)?;
        total += res.processed;
        if res.processed == 0 {
            break res.needs_compaction;
        }
    };
    if should_compact {
        let _ = compact_now(engine, index_id)?;
    }
    Ok(total)
}

/// Ping-pong compacts a vector index into a fresh staging `SubDbSlot` drawn from `SubDbPool`,
/// rebuilding only live vectors (dropping all tombstoned `dead_nodes` and reclaiming `NodeId`s!),
/// atomically swapping the active slot in `meta`, and truncating the retired slot in O(1)!
pub fn compact_now<S: KvStore, C: Clock>(engine: &Engine<S, C>, index_id: IndexId) -> Result<VectorStats> {
    Ok(compact_now_with_receipt(engine, index_id)?.0)
}

/// Like `compact_now`, also returning the atomic `MaintReceipt` captured inside the slot-swap txn.
pub fn compact_now_with_receipt<S: KvStore, C: Clock>(
    engine: &Engine<S, C>,
    index_id: IndexId,
) -> Result<(VectorStats, MaintReceipt)> {
    engine.swap_index_tree(index_id, |txn, schema, dbs, old_db, staging_db| {
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        let old_meta = load_meta_or_init(txn, old_db, def)?;
        let mut new_meta = HnswMeta::new(old_meta.dims, old_meta.quantization, old_meta.seed);
        new_meta.next_vec_gen = old_meta.next_vec_gen;

        // Collect all live `(entity, chunk, vec_gen)` entries from `old_db`'s `TAG_LIVE_MAP`.
        let mut live_entries: Vec<(EntityKey, u32, u64)> = Vec::new();
        {
            let mut cur = txn.cursor(old_db)?;
            let mut step = cur.seek_ge(&[TAG_LIVE_MAP])?;
            while let Some((k, v)) = step {
                if k.first() != Some(&TAG_LIVE_MAP) {
                    break;
                }
                if k.len() != 13 {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt live_map key during compact"));
                }
                let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
                let chunk = u32::from_be_bytes(k[9..13].try_into().expect("4"));
                let lm = LiveMapping::decode(&v)?;
                live_entries.push((ek, chunk, lm.vec_gen));
                step = cur.next()?;
            }
        }

        let dims = new_meta.dims as usize;
        for (ek, chunk, vec_gen) in live_entries {
            let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(index_id, ek, chunk))? else {
                continue;
            };
            let (emb_gen, vec) = decode_primary_emb(&emb_raw, dims)?;
            if emb_gen != vec_gen {
                continue;
            }
            let node_id = insert_hnsw_node(txn, staging_db, &mut new_meta, ek, chunk, vec_gen, &vec)?;
            txn.put(staging_db, &live_map_key(ek, chunk), &LiveMapping { node_id: Some(node_id), vec_gen }.encode())?;
        }
        txn.put(staging_db, &[TAG_META], &new_meta.encode())?;

        Ok(VectorStats {
            dims: new_meta.dims,
            quantization: new_meta.quantization,
            live_nodes: new_meta.live_nodes,
            dead_nodes: new_meta.dead_nodes,
            pending_count: new_meta.pending_count,
            needs_compaction: new_meta.should_compact(),
        })
    })
}

/// O(1) health telemetry snapshot for a vector index (read directly from `TAG_META`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorHealth {
    pub live_nodes: u64,
    pub dead_nodes: u64,
    pub pending_count: u64,
    pub tombstone_ratio: f64,
    pub needs_compaction: bool,
}

/// Reads O(1) health metrics for a vector index inside an existing read transaction.
pub fn vector_health_in_txn<R: KvRead>(txn: &R, db: SubDbHandle, def: &IndexDef) -> Result<VectorHealth> {
    let meta = load_meta_or_init(txn, db, def)?;
    let total = meta.live_nodes.saturating_add(meta.dead_nodes);
    let tombstone_ratio = if total == 0 { 0.0 } else { (meta.dead_nodes as f64) / (total as f64) };
    Ok(VectorHealth {
        live_nodes: meta.live_nodes,
        dead_nodes: meta.dead_nodes,
        pending_count: meta.pending_count,
        tombstone_ratio,
        needs_compaction: meta.should_compact(),
    })
}

/// Returns current live/dead/pending statistics for a vector index.
pub fn stats<S: KvStore, C: Clock>(engine: &Engine<S, C>, index_id: IndexId) -> Result<VectorStats> {
    let (txn, schema) = engine.begin_read_pinned()?;
    let def = schema
        .index_by_id(index_id)
        .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
    let Some(db) = txn.open_subdb_existing(&def.tree_name(), DbFlags::DEFAULT)? else {
        let IndexKind::Vector { dims, quantization, .. } = &def.kind else {
            return Err(ElmdbError::new(ErrorCode::InvalidArgument, "index is not a Vector index"));
        };
        return Ok(VectorStats {
            dims: *dims,
            quantization: Quantization::parse(quantization)?,
            live_nodes: 0,
            dead_nodes: 0,
            pending_count: 0,
            needs_compaction: false,
        });
    };
    let meta = load_meta_or_init(&txn, db, def)?;
    Ok(VectorStats {
        dims: meta.dims,
        quantization: meta.quantization,
        live_nodes: meta.live_nodes,
        dead_nodes: meta.dead_nodes,
        pending_count: meta.pending_count,
        needs_compaction: meta.should_compact(),
    })
}

// ---------------------------------------------------------------------------
// Generation-Safe Hybrid Vector Query (`search_near` + `search_like`)
// ---------------------------------------------------------------------------

/// Options controlling `search_near`.
#[derive(Debug, Clone, Copy)]
pub struct SearchNearOpts<'a> {
    pub top_k: usize,
    pub candidates: Option<&'a FxHashSet<EntityKey>>,
    pub best_chunk_per_entity: bool,
}

impl<'a> SearchNearOpts<'a> {
    pub fn new(top_k: usize) -> Self {
        Self { top_k, candidates: None, best_chunk_per_entity: true }
    }
}

/// Executes top-`k` cosine similarity search over a vector index with:
/// 1. Exact zero-copy F32 scan fallback when `candidates` has `<= 2048` entities or low-selectivity crossover
/// 2. Selectivity-adaptive ACORN-style HNSW beam search (with bounded 2-hop Layer-0 expansion through
///    predicate-unmatched / tombstoned nodes) + pre-rerank generation & tombstone filter via `TAG_LIVE_MAP`
/// 3. Exact zero-copy F32 scan over `TAG_PENDING` for 100% read-your-writes freshness before drain
/// 4. Exact zero-copy F32 cosine rerank of top candidates directly from `dbs.embeddings`
pub fn search_near<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    def: &IndexDef,
    db: SubDbHandle,
    query: &[f32],
    opts: SearchNearOpts<'_>,
) -> Result<Vec<VectorHit>> {
    let top_k = opts.top_k;
    let candidates = opts.candidates;
    let best_chunk_per_entity = opts.best_chunk_per_entity;
    if top_k == 0 {
        return Ok(Vec::new());
    }
    let meta = load_meta_or_init(txn, db, def)?;
    validate_vector(query, meta.dims)?;
    let dims = meta.dims as usize;
    let q = PreparedQuery::new(query);
    if !q.valid {
        return Ok(Vec::new());
    }

    // Fast path: tight predicate filter (`|allowed| <= 2048`) OR ultra-low selectivity where
    // 2-hop filtered HNSW visits would exceed scanning `allowed` directly!
    if let Some(allowed) = candidates
        && should_exact_scan(allowed.len(), meta.live_nodes)
    {
        return exact_scan_allowed(txn, dbs, db, def.id, &q, allowed, opts);
    }

    let rerank_k = match meta.quantization {
        Quantization::Sq4 => (top_k.saturating_mul(8)).max(96),
        Quantization::Sq8 | Quantization::F16 | Quantization::F32 => (top_k.saturating_mul(4)).max(64),
    };
    let (ef_eff, max_visits, enable_two_hop) =
        compute_filtered_ann_params(meta.live_nodes, meta.dead_nodes, candidates.map(FxHashSet::len), rerank_k);
    let mut pool: FxHashMap<(EntityKey, u32), f32> = FxHashMap::default();

    // 1. HNSW search with zero-copy borrowed nodes + ACORN 2-hop predicate/tombstone bridging!
    if let Some(ep_id) = meta.entry_point {
        let ep_raw = load_node_raw(txn, db, ep_id)?;
        let ep_node = BorrowedHnswNode::decode(&ep_raw, dims)?;
        let mut curr_id = ep_id;
        let mut curr_dist = cosine_distance_prepared_vs_quant_ref(&q, ep_node.vec);
        for l in (1..=meta.max_level as usize).rev() {
            let (nid, nd) = greedy_search_layer(txn, db, &q, curr_id, curr_dist, l)?;
            curr_id = nid;
            curr_dist = nd;
        }
        let beam = search_layer_beam_filtered(
            txn,
            db,
            &q,
            curr_id,
            ef_eff,
            max_visits,
            candidates,
            best_chunk_per_entity,
            enable_two_hop,
        )?;
        for (entity, chunk, dist) in beam {
            pool.entry((entity, chunk))
                .and_modify(|d| {
                    if dist < *d {
                        *d = dist;
                    }
                })
                .or_insert(dist);
        }
    }

    // 2. Exact zero-copy F32 scan of `TAG_PENDING` upserts (100% read-your-writes before background drain!).
    let mut pending_exact: Vec<VectorHit> = Vec::new();
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&[TAG_PENDING])?;
        while let Some((k, v)) = step {
            if k.first() != Some(&TAG_PENDING) {
                break;
            }
            if k.len() != 13 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt pending key"));
            }
            let PendingUpsert(gen_id) = PendingUpsert::decode(&v)?;
            let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
            let chunk = u32::from_be_bytes(k[9..13].try_into().expect("4"));
            if candidates.is_none_or(|set| set.contains(&ek))
                && let Some(lm_raw) = txn.get(db, &live_map_key(ek, chunk))?
            {
                let lm = LiveMapping::decode(&lm_raw)?;
                if lm.vec_gen == gen_id
                    && let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(def.id, ek, chunk))?
                {
                    let (emb_gen, body) = decode_primary_emb_ref(&emb_raw, dims)?;
                    if emb_gen == gen_id {
                        let sim = cosine_similarity_prepared_vs_f32_le(&q, body);
                        pending_exact.push(VectorHit { key: ek, chunk, score: sim });
                        // Remove from HNSW pool so we don't rerank twice.
                        pool.remove(&(ek, chunk));
                    }
                }
            }
            step = cur.next()?;
        }
    }

    // 3. Exact zero-copy F32 rerank of top `rerank_k` HNSW candidates directly from `dbs.embeddings`!
    // When `best_chunk_per_entity == true`, collapse to best chunk per entity BEFORE truncating to `rerank_k`
    // so a single multi-chunk document can never monopolize the rerank budget!
    let mut hnsw_cands: Vec<((EntityKey, u32), f32)> = if best_chunk_per_entity {
        let mut by_entity: FxHashMap<EntityKey, (u32, f32)> = FxHashMap::default();
        for ((ek, chunk), dist) in pool {
            by_entity
                .entry(ek)
                .and_modify(|(bc, bd)| {
                    if dist < *bd || (dist.to_bits() == bd.to_bits() && chunk < *bc) {
                        *bc = chunk;
                        *bd = dist;
                    }
                })
                .or_insert((chunk, dist));
        }
        by_entity.into_iter().map(|(ek, (chunk, dist))| ((ek, chunk), dist)).collect()
    } else {
        pool.into_iter().collect()
    };
    hnsw_cands.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    hnsw_cands.truncate(rerank_k.max(ef_eff.min(128)));

    let mut reranked: Vec<VectorHit> = Vec::with_capacity(hnsw_cands.len() + pending_exact.len());
    for ((ek, chunk), _) in hnsw_cands {
        if let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(def.id, ek, chunk))? {
            let (_, body) = decode_primary_emb_ref(&emb_raw, dims)?;
            let sim = cosine_similarity_prepared_vs_f32_le(&q, body);
            reranked.push(VectorHit { key: ek, chunk, score: sim });
        }
    }
    reranked.extend(pending_exact);

    finalize_hits(reranked, top_k, best_chunk_per_entity)
}

/// Finds entities most similar to an existing entity's primary embedding (chunk 0, excluding self).
pub fn search_like<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    def: &IndexDef,
    db: SubDbHandle,
    seed_entity: EntityKey,
    top_k: usize,
    candidates: Option<&FxHashSet<EntityKey>>,
) -> Result<Vec<VectorHit>> {
    if top_k == 0 {
        return Ok(Vec::new());
    }
    let meta = load_meta_or_init(txn, db, def)?;
    let Some(lm_raw) = txn.get(db, &live_map_key(seed_entity, 0))? else {
        return Ok(Vec::new());
    };
    let lm = LiveMapping::decode(&lm_raw)?;
    let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(def.id, seed_entity, 0))? else {
        return Ok(Vec::new());
    };
    let (emb_gen, seed_vec) = decode_primary_emb(&emb_raw, meta.dims as usize)?;
    if emb_gen != lm.vec_gen {
        return Ok(Vec::new());
    }
    let mut hits = search_near(
        txn,
        dbs,
        def,
        db,
        &seed_vec,
        SearchNearOpts { top_k: top_k.saturating_add(1), candidates, best_chunk_per_entity: true },
    )?;
    hits.retain(|h| h.key != seed_entity);
    hits.truncate(top_k);
    Ok(hits)
}

fn exact_scan_allowed<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    db: SubDbHandle,
    index_id: IndexId,
    q: &PreparedQuery,
    allowed: &FxHashSet<EntityKey>,
    opts: SearchNearOpts<'_>,
) -> Result<Vec<VectorHit>> {
    let dims = q.dims();
    let mut hits = Vec::new();
    let mut cur = txn.cursor(dbs.embeddings)?;
    for &ek in allowed {
        let mut prefix = [0u8; 12];
        prefix[0..4].copy_from_slice(&index_id.0.to_be_bytes());
        prefix[4..12].copy_from_slice(&ek.to_be_bytes());
        let mut step = cur.seek_ge(&prefix)?;
        while let Some((k, v)) = step {
            if k.len() != 16 || !k.starts_with(&prefix) {
                break;
            }
            let chunk = u32::from_be_bytes(k[12..16].try_into().expect("4"));
            if let Some(lm_raw) = txn.get(db, &live_map_key(ek, chunk))? {
                let lm = LiveMapping::decode(&lm_raw)?;
                let (emb_gen, body) = decode_primary_emb_ref(&v, dims)?;
                if emb_gen == lm.vec_gen {
                    let sim = cosine_similarity_prepared_vs_f32_le(q, body);
                    hits.push(VectorHit { key: ek, chunk, score: sim });
                }
            }
            step = cur.next()?;
        }
    }
    finalize_hits(hits, opts.top_k, opts.best_chunk_per_entity)
}

fn finalize_hits(mut hits: Vec<VectorHit>, top_k: usize, best_chunk_per_entity: bool) -> Result<Vec<VectorHit>> {
    hits.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)).then_with(|| a.chunk.cmp(&b.chunk))
    });
    if best_chunk_per_entity {
        let mut seen: FxHashSet<EntityKey> = FxHashSet::default();
        hits.retain(|h| seen.insert(h.key));
    }
    hits.truncate(top_k);
    Ok(hits)
}

// ---------------------------------------------------------------------------
// ExternalProjection implementation (plugs directly into `ProjectionRegistry`)
// ---------------------------------------------------------------------------

/// `ProjectionRegistry` plug-in for `IndexKind::Vector` indexes.
#[derive(Debug, Default)]
pub struct VectorProjection;

/// In-memory `BTreeMap`-backed `KvRead + KvMut` buffer used during [`VectorProjection::rebuild_index`]
/// so HNSW graph construction mutates neighbor lists directly in RAM (zero per-edge COW leaf loads
/// or journal buffering) and streams the final strictly-sorted B-tree once via `replace_subdb_sorted`.
struct MemHnswTxn {
    map: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// Unsupported cursor stub for [`MemHnswTxn`] (HNSW insertion only performs point `get`/`put`/`del`).
struct MemHnswCursor;

impl<'a> KvCursor<'a> for MemHnswCursor {
    fn first(&mut self) -> std::result::Result<Option<elmdb_storage::KvEntry<'a>>, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support cursor".to_owned()))
    }

    fn last(&mut self) -> std::result::Result<Option<elmdb_storage::KvEntry<'a>>, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support cursor".to_owned()))
    }

    fn seek_ge(&mut self, _key: &[u8]) -> std::result::Result<Option<elmdb_storage::KvEntry<'a>>, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support cursor".to_owned()))
    }

    fn seek_exact(&mut self, _key: &[u8]) -> std::result::Result<Option<elmdb_storage::KvBytes<'a>>, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support cursor".to_owned()))
    }

    fn next(&mut self) -> std::result::Result<Option<elmdb_storage::KvEntry<'a>>, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support cursor".to_owned()))
    }

    fn prev(&mut self) -> std::result::Result<Option<elmdb_storage::KvEntry<'a>>, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support cursor".to_owned()))
    }
}

impl KvRead for MemHnswTxn {
    type Cursor<'a> = MemHnswCursor;

    fn get(
        &self,
        _db: SubDbHandle,
        key: &[u8],
    ) -> std::result::Result<Option<elmdb_storage::KvBytes<'_>>, StorageError> {
        Ok(self.map.get(key).map(|v| std::borrow::Cow::Borrowed(v.as_slice())))
    }

    fn cursor(&self, _db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support cursor".to_owned()))
    }

    fn entries(&self, _db: SubDbHandle) -> std::result::Result<u64, StorageError> {
        Ok(self.map.len() as u64)
    }

    fn txnid(&self) -> u64 {
        0
    }

    fn open_subdb_existing(
        &self,
        _name: &str,
        _flags: DbFlags,
    ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
        Ok(None)
    }
}

impl KvMut for MemHnswTxn {
    fn open_subdb(&mut self, _name: &str, _flags: DbFlags) -> std::result::Result<SubDbHandle, StorageError> {
        Err(StorageError::InvalidState("MemHnswTxn does not support open_subdb".to_owned()))
    }

    fn put(&mut self, _db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<(), StorageError> {
        self.map.insert(key.to_vec(), val.to_vec());
        Ok(())
    }

    fn put_no_overwrite(
        &mut self,
        _db: SubDbHandle,
        key: &[u8],
        val: &[u8],
    ) -> std::result::Result<bool, StorageError> {
        if self.map.contains_key(key) {
            return Ok(false);
        }
        self.map.insert(key.to_vec(), val.to_vec());
        Ok(true)
    }

    fn del(&mut self, _db: SubDbHandle, key: &[u8]) -> std::result::Result<bool, StorageError> {
        Ok(self.map.remove(key).is_some())
    }

    fn truncate(&mut self, _db: SubDbHandle) -> std::result::Result<(), StorageError> {
        self.map.clear();
        Ok(())
    }
}

impl<S: KvStore> ExternalProjection<S> for VectorProjection {
    fn handles(&self, kind: &IndexKind) -> bool {
        matches!(kind, IndexKind::Vector { .. })
    }

    fn apply_entity_delta(
        &self,
        txn: &mut S::RwTxn,
        _schema: &CompiledSchema,
        dbs: &SystemDbs,
        def: &IndexDef,
        db: SubDbHandle,
        delta: &EntityDelta,
    ) -> Result<()> {
        let was_live = delta.before.as_ref().is_some_and(|r| !r.header.is_trashed());
        let source_changed = delta.before.is_some() && def.field_mask().intersects(&delta.changed_fields);
        match &delta.after {
            None => {
                // Entity permanently destroyed -> delete both primary embeddings and derived HNSW entries.
                remove_all_chunks_for_entity(txn, dbs, db, def, delta.key, true)?;
            }
            Some(row) if row.header.is_trashed() => {
                // Entity soft-trashed -> preserve `dbs.embeddings` for Restore ONLY when declared source
                // fields did not also change in this batch (or while already trashed).
                remove_all_chunks_for_entity(txn, dbs, db, def, delta.key, source_changed)?;
            }
            Some(_) if !was_live && delta.before.is_some() => {
                if source_changed {
                    // Restored from trash AND source field edited in same batch -> retire stale embeddings!
                    remove_all_chunks_for_entity(txn, dbs, db, def, delta.key, true)?;
                } else {
                    // Entity restored from trash unchanged -> re-enqueue preserved primary embeddings!
                    restore_chunks_for_entity(txn, dbs, db, def, delta.key)?;
                }
            }
            Some(_) if was_live && source_changed => {
                // Declared vector source field changed on a live entity -> retire stale embeddings
                // and tombstone HNSW/live_map entries until the caller supplies fresh embeddings.
                remove_all_chunks_for_entity(txn, dbs, db, def, delta.key, true)?;
            }
            Some(_) => {}
        }
        Ok(())
    }

    fn apply_edge_delta(
        &self,
        _txn: &mut S::RwTxn,
        _schema: &CompiledSchema,
        _dbs: &SystemDbs,
        _def: &IndexDef,
        _db: SubDbHandle,
        _delta: &EdgeDelta,
    ) -> Result<()> {
        Ok(())
    }

    fn on_index_added(
        &self,
        txn: &mut S::RwTxn,
        _schema: &CompiledSchema,
        _dbs: &SystemDbs,
        def: &IndexDef,
        db: SubDbHandle,
    ) -> Result<BuildState> {
        let meta = load_meta_or_init(txn, db, def)?;
        txn.put(db, &[TAG_META], &meta.encode())?;
        Ok(BuildState::Ready)
    }

    fn rebuild_index(
        &self,
        txn: &mut S::RwTxn,
        _schema: &CompiledSchema,
        dbs: &SystemDbs,
        def: &IndexDef,
        db: SubDbHandle,
    ) -> Result<()> {
        let IndexKind::Vector { dims, quantization, .. } = &def.kind else {
            return Err(ElmdbError::new(ErrorCode::InvalidArgument, "expected Vector index"));
        };
        let q = Quantization::parse(quantization)?;
        let mut meta = HnswMeta::new(*dims, q, 0xE1ED_B200_0000_0000 ^ (def.id.0 as u64));

        // Stream primary embeddings directly into an in-memory sorted HNSW build buffer (avoiding
        // both double-buffering `Vec<Vec<f32>>` and per-edge journal/COW-leaf amplification on
        // hardwood), then bulk-plant the strictly-sorted B-tree once via `replace_subdb_sorted`.
        let prefix = def.id.0.to_be_bytes();
        let mut mem = MemHnswTxn { map: BTreeMap::new() };
        let mut orphans: Vec<Vec<u8>> = Vec::new();
        let mut max_gen = 0u64;
        {
            let mut cur = txn.cursor(dbs.embeddings)?;
            let mut step = cur.seek_ge(&prefix)?;
            while let Some((k, v)) = step {
                if k.len() != 16 || k[0..4] != prefix {
                    break;
                }
                let ek = EntityKey::from_be_bytes(k[4..12].try_into().expect("8"));
                let chunk = u32::from_be_bytes(k[12..16].try_into().expect("4"));
                let (gen_id, vec) = decode_primary_emb(&v, *dims as usize)?;
                max_gen = max_gen.max(gen_id);
                match read_packed_row(txn, dbs, ek)? {
                    Some(row) if row.header.type_id == def.type_id => {
                        if !row.header.is_trashed() {
                            let node_id = insert_hnsw_node(&mut mem, db, &mut meta, ek, chunk, gen_id, &vec)?;
                            mem.put(
                                db,
                                &live_map_key(ek, chunk),
                                &LiveMapping { node_id: Some(node_id), vec_gen: gen_id }.encode(),
                            )?;
                        }
                    }
                    _ => orphans.push(k.to_vec()),
                }
                step = cur.next()?;
            }
        }
        for ok in orphans {
            txn.del(dbs.embeddings, &ok)?;
        }
        meta.next_vec_gen = max_gen.saturating_add(1);
        mem.put(db, &[TAG_META], &meta.encode())?;

        let mut iter = mem.map.into_iter().map(Ok);
        txn.replace_subdb_sorted(db, &mut iter)?;
        Ok(())
    }

    fn check_index(
        &self,
        txn: &S::DirectRoTxn<'_>,
        _schema: &CompiledSchema,
        dbs: &SystemDbs,
        def: &IndexDef,
        db: Option<SubDbHandle>,
    ) -> Result<Vec<IndexMismatch>> {
        const MAX_MISMATCHES: usize = 16;
        let mut mismatches = Vec::new();
        let push_mismatch = |mismatches: &mut Vec<IndexMismatch>, detail: String| {
            if mismatches.len() < MAX_MISMATCHES {
                mismatches.push(IndexMismatch { index_id: def.id, index_name: def.name.clone(), detail });
            }
        };
        let IndexKind::Vector { dims: schema_dims, quantization: schema_quant, .. } = &def.kind else {
            push_mismatch(&mut mismatches, "index kind is not Vector".into());
            return Ok(mismatches);
        };
        let Some(db) = db else {
            let prefix = def.id.0.to_be_bytes();
            let mut cur = txn.cursor(dbs.embeddings)?;
            let mut step = cur.seek_ge(&prefix)?;
            while let Some((k, _)) = step {
                if k.len() != 16 || k[0..4] != prefix {
                    break;
                }
                let ek = EntityKey::from_be_bytes(k[4..12].try_into().expect("8"));
                if let Some(row) = read_packed_row(txn, dbs, ek)?
                    && !row.header.is_trashed()
                    && row.header.type_id == def.type_id
                {
                    push_mismatch(&mut mismatches, "vector sub-DB missing".into());
                    break;
                }
                step = cur.next()?;
            }
            return Ok(mismatches);
        };
        let expected_quant = Quantization::parse(schema_quant)?;
        let (meta, has_meta) = match txn.get(db, &[TAG_META])? {
            Some(raw) => match HnswMeta::decode(&raw) {
                Ok(m) => (m, 1u64),
                Err(e) => {
                    push_mismatch(&mut mismatches, format!("corrupt HNSW meta: {}", e.message));
                    return Ok(mismatches);
                }
            },
            None => {
                if txn.entries(db)? > 0 {
                    push_mismatch(&mut mismatches, "HNSW TAG_META missing in non-empty sub-DB".into());
                    return Ok(mismatches);
                }
                (HnswMeta::new(*schema_dims, expected_quant, 0), 0u64)
            }
        };
        if meta.dims != *schema_dims || meta.quantization != expected_quant {
            push_mismatch(
                &mut mismatches,
                format!(
                    "HNSW meta mismatch: got ({}, {:?}), schema expects ({}, {:?})",
                    meta.dims, meta.quantization, schema_dims, expected_quant
                ),
            );
            return Ok(mismatches);
        }
        let dims = meta.dims as usize;

        // 1. Collect all primary embeddings for LIVE entities of `def.type_id` under `def.id`.
        let prefix = def.id.0.to_be_bytes();
        let mut primary: FxHashMap<(EntityKey, u32), u64> = FxHashMap::default();
        {
            let mut cur = txn.cursor(dbs.embeddings)?;
            let mut step = cur.seek_ge(&prefix)?;
            while let Some((k, v)) = step {
                if k.len() != 16 || k[0..4] != prefix {
                    break;
                }
                let ek = EntityKey::from_be_bytes(k[4..12].try_into().expect("8"));
                let chunk = u32::from_be_bytes(k[12..16].try_into().expect("4"));
                let (gen_id, _) = match decode_primary_emb(&v, dims) {
                    Ok(decoded) => decoded,
                    Err(e) => {
                        push_mismatch(
                            &mut mismatches,
                            format!("corrupt primary embedding ({ek:?}, {chunk}): {}", e.message),
                        );
                        if mismatches.len() == MAX_MISMATCHES {
                            return Ok(mismatches);
                        }
                        step = cur.next()?;
                        continue;
                    }
                };
                if let Some(row) = read_packed_row(txn, dbs, ek)?
                    && !row.header.is_trashed()
                    && row.header.type_id == def.type_id
                {
                    primary.insert((ek, chunk), gen_id);
                }
                step = cur.next()?;
            }
        }

        // 2. Verify `TAG_LIVE_MAP` matches `primary` 1-to-1 and track drained vs pending mappings.
        let mut live_map_count = 0usize;
        let mut live_nodes_by_id: FxHashMap<u32, (EntityKey, u32, u64)> = FxHashMap::default();
        let mut expected_pending: FxHashMap<(EntityKey, u32), u64> = FxHashMap::default();
        {
            let mut cur = txn.cursor(db)?;
            let mut step = cur.seek_ge(&[TAG_LIVE_MAP])?;
            while let Some((k, v)) = step {
                if k.first() != Some(&TAG_LIVE_MAP) {
                    break;
                }
                live_map_count += 1;
                if k.len() != 13 {
                    push_mismatch(&mut mismatches, "corrupt live_map key".into());
                    step = cur.next()?;
                    continue;
                }
                let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
                let chunk = u32::from_be_bytes(k[9..13].try_into().expect("4"));
                let lm = match LiveMapping::decode(&v) {
                    Ok(lm) => lm,
                    Err(e) => {
                        push_mismatch(&mut mismatches, format!("corrupt live_map value: {}", e.message));
                        step = cur.next()?;
                        continue;
                    }
                };
                if primary.get(&(ek, chunk)) != Some(&lm.vec_gen) {
                    push_mismatch(&mut mismatches, format!("live_map generation mismatch for ({ek:?}, {chunk})"));
                }
                if let Some(nid) = lm.node_id {
                    if let Some(prev) = live_nodes_by_id.insert(nid, (ek, chunk, lm.vec_gen)) {
                        push_mismatch(
                            &mut mismatches,
                            format!("duplicate live_map reference to HNSW node {nid} ({prev:?} vs ({ek:?}, {chunk}))"),
                        );
                    }
                } else {
                    expected_pending.insert((ek, chunk), lm.vec_gen);
                }
                if mismatches.len() >= MAX_MISMATCHES {
                    return Ok(mismatches);
                }
                step = cur.next()?;
            }
        }

        if live_map_count != primary.len() {
            push_mismatch(
                &mut mismatches,
                format!("live_map count {live_map_count} != primary embeddings count {}", primary.len()),
            );
        }

        // 3. Scan every `TAG_NODES` entry: validate payload/quantization/level/degree/self-loops,
        //    live/dead counts, neighbor target existence & layer bounds, and entry-point reachability.
        let mut all_node_levels: FxHashMap<u32, u8> = FxHashMap::default();
        let mut all_neighbors: FxHashMap<u32, Vec<Vec<u32>>> = FxHashMap::default();
        let mut node_entry_count = 0u64;
        let mut actual_live_nodes = 0u64;
        let mut actual_dead_nodes = 0u64;
        let mut expected_vec_buf: Vec<u8> = Vec::new();
        let mut actual_vec_buf: Vec<u8> = Vec::new();
        {
            let mut cur = txn.cursor(db)?;
            let mut step = cur.seek_ge(&[TAG_NODES])?;
            while let Some((k, v)) = step {
                if k.first() != Some(&TAG_NODES) {
                    break;
                }
                if k.len() != 5 {
                    push_mismatch(&mut mismatches, format!("corrupt HNSW node key len {}", k.len()));
                    return Ok(mismatches);
                }
                node_entry_count += 1;
                let nid = u32::from_be_bytes(k[1..5].try_into().expect("4"));
                if nid >= meta.next_node_id {
                    push_mismatch(
                        &mut mismatches,
                        format!("HNSW node {nid} >= meta.next_node_id {}", meta.next_node_id),
                    );
                }
                let node = match PackedHnswNode::decode(&v, dims) {
                    Ok(n) => n,
                    Err(e) => {
                        push_mismatch(&mut mismatches, format!("corrupt HNSW node {nid}: {}", e.message));
                        if mismatches.len() >= MAX_MISMATCHES {
                            return Ok(mismatches);
                        }
                        step = cur.next()?;
                        continue;
                    }
                };
                if node.vec_gen >= meta.next_vec_gen {
                    push_mismatch(
                        &mut mismatches,
                        format!("HNSW node {nid} vec_gen {} >= meta.next_vec_gen {}", node.vec_gen, meta.next_vec_gen),
                    );
                }
                let quant_matches = matches!(
                    (&node.vec, meta.quantization),
                    (QuantVec::Sq8 { .. }, Quantization::Sq8)
                        | (QuantVec::Sq4 { .. }, Quantization::Sq4)
                        | (QuantVec::F16(_), Quantization::F16)
                        | (QuantVec::F32(_), Quantization::F32)
                );
                if !quant_matches {
                    push_mismatch(&mut mismatches, format!("HNSW node {nid} quantization mismatch"));
                }
                if node.level > meta.max_level {
                    push_mismatch(
                        &mut mismatches,
                        format!("HNSW node {nid} level {} > meta.max_level {}", node.level, meta.max_level),
                    );
                }
                if let Some(&(ek, chunk, vec_gen)) = live_nodes_by_id.get(&nid) {
                    if node.entity != ek || node.chunk != chunk || node.vec_gen != vec_gen {
                        push_mismatch(
                            &mut mismatches,
                            format!("HNSW node {nid} metadata mismatch for ({ek:?}, {chunk})"),
                        );
                    } else {
                        actual_live_nodes += 1;
                        if let Some(raw_emb) = txn.get(dbs.embeddings, &primary_emb_key(def.id, ek, chunk))? {
                            match decode_primary_emb(&raw_emb, dims) {
                                Ok((_, primary_vec)) => {
                                    expected_vec_buf.clear();
                                    actual_vec_buf.clear();
                                    QuantVec::from_f32(&primary_vec, meta.quantization).encode(&mut expected_vec_buf);
                                    node.vec.encode(&mut actual_vec_buf);
                                    if actual_vec_buf != expected_vec_buf {
                                        push_mismatch(
                                            &mut mismatches,
                                            format!("HNSW node {nid} stored vector mismatch for ({ek:?}, {chunk})"),
                                        );
                                    }
                                }
                                Err(e) => {
                                    push_mismatch(
                                        &mut mismatches,
                                        format!("corrupt primary embedding ({ek:?}, {chunk}): {}", e.message),
                                    );
                                }
                            }
                        }
                    }
                } else {
                    actual_dead_nodes += 1;
                }
                for (l, layer) in node.neighbors.iter().enumerate() {
                    let max_deg = if l == 0 { HNSW_M0 } else { HNSW_M };
                    if layer.len() > max_deg {
                        push_mismatch(
                            &mut mismatches,
                            format!("HNSW node {nid} layer {l} degree {} exceeds cap {max_deg}", layer.len()),
                        );
                    }
                    let mut seen_nb = FxHashSet::default();
                    for &nb in layer {
                        if nb == nid {
                            push_mismatch(&mut mismatches, format!("HNSW node {nid} has self-loop at layer {l}"));
                        }
                        if !seen_nb.insert(nb) {
                            push_mismatch(
                                &mut mismatches,
                                format!("HNSW node {nid} has duplicate neighbor {nb} at layer {l}"),
                            );
                        }
                    }
                }
                all_node_levels.insert(nid, node.level);
                all_neighbors.insert(nid, node.neighbors);
                if mismatches.len() >= MAX_MISMATCHES {
                    return Ok(mismatches);
                }
                step = cur.next()?;
            }
        }

        // Verify every live_map node_id actually existed in TAG_NODES.
        for (&nid, &(ek, chunk, _)) in &live_nodes_by_id {
            if !all_node_levels.contains_key(&nid) {
                push_mismatch(&mut mismatches, format!("live_map ({ek:?}, {chunk}) points to missing HNSW node {nid}"));
            }
        }
        if actual_live_nodes != meta.live_nodes {
            push_mismatch(
                &mut mismatches,
                format!("meta.live_nodes {} != actual live nodes {actual_live_nodes}", meta.live_nodes),
            );
        }
        if actual_dead_nodes != meta.dead_nodes {
            push_mismatch(
                &mut mismatches,
                format!("meta.dead_nodes {} != actual dead nodes {actual_dead_nodes}", meta.dead_nodes),
            );
        }

        // Verify all neighbor pointers resolve to existing nodes with `target_level >= layer`.
        'edges: for (&nid, layers) in &all_neighbors {
            for (l, layer) in layers.iter().enumerate() {
                for &nb in layer {
                    match all_node_levels.get(&nb) {
                        None => push_mismatch(
                            &mut mismatches,
                            format!("HNSW node {nid} layer {l} has dangling neighbor {nb}"),
                        ),
                        Some(&nb_level) if (nb_level as usize) < l => push_mismatch(
                            &mut mismatches,
                            format!("HNSW node {nid} layer {l} points to neighbor {nb} with level {nb_level}"),
                        ),
                        Some(_) => {}
                    }
                    if mismatches.len() >= MAX_MISMATCHES {
                        break 'edges;
                    }
                }
            }
        }

        // Verify entry point & Layer-0 structural connectivity invariant:
        // `insert_hnsw_node` connects every newly inserted node to at least one existing Layer-0 neighbor,
        // so in any graph with >1 node every node has out-degree >= 1 on Layer 0 (while asymmetric
        // diversity pruning can legitimately drop a node's incoming edges).
        match meta.entry_point {
            None => {
                if !all_node_levels.is_empty() {
                    push_mismatch(
                        &mut mismatches,
                        format!("meta.entry_point is None but {} HNSW nodes exist", all_node_levels.len()),
                    );
                }
            }
            Some(ep) => match all_node_levels.get(&ep) {
                None => push_mismatch(&mut mismatches, format!("meta.entry_point {ep} missing from TAG_NODES")),
                Some(&ep_level) => {
                    if ep_level != meta.max_level {
                        push_mismatch(
                            &mut mismatches,
                            format!("meta.entry_point {ep} level {ep_level} != meta.max_level {}", meta.max_level),
                        );
                    }
                    if all_node_levels.len() > 1 {
                        for (&nid, layers) in &all_neighbors {
                            if layers.first().is_none_or(Vec::is_empty) {
                                push_mismatch(
                                    &mut mismatches,
                                    format!("HNSW node {nid} is isolated (empty layer 0) in multi-node graph"),
                                );
                                if mismatches.len() >= MAX_MISMATCHES {
                                    break;
                                }
                            }
                        }
                        // Weak (undirected) reachability from `ep` across all layers: every valid HNSW
                        // insertion links into the existing connected component (while asymmetric M0
                        // diversity pruning may drop incoming edges), so disconnected components are
                        // always corrupt.
                        let mut undirected: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
                        for (&nid, layers) in &all_neighbors {
                            for layer in layers {
                                for &nb in layer {
                                    if all_node_levels.contains_key(&nb) {
                                        undirected.entry(nid).or_default().push(nb);
                                        undirected.entry(nb).or_default().push(nid);
                                    }
                                }
                            }
                        }
                        let mut visited: FxHashSet<u32> = FxHashSet::default();
                        let mut stack = vec![ep];
                        visited.insert(ep);
                        while let Some(u) = stack.pop() {
                            if let Some(adj) = undirected.get(&u) {
                                for &v in adj {
                                    if visited.insert(v) {
                                        stack.push(v);
                                    }
                                }
                            }
                        }
                        if visited.len() < all_node_levels.len() {
                            push_mismatch(
                                &mut mismatches,
                                format!(
                                    "HNSW graph has {} node(s) unreachable from entry_point {ep}",
                                    all_node_levels.len() - visited.len()
                                ),
                            );
                        }
                    }
                }
            },
        }

        // 4. Scan ALL `TAG_PENDING` entries and verify exact parity with `meta.pending_count` and `TAG_LIVE_MAP`.
        let mut actual_pending_count = 0u64;
        let mut seen_pending_upserts: FxHashSet<(EntityKey, u32)> = FxHashSet::default();
        {
            let mut cur = txn.cursor(db)?;
            let mut step = cur.seek_ge(&[TAG_PENDING])?;
            while let Some((k, v)) = step {
                if k.first() != Some(&TAG_PENDING) {
                    break;
                }
                actual_pending_count += 1;
                if k.len() != 13 {
                    push_mismatch(&mut mismatches, format!("corrupt vec_pending key len {}", k.len()));
                    step = cur.next()?;
                    continue;
                }
                let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
                let chunk = u32::from_be_bytes(k[9..13].try_into().expect("4"));
                match PendingUpsert::decode(&v) {
                    Ok(PendingUpsert(gen_id)) => {
                        if expected_pending.get(&(ek, chunk)) != Some(&gen_id) {
                            push_mismatch(
                                &mut mismatches,
                                format!("vec_pending upsert ({ek:?}, {chunk}, gen={gen_id}) does not match live_map"),
                            );
                        } else {
                            seen_pending_upserts.insert((ek, chunk));
                        }
                    }
                    Err(e) => {
                        push_mismatch(&mut mismatches, format!("corrupt vec_pending value: {}", e.message));
                    }
                }
                if mismatches.len() >= MAX_MISMATCHES {
                    return Ok(mismatches);
                }
                step = cur.next()?;
            }
        }
        for &(ek, chunk) in expected_pending.keys() {
            if !seen_pending_upserts.contains(&(ek, chunk)) {
                push_mismatch(&mut mismatches, format!("un-drained vector ({ek:?}, {chunk}) missing from vec_pending"));
                if mismatches.len() >= MAX_MISMATCHES {
                    break;
                }
            }
        }
        if actual_pending_count != meta.pending_count {
            push_mismatch(
                &mut mismatches,
                format!("meta.pending_count {} != actual pending entries {actual_pending_count}", meta.pending_count),
            );
        }

        // 5. Reject any unknown table tags (> TAG_LIVE_MAP) and verify total sub-DB entry count
        //    matches `meta + nodes + pending + live_map` (catching stray keys under valid tags too).
        {
            let mut cur = txn.cursor(db)?;
            if let Some((k, _)) = cur.seek_ge(&[TAG_LIVE_MAP + 1])? {
                push_mismatch(&mut mismatches, format!("unknown HNSW table tag 0x{:02x}", k[0]));
            }
        }
        let expected_entries = has_meta + node_entry_count + actual_pending_count + live_map_count as u64;
        let actual_entries = txn.entries(db)?;
        if actual_entries != expected_entries {
            push_mismatch(
                &mut mismatches,
                format!("HNSW sub-DB entry count {actual_entries} != expected {expected_entries} (stray keys)"),
            );
        }

        Ok(mismatches)
    }
}

#[inline]
fn should_exact_scan(allowed_len: usize, live_nodes: u64) -> bool {
    let total_live = live_nodes.max(1) as f64;
    let selectivity = (allowed_len as f64) / total_live;
    allowed_len <= EXACT_SCAN_THRESHOLD || (allowed_len <= 4096 && selectivity < 0.05)
}

#[inline]
fn compute_filtered_ann_params(
    live_nodes: u64,
    dead_nodes: u64,
    cand_len: Option<usize>,
    rerank_k: usize,
) -> (usize, usize, bool) {
    let total_nodes = live_nodes.saturating_add(dead_nodes).max(1) as f64;
    let live_ratio = ((live_nodes.max(1) as f64) / total_nodes).clamp(0.01, 1.0);
    match cand_len {
        Some(allowed_len) => {
            let pred_s = ((allowed_len as f64) / (live_nodes.max(1) as f64)).clamp(0.001, 1.0);
            let s = (pred_s * live_ratio).clamp(0.001, 1.0);
            let ef_scaled = ((rerank_k as f64) / s.sqrt().max(0.25)).ceil() as usize;
            let ef_clamped = ef_scaled.clamp(rerank_k, 512);
            let visits_scaled = ((ef_clamped as f64) / s.max(0.02)).ceil() as usize;
            let visits_clamped = visits_scaled.clamp(ef_clamped.saturating_mul(32).max(4096), 32_768);
            (ef_clamped, visits_clamped, s < 0.35)
        }
        None => {
            let ef_scaled = ((rerank_k as f64) / live_ratio.sqrt().max(0.25)).ceil() as usize;
            let ef_clamped = ef_scaled.clamp(rerank_k, 512);
            let visits_scaled = ((ef_clamped as f64) / live_ratio.max(0.02)).ceil() as usize;
            let visits_clamped = visits_scaled.clamp(ef_clamped.saturating_mul(32).max(4096), 32_768);
            (ef_clamped, visits_clamped, live_ratio < 0.85)
        }
    }
}

#[cfg(test)]
mod phase3_hnsw_unit_tests {
    use super::*;
    use elmdb_sim::{SimKvConfig, SimKvStore};

    #[test]
    fn peek_node_entity_and_should_exact_scan_boundaries() {
        assert_eq!(RANGE_ALL, (&[0x00u8][..], &[0x04u8][..]));
        assert_eq!(peek_node_entity(&[0u8; 20]).unwrap_err().code, ErrorCode::Corrupted);
        let mut raw = vec![0u8; 21];
        raw[0..8].copy_from_slice(&0x1234_5678u64.to_le_bytes());
        assert_eq!(peek_node_entity(&raw).unwrap(), EntityKey(0x1234_5678));

        assert!(should_exact_scan(EXACT_SCAN_THRESHOLD, 100_000));
        assert!(should_exact_scan(4096, 100_000)); // 4.096% < 5%
        assert!(should_exact_scan(3000, 60_001)); // 4.9999% < 5% -> true
        assert!(!should_exact_scan(3000, 60_000)); // exact 5.0% (> 2048) -> false (kills `<` vs `<=`!)
        assert!(!should_exact_scan(4096, 80_000)); // 5.12% >= 5%
        assert!(!should_exact_scan(4097, 1_000_000)); // > 4096

        // `compute_filtered_ann_params` exact selectivity, tombstone ratio, ef, and visit budgets:
        // (a) Filtered 25% selectivity, 0 dead -> s = 0.25 < 0.35 -> ef = 64 / 0.5 = 128, visits = max(4096, 512) = 4096, two_hop = true.
        assert_eq!(compute_filtered_ann_params(10_000, 0, Some(2_500), 64), (128, 4096, true));
        // (b) Filtered exact 35% selectivity -> s = 0.35 (NOT < 0.35!) -> two_hop = false!
        let (ef35, vis35, th35) = compute_filtered_ann_params(10_000, 0, Some(3_500), 64);
        assert_eq!(ef35, 109);
        assert_eq!(vis35, 4096);
        assert!(!th35);
        // (c) Filtered with 50% dead + 20% pred -> s = 0.10 -> ef = ceil(64 / 0.31622) = 203, visits = max(6496, 2030) = 6496, two_hop = true.
        assert_eq!(compute_filtered_ann_params(5_000, 5_000, Some(1_000), 64), (203, 6496, true));
        // (d) Filtered low selectivity `s = 0.02` -> visits_scaled = 256 / 0.02 = 12800 > 256*32 = 8192!
        assert_eq!(compute_filtered_ann_params(10_000, 0, Some(200), 64), (256, 12_800, true));
        // (e) Unfiltered with 0 dead -> live_ratio = 1.0, two_hop = false!
        assert_eq!(compute_filtered_ann_params(10_000, 0, None, 64), (64, 4096, false));
        // (f) Unfiltered with exact 85% live (`8500` live, `1500` dead) -> NOT < 0.85 -> two_hop = false!
        assert!(!compute_filtered_ann_params(8_500, 1_500, None, 64).2);
        // (g) Unfiltered with 50% live (`5000` live, `5000` dead) -> ef = ceil(64 / 0.7071) = 91, visits = 4096, two_hop = true!
        assert_eq!(compute_filtered_ann_params(5_000, 5_000, None, 64), (91, 4096, true));
        // (h) Unfiltered heavy churn: `live_ratio = 0.02` (`20` live, `980` dead) scales visits above `ef*32 = 8192`
        //     to `256 / 0.02 = 12_800` (kills `/` -> `%` and `*` at line 2171!).
        assert_eq!(compute_filtered_ann_params(100, 900, None, 64), (203, 6496, true));
        assert_eq!(compute_filtered_ann_params(20, 980, None, 64), (256, 12_800, true));
    }

    #[test]
    fn borrowed_node_layers_multi_chunk_ties_and_insert_degree_caps() {
        // 1. `BorrowedHnswNode::layer_bytes` across levels 0, 1, 2 (kills `==` -> `!=` at lines 260, 271)!
        let packed = PackedHnswNode {
            entity: EntityKey(42),
            chunk: 0,
            vec_gen: 1,
            level: 2,
            vec: QuantVec::from_f32(&[1.0, 0.0, 0.0, 0.0], Quantization::Sq8),
            neighbors: vec![vec![1, 2, 3], vec![4, 5], vec![6]],
        };
        let raw = packed.encode();
        let borrowed = BorrowedHnswNode::decode(&raw, 4).unwrap();
        assert_eq!(borrowed.layer_neighbors(0).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(borrowed.layer_neighbors(1).collect::<Vec<_>>(), vec![4, 5]);
        assert_eq!(borrowed.layer_neighbors(2).collect::<Vec<_>>(), vec![6]);
        assert!(borrowed.layer_bytes(3).is_none());

        // 2. Multi-chunk entity tie-breaking (`best_chunk_per_entity = true`) AND `best_chunk_per_entity = false`
        //    with `results.len() > ef` (kills lines 1103 & 1125)!
        let store = SimKvStore::new(SimKvConfig::default());
        let mut rw = store.begin_write().unwrap();
        let db = rw.open_subdb("vec_mc", DbFlags::DEFAULT).unwrap();

        // Entity 10 has 3 chunks: chunk 2 (dist ~ 0.0, entry), chunk 1 (dist ~ 0.0, better tie!), chunk 0 (dist = 0.2, worse).
        // Entity 20 has chunk 0 (dist = 0.1).
        let mc_nodes = [
            (0u32, EntityKey(10), 2u32, [1.0f32, 0.0, 0.0, 0.0], vec![vec![1, 2, 3]]),
            (1u32, EntityKey(10), 1u32, [1.0f32, 0.0, 0.0, 0.0], vec![vec![0]]),
            (2u32, EntityKey(10), 0u32, [0.8f32, 0.6, 0.0, 0.0], vec![vec![0]]),
            (3u32, EntityKey(20), 0u32, [0.9f32, 0.43589, 0.0, 0.0], vec![vec![0]]),
        ];
        for (nid, ek, ch, v, nbrs) in mc_nodes {
            let n = PackedHnswNode {
                entity: ek,
                chunk: ch,
                vec_gen: 1,
                level: 0,
                vec: QuantVec::from_f32(&v, Quantization::F32),
                neighbors: nbrs,
            };
            rw.put(db, &node_key(nid), &n.encode()).unwrap();
            rw.put(db, &live_map_key(ek, ch), &LiveMapping { vec_gen: 1, node_id: Some(nid) }.encode()).unwrap();
        }
        rw.commit().unwrap();

        let ro = store.begin_read().unwrap();
        let q = PreparedQuery::new(&[1.0, 0.0, 0.0, 0.0]);
        // `best_chunk_per_entity = true`:
        // - Starting from node 0 (chunk 2, dist 0.0) visits node 1 (chunk 1, dist 0.0) -> picks smaller chunk 1!
        let res_best = search_layer_beam_filtered(&ro, db, &q, 0, 2, 4096, None, true, false).unwrap();
        let e10 = res_best.iter().find(|(ek, _, _)| *ek == EntityKey(10)).unwrap();
        assert_eq!(e10.1, 1, "equal-distance multi-chunk tie must pick smaller chunk id (1 < 2)");
        // - Starting from node 1 (chunk 1, dist 0.0) visits node 0 (chunk 2, dist 0.0): MUST keep chunk 1 (kills `< -> <=` on `d < prev_dist`)!
        let res_keep_smaller = search_layer_beam_filtered(&ro, db, &q, 1, 2, 4096, None, true, false).unwrap();
        let e10_k = res_keep_smaller.iter().find(|(ek, _, _)| *ek == EntityKey(10)).unwrap();
        assert_eq!(e10_k.1, 1, "higher equal-distance chunk must NOT replace smaller chunk");
        // - Starting from node 2 (chunk 0, dist 0.2) visits node 0 (chunk 2, dist 0.0 < 0.2): MUST replace worse chunk 0 (kills `< -> ==` on `d < prev_dist`)!
        let res_upgrade = search_layer_beam_filtered(&ro, db, &q, 2, 2, 4096, None, true, false).unwrap();
        let e10_u = res_upgrade.iter().find(|(ek, _, _)| *ek == EntityKey(10)).unwrap();
        assert_eq!(e10_u.1, 1, "strictly closer chunk must replace worse chunk 0");
        // `best_chunk_per_entity = false`, `ef = 2`: MUST cap at exactly 2 chunks (evicting worse chunks when `results.len() > ef`)!
        let res_all = search_layer_beam_filtered(&ro, db, &q, 0, 2, 4096, None, false, false).unwrap();
        assert_eq!(res_all.len(), 2, "best_chunk_per_entity=false must enforce exact ef cap");
        drop(ro);

        // 3. 45-node HNSW insert verifies layer-0 degree cap `<= HNSW_M0 (32)` (and `> HNSW_M`, killing `l == 0 -> !=`),
        //    upper-layer degree cap `<= HNSW_M (16)`, and greedy upper-layer descent (`greedy_search_layer` `<` vs `>`)!
        let mut rw2 = store.begin_write().unwrap();
        let db2 = rw2.open_subdb("vec_deg", DbFlags::DEFAULT).unwrap();
        let mut meta = HnswMeta::new(4, Quantization::Sq8, 12345);
        for i in 1..=45u64 {
            let angle = (i as f32) * 0.13;
            let v = [angle.cos(), angle.sin(), (angle * 0.5).cos(), (angle * 0.5).sin()];
            let nid = insert_hnsw_node(&mut rw2, db2, &mut meta, EntityKey(i), 0, 1, &v).unwrap();
            rw2.put(db2, &live_map_key(EntityKey(i), 0), &LiveMapping { vec_gen: 1, node_id: Some(nid) }.encode())
                .unwrap();
        }
        rw2.commit().unwrap();
        assert!(meta.max_level >= 1, "45 nodes must create at least one upper HNSW layer");
        let ro2 = store.begin_read().unwrap();
        let mut max_l0_deg = 0usize;
        for nid in 0..meta.next_node_id {
            let n = load_node(&ro2, db2, nid, 4).unwrap();
            max_l0_deg = max_l0_deg.max(n.neighbors[0].len());
            assert!(
                n.neighbors[0].len() <= HNSW_M0,
                "layer 0 degree {} exceeded HNSW_M0={HNSW_M0}",
                n.neighbors[0].len()
            );
            for (l, nbrs) in n.neighbors.iter().enumerate().skip(1) {
                assert!(nbrs.len() <= HNSW_M, "layer {l} degree {} exceeded HNSW_M={HNSW_M}", nbrs.len());
            }
        }
        assert!(
            max_l0_deg > HNSW_M,
            "layer 0 must allow > HNSW_M ({HNSW_M}) neighbors up to HNSW_M0 ({HNSW_M0}), max was {max_l0_deg}"
        );
        // The very last inserted node receives ZERO reciprocal back-links, so its outgoing layer-0 degree
        // directly proves Phase 2 uses `HNSW_M0` (32) rather than `HNSW_M` (16) (kills `l == 0 -> !=` at line 1357!).
        let last_node = load_node(&ro2, db2, meta.next_node_id - 1, 4).unwrap();
        assert!(
            last_node.neighbors[0].len() > HNSW_M,
            "last inserted node's own layer-0 outgoing degree ({}) must exceed HNSW_M={HNSW_M}",
            last_node.neighbors[0].len()
        );
        // Greedy descent on upper layer must move to a strictly closer node!
        let ep = meta.entry_point.unwrap();
        let target_v = [0.13f32.cos(), 0.13f32.sin(), 0.065f32.cos(), 0.065f32.sin()];
        let qt = PreparedQuery::new(&target_v);
        let ep_raw = load_node_raw(&ro2, db2, ep).unwrap();
        let ep_d = cosine_distance_prepared_vs_quant_ref(&qt, BorrowedHnswNode::decode(&ep_raw, 4).unwrap().vec);
        let (_, gd) = greedy_search_layer(&ro2, db2, &qt, ep, ep_d, 0).unwrap();
        assert!(gd < 0.05, "greedy_search_layer must descend toward closer node, got dist {gd}");
    }

    #[test]
    fn acorn_two_hop_bridges_through_filtered_neighbor_when_beam_is_full() {
        let store = SimKvStore::new(SimKvConfig::default());
        let mut rw = store.begin_write().unwrap();
        let db = rw.open_subdb("vec_acorn", DbFlags::DEFAULT).unwrap();

        // Graph: entry (id=0, entity=10, dist=0.4, allowed) -> bridge (id=1, entity=20, dist=1.0, NOT allowed)
        //        -> target (id=2, entity=30, dist=0.0, allowed).
        // With `ef = 1`, `entry` fills `ef` with `worst = 0.4`. `bridge` has `dist = 1.0 > 0.4` (`in_beam = false`),
        // so plain 1-hop (`enable_two_hop = false`) prunes `bridge` and misses `target`, while ACORN 2-hop
        // (`enable_two_hop = true`) peeks past `bridge` and discovers `target`!
        let nodes = [
            (0u32, EntityKey(10), [0.6f32, 0.8, 0.0, 0.0], vec![vec![1u32]]),
            (1u32, EntityKey(20), [0.0f32, 1.0, 0.0, 0.0], vec![vec![0u32, 2u32]]),
            (2u32, EntityKey(30), [1.0f32, 0.0, 0.0, 0.0], vec![vec![1u32]]),
        ];
        for (nid, ek, v, nbrs) in nodes {
            let n = PackedHnswNode {
                entity: ek,
                chunk: 0,
                vec_gen: 1,
                level: 0,
                vec: QuantVec::from_f32(&v, Quantization::Sq4),
                neighbors: nbrs,
            };
            rw.put(db, &node_key(nid), &n.encode()).unwrap();
            rw.put(db, &live_map_key(ek, 0), &LiveMapping { vec_gen: 1, node_id: Some(nid) }.encode()).unwrap();
        }
        rw.commit().unwrap();

        let ro = store.begin_read().unwrap();
        let q = PreparedQuery::new(&[1.0, 0.0, 0.0, 0.0]);
        let allowed: FxHashSet<EntityKey> = [EntityKey(10), EntityKey(30)].into_iter().collect();
        let res_1hop = search_layer_beam_filtered(&ro, db, &q, 0, 1, 4096, Some(&allowed), true, false).unwrap();
        assert_eq!(res_1hop[0].0, EntityKey(10), "1-hop alone must be trapped behind high-dist filtered bridge");
        let res_2hop = search_layer_beam_filtered(&ro, db, &q, 0, 1, 4096, Some(&allowed), true, true).unwrap();
        assert_eq!(res_2hop[0].0, EntityKey(30), "ACORN 2-hop must bridge past filtered node to exact target");
    }

    #[test]
    fn stack3_apply_delta_source_edit_trash_restore_and_check_index_corruptions() {
        use elmdb_engine::{Engine, RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvRead};
        use elmdb_wire::{CanonicalValue, EntityTarget, WireOp};
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let make_vec_engine = || {
            let reg = Arc::new(
                ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange).with_external(Arc::new(VectorProjection)),
            );
            let eng = Engine::open_with_projections(
                SimKvStore::new(SimKvConfig::default()),
                SimClock::new(1_700_000_000_000),
                Arc::clone(&reg) as _,
            )
            .unwrap();
            let mut fields = BTreeMap::new();
            fields.insert("title".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
            fields.insert("note".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
            let mut indexes = BTreeMap::new();
            indexes.insert(
                "emb".into(),
                RawIndex {
                    kind: RawIndexKind::Vector { fields: vec!["title".into()], dims: 4, quantization: "sq8".into() },
                },
            );
            let mut types = BTreeMap::new();
            types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
            eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();
            eng.execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("d1".into()),
                    fields: vec![("title".into(), CanonicalValue::String("one".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("d2".into()),
                    fields: vec![("title".into(), CanonicalValue::String("two".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("d3".into()),
                    fields: vec![("title".into(), CanonicalValue::String("three".into()))],
                },
            ])
            .unwrap();
            let idx_id = eng.schema().indexes[0].id;
            let k1 = eng.get_row("d1").unwrap().unwrap().key;
            let k2 = eng.get_row("d2").unwrap().unwrap().key;
            let k3 = eng.get_row("d3").unwrap().unwrap().key;
            set_entity_embeddings(&eng, idx_id, k1, &[vec![1.0, 0.0, 0.0, 0.0]]).unwrap();
            set_entity_embeddings(&eng, idx_id, k2, &[vec![0.0, 1.0, 0.0, 0.0]]).unwrap();
            set_entity_embeddings(&eng, idx_id, k3, &[vec![0.0, 0.0, 1.0, 0.0]]).unwrap();
            crate::flush(&eng, idx_id).unwrap();
            (eng, reg, idx_id, k1, k2, k3)
        };

        // 1. P1 #2: `[Patch(source), Trash]` + later `Restore`, and `[Restore, Patch(source)]` retire stale embeddings,
        //    whereas plain `Trash` -> `Restore` WITHOUT source edit preserves and restores them!
        {
            let (eng, reg, idx_id, k1, k2, k3) = make_vec_engine();
            // d1: directly invoke `VectorProjection::apply_entity_delta` for a live entity with a non-source
            // field edit (`changed_fields` = `"note"`, NOT `"title"`) so `ProjectionRegistry`'s field-mask filter
            // cannot short-circuit the call — MUST preserve primary embedding AND keep `pending_count == 0`
            // (kills `!was_live && before.is_some()` and `was_live && source_changed` mutants at lines 1949 & 1958)!
            {
                let (ro, sc) = eng.begin_read_pinned().unwrap();
                let before_row = elmdb_engine::read_packed_row(&ro, &eng.dbs(), k1).unwrap().unwrap();
                let note_fid = sc.type_by_name("Doc").unwrap().field_by_name("note").unwrap().id;
                drop(ro);
                let mut non_source_mask = elmdb_engine::FieldMask::empty();
                non_source_mask.insert(note_fid);
                let delta = elmdb_engine::EntityDelta {
                    key: k1,
                    type_id: before_row.header.type_id,
                    before: Some(before_row.clone()),
                    after: Some(before_row),
                    changed_fields: non_source_mask,
                    liveness_changed: false,
                };
                eng.run_maintenance_write(|txn, sc, dbs| {
                    let def = &sc.indexes[0];
                    let db = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
                    <VectorProjection as ExternalProjection<SimKvStore>>::apply_entity_delta(
                        &VectorProjection,
                        txn,
                        sc,
                        dbs,
                        def,
                        db,
                        &delta,
                    )
                })
                .unwrap();
                let (ro, sc) = eng.begin_read_pinned().unwrap();
                let db = ro.open_subdb_existing(&sc.indexes[0].tree_name(), DbFlags::DEFAULT).unwrap().unwrap();
                let h = vector_health_in_txn(&ro, db, &sc.indexes[0]).unwrap();
                assert_eq!(h.pending_count, 0, "non-source edit must not re-enqueue drained embedding");
                assert!(!crate::read_entity_embeddings(&ro, &eng.dbs(), idx_id, k1, 4).unwrap().is_empty());
            }

            // d1: plain Trash -> Restore preserves primary embedding!
            eng.execute_batch(&[WireOp::Trash { target: elmdb_wire::EntityTarget::ExternalId("d1".into()) }]).unwrap();
            eng.execute_batch(&[WireOp::Restore { target: EntityTarget::ExternalId("d1".into()) }]).unwrap();
            crate::flush(&eng, idx_id).unwrap();
            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert!(!crate::read_entity_embeddings(&ro, &eng.dbs(), idx_id, k1, 4).unwrap().is_empty());
            drop(ro);

            // d2: `[Patch(title), Trash]` in one batch -> deletes stale primary embedding so Restore does NOT bring it back!
            eng.execute_batch(&[
                WireOp::Patch {
                    target: EntityTarget::ExternalId("d2".into()),
                    fields: vec![("title".into(), CanonicalValue::String("two-edited".into()))],
                },
                WireOp::Trash { target: EntityTarget::ExternalId("d2".into()) },
            ])
            .unwrap();
            eng.execute_batch(&[WireOp::Restore { target: EntityTarget::ExternalId("d2".into()) }]).unwrap();
            crate::flush(&eng, idx_id).unwrap();
            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert!(crate::read_entity_embeddings(&ro, &eng.dbs(), idx_id, k2, 4).unwrap().is_empty());
            drop(ro);

            // d3: `Trash`, then `[Restore, Patch(title)]` in one batch -> retires stale pre-trash embedding!
            eng.execute_batch(&[WireOp::Trash { target: EntityTarget::ExternalId("d3".into()) }]).unwrap();
            eng.execute_batch(&[
                WireOp::Restore { target: EntityTarget::ExternalId("d3".into()) },
                WireOp::Patch {
                    target: EntityTarget::ExternalId("d3".into()),
                    fields: vec![("title".into(), CanonicalValue::String("three-edited".into()))],
                },
            ])
            .unwrap();
            crate::flush(&eng, idx_id).unwrap();
            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert!(crate::read_entity_embeddings(&ro, &eng.dbs(), idx_id, k3, 4).unwrap().is_empty());
            drop(ro);
            assert!(reg.check(&eng, None).unwrap().is_ok());
        }

        // 2. Comprehensive `VectorProjection::check_index` corruption sensitivity!
        type HnswMutateFn<'a> =
            &'a dyn Fn(&mut <SimKvStore as KvStore>::RwTxn, SubDbHandle, &elmdb_engine::IndexDef, EntityKey, EntityKey);
        let check_corrupt = |mutate: HnswMutateFn<'_>| -> Vec<elmdb_projections::IndexMismatch> {
            let (eng, reg, _, k1, k2, _) = make_vec_engine();
            assert!(reg.check(&eng, None).unwrap().is_ok());
            eng.run_maintenance_write(|txn, sc, _dbs| {
                let def = &sc.indexes[0];
                let db = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
                mutate(txn, db, def, k1, k2);
                Ok(())
            })
            .unwrap();
            reg.check(&eng, None).unwrap().mismatches
        };

        // db == None and non-Vector kind directly on VectorProjection::check_index
        {
            let (eng, _, _, _, _, _) = make_vec_engine();
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            let mut bad_def = sc.indexes[0].clone();
            assert!(
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &VectorProjection,
                    &ro,
                    &sc,
                    &eng.dbs(),
                    &bad_def,
                    None
                )
                .unwrap()[0]
                    .detail
                    .contains("missing")
            );
            bad_def.kind = elmdb_engine::IndexKind::Value {
                fields: vec![elmdb_engine::FieldId(1)],
                unique: false,
                store_ext_id: true,
                include: vec![],
                preview_field: None,
            };
            let db = ro.open_subdb_existing(&sc.indexes[0].tree_name(), DbFlags::DEFAULT).unwrap();
            assert!(
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &VectorProjection,
                    &ro,
                    &sc,
                    &eng.dbs(),
                    &bad_def,
                    db
                )
                .unwrap()[0]
                    .detail
                    .contains("not Vector")
            );
        }

        // Corrupt meta, missing meta in non-empty sub-DB, meta dims mismatch
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.put(db, &[TAG_META], b"short").unwrap();
            })[0]
                .detail
                .contains("corrupt HNSW meta")
        );
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.del(db, &[TAG_META]).unwrap();
            })[0]
                .detail
                .contains("TAG_META missing")
        );
        assert!(
            check_corrupt(&|t, db, def, _, _| {
                let mut m = load_meta_or_init(t, db, def).unwrap();
                m.dims = 8;
                t.put(db, &[TAG_META], &m.encode()).unwrap();
            })[0]
                .detail
                .contains("HNSW meta mismatch")
        );

        // Corrupt live_map key/value, duplicate node_id reference, missing target node
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.put(db, &[TAG_LIVE_MAP, 1, 2], b"x").unwrap();
            })[0]
                .detail
                .contains("corrupt live_map key")
        );
        assert!(
            check_corrupt(&|t, db, _, k1, _| {
                t.put(db, &live_map_key(k1, 0), b"x").unwrap();
            })[0]
                .detail
                .contains("corrupt live_map value")
        );
        assert!(
            check_corrupt(&|t, db, _, k1, k2| {
                let lm1 = LiveMapping::decode(&t.get(db, &live_map_key(k1, 0)).unwrap().unwrap()).unwrap();
                let mut lm2 = LiveMapping::decode(&t.get(db, &live_map_key(k2, 0)).unwrap().unwrap()).unwrap();
                lm2.node_id = lm1.node_id;
                t.put(db, &live_map_key(k2, 0), &lm2.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("duplicate live_map"))
        );
        assert!(
            check_corrupt(&|t, db, _, k1, _| {
                let mut lm1 = LiveMapping::decode(&t.get(db, &live_map_key(k1, 0)).unwrap().unwrap()).unwrap();
                lm1.node_id = Some(999);
                t.put(db, &live_map_key(k1, 0), &lm1.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("missing HNSW node"))
        );

        // Corrupt TAG_NODES key/value, nid >= next_node_id, quantization mismatch, level > max_level, metadata mismatch
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.put(db, &[TAG_NODES, 1], b"x").unwrap();
            })[0]
                .detail
                .contains("corrupt HNSW node key")
        );
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.put(db, &node_key(0), b"bad").unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("corrupt HNSW node 0"))
        );
        assert!(
            check_corrupt(&|t, db, def, _, _| {
                let mut m = load_meta_or_init(t, db, def).unwrap();
                m.next_node_id = 1;
                t.put(db, &[TAG_META], &m.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("next_node_id"))
        );
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                let mut n = load_node(t, db, 0, 4).unwrap();
                n.vec = QuantVec::from_f32(&[1.0, 0.0, 0.0, 0.0], Quantization::Sq4);
                t.put(db, &node_key(0), &n.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("quantization mismatch"))
        );
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                let mut n = load_node(t, db, 0, 4).unwrap();
                n.level = 5;
                n.neighbors = vec![vec![1], vec![], vec![], vec![], vec![], vec![]];
                t.put(db, &node_key(0), &n.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("meta.max_level"))
        );
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                let mut n = load_node(t, db, 0, 4).unwrap();
                n.chunk = 77;
                t.put(db, &node_key(0), &n.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("metadata mismatch"))
        );

        // Degree cap exceeded, self-loop, duplicate neighbor, dangling neighbor, isolated node, entry_point corruptions
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                let mut n = load_node(t, db, 0, 4).unwrap();
                n.neighbors[0] = (0..=(HNSW_M0 as u32)).collect();
                t.put(db, &node_key(0), &n.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("exceeds cap"))
        );
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                let mut n = load_node(t, db, 0, 4).unwrap();
                n.neighbors[0] = vec![0, 1, 1, 777];
                t.put(db, &node_key(0), &n.encode()).unwrap();
            })
            .len()
                >= 3
        );
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                let mut n = load_node(t, db, 0, 4).unwrap();
                n.neighbors[0].clear();
                t.put(db, &node_key(0), &n.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("isolated"))
        );
        assert!(
            check_corrupt(&|t, db, def, _, _| {
                let mut m = load_meta_or_init(t, db, def).unwrap();
                m.entry_point = None;
                t.put(db, &[TAG_META], &m.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("entry_point is None"))
        );
        assert!(
            check_corrupt(&|t, db, def, _, _| {
                let mut m = load_meta_or_init(t, db, def).unwrap();
                m.entry_point = Some(999);
                t.put(db, &[TAG_META], &m.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("entry_point 999 missing"))
        );
        assert!(
            check_corrupt(&|t, db, def, _, _| {
                let mut m = load_meta_or_init(t, db, def).unwrap();
                m.max_level = 7;
                t.put(db, &[TAG_META], &m.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("!= meta.max_level"))
        );

        // TAG_PENDING corruptions: bad key, bad value, missing pending for undrained live_map, Delete conflict, count mismatch
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.put(db, &[TAG_PENDING, 1], b"x").unwrap();
            })[0]
                .detail
                .contains("corrupt vec_pending key")
        );
        assert!(
            check_corrupt(&|t, db, _, k1, _| {
                t.put(db, &pending_key(k1, 0), &[0xFF]).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("corrupt vec_pending value"))
        );
        assert!(
            check_corrupt(&|t, db, _, k1, _| {
                let mut lm = LiveMapping::decode(&t.get(db, &live_map_key(k1, 0)).unwrap().unwrap()).unwrap();
                lm.node_id = None;
                t.put(db, &live_map_key(k1, 0), &lm.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("missing from vec_pending"))
        );
        assert!(
            check_corrupt(&|t, db, _, k1, _| {
                let mut bad_op = [0u8; 9];
                bad_op[0] = 0x02;
                t.put(db, &pending_key(k1, 0), &bad_op).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("corrupt vec_pending value"))
        );
        // Duplicate `TAG_PENDING` for an already-drained `(ek, chunk)` with matching `vec_gen`
        // must be skipped by `drain_pending_in_txn` without allocating a duplicate HNSW node
        // (kills `lm.vec_gen != gen_id || lm.node_id.is_some()` `|| -> &&`).
        {
            let (eng_dup, _, _, k1, _, _) = make_vec_engine();
            eng_dup
                .run_maintenance_write(|txn, sc, dbs| {
                    let def = &sc.indexes[0];
                    let db = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
                    let lm = LiveMapping::decode(&txn.get(db, &live_map_key(k1, 0))?.unwrap())?;
                    assert!(lm.node_id.is_some());
                    let meta_before = HnswMeta::decode(&txn.get(db, &[TAG_META])?.unwrap())?;
                    txn.put(db, &pending_key(k1, 0), &PendingUpsert(lm.vec_gen).encode())?;
                    let mut m_inc = meta_before;
                    m_inc.pending_count += 1;
                    txn.put(db, &[TAG_META], &m_inc.encode())?;
                    let (dr, did_work) = drain_pending_in_txn(txn, dbs, def, db, 16)?;
                    assert!(did_work);
                    assert_eq!(dr.processed, 1);
                    let meta_after = HnswMeta::decode(&txn.get(db, &[TAG_META])?.unwrap())?;
                    assert_eq!(
                        meta_after.next_node_id, meta_before.next_node_id,
                        "already-drained node with matching gen must not allocate a duplicate HNSW node"
                    );
                    Ok(())
                })
                .unwrap();
        }

        // Additional mutant-killing checks for `check_index` caps, empty sub-DB, and layer-level invariant:
        // a) Empty vector sub-DB (0 entries, no TAG_META) is valid (kills `txn.entries(db)? > 0 -> >=`).
        {
            let (eng, _, _, _, _, _) = make_vec_engine();
            eng.run_maintenance_write(|txn, sc, _dbs| {
                let db = txn.open_subdb(&sc.indexes[0].tree_name(), DbFlags::DEFAULT)?;
                for target in [db, eng.dbs().embeddings] {
                    let mut keys = Vec::new();
                    {
                        let mut cur = txn.cursor(target)?;
                        let mut step = cur.first()?;
                        while let Some((k, _)) = step {
                            keys.push(k.to_vec());
                            step = cur.next()?;
                        }
                    }
                    for k in keys {
                        txn.del(target, &k)?;
                    }
                }
                Ok(())
            })
            .unwrap();
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            let db = ro.open_subdb_existing(&sc.indexes[0].tree_name(), DbFlags::DEFAULT).unwrap();
            assert!(
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &VectorProjection,
                    &ro,
                    &sc,
                    &eng.dbs(),
                    &sc.indexes[0],
                    db,
                )
                .unwrap()
                .is_empty()
            );
        }
        // b) >16 corruptions cap strictly at MAX_MISMATCHES = 16 even when a single node triggers
        //    multiple `push_mismatch` calls right across the 14 -> 15 -> 16 -> 17 boundary (kills `< -> <=` at line 2059).
        assert_eq!(
            check_corrupt(&|t, db, _, _, _| {
                // 7 corrupt nodes >= next_node_id -> 2 mismatches each = 14 mismatches; then node 107 triggers
                // `nid >= next_node_id` (15th), `quantization mismatch` (16th), AND `level > max_level`
                // (would be 17th if `<` mutated to `<=`) in the SAME loop iteration!
                for i in 100u32..107u32 {
                    t.put(db, &node_key(i), b"bad").unwrap();
                }
                let mut multi_bad = load_node(t, db, 0, 4).unwrap();
                multi_bad.vec = QuantVec::from_f32(&[1.0, 0.0, 0.0, 0.0], Quantization::Sq4);
                multi_bad.level = 9;
                multi_bad.neighbors = vec![vec![]; 10];
                t.put(db, &node_key(107), &multi_bad.encode()).unwrap();
            })
            .len(),
            16
        );
        // c) 2 corrupt TAG_NODES records return >= 2 mismatches (kills `>= -> <` at line 2203).
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.put(db, &node_key(0), b"bad0").unwrap();
                t.put(db, &node_key(1), b"bad1").unwrap();
            })
            .len()
                >= 2
        );
        // d) Layer-1 edge pointing to a level-0 neighbor (kills `(nb_level as usize) < l -> false` at line 2296).
        assert!(
            check_corrupt(&|t, db, def, _, _| {
                let mut m = load_meta_or_init(t, db, def).unwrap();
                m.max_level = 1;
                m.entry_point = Some(0);
                t.put(db, &[TAG_META], &m.encode()).unwrap();
                let mut n0 = load_node(t, db, 0, 4).unwrap();
                n0.level = 1;
                n0.neighbors = vec![vec![1], vec![1]];
                t.put(db, &node_key(0), &n0.encode()).unwrap();
                let mut n1 = load_node(t, db, 1, 4).unwrap();
                n1.level = 0;
                n1.neighbors = vec![vec![0]];
                t.put(db, &node_key(1), &n1.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("with level 0"))
        );
        // e) 2 isolated nodes (empty layer 0) return >= 2 mismatches (kills `>= -> <` at line 2338).
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                for nid in [0u32, 1u32] {
                    let mut n = load_node(t, db, nid, 4).unwrap();
                    n.neighbors[0].clear();
                    t.put(db, &node_key(nid), &n.encode()).unwrap();
                }
            })
            .iter()
            .filter(|m| m.detail.contains("isolated"))
            .count()
                >= 2
        );
        // f) 2 corrupt TAG_PENDING values return >= 2 mismatches (kills `>= -> <` at line 2388).
        assert!(
            check_corrupt(&|t, db, _, k1, k2| {
                t.put(db, &pending_key(k1, 0), &[0xFF]).unwrap();
                t.put(db, &pending_key(k2, 0), &[0xFF]).unwrap();
            })
            .iter()
            .filter(|m| m.detail.contains("corrupt vec_pending value"))
            .count()
                >= 2
        );
        // g) 2 undrained live_map entries missing from TAG_PENDING return >= 2 mismatches (kills `>= -> <` at line 2397).
        assert!(
            check_corrupt(&|t, db, _, k1, k2| {
                for k in [k1, k2] {
                    let mut lm = LiveMapping::decode(&t.get(db, &live_map_key(k, 0)).unwrap().unwrap()).unwrap();
                    lm.node_id = None;
                    t.put(db, &live_map_key(k, 0), &lm.encode()).unwrap();
                }
            })
            .iter()
            .filter(|m| m.detail.contains("missing from vec_pending"))
            .count()
                >= 2
        );
        // h) Stored quantized vector mismatch (valid SQ8 framing & matching quantization tag, but swapped/corrupted
        //    vector data vs primary `dbs.embeddings`) MUST be caught by `check_index`.
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                let mut n0 = load_node(t, db, 0, 4).unwrap();
                n0.vec = QuantVec::from_f32(&[0.0, 0.0, 1.0, 0.0], Quantization::Sq8);
                t.put(db, &node_key(0), &n0.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("stored vector mismatch"))
        );
        // i) `node.vec_gen >= meta.next_vec_gen` MUST be caught.
        assert!(
            check_corrupt(&|t, db, def, _, _| {
                let m = load_meta_or_init(t, db, def).unwrap();
                let mut n0 = load_node(t, db, 0, 4).unwrap();
                n0.vec_gen = m.next_vec_gen;
                t.put(db, &node_key(0), &n0.encode()).unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("meta.next_vec_gen"))
        );
        // j) Unknown table tag (> TAG_LIVE_MAP) MUST be caught.
        assert!(
            check_corrupt(&|t, db, _, _, _| {
                t.put(db, &[TAG_LIVE_MAP + 1, 0xAA], b"stray").unwrap();
            })
            .iter()
            .any(|m| m.detail.contains("unknown HNSW table tag 0x04"))
        );
        // k) Disconnected component (`{0 <-> 1}` with `entry_point = 0` and `{2 <-> 3}` unreachable) MUST be
        //    caught with exact unreachable count, while valid asymmetric M0 pruning (`2 -> [1]`, `1 -> [0]`)
        //    passes cleanly with 0 mismatches.
        {
            let (eng, _, idx_id, _, _, _) = make_vec_engine();
            // Add one more entity (node 3) and drain so we have a 4-node graph.
            eng.execute_batch(&[WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("d4".into()),
                fields: vec![("title".into(), CanonicalValue::String("four".into()))],
            }])
            .unwrap();
            let k4 = eng.get_row("d4").unwrap().unwrap().key;
            set_entity_embeddings(&eng, idx_id, k4, &[vec![0.0, 0.0, 0.0, 1.0]]).unwrap();
            crate::flush(&eng, idx_id).unwrap();

            // Rewrite neighbor lists into a valid asymmetric graph: 0<->1, 2->[1], 3->[2] (weakly connected).
            eng.run_maintenance_write(|txn, sc, _dbs| {
                let db = txn.open_subdb(&sc.indexes[0].tree_name(), DbFlags::DEFAULT)?;
                let mut m = load_meta_or_init(txn, db, &sc.indexes[0])?;
                m.entry_point = Some(0);
                m.max_level = 0;
                txn.put(db, &[TAG_META], &m.encode())?;
                for (nid, nb) in [(0u32, vec![1u32]), (1, vec![0]), (2, vec![1]), (3, vec![2])] {
                    let mut n = load_node(txn, db, nid, 4)?;
                    n.level = 0;
                    n.neighbors = vec![nb];
                    txn.put(db, &node_key(nid), &n.encode())?;
                }
                Ok(())
            })
            .unwrap();
            {
                let (ro, sc) = eng.begin_read_pinned().unwrap();
                let db = ro.open_subdb_existing(&sc.indexes[0].tree_name(), DbFlags::DEFAULT).unwrap();
                let ok_mismatches = <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &VectorProjection,
                    &ro,
                    &sc,
                    &eng.dbs(),
                    &sc.indexes[0],
                    db,
                )
                .unwrap();
                assert!(ok_mismatches.is_empty(), "valid asymmetric graph must pass check(): {ok_mismatches:?}");
            }

            // Split into two disconnected components: `{0 <-> 1}` and `{2 <-> 3}` (every node has degree >= 1!).
            eng.run_maintenance_write(|txn, sc, _dbs| {
                let db = txn.open_subdb(&sc.indexes[0].tree_name(), DbFlags::DEFAULT)?;
                for (nid, nb) in [(0u32, vec![1u32]), (1, vec![0]), (2, vec![3]), (3, vec![2])] {
                    let mut n = load_node(txn, db, nid, 4)?;
                    n.level = 0;
                    n.neighbors = vec![nb];
                    txn.put(db, &node_key(nid), &n.encode())?;
                }
                Ok(())
            })
            .unwrap();
            {
                let (ro, sc) = eng.begin_read_pinned().unwrap();
                let db = ro.open_subdb_existing(&sc.indexes[0].tree_name(), DbFlags::DEFAULT).unwrap();
                let bad_mismatches = <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &VectorProjection,
                    &ro,
                    &sc,
                    &eng.dbs(),
                    &sc.indexes[0],
                    db,
                )
                .unwrap();
                assert!(
                    bad_mismatches.iter().any(|m| m.detail.contains("2 node(s) unreachable from entry_point 0")),
                    "disconnected components must be flagged with exact count: {bad_mismatches:?}"
                );
            }
        }
    }

    #[test]
    fn stack5_acorn_two_hop_caps_enforce_expansion_probe_and_visit_bounds() {
        // 1. Verify default `acorn_two_hop_caps` arithmetic (kills `/ -> *` and `saturating_mul(2)`).
        assert_eq!(acorn_two_hop_caps(1, 0), (4096, 2048, 8192));
        assert_eq!(acorn_two_hop_caps(200, 100), (6400, 3200, 12800));
        assert_eq!(acorn_two_hop_caps(1, 10_000), (10_000, 5000, 20_000));

        // 2. Build a small deterministic Layer-0 graph via `DurabilityGate` where `ef = 1` and
        //    entry node 0 (allowed, `d = 0.4`) fills the beam so neither filtered bridge (`d = 1.0 > 0.4`)
        //    enters `candidates` — targets 2 (`d = 0.05`) and 4 (`d = 0.0`) are ONLY reachable via ACORN 2-hop!
        let store = SimKvStore::new(SimKvConfig::default());
        let mut w = store.begin_write().unwrap();
        let db = w.open_subdb("acorn_caps", DbFlags::DEFAULT).unwrap();
        let put_node = |w: &mut <SimKvStore as KvStore>::RwTxn,
                        db: SubDbHandle,
                        nid: u32,
                        ek: u64,
                        v: [f32; 4],
                        neighbors: Vec<u32>| {
            let node = PackedHnswNode {
                entity: EntityKey(ek),
                chunk: 0,
                vec_gen: 1,
                level: 0,
                vec: QuantVec::F32(v.to_vec()),
                neighbors: vec![neighbors],
            };
            w.put(db, &node_key(nid), &node.encode()).unwrap();
            let lm = LiveMapping { vec_gen: 1, node_id: Some(nid) };
            w.put(db, &live_map_key(EntityKey(ek), 0), &lm.encode()).unwrap();
        };
        put_node(&mut w, db, 0, 100, [0.6, 0.8, 0.0, 0.0], vec![1, 3]);
        put_node(&mut w, db, 1, 101, [0.0, 1.0, 0.0, 0.0], vec![10, 11, 2]);
        put_node(&mut w, db, 10, 110, [0.0, 0.0, 1.0, 0.0], vec![]);
        put_node(&mut w, db, 11, 111, [0.0, 0.0, 0.0, 1.0], vec![]);
        put_node(&mut w, db, 2, 2, [0.95, 0.31, 0.0, 0.0], vec![]);
        put_node(&mut w, db, 3, 103, [0.0, 1.0, 0.0, 0.0], vec![4]);
        put_node(&mut w, db, 4, 4, [1.0, 0.0, 0.0, 0.0], vec![]);
        w.commit().unwrap();

        let ro = store.begin_read().unwrap();
        let q = PreparedQuery::new(&[1.0, 0.0, 0.0, 0.0]);
        let mut allowed = FxHashSet::default();
        allowed.insert(EntityKey(100));
        allowed.insert(EntityKey(2));
        allowed.insert(EntityKey(4));

        // Generous caps: both bridges expand and the strictly best 2-hop target `EntityKey(4)` wins.
        let all =
            search_layer_beam_filtered_with_caps(&ro, db, &q, 0, 1, 100, 10, 100, Some(&allowed), true, true).unwrap();
        assert_eq!(all[0].0, EntityKey(4), "generous caps must find best 2-hop target EntityKey(4): {all:?}");

        // (a) `max_two_hop = 1`: ONLY bridge 1 expands (winner is EntityKey(2), NOT EntityKey(4)).
        //     Kills `two_hop_expansions < max_two_hop` (`< -> <=`) AND `two_hop_expansions += 1` (`+= -> *=`)!
        let cap_exp =
            search_layer_beam_filtered_with_caps(&ro, db, &q, 0, 1, 100, 1, 100, Some(&allowed), true, true).unwrap();
        assert_eq!(cap_exp[0].0, EntityKey(2), "max_two_hop=1 must stop after bridge 1: {cap_exp:?}");

        // (b) `max_two_hop_probes = 2` (with generous `max_visits = 100`): bridge 1 probes 10 & 11 and stops
        //     BEFORE probing neighbor index 2 (EntityKey(2)), and bridge 3 cannot start either -> entry EntityKey(100) wins!
        //     Kills `two_hop_probes < max_two_hop_probes` (`< -> <=`), `|| -> &&` (probe side), and `two_hop_probes += 1` (`+= -> *=`)!
        let cap_probes =
            search_layer_beam_filtered_with_caps(&ro, db, &q, 0, 1, 100, 10, 2, Some(&allowed), true, true).unwrap();
        assert_eq!(
            cap_probes[0].0,
            EntityKey(100),
            "max_two_hop_probes=2 must stop before 3rd neighbor: {cap_probes:?}"
        );
        // At `max_two_hop_probes = 3`, bridge 1 reaches EntityKey(2) on probe #3, then bridge 3 cannot expand (`3 < 3` false)!
        let cap_probes3 =
            search_layer_beam_filtered_with_caps(&ro, db, &q, 0, 1, 100, 10, 3, Some(&allowed), true, true).unwrap();
        assert_eq!(
            cap_probes3[0].0,
            EntityKey(2),
            "max_two_hop_probes=3 must stop after EntityKey(2): {cap_probes3:?}"
        );

        // (c) `max_visits = 2`: visited = {0, 1} (len 2 == max_visits) -> bridge 1 cannot start 2-hop!
        //     Kills `visited.len() < max_visits` (`< -> <=`)!
        let cap_vis2 =
            search_layer_beam_filtered_with_caps(&ro, db, &q, 0, 1, 2, 10, 100, Some(&allowed), true, true).unwrap();
        assert_eq!(cap_vis2[0].0, EntityKey(100), "max_visits=2 must stop 2-hop when visited.len()==2: {cap_vis2:?}");
        drop(ro);

        // For inner `visited.len() >= max_visits` break: bridge 1 has 2 allowed neighbors [2, 4] and `max_visits = 3`.
        let mut w2 = store.begin_write().unwrap();
        let db2 = w2.open_subdb("acorn_caps2", DbFlags::DEFAULT).unwrap();
        put_node(&mut w2, db2, 0, 100, [0.6, 0.8, 0.0, 0.0], vec![1]);
        put_node(&mut w2, db2, 1, 101, [0.0, 1.0, 0.0, 0.0], vec![2, 4]);
        put_node(&mut w2, db2, 2, 2, [0.95, 0.31, 0.0, 0.0], vec![]);
        put_node(&mut w2, db2, 4, 4, [1.0, 0.0, 0.0, 0.0], vec![]);
        w2.commit().unwrap();
        let ro2 = store.begin_read().unwrap();
        // visited = {0} -> 1-hop adds 1 (len=2 < 3) -> inner 2-hop adds 2 (len=3 >= 3) -> inner break stops before 4!
        let cap_vis3 =
            search_layer_beam_filtered_with_caps(&ro2, db2, &q, 0, 1, 3, 10, 100, Some(&allowed), true, true).unwrap();
        assert_eq!(cap_vis3[0].0, EntityKey(2), "inner visited.len() >= max_visits must break before 4: {cap_vis3:?}");
    }

    #[test]
    fn mem_hnsw_txn_kv_mut_contract() {
        let mut txn = MemHnswTxn { map: BTreeMap::new() };
        let db = SubDbHandle::from_raw(0);
        assert!(txn.open_subdb("x", DbFlags::DEFAULT).is_err());
        assert!(txn.cursor(db).is_err());
        assert_eq!(txn.open_subdb_existing("x", DbFlags::DEFAULT).unwrap(), None);
        assert_eq!(txn.txnid(), 0);
        assert_eq!(txn.entries(db).unwrap(), 0);
        assert_eq!(txn.get(db, b"a").unwrap(), None);
        assert!(txn.put_no_overwrite(db, b"a", b"1").unwrap());
        assert!(!txn.put_no_overwrite(db, b"a", b"2").unwrap());
        assert_eq!(txn.entries(db).unwrap(), 1);
        assert_eq!(txn.get(db, b"a").unwrap().as_deref(), Some(&b"1"[..]));
        txn.put(db, b"a", b"3").unwrap();
        assert_eq!(txn.get(db, b"a").unwrap().as_deref(), Some(&b"3"[..]));
        assert!(txn.del(db, b"a").unwrap());
        assert!(!txn.del(db, b"a").unwrap());
        assert_eq!(txn.get(db, b"a").unwrap(), None);
        txn.put(db, b"b", b"4").unwrap();
        txn.truncate(db).unwrap();
        assert!(txn.map.is_empty());
        let mut cur = MemHnswCursor;
        assert!(cur.first().is_err());
        assert!(cur.last().is_err());
        assert!(cur.seek_ge(b"a").is_err());
        assert!(cur.seek_exact(b"a").is_err());
        assert!(cur.next().is_err());
        assert!(cur.prev().is_err());
    }

    #[test]
    fn stage1c2b_check_index_reports_corrupt_primary_embedding_and_stray_keys() {
        use elmdb_engine::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_wire::{CanonicalValue, WireOp};
        use std::collections::BTreeMap;

        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, elmdb_sim::SimClock::new(1_000)).unwrap();
        let raw = RawSchema {
            types: BTreeMap::from([(
                "Doc".into(),
                RawType {
                    fields: BTreeMap::from([(
                        "title".into(),
                        RawField { kind: RawFieldKind::String, optional: false, nullable: false },
                    )]),
                    indexes: BTreeMap::from([(
                        "emb".into(),
                        RawIndex {
                            kind: RawIndexKind::Vector {
                                fields: vec!["title".into()],
                                dims: 4,
                                quantization: "sq8".into(),
                            },
                        },
                    )]),
                    ..Default::default()
                },
            )]),
            relations: BTreeMap::new(),
        };
        eng.set_schema(&raw).unwrap();
        eng.execute_batch(&[WireOp::Create {
            type_name: "Doc".into(),
            external_id: Some("d1".into()),
            fields: vec![("title".into(), CanonicalValue::String("hello".into()))],
        }])
        .unwrap();
        let ek = eng.get_row("d1").unwrap().unwrap().key;
        let def = eng.schema().indexes.iter().find(|i| i.name == "emb").unwrap().clone();
        let vproj = VectorProjection;
        set_entity_embeddings(&eng, def.id, ek, &[vec![1.0, 0.0, 0.0, 0.0]]).unwrap();

        let run_check = || {
            eng.with_read_pinned(|ro, schema| {
                let d = schema.index_by_id(def.id).unwrap();
                let db = ro.open_subdb_existing(&d.tree_name(), DbFlags::DEFAULT)?;
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(&vproj, ro, schema, &eng.dbs(), d, db)
            })
            .unwrap()
        };
        // Pre-drain check (`actual_pending_count == 1`): kills `+ actual_pending_count` -> `-`.
        assert!(run_check().is_empty());
        drain_pending_batch(&eng, def.id, 16).unwrap();
        assert!(run_check().is_empty());

        // 1. Stray key under `TAG_META` prefix (`[TAG_META, 0x01]`) is caught by `txn.entries(db)` total check!
        eng.run_maintenance_write(|txn, schema, _dbs| {
            let d = schema.index_by_id(def.id).unwrap();
            let db = txn.open_subdb(&d.tree_name(), DbFlags::DEFAULT)?;
            txn.put(db, &[TAG_META, 0x01], b"stray")?;
            Ok(())
        })
        .unwrap();
        let m_stray = run_check();
        assert!(m_stray.iter().any(|m| m.detail.contains("stray")), "got {m_stray:?}");
        eng.run_maintenance_write(|txn, schema, _dbs| {
            let d = schema.index_by_id(def.id).unwrap();
            let db = txn.open_subdb(&d.tree_name(), DbFlags::DEFAULT)?;
            txn.del(db, &[TAG_META, 0x01])?;
            Ok(())
        })
        .unwrap();
        assert!(run_check().is_empty());

        // 2. Corrupt primary embedding in `dbs.embeddings` reports `IndexMismatch` instead of `Err(Corrupted)`.
        eng.run_maintenance_write(|txn, _schema, dbs| {
            txn.put(dbs.embeddings, &primary_emb_key(def.id, ek, 0), &[0x01])?;
            Ok(())
        })
        .unwrap();
        let m_emb = run_check();
        assert!(m_emb.iter().any(|m| m.detail.contains("corrupt primary embedding")), "got {m_emb:?}");
        assert!(
            m_emb.iter().any(|m| m.detail.contains("live_map")),
            "check_index must continue past first corrupt primary embedding: {m_emb:?}"
        );

        // 3. Corrupt `TAG_LIVE_MAP` & `TAG_PENDING` records do NOT early-return before unknown-tag/stray checks.
        set_entity_embeddings(&eng, def.id, ek, &[vec![1.0, 0.0, 0.0, 0.0]]).unwrap();
        drain_pending_batch(&eng, def.id, 16).unwrap();
        eng.run_maintenance_write(|txn, sc, _dbs| {
            let db = txn.open_subdb(&sc.indexes[0].tree_name(), DbFlags::DEFAULT)?;
            txn.put(db, &[TAG_LIVE_MAP, 0x01], b"bad-live")?;
            txn.put(db, &[TAG_PENDING, 0x02], b"bad-pending")?;
            txn.put(db, &[0xFE, 0x01], b"stray-tag")?;
            Ok(())
        })
        .unwrap();
        let m_multi = run_check();
        assert!(m_multi.iter().any(|m| m.detail.contains("corrupt live_map")), "got {m_multi:?}");
        assert!(m_multi.iter().any(|m| m.detail.contains("corrupt vec_pending")), "got {m_multi:?}");
        assert!(m_multi.iter().any(|m| m.detail.contains("unknown") || m.detail.contains("stray")), "got {m_multi:?}");

        // 3b. >16 corrupt `TAG_LIVE_MAP` / `TAG_PENDING` keys cap strictly at MAX_MISMATCHES = 16.
        eng.run_maintenance_write(|txn, sc, _dbs| {
            let db = txn.open_subdb(&sc.indexes[0].tree_name(), DbFlags::DEFAULT)?;
            for i in 0u8..17 {
                txn.put(db, &[TAG_LIVE_MAP, i], b"bad-live")?;
                txn.put(db, &[TAG_PENDING, i], b"bad-pending")?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(run_check().len(), 16, "corrupt live_map/pending must cap strictly at 16");

        // 4. `db == None`: reports missing sub-DB when >= 1 live embedding exists, clean when only
        //    other-index embeddings or trashed-entity embeddings exist, and clean when 0 embeddings exist.
        let m_none_with_emb = eng
            .with_read_pinned(|ro, schema| {
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &vproj,
                    ro,
                    schema,
                    &eng.dbs(),
                    &schema.indexes[0],
                    None,
                )
            })
            .unwrap();
        assert!(
            m_none_with_emb.iter().any(|m| m.detail.contains("vector sub-DB missing")),
            "live embeddings with db==None must report missing sub-DB: {m_none_with_emb:?}"
        );
        // Replace `def.id`'s embedding with an embedding for a DIFFERENT index (`IndexId(99)`) on the LIVE entity `d1`:
        // `db == None` MUST be clean (kills `k.len() != 16 || k[0..4] != prefix` -> `&&`)!
        eng.run_maintenance_write(|txn, _sc, dbs| {
            txn.del(dbs.embeddings, &primary_emb_key(def.id, ek, 0))?;
            txn.put(dbs.embeddings, &primary_emb_key(IndexId(99), ek, 0), b"other-idx")?;
            Ok(())
        })
        .unwrap();
        let m_none_other_idx = eng
            .with_read_pinned(|ro, schema| {
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &vproj,
                    ro,
                    schema,
                    &eng.dbs(),
                    &schema.indexes[0],
                    None,
                )
            })
            .unwrap();
        assert!(
            m_none_other_idx.is_empty(),
            "other-index embedding on live entity with db==None must be clean: {m_none_other_idx:?}"
        );
        // Restore `def.id`'s embedding on `d1`, then trash `d1`: `db == None` MUST be clean (kills `!is_trashed && ... -> ||`)!
        set_entity_embeddings(&eng, def.id, ek, &[vec![1.0, 0.0, 0.0, 0.0]]).unwrap();
        eng.execute_batch(&[WireOp::Trash { target: elmdb_wire::EntityTarget::ExternalId("d1".into()) }]).unwrap();
        let m_none_trashed = eng
            .with_read_pinned(|ro, schema| {
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &vproj,
                    ro,
                    schema,
                    &eng.dbs(),
                    &schema.indexes[0],
                    None,
                )
            })
            .unwrap();
        assert!(m_none_trashed.is_empty(), "trashed entity embedding with db==None must be clean: {m_none_trashed:?}");
        eng.run_maintenance_write(|txn, _sc, dbs| {
            let mut keys = Vec::new();
            {
                let mut cur = txn.cursor(dbs.embeddings)?;
                let mut step = cur.first()?;
                while let Some((k, _)) = step {
                    keys.push(k.to_vec());
                    step = cur.next()?;
                }
            }
            for k in keys {
                txn.del(dbs.embeddings, &k)?;
            }
            Ok(())
        })
        .unwrap();
        let m_none_clean = eng
            .with_read_pinned(|ro, schema| {
                <VectorProjection as ExternalProjection<SimKvStore>>::check_index(
                    &vproj,
                    ro,
                    schema,
                    &eng.dbs(),
                    &schema.indexes[0],
                    None,
                )
            })
            .unwrap();
        assert!(m_none_clean.is_empty(), "empty embeddings with db==None must be clean: {m_none_clean:?}");
    }
}
