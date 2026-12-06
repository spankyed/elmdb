//! Dynamic Zhang-Lofgren-Goel Push PageRank projection (1 sub-DB per rank index, 1-byte table tags).
//!
//! Maintains the exact linear residual invariant for every live entity `v` of `type_id`:
//!   `r(v) = (1 - α) + α * Σ_{u -> v, out_w(u) > 0} (w(u, v) / out_w(u)) * x(u) - x(v)`
//!
//! Online L1 error bound: `||x_exact - x||_1 <= (Σ_v |r(v)|) / (1 - α)`.
//!
//! Layout inside the index's pooled `SubDbSlot`:
//! - `0x00` -> `RankMeta { damping: f64, epsilon: f64, node_count: u64 }`
//! - `0x01 || EntityKey(8B BE)` -> `RankNode { x: f64, r: f64, out_weight: f64 }` (24 B LE)
//! - `0x02 || inv_sortable_f64(x)(8B BE) || EntityKey(8B BE)` -> `()` (descending score order!)
//! - `0x03 || inv_dirty_bucket(r)(2B BE) || EntityKey(8B BE)` -> `()` (dirty nodes with `|r(v)| > epsilon`
//!   ordered by descending quantized `|r|` (~3.1% resolution) for global Gauss-Southwell chunked drains)

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use elmdb_engine::{
    EdgeDelta, Engine, EntityDelta, EntityKey, IndexId, IndexKind, MaintReceipt, RelKindId, SystemDbs, TypeId,
    read_packed_row, scan_adj_in_raw, scan_adj_out_raw, scan_type_keys,
};
use elmdb_storage::{Clock, DbFlags, KvCursor, KvRead, KvStore, SubDbHandle, Vfs};
use elmdb_wire::{ElmdbError, ErrorCode, Result};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::state::{IndexMismatch, KvMut};

const TAG_META: u8 = 0x00;
const TAG_NODES: u8 = 0x01;
const TAG_ORDER: u8 = 0x02;
const TAG_DIRTY: u8 = 0x03;

pub const DEFAULT_DAMPING: f64 = 0.85;
pub const DEFAULT_EPSILON: f64 = 1e-6;
pub const DEFAULT_PUSH_BUDGET: usize = 512;
pub const FLUSH_PUSH_BUDGET: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RankMeta {
    pub damping: f64,
    pub epsilon: f64,
    pub node_count: u64,
}

impl Default for RankMeta {
    fn default() -> Self {
        Self { damping: DEFAULT_DAMPING, epsilon: DEFAULT_EPSILON, node_count: 0 }
    }
}

impl RankMeta {
    fn encode(self) -> [u8; 24] {
        let mut buf = [0u8; 24];
        buf[0..8].copy_from_slice(&self.damping.to_le_bytes());
        buf[8..16].copy_from_slice(&self.epsilon.to_le_bytes());
        buf[16..24].copy_from_slice(&self.node_count.to_le_bytes());
        buf
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() != 24 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt rank meta"));
        }
        let damping = f64::from_le_bytes(raw[0..8].try_into().expect("8"));
        let epsilon = f64::from_le_bytes(raw[8..16].try_into().expect("8"));
        let node_count = u64::from_le_bytes(raw[16..24].try_into().expect("8"));
        if !damping.is_finite() || !(0.0..1.0).contains(&damping) || !epsilon.is_finite() || epsilon <= 0.0 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "invalid rank meta parameters"));
        }
        Ok(Self { damping, epsilon, node_count })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RankNode {
    pub x: f64,
    pub r: f64,
    pub out_weight: f64,
}

impl RankNode {
    fn encode(self) -> [u8; 24] {
        let mut buf = [0u8; 24];
        buf[0..8].copy_from_slice(&self.x.to_le_bytes());
        buf[8..16].copy_from_slice(&self.r.to_le_bytes());
        buf[16..24].copy_from_slice(&self.out_weight.to_le_bytes());
        buf
    }

    fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() != 24 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt rank node"));
        }
        let x = f64::from_le_bytes(raw[0..8].try_into().expect("8"));
        let r = f64::from_le_bytes(raw[8..16].try_into().expect("8"));
        let out_weight = f64::from_le_bytes(raw[16..24].try_into().expect("8"));
        if !x.is_finite() || !r.is_finite() || !out_weight.is_finite() || out_weight < 0.0 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "non-finite rank node values"));
        }
        Ok(Self { x, r, out_weight })
    }
}

#[inline]
fn inv_sortable_f64(val: f64) -> [u8; 8] {
    let norm = if val == 0.0 { 0.0 } else { val };
    let bits = norm.to_bits();
    let ordered = if (bits >> 63) != 0 { !bits } else { bits ^ (1u64 << 63) };
    (!ordered).to_be_bytes()
}

fn node_key(key: EntityKey) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = TAG_NODES;
    k[1..9].copy_from_slice(&key.to_be_bytes());
    k
}

fn order_key(x: f64, key: EntityKey) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = TAG_ORDER;
    k[1..9].copy_from_slice(&inv_sortable_f64(x));
    k[9..17].copy_from_slice(&key.to_be_bytes());
    k
}

/// Coarse descending priority bucket for `|r|` in `TAG_DIRTY`.
///
/// Extracts the 11-bit IEEE-754 exponent plus top 5 mantissa bits of `|r|` (`(bits >> 47) as u16`)
/// and bitwise-inverts it so lexicographical key order visits the largest `|r|` buckets first
/// (~3.1% multiplicative resolution per bucket, strictly monotonic across finite non-negative `f64`,
/// and stable under small residual jitters within the same bucket to avoid `TAG_DIRTY` churn).
#[inline]
fn inv_dirty_bucket(r: f64) -> u16 {
    !((r.abs().to_bits() >> 47) as u16)
}

fn dirty_key(inv_bucket: u16, key: EntityKey) -> [u8; 11] {
    let mut k = [0u8; 11];
    k[0] = TAG_DIRTY;
    k[1..3].copy_from_slice(&inv_bucket.to_be_bytes());
    k[3..11].copy_from_slice(&key.to_be_bytes());
    k
}

fn dirty_key_for_r(r: f64, key: EntityKey) -> [u8; 11] {
    dirty_key(inv_dirty_bucket(r), key)
}

fn parse_dirty_key(k: &[u8]) -> Result<(u16, EntityKey)> {
    if k.len() != 11 {
        return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt dirty rank key"));
    }
    let bucket = u16::from_be_bytes(k[1..3].try_into().expect("2"));
    let ek = EntityKey::from_be_bytes(k[3..11].try_into().expect("8"));
    Ok((bucket, ek))
}

#[inline]
fn effective_weight(raw: f64, weighted: bool) -> f64 {
    if !weighted {
        1.0
    } else if raw.is_finite() && raw > 0.0 {
        raw
    } else {
        0.0
    }
}

fn load_meta<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<RankMeta> {
    match txn.get(db, &[TAG_META])? {
        Some(raw) => RankMeta::decode(raw),
        None => Ok(RankMeta::default()),
    }
}

fn load_node<R: KvRead>(txn: &R, db: SubDbHandle, key: EntityKey) -> Result<Option<RankNode>> {
    match txn.get(db, &node_key(key))? {
        Some(raw) => Ok(Some(RankNode::decode(raw)?)),
        None => Ok(None),
    }
}

fn save_node<W: KvMut>(
    txn: &mut W,
    db: SubDbHandle,
    key: EntityKey,
    old: Option<RankNode>,
    node: RankNode,
    epsilon: f64,
) -> Result<()> {
    if !node.x.is_finite() || !node.r.is_finite() || !node.out_weight.is_finite() || node.out_weight < 0.0 {
        return Err(ElmdbError::new(ErrorCode::Internal, "non-finite Push PageRank node state"));
    }
    match old {
        Some(prev) => {
            if prev.x.to_bits() != node.x.to_bits() {
                txn.del(db, &order_key(prev.x, key))?;
                txn.put(db, &order_key(node.x, key), &[])?;
            }
        }
        None => {
            txn.put(db, &order_key(node.x, key), &[])?;
        }
    }
    txn.put(db, &node_key(key), &node.encode())?;
    let old_bucket = old.and_then(|p| (p.r.abs() > epsilon).then(|| inv_dirty_bucket(p.r)));
    let new_bucket = (node.r.abs() > epsilon).then(|| inv_dirty_bucket(node.r));
    if old_bucket != new_bucket {
        if let Some(ob) = old_bucket {
            txn.del(db, &dirty_key(ob, key))?;
        }
        if let Some(nb) = new_bucket {
            txn.put(db, &dirty_key(nb, key), &[])?;
        }
    }
    Ok(())
}

/// Computes overflow- and underflow-proof normalized transition probabilities `(dst, prob)` summing to `1.0`,
/// coalescing parallel edges to the same destination in deterministic ascending key order,
/// plus the normalized out-weight sum (`0.0` if no edges, else in `[1.0, edges.len()]`).
fn normalized_transitions<K: Copy + Ord>(edges: &[(K, f64)]) -> (Vec<(K, f64)>, f64) {
    let max_w = edges.iter().map(|(_, w)| *w).fold(0.0f64, f64::max);
    if max_w <= 0.0 || !max_w.is_finite() {
        return (Vec::new(), 0.0);
    }
    let mut scaled: Vec<(K, f64)> = Vec::with_capacity(edges.len());
    let mut norm_sum = 0.0f64;
    for &(dst, w) in edges {
        let sw = w / max_w;
        norm_sum += sw;
        scaled.push((dst, sw));
    }
    if norm_sum <= 0.0 || !norm_sum.is_finite() {
        return (Vec::new(), 0.0);
    }
    // Coalesce parallel edges (e.g. multiple tracked relation kinds to the same `dst`) so each push
    // updates every neighbor at most once. `norm_sum > 0.0` guarantees `scaled` is non-empty.
    scaled.sort_unstable_by_key(|(dst, _)| *dst);
    let mut write = 0usize;
    for read in 1..scaled.len() {
        if scaled[read].0 == scaled[write].0 {
            scaled[write].1 += scaled[read].1;
        } else {
            write += 1;
            scaled[write] = scaled[read];
        }
    }
    scaled.truncate(write + 1);
    for (_, sw) in &mut scaled {
        *sw /= norm_sum;
    }
    (scaled, norm_sum)
}

fn live_out_edges<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    db: SubDbHandle,
    src: EntityKey,
    relations: &[RelKindId],
    weighted: bool,
) -> Result<Vec<(EntityKey, f64)>> {
    let raw = scan_adj_out_raw(txn, dbs, src, relations)?;
    let mut out = Vec::with_capacity(raw.len());
    for (dst, w, _) in raw {
        let ew = effective_weight(w, weighted);
        if ew > 0.0 && txn.get(db, &node_key(dst))?.is_some() {
            out.push((dst, ew));
        }
    }
    Ok(out)
}

/// Borrowed specification for a Push PageRank index.
#[derive(Debug, Clone, Copy)]
pub struct RankSpec<'a> {
    pub type_id: TypeId,
    pub relations: &'a [RelKindId],
    pub weighted: bool,
}

/// Applies coalesced entity & edge deltas to a Push PageRank index while preserving the exact ZLG invariant.
pub fn apply_deltas<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    db: SubDbHandle,
    spec: RankSpec<'_>,
    entity_deltas: &[EntityDelta],
    edge_deltas: &[EdgeDelta],
) -> Result<()> {
    let type_id = spec.type_id;
    let relations = spec.relations;
    let weighted = spec.weighted;
    let mut meta = load_meta(txn, db)?;
    let alpha = meta.damping;
    let teleport = 1.0 - alpha;
    let rel_set: FxHashSet<RelKindId> = relations.iter().copied().collect();

    // Track entity liveness transitions affecting `type_id`.
    let mut newly_live: Vec<EntityKey> = Vec::new();
    let mut newly_dead: Vec<EntityKey> = Vec::new();
    for d in entity_deltas {
        if d.type_id != type_id || !d.liveness_changed {
            continue;
        }
        let was_live = d.before.as_ref().is_some_and(|r| !r.header.is_trashed());
        let is_live = d.after.as_ref().is_some_and(|r| !r.header.is_trashed());
        if !was_live && is_live {
            newly_live.push(d.key);
        } else if was_live && !is_live {
            newly_dead.push(d.key);
        }
    }

    // Group edge deltas affecting tracked relation kinds by source vertex so multi-edge mutations on the
    // same vertex adjust residuals in one exact O(deg(u)) step!
    let mut edges_by_src: BTreeMap<EntityKey, Vec<&EdgeDelta>> = BTreeMap::new();
    let mut touched_sources: BTreeSet<EntityKey> = BTreeSet::new();
    for ed in edge_deltas {
        if !rel_set.is_empty() && !rel_set.contains(&ed.kind) {
            continue;
        }
        let before_src = ed.before.as_ref().map(|b| b.src);
        if let Some(src) = before_src {
            edges_by_src.entry(src).or_default().push(ed);
            touched_sources.insert(src);
        }
        if let Some(ref a) = ed.after
            && before_src != Some(a.src)
        {
            edges_by_src.entry(a.src).or_default().push(ed);
            touched_sources.insert(a.src);
        }
    }

    // Any live vertex with an edge pointing to a newly-dead or newly-live entity also changes its active out_weight!
    for &k in newly_dead.iter().chain(newly_live.iter()) {
        for (src, _, _) in scan_adj_in_raw(txn, dbs, k, relations)? {
            touched_sources.insert(src);
        }
        touched_sources.insert(k);
    }

    if newly_live.is_empty() && newly_dead.is_empty() && touched_sources.is_empty() {
        return Ok(());
    }

    // Snapshot pre-delta live node membership and outgoing transitions for every touched source BEFORE mutating `TAG_NODES`.
    let mut old_state: FxHashMap<EntityKey, (RankNode, Vec<(EntityKey, f64)>)> = FxHashMap::default();
    let dead_set: FxHashSet<EntityKey> = newly_dead.iter().copied().collect();
    let live_set: FxHashSet<EntityKey> = newly_live.iter().copied().collect();

    for &src in &touched_sources {
        let Some(node) = load_node(txn, db, src)? else {
            continue;
        };
        // Reconstruct `old_edges` from current `adj_out` minus `after` deltas plus `before` deltas,
        // filtering targets by pre-delta live membership (nodes currently in `TAG_NODES`, which has not yet
        // removed `newly_dead` or added `newly_live`!).
        let cur_raw = scan_adj_out_raw(txn, dbs, src, relations)?;
        let mut counts: BTreeMap<(EntityKey, u64), i64> = BTreeMap::new();
        for (dst, w, _) in cur_raw {
            let ew = effective_weight(w, weighted);
            if ew > 0.0 {
                *counts.entry((dst, ew.to_bits())).or_insert(0) += 1;
            }
        }
        if let Some(eds) = edges_by_src.get(&src) {
            for ed in eds {
                if let Some(ref a) = ed.after
                    && a.src == src
                {
                    let ew = effective_weight(a.weight, weighted);
                    if ew > 0.0 {
                        *counts.entry((a.dst, ew.to_bits())).or_insert(0) -= 1;
                    }
                }
                if let Some(ref b) = ed.before
                    && b.src == src
                {
                    let ew = effective_weight(b.weight, weighted);
                    if ew > 0.0 {
                        *counts.entry((b.dst, ew.to_bits())).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut old_edges = Vec::new();
        for ((dst, w_bits), cnt) in counts {
            if cnt > 0 && txn.get(db, &node_key(dst))?.is_some() {
                let w = f64::from_bits(w_bits);
                for _ in 0..cnt {
                    old_edges.push((dst, w));
                }
            }
        }
        old_state.insert(src, (node, old_edges));
    }

    // Step 1: Add newly-live nodes (initially x = 0, r = teleport) and remove newly-dead nodes.
    for &k in &newly_live {
        if load_node(txn, db, k)?.is_none() {
            let n = RankNode { x: 0.0, r: teleport, out_weight: 0.0 };
            save_node(txn, db, k, None, n, meta.epsilon)?;
            meta.node_count = meta.node_count.saturating_add(1);
        }
    }
    for &k in &newly_dead {
        if let Some(old_node) = load_node(txn, db, k)? {
            // Subtract outgoing mass `k` was contributing to surviving neighbors!
            if old_node.x != 0.0
                && let Some((_, old_edges)) = old_state.get(&k)
            {
                let (old_probs, _) = normalized_transitions(old_edges);
                let mass = alpha * old_node.x;
                for (dst, prob) in old_probs {
                    if dst == k || dead_set.contains(&dst) {
                        continue;
                    }
                    if let Some(mut dn) = load_node(txn, db, dst)? {
                        let prev = dn;
                        dn.r -= mass * prob;
                        save_node(txn, db, dst, Some(prev), dn, meta.epsilon)?;
                    }
                }
            }
            txn.del(db, &node_key(k))?;
            txn.del(db, &order_key(old_node.x, k))?;
            txn.del(db, &dirty_key_for_r(old_node.r, k))?;
            meta.node_count = meta.node_count.saturating_sub(1);
        }
    }

    // Step 2: Reconcile outgoing transition deltas for every surviving touched source!
    let mut residual_adjust: BTreeMap<EntityKey, f64> = BTreeMap::new();
    for &src in &touched_sources {
        if dead_set.contains(&src) {
            continue;
        }
        let Some(mut node) = load_node(txn, db, src)? else {
            continue;
        };
        let new_edges = live_out_edges(txn, dbs, db, src, relations, weighted)?;
        let (new_probs, new_out_w) = normalized_transitions(&new_edges);

        // Only nodes that existed pre-delta with non-zero x could have pushed mass along old/new edges!
        if !live_set.contains(&src)
            && node.x != 0.0
            && let Some((_, old_edges)) = old_state.get(&src)
        {
            let (old_probs, _) = normalized_transitions(old_edges);
            let mass = alpha * node.x;
            for (dst, prob) in old_probs {
                if !dead_set.contains(&dst) {
                    *residual_adjust.entry(dst).or_insert(0.0) -= mass * prob;
                }
            }
            for (dst, prob) in &new_probs {
                *residual_adjust.entry(*dst).or_insert(0.0) += mass * prob;
            }
        }

        let prev = node;
        node.out_weight = new_out_w;
        save_node(txn, db, src, Some(prev), node, meta.epsilon)?;
    }

    for (dst, delta_r) in residual_adjust {
        if delta_r == 0.0 {
            continue;
        }
        if let Some(mut dn) = load_node(txn, db, dst)? {
            let prev = dn;
            dn.r += delta_r;
            save_node(txn, db, dst, Some(prev), dn, meta.epsilon)?;
        }
    }

    txn.put(db, &[TAG_META], &meta.encode())?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NodeIdx(u32);

impl NodeIdx {
    #[inline]
    fn as_usize(self) -> usize {
        self.0 as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeapSlot(u32);

impl HeapSlot {
    const ABSENT: Self = Self(u32::MAX);

    #[inline]
    fn is_present(self) -> bool {
        self.0 != u32::MAX
    }

    #[inline]
    fn as_usize(self) -> usize {
        self.0 as usize
    }
}

#[derive(Debug, Clone, Copy)]
struct DirtyQueueItem {
    abs_r: f64,
    key: EntityKey,
    idx: NodeIdx,
}

impl DirtyQueueItem {
    #[inline]
    fn higher_than(self, other: Self) -> bool {
        self.abs_r.total_cmp(&other.abs_r).then_with(|| other.key.cmp(&self.key)) == Ordering::Greater
    }
}

/// 4-ary indexed max-heap over dense `NodeIdx` handles (`0..nodes.len()`).
///
/// Guarantees:
/// - Each node index appears in `entries` at most once (`entries.len() <= pos.len()`), so
///   peak heap memory is strictly `<= |V|` with zero stale entries and zero compaction stalls.
/// - `pos` stores 4-byte `HeapSlot` values (`HeapSlot::ABSENT` sentinel, 16 entries per cache line).
/// - 4-ary branching (`parent = (i - 1) >> 2`, `children = (i << 2) + 1..=4`) halves tree height
///   for Push PageRank's `deg:1` `upsert:pop` asymmetry, using hole-sifting for half the writes.
/// - Strict Gauss-Southwell ordering: largest `|r|` first, ties broken by smallest `EntityKey`.
#[derive(Debug, Default)]
struct IndexedMaxHeap {
    entries: Vec<DirtyQueueItem>,
    pos: Vec<HeapSlot>,
}

impl IndexedMaxHeap {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn register_node(&mut self) {
        self.pos.push(HeapSlot::ABSENT);
    }

    /// Hole-sifts `item` upward from `hole` in the 4-ary heap, writing `item` once at its final slot.
    fn sift_up(&mut self, mut hole: usize, item: DirtyQueueItem) {
        while hole > 0 {
            let parent = (hole - 1) >> 2;
            let parent_item = self.entries[parent];
            if item.higher_than(parent_item) {
                self.entries[hole] = parent_item;
                self.pos[parent_item.idx.as_usize()] = HeapSlot(hole as u32);
                hole = parent;
            } else {
                break;
            }
        }
        self.entries[hole] = item;
        self.pos[item.idx.as_usize()] = HeapSlot(hole as u32);
    }

    /// Hole-sifts `item` downward from `hole` in the 4-ary heap, writing `item` once at its final slot.
    fn sift_down(&mut self, mut hole: usize, item: DirtyQueueItem) {
        let len = self.entries.len();
        loop {
            let first_child = (hole << 2) + 1;
            if first_child >= len {
                break;
            }
            let end_child = (first_child + 4).min(len);
            let mut best = first_child;
            let mut best_item = self.entries[best];
            for (offset, &candidate) in self.entries[first_child..end_child].iter().enumerate().skip(1) {
                if candidate.higher_than(best_item) {
                    best = first_child + offset;
                    best_item = candidate;
                }
            }
            if best_item.higher_than(item) {
                self.entries[hole] = best_item;
                self.pos[best_item.idx.as_usize()] = HeapSlot(hole as u32);
                hole = best;
            } else {
                break;
            }
        }
        self.entries[hole] = item;
        self.pos[item.idx.as_usize()] = HeapSlot(hole as u32);
    }

    /// Appends `item` into an unheapified batch (follow with `finish_heapify()`).
    fn push_unheapified(&mut self, item: DirtyQueueItem) {
        let slot = self.entries.len();
        self.entries.push(item);
        self.pos[item.idx.as_usize()] = HeapSlot(slot as u32);
    }

    /// Restores the 4-ary max-heap invariant in `O(k)` via bottom-up Floyd heapify.
    fn finish_heapify(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        for i in (0..=(self.entries.len() / 4)).rev() {
            let item = self.entries[i];
            self.sift_down(i, item);
        }
    }

    /// Inserts or updates `idx`'s priority in `O(log_4 |V|)`.
    fn upsert(&mut self, idx: NodeIdx, key: EntityKey, abs_r: f64) {
        let item = DirtyQueueItem { abs_r, key, idx };
        let slot = self.pos[idx.as_usize()];
        if slot.is_present() {
            let s = slot.as_usize();
            let prev = self.entries[s];
            if item.higher_than(prev) {
                self.sift_up(s, item);
            } else {
                self.sift_down(s, item);
            }
        } else {
            let s = self.entries.len();
            self.entries.push(item);
            self.sift_up(s, item);
        }
    }

    /// Removes `idx` from the heap in `O(log_4 |V|)` if currently present.
    fn remove(&mut self, idx: NodeIdx) {
        let slot = self.pos[idx.as_usize()];
        if !slot.is_present() {
            return;
        }
        let s = slot.as_usize();
        self.pos[idx.as_usize()] = HeapSlot::ABSENT;
        let last = self.entries.pop().expect("non-empty heap when slot is present");
        if s < self.entries.len() {
            if s > 0 && last.higher_than(self.entries[(s - 1) >> 2]) {
                self.sift_up(s, last);
            } else {
                self.sift_down(s, last);
            }
        }
    }

    /// Pops the maximum `(abs_r, key, idx)` entry in `O(log_4 |V|)`.
    fn pop(&mut self) -> Option<DirtyQueueItem> {
        let top = *self.entries.first()?;
        self.remove(top.idx);
        Some(top)
    }
}

struct WorkingNode {
    key: EntityKey,
    orig_x: f64,
    orig_r: f64,
    node: RankNode,
    /// Exact inverted `TAG_DIRTY` bucket currently stored for `key` (`None` if absent from `TAG_DIRTY`).
    orig_dirty_bucket: Option<u16>,
}

/// Encapsulated Push PageRank working set enforcing 1-to-1 invariants across `nodes`, `key_to_idx`,
/// `adj_cache`, and `heap`: every residual mutation automatically syncs the 4-ary `IndexedMaxHeap`,
/// and every live neighbor is read from KV storage at most once and cached by dense `NodeIdx`.
struct RankWorkingSet<'a> {
    eps: f64,
    relations: &'a [RelKindId],
    weighted: bool,
    nodes: Vec<WorkingNode>,
    key_to_idx: FxHashMap<EntityKey, NodeIdx>,
    heap: IndexedMaxHeap,
    adj_cache: Vec<Option<Vec<(NodeIdx, f64)>>>,
}

impl<'a> RankWorkingSet<'a> {
    fn new(eps: f64, relations: &'a [RelKindId], weighted: bool) -> Self {
        Self {
            eps,
            relations,
            weighted,
            nodes: Vec::new(),
            key_to_idx: FxHashMap::default(),
            heap: IndexedMaxHeap::default(),
            adj_cache: Vec::new(),
        }
    }

    #[inline]
    fn push_node(&mut self, key: EntityKey, node: RankNode, orig_dirty_bucket: Option<u16>) -> NodeIdx {
        debug_assert!(self.nodes.len() < u32::MAX as usize);
        let idx = NodeIdx(self.nodes.len() as u32);
        self.nodes.push(WorkingNode { key, orig_x: node.x, orig_r: node.r, node, orig_dirty_bucket });
        self.key_to_idx.insert(key, idx);
        self.adj_cache.push(None);
        self.heap.register_node();
        idx
    }

    /// Lazily seeds up to `limit` keys from quantized `TAG_DIRTY` starting at `(start_bucket, start_ek)`
    /// (globally largest `|r|` buckets first) into an empty heap using `O(k)` Floyd heapify, returning
    /// `(seeded_count, next_dirty_cursor)`.
    fn seed_from_dirty<R: KvRead>(
        &mut self,
        txn: &R,
        db: SubDbHandle,
        start: (u16, u64),
        limit: usize,
        stale_dirty: &mut Vec<(u16, EntityKey)>,
    ) -> Result<(usize, Option<(u16, u64)>)> {
        debug_assert!(self.heap.entries.is_empty());
        let mut seeded_count = 0usize;
        let mut next_cursor = Some(start);
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&dirty_key(start.0, EntityKey(start.1)))?;
        for _ in 0..limit {
            let Some((k, _)) = step else {
                next_cursor = None;
                break;
            };
            if k.first() != Some(&TAG_DIRTY) {
                next_cursor = None;
                break;
            }
            let (bucket, ek) = parse_dirty_key(k)?;
            next_cursor = match ek.0.checked_add(1) {
                Some(next_ek) => Some((bucket, next_ek)),
                None => bucket.checked_add(1).map(|next_b| (next_b, 0)),
            };
            seeded_count += 1;
            if let Some(&idx) = self.key_to_idx.get(&ek) {
                // Already loaded via neighbor push (and already cleaned if the heap is empty).
                let wn = &mut self.nodes[idx.as_usize()];
                match wn.orig_dirty_bucket {
                    None => wn.orig_dirty_bucket = Some(bucket),
                    Some(existing) if existing != bucket => stale_dirty.push((bucket, ek)),
                    Some(_) => {}
                }
            } else {
                match load_node(txn, db, ek)? {
                    Some(node) => {
                        let ar = node.r.abs();
                        let idx = self.push_node(ek, node, Some(bucket));
                        if ar > self.eps {
                            self.heap.push_unheapified(DirtyQueueItem { abs_r: ar, key: ek, idx });
                        }
                    }
                    None => {
                        stale_dirty.push((bucket, ek));
                    }
                }
            }
            step = cur.next()?;
        }
        self.heap.finish_heapify();
        Ok((seeded_count, next_cursor))
    }

    /// Atomically pops the max-`|r|` vertex, absorbs its residual into `x`, zeros `r`, and returns
    /// `(u_idx, delta, out_weight)`.
    fn pop_max(&mut self) -> Option<(NodeIdx, f64, f64)> {
        let item = self.heap.pop()?;
        let wn = &mut self.nodes[item.idx.as_usize()];
        debug_assert!(wn.node.r.abs() > self.eps);
        debug_assert_eq!(wn.node.r.abs().to_bits(), item.abs_r.to_bits());
        let delta = wn.node.r;
        let out_weight = wn.node.out_weight;
        wn.node.x += delta;
        wn.node.r = 0.0;
        Some((item.idx, delta, out_weight))
    }

    /// Distributes `mass` across `u_idx`'s normalized out-neighbors, resolving each newly discovered
    /// neighbor via a single KV lookup on first expansion and indexing `adj_cache` directly by
    /// `NodeIdx` (zero hashing in the hot loop on subsequent pushes).
    fn push_to_neighbors<R: KvRead>(
        &mut self,
        txn: &R,
        dbs: &SystemDbs,
        db: SubDbHandle,
        u_idx: NodeIdx,
        mass: f64,
    ) -> Result<()> {
        if self.adj_cache[u_idx.as_usize()].is_none() {
            let src = self.nodes[u_idx.as_usize()].key;
            let raw = scan_adj_out_raw(txn, dbs, src, self.relations)?;
            let mut edges: Vec<(NodeIdx, f64)> = Vec::with_capacity(raw.len());
            for (dst, w, _) in raw {
                let ew = effective_weight(w, self.weighted);
                if ew > 0.0 {
                    let dst_idx = match self.key_to_idx.get(&dst).copied() {
                        Some(idx) => Some(idx),
                        None => load_node(txn, db, dst)?.map(|node| {
                            let orig_dirty = (node.r.abs() > self.eps).then(|| inv_dirty_bucket(node.r));
                            self.push_node(dst, node, orig_dirty)
                        }),
                    };
                    if let Some(idx) = dst_idx {
                        edges.push((idx, ew));
                    }
                }
            }
            let (probs, _) = normalized_transitions(&edges);
            self.adj_cache[u_idx.as_usize()] = Some(probs);
        }
        let probs = self.adj_cache[u_idx.as_usize()].as_deref().expect("populated adj_cache entry");
        for &(v_idx, prob) in probs {
            let wn = &mut self.nodes[v_idx.as_usize()];
            wn.node.r += mass * prob;
            let ar = wn.node.r.abs();
            if ar > self.eps {
                self.heap.upsert(v_idx, wn.key, ar);
            } else {
                self.heap.remove(v_idx);
            }
        }
        Ok(())
    }

    fn into_nodes(self) -> Vec<WorkingNode> {
        self.nodes
    }
}

#[cfg(test)]
std::thread_local! {
    static LAST_DRAIN_PEAK_HEAP: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LAST_DRAIN_REFILLS: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs up to `max_pushes` Zhang-Lofgren-Goel residual pushes on dirty nodes inside the given write txn.
/// Returns the number of pushes executed (`0` means fully converged within `epsilon`).
pub fn drain_pushes_in_txn<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    db: SubDbHandle,
    relations: &[RelKindId],
    weighted: bool,
    max_pushes: usize,
) -> Result<usize> {
    #[cfg(test)]
    {
        LAST_DRAIN_PEAK_HEAP.with(|c| c.set(0));
        LAST_DRAIN_REFILLS.with(|v| v.borrow_mut().clear());
    }
    if max_pushes == 0 {
        return Ok(0);
    }
    let meta = load_meta(txn, db)?;
    let alpha = meta.damping;
    let eps = meta.epsilon;
    // Read-through / write-back working set with a 4-ary indexed Gauss-Southwell heap seeded lazily
    // from quantized `TAG_DIRTY` (largest `|r|` buckets first) in bounded `O(max_pushes)` slices.
    let mut ws = RankWorkingSet::new(eps, relations, weighted);
    let mut next_dirty_cursor: Option<(u16, u64)> = Some((0, 0));
    let mut stale_dirty: Vec<(u16, EntityKey)> = Vec::new();
    let mut pushes = 0usize;

    while pushes < max_pushes {
        let (u_idx, delta, out_weight) = match ws.pop_max() {
            Some(entry) => entry,
            None => {
                let Some(start) = next_dirty_cursor else {
                    break;
                };
                let (seeded_count, next_cursor) =
                    ws.seed_from_dirty(txn, db, start, max_pushes - pushes, &mut stale_dirty)?;
                next_dirty_cursor = next_cursor;
                #[cfg(test)]
                if seeded_count > 0 {
                    LAST_DRAIN_REFILLS.with(|v| v.borrow_mut().push((pushes, seeded_count)));
                    LAST_DRAIN_PEAK_HEAP.with(|c| c.set(c.get().max(ws.heap.len())));
                }
                if seeded_count == 0 {
                    break;
                }
                continue;
            }
        };
        pushes += 1;

        // mutant-skip: replace > with >= in drain_pushes_in_txn
        // When `out_weight == 0.0`, `scan_adj_out_raw` has no live positive-weight edges so entering the branch is an equivalent no-op optimization.
        if out_weight > 0.0 {
            ws.push_to_neighbors(txn, dbs, db, u_idx, alpha * delta)?;
            #[cfg(test)]
            LAST_DRAIN_PEAK_HEAP.with(|c| c.set(c.get().max(ws.heap.len())));
        }
    }

    for (bucket, u) in stale_dirty {
        txn.del(db, &dirty_key(bucket, u))?;
    }
    let mut nodes = ws.into_nodes();
    nodes.sort_unstable_by_key(|wn| wn.key);
    for wn in nodes {
        let ek = wn.key;
        let node = wn.node;
        let x_changed = wn.orig_x.to_bits() != node.x.to_bits();
        let r_changed = wn.orig_r.to_bits() != node.r.to_bits();
        if x_changed || r_changed {
            if !node.x.is_finite() || !node.r.is_finite() {
                return Err(ElmdbError::new(ErrorCode::Internal, "non-finite Push PageRank node state"));
            }
            if x_changed {
                txn.del(db, &order_key(wn.orig_x, ek))?;
                txn.put(db, &order_key(node.x, ek), &[])?;
            }
            txn.put(db, &node_key(ek), &node.encode())?;
        }
        let now_dirty_bucket = (node.r.abs() > eps).then(|| inv_dirty_bucket(node.r));
        if wn.orig_dirty_bucket != now_dirty_bucket {
            if let Some(old_b) = wn.orig_dirty_bucket {
                txn.del(db, &dirty_key(old_b, ek))?;
            }
            if let Some(new_b) = now_dirty_bucket {
                txn.put(db, &dirty_key(new_b, ek), &[])?;
            }
        }
    }

    Ok(pushes)
}

/// Drives bounded push PageRank drain commits on `engine` for `index_id` until `max_pushes` or convergence.
pub fn drain_rank_chunk<S: KvStore, V: Vfs, C: Clock>(
    engine: &Engine<S, V, C>,
    index_id: IndexId,
    max_pushes: usize,
) -> Result<usize> {
    Ok(drain_rank_chunk_with_receipt(engine, index_id, max_pushes)?.0)
}

/// Like `drain_rank_chunk`, also returning `Some((active_slot, maint_receipt))` whenever a
/// maintenance write actually committed (returning `None` without bumping `maint_seq` on 0-work races!).
pub fn drain_rank_chunk_with_receipt<S: KvStore, V: Vfs, C: Clock>(
    engine: &Engine<S, V, C>,
    index_id: IndexId,
    max_pushes: usize,
) -> Result<(usize, Option<(u16, MaintReceipt)>)> {
    // Fast RO pre-check so converged rank indexes never take the write lock!
    {
        let (ro, schema) = engine.begin_read_pinned()?;
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        if !matches!(def.kind, IndexKind::Rank { .. }) {
            return Err(ElmdbError::new(ErrorCode::InvalidArgument, "index is not a Rank index"));
        }
        if max_pushes == 0 {
            return Ok((0, None));
        }
        if let Some(db) = engine.gate().open_subdb_ro(&ro, &def.subdb_slot().name(), DbFlags::DEFAULT)? {
            let mut cur = ro.cursor(db)?;
            let has_dirty = cur.seek_ge(&[TAG_DIRTY])?.is_some_and(|(k, _)| k.first() == Some(&TAG_DIRTY));
            if !has_dirty {
                return Ok((0, None));
            }
        } else {
            return Ok((0, None));
        }
    }

    let committed = engine.run_maintenance_write_opt(|txn, schema, dbs| {
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        let IndexKind::Rank { relations, weighted } = &def.kind else {
            return Err(ElmdbError::new(ErrorCode::InvalidArgument, "index is not a Rank index"));
        };
        let slot = def.slot;
        let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
        let has_dirty = {
            let mut cur = txn.cursor(db)?;
            cur.seek_ge(&[TAG_DIRTY])?.is_some_and(|(k, _)| k.first() == Some(&TAG_DIRTY))
        };
        if !has_dirty {
            // Concurrent drainer already cleared `TAG_DIRTY`: abort cleanly without bumping `maint_seq`.
            return Ok(None);
        }
        let pushes = drain_pushes_in_txn(txn, dbs, db, relations, *weighted, max_pushes)?;
        Ok(Some((pushes, slot)))
    })?;
    match committed {
        Some(((pushes, slot), mr)) => Ok((pushes, Some((slot, mr)))),
        None => Ok((0, None)),
    }
}

/// Drains a Push PageRank index to full convergence (`|r(v)| <= epsilon` for all nodes).
pub fn flush_rank<S: KvStore, V: Vfs, C: Clock>(engine: &Engine<S, V, C>, index_id: IndexId) -> Result<usize> {
    let mut total = 0usize;
    loop {
        let n = drain_rank_chunk(engine, index_id, FLUSH_PUSH_BUDGET)?;
        total += n;
        if n == 0 {
            break;
        }
    }
    Ok(total)
}

/// Runs in-memory Gauss-Southwell / cyclic ZLG pushes over a CSR graph, preserving the exact
/// linear residual invariant `r(v) = (1 - α) + α * Σ (w/out_w) * x(u) - x(v)`.
fn converge_in_memory(
    offsets: &[usize],
    targets: &[usize],
    probs: &[f64],
    alpha: f64,
    eps: f64,
    max_pushes: usize,
) -> (Vec<f64>, Vec<f64>, usize) {
    let n = offsets.len().saturating_sub(1);
    let teleport = 1.0 - alpha;
    let mut x = vec![0.0f64; n];
    let mut r = vec![teleport; n];
    let mut queue: VecDeque<usize> = (0..n).collect();
    let mut in_queue = vec![true; n];
    let mut pushes = 0usize;
    while let Some(u) = queue.pop_front() {
        in_queue[u] = false;
        let delta = r[u];
        if delta.abs() <= eps {
            continue;
        }
        if pushes >= max_pushes {
            break;
        }
        x[u] += delta;
        r[u] = 0.0;
        pushes += 1;
        let mass = alpha * delta;
        for e in offsets[u]..offsets[u + 1] {
            let v = targets[e];
            r[v] += mass * probs[e];
            if r[v].abs() > eps && !in_queue[v] {
                debug_assert!(!in_queue[v], "node enqueued twice in ZLG work queue");
                debug_assert!(r[v].abs() > eps, "sub-epsilon node enqueued in ZLG work queue");
                in_queue[v] = true;
                queue.push_back(v);
                debug_assert!(queue.len() <= n, "ZLG work queue exceeded vertex count");
            }
        }
    }
    (x, r, pushes)
}

/// Initializes a Push PageRank index from primary entities + adjacency (exact ZLG invariant holds immediately!).
/// When `converge_now == true`, also runs ZLG pushes to convergence synchronously in memory before writing LMDB once.
pub fn rebuild_in_txn<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    db: SubDbHandle,
    type_id: TypeId,
    relations: &[RelKindId],
    weighted: bool,
    converge_now: bool,
) -> Result<()> {
    txn.truncate(db)?;
    let mut meta = RankMeta::default();
    let teleport = 1.0 - meta.damping;

    let keys = scan_type_keys(txn, dbs, type_id)?;
    let mut live_keys = Vec::new();
    for ek in keys {
        if let Some(row) = read_packed_row(txn, dbs, ek)?
            && !row.header.is_trashed()
        {
            live_keys.push(ek);
        }
    }

    let mut key_to_idx: FxHashMap<EntityKey, usize> =
        FxHashMap::with_capacity_and_hasher(live_keys.len(), Default::default());
    for (idx, &ek) in live_keys.iter().enumerate() {
        key_to_idx.insert(ek, idx);
    }

    let n = live_keys.len();
    let mut offsets: Vec<usize> = Vec::new();
    let mut targets: Vec<usize> = Vec::new();
    let mut probs: Vec<f64> = Vec::new();
    let mut out_weights: Vec<f64> = vec![0.0; n];
    if converge_now {
        offsets.push(0);
    }

    for (u, &ek) in live_keys.iter().enumerate() {
        let raw = scan_adj_out_raw(txn, dbs, ek, relations)?;
        let mut filtered: Vec<(usize, f64)> = Vec::with_capacity(raw.len());
        for (dst, w, _) in raw {
            let ew = effective_weight(w, weighted);
            if ew > 0.0
                && let Some(&v) = key_to_idx.get(&dst)
            {
                filtered.push((v, ew));
            }
        }
        if !filtered.is_empty() {
            let max_w = filtered.iter().map(|(_, w)| *w).fold(0.0f64, f64::max);
            let mut norm_sum = 0.0f64;
            for &(_, w) in &filtered {
                norm_sum += w / max_w;
            }
            out_weights[u] = norm_sum;
            if converge_now {
                for (v, w) in filtered {
                    targets.push(v);
                    probs.push((w / max_w) / norm_sum);
                }
            }
        }
        if converge_now {
            offsets.push(targets.len());
        }
    }

    let (x, r) = if converge_now {
        let max_total = n.saturating_mul(500).min(1_000_000);
        let (x, r, _) = converge_in_memory(&offsets, &targets, &probs, meta.damping, meta.epsilon, max_total);
        (x, r)
    } else {
        (vec![0.0f64; n], vec![teleport; n])
    };

    meta.node_count = n as u64;
    txn.put(db, &[TAG_META], &meta.encode())?;
    for (u, &ek) in live_keys.iter().enumerate() {
        let node = RankNode { x: x[u], r: r[u], out_weight: out_weights[u] };
        save_node(txn, db, ek, None, node, meta.epsilon)?;
    }
    Ok(())
}

/// Health telemetry snapshot for a Push PageRank index (O(1) when converged; O(`|TAG_DIRTY|`) during churn).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RankHealth {
    pub node_count: u64,
    pub dirty_count: u64,
    pub residual_l1: f64,
}

/// Reads Push PageRank health telemetry inside an existing read transaction.
/// When converged (`TAG_DIRTY` is empty), touches only `TAG_META` + 1 cursor seek (O(1)).
pub fn rank_health_in_txn<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<RankHealth> {
    let meta = load_meta(txn, db)?;
    let mut dirty_count = 0u64;
    let mut residual_l1 = 0.0f64;
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(&[TAG_DIRTY])?;
    while let Some((k, _)) = step {
        if k.first() != Some(&TAG_DIRTY) {
            break;
        }
        let (_, ek) = parse_dirty_key(k)?;
        if let Some(node) = load_node(txn, db, ek)? {
            dirty_count += 1;
            residual_l1 += node.r.abs();
        }
        step = cur.next()?;
    }
    Ok(RankHealth { node_count: meta.node_count, dirty_count, residual_l1 })
}

/// Computes the exact online L1 error bound: `(Σ_v |r(v)|) / (1 - α)`.
pub fn l1_error_bound<R: KvRead>(txn: &R, db: SubDbHandle) -> Result<f64> {
    let meta = load_meta(txn, db)?;
    let mut sum_abs_r = 0.0f64;
    let mut cur = txn.cursor(db)?;
    let mut step = cur.seek_ge(&[TAG_NODES])?;
    while let Some((k, v)) = step {
        if k.first() != Some(&TAG_NODES) {
            break;
        }
        let node = RankNode::decode(v)?;
        sum_abs_r += node.r.abs();
        step = cur.next()?;
    }
    Ok(sum_abs_r / (1.0 - meta.damping))
}

/// Streams top-`k` entities directly from `TAG_ORDER` in O(k) (highest PageRank first unless `reverse == true`).
pub fn scan_ranked<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    reverse: bool,
    limit: Option<usize>,
) -> Result<Vec<(EntityKey, f64)>> {
    let cap = limit.unwrap_or(usize::MAX);
    if cap == 0 {
        return Ok(Vec::new());
    }
    let mut cur = txn.cursor(db)?;
    let mut out = Vec::new();
    let mut step = if !reverse {
        cur.seek_ge(&[TAG_ORDER])?
    } else {
        match cur.seek_ge(&[TAG_ORDER + 1])? {
            Some(_) => cur.prev()?,
            None => cur.last()?,
        }
    };
    while let Some((k, _)) = step {
        if k.first() != Some(&TAG_ORDER) {
            break;
        }
        if k.len() != 17 {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt rank order key"));
        }
        let ek = EntityKey::from_be_bytes(k[9..17].try_into().expect("8"));
        let x = load_node(txn, db, ek)?
            .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("rank order points to missing node {ek:?}")))?
            .x;
        out.push((ek, x));
        if out.len() >= cap {
            break;
        }
        step = if reverse { cur.prev()? } else { cur.next()? };
    }
    Ok(out)
}

/// Returns a single entity's current PageRank score `x` (or `None` if not in the rank index).
pub fn rank_of<R: KvRead>(txn: &R, db: SubDbHandle, key: EntityKey) -> Result<Option<f64>> {
    Ok(load_node(txn, db, key)?.map(|n| n.x))
}

/// Verifies every invariant of a Push PageRank index:
/// 1. Live node set in `TAG_NODES` == live entities of `type_id`
/// 2. `TAG_ORDER` matches `TAG_NODES` 1-to-1
/// 3. Exact ZLG linear residual invariant holds to `< 1e-8` for every node!
pub fn check_rank<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    db: Option<SubDbHandle>,
    index_id: IndexId,
    index_name: &str,
    spec: RankSpec<'_>,
) -> Result<Vec<IndexMismatch>> {
    let type_id = spec.type_id;
    let relations = spec.relations;
    let weighted = spec.weighted;
    let mut mismatches = Vec::new();
    let Some(db) = db else {
        for ek in scan_type_keys(txn, dbs, type_id)? {
            if let Some(row) = read_packed_row(txn, dbs, ek)?
                && !row.header.is_trashed()
            {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: "rank sub-DB missing".into(),
                });
                break;
            }
        }
        return Ok(mismatches);
    };

    let meta = load_meta(txn, db)?;
    let alpha = meta.damping;
    let teleport = 1.0 - alpha;

    // 1. Collect actual nodes from TAG_NODES and compare with primary live entities.
    let mut nodes: BTreeMap<EntityKey, RankNode> = BTreeMap::new();
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&[TAG_NODES])?;
        while let Some((k, v)) = step {
            if k.first() != Some(&TAG_NODES) {
                break;
            }
            if k.len() != 9 {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: "corrupt rank node key".into(),
                });
                return Ok(mismatches);
            }
            let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
            nodes.insert(ek, RankNode::decode(v)?);
            step = cur.next()?;
        }
    }

    let mut primary_live = BTreeSet::new();
    for ek in scan_type_keys(txn, dbs, type_id)? {
        if let Some(row) = read_packed_row(txn, dbs, ek)?
            && !row.header.is_trashed()
        {
            primary_live.insert(ek);
        }
    }
    if nodes.len() != primary_live.len() || nodes.keys().any(|k| !primary_live.contains(k)) {
        mismatches.push(IndexMismatch {
            index_id,
            index_name: index_name.to_owned(),
            detail: format!("rank node set mismatch: {} stored vs {} primary live", nodes.len(), primary_live.len()),
        });
        return Ok(mismatches);
    }

    // 2. Verify TAG_ORDER matches TAG_NODES 1-to-1.
    let mut order_count = 0usize;
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&[TAG_ORDER])?;
        while let Some((k, _)) = step {
            if k.first() != Some(&TAG_ORDER) {
                break;
            }
            if k.len() != 17 {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: "corrupt rank order key".into(),
                });
                return Ok(mismatches);
            }
            let ek = EntityKey::from_be_bytes(k[9..17].try_into().expect("8"));
            let Some(n) = nodes.get(&ek) else {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: format!("stale rank order entry for {ek:?}"),
                });
                return Ok(mismatches);
            };
            if k[1..9] != inv_sortable_f64(n.x) {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: format!("rank order score key mismatch for {ek:?}"),
                });
                return Ok(mismatches);
            }
            order_count += 1;
            step = cur.next()?;
        }
    }
    if order_count != nodes.len() {
        mismatches.push(IndexMismatch {
            index_id,
            index_name: index_name.to_owned(),
            detail: format!("rank order count {} != node count {}", order_count, nodes.len()),
        });
    }

    if meta.node_count != nodes.len() as u64 {
        mismatches.push(IndexMismatch {
            index_id,
            index_name: index_name.to_owned(),
            detail: format!("rank meta.node_count {} != actual nodes {}", meta.node_count, nodes.len()),
        });
    }

    // 2b. Verify quantized `TAG_DIRTY` has no corrupt, dangling, spurious clean, wrong-bucket, or duplicate entries.
    let mut dirty_keys: rustc_hash::FxHashSet<EntityKey> = rustc_hash::FxHashSet::default();
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&[TAG_DIRTY])?;
        while let Some((k, _)) = step {
            if k.first() != Some(&TAG_DIRTY) {
                break;
            }
            let Ok((bucket, ek)) = parse_dirty_key(k) else {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: "corrupt dirty rank key".into(),
                });
                return Ok(mismatches);
            };
            match nodes.get(&ek) {
                None => {
                    mismatches.push(IndexMismatch {
                        index_id,
                        index_name: index_name.to_owned(),
                        detail: format!("dangling dirty rank entry for {ek:?}"),
                    });
                    if mismatches.len() >= 16 {
                        return Ok(mismatches);
                    }
                }
                Some(n) if n.r.abs() <= meta.epsilon => {
                    mismatches.push(IndexMismatch {
                        index_id,
                        index_name: index_name.to_owned(),
                        detail: format!("spurious clean node {ek:?} (|r|={}) in TAG_DIRTY", n.r.abs()),
                    });
                    if mismatches.len() >= 16 {
                        return Ok(mismatches);
                    }
                }
                Some(n) if bucket != inv_dirty_bucket(n.r) => {
                    mismatches.push(IndexMismatch {
                        index_id,
                        index_name: index_name.to_owned(),
                        detail: format!(
                            "stale dirty rank bucket for {ek:?}: stored={bucket} expected={}",
                            inv_dirty_bucket(n.r)
                        ),
                    });
                    if mismatches.len() >= 16 {
                        return Ok(mismatches);
                    }
                }
                Some(_) => {
                    dirty_keys.insert(ek);
                }
            }
            step = cur.next()?;
        }
    }

    // 3. Recompute exact normalized `out_weight`, `TAG_DIRTY` coverage, and exact ZLG residual!
    let mut incoming_mass: FxHashMap<EntityKey, f64> = FxHashMap::default();
    for (&u, unode) in &nodes {
        let edges = live_out_edges(txn, dbs, db, u, relations, weighted)?;
        let (probs, ow) = normalized_transitions(&edges);
        if (ow - unode.out_weight).abs() > 1e-9 * ow.max(1.0) {
            mismatches.push(IndexMismatch {
                index_id,
                index_name: index_name.to_owned(),
                detail: format!("out_weight mismatch on {u:?}: stored={} expected={ow}", unode.out_weight),
            });
            if mismatches.len() >= 16 {
                return Ok(mismatches);
            }
        }
        if unode.r.abs() > meta.epsilon && !dirty_keys.contains(&u) {
            mismatches.push(IndexMismatch {
                index_id,
                index_name: index_name.to_owned(),
                detail: format!("dirty node {u:?} (|r|={}) missing from TAG_DIRTY", unode.r.abs()),
            });
            if mismatches.len() >= 16 {
                return Ok(mismatches);
            }
        }
        if ow > 0.0 && unode.x != 0.0 {
            let mass = alpha * unode.x;
            for (v, prob) in probs {
                *incoming_mass.entry(v).or_insert(0.0) += mass * prob;
            }
        }
    }

    for (&v, vnode) in &nodes {
        let expected_r = teleport + incoming_mass.get(&v).copied().unwrap_or(0.0) - vnode.x;
        let tol = 1e-8 * vnode.x.abs().max(1.0);
        if (vnode.r - expected_r).abs() > tol {
            mismatches.push(IndexMismatch {
                index_id,
                index_name: index_name.to_owned(),
                detail: format!("ZLG residual invariant violated on {v:?}: stored={} expected={expected_r}", vnode.r),
            });
            if mismatches.len() >= 16 {
                return Ok(mismatches);
            }
        }
    }
    Ok(mismatches)
}

#[cfg(test)]
mod rebuild_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use elmdb_engine::{
        Cardinality, Engine, RawField, RawFieldKind, RawIndex, RawIndexKind, RawRelation, RawSchema, RawType,
    };
    use elmdb_sim::{SimClock, SimKvConfig, SimKvStore, SimVfs};
    use elmdb_storage::{BootId, DurabilityMode, KvRead};
    use elmdb_wire::{CanonicalValue, EntityTarget, WireOp};

    use super::*;
    use crate::{BuildPolicy, ProjectionRegistry};

    #[test]
    fn converge_in_memory_enforces_budget_eps_and_requeue() {
        // 2-cycle with self-loop on node 0: 0 -> 0 (0.5), 0 -> 1 (0.5); 1 -> 0 (1.0).
        let offsets = [0, 2, 3];
        let targets = [0, 1, 0];
        let probs = [0.5, 0.5, 1.0];

        // Exact push budget cutoff: max_pushes = 2 stops after exactly 2 pushes (kills += -> -=/*=, >= -> >/<).
        let (x2, r2, pushes2) = converge_in_memory(&offsets, &targets, &probs, 0.85, 1e-6, 2);
        assert_eq!(pushes2, 2);
        assert!(x2[0] > 0.0 && x2[1] > 0.0);
        assert!(r2[0] > 1e-6);

        // Zero budget: 0 pushes, x stays 0.0, r stays 1 - alpha.
        let (x0, r0, pushes0) = converge_in_memory(&offsets, &targets, &probs, 0.85, 1e-6, 0);
        assert_eq!(pushes0, 0);
        assert_eq!(x0, vec![0.0, 0.0]);
        assert!((r0[0] - 0.15).abs() < 1e-12);

        // Exact eps cutoff: when eps == (1.0 - alpha), delta.abs() <= eps skips all pushes (kills <= -> <).
        let exact_teleport = 1.0 - 0.85_f64;
        let (xe, _, pushese) = converge_in_memory(&offsets, &targets, &probs, 0.85, exact_teleport, 100);
        assert_eq!(pushese, 0);
        assert_eq!(xe, vec![0.0, 0.0]);

        // Full convergence: every residual |r[v]| <= eps, and exact stationary distribution holds:
        // x0 = 0.15 + 0.85*(0.5*x0 + x1), x1 = 0.15 + 0.85*(0.5*x0) => x0 > x1 > 0.
        let (xf, rf, pushes_full) = converge_in_memory(&offsets, &targets, &probs, 0.85, 1e-6, 10_000);
        assert!(pushes_full > 10);
        assert!(rf.iter().all(|v| v.abs() <= 1e-6), "unconverged residuals: {rf:?}");
        assert!(xf[0] > xf[1] && xf[1] > 0.0);
        let expected_x0 = 0.15 + 0.85 * (0.5 * xf[0] + xf[1]);
        let expected_x1 = 0.15 + 0.85 * (0.5 * xf[0]);
        assert!((xf[0] - expected_x0).abs() < 1e-5);
        assert!((xf[1] - expected_x1).abs() < 1e-5);

        // Exact power-of-two IEEE-754 boundary (`alpha = 0.5, eps = 0.375`) on a 2-cycle:
        // push 0 -> r[1] = 0.75; push 1 -> r[0] = 0.5 * 0.75 = 0.375 == eps must NOT requeue node 0
        // (kills `r[v].abs() > eps` -> `>=`).
        let (x_eq, r_eq, pushes_eq) = converge_in_memory(&[0, 1, 2], &[1, 0], &[1.0, 1.0], 0.5, 0.375, 100);
        assert_eq!(pushes_eq, 2);
        assert_eq!(x_eq, vec![0.5, 0.75]);
        assert_eq!(r_eq, vec![0.375, 0.0]);

        // Empty graph: 0 pushes, empty outputs.
        let (x_empty, r_empty, p_empty) = converge_in_memory(&[0], &[], &[], 0.85, 1e-6, 100);
        assert_eq!((x_empty.len(), r_empty.len(), p_empty), (0, 0, 0));
    }

    #[test]
    fn rebuild_in_txn_ignores_zero_weight_only_out_edges_without_nan() {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([3; 16]));
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let (engine, _) = Engine::open_with_options(
            store,
            vfs,
            clock,
            std::path::PathBuf::from("/sim-rank-zero-only"),
            DurabilityMode::Unsafe,
            reg,
            false,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("name".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "r".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["refs".into()], weighted: true } },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "refs".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: true, ..Default::default() },
        );
        engine.set_schema(&RawSchema { types, relations }).unwrap();

        // Node `d` has ONLY a 0.0-weight outgoing edge; `ew > 0.0` must exclude it so `max_w` is
        // never 0.0 (which would divide 0.0 / 0.0 -> NaN under `ew >= 0.0`).
        engine
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("d".into()),
                    fields: vec![("name".into(), CanonicalValue::String("d".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("e".into()),
                    fields: vec![("name".into(), CanonicalValue::String("e".into()))],
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("d".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("e".into()),
                    weight: Some(0.0_f64.to_bits()),
                    info: None,
                },
            ])
            .unwrap();

        let schema = engine.schema();
        let def = schema.indexes.iter().find(|i| i.name == "r").unwrap();
        let IndexKind::Rank { relations: rel_ids, weighted } = &def.kind else { panic!("expected Rank") };
        let spec = RankSpec { type_id: def.type_id, relations: rel_ids, weighted: *weighted };

        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                rebuild_in_txn(txn, dbs, db, def.type_id, rel_ids, *weighted, true)?;
                let raw = txn.get(dbs.ext_id, b"d")?.expect("d");
                let ek_d = EntityKey(u64::from_le_bytes(raw.try_into().expect("8")));
                let node_d = load_node(txn, db, ek_d)?.expect("rank node d");
                assert_eq!(node_d.out_weight, 0.0);
                assert!(check_rank(txn, dbs, Some(db), def.id, &def.name, spec)?.is_empty());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn rebuild_in_txn_converges_weighted_graph_and_supports_deferred_mode() {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([1; 16]));
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let (engine, _) = Engine::open_with_options(
            store,
            vfs,
            clock,
            std::path::PathBuf::from("/sim-rank-rebuild"),
            DurabilityMode::Unsafe,
            reg,
            false,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("name".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "r".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["refs".into()], weighted: true } },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "refs".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: true, ..Default::default() },
        );
        engine.set_schema(&RawSchema { types, relations }).unwrap();

        // Graph with cycle, self-loop, extreme positive weights, zero-weight edge, and trashed node.
        engine
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("a".into()),
                    fields: vec![("name".into(), CanonicalValue::String("a".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("b".into()),
                    fields: vec![("name".into(), CanonicalValue::String("b".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("c".into()),
                    fields: vec![("name".into(), CanonicalValue::String("c".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("trashed".into()),
                    fields: vec![("name".into(), CanonicalValue::String("t".into()))],
                },
                // a -> b (weight 3.0), a -> a (self-loop, weight 1.0), a -> c (weight 0.0, ignored!)
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("b".into()),
                    weight: Some(3.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("a".into()),
                    weight: Some(1.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("c".into()),
                    weight: Some(0.0_f64.to_bits()),
                    info: None,
                },
                // b -> a (weight 1e308, tests overflow-proof normalization) and b -> trashed (ignored after trash!)
                WireOp::Link {
                    source: EntityTarget::ExternalId("b".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("a".into()),
                    weight: Some(1e308_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("b".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("trashed".into()),
                    weight: Some(5.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Trash { target: EntityTarget::ExternalId("trashed".into()) },
            ])
            .unwrap();

        let schema = engine.schema();
        let def = schema.indexes.iter().find(|i| i.name == "r").unwrap();
        let IndexKind::Rank { relations: rel_ids, weighted } = &def.kind else { panic!("expected Rank") };

        let spec = RankSpec { type_id: def.type_id, relations: rel_ids, weighted: *weighted };

        // 1. Test `converge_now = true` WITHOUT any follow-up drain!
        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                rebuild_in_txn(txn, dbs, db, def.type_id, rel_ids, *weighted, true)?;

                // Must ALREADY be converged with 0 dirty nodes needing pushes!
                let remaining = drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 100)?;
                assert_eq!(remaining, 0, "converge_now=true must converge inside rebuild_in_txn");

                let bound = l1_error_bound(txn, db)?;
                assert!(bound < 1e-4, "expected tight L1 error bound, got {bound}");

                let mismatches = check_rank(txn, dbs, Some(db), def.id, &def.name, spec)?;
                assert!(mismatches.is_empty(), "check_rank failed: {mismatches:?}");

                // Because a -> c has weight 0.0 (ignored), c receives only teleport (0.15) while a & b get cycle mass.
                let top = scan_ranked(txn, db, false, None)?;
                assert_eq!(top.len(), 3);
                assert!(top[0].1 > 0.5 && top[1].1 > 0.5 && (top[2].1 - 0.15).abs() < 1e-5, "scores={top:?}");
                Ok(())
            })
            .unwrap();

        // 2. Test `converge_now = false`: leaves x == 0.0, r == 0.15, TAG_DIRTY populated, and valid out_weight.
        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                rebuild_in_txn(txn, dbs, db, def.type_id, rel_ids, *weighted, false)?;

                let mismatches = check_rank(txn, dbs, Some(db), def.id, &def.name, spec)?;
                assert!(mismatches.is_empty(), "deferred check_rank failed: {mismatches:?}");

                let top = scan_ranked(txn, db, false, None)?;
                assert_eq!(top.len(), 3);
                assert!(top.iter().all(|&(_, score)| score == 0.0), "converge_now=false must leave x=0: {top:?}");

                // Every live node must be dirty so background drain converges them.
                let mut cur = txn.cursor(db)?;
                let mut dirty_cnt = 0usize;
                let mut step = cur.seek_ge(&[TAG_DIRTY])?;
                while let Some((k, _)) = step {
                    if k.first() != Some(&TAG_DIRTY) {
                        break;
                    }
                    dirty_cnt += 1;
                    step = cur.next()?;
                }
                assert_eq!(dirty_cnt, 3);

                // Exercise drain_pushes_in_txn: 0-budget no-op, stray stale_dirty cleanup, partial budget, full drain.
                let stray = EntityKey(999_999);
                let stray_key = dirty_key_for_r(1.0, stray);
                txn.put(db, &stray_key, &[])?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 0)?, 0);
                let partial = drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 2)?;
                assert_eq!(partial, 2);
                let rest = drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 10_000)?;
                assert!(rest > 0);
                assert!(txn.get(db, &stray_key)?.is_none(), "stray dirty key must be cleaned up");
                assert!(check_rank(txn, dbs, Some(db), def.id, &def.name, spec)?.is_empty());
                let top_after = scan_ranked(txn, db, false, None)?;
                assert!(top_after[0].1 > 0.5 && top_after[1].1 > 0.5 && (top_after[2].1 - 0.15).abs() < 1e-5);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn drain_pushes_epsilon_boundaries_and_bounded_refill() {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([2; 16]));
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let (engine, _) = Engine::open_with_options(
            store,
            vfs,
            clock,
            std::path::PathBuf::from("/sim-rank-eps"),
            DurabilityMode::Unsafe,
            reg,
            false,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("name".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "r".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["refs".into()], weighted: true } },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "refs".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: true, ..Default::default() },
        );
        engine.set_schema(&RawSchema { types, relations }).unwrap();

        engine
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("a".into()),
                    fields: vec![("name".into(), CanonicalValue::String("a".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("b".into()),
                    fields: vec![("name".into(), CanonicalValue::String("b".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("c".into()),
                    fields: vec![("name".into(), CanonicalValue::String("c".into()))],
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("b".into()),
                    weight: Some(1.0_f64.to_bits()),
                    info: None,
                },
            ])
            .unwrap();

        let schema = engine.schema();
        let def = schema.indexes.iter().find(|i| i.name == "r").unwrap();
        let IndexKind::Rank { relations: rel_ids, weighted } = &def.kind else { panic!("expected Rank") };

        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let lookup_ek = |ext: &str| -> Result<EntityKey> {
                    let raw = txn.get(dbs.ext_id, ext.as_bytes())?.expect("ext_id");
                    Ok(EntityKey(u64::from_le_bytes(raw.try_into().expect("8"))))
                };
                let ek_a = lookup_ek("a")?;
                let ek_b = lookup_ek("b")?;
                let ek_c = lookup_ek("c")?;

                // Exact power-of-two IEEE-754 parameters: damping = 0.5, epsilon = 0.25.
                txn.truncate(db)?;
                let meta = RankMeta { damping: 0.5, epsilon: 0.25, node_count: 3 };
                txn.put(db, &[TAG_META], &meta.encode())?;

                // 1. Sub-epsilon (|r| < eps) and exact-epsilon (|r| == eps) stale TAG_DIRTY entries
                // must execute 0 pushes and be cleaned up from TAG_DIRTY.
                let n_a0 = RankNode { x: 0.0, r: 0.0, out_weight: 1.0 };
                let n_b0 = RankNode { x: 0.0, r: 0.125, out_weight: 0.0 };
                let n_c0 = RankNode { x: 0.0, r: 0.25, out_weight: 0.0 };
                save_node(txn, db, ek_a, None, n_a0, 0.25)?;
                save_node(txn, db, ek_b, None, n_b0, 0.25)?;
                save_node(txn, db, ek_c, None, n_c0, 0.25)?;
                let dk_b_stale = dirty_key_for_r(0.125, ek_b);
                let dk_c_stale = dirty_key_for_r(0.25, ek_c);
                txn.put(db, &dk_b_stale, &[])?;
                txn.put(db, &dk_c_stale, &[])?;

                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 100)?, 0);
                assert!(txn.get(db, &dk_b_stale)?.is_none());
                assert!(txn.get(db, &dk_c_stale)?.is_none());
                assert_eq!(load_node(txn, db, ek_b)?.unwrap().x, 0.0);
                assert_eq!(load_node(txn, db, ek_c)?.unwrap().x, 0.0);

                // 2. Pushing `a` (r = 0.5) sends mass = 0.5 * 0.5 = 0.25 == eps to `b` (r = 0.0):
                // `b` must NOT be enqueued (strictly > eps), so total pushes == 1.
                save_node(txn, db, ek_a, Some(n_a0), RankNode { x: 0.0, r: 0.5, out_weight: 1.0 }, 0.25)?;
                save_node(txn, db, ek_b, Some(n_b0), RankNode { x: 0.0, r: 0.0, out_weight: 0.0 }, 0.25)?;
                txn.put(db, &dk_c_stale, &[])?;

                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 100)?, 1);
                let node_a = load_node(txn, db, ek_a)?.unwrap();
                let node_b = load_node(txn, db, ek_b)?.unwrap();
                assert_eq!(node_a.x, 0.5);
                assert_eq!(node_a.r, 0.0);
                assert_eq!(node_b.x, 0.0);
                assert_eq!(node_b.r, 0.25);
                assert!(txn.get(db, &dirty_key_for_r(0.25, ek_b))?.is_none());

                // 3. Bounded `max_pushes = 1` refill across a stale dirty key (`ek_a` in a higher bucket)
                // into a live dirty key (`ek_c` with r = 0.5) ensures `next_dirty_cursor` advances cleanly.
                let dk_a_stale = dirty_key_for_r(1.0, ek_a);
                txn.put(db, &dk_a_stale, &[])?;
                save_node(txn, db, ek_c, Some(n_c0), RankNode { x: 0.0, r: 0.5, out_weight: 0.0 }, 0.25)?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 1)?, 1);
                assert_eq!(load_node(txn, db, ek_c)?.unwrap().x, 0.5);
                assert!(txn.get(db, &dk_a_stale)?.is_none());
                Ok(())
            })
            .unwrap();

        // `drain_rank_chunk_with_receipt` with `max_pushes == 0` must return `(0, None)` without
        // committing an empty maintenance txn or bumping `maint_seq`, even when `TAG_DIRTY` is non-empty.
        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                rebuild_in_txn(txn, dbs, db, def.type_id, rel_ids, *weighted, false)
            })
            .unwrap();
        let (ro, _) = engine.begin_read_pinned().unwrap();
        let maint_before = elmdb_engine::read_maint_seq(&ro, &engine.dbs()).unwrap();
        drop(ro);
        assert_eq!(drain_rank_chunk_with_receipt(&engine, def.id, 0).unwrap(), (0, None));
        let (ro, _) = engine.begin_read_pinned().unwrap();
        assert_eq!(elmdb_engine::read_maint_seq(&ro, &engine.dbs()).unwrap(), maint_before);
        let db = engine.gate().open_subdb_ro(&ro, &def.subdb_slot().name(), DbFlags::DEFAULT).unwrap().unwrap();
        let health_dirty = rank_health_in_txn(&ro, db).unwrap();
        assert_eq!(health_dirty.node_count, 3);
        assert!(health_dirty.dirty_count > 0);
        assert!(health_dirty.residual_l1 > 0.0);
        drop(ro);

        // After draining to convergence, `dirty_count == 0` and `residual_l1 == 0.0`.
        flush_rank(&engine, def.id).unwrap();
        let (ro2, _) = engine.begin_read_pinned().unwrap();
        let db2 = engine.gate().open_subdb_ro(&ro2, &def.subdb_slot().name(), DbFlags::DEFAULT).unwrap().unwrap();
        let health_clean = rank_health_in_txn(&ro2, db2).unwrap();
        assert_eq!(health_clean.node_count, 3);
        assert_eq!(health_clean.dirty_count, 0);
        assert_eq!(health_clean.residual_l1, 0.0);
    }

    #[test]
    fn gauss_southwell_heap_ordering_and_residual_cancellation_clears_dirty_table() {
        assert_eq!(std::mem::size_of::<NodeIdx>(), 4);
        assert_eq!(std::mem::size_of::<HeapSlot>(), 4);

        // 1. 4-ary IndexedMaxHeap: ordering, tie-breaking, Floyd O(k) heapify, 4th-child sift_down,
        //    interior remove needing sift_up, and a 2,000-op seeded differential oracle.
        let mut h = IndexedMaxHeap::default();
        assert!(h.pop().is_none());
        h.finish_heapify(); // empty heapify no-op
        const V: usize = 32;
        for _ in 0..V {
            h.register_node();
        }
        h.remove(NodeIdx(0)); // removing absent node is a no-op
        h.upsert(NodeIdx(0), EntityKey(2), 0.5);
        h.upsert(NodeIdx(1), EntityKey(1), 0.5);
        h.upsert(NodeIdx(2), EntityKey(3), 0.9);
        assert_eq!(h.len(), 3);
        assert_eq!(h.pop().unwrap().key, EntityKey(3));
        assert_eq!(h.pop().unwrap().key, EntityKey(1));
        assert_eq!(h.pop().unwrap().key, EntityKey(2));
        assert!(h.pop().is_none());

        let assert_4ary_invariants = |heap: &IndexedMaxHeap, ctx: &str| {
            let mut present_slots = 0usize;
            for (slot, entry) in heap.entries.iter().enumerate() {
                assert_eq!(heap.pos[entry.idx.as_usize()], HeapSlot(slot as u32), "{ctx}: pos mismatch at {slot}");
                if slot > 0 {
                    let parent = (slot - 1) >> 2;
                    assert!(
                        !entry.higher_than(heap.entries[parent]),
                        "{ctx}: 4-ary heap order violated at slot {slot} (parent {parent})"
                    );
                }
            }
            for &pos_slot in &heap.pos {
                if pos_slot.is_present() {
                    present_slots += 1;
                }
            }
            assert_eq!(present_slots, heap.len(), "{ctx}: pos present count != entries.len()");
        };

        // Floyd heapify across boundary sizes (1, 5, 6, 8, 21) asserting 4-ary invariants *immediately*
        // after `finish_heapify()` (so `len / 4 -> len % 4` at `len = 8`, missing `.rev()`, and
        // `first_child + 4 -> first_child * 4` at `slot = 4` are all killed directly).
        for vals in [
            vec![4.0],
            vec![1.0, 2.0, 3.0, 4.0, 9.0],
            vec![1.0, 2.0, 3.0, 4.0, 5.0, 9.0],
            vec![1.0, 2.0, 3.0, 4.0, 5.0, 9.0, 8.0, 7.0],
            (1..=21).map(|v| v as f64).collect::<Vec<_>>(),
        ] {
            for (i, &val) in vals.iter().enumerate() {
                h.push_unheapified(DirtyQueueItem { abs_r: val, key: EntityKey(i as u64 + 1), idx: NodeIdx(i as u32) });
            }
            h.finish_heapify();
            assert_4ary_invariants(&h, "after finish_heapify");
            let mut expected = vals;
            expected.sort_by(|a, b| b.total_cmp(a));
            let mut heapified = Vec::new();
            while let Some(it) = h.pop() {
                heapified.push(it.abs_r);
            }
            assert_eq!(heapified, expected);
        }

        // Targeted 4-ary remove where `last` MUST sift UP past `parent(s) = (s - 1) >> 2`.
        // Slots: 0=10, 1=9, 2=2, 3=8, 4=7, 5..=8=5..=2 (under 1), 9=1 (under 2), 10..=12=0 (under 2),
        // 13=6 (under 3). Removing idx 9 (slot 9, val 1) moves last (val 6) into slot 9 whose parent
        // is slot 2 (val 2 < 6), requiring sift_up past slot 2.
        let init_4ary = [10.0, 9.0, 2.0, 8.0, 7.0, 5.0, 4.0, 3.0, 2.5, 1.0, 0.5, 0.25, 0.0, 6.0];
        for (i, val) in init_4ary.into_iter().enumerate() {
            h.upsert(NodeIdx(i as u32), EntityKey(i as u64 + 1), val);
        }
        h.remove(NodeIdx(9));
        assert_4ary_invariants(&h, "immediately after remove needing sift_up");
        h.remove(NodeIdx(9)); // removing absent entry is a no-op
        let mut drained = Vec::new();
        while let Some(it) = h.pop() {
            drained.push(it.abs_r);
        }
        assert_eq!(drained, vec![10.0, 9.0, 8.0, 7.0, 6.0, 5.0, 4.0, 3.0, 2.5, 2.0, 0.5, 0.25, 0.0]);

        // Differential oracle over 2,000 seeded ops (upsert increase/decrease/tie, remove, pop)
        // asserting strict 4-ary heap order + exact `pos` bijection + `len <= V` at every step.
        let mut oracle: BTreeMap<NodeIdx, (EntityKey, f64)> = BTreeMap::new();
        let mut rng = 0x51a7_c0de_u64;
        let mut next_u64 = || -> u64 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            rng
        };
        for _ in 0..2_000 {
            let op = next_u64() % 10;
            let idx = NodeIdx(((next_u64() as usize) % V) as u32);
            let key = EntityKey((idx.0 as u64) + 1);
            match op {
                0..=5 => {
                    // Use quantized priorities so ties on `abs_r` occur frequently.
                    let abs_r = ((next_u64() % 16) as f64 + 1.0) * 0.25;
                    h.upsert(idx, key, abs_r);
                    oracle.insert(idx, (key, abs_r));
                }
                6..=7 => {
                    h.remove(idx);
                    oracle.remove(&idx);
                }
                _ => {
                    let got = h.pop();
                    let expected = oracle
                        .iter()
                        .max_by(|(_, (ka, ra)), (_, (kb, rb))| ra.total_cmp(rb).then_with(|| kb.cmp(ka)))
                        .map(|(&i, &(k, r))| (i, k, r));
                    match (got, expected) {
                        (None, None) => {}
                        (Some(g), Some((ei, ek, er))) => {
                            assert_eq!((g.idx, g.key, g.abs_r.to_bits()), (ei, ek, er.to_bits()));
                            oracle.remove(&ei);
                        }
                        (g, e) => panic!("heap pop mismatch: got {g:?}, expected {e:?}"),
                    }
                }
            }
            assert_eq!(h.len(), oracle.len());
            assert!(h.len() <= V);
            for (slot, entry) in h.entries.iter().enumerate() {
                assert_eq!(h.pos[entry.idx.as_usize()], HeapSlot(slot as u32));
                if slot > 0 {
                    let parent = (slot - 1) >> 2;
                    assert!(!entry.higher_than(h.entries[parent]), "4-ary heap order violated at slot {slot}");
                }
            }
            for (idx_check, pos_slot) in h.pos.iter().enumerate() {
                assert_eq!(pos_slot.is_present(), oracle.contains_key(&NodeIdx(idx_check as u32)));
            }
        }

        // 2. Pushing `a` (r = +0.5) cancels `b`'s pre-existing dirty residual (r = -0.25) to 0.0:
        //    `b` was loaded via `load_node` (not from TAG_DIRTY), yet `was_in_dirty_table` must still
        //    delete `dirty_key(b)`! Also test non-finite overflow fail-closed in drain writeback.
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([3; 16]));
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let (engine, _) = Engine::open_with_options(
            store,
            vfs,
            clock,
            std::path::PathBuf::from("/sim-rank-gs"),
            DurabilityMode::Unsafe,
            reg,
            false,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("name".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "r".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["refs".into()], weighted: true } },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "refs".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: true, ..Default::default() },
        );
        engine.set_schema(&RawSchema { types, relations }).unwrap();
        engine
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("a".into()),
                    fields: vec![("name".into(), CanonicalValue::String("a".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("b".into()),
                    fields: vec![("name".into(), CanonicalValue::String("b".into()))],
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("b".into()),
                    weight: Some(1.0_f64.to_bits()),
                    info: None,
                },
            ])
            .unwrap();

        let schema = engine.schema();
        let def = schema.indexes.iter().find(|i| i.name == "r").unwrap();
        let IndexKind::Rank { relations: rel_ids, weighted } = &def.kind else { panic!("expected Rank") };

        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let lookup_ek = |ext: &str| -> Result<EntityKey> {
                    let raw = txn.get(dbs.ext_id, ext.as_bytes())?.expect("ext_id");
                    Ok(EntityKey(u64::from_le_bytes(raw.try_into().expect("8"))))
                };
                let ek_a = lookup_ek("a")?;
                let ek_b = lookup_ek("b")?;

                txn.truncate(db)?;
                let meta = RankMeta { damping: 0.5, epsilon: 0.1, node_count: 2 };
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 0.5, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: -0.25, out_weight: 0.0 }, 0.1)?;

                // `max_pushes = 1` seeds only `ek_a`, pushes `ek_a` (+0.25 to `ek_b`), cancelling `ek_b.r` to 0.0!
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 1)?, 1);
                assert_eq!(load_node(txn, db, ek_b)?.unwrap().r, 0.0);
                assert!(
                    txn.get(db, &dirty_key_for_r(-0.25, ek_b))?.is_none(),
                    "cancelled dirty neighbor must be removed from TAG_DIRTY"
                );

                // Active-heap cancellation: `max_pushes = 2` seeds BOTH `ek_a` and `ek_b` into `heap`;
                // pushing `ek_a` cancels already-queued `ek_b` to 0.0, so `heap.remove(v_idx)` removes
                // `ek_b` before it can ever be popped (`pushes == 1`, `ek_b.x == 0.0`).
                txn.truncate(db)?;
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 0.5, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: -0.25, out_weight: 0.0 }, 0.1)?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 2)?, 1);
                let b_after = load_node(txn, db, ek_b)?.unwrap();
                assert_eq!(b_after.x, 0.0);
                assert_eq!(b_after.r, 0.0);
                assert!(txn.get(db, &dirty_key_for_r(-0.25, ek_b))?.is_none());

                // Neighbor loaded at exactly `|r| == eps` (clean, not in TAG_DIRTY) pushed past `eps`
                // *within the same quantized bucket as `eps`* (0.1 -> 0.1005) must still have
                // `orig_dirty_bucket == None` and insert `dirty_key_for_r(0.1005, ek_b)` into TAG_DIRTY.
                txn.truncate(db)?;
                let meta_tiny = RankMeta { damping: 0.001, epsilon: 0.1, node_count: 2 };
                txn.put(db, &[TAG_META], &meta_tiny.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 0.5, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 0.1, out_weight: 0.0 }, 0.1)?;
                assert_eq!(inv_dirty_bucket(0.1), inv_dirty_bucket(0.1005));
                assert!(txn.get(db, &dirty_key_for_r(0.1, ek_b))?.is_none());
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 1)?, 1);
                assert!(
                    txn.get(db, &dirty_key_for_r(0.1005, ek_b))?.is_some(),
                    "clean neighbor at |r| == eps pushed past eps in same bucket must be inserted into TAG_DIRTY"
                );

                // Overflowing `x + r` to infinity fails closed with Internal.
                let a_prev = load_node(txn, db, ek_a)?.unwrap();
                save_node(txn, db, ek_a, Some(a_prev), RankNode { x: f64::MAX, r: f64::MAX, out_weight: 0.0 }, 0.1)?;
                assert_eq!(
                    drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 1).unwrap_err().code,
                    ErrorCode::Internal
                );
                Ok(())
            })
            .unwrap();

        // Self-loop re-queue inside `drain_pushes_in_txn`: `b -> b` with damping=0.5, eps=0.1, r=0.5
        // re-enqueues `b` twice (0.25 -> 0.125 -> 0.0625 <= 0.1) in 3 pushes using cached `adj_cache`.
        engine
            .execute_batch(&[WireOp::Link {
                source: EntityTarget::ExternalId("b".into()),
                rel_kind: "refs".into(),
                target: EntityTarget::ExternalId("b".into()),
                weight: Some(1.0_f64.to_bits()),
                info: None,
            }])
            .unwrap();
        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let raw = txn.get(dbs.ext_id, b"b")?.expect("ext_id b");
                let ek_b = EntityKey(u64::from_le_bytes(raw.try_into().expect("8")));
                txn.truncate(db)?;
                let meta = RankMeta { damping: 0.5, epsilon: 0.1, node_count: 1 };
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 0.5, out_weight: 1.0 }, 0.1)?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 10)?, 3);
                let b_final = load_node(txn, db, ek_b)?.unwrap();
                assert!((b_final.x - 0.875).abs() < 1e-12);
                assert!((b_final.r - 0.0625).abs() < 1e-12);
                assert!(txn.get(db, &dirty_key_for_r(0.5, ek_b))?.is_none());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn drain_pushes_true_max_abs_r_order_partial_check_rank_eps_edges_and_writeback_skip() {
        use elmdb_engine::{
            Cardinality, RawField, RawFieldKind, RawIndex, RawIndexKind, RawRelation, RawSchema, RawType,
        };
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore, SimVfs};
        use elmdb_storage::{BootId, DurabilityMode, StorageError};
        use elmdb_wire::{CanonicalValue, EntityTarget, WireOp};
        use std::collections::BTreeMap;

        struct CountingKvMut<'a, W: KvMut> {
            inner: &'a mut W,
            gets: std::cell::RefCell<Vec<Vec<u8>>>,
            puts: Vec<Vec<u8>>,
            dels: Vec<Vec<u8>>,
        }
        impl<W: KvMut> KvRead for CountingKvMut<'_, W> {
            type Cursor<'c>
                = W::Cursor<'c>
            where
                Self: 'c;
            fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<&[u8]>, StorageError> {
                self.gets.borrow_mut().push(key.to_vec());
                self.inner.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.inner.cursor(db)
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.inner.entries(db)
            }
            fn txnid(&self) -> u64 {
                self.inner.txnid()
            }
            fn open_subdb_existing(
                &self,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_existing(name, flags)
            }
        }
        impl<W: KvMut> KvMut for CountingKvMut<'_, W> {
            fn open_subdb(&mut self, name: &str, flags: DbFlags) -> std::result::Result<SubDbHandle, StorageError> {
                self.inner.open_subdb(name, flags)
            }
            fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<(), StorageError> {
                self.puts.push(key.to_vec());
                self.inner.put(db, key, val)
            }
            fn put_no_overwrite(
                &mut self,
                db: SubDbHandle,
                key: &[u8],
                val: &[u8],
            ) -> std::result::Result<bool, StorageError> {
                self.puts.push(key.to_vec());
                self.inner.put_no_overwrite(db, key, val)
            }
            fn del(&mut self, db: SubDbHandle, key: &[u8]) -> std::result::Result<bool, StorageError> {
                self.dels.push(key.to_vec());
                self.inner.del(db, key)
            }
            fn truncate(&mut self, db: SubDbHandle) -> std::result::Result<(), StorageError> {
                self.inner.truncate(db)
            }
        }

        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([9; 16]));
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let (engine, _) = Engine::open_with_options(
            store,
            vfs,
            clock,
            std::path::PathBuf::from("/sim-rank-gs"),
            DurabilityMode::Unsafe,
            reg,
            false,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("name".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "r".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["refs".into(), "refs2".into()], weighted: true } },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields: fields.clone(), indexes, ..Default::default() });
        types.insert("Other".into(), RawType { fields, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "refs".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: true, ..Default::default() },
        );
        relations.insert(
            "refs2".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: true, ..Default::default() },
        );
        engine.set_schema(&RawSchema { types, relations }).unwrap();

        // Graph: a -> b (parallel via refs w=1 + refs2 w=3), a -> z (zero-weight edge, must not load z),
        // a -> unindexed Other node (must be filtered out), b -> d, c -> d.
        engine
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("a".into()),
                    fields: vec![("name".into(), CanonicalValue::String("a".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("b".into()),
                    fields: vec![("name".into(), CanonicalValue::String("b".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("c".into()),
                    fields: vec![("name".into(), CanonicalValue::String("c".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("d".into()),
                    fields: vec![("name".into(), CanonicalValue::String("d".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("z".into()),
                    fields: vec![("name".into(), CanonicalValue::String("z".into()))],
                },
                WireOp::Create {
                    type_name: "Other".into(),
                    external_id: Some("o".into()),
                    fields: vec![("name".into(), CanonicalValue::String("o".into()))],
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("b".into()),
                    weight: Some(1.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs2".into(),
                    target: EntityTarget::ExternalId("b".into()),
                    weight: Some(3.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("z".into()),
                    weight: Some(0.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("o".into()),
                    weight: Some(1.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("b".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("d".into()),
                    weight: Some(1.0_f64.to_bits()),
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("c".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("d".into()),
                    weight: Some(1.0_f64.to_bits()),
                    info: None,
                },
            ])
            .unwrap();

        let schema = engine.schema();
        let def = schema.indexes.iter().find(|i| i.name == "r").unwrap();
        let IndexKind::Rank { relations: rel_ids, weighted } = &def.kind else { panic!("expected Rank") };
        let rank_id = def.id;

        // 0. Run `check_rank` right after a partial-budget drain on the real committed graph
        // (kills deleting `!` in `now_dirty && !wn.was_in_dirty_table` on real dirty propagation!).
        assert_eq!(drain_rank_chunk(&engine, rank_id, 1).unwrap(), 1);
        {
            let (ro, sc) = engine.begin_read_pinned().unwrap();
            let rdef = sc.index_by_id(rank_id).unwrap();
            let rdb = engine.gate().open_subdb_ro(&ro, &rdef.subdb_slot().name(), DbFlags::DEFAULT).unwrap();
            let issues = check_rank(
                &ro,
                &engine.dbs(),
                rdb,
                rank_id,
                &rdef.name,
                RankSpec { type_id: rdef.type_id, relations: rel_ids, weighted: *weighted },
            )
            .unwrap();
            assert!(issues.is_empty(), "partial drain must leave check_rank clean: {issues:?}");
        }

        engine
            .run_maintenance_write(|txn, _, dbs| {
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let lookup_ek = |ext: &str| -> Result<EntityKey> {
                    let raw = txn.get(dbs.ext_id, ext.as_bytes())?.expect("ext_id");
                    Ok(EntityKey(u64::from_le_bytes(raw.try_into().expect("8"))))
                };
                let ek_a = lookup_ek("a")?;
                let ek_b = lookup_ek("b")?;
                let ek_c = lookup_ek("c")?;
                let ek_d = lookup_ek("d")?;
                let ek_z = lookup_ek("z")?;

                // 1. True Gauss-Southwell increase-key + writeback skip + single-read neighbor +
                //    zero-weight edge exclusion + NodeIdx parallel-edge coalescing inside `drain_pushes_in_txn`:
                // Seed a=4.0, b=0.2, c=1.0 (3 dirty nodes, all loaded in one `max_pushes=3` seed slice),
                // d=0.0 clean, z=0.0 clean (connected to a via zero-weight edge -> must never be fetched).
                // Push 1 pops a (4.0) -> parallel edges a->b (w=1, w=3) coalesce to prob=1.0, raising b to 2.2 > 1.0
                // (while filtering out unindexed a->o and zero-weight a->z!).
                // Push 2 MUST pop b (2.2) before c (1.0) -> discovers d with a SINGLE node_key(ek_d) get, raising d to 1.1 > 1.0.
                // Push 3 MUST pop d (1.1) before c (1.0) -> c stays untouched -> 0 puts/dels for c!
                txn.truncate(db)?;
                let meta = RankMeta { damping: 0.5, epsilon: 0.1, node_count: 5 };
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 4.0, out_weight: 4.0 / 3.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 0.2, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_c, None, RankNode { x: 0.0, r: 1.0, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_d, None, RankNode { x: 0.0, r: 0.0, out_weight: 0.0 }, 0.1)?;
                save_node(txn, db, ek_z, None, RankNode { x: 0.0, r: 0.0, out_weight: 0.0 }, 0.1)?;

                {
                    let mut counted = CountingKvMut {
                        inner: txn,
                        gets: std::cell::RefCell::new(Vec::new()),
                        puts: Vec::new(),
                        dels: Vec::new(),
                    };
                    assert_eq!(drain_pushes_in_txn(&mut counted, dbs, db, rel_ids, *weighted, 3)?, 3);
                    let d_gets = counted.gets.borrow().iter().filter(|k| k.as_slice() == node_key(ek_d)).count();
                    assert_eq!(d_gets, 1, "newly discovered neighbor d must be read from KV exactly once");
                    let z_gets = counted.gets.borrow().iter().filter(|k| k.as_slice() == node_key(ek_z)).count();
                    assert_eq!(z_gets, 0, "zero-weight edge target z must never be loaded from KV");
                    assert!(
                        !counted.puts.contains(&node_key(ek_c).to_vec()),
                        "unchanged node c must skip TAG_NODE put"
                    );
                    assert!(
                        !counted.puts.contains(&order_key(0.0, ek_c).to_vec()),
                        "unchanged node c must skip TAG_ORDER put"
                    );
                    assert!(
                        !counted.puts.contains(&dirty_key_for_r(1.0, ek_c).to_vec()),
                        "already-dirty node c must skip TAG_DIRTY put"
                    );
                    assert!(
                        !counted.dels.contains(&dirty_key_for_r(1.0, ek_c).to_vec()),
                        "still-dirty node c must skip TAG_DIRTY del"
                    );
                }
                assert_eq!(load_node(txn, db, ek_a)?.unwrap().x, 4.0);
                assert!((load_node(txn, db, ek_b)?.unwrap().x - 2.2).abs() < 1e-12, "b (2.2) must pop before c (1.0)");
                assert!((load_node(txn, db, ek_d)?.unwrap().x - 1.1).abs() < 1e-12, "d (1.1) must pop before c (1.0)");
                assert_eq!(load_node(txn, db, ek_c)?.unwrap().x, 0.0, "c (1.0) must wait behind b (2.2) and d (1.1)");

                // 2. True decrease-key order: a=-4.0, b=2.5, c=2.0 (all 3 seeded), d=0.0 clean.
                // Push 1 pops a (-4.0) -> lowers b from 2.5 to 0.5 < c (2.0).
                // Push 2 MUST pop c (2.0) before stale b (2.5->0.5) -> raises d to 1.0 > 0.5.
                // Push 3 MUST pop d (1.0) before b (0.5) -> b.x remains 0.0!
                txn.truncate(db)?;
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: -4.0, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 2.5, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_c, None, RankNode { x: 0.0, r: 2.0, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_d, None, RankNode { x: 0.0, r: 0.0, out_weight: 0.0 }, 0.1)?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 3)?, 3);
                assert_eq!(load_node(txn, db, ek_c)?.unwrap().x, 2.0, "c (2.0) must pop before lowered b (0.5)");
                assert_eq!(load_node(txn, db, ek_d)?.unwrap().x, 1.0, "d (1.0) must pop before lowered b (0.5)");
                assert_eq!(load_node(txn, db, ek_b)?.unwrap().x, 0.0, "lowered b (0.5) must not pop at stale 2.5");

                // 3. Exact `ar == eps` boundary on both seed Vacant and neighbor push!
                txn.truncate(db)?;
                txn.put(db, &[TAG_META], &meta.encode())?;
                // a pushes 0.5 * 0.2 = 0.1 == eps to b (clean -> stays clean, NOT dirty!).
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 0.2, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 0.0, out_weight: 1.0 }, 0.1)?;
                // c has exact r == eps with a stale TAG_DIRTY entry -> must NOT be pushed and must be cleaned!
                save_node(txn, db, ek_c, None, RankNode { x: 0.0, r: 0.1, out_weight: 1.0 }, 0.1)?;
                let dk_c_stale = dirty_key_for_r(0.1, ek_c);
                txn.put(db, &dk_c_stale, &[])?;
                save_node(txn, db, ek_d, None, RankNode { x: 0.0, r: 0.0, out_weight: 0.0 }, 0.1)?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 10)?, 1);
                assert!(
                    txn.get(db, &dirty_key_for_r(0.1, ek_b))?.is_none(),
                    "neighbor at exact ar == eps must not become dirty"
                );
                assert!(txn.get(db, &dk_c_stale)?.is_none(), "stale TAG_DIRTY at exact ar == eps must be removed");

                // 4. Partial-budget drain: clean neighbor -> newly dirty, dirty neighbor -> moved bucket,
                //    and dirty neighbor with <3.1% jitter -> same bucket (0 TAG_DIRTY writes/deletes).
                txn.truncate(db)?;
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 1.0, out_weight: 4.0 / 3.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 0.0, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_c, None, RankNode { x: 0.0, r: 0.0, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_d, None, RankNode { x: 0.0, r: 0.0, out_weight: 0.0 }, 0.1)?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 1)?, 1);
                assert!(
                    txn.get(db, &dirty_key_for_r(0.5, ek_b))?.is_some(),
                    "newly dirty neighbor must be persisted to TAG_DIRTY"
                );

                // Cross-bucket move on partial drain: a (-2.0) lowers b (2.0 -> 1.0), deleting old bucket 2.0 and putting 1.0.
                txn.truncate(db)?;
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: -2.0, out_weight: 4.0 / 3.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 2.0, out_weight: 1.0 }, 0.1)?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, rel_ids, *weighted, 1)?, 1);
                assert!(
                    txn.get(db, &dirty_key_for_r(2.0, ek_b))?.is_none(),
                    "old bucket must be deleted on bucket move"
                );
                assert!(
                    txn.get(db, &dirty_key_for_r(1.0, ek_b))?.is_some(),
                    "new bucket must be inserted on bucket move"
                );

                // Same-bucket jitter on partial drain: damping=0.005, a=1.0 (> b=0.85) pushes +0.005 to b (0.85 -> 0.855,
                // both inside [27/32, 27.5/32) = same bucket) -> 0 TAG_DIRTY writes/deletes for b.
                txn.truncate(db)?;
                let meta_small = RankMeta { damping: 0.005, epsilon: 0.1, node_count: 2 };
                txn.put(db, &[TAG_META], &meta_small.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 1.0, out_weight: 4.0 / 3.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: 0.85, out_weight: 1.0 }, 0.1)?;
                assert_eq!(inv_dirty_bucket(0.85), inv_dirty_bucket(0.855));
                {
                    let mut counted = CountingKvMut {
                        inner: txn,
                        gets: std::cell::RefCell::new(Vec::new()),
                        puts: Vec::new(),
                        dels: Vec::new(),
                    };
                    assert_eq!(drain_pushes_in_txn(&mut counted, dbs, db, rel_ids, *weighted, 1)?, 1);
                    assert!(
                        !counted.puts.contains(&dirty_key_for_r(0.855, ek_b).to_vec()),
                        "same-bucket jitter must skip TAG_DIRTY put"
                    );
                    assert!(
                        !counted.dels.contains(&dirty_key_for_r(0.85, ek_b).to_vec()),
                        "same-bucket jitter must skip TAG_DIRTY del"
                    );
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    #[ignore = "tracked in #306: awaits v3 global L1 budget early stop"]
    fn spread_graph_drain_respects_global_l1_budget() {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([4; 16]));
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let (engine, _) = Engine::open_with_options(
            store,
            vfs,
            clock,
            std::path::PathBuf::from("/sim-rank-budget"),
            DurabilityMode::Unsafe,
            reg,
            false,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("name".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "r".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["refs".into()], weighted: false } },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "refs".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: false, ..Default::default() },
        );
        engine.set_schema(&RawSchema { types, relations }).unwrap();

        let n = 500usize;
        let mut ops = Vec::with_capacity(n * 4);
        for i in 0..n {
            ops.push(WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("d{i}")),
                fields: vec![("name".into(), CanonicalValue::String(format!("d{i}")))],
            });
        }
        for i in 0..n {
            for step in [1usize, 7, 29] {
                ops.push(WireOp::Link {
                    source: EntityTarget::ExternalId(format!("d{i}")),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId(format!("d{}", (i + step) % n)),
                    weight: None,
                    info: None,
                });
            }
        }
        engine.execute_batch(&ops).unwrap();
        let rank_id = engine.schema().indexes.iter().find(|i| i.name == "r").unwrap().id;
        flush_rank(&engine, rank_id).unwrap();

        engine
            .execute_batch(&[WireOp::Link {
                source: EntityTarget::ExternalId("d0".into()),
                rel_kind: "refs".into(),
                target: EntityTarget::ExternalId(format!("d{}", n / 2)),
                weight: None,
                info: None,
            }])
            .unwrap();
        let pushes = flush_rank(&engine, rank_id).unwrap();
        assert!(pushes <= 2_500, "expected global L1 budget stop to finish in <= 2500 pushes, took {pushes}");
    }

    fn open_rank_test_sim(dir: &str) -> Engine<SimKvStore, SimVfs, SimClock> {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([5; 16]));
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let (engine, _) = Engine::open_with_options(
            store,
            vfs,
            clock,
            std::path::PathBuf::from(dir),
            DurabilityMode::Unsafe,
            reg,
            false,
        )
        .unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("name".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "r".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["refs".into()], weighted: false } },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "refs".into(),
            RawRelation { cardinality: Cardinality::ManyToMany, acyclic: false, weighted: false, ..Default::default() },
        );
        engine.set_schema(&RawSchema { types, relations }).unwrap();
        engine
    }

    #[test]
    fn check_rank_detects_spurious_dangling_and_corrupt_tag_dirty_entries() {
        let engine = open_rank_test_sim("/sim-rank-dirty-check");
        let mut ops = Vec::new();
        for i in 0..20 {
            ops.push(WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("d{i}")),
                fields: vec![("name".into(), CanonicalValue::String(format!("d{i}")))],
            });
        }
        ops.push(WireOp::Link {
            source: EntityTarget::ExternalId("d0".into()),
            rel_kind: "refs".into(),
            target: EntityTarget::ExternalId("d1".into()),
            weight: None,
            info: None,
        });
        engine.execute_batch(&ops).unwrap();
        let rank_id = engine.schema().indexes.iter().find(|i| i.name == "r").unwrap().id;
        flush_rank(&engine, rank_id).unwrap();

        let keys: Vec<EntityKey> = (0..20).map(|i| engine.get_row(&format!("d{i}")).unwrap().unwrap().key).collect();
        let d0 = keys[0];
        let run_check = || -> Vec<IndexMismatch> {
            engine
                .run_maintenance_write(|txn, schema, dbs| {
                    let def = schema.index_by_id(rank_id).unwrap();
                    let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                    let IndexKind::Rank { relations, weighted } = &def.kind else { unreachable!() };
                    check_rank(
                        txn,
                        dbs,
                        Some(db),
                        rank_id,
                        &def.name,
                        RankSpec { type_id: def.type_id, relations, weighted: *weighted },
                    )
                })
                .unwrap()
                .0
        };
        assert!(run_check().is_empty());

        // 1. Spurious clean node at *exactly* `meta.epsilon` left in TAG_DIRTY must be caught (`<= eps`),
        // and 18 spurious clean entries must stop at the 16-mismatch cap (`mismatches.len() >= 16`).
        let mut orig_d0 = None;
        engine
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let meta = load_meta(txn, db)?;
                let mut n0 = load_node(txn, db, d0)?.expect("d0 node");
                orig_d0 = Some(n0);
                n0.r = meta.epsilon;
                txn.put(db, &node_key(d0), &n0.encode())?;
                txn.put(db, &dirty_key_for_r(meta.epsilon, d0), &[])?;
                Ok(())
            })
            .unwrap();
        let m_eps = run_check();
        assert!(
            m_eps.iter().any(|m| m.detail.contains("spurious clean node")),
            "expected spurious clean node mismatch at |r| == eps, got: {m_eps:?}"
        );
        engine
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let meta = load_meta(txn, db)?;
                txn.put(db, &node_key(d0), &orig_d0.unwrap().encode())?;
                txn.del(db, &dirty_key_for_r(meta.epsilon, d0))?;
                for &ek in &keys[..18] {
                    txn.put(db, &dirty_key_for_r(0.5, ek), &[])?;
                }
                Ok(())
            })
            .unwrap();
        let m_cap_spurious = run_check();
        assert_eq!(m_cap_spurious.len(), 16, "spurious clean TAG_DIRTY cap must be 16: {m_cap_spurious:?}");

        // 2. 18 dangling EntityKeys in TAG_DIRTY must be caught and capped at 16.
        engine
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                for &ek in &keys[..18] {
                    txn.del(db, &dirty_key_for_r(0.5, ek))?;
                }
                for i in 0..18u64 {
                    txn.put(db, &dirty_key_for_r(0.5, EntityKey(999_000 + i)), &[])?;
                }
                Ok(())
            })
            .unwrap();
        let m2 = run_check();
        assert_eq!(m2.len(), 16, "dangling TAG_DIRTY cap must be 16: {m2:?}");
        assert!(m2.iter().all(|m| m.detail.contains("dangling dirty rank entry")));

        // 3. 18 dirty nodes stored under the wrong quantized TAG_DIRTY bucket must be caught and capped at 16.
        let mut orig_18 = Vec::new();
        engine
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                for i in 0..18u64 {
                    txn.del(db, &dirty_key_for_r(0.5, EntityKey(999_000 + i)))?;
                }
                for &ek in &keys[..18] {
                    let mut n = load_node(txn, db, ek)?.expect("node");
                    orig_18.push((ek, n));
                    n.r = 0.5;
                    txn.put(db, &node_key(ek), &n.encode())?;
                    txn.put(db, &dirty_key(inv_dirty_bucket(0.5) ^ 1, ek), &[])?;
                }
                Ok(())
            })
            .unwrap();
        let m_bucket = run_check();
        assert_eq!(m_bucket.len(), 16, "stale dirty rank bucket cap must be 16: {m_bucket:?}");
        assert!(m_bucket.iter().all(|m| m.detail.contains("stale dirty rank bucket")));

        // 4. Dirty node (`|r| > eps`) missing from TAG_DIRTY must be caught by forward coverage check.
        engine
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                for &(ek, orig) in &orig_18 {
                    txn.del(db, &dirty_key(inv_dirty_bucket(0.5) ^ 1, ek))?;
                    txn.put(db, &node_key(ek), &orig.encode())?;
                }
                let meta = load_meta(txn, db)?;
                let mut n0 = load_node(txn, db, d0)?.expect("d0 node");
                n0.r = meta.epsilon * 2.0;
                txn.put(db, &node_key(d0), &n0.encode())?;
                Ok(())
            })
            .unwrap();
        let m_missing = run_check();
        assert!(
            m_missing.iter().any(|m| m.detail.contains("missing from TAG_DIRTY")),
            "expected missing from TAG_DIRTY mismatch, got: {m_missing:?}"
        );

        // 5. Corrupt-length key in TAG_DIRTY must be caught by check_rank.
        engine
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                txn.put(db, &node_key(d0), &orig_d0.unwrap().encode())?;
                txn.put(db, &[TAG_DIRTY, 1, 2, 3], &[])?;
                Ok(())
            })
            .unwrap();
        let m3 = run_check();
        assert!(
            m3.iter().any(|m| m.detail.contains("corrupt dirty rank key")),
            "expected corrupt dirty rank key mismatch, got: {m3:?}"
        );
    }

    #[test]
    fn parallel_edges_coalesce_and_dense_drain_bounds_indexed_heap_and_refill() {
        // Verify normalized_transitions coalesces parallel edges to the same destination.
        let (probs, ow) = normalized_transitions(&[(EntityKey(3), 1.0), (EntityKey(1), 2.0), (EntityKey(3), 3.0)]);
        assert!((ow - 2.0).abs() < 1e-12); // max_w=3 => (1+2+3)/3 = 2.0
        assert_eq!(probs.len(), 2);
        assert_eq!(probs[0].0, EntityKey(1));
        assert!((probs[0].1 - (2.0 / 6.0)).abs() < 1e-12);
        assert_eq!(probs[1].0, EntityKey(3));
        assert!((probs[1].1 - (4.0 / 6.0)).abs() < 1e-12);

        // 1. Dense 260-node graph with out-degree 64 per node: with the 4-ary indexed heap,
        // each vertex occupies at most one slot so peak heap size is strictly `<= n` (zero stale entries).
        let engine = open_rank_test_sim("/sim-rank-dense-compact");
        let n = 260usize;
        let deg = 64usize;
        let mut ops = Vec::with_capacity(n + n * deg);
        for i in 0..n {
            ops.push(WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("c{i}")),
                fields: vec![("name".into(), CanonicalValue::String(format!("c{i}")))],
            });
        }
        for i in 0..n {
            for step in 1..=deg {
                ops.push(WireOp::Link {
                    source: EntityTarget::ExternalId(format!("c{i}")),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId(format!("c{}", (i + step) % n)),
                    weight: None,
                    info: None,
                });
            }
        }
        engine.execute_batch(&ops).unwrap();
        let rank_id = engine.schema().indexes.iter().find(|i| i.name == "r").unwrap().id;
        let pushes = drain_rank_chunk(&engine, rank_id, 600).unwrap();
        assert_eq!(pushes, 600);
        let peak_heap = LAST_DRAIN_PEAK_HEAP.with(|c| c.get());
        assert!(peak_heap > 0 && peak_heap <= n, "indexed heap peak {peak_heap} must stay strictly within 1..={n}");

        let mismatches = engine
            .run_maintenance_write(|txn, schema, dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let IndexKind::Rank { relations, weighted } = &def.kind else { unreachable!() };
                check_rank(
                    txn,
                    dbs,
                    Some(db),
                    rank_id,
                    &def.name,
                    RankSpec { type_id: def.type_id, relations, weighted: *weighted },
                )
            })
            .unwrap()
            .0;
        assert!(mismatches.is_empty(), "dense partial drain check_rank mismatches: {mismatches:?}");

        // 2. Refill slice bound: 30 isolated nodes; converge all, then make 22 dirty and leave 8 stale
        // clean keys ahead of them in TAG_DIRTY. With `max_pushes = 10`, refill #1 scans 10 keys
        // (8 stale + 2 dirty -> 2 pushes), and refill #2 MUST scan only `max_pushes - pushes = 8` keys!
        let eng_refill = open_rank_test_sim("/sim-rank-refill-bound");
        let r_ops: Vec<WireOp> = (0..30)
            .map(|i| WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("r{i}")),
                fields: vec![("name".into(), CanonicalValue::String(format!("r{i}")))],
            })
            .collect();
        eng_refill.execute_batch(&r_ops).unwrap();
        let rid = eng_refill.schema().indexes.iter().find(|i| i.name == "r").unwrap().id;
        flush_rank(&eng_refill, rid).unwrap();
        let mut rkeys: Vec<EntityKey> =
            (0..30).map(|i| eng_refill.get_row(&format!("r{i}")).unwrap().unwrap().key).collect();
        rkeys.sort_unstable();
        eng_refill
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rid).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                for &ek in &rkeys[..8] {
                    // Place 8 stale clean entries in a higher-priority bucket than 0.5 so refill #1 hits them first.
                    txn.put(db, &dirty_key_for_r(1.0, ek), &[])?;
                }
                for &ek in &rkeys[8..] {
                    let mut node = load_node(txn, db, ek)?.expect("node");
                    node.r = 0.5;
                    txn.put(db, &node_key(ek), &node.encode())?;
                    txn.put(db, &dirty_key_for_r(0.5, ek), &[])?;
                }
                Ok(())
            })
            .unwrap();
        let done = drain_rank_chunk(&eng_refill, rid, 10).unwrap();
        assert_eq!(done, 10);
        let refills = LAST_DRAIN_REFILLS.with(|v| v.borrow().clone());
        assert_eq!(
            refills,
            vec![(0, 10), (2, 8)],
            "second refill must scan only max_pushes - pushes (8), got {refills:?}"
        );
    }

    #[test]
    fn quantized_tag_dirty_global_gauss_southwell_bucket_stability_and_stale_cleanup() {
        // 1. Bucket monotonicity, ~3.1% resolution, sign invariance, and key parser round-trip.
        assert!(inv_dirty_bucket(10.0) < inv_dirty_bucket(1.03125));
        assert!(inv_dirty_bucket(1.03125) < inv_dirty_bucket(1.0));
        assert!(inv_dirty_bucket(1.0) < inv_dirty_bucket(0.5));
        assert!(inv_dirty_bucket(0.5) < inv_dirty_bucket(0.15));
        assert!(inv_dirty_bucket(0.15) < inv_dirty_bucket(1e-6));
        assert_eq!(inv_dirty_bucket(-0.75), inv_dirty_bucket(0.75));
        assert_eq!(inv_dirty_bucket(1.0), inv_dirty_bucket(1.01)); // < 3.1% stays in same bucket
        let dk = dirty_key_for_r(0.5, EntityKey(42));
        assert_eq!(parse_dirty_key(&dk).unwrap(), (inv_dirty_bucket(0.5), EntityKey(42)));
        assert_eq!(parse_dirty_key(&[TAG_DIRTY, 1, 2]).unwrap_err().code, ErrorCode::Corrupted);

        // 2. Global Gauss-Southwell partial drain: 100 isolated nodes where low EntityKeys d0..d89
        //    have tiny residual `2e-6` while high EntityKeys d90..d99 have huge residual `1.0`.
        //    A single 10-push chunk MUST drain all 10 high-residual nodes first (not d0..d9!).
        let engine = open_rank_test_sim("/sim-rank-quantized-global-gs");
        let ops: Vec<WireOp> = (0..100)
            .map(|i| WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("q{i}")),
                fields: vec![("name".into(), CanonicalValue::String(format!("q{i}")))],
            })
            .collect();
        engine.execute_batch(&ops).unwrap();
        let rank_id = engine.schema().indexes.iter().find(|i| i.name == "r").unwrap().id;
        flush_rank(&engine, rank_id).unwrap();

        let mut keys: Vec<EntityKey> =
            (0..100).map(|i| engine.get_row(&format!("q{i}")).unwrap().unwrap().key).collect();
        keys.sort_unstable();
        let mut orig_x = Vec::with_capacity(100);
        engine
            .run_maintenance_write(|txn, schema, _dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let meta = load_meta(txn, db)?;
                for (i, &ek) in keys.iter().enumerate() {
                    let mut n = load_node(txn, db, ek)?.expect("node");
                    let prev = n;
                    orig_x.push(n.x);
                    n.r = if i < 90 { meta.epsilon * 2.0 } else { 1.0 };
                    save_node(txn, db, ek, Some(prev), n, meta.epsilon)?;
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(drain_rank_chunk(&engine, rank_id, 10).unwrap(), 10);
        engine
            .run_maintenance_write(|txn, schema, dbs| {
                let def = schema.index_by_id(rank_id).unwrap();
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let meta = load_meta(txn, db)?;
                for (i, &ek) in keys.iter().enumerate() {
                    let n = load_node(txn, db, ek)?.expect("node");
                    if i < 90 {
                        assert_eq!(n.x, orig_x[i], "low-EntityKey tiny residual q{i} must wait behind hubs");
                        assert_eq!(n.r, meta.epsilon * 2.0);
                    } else {
                        assert!((n.x - (orig_x[i] + 1.0)).abs() < 1e-12, "high-EntityKey hub q{i} must drain first");
                        assert_eq!(n.r, 0.0);
                    }
                }
                let IndexKind::Rank { relations, weighted } = &def.kind else { unreachable!() };
                let issues = check_rank(
                    txn,
                    dbs,
                    Some(db),
                    rank_id,
                    &def.name,
                    RankSpec { type_id: def.type_id, relations, weighted: *weighted },
                )?;
                // Only ZLG residual invariant diffs are expected because we manually perturbed r above;
                // TAG_DIRTY itself must have 0 bucket/coverage/dangling/spurious mismatches!
                assert!(
                    issues.iter().all(|m| !m.detail.contains("dirty") && !m.detail.contains("TAG_DIRTY")),
                    "unexpected TAG_DIRTY mismatches after quantized partial drain: {issues:?}"
                );

                // 3. Bucket-move, x-update order_key move, |r|==eps -> same-bucket dirty via `save_node`,
                //    duplicate stale bucket cleanup in `seed_from_dirty`, and `u64::MAX` rollover.
                let ek = keys[0];
                let n0 = load_node(txn, db, ek)?.unwrap();
                let n1 = RankNode { x: n0.x + 1.0, r: 1.0, ..n0 };
                save_node(txn, db, ek, Some(n0), n1, meta.epsilon)?;
                assert!(txn.get(db, &order_key(n0.x, ek))?.is_none(), "old order_key must be deleted when x changes");
                assert!(txn.get(db, &order_key(n1.x, ek))?.is_some(), "new order_key must be inserted when x changes");
                assert!(txn.get(db, &dirty_key_for_r(meta.epsilon * 2.0, ek))?.is_none());
                assert!(txn.get(db, &dirty_key_for_r(1.0, ek))?.is_some());

                // Clean at exact `|r| == eps` -> dirty at `eps * 1.005` (same 3.1% bucket as `eps`) via `save_node`.
                let ek_eps = keys[1];
                let ne0 = load_node(txn, db, ek_eps)?.unwrap();
                let ne_clean = RankNode { r: meta.epsilon, ..ne0 };
                save_node(txn, db, ek_eps, Some(ne0), ne_clean, meta.epsilon)?;
                assert!(txn.get(db, &dirty_key_for_r(meta.epsilon, ek_eps))?.is_none());
                let r_just_dirty = meta.epsilon * 1.005;
                assert_eq!(inv_dirty_bucket(meta.epsilon), inv_dirty_bucket(r_just_dirty));
                let ne_dirty = RankNode { r: r_just_dirty, ..ne_clean };
                save_node(txn, db, ek_eps, Some(ne_clean), ne_dirty, meta.epsilon)?;
                assert!(
                    txn.get(db, &dirty_key_for_r(r_just_dirty, ek_eps))?.is_some(),
                    "save_node from |r|==eps to same-bucket dirty must insert TAG_DIRTY"
                );

                // Same-bucket jitter (1.0 -> 1.01) keeps the exact same TAG_DIRTY key.
                let n2 = RankNode { r: 1.01, ..n1 };
                save_node(txn, db, ek, Some(n1), n2, meta.epsilon)?;
                assert!(txn.get(db, &dirty_key_for_r(1.0, ek))?.is_some());

                // Extra stale bucket for `ek` + dangling `EntityKey(u64::MAX)` ahead of `ek` are both cleaned.
                let b_max = inv_dirty_bucket(2.0);
                let max_ek_key = dirty_key(b_max, EntityKey(u64::MAX));
                let dup_ek_key = dirty_key(inv_dirty_bucket(0.25), ek);
                txn.put(db, &max_ek_key, &[])?;
                txn.put(db, &dup_ek_key, &[])?;
                // Drain enough pushes to scan past `max_ek_key` -> `ek` (bucket 1.0) -> `dup_ek_key` (bucket 0.25).
                assert!(drain_pushes_in_txn(txn, dbs, db, relations, *weighted, 200)? >= 90);
                assert!(txn.get(db, &max_ek_key)?.is_none(), "u64::MAX rollover stray key must be cleaned");
                assert!(txn.get(db, &dup_ek_key)?.is_none(), "duplicate stale bucket key must be cleaned");
                Ok(())
            })
            .unwrap();

        // 4. Re-dirtying an already-loaded node back into its original bucket across a `seed_from_dirty` refill:
        //    `ra` (1.0) cancels `rb` (-0.99, bucket B) to 0.0 during refill #1; refill #2 visits `(B, rb)` where
        //    `existing == bucket` (must NOT add `(B, rb)` to `stale_dirty`!); refill #3 pushes `rc` (0.99) -> `rb`
        //    back to `0.9801` (same bucket B). At writeback, `(B, rb)` must still exist in TAG_DIRTY!
        let eng_redirty = open_rank_test_sim("/sim-rank-same-bucket-redirty");
        eng_redirty
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("ra".into()),
                    fields: vec![("name".into(), CanonicalValue::String("ra".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("rb".into()),
                    fields: vec![("name".into(), CanonicalValue::String("rb".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("rc".into()),
                    fields: vec![("name".into(), CanonicalValue::String("rc".into()))],
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("ra".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("rb".into()),
                    weight: None,
                    info: None,
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("rc".into()),
                    rel_kind: "refs".into(),
                    target: EntityTarget::ExternalId("rb".into()),
                    weight: None,
                    info: None,
                },
            ])
            .unwrap();
        let r_id = eng_redirty.schema().indexes.iter().find(|i| i.name == "r").unwrap().id;
        eng_redirty
            .run_maintenance_write(|txn, schema, dbs| {
                let def = schema.index_by_id(r_id).unwrap();
                let IndexKind::Rank { relations, weighted } = &def.kind else { unreachable!() };
                let db = txn.open_subdb(&def.subdb_slot().name(), DbFlags::DEFAULT)?;
                let ek_a = EntityKey(u64::from_le_bytes(txn.get(dbs.ext_id, b"ra")?.unwrap().try_into().unwrap()));
                let ek_b = EntityKey(u64::from_le_bytes(txn.get(dbs.ext_id, b"rb")?.unwrap().try_into().unwrap()));
                let ek_c = EntityKey(u64::from_le_bytes(txn.get(dbs.ext_id, b"rc")?.unwrap().try_into().unwrap()));
                assert!(ek_b < ek_c);
                assert_eq!(inv_dirty_bucket(0.995), inv_dirty_bucket(0.995 * 0.995));
                txn.truncate(db)?;
                let meta = RankMeta { damping: 0.995, epsilon: 0.1, node_count: 3 };
                txn.put(db, &[TAG_META], &meta.encode())?;
                save_node(txn, db, ek_a, None, RankNode { x: 0.0, r: 1.0, out_weight: 1.0 }, 0.1)?;
                save_node(txn, db, ek_b, None, RankNode { x: 0.0, r: -0.995, out_weight: 0.0 }, 0.1)?;
                save_node(txn, db, ek_c, None, RankNode { x: 0.0, r: 0.995, out_weight: 1.0 }, 0.1)?;
                // 1 dangling key ahead of `ra` so refill #1 (limit=2) reads only `[dangling, ra]`.
                txn.put(db, &dirty_key_for_r(2.0, EntityKey(999_999)), &[])?;
                assert_eq!(drain_pushes_in_txn(txn, dbs, db, relations, *weighted, 2)?, 2);
                assert!(
                    txn.get(db, &dirty_key_for_r(0.995 * 0.995, ek_b))?.is_some(),
                    "re-dirtied node returning to its original bucket must stay in TAG_DIRTY"
                );
                Ok(())
            })
            .unwrap();
    }
}
