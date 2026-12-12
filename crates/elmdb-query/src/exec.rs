//! Vectorized 256-key batched pull executor (`KeyBatch`), `ExecCtx` hard resource & cancellation
//! budgets, `QueryReadRecorder` seam for Phase 3b live-query invalidation, and `QueryEngine`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrd};
use std::sync::{Arc, OnceLock};

use elmdb_engine::{
    Cardinality, CompiledSchema, DecodedFieldRef, Engine, EntityKey, FieldId, FieldKind, FieldMask, IndexDef, IndexId,
    IndexKind, PackedRow, PackedRowLayout, PackedRowRef, RelKindId, RowHeader, ScalarRef, SystemDbs, TypeId,
    count_type_keys, read_commit_seq, read_maint_seq, read_packed_field, read_packed_row, read_packed_row_projected,
    read_row_header,
    row::{blob_key, decode_row, decode_row_header, decode_row_header_ref, decode_row_projected, decode_single_field},
    scan_adj_in_raw, scan_adj_out_raw, scan_live_type_keys_by_offset, scan_live_type_keys_in_range,
    scan_type_keys_in_range,
};
use elmdb_projections::{
    CollatorCache, order, rank, text, trigram,
    value::{self, GuidedAction, ValueDecodeHint, ValueIndexChunkCursor, ValueKeyClass},
};
use elmdb_storage::locks::sync::RwLock as SyncRwLock;
use elmdb_storage::{Clock, DbFlags, KvBytes, KvCursor, KvRead, KvStore, LockScopeId, SubDbHandle};
use elmdb_vec::{SearchNearOpts, search_like, search_near};
use elmdb_wire::{CanonicalValue, ElmdbError, ErrorCode, Result, compare_numeric, value::compare_int_float};
use levenshtein_automata::{DFA, Distance, LevenshteinAutomatonBuilder, SINK_STATE};
use regex::Regex;
use rustc_hash::{FxHashMap, FxHashSet};

#[cfg(test)]
use crate::cache::PlanShapeKey;
use crate::cache::{OrderPlan, PlanCache, PlanCacheStats, TOP_K_HEAP_THRESHOLD};
use crate::graph::{
    CsrCache, CsrCacheKey, CsrGraph, CsrSourceKey, ExactSum, GraphBuildOpts, GraphReadSink, JaccardCardinalityHint,
    PprResult, SimilarityCandidates, TopoResult, adamic_adar_similar_with_sink, jaccard_similar_with_sink,
    leiden_communities, ppr_cancellable, scc_cancellable, topo_sort_cancellable, weak_components_cancellable,
};
use crate::ir::{
    Cursor, EdgeDir, FilterExpr, FuseMethod, GraphAnalyzeSpec, LogicalNode, LogicalPlan, OrderDir, OrderSpec,
    ScoreSpec, SourceSpec, TerminalSpec, TraverseSpec,
};
#[cfg(test)]
use crate::optimizer::optimize_plan;
use crate::optimizer::{
    CompoundIndexMatch, CompoundMatchOutcome, ExplainPlan, SnapshotMetaCache, extract_regex_trigrams,
    find_best_compound_value_index_with_meta, find_ready_trigram_index_with_meta, find_ready_value_index_with_meta,
    flatten_and, is_index_ready_cached, is_no_after, leapfrog_intersect, match_compound_value_index_def,
    match_compound_value_index_def_outcome, optimize_plan_with_meta, plan_order_slice,
};

/// L1-cache-resident working batch (`256 * 8 B = 2 KiB` keys + `256 * 8 B = 2 KiB` scores).
pub const BATCH_SIZE: usize = 256;

/// Default hard memory ceiling for sorts, hashes, materialized rows, and BFS frontiers (`64 MiB`).
pub const DEFAULT_MAX_HEAP_BYTES: usize = 64 * 1024 * 1024;
/// Default hard traversal visited-node ceiling.
pub const DEFAULT_MAX_TRAVERSAL_VISITED: usize = 1_000_000;

#[derive(Debug, Clone)]
pub struct KeyBatch {
    pub keys: [EntityKey; BATCH_SIZE],
    pub scores: [f64; BATCH_SIZE],
    pub len: u16,
}

impl Default for KeyBatch {
    fn default() -> Self {
        Self { keys: [EntityKey(0); BATCH_SIZE], scores: [0.0; BATCH_SIZE], len: 0 }
    }
}

impl KeyBatch {
    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    pub fn push(&mut self, key: EntityKey, score: f64) -> bool {
        let idx = self.len as usize;
        if idx >= BATCH_SIZE {
            return false;
        }
        self.keys[idx] = key;
        self.scores[idx] = score;
        self.len += 1;
        true
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Execution mode selecting between the full index/plan optimizer (`Optimized`) and a
/// brute-force primary-scan reference path (`ForceUnoptimizedScan`) used by equivalence oracles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecMode {
    #[default]
    Optimized,
    ForceUnoptimizedScan,
}

/// Hard execution resource and cancellation budgets enforced at every 256-key batch boundary.
#[derive(Debug, Clone, Copy)]
pub struct ExecBudgets<'a> {
    pub max_heap_bytes: usize,
    pub max_traversal_visited: usize,
    pub cancel: Option<&'a AtomicBool>,
}

impl Default for ExecBudgets<'_> {
    fn default() -> Self {
        Self {
            max_heap_bytes: DEFAULT_MAX_HEAP_BYTES,
            max_traversal_visited: DEFAULT_MAX_TRAVERSAL_VISITED,
            cancel: None,
        }
    }
}

/// Read-dependency recording seam implemented by `elmdb-invalidation` in Phase 3b!
pub trait QueryReadRecorder {
    /// Returns `true` for no-op recorders so untracked one-shot queries can skip large replay loops.
    fn is_noop(&self) -> bool {
        false
    }
    fn record_point_entity(&mut self, _key: EntityKey, _fields: &FieldMask) {}
    /// Records a point-entity read covering ALL current and future fields (e.g. `Rows { fields: None }`).
    fn record_point_entity_all_fields(&mut self, _key: EntityKey) {}
    fn record_indexed_eq(&mut self, _index_id: IndexId, _value_hash: u64) {}
    fn record_edge_adj(&mut self, _entity: EntityKey, _rel_kinds: &[RelKindId], _dir: EdgeDir) {}
    fn record_type_scan(&mut self, _type_id: TypeId) {}
    fn record_all_entities(&mut self) {}
    fn record_subdb_range(&mut self, _index_id: IndexId, _low: &[u8], _high: &[u8]) {}
    /// Records an exact Top-K boundary watermark for unfiltered live `OrderSlice(Source(Type), Field { locale: None }, after: None, limit: Some(K))`
    /// when execution returned a full `K`-row window whose worst (boundary) element is `(boundary_val, boundary_key)`.
    fn record_topk_watermark(
        &mut self,
        _type_id: TypeId,
        _field_id: FieldId,
        _dir: OrderDir,
        _boundary_val: &CanonicalValue,
        _boundary_key: EntityKey,
    ) {
    }
}

/// No-op read recorder used for untracked one-shot queries.
#[derive(Debug, Default)]
pub struct NoopReadRecorder;
impl QueryReadRecorder for NoopReadRecorder {
    fn is_noop(&self) -> bool {
        true
    }
}

/// Single UTF-16 code-unit highlight span `(element_index, utf16_start, utf16_end)`.
pub type HighlightSpan = (u32, usize, usize);
/// Per-field UTF-16 search highlight spans map.
pub type SearchHighlights = BTreeMap<String, Vec<HighlightSpan>>;

/// Single scored hit returned by `TerminalSpec::Hits` (optionally carrying a projected row and lazy UTF-16 highlights).
#[derive(Debug, Clone, PartialEq)]
pub struct HitOutput {
    pub key: EntityKey,
    pub score: f64,
    pub row: Option<ProjectedRow>,
    pub highlights: Option<SearchHighlights>,
}

/// Typed result produced by executing a `LogicalPlan`.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    Ids(Vec<EntityKey>),
    Rows(Vec<ProjectedRow>),
    Hits(Vec<HitOutput>),
    Count(u64),
    Exists(bool),
    Sum(f64),
    MinMax { min: Option<CanonicalValue>, max: Option<CanonicalValue> },
    GroupCounts(Vec<(CanonicalValue, u64)>),
    Groups(Vec<(CanonicalValue, Vec<EntityKey>)>),
    Degrees(Vec<(EntityKey, u64)>),
    GraphGroups(Vec<Vec<EntityKey>>),
    GraphTopo(TopoResult),
    GraphPpr(PprResult),
}

/// Projected row returned by `TerminalSpec::Rows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedRow {
    pub key: EntityKey,
    pub id: String,
    pub type_id: TypeId,
    pub trashed: bool,
    pub fields: BTreeMap<FieldId, CanonicalValue>,
    pub extra: BTreeMap<String, CanonicalValue>,
}

/// Complete execution output carrying both the typed `QueryResult` and `ExplainPlan`.
#[derive(Debug, Clone)]
pub struct QueryOutput {
    pub result: QueryResult,
    pub explain: ExplainPlan,
    pub next_cursor: Option<Cursor>,
    /// External string IDs captured directly from index postings (`store_ext_id: true`) so
    /// boundary materialization (`Ids` / `Hits` / cursors) avoids secondary primary-row lookups.
    pub resolved_ext_ids: FxHashMap<EntityKey, String>,
}

/// Pull-based batched physical stream operator (L1-resident 256-key batches with `demand` clamping).
struct TypeMergeLeg {
    type_id: TypeId,
    after: Option<EntityKey>,
    pending: Vec<EntityKey>,
    pending_pos: usize,
    done: bool,
}

enum StreamOp {
    Vec(VecStreamOp),
    TypeScan {
        type_id: TypeId,
        include_trashed: bool,
        after: Option<EntityKey>,
        pending: Vec<EntityKey>,
        pending_pos: usize,
        done: bool,
    },
    TypesMerge {
        legs: Vec<TypeMergeLeg>,
        include_trashed: bool,
        last_emitted: Option<EntityKey>,
    },
    OrderIndex {
        cursor: Box<order::OrderIndexChunkCursor>,
        tmp: Vec<(EntityKey, Option<String>)>,
    },
    AllEntities {
        include_trashed: bool,
        after_key: Option<EntityKey>,
        done: bool,
    },
    ValueIndex {
        db: SubDbHandle,
        cursor: Box<ValueIndexChunkCursor>,
        tmp: Vec<(EntityKey, Option<String>)>,
        /// True when the backing `Value` index stores covering `INCLUDE` payloads (`!include.is_empty()`).
        is_covering: bool,
        /// Optional `(field_id, column_index, decode_hint)` for the order field when this stream
        /// directly drives an `OrderSlice`, so `compute_next_cursor` decodes the boundary value
        /// from the index key with zero primary-row reads without risking cross-field mismatch.
        order_col: Option<(FieldId, usize, ValueDecodeHint)>,
    },
    Filter {
        input: Box<StreamOp>,
        expr: FilterExpr,
        include_trashed: bool,
        in_batch: Box<KeyBatch>,
        in_pos: usize,
    },
    Distinct {
        input: Box<StreamOp>,
        seen: FxHashSet<EntityKey>,
        in_batch: Box<KeyBatch>,
        in_pos: usize,
    },
    Limit {
        input: Box<StreamOp>,
        remaining: u64,
    },
}

impl StreamOp {
    fn from_vec(items: Vec<(EntityKey, f64)>) -> Self {
        Self::Vec(VecStreamOp::new(items))
    }

    fn empty() -> Self {
        Self::from_vec(Vec::new())
    }

    fn with_limit(self, limit: Option<u64>) -> Self {
        match limit {
            Some(remaining) => Self::Limit { input: Box::new(self), remaining },
            None => self,
        }
    }

    fn next_batch<R: KvRead>(&mut self, ctx: &mut ExecCtx<'_, R>, demand: u16, out: &mut KeyBatch) -> Result<bool> {
        ctx.check_cancel()?;
        out.clear();
        let cap = (demand as usize).clamp(1, BATCH_SIZE);
        match self {
            Self::Vec(v) => v.next_batch(ctx, demand, out),
            Self::TypeScan { type_id, include_trashed, after, pending, pending_pos, done } => {
                while (out.len as usize) < cap {
                    if *pending_pos < pending.len() {
                        let ek = pending[*pending_pos];
                        *pending_pos += 1;
                        ctx.check_cancel()?;
                        if ctx.force_unoptimized && !*include_trashed {
                            let Some((_, is_trashed)) = ctx.read_header_meta(ek)? else {
                                continue;
                            };
                            if is_trashed {
                                continue;
                            }
                        }
                        out.push(ek, 0.0);
                        continue;
                    }
                    if *done {
                        break;
                    }
                    ctx.check_cancel()?;
                    let keys = if *include_trashed || ctx.force_unoptimized {
                        scan_type_keys_in_range(ctx.txn, &ctx.dbs, *type_id, *after, None, cap)?
                    } else {
                        scan_live_type_keys_in_range(ctx.txn, &ctx.dbs, *type_id, *after, None, cap)?
                    };
                    if keys.is_empty() {
                        *done = true;
                        break;
                    }
                    // mutant-skip: replace < with > in StreamOp::next_batch
                    // Short-circuit optimization: without it, the next call sees an empty scan and sets `*done = true` identically.
                    if keys.len() < cap {
                        *done = true;
                    }
                    *after = keys.last().copied();
                    *pending = keys;
                    *pending_pos = 0;
                }
                if out.is_empty() {
                    Ok(false)
                } else {
                    ctx.explain.batches_pulled += 1;
                    Ok(true)
                }
            }
            Self::TypesMerge { legs, include_trashed, last_emitted } => {
                while (out.len as usize) < cap {
                    let mut best: Option<(usize, EntityKey)> = None;
                    for (idx, leg) in legs.iter_mut().enumerate() {
                        loop {
                            while leg.pending_pos < leg.pending.len() {
                                let ek = leg.pending[leg.pending_pos];
                                if ctx.force_unoptimized && !*include_trashed {
                                    ctx.check_cancel()?;
                                    if !matches!(ctx.read_header_meta(ek)?, Some((_, false))) {
                                        leg.pending_pos += 1;
                                        continue;
                                    }
                                }
                                break;
                            }
                            if leg.pending_pos < leg.pending.len() || leg.done {
                                break;
                            }
                            ctx.check_cancel()?;
                            let keys = if *include_trashed || ctx.force_unoptimized {
                                scan_type_keys_in_range(ctx.txn, &ctx.dbs, leg.type_id, leg.after, None, cap)?
                            } else {
                                scan_live_type_keys_in_range(ctx.txn, &ctx.dbs, leg.type_id, leg.after, None, cap)?
                            };
                            if keys.is_empty() {
                                leg.done = true;
                                break;
                            }
                            // mutant-skip: replace < with > in StreamOp::next_batch
                            // Short-circuit optimization: without it, the next call sees an empty scan and sets `leg.done = true` identically.
                            if keys.len() < cap {
                                leg.done = true;
                            }
                            leg.after = keys.last().copied();
                            leg.pending = keys;
                            leg.pending_pos = 0;
                        }
                        if leg.pending_pos < leg.pending.len() {
                            let ek = leg.pending[leg.pending_pos];
                            // mutant-skip: replace < with <= in StreamOp::next_batch
                            // Equivalent: `type_ids` are deduplicated so distinct types never share an `EntityKey`.
                            if best.is_none_or(|(_, b)| ek < b) {
                                best = Some((idx, ek));
                            }
                        }
                    }
                    let Some((best_idx, ek)) = best else {
                        break;
                    };
                    legs[best_idx].pending_pos += 1;
                    if *last_emitted != Some(ek) {
                        *last_emitted = Some(ek);
                        out.push(ek, 0.0);
                    }
                }
                if out.is_empty() {
                    Ok(false)
                } else {
                    ctx.explain.batches_pulled += 1;
                    Ok(true)
                }
            }
            Self::OrderIndex { cursor, tmp } => {
                tmp.clear();
                let n = cursor.next_chunk(ctx.txn, &ctx.dbs, cap, tmp)?;
                if n == 0 {
                    return Ok(false);
                }
                for (ek, ext_id) in tmp.drain(..) {
                    ctx.record_resolved_ext_id(ek, ext_id);
                    out.push(ek, 0.0);
                }
                ctx.explain.batches_pulled += 1;
                Ok(true)
            }
            Self::AllEntities { include_trashed, after_key, done } => {
                if *done {
                    return Ok(false);
                }
                let mut cur = ctx.txn.cursor(ctx.dbs.entities)?;
                let mut step = match after_key {
                    None => cur.first()?,
                    Some(prev) => {
                        let start = prev.0.checked_add(1);
                        match start {
                            Some(next_id) => cur.seek_ge(&EntityKey(next_id).to_ne_bytes())?,
                            None => None,
                        }
                    }
                };
                while let Some((k, v)) = step {
                    ctx.check_cancel()?;
                    if k.len() == 8 {
                        let ek = EntityKey::from_ne_bytes(k.as_ref().try_into().expect("8"));
                        *after_key = Some(ek);
                        let visible = if *include_trashed {
                            true
                        } else {
                            let (hdr, _) = decode_row_header_ref(&v)?;
                            !hdr.is_trashed()
                        };
                        if visible {
                            out.push(ek, 0.0);
                            if (out.len as usize) >= cap {
                                ctx.explain.batches_pulled += 1;
                                return Ok(true);
                            }
                        }
                    }
                    step = cur.next()?;
                }
                *done = true;
                if out.is_empty() {
                    Ok(false)
                } else {
                    ctx.explain.batches_pulled += 1;
                    Ok(true)
                }
            }
            Self::ValueIndex { db, cursor, tmp, is_covering, order_col } => {
                tmp.clear();
                let n = if ctx.collect_ext_ids {
                    cursor.next_keys_with_ext_ids(ctx.txn, *db, cap, *is_covering, tmp)?
                } else {
                    let mut ks = Vec::with_capacity(cap.min(BATCH_SIZE));
                    let n = cursor.next_keys(ctx.txn, *db, cap, &mut ks)?;
                    for ek in ks {
                        tmp.push((ek, None));
                    }
                    n
                };
                if n == 0 {
                    return Ok(false);
                }
                for (ek, ext_id) in tmp.drain(..) {
                    ctx.record_resolved_ext_id(ek, ext_id);
                    out.push(ek, 0.0);
                }
                if let Some((field_id, col_idx, hint)) = *order_col
                    && let Some((last_ek, payload)) = cursor.last_entry()
                    && let Some(val) = value::decode_compound_column(payload, col_idx, hint)?
                {
                    ctx.last_cursor_field_value = Some((last_ek, field_id, val));
                }
                ctx.explain.batches_pulled += 1;
                Ok(true)
            }
            Self::Filter { input, expr, include_trashed, in_batch, in_pos } => {
                // Scale initial upstream pull to downstream demand (`cap`) and double up to
                // `BATCH_SIZE` only when refills are needed — avoids pulling 256 index keys to
                // answer `LIMIT 10` on high-selectivity filters (`openLowestTen`).
                let mut pull = cap.clamp(16, BATCH_SIZE) as u16;
                while (out.len as usize) < cap {
                    if *in_pos >= in_batch.len as usize {
                        if !input.next_batch(ctx, pull, in_batch)? {
                            break;
                        }
                        *in_pos = 0;
                        pull = pull.saturating_mul(2).min(BATCH_SIZE as u16);
                    }
                    let ek = in_batch.keys[*in_pos];
                    let sc = in_batch.scores[*in_pos];
                    *in_pos += 1;
                    ctx.check_cancel()?;
                    if eval_predicate(ctx, ek, expr, *include_trashed)? {
                        out.push(ek, sc);
                    }
                }
                if out.is_empty() {
                    Ok(false)
                } else {
                    ctx.explain.batches_pulled += 1;
                    Ok(true)
                }
            }
            Self::Distinct { input, seen, in_batch, in_pos } => {
                while (out.len as usize) < cap {
                    if *in_pos >= in_batch.len as usize {
                        if !input.next_batch(ctx, BATCH_SIZE as u16, in_batch)? {
                            break;
                        }
                        *in_pos = 0;
                    }
                    let ek = in_batch.keys[*in_pos];
                    let sc = in_batch.scores[*in_pos];
                    *in_pos += 1;
                    if seen.insert(ek) {
                        ctx.charge_heap(24)?;
                        out.push(ek, sc);
                    }
                }
                if out.is_empty() {
                    Ok(false)
                } else {
                    ctx.explain.batches_pulled += 1;
                    Ok(true)
                }
            }
            Self::Limit { input, remaining } => {
                if *remaining == 0 {
                    return Ok(false);
                }
                let eff_demand = (cap as u64).min(*remaining) as u16;
                if !input.next_batch(ctx, eff_demand, out)? {
                    return Ok(false);
                }
                *remaining = remaining.saturating_sub(out.len as u64);
                Ok(true)
            }
        }
    }
}

struct VecStreamOp {
    items: Vec<(EntityKey, f64)>,
    pos: usize,
}

impl VecStreamOp {
    fn new(items: Vec<(EntityKey, f64)>) -> Self {
        Self { items, pos: 0 }
    }

    fn next_batch<R: KvRead>(&mut self, ctx: &mut ExecCtx<'_, R>, demand: u16, out: &mut KeyBatch) -> Result<bool> {
        ctx.check_cancel()?;
        out.clear();
        let cap = (demand as usize).clamp(1, BATCH_SIZE);
        while self.pos < self.items.len() && (out.len as usize) < cap {
            let (k, s) = self.items[self.pos];
            self.pos += 1;
            out.push(k, s);
        }
        if out.is_empty() {
            Ok(false)
        } else {
            ctx.explain.batches_pulled += 1;
            Ok(true)
        }
    }
}

/// Execution context carrying MVCC RO or active RW snapshot, pinned schema, budgets, read recorder, and `EXPLAIN`.
struct ExecCtx<'a, R: KvRead> {
    scope: Option<LockScopeId>,
    txn: &'a R,
    schema: &'a CompiledSchema,
    dbs: SystemDbs,
    collators: &'a CollatorCache,
    csr_cache: Option<&'a CsrCache>,
    meta_cache: Option<&'a SnapshotMetaCache>,
    cached_strategy: Option<&'a crate::cache::CachedStrategy>,
    order_plan_consumed: bool,
    budgets: ExecBudgets<'a>,
    recorder: &'a mut dyn QueryReadRecorder,
    explain: ExplainPlan,
    heap_used: usize,
    row_cache: FxHashMap<EntityKey, PackedRow>,
    raw_row_cache: FxHashMap<EntityKey, Vec<u8>>,
    visibility_cache: FxHashMap<EntityKey, Option<bool>>,
    resolved_ext_ids: FxHashMap<EntityKey, String>,
    resolved_ext_ids_bytes: usize,
    collect_ext_ids: bool,
    cache_raw_rows: bool,
    regex_cache: FxHashMap<String, Regex>,
    force_unoptimized: bool,
    last_emitted_pair: Option<(EntityKey, f64)>,
    last_cursor_field_value: Option<(EntityKey, FieldId, CanonicalValue)>,
}

impl<'a, R: KvRead> ExecCtx<'a, R> {
    #[inline]
    fn check_cancel(&self) -> Result<()> {
        if let Some(flag) = self.budgets.cancel
            && flag.load(AtomicOrd::Relaxed)
        {
            return Err(ElmdbError::new(ErrorCode::Cancelled, "query cancelled"));
        }
        Ok(())
    }

    #[inline]
    fn charge_heap(&mut self, bytes: usize) -> Result<()> {
        self.heap_used = self.heap_used.saturating_add(bytes);
        if self.heap_used > self.budgets.max_heap_bytes {
            return Err(ElmdbError::new(
                ErrorCode::ResourceLimit,
                format!("query exceeded heap budget ({} B)", self.budgets.max_heap_bytes),
            ));
        }
        Ok(())
    }

    #[inline]
    fn remaining_heap(&self) -> usize {
        self.budgets.max_heap_bytes.saturating_sub(self.heap_used)
    }

    #[inline]
    fn is_index_ready(&self, index_id: IndexId) -> Result<bool> {
        is_index_ready_cached(self.txn, &self.dbs, self.meta_cache, index_id)
    }

    fn open_index_ro(&self, index_id: IndexId) -> Result<Option<SubDbHandle>> {
        if let Some(meta) = self.meta_cache {
            return meta.open_index_ro(self.txn, self.schema, index_id);
        }
        let def = self
            .schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        let handle = self.txn.open_subdb_existing(&def.tree_name(), DbFlags::DEFAULT)?;
        Ok(handle)
    }

    #[inline]
    fn find_ready_value_index(&self, type_id: TypeId, field: FieldId) -> Result<Option<&'a IndexDef>> {
        find_ready_value_index_with_meta(self.txn, &self.dbs, self.meta_cache, self.schema, type_id, field)
    }

    #[inline]
    fn find_best_compound_value_index(
        &self,
        type_id: TypeId,
        conjuncts: &[FilterExpr],
        order_field: Option<FieldId>,
    ) -> Result<Option<CompoundIndexMatch>> {
        find_best_compound_value_index_with_meta(
            self.txn,
            &self.dbs,
            self.meta_cache,
            self.schema,
            type_id,
            conjuncts,
            order_field,
        )
    }

    /// Resolves a ready `Value` index on `(type_id, field)`, consulting the snapshot-validated
    /// `cached_strategy` first.
    fn find_ready_value_index_cached(&self, type_id: TypeId, field: FieldId) -> Result<Option<&'a IndexDef>> {
        if let Some(strat) = self.cached_strategy {
            for idx_id in [strat.chosen_index, strat.order_index_id()].into_iter().flatten() {
                if let Some(def) = self.schema.index_by_id(idx_id)
                    && def.type_id == type_id
                    && matches!(&def.kind, IndexKind::Value { fields, .. } if fields.first() == Some(&field))
                {
                    return Ok(Some(def));
                }
            }
        }
        self.find_ready_value_index(type_id, field)
    }

    /// Resolves a ready `Trigram` index on `(type_id, field)`, consulting `cached_strategy` first.
    fn find_ready_trigram_index_cached(&self, type_id: TypeId, field: FieldId) -> Result<Option<&'a IndexDef>> {
        if let Some(idx_id) = self.cached_strategy.and_then(|s| s.use_trigram_index)
            && let Some(def) = self.schema.index_by_id(idx_id)
            && def.type_id == type_id
            && matches!(&def.kind, IndexKind::Trigram { fields } if fields.contains(&field))
        {
            return Ok(Some(def));
        }
        find_ready_trigram_index_with_meta(self.txn, &self.dbs, self.meta_cache, self.schema, type_id, field)
    }

    /// Records an `ext_id` read directly from an index posting (`store_ext_id: true`) under its
    /// own modest opportunistic memory cap (never starving operator `heap_used` / `max_heap_bytes`).
    fn record_resolved_ext_id(&mut self, key: EntityKey, ext_id: Option<String>) {
        const MAX_RESOLVED_EXT_IDS_ENTRIES: usize = 16_384;
        const MAX_RESOLVED_EXT_IDS_BYTES: usize = 256 * 1024;
        if !self.collect_ext_ids {
            return;
        }
        let Some(s) = ext_id else {
            return;
        };
        if self.resolved_ext_ids.contains_key(&key) {
            return;
        }
        let approx = s.len().saturating_add(48);
        let cap_bytes = MAX_RESOLVED_EXT_IDS_BYTES.min(self.budgets.max_heap_bytes / 4);
        if self.resolved_ext_ids.len() < MAX_RESOLVED_EXT_IDS_ENTRIES
            && self.resolved_ext_ids_bytes.saturating_add(approx) <= cap_bytes
        {
            self.resolved_ext_ids_bytes = self.resolved_ext_ids_bytes.saturating_add(approx);
            self.resolved_ext_ids.insert(key, s);
        }
    }

    /// Stores raw entity row bytes in the bounded per-query `raw_row_cache` so downstream
    /// operators (`Filter`, `OrderSlice`, `Rows`, `compute_next_cursor`) never fetch the same
    /// `EntityKey` from storage twice. Moves `Cow::Owned` buffers with zero extra copies.
    fn cache_raw_row(&mut self, key: EntityKey, raw: KvBytes<'_>) {
        if !self.cache_raw_rows || self.raw_row_cache.contains_key(&key) {
            return;
        }
        let approx = raw.len().saturating_add(48);
        if self.raw_row_cache.len() < 4096
            && raw.len() <= 16_384
            && self.heap_used.saturating_add(approx) <= self.budgets.max_heap_bytes / 2
        {
            self.heap_used = self.heap_used.saturating_add(approx);
            self.raw_row_cache.insert(key, raw.into_owned());
        }
    }

    /// Pops raw entity bytes from `raw_row_cache`, releasing its accounted `heap_used`.
    fn take_raw_row(&mut self, key: EntityKey) -> Option<Vec<u8>> {
        let raw = self.raw_row_cache.remove(&key)?;
        let approx = raw.len().saturating_add(48);
        self.heap_used = self.heap_used.saturating_sub(approx);
        Some(raw)
    }

    /// Reads ONLY the `RowHeader` without populating `raw_row_cache` (used by `try_covering_rows`
    /// so dead unprojected row bytes never consume `max_heap_bytes`).
    fn read_header_uncached(&self, key: EntityKey) -> Result<Option<RowHeader>> {
        if let Some(cached) = self.row_cache.get(&key) {
            return Ok(Some(cached.header.clone()));
        }
        if let Some(raw) = self.raw_row_cache.get(&key) {
            return Ok(Some(decode_row_header(raw)?.0));
        }
        read_row_header(self.txn, &self.dbs, key)
    }

    fn decode_row_from_raw(&self, key: EntityKey, raw: &[u8], fields: Option<&FieldMask>) -> Result<PackedRow> {
        let blob_reader =
            |fid: FieldId| Ok(self.txn.get(self.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned));
        match fields {
            Some(fm) => decode_row_projected(raw, |fid| fm.contains(fid), blob_reader),
            None => decode_row(raw, blob_reader),
        }
    }

    /// Reads ONLY `(type_id, is_trashed)` from `row_cache`, `raw_row_cache`, or primary storage
    /// without allocating `ext_id: String` or decompressing fields.
    fn read_header_meta(&mut self, key: EntityKey) -> Result<Option<(TypeId, bool)>> {
        if let Some(cached) = self.row_cache.get(&key) {
            return Ok(Some((cached.header.type_id, cached.header.is_trashed())));
        }
        if let Some(raw) = self.raw_row_cache.get(&key) {
            let (hdr, _) = decode_row_header_ref(raw)?;
            return Ok(Some((hdr.type_id, hdr.is_trashed())));
        }
        let Some(raw) = self.txn.get(self.dbs.entities, &key.to_ne_bytes())? else {
            return Ok(None);
        };
        let (type_id, trashed) = {
            let (hdr, _) = decode_row_header_ref(&raw)?;
            (hdr.type_id, hdr.is_trashed())
        };
        if !trashed {
            self.cache_raw_row(key, raw);
        }
        Ok(Some((type_id, trashed)))
    }

    /// Reads a single declared `FieldId` zero-copy from `row_cache`, `raw_row_cache`, or `PackedRowRef`,
    /// invoking `eval` with a borrowed `ValueView` (zero heap allocation for uncompressed inline scalars).
    fn with_field_view<T>(
        &mut self,
        key: EntityKey,
        field: FieldId,
        eval: impl FnOnce(Option<ValueView<'_>>) -> Result<T>,
    ) -> Result<Option<T>> {
        if let Some(cached) = self.row_cache.get(&key) {
            return Ok(Some(eval(cached.fields.get(&field).map(ValueView::Canon))?));
        }
        if let Some(raw) = self.raw_row_cache.get(&key) {
            let row_ref = PackedRowRef::parse(raw)?;
            self.explain.rows_scanned += 1;
            let val_opt =
                row_ref.get_field_ref(field, |fid| Ok(self.txn.get(self.dbs.blobs, &blob_key(key, fid))?))?;
            let view = val_opt.as_ref().map(|d| match d {
                DecodedFieldRef::Borrowed(vr) => ValueView::Ref(*vr),
                DecodedFieldRef::Owned(cv) => ValueView::Canon(cv),
            });
            return Ok(Some(eval(view)?));
        }
        let Some(raw) = self.txn.get(self.dbs.entities, &key.to_ne_bytes())? else {
            return Ok(None);
        };
        let out = {
            let row_ref = PackedRowRef::parse(&raw)?;
            self.explain.rows_scanned += 1;
            let val_opt =
                row_ref.get_field_ref(field, |fid| Ok(self.txn.get(self.dbs.blobs, &blob_key(key, fid))?))?;
            let view = val_opt.as_ref().map(|d| match d {
                DecodedFieldRef::Borrowed(vr) => ValueView::Ref(*vr),
                DecodedFieldRef::Owned(cv) => ValueView::Canon(cv),
            });
            eval(view)?
        };
        self.cache_raw_row(key, raw);
        Ok(Some(out))
    }

    /// Reads ONLY a single declared `FieldId` via O(log F) `FieldDir` binary search without
    /// decoding sibling fields, `ExtraFields`, or unrelated blobs!
    fn read_field(&mut self, key: EntityKey, field: FieldId) -> Result<Option<Option<CanonicalValue>>> {
        if let Some(cached) = self.row_cache.get(&key) {
            return Ok(Some(cached.fields.get(&field).cloned()));
        }
        if let Some(raw) = self.raw_row_cache.get(&key) {
            let val = decode_single_field(raw, field, |fid| {
                Ok(self.txn.get(self.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
            })?;
            self.explain.rows_scanned += 1;
            return Ok(Some(val));
        }
        if self.cache_raw_rows {
            let Some(raw) = self.txn.get(self.dbs.entities, &key.to_ne_bytes())? else {
                return Ok(None);
            };
            let val = decode_single_field(&raw, field, |fid| {
                Ok(self.txn.get(self.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
            })?;
            self.explain.rows_scanned += 1;
            self.cache_raw_row(key, raw);
            return Ok(Some(val));
        }
        let val = read_packed_field(self.txn, &self.dbs, key, field)?;
        if val.is_some() {
            self.explain.rows_scanned += 1;
        }
        Ok(val)
    }
}

fn plan_benefits_from_raw_cache(root: &LogicalNode) -> bool {
    matches!(
        root,
        LogicalNode::Terminal {
            terminal: TerminalSpec::Rows { .. }
                | TerminalSpec::Hits { fields: Some(_), .. }
                | TerminalSpec::Hits { highlights: true, .. },
            ..
        }
    )
}

fn plan_benefits_from_ext_ids(root: &LogicalNode) -> bool {
    matches!(
        root,
        LogicalNode::Terminal {
            terminal: TerminalSpec::Ids
                | TerminalSpec::Hits { .. }
                | TerminalSpec::GroupBy { counts_only: false, .. }
                | TerminalSpec::Degrees { .. },
            ..
        }
    )
}

fn estimate_value_bytes(v: &CanonicalValue) -> usize {
    match v {
        CanonicalValue::Null | CanonicalValue::Bool(_) | CanonicalValue::Int(_) | CanonicalValue::Float(_) => 16,
        CanonicalValue::Timestamp { .. } | CanonicalValue::EntityRef(_) => 24,
        CanonicalValue::String(s) | CanonicalValue::DanglingRef(s) => 24 + s.len(),
        CanonicalValue::Bytes(b) => 24 + b.len(),
        CanonicalValue::Array(xs) => 24 + xs.iter().map(estimate_value_bytes).sum::<usize>(),
        CanonicalValue::Object(map) => {
            24 + map.iter().map(|(k, val)| 24 + k.len() + estimate_value_bytes(val)).sum::<usize>()
        }
    }
}

fn estimate_projected_row_bytes(
    ext_id: &str,
    fields: &BTreeMap<FieldId, CanonicalValue>,
    extra: &BTreeMap<String, CanonicalValue>,
) -> usize {
    64 + ext_id.len()
        + fields.values().map(|v| 16 + estimate_value_bytes(v)).sum::<usize>()
        + extra.iter().map(|(k, v)| 24 + k.len() + estimate_value_bytes(v)).sum::<usize>()
}

fn precompile_plan_regexes(node: &LogicalNode, cache: &mut FxHashMap<String, Regex>) -> Result<()> {
    match node {
        LogicalNode::Filter { input, expr } => {
            precompile_filter_regexes(expr, cache)?;
            precompile_plan_regexes(input, cache)
        }
        LogicalNode::Score { input, .. }
        | LogicalNode::Traverse { input, .. }
        | LogicalNode::GraphAnalyze { input, .. }
        | LogicalNode::Distinct { input }
        | LogicalNode::OrderSlice { input, .. }
        | LogicalNode::Terminal { input, .. } => precompile_plan_regexes(input, cache),
        LogicalNode::Source(_) => Ok(()),
    }
}

fn precompile_filter_regexes(expr: &FilterExpr, cache: &mut FxHashMap<String, Regex>) -> Result<()> {
    match expr {
        FilterExpr::Regex(_, pattern) => {
            if !cache.contains_key(pattern) {
                let re = Regex::new(pattern).map_err(|e| {
                    ElmdbError::new(ErrorCode::InvalidArgument, format!("invalid regex '{pattern}': {e}"))
                })?;
                cache.insert(pattern.clone(), re);
            }
            Ok(())
        }
        FilterExpr::And(parts) | FilterExpr::Or(parts) => {
            for p in parts {
                precompile_filter_regexes(p, cache)?;
            }
            Ok(())
        }
        FilterExpr::Not(inner) => precompile_filter_regexes(inner, cache),
        _ => Ok(()),
    }
}

/// Top-level query engine holding the shape-normalized internal LRU plan cache, collator cache,
/// snapshot metadata cache, and epoch-keyed immutable `CsrGraph` cache.
#[derive(Default)]
pub struct QueryEngine {
    plan_cache: PlanCache,
    collators: CollatorCache,
    csr_cache: CsrCache,
    meta_cache: SyncRwLock<Option<Arc<SnapshotMetaCache>>>,
}

impl QueryEngine {
    pub fn new(plan_cache_capacity: usize) -> Self {
        Self {
            plan_cache: PlanCache::new(plan_cache_capacity),
            collators: CollatorCache::default(),
            csr_cache: CsrCache::default(),
            meta_cache: SyncRwLock::new(None),
        }
    }

    pub fn cache_stats(&self) -> PlanCacheStats {
        self.plan_cache.stats()
    }

    pub fn clear_cache(&self) {
        self.plan_cache.clear();
        self.csr_cache.clear();
        *self.meta_cache.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn snapshot_meta_for<R: KvRead>(
        &self,
        scope: Option<LockScopeId>,
        txn: &R,
        dbs: &SystemDbs,
        schema: &CompiledSchema,
    ) -> Result<Option<Arc<SnapshotMetaCache>>> {
        let Some(scope) = scope else {
            return Ok(None);
        };
        if !txn.is_read_only() {
            return Ok(None);
        }
        let txnid = txn.txnid();
        if txnid == 0 {
            return Ok(None);
        }
        {
            let guard = self.meta_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.as_ref()
                && cached.matches(scope, txnid, schema.epoch)
            {
                return Ok(Some(Arc::clone(cached)));
            }
        }
        let maint_seq = read_maint_seq(txn, dbs)?;
        let fresh = Arc::new(SnapshotMetaCache::new(scope, txnid, schema.epoch, maint_seq));
        *self.meta_cache.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&fresh));
        Ok(Some(fresh))
    }

    /// Executes `plan` on a fresh MVCC snapshot pinned to its matching `CompiledSchema`.
    pub fn execute<S: KvStore, C: Clock>(
        &self,
        engine: &Engine<S, C>,
        plan: &LogicalPlan,
        budgets: ExecBudgets<'_>,
    ) -> Result<QueryOutput> {
        let mut noop = NoopReadRecorder;
        self.execute_tracked(engine, plan, budgets, &mut noop)
    }

    /// Executes `plan` on a fresh MVCC snapshot under an explicit [`ExecMode`].
    pub fn execute_with_mode<S: KvStore, C: Clock>(
        &self,
        engine: &Engine<S, C>,
        plan: &LogicalPlan,
        budgets: ExecBudgets<'_>,
        mode: ExecMode,
    ) -> Result<QueryOutput> {
        let mut noop = NoopReadRecorder;
        engine.with_read_pinned(|txn, schema| {
            self.execute_in_txn_with_mode(engine, txn, schema, plan, budgets, &mut noop, mode)
        })
    }

    /// Executes `plan` while recording fine-grained read dependencies into `recorder` (Phase 3b seam!).
    pub fn execute_tracked<S: KvStore, C: Clock>(
        &self,
        engine: &Engine<S, C>,
        plan: &LogicalPlan,
        budgets: ExecBudgets<'_>,
        recorder: &mut dyn QueryReadRecorder,
    ) -> Result<QueryOutput> {
        engine.with_read_pinned(|txn, schema| self.execute_in_txn(engine, txn, schema, plan, budgets, recorder))
    }

    /// Executes `plan` inside an already-open MVCC `RoTxn` or active write txn (RYOW).
    pub fn execute_in_txn<S: KvStore, C: Clock, R: KvRead>(
        &self,
        engine: &Engine<S, C>,
        txn: &R,
        schema: &CompiledSchema,
        plan: &LogicalPlan,
        budgets: ExecBudgets<'_>,
        recorder: &mut dyn QueryReadRecorder,
    ) -> Result<QueryOutput> {
        self.execute_in_txn_with_mode(engine, txn, schema, plan, budgets, recorder, ExecMode::Optimized)
    }

    /// Executes `plan` inside an already-open MVCC `RoTxn` or active write txn under an explicit [`ExecMode`].
    #[allow(clippy::too_many_arguments)]
    pub fn execute_in_txn_with_mode<S: KvStore, C: Clock, R: KvRead>(
        &self,
        engine: &Engine<S, C>,
        txn: &R,
        schema: &CompiledSchema,
        plan: &LogicalPlan,
        budgets: ExecBudgets<'_>,
        recorder: &mut dyn QueryReadRecorder,
        mode: ExecMode,
    ) -> Result<QueryOutput> {
        self.execute_with_dbs_scoped(
            Some(engine.store_lock_scope_id()),
            txn,
            engine.dbs(),
            schema,
            plan,
            budgets,
            recorder,
            mode,
        )
    }

    /// Executes `plan` directly against any [`KvRead`] transaction and [`SystemDbs`] handle set
    /// (e.g., `HardwoodSnapTxn` or `HardwoodWriteTxn`) without requiring an LMDB `Engine`.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_dbs<R: KvRead>(
        &self,
        txn: &R,
        dbs: SystemDbs,
        schema: &CompiledSchema,
        plan: &LogicalPlan,
        budgets: ExecBudgets<'_>,
        recorder: &mut dyn QueryReadRecorder,
        mode: ExecMode,
    ) -> Result<QueryOutput> {
        self.execute_with_dbs_scoped(None, txn, dbs, schema, plan, budgets, recorder, mode)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_dbs_scoped<R: KvRead>(
        &self,
        scope: Option<LockScopeId>,
        txn: &R,
        dbs: SystemDbs,
        schema: &CompiledSchema,
        plan: &LogicalPlan,
        budgets: ExecBudgets<'_>,
        recorder: &mut dyn QueryReadRecorder,
        mode: ExecMode,
    ) -> Result<QueryOutput> {
        let meta_arc = self.snapshot_meta_for(scope, txn, &dbs, schema)?;
        let meta_ref = meta_arc.as_deref();
        let force_unoptimized = mode == ExecMode::ForceUnoptimizedScan;
        let (strategy_opt, explain) = if force_unoptimized {
            (None, ExplainPlan { access_path: "ForceUnoptimizedScan".into(), ..Default::default() })
        } else {
            let plan_cache = scope.map(|_| &self.plan_cache);
            let (strategy, cache_hit) =
                optimize_plan_with_meta(scope, txn, &dbs, meta_ref, schema, &self.collators, plan, plan_cache)?;
            let mut explain = ExplainPlan {
                access_path: strategy.access_label.clone(),
                count_pushdown: strategy.use_count_pushdown,
                plan_cache_hit: cache_hit,
                ..Default::default()
            };
            if let Some(id) = strategy.chosen_index
                && let Some(def) = schema.index_by_id(id)
            {
                explain.chosen_indexes.push(def.name.clone());
            }
            if let Some(id) = strategy.use_trigram_index
                && let Some(def) = schema.index_by_id(id)
            {
                explain.chosen_indexes.push(def.name.clone());
            }
            // Note: `explain.order_pushdown` is populated from the bound runtime `BoundOrderPlan`
            // (or `try_covering_rows`) so aux-spillover / stamp fallbacks never leave a stale index name.
            (Some(strategy), explain)
        };

        let mut regex_cache = FxHashMap::default();
        precompile_plan_regexes(&plan.root, &mut regex_cache)?;

        let mut ctx = ExecCtx {
            scope,
            txn,
            schema,
            dbs,
            collators: &self.collators,
            csr_cache: scope.map(|_| &self.csr_cache),
            meta_cache: meta_ref,
            cached_strategy: strategy_opt.as_deref(),
            order_plan_consumed: false,
            budgets,
            recorder,
            explain,
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
            collect_ext_ids: plan_benefits_from_ext_ids(&plan.root),
            cache_raw_rows: plan_benefits_from_raw_cache(&plan.root),
            regex_cache,
            force_unoptimized,
            last_emitted_pair: None,
            last_cursor_field_value: None,
        };
        ctx.check_cancel()?;

        // Fast path: O(1) exact Count pushdown without reading a single row!
        // Defense in depth: verify `Source(Type { include_trashed: false })`, exact index `(type_id, [field])`
        // binding, AND `ValueKeyClass::Indexed`.
        if let Some(strategy) = &strategy_opt
            && strategy.use_count_pushdown
            && let LogicalNode::Terminal { input, terminal: TerminalSpec::Count } = &plan.root
            && let LogicalNode::Filter { input: src, expr: FilterExpr::Eq(field, val) } = input.as_ref()
            && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref()
            && matches!(value::encode_compound_values(&[val]), ValueKeyClass::Indexed(_))
            && let Some(idx_id) = strategy.chosen_index
            && let Some(def) = schema.index_by_id(idx_id)
            && def.type_id == *type_id
            && matches!(&def.kind, IndexKind::Value { fields, .. } if fields.as_slice() == [*field])
            && let Some(db) = ctx.open_index_ro(idx_id)?
        {
            let h = hash_canonical_value(val);
            ctx.recorder.record_indexed_eq(idx_id, h);
            let cnt = value::count_eq(ctx.txn, db, &[val])?;
            ctx.explain.rows_returned = 1;
            return Ok(QueryOutput {
                result: QueryResult::Count(cnt),
                explain: ctx.explain,
                next_cursor: None,
                resolved_ext_ids: FxHashMap::default(),
            });
        }

        // Fast path: O(log N) exact Type count via `TAG_TYPE_LIVE` / `TAG_TYPE_TRASHED` `count_in`
        // (0 entity_gets, 0 scans, 1 count_in for live or 2 count_in for include_trashed).
        // Gated on `!ctx.force_unoptimized` so differential oracles (`ForceUnoptimizedScan`) always
        // exercise the independent streaming scan path.
        if !ctx.force_unoptimized
            && let LogicalNode::Terminal { input, terminal: TerminalSpec::Count } = &plan.root
        {
            match input.as_ref() {
                LogicalNode::Source(SourceSpec::Type { type_id, include_trashed }) => {
                    if let Some(cnt) = count_type_keys(ctx.txn, &ctx.dbs, *type_id, *include_trashed)? {
                        ctx.recorder.record_type_scan(*type_id);
                        ctx.explain.count_pushdown = true;
                        ctx.explain.rows_returned = 1;
                        return Ok(QueryOutput {
                            result: QueryResult::Count(cnt),
                            explain: ctx.explain,
                            next_cursor: None,
                            resolved_ext_ids: FxHashMap::default(),
                        });
                    }
                }
                LogicalNode::Source(SourceSpec::Types { type_ids, include_trashed }) => {
                    let mut uniq_types: Vec<TypeId> = type_ids.clone();
                    uniq_types.sort_unstable();
                    uniq_types.dedup();
                    if !uniq_types.is_empty() {
                        let mut total = 0u64;
                        let mut all_counted = true;
                        for &tid in &uniq_types {
                            ctx.check_cancel()?;
                            match count_type_keys(ctx.txn, &ctx.dbs, tid, *include_trashed)? {
                                Some(c) => total = total.saturating_add(c),
                                None => {
                                    all_counted = false;
                                    break;
                                }
                            }
                        }
                        if all_counted {
                            for &tid in &uniq_types {
                                ctx.recorder.record_type_scan(tid);
                            }
                            ctx.explain.count_pushdown = true;
                            ctx.explain.rows_returned = 1;
                            return Ok(QueryOutput {
                                result: QueryResult::Count(total),
                                explain: ctx.explain,
                                next_cursor: None,
                                resolved_ext_ids: FxHashMap::default(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        let result = eval_root(&mut ctx, &plan.root)?;
        let next_cursor = compute_next_cursor(&mut ctx, &plan.root)?;
        Ok(QueryOutput { result, explain: ctx.explain, next_cursor, resolved_ext_ids: ctx.resolved_ext_ids })
    }
}

fn compute_next_cursor<R: KvRead>(ctx: &mut ExecCtx<'_, R>, root: &LogicalNode) -> Result<Option<Cursor>> {
    let order_node = match root {
        LogicalNode::Terminal {
            input,
            terminal: TerminalSpec::Ids | TerminalSpec::Rows { .. } | TerminalSpec::Hits { .. },
        } => input.as_ref(),
        other => other,
    };
    let LogicalNode::OrderSlice { order, limit: Some(lim), .. } = order_node else {
        return Ok(None);
    };
    if *lim == 0 {
        return Ok(None);
    }
    let Some((last_key, last_score)) = ctx.last_emitted_pair else {
        return Ok(None);
    };
    match order {
        OrderSpec::EntityKey(_) => Ok(Some(Cursor::EntityKey(last_key))),
        OrderSpec::Score(_) => Ok(last_score.is_finite().then_some(Cursor::Score { score: last_score, key: last_key })),
        OrderSpec::Field { field, .. } => {
            let val = match ctx.last_cursor_field_value.take() {
                Some((k, f, v)) if k == last_key && f == *field => v,
                _ => ctx.read_field(last_key, *field)?.flatten().unwrap_or(CanonicalValue::Null),
            };
            Ok(Some(Cursor::Field { value: val, key: last_key }))
        }
    }
}

// ---------------------------------------------------------------------------
// Recursive plan evaluator (streaming 256-key batches with demand clamping)
// ---------------------------------------------------------------------------

fn eval_root<R: KvRead>(ctx: &mut ExecCtx<'_, R>, node: &LogicalNode) -> Result<QueryResult> {
    match node {
        LogicalNode::GraphAnalyze { input, spec } => eval_graph_analyze(ctx, input, spec),
        LogicalNode::Terminal { input, terminal } => {
            // If input is GraphAnalyze directly under Terminal, let GraphAnalyze produce its structured result
            // unless terminal is Ids/Count/Exists/Hits!
            if let LogicalNode::GraphAnalyze { input: g_in, spec } = input.as_ref() {
                let gres = eval_graph_analyze(ctx, g_in, spec)?;
                return project_graph_terminal(ctx, gres, terminal);
            }
            eval_terminal(ctx, input, terminal)
        }
        other => {
            let stream = eval_stream(ctx, other, None)?;
            let pairs = collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?;
            ctx.last_emitted_pair = pairs.last().copied();
            let keys: Vec<EntityKey> = pairs.into_iter().map(|(k, _)| k).collect();
            ctx.explain.rows_returned = keys.len() as u64;
            Ok(QueryResult::Ids(keys))
        }
    }
}

fn project_graph_terminal<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    gres: QueryResult,
    terminal: &TerminalSpec,
) -> Result<QueryResult> {
    match (gres, terminal) {
        (QueryResult::GraphPpr(ppr), TerminalSpec::Hits { fields, highlights }) => {
            Ok(QueryResult::Hits(materialize_hits(ctx, ppr.scores, fields.as_ref(), *highlights, &[])?))
        }
        (QueryResult::GraphPpr(ppr), TerminalSpec::Ids) => {
            Ok(QueryResult::Ids(ppr.scores.into_iter().map(|(k, _)| k).collect()))
        }
        (QueryResult::GraphPpr(ppr), TerminalSpec::Count) => Ok(QueryResult::Count(ppr.scores.len() as u64)),
        (QueryResult::GraphPpr(ppr), TerminalSpec::Exists) => Ok(QueryResult::Exists(!ppr.scores.is_empty())),
        (QueryResult::GraphTopo(topo), TerminalSpec::Ids) => Ok(QueryResult::Ids(topo.order)),
        (QueryResult::GraphTopo(topo), TerminalSpec::Count) => Ok(QueryResult::Count(topo.order.len() as u64)),
        (QueryResult::GraphTopo(topo), TerminalSpec::Exists) => Ok(QueryResult::Exists(!topo.order.is_empty())),
        (QueryResult::GraphGroups(groups), TerminalSpec::Count) => Ok(QueryResult::Count(groups.len() as u64)),
        (QueryResult::GraphGroups(groups), TerminalSpec::Exists) => Ok(QueryResult::Exists(!groups.is_empty())),
        (QueryResult::Hits(h), TerminalSpec::Hits { fields, highlights }) => {
            if fields.is_none() && !highlights {
                Ok(QueryResult::Hits(h))
            } else {
                let pairs: Vec<(EntityKey, f64)> = h.into_iter().map(|x| (x.key, x.score)).collect();
                Ok(QueryResult::Hits(materialize_hits(ctx, pairs, fields.as_ref(), *highlights, &[])?))
            }
        }
        (QueryResult::Hits(h), TerminalSpec::Ids) => Ok(QueryResult::Ids(h.into_iter().map(|x| x.key).collect())),
        (QueryResult::Hits(h), TerminalSpec::Count) => Ok(QueryResult::Count(h.len() as u64)),
        (QueryResult::Hits(h), TerminalSpec::Exists) => Ok(QueryResult::Exists(!h.is_empty())),
        (_, term) => Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            format!("terminal {term:?} is not supported directly over GraphAnalyze"),
        )),
    }
}

type Bm25fHighlightSpec<'a> = (IndexId, &'a str, Option<&'a [String]>, bool);

fn collect_bm25f_from_score<'a>(spec: &'a ScoreSpec, out: &mut Vec<Bm25fHighlightSpec<'a>>) {
    match spec {
        ScoreSpec::Bm25f { index_id, query, prefix, phrase, .. } => {
            out.push((*index_id, query.as_str(), phrase.as_deref(), *prefix));
        }
        ScoreSpec::Fuse { inputs, .. } => {
            for (sub, _) in inputs {
                collect_bm25f_from_score(sub, out);
            }
        }
        _ => {}
    }
}

fn collect_bm25f_specs<'a>(node: &'a LogicalNode, out: &mut Vec<Bm25fHighlightSpec<'a>>) {
    match node {
        LogicalNode::Score { input, spec } => {
            collect_bm25f_from_score(spec, out);
            collect_bm25f_specs(input, out);
        }
        LogicalNode::Filter { input, .. }
        | LogicalNode::Traverse { input, .. }
        | LogicalNode::GraphAnalyze { input, .. }
        | LogicalNode::Distinct { input }
        | LogicalNode::OrderSlice { input, .. }
        | LogicalNode::Terminal { input, .. } => collect_bm25f_specs(input, out),
        LogicalNode::Source(_) => {}
    }
}

fn materialize_hits<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    pairs: Vec<(EntityKey, f64)>,
    fields: Option<&FieldMask>,
    highlights: bool,
    bm25_specs: &[Bm25fHighlightSpec<'_>],
) -> Result<Vec<HitOutput>> {
    ctx.last_emitted_pair = pairs.last().copied();
    if fields.is_none() && !highlights {
        return Ok(pairs
            .into_iter()
            .map(|(key, score)| HitOutput { key, score, row: None, highlights: None })
            .collect());
    }

    // Precompute exact top-64 expanded prefix term sets once per prefix BM25F spec so highlights
    // ONLY highlight terms actually matched by `PrefixGroupCursor`!
    let mut expanded_prefix_sets: Vec<Option<FxHashSet<String>>> = Vec::with_capacity(bm25_specs.len());
    if highlights {
        for &(index_id, query, _, prefix) in bm25_specs {
            if prefix && let Some(db) = ctx.open_index_ro(index_id)? {
                let mut set = FxHashSet::default();
                for tok in text::analyze_text(query) {
                    for (term, _) in text::expanded_prefix_terms(ctx.txn, db, &tok.term)? {
                        set.insert(term);
                    }
                }
                expanded_prefix_sets.push(Some(set));
            } else {
                expanded_prefix_sets.push(None);
            }
        }
    }

    // Build minimal projected FieldMask (requested row fields U highlight text fields) and fetch
    // unique primary rows in ascending `EntityKey` order for B-tree locality & zero unused blob reads!
    let mut needed_mask = fields.cloned().unwrap_or_else(FieldMask::empty);
    if highlights {
        for &(index_id, _, _, _) in bm25_specs {
            if let Some(def) = ctx.schema.index_by_id(index_id)
                && let IndexKind::Text { fields: idx_fields } = &def.kind
            {
                for &(fid, _) in idx_fields {
                    needed_mask.insert(fid);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(pairs.len());
    for chunk in pairs.chunks(BATCH_SIZE) {
        let mut sorted_keys: Vec<EntityKey> = chunk.iter().map(|(ek, _)| *ek).collect();
        sorted_keys.sort_unstable();
        sorted_keys.dedup();

        let mut loaded_rows: FxHashMap<EntityKey, PackedRow> = FxHashMap::default();
        loaded_rows.reserve(sorted_keys.len());
        let mut chunk_temp_bytes: usize = 0;
        for ek in sorted_keys {
            ctx.check_cancel()?;
            let row_opt = if let Some(raw) = ctx.raw_row_cache.get(&ek) {
                Some(decode_row_projected(
                    raw,
                    |fid| needed_mask.contains(fid),
                    |fid| Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(ek, fid))?.map(std::borrow::Cow::into_owned)),
                )?)
            } else if let Some(raw) = ctx.txn.get(ctx.dbs.entities, &ek.to_ne_bytes())? {
                ctx.explain.rows_scanned += 1;
                Some(decode_row_projected(
                    &raw,
                    |fid| needed_mask.contains(fid),
                    |fid| Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(ek, fid))?.map(std::borrow::Cow::into_owned)),
                )?)
            } else {
                None
            };
            if let Some(row) = row_opt {
                let decoded_bytes = 64
                    + row.header.ext_id.len()
                    + row.fields.values().map(|v| 16 + estimate_value_bytes(v)).sum::<usize>();
                ctx.charge_heap(decoded_bytes)?;
                chunk_temp_bytes = chunk_temp_bytes.saturating_add(decoded_bytes);
                loaded_rows.insert(ek, row);
            }
        }

        for &(ek, score) in chunk {
            ctx.check_cancel()?;
            let row_opt = loaded_rows.get(&ek);

            let proj_row = match fields {
                Some(fm) => {
                    ctx.recorder.record_point_entity(ek, fm);
                    if let Some(row) = row_opt {
                        let mut proj_fields = BTreeMap::new();
                        for (&fid, val) in &row.fields {
                            if fm.contains(fid) {
                                proj_fields.insert(fid, val.clone());
                            }
                        }
                        let row_bytes = 64
                            + row.header.ext_id.len()
                            + proj_fields.values().map(|v| 16 + estimate_value_bytes(v)).sum::<usize>();
                        ctx.charge_heap(row_bytes)?;
                        Some(ProjectedRow {
                            key: ek,
                            id: row.header.ext_id.clone(),
                            type_id: row.header.type_id,
                            trashed: row.header.is_trashed(),
                            fields: proj_fields,
                            extra: BTreeMap::new(),
                        })
                    } else {
                        None
                    }
                }
                None => None,
            };

            let hit_highlights = if highlights {
                let mut hl_map: BTreeMap<String, Vec<(u32, usize, usize)>> = BTreeMap::new();
                for (spec_idx, &(index_id, query, phrase, prefix)) in bm25_specs.iter().enumerate() {
                    let Some(def) = ctx.schema.index_by_id(index_id) else { continue };
                    let IndexKind::Text { fields: idx_fields } = &def.kind else { continue };
                    let Some(tdef) = ctx.schema.type_by_id(def.type_id) else { continue };

                    // Record read dependency on every indexed text field so live `watchHits({ highlights: true })` stays sound!
                    let mut text_mask = FieldMask::empty();
                    for &(fid, _) in idx_fields {
                        text_mask.insert(fid);
                    }
                    ctx.recorder.record_point_entity(ek, &text_mask);

                    if let Some(row) = row_opt
                        && row.header.type_id == def.type_id
                    {
                        let field_defs: Vec<(FieldId, &str)> = idx_fields
                            .iter()
                            .filter_map(|&(fid, _)| tdef.field_by_id(fid).map(|f| (fid, f.name.as_str())))
                            .collect();
                        let expanded = expanded_prefix_sets.get(spec_idx).and_then(Option::as_ref);
                        let computed = text::compute_highlights(row, &field_defs, query, phrase, prefix, expanded);
                        for (fname, spans) in computed {
                            let entry = hl_map.entry(fname).or_default();
                            if entry.is_empty() {
                                *entry = spans;
                            } else {
                                entry.extend(spans);
                                entry.sort_unstable();
                                let mut merged: Vec<(u32, usize, usize)> = Vec::with_capacity(entry.len());
                                for (el, s, e) in entry.drain(..) {
                                    if let Some(last) = merged.last_mut()
                                        && last.0 == el
                                        && s <= last.2
                                    {
                                        last.2 = last.2.max(e);
                                    } else {
                                        merged.push((el, s, e));
                                    }
                                }
                                *entry = merged;
                            }
                        }
                    }
                }
                let hl_bytes: usize = hl_map.iter().map(|(k, v)| 32 + k.len() + v.len() * 24).sum();
                ctx.charge_heap(hl_bytes)?;
                Some(hl_map)
            } else {
                None
            };

            out.push(HitOutput { key: ek, score, row: proj_row, highlights: hit_highlights });
        }
        drop(loaded_rows);
        ctx.heap_used = ctx.heap_used.saturating_sub(chunk_temp_bytes);
    }
    Ok(out)
}

/// Returns whether the upstream query source explicitly opted into soft-trashed entities.
/// `LiteralKeys` (`query.ids([...])`) defaults to `false` for graph/link/traversal visibility so
/// `hops`, `shortestPath`, `hasLink`, `degrees`, `jaccard`, and `adamicAdar` never leak or
/// traverse through soft-trashed entities unless the caller opted in via `include_trashed: true`.
fn source_includes_trashed(node: &LogicalNode) -> bool {
    match node {
        LogicalNode::Source(SourceSpec::Type { include_trashed, .. })
        | LogicalNode::Source(SourceSpec::Types { include_trashed, .. })
        | LogicalNode::Source(SourceSpec::AllEntities { include_trashed }) => *include_trashed,
        LogicalNode::Source(SourceSpec::LiteralKeys(_)) => false,
        LogicalNode::Filter { input, .. }
        | LogicalNode::Score { input, .. }
        | LogicalNode::Traverse { input, .. }
        | LogicalNode::GraphAnalyze { input, .. }
        | LogicalNode::Distinct { input }
        | LogicalNode::OrderSlice { input, .. }
        | LogicalNode::Terminal { input, .. } => source_includes_trashed(input),
    }
}

fn collect_all_keys<R: KvRead>(ctx: &mut ExecCtx<'_, R>, mut stream: StreamOp, demand: u16) -> Result<Vec<EntityKey>> {
    let mut out = Vec::new();
    let mut batch = Box::<KeyBatch>::default();
    while stream.next_batch(ctx, demand, &mut batch)? {
        ctx.charge_heap((batch.len as usize).saturating_mul(8))?;
        out.extend_from_slice(&batch.keys[..batch.len as usize]);
    }
    Ok(out)
}

struct RecorderGraphSink<'a, 'r> {
    recorder: &'a mut dyn QueryReadRecorder,
    rel_kinds: &'r [RelKindId],
    empty_mask: FieldMask,
    recording: bool,
}

impl<'a, 'r> RecorderGraphSink<'a, 'r> {
    fn new(recorder: &'a mut dyn QueryReadRecorder, rel_kinds: &'r [RelKindId]) -> Self {
        let recording = !recorder.is_noop();
        Self { recorder, rel_kinds, empty_mask: FieldMask::empty(), recording }
    }
}

impl GraphReadSink for RecorderGraphSink<'_, '_> {
    #[inline]
    fn on_adj_read(&mut self, node: EntityKey, dir: EdgeDir) {
        if self.recording {
            self.recorder.record_edge_adj(node, self.rel_kinds, dir);
        }
    }

    #[inline]
    fn on_entity_read(&mut self, entity: EntityKey) {
        if self.recording {
            self.recorder.record_point_entity(entity, &self.empty_mask);
        }
    }
}

fn build_tracked_csr<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    nodes: Vec<EntityKey>,
    rel_kinds: &[RelKindId],
    weighted: bool,
    opts: &GraphBuildOpts<'_>,
) -> Result<Arc<CsrGraph>> {
    let g = {
        let mut sink = RecorderGraphSink::new(ctx.recorder, rel_kinds);
        CsrGraph::build_tracked_with_sink(ctx.txn, &ctx.dbs, nodes, rel_kinds, weighted, opts, &mut sink)?
    };
    ctx.charge_heap(g.heap_bytes())?;
    Ok(Arc::new(g))
}

/// Fetches or builds an immutable `Arc<CsrGraph>`, using the epoch-keyed `CsrCache` when running
/// on an immutable RO MVCC snapshot (`ctx.txn.is_read_only() && !ctx.force_unoptimized`).
fn get_or_build_csr<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    rel_kinds: &[RelKindId],
    weighted: bool,
    opts: &GraphBuildOpts<'_>,
) -> Result<Arc<CsrGraph>> {
    let can_cache = !ctx.force_unoptimized && ctx.txn.is_read_only() && ctx.csr_cache.is_some();

    // Fast path: direct `Source(Type)` can hit the CSR cache BEFORE scanning `type_idx`!
    if can_cache
        && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed }) = input
        && let (Some(cache), Some(scope)) = (ctx.csr_cache, ctx.scope)
    {
        let commit_seq = read_commit_seq(ctx.txn, &ctx.dbs)?;
        let cache_key = CsrCacheKey {
            scope,
            schema_epoch: ctx.schema.epoch,
            commit_seq,
            txnid: ctx.txn.txnid(),
            source: CsrSourceKey::Type { type_id: *type_id, include_trashed: *include_trashed },
            rel_kinds: rel_kinds.to_vec(),
            weighted,
        };
        if let Some(cached) = cache.get(&cache_key) {
            ctx.recorder.record_type_scan(*type_id);
            if !ctx.recorder.is_noop() {
                for &u in &cached.keys {
                    ctx.recorder.record_edge_adj(u, rel_kinds, EdgeDir::Out);
                }
            }
            ctx.explain.pushed_filters.push("CsrCacheHit".to_string());
            ctx.charge_heap(cached.heap_bytes())?;
            return Ok(cached);
        }
        let stream = eval_stream(ctx, input, None)?;
        let nodes = collect_all_keys(ctx, stream, BATCH_SIZE as u16)?;
        // `eval_source(Type)` already filtered trashed rows when `!include_trashed`, so avoid
        // repeating 50k redundant `is_entity_live` lookups inside `CsrGraph::build_tracked`.
        let build_opts =
            GraphBuildOpts { max_heap_bytes: ctx.remaining_heap(), cancel: opts.cancel, include_trashed: true };
        let g = build_tracked_csr(ctx, nodes, rel_kinds, weighted, &build_opts)?;
        cache.put(cache_key, Arc::clone(&g));
        return Ok(g);
    }

    let stream = eval_stream(ctx, input, None)?;
    let mut nodes = collect_all_keys(ctx, stream, BATCH_SIZE as u16)?;
    if can_cache && let (Some(cache), Some(scope)) = (ctx.csr_cache, ctx.scope) {
        nodes.sort_unstable();
        nodes.dedup();
        let commit_seq = read_commit_seq(ctx.txn, &ctx.dbs)?;
        if let Some(cached) = cache.get_by_nodes(
            scope,
            ctx.schema.epoch,
            commit_seq,
            ctx.txn.txnid(),
            opts.include_trashed,
            &nodes,
            rel_kinds,
            weighted,
        ) {
            if !ctx.recorder.is_noop() {
                if !opts.include_trashed {
                    for &u in &nodes {
                        ctx.recorder.record_point_entity(u, &FieldMask::empty());
                    }
                }
                for &u in &cached.keys {
                    ctx.recorder.record_edge_adj(u, rel_kinds, EdgeDir::Out);
                }
            }
            ctx.explain.pushed_filters.push("CsrCacheHit".to_string());
            ctx.charge_heap(cached.heap_bytes())?;
            return Ok(cached);
        }
        let key_bytes = nodes
            .len()
            .saturating_mul(std::mem::size_of::<EntityKey>())
            .saturating_add(rel_kinds.len().saturating_mul(std::mem::size_of::<RelKindId>()));
        // Only clone `nodes` for the CSR cache key when remaining heap covers both the clone and
        // the CSR node table (`12 B/node`), avoiding both unbudgeted clones and spurious budget errors.
        let cache_key = if key_bytes.saturating_add(nodes.len().saturating_mul(12)) <= ctx.remaining_heap() {
            Some(CsrCacheKey {
                scope,
                schema_epoch: ctx.schema.epoch,
                commit_seq,
                txnid: ctx.txn.txnid(),
                source: CsrSourceKey::Nodes { include_trashed: opts.include_trashed, nodes: nodes.clone() },
                rel_kinds: rel_kinds.to_vec(),
                weighted,
            })
        } else {
            None
        };
        let build_max_heap =
            if cache_key.is_some() { ctx.remaining_heap().saturating_sub(key_bytes) } else { ctx.remaining_heap() };
        let build_opts = GraphBuildOpts { max_heap_bytes: build_max_heap, ..*opts };
        match build_tracked_csr(ctx, nodes, rel_kinds, weighted, &build_opts) {
            Ok(g) => {
                if let Some(key) = cache_key {
                    cache.put(key, Arc::clone(&g));
                }
                return Ok(g);
            }
            Err(e) if e.code == ErrorCode::ResourceLimit => {
                if let Some(CsrCacheKey { source: CsrSourceKey::Nodes { nodes: retry_nodes, .. }, .. }) = cache_key {
                    // Drop `cache_key` (reclaiming `key_bytes`) and retry once uncached so cache-key
                    // cloning never creates a non-monotonic ResourceLimit cliff when `!include_trashed`
                    // filters out trashed/missing input keys.
                    let retry_opts = GraphBuildOpts { max_heap_bytes: ctx.remaining_heap(), ..*opts };
                    return build_tracked_csr(ctx, retry_nodes, rel_kinds, weighted, &retry_opts);
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        }
    }

    let build_opts = GraphBuildOpts { max_heap_bytes: ctx.remaining_heap(), ..*opts };
    build_tracked_csr(ctx, nodes, rel_kinds, weighted, &build_opts)
}

/// Classifies single-relation, single-direction Jaccard cardinality for exact fast paths:
/// - `OneToOne(Out|In)`, `OneToMany(Out)`, `ManyToOne(In)` -> [`JaccardCardinalityHint::AlwaysEmpty`]
/// - `ManyToOne(Out)`, `OneToMany(In)` -> [`JaccardCardinalityHint::SinglePeerUnique`]
/// - everything else -> [`JaccardCardinalityHint::General`]
fn jaccard_cardinality_hint(schema: &CompiledSchema, rel_kinds: &[RelKindId], dir: EdgeDir) -> JaccardCardinalityHint {
    if dir == EdgeDir::Both || rel_kinds.len() != 1 {
        return JaccardCardinalityHint::General;
    }
    let Some(r) = schema.relation_by_id(rel_kinds[0]) else {
        return JaccardCardinalityHint::General;
    };
    match (r.cardinality, dir) {
        (Cardinality::OneToOne, EdgeDir::Out | EdgeDir::In)
        | (Cardinality::OneToMany, EdgeDir::Out)
        | (Cardinality::ManyToOne, EdgeDir::In) => JaccardCardinalityHint::AlwaysEmpty,
        (Cardinality::ManyToOne, EdgeDir::Out) | (Cardinality::OneToMany, EdgeDir::In) => {
            JaccardCardinalityHint::SinglePeerUnique
        }
        _ => JaccardCardinalityHint::General,
    }
}

fn eval_graph_analyze<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    spec: &GraphAnalyzeSpec,
) -> Result<QueryResult> {
    let opts = GraphBuildOpts {
        max_heap_bytes: ctx.remaining_heap(),
        cancel: ctx.budgets.cancel,
        include_trashed: source_includes_trashed(input),
    };

    match spec {
        GraphAnalyzeSpec::WeakComponents { rel_kinds } => {
            let g = get_or_build_csr(ctx, input, rel_kinds, false, &opts)?;
            let work_bytes = g.node_count().saturating_mul(12);
            ctx.charge_heap(work_bytes)?;
            let comps = weak_components_cancellable(&g, ctx.budgets.cancel)?;
            ctx.explain.rows_returned = comps.len() as u64;
            Ok(QueryResult::GraphGroups(comps))
        }
        GraphAnalyzeSpec::Scc { rel_kinds } => {
            let g = get_or_build_csr(ctx, input, rel_kinds, false, &opts)?;
            let work_bytes = g.node_count().saturating_mul(32);
            ctx.charge_heap(work_bytes)?;
            let comps = scc_cancellable(&g, ctx.budgets.cancel)?;
            ctx.explain.rows_returned = comps.len() as u64;
            Ok(QueryResult::GraphGroups(comps))
        }
        GraphAnalyzeSpec::TopoSort { rel_kinds } => {
            let g = get_or_build_csr(ctx, input, rel_kinds, false, &opts)?;
            let work_bytes = g.node_count().saturating_mul(48).saturating_add(g.targets.len().saturating_mul(8));
            ctx.charge_heap(work_bytes)?;
            let res = topo_sort_cancellable(&g, ctx.budgets.cancel)?;
            ctx.explain.rows_returned = res.order.len() as u64;
            Ok(QueryResult::GraphTopo(res))
        }
        GraphAnalyzeSpec::Ppr { rel_kinds, weighted, seeds, damping, iterations, tolerance } => {
            let g = get_or_build_csr(ctx, input, rel_kinds, *weighted, &opts)?;
            let work_bytes = g.node_count().saturating_mul(32);
            ctx.charge_heap(work_bytes)?;
            let res = ppr_cancellable(&g, seeds, *damping, *iterations, *tolerance, ctx.budgets.cancel)?;
            ctx.explain.rows_returned = res.scores.len() as u64;
            Ok(QueryResult::GraphPpr(res))
        }
        GraphAnalyzeSpec::Leiden { rel_kinds, weighted, resolution, seed, iterations } => {
            let g = get_or_build_csr(ctx, input, rel_kinds, *weighted, &opts)?;
            let work_bytes = g.node_count().saturating_mul(64).saturating_add(g.targets.len().saturating_mul(24));
            ctx.charge_heap(work_bytes)?;
            ctx.check_cancel()?;
            let groups = leiden_communities(&g, *resolution, *seed, *iterations, ctx.budgets.cancel)?;
            ctx.explain.rows_returned = groups.len() as u64;
            Ok(QueryResult::GraphGroups(groups))
        }
        GraphAnalyzeSpec::Jaccard { rel_kinds, dir, seed, top_k }
        | GraphAnalyzeSpec::AdamicAdar { rel_kinds, dir, seed, top_k } => {
            let is_adamic = matches!(spec, GraphAnalyzeSpec::AdamicAdar { .. });
            let mut materialized: Option<FxHashSet<EntityKey>> = None;
            let filter = if !ctx.force_unoptimized {
                match input {
                    LogicalNode::Source(SourceSpec::Type { type_id, .. }) => {
                        ctx.recorder.record_type_scan(*type_id);
                        SimilarityCandidates::Type(*type_id)
                    }
                    LogicalNode::Source(SourceSpec::AllEntities { .. }) => {
                        ctx.recorder.record_all_entities();
                        SimilarityCandidates::Any
                    }
                    _ => {
                        let stream = eval_stream(ctx, input, None)?;
                        let pairs = collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?;
                        let cand: FxHashSet<EntityKey> = pairs.into_iter().map(|(k, _)| k).collect();
                        ctx.charge_heap(cand.len().saturating_mul(16))?;
                        SimilarityCandidates::Set(materialized.insert(cand))
                    }
                }
            } else {
                let stream = eval_stream(ctx, input, None)?;
                let pairs = collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?;
                let cand: FxHashSet<EntityKey> = pairs.into_iter().map(|(k, _)| k).collect();
                ctx.charge_heap(cand.len().saturating_mul(16))?;
                SimilarityCandidates::Set(materialized.insert(cand))
            };
            // Snapshot remaining heap AFTER any candidate collection so similarity respects the post-collection budget.
            let sim_opts = GraphBuildOpts {
                max_heap_bytes: ctx.remaining_heap(),
                cancel: ctx.budgets.cancel,
                include_trashed: opts.include_trashed,
            };
            let hits = {
                let hint = if is_adamic || ctx.force_unoptimized {
                    JaccardCardinalityHint::General
                } else {
                    jaccard_cardinality_hint(ctx.schema, rel_kinds, *dir)
                };
                let mut sink = RecorderGraphSink::new(ctx.recorder, rel_kinds);
                if is_adamic {
                    adamic_adar_similar_with_sink(
                        ctx.txn, &ctx.dbs, filter, rel_kinds, *dir, *seed, *top_k, &sim_opts, &mut sink,
                    )?
                } else {
                    jaccard_similar_with_sink(
                        ctx.txn, &ctx.dbs, filter, rel_kinds, *dir, *seed, *top_k, hint, &sim_opts, &mut sink,
                    )?
                }
            };
            ctx.charge_heap(hits.len().saturating_mul(std::mem::size_of::<HitOutput>()))?;
            ctx.explain.rows_returned = hits.len() as u64;
            Ok(QueryResult::Hits(
                hits.into_iter().map(|(key, score)| HitOutput { key, score, row: None, highlights: None }).collect(),
            ))
        }
    }
}

fn field_decode_hint(kind: &FieldKind) -> Option<ValueDecodeHint> {
    if !kind.capabilities().ordered_value_key {
        return None;
    }
    match kind {
        FieldKind::Boolean => Some(ValueDecodeHint::Bool),
        FieldKind::Integer | FieldKind::Int64 => Some(ValueDecodeHint::Int),
        FieldKind::Timestamp => Some(ValueDecodeHint::Timestamp),
        FieldKind::Ref { .. } => Some(ValueDecodeHint::Ref),
        FieldKind::String | FieldKind::Enum(_) => Some(ValueDecodeHint::String),
        _ => None,
    }
}

/// Checks whether a matched compound `Value` index has any spillover entries in `TAG_LONG`
/// (or `TAG_WITHOUT`/`TAG_UNORDERED` when not all index columns are bound) while recording the
/// exact aux partition dependencies for watch soundness.
fn index_has_aux_spillover<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    db: SubDbHandle,
    m: &CompoundIndexMatch,
) -> Result<bool> {
    // When every column of the index is bound by an exact `Eq` predicate whose combined encoded
    // payload fits in `TAG_MAIN` (verified by `compute_compound_bounds`), no matching row can live
    // in `TAG_LONG`, `TAG_WITHOUT`, or `TAG_UNORDERED`. Skip all aux scans and aux watch ranges.
    if m.eq_conjuncts.len() == m.index_fields.len() {
        return Ok(false);
    }
    // Always record ALL potentially relevant aux partitions BEFORE any early return so callers
    // that proceed to scan `TAG_WITHOUT`/`TAG_UNORDERED` (e.g. `eval_filter` General Path B)
    // never miss a watch invalidation dependency!
    ctx.recorder.record_subdb_range(m.index_id, value::RANGE_LONG.0, value::RANGE_LONG.1);
    if !m.binds_all_columns() {
        ctx.recorder.record_subdb_range(
            m.index_id,
            value::RANGE_WITHOUT_AND_UNORDERED.0,
            value::RANGE_WITHOUT_AND_UNORDERED.1,
        );
        value::has_any_aux_keys(ctx.txn, db)
    } else {
        value::has_long_keys(ctx.txn, db)
    }
}

#[inline]
fn index_is_covering(def: &IndexDef) -> bool {
    matches!(&def.kind, IndexKind::Value { include, .. } if !include.is_empty())
}

fn apply_preview_truncation(val: &mut CanonicalValue, fid: FieldId, preview_fields: &BTreeMap<FieldId, u16>) {
    if let Some(&max_bytes) = preview_fields.get(&fid)
        && let CanonicalValue::String(s) = val
    {
        let prefix_len = elmdb_projections::truncate_utf8_prefix(s, max_bytes as usize).len();
        s.truncate(prefix_len);
    }
}

/// Attempts to serve `TerminalSpec::Rows { fields, preview_fields }` via a covering `Value` index
/// scan, decoding requested key fields from `TAG_MAIN` keys and non-key `INCLUDE` fields from
/// inline-capped (`<= 900 B`) `TAG_MAIN` covering values, fetching from primary `dbs.entities` ONLY
/// for individual rows whose requested field was marked `Deferred` (`ReadFromPrimary`) or whose
/// preview was insufficient for `preview_fields`.
fn try_covering_rows<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    fields: Option<&FieldMask>,
    preview_fields: &BTreeMap<FieldId, u16>,
) -> Result<Option<Vec<ProjectedRow>>> {
    if ctx.force_unoptimized {
        return Ok(None);
    }

    // Match either:
    // - `Filter(Source(Type))`
    // - `OrderSlice(Filter(Source(Type)), Field { locale: None }, after: None | Offset, limit)`
    // - `OrderSlice(Source(Type), Field { locale: None }, after: None | Offset | Field, limit)`
    let (type_id, conjuncts, order_field, order_dir, offset, keyset_after, limit) = match input {
        LogicalNode::Filter { input: src, expr } => {
            let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref() else {
                return Ok(None);
            };
            let mut cs = Vec::new();
            flatten_and(expr, &mut cs);
            (*type_id, cs, None, None, 0u64, None, None)
        }
        LogicalNode::OrderSlice {
            input: inner,
            order: OrderSpec::Field { field, dir, locale: None },
            after,
            limit,
        } => match (inner.as_ref(), after) {
            (LogicalNode::Filter { input: src, expr }, None | Some(Cursor::Offset(_))) => {
                let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref() else {
                    return Ok(None);
                };
                let off = match after {
                    Some(Cursor::Offset(o)) => *o,
                    _ => 0,
                };
                let mut cs = Vec::new();
                flatten_and(expr, &mut cs);
                (*type_id, cs, Some(*field), Some(*dir), off, None, *limit)
            }
            (
                LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }),
                None | Some(Cursor::Offset(_)),
            ) => {
                let off = match after {
                    Some(Cursor::Offset(o)) => *o,
                    _ => 0,
                };
                (*type_id, Vec::new(), Some(*field), Some(*dir), off, None, *limit)
            }
            (
                LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }),
                Some(Cursor::Field { value, key }),
            ) => {
                let ValueKeyClass::Indexed(enc_val) = value::encode_compound_values(&[value]) else {
                    return Ok(None);
                };
                (*type_id, Vec::new(), Some(*field), Some(*dir), 0u64, Some((enc_val, *key)), *limit)
            }
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let cap = limit.unwrap_or(u64::MAX).min(usize::MAX as u64) as usize;
    let reverse = order_dir == Some(OrderDir::Desc);

    let Some(tdef) = ctx.schema.type_by_id(type_id) else {
        return Ok(None);
    };

    // Determine requested fields: explicit projection `Some(fm)`, or full row `None` ONLY when
    // no archived fields exist AND the selected index has covering `INCLUDE` metadata (carrying
    // `COVERING_FLAG_HAS_EXTRA` so persisted `row.extra` is never dropped across schema transitions
    // or `dump::load`).
    let (requested_fields, record_all_fields): (Vec<FieldId>, bool) = match fields {
        Some(fm) => (fm.iter(), false),
        None => {
            if tdef.fields().iter().any(|fd| fd.archived) {
                return Ok(None);
            }
            (tdef.fields().iter().map(|fd| fd.id).collect(), true)
        }
    };

    #[derive(Clone, Copy)]
    enum CoveringColSource {
        Key { col_idx: usize, hint: ValueDecodeHint },
        Include { inc_idx: usize },
    }
    type CoveringColPlan = Vec<(FieldId, CoveringColSource)>;

    let build_col_plan = |index_fields: &[FieldId], include: &[FieldId]| -> Option<CoveringColPlan> {
        if record_all_fields && include.is_empty() {
            return None;
        }
        let mut specs = Vec::with_capacity(requested_fields.len());
        for &fid in &requested_fields {
            if let Some(col_idx) = index_fields.iter().position(|&f| f == fid) {
                let fdef = tdef.field_by_id(fid)?;
                let hint = field_decode_hint(&fdef.kind)?;
                specs.push((fid, CoveringColSource::Key { col_idx, hint }));
            } else {
                let inc_idx = include.iter().position(|&f| f == fid)?;
                specs.push((fid, CoveringColSource::Include { inc_idx }));
            }
        }
        Some(specs)
    };

    // Resolve the best covering index: reuse `cached_strategy.order_plan` first when it already
    // covers the requested fields, otherwise scan all ready `Value` indexes (key + `include` columns)
    // BEFORE opening the sub-DB or probing aux spillover partitions.
    let mut defer_topk_record = false;
    let (index_id, db, index_name, col_plan, include_len, idx_preview, order_col_spec, byte_range) = if !conjuncts
        .is_empty()
    {
        struct BestCompoundCovering {
            score: crate::optimizer::CompoundMatchScore,
            store_ext_id: bool,
            include_len: usize,
            preview_field: Option<(FieldId, u16)>,
            matched: CompoundIndexMatch,
            plan: CoveringColPlan,
        }
        let cached_cov = ctx.cached_strategy.and_then(|s| match &s.order_plan {
            Some(OrderPlan::CompoundValueOrder(index_id)) => {
                let def = ctx.schema.index_by_id(*index_id)?;
                if def.type_id != type_id {
                    return None;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &def.kind
                else {
                    return None;
                };
                let plan = build_col_plan(idx_fields, include)?;
                let (score, m) = match_compound_value_index_def(def, &conjuncts, order_field)?;
                if !m.covers_all_conjuncts(conjuncts.len()) || (order_field.is_some() && !m.order_aligned) {
                    return None;
                }
                Some(BestCompoundCovering {
                    score,
                    store_ext_id: *store_ext_id,
                    include_len: include.len(),
                    preview_field: *preview_field,
                    matched: m,
                    plan,
                })
            }
            _ => None,
        });
        let chosen = if let Some(c) = cached_cov
            && ctx.is_index_ready(c.matched.index_id)?
        {
            Some(c)
        } else {
            let mut best: Option<BestCompoundCovering> = None;
            for def in &ctx.schema.indexes {
                if def.type_id != type_id {
                    continue;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &def.kind
                else {
                    continue;
                };
                let Some(plan) = build_col_plan(idx_fields, include) else {
                    continue;
                };
                let Some((score, m)) = match_compound_value_index_def(def, &conjuncts, order_field) else {
                    continue;
                };
                if !m.covers_all_conjuncts(conjuncts.len()) || (order_field.is_some() && !m.order_aligned) {
                    continue;
                }
                if !ctx.is_index_ready(def.id)? {
                    continue;
                }
                let inc_len = include.len();
                if best.as_ref().is_none_or(|b| {
                    (score, *store_ext_id, std::cmp::Reverse(inc_len))
                        > (b.score, b.store_ext_id, std::cmp::Reverse(b.include_len))
                }) {
                    best = Some(BestCompoundCovering {
                        score,
                        store_ext_id: *store_ext_id,
                        include_len: inc_len,
                        preview_field: *preview_field,
                        matched: m,
                        plan,
                    });
                }
            }
            best
        };
        let Some(BestCompoundCovering { matched: m, plan: col_plan, include_len, preview_field, .. }) = chosen else {
            return Ok(None);
        };
        let Some(db) = ctx.open_index_ro(m.index_id)? else {
            return Ok(None);
        };
        if index_has_aux_spillover(ctx, db, &m)? {
            return Ok(None);
        }
        let order_col_spec = order_field.and_then(|of| {
            let col_idx = m.index_fields.iter().position(|&f| f == of)?;
            let hint = field_decode_hint(&tdef.field_by_id(of)?.kind)?;
            Some((col_idx, hint))
        });
        (m.index_id, db, m.index_name, col_plan, include_len, preview_field, order_col_spec, m.byte_range)
    } else if let Some(of) = order_field {
        struct BestSingleCovering<'a> {
            idx: &'a IndexDef,
            plan: CoveringColPlan,
            store_ext_id: bool,
            include_len: usize,
            preview_field: Option<(FieldId, u16)>,
        }
        let cached_idx = ctx.cached_strategy.and_then(|s| match &s.order_plan {
            Some(OrderPlan::ValueIndexScan(index_id) | OrderPlan::ValueKeyset(index_id)) => {
                let idx = ctx.schema.index_by_id(*index_id)?;
                if idx.type_id != type_id {
                    return None;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &idx.kind
                else {
                    return None;
                };
                if idx_fields.as_slice() != [of] {
                    return None;
                }
                let plan = build_col_plan(idx_fields, include)?;
                Some(BestSingleCovering {
                    idx,
                    plan,
                    store_ext_id: *store_ext_id,
                    include_len: include.len(),
                    preview_field: *preview_field,
                })
            }
            _ => None,
        });
        let chosen: Option<BestSingleCovering<'_>> = if let Some(c) = cached_idx
            && ctx.is_index_ready(c.idx.id)?
        {
            Some(c)
        } else {
            let mut best: Option<BestSingleCovering<'_>> = None;
            for idx in &ctx.schema.indexes {
                if idx.type_id != type_id {
                    continue;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &idx.kind
                else {
                    continue;
                };
                if idx_fields.as_slice() != [of] {
                    continue;
                }
                let Some(plan) = build_col_plan(idx_fields, include) else {
                    continue;
                };
                if !ctx.is_index_ready(idx.id)? {
                    continue;
                }
                let inc_len = include.len();
                if best.as_ref().is_none_or(|b| {
                    (*store_ext_id, std::cmp::Reverse(inc_len)) > (b.store_ext_id, std::cmp::Reverse(b.include_len))
                }) {
                    best = Some(BestSingleCovering {
                        idx,
                        plan,
                        store_ext_id: *store_ext_id,
                        include_len: inc_len,
                        preview_field: *preview_field,
                    });
                }
            }
            best
        };
        let Some(BestSingleCovering { idx, plan: col_plan, include_len, preview_field, .. }) = chosen else {
            return Ok(None);
        };
        let Some(db) = ctx.open_index_ro(idx.id)? else {
            return Ok(None);
        };
        if value::has_any_aux_keys(ctx.txn, db)? {
            return Ok(None);
        }
        if offset == 0
            && keyset_after.is_none()
            && !ctx.recorder.is_noop()
            && limit.is_some()
            && cap > 0
            && cap <= TOP_K_HEAP_THRESHOLD
        {
            defer_topk_record = true;
        }
        let order_col_spec = tdef.field_by_id(of).and_then(|fd| field_decode_hint(&fd.kind)).map(|hint| (0usize, hint));
        (
            idx.id,
            db,
            idx.name.clone(),
            col_plan,
            include_len,
            preview_field,
            order_col_spec,
            Some((value::RANGE_MAIN.0.to_vec(), value::RANGE_MAIN.1.to_vec())),
        )
    } else {
        return Ok(None);
    };

    let Some((start_inc, end_exc)) = byte_range else {
        ctx.recorder.record_subdb_range(index_id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
        if order_field.is_some() {
            ctx.explain.order_pushdown = Some(index_name);
        }
        ctx.explain.pushed_filters.push("CoveringRows".to_string());
        return Ok(Some(Vec::new()));
    };
    if !defer_topk_record {
        if conjuncts.is_empty() && order_field.is_some() {
            // Unfiltered order scan without TopK watermark must cover all 4 partitions (`TAG_MAIN..=TAG_LONG`).
            ctx.recorder.record_subdb_range(index_id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
        } else {
            ctx.recorder.record_subdb_range(index_id, &start_inc, &end_exc);
        }
    }
    if cap == 0 {
        if order_field.is_some() {
            ctx.explain.order_pushdown = Some(index_name);
        }
        ctx.explain.pushed_filters.push("CoveringRows".to_string());
        return Ok(Some(Vec::new()));
    }

    let mut cur = match &keyset_after {
        Some((enc_val, after_key)) => ValueIndexChunkCursor::new_after_value(enc_val, *after_key, reverse),
        None => ValueIndexChunkCursor::new(start_inc, end_exc, reverse),
    };
    if offset > 0 {
        cur.skip_offset(ctx.txn, db, offset)?;
    }
    let mut wanted_slots = vec![false; include_len];
    for &(_, src) in &col_plan {
        if let CoveringColSource::Include { inc_idx } = src {
            wanted_slots[inc_idx] = true;
        }
    }
    let mut chunk: Vec<(EntityKey, Vec<u8>, Vec<u8>)> = Vec::with_capacity(BATCH_SIZE);
    let mut rows = Vec::new();
    let mut deferred_fetches: Vec<(EntityKey, usize, FieldMask, bool)> = Vec::new();
    // mutant-skip: replace < with <= in try_covering_rows
    // When `rows.len() == cap`, `want == 0` so `next_covered_raw(..., 0)` immediately returns `0` and breaks.
    while rows.len() < cap {
        ctx.check_cancel()?;
        chunk.clear();
        deferred_fetches.clear();
        let want = (cap - rows.len()).min(BATCH_SIZE);
        let n = cur.next_covered_raw(ctx.txn, db, want, &mut chunk)?;
        if n == 0 {
            break;
        }
        ctx.explain.batches_pulled += 1;
        for (ek, payload, raw_val) in chunk.drain(..) {
            if record_all_fields {
                ctx.recorder.record_point_entity_all_fields(ek);
            } else if let Some(fm) = fields {
                ctx.recorder.record_point_entity(ek, fm);
            }
            let (ext_id, row_type_id, trashed, has_extra, preview_trimmed, mut decoded_inc) = if include_len > 0 {
                let dec = value::decode_covering_value_projected(&raw_val, include_len, &wanted_slots)?;
                (dec.ext_id, type_id, false, dec.has_extra, dec.preview_trimmed, Some(dec.fields))
            } else if !raw_val.is_empty() {
                let ext = std::str::from_utf8(&raw_val)
                    .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in value index ext_id"))?
                    .to_owned();
                (ext, type_id, false, false, false, None)
            } else {
                let Some(hdr) = ctx.read_header_uncached(ek)? else {
                    continue;
                };
                let trashed = hdr.is_trashed();
                (hdr.ext_id, hdr.type_id, trashed, false, false, None)
            };
            ctx.explain.rows_scanned += 1;
            let mut proj_fields = BTreeMap::new();
            let mut deferred_mask = FieldMask::empty();
            for &(fid, src) in &col_plan {
                match src {
                    CoveringColSource::Key { col_idx, hint } => {
                        if let Some(mut val) = value::decode_compound_column(&payload, col_idx, hint)? {
                            apply_preview_truncation(&mut val, fid, preview_fields);
                            proj_fields.insert(fid, val);
                        }
                    }
                    CoveringColSource::Include { inc_idx } => {
                        if let Some(ref mut inc_vals) = decoded_inc {
                            match std::mem::replace(
                                &mut inc_vals[inc_idx],
                                elmdb_projections::CoveringFieldValue::Absent,
                            ) {
                                elmdb_projections::CoveringFieldValue::Absent => {}
                                elmdb_projections::CoveringFieldValue::Inline(mut v) => {
                                    apply_preview_truncation(&mut v, fid, preview_fields);
                                    proj_fields.insert(fid, v);
                                }
                                elmdb_projections::CoveringFieldValue::DeferredWithPreview(mut p) => {
                                    if let Some(&req_max_b) = preview_fields.get(&fid) {
                                        let can_serve_preview = p.len() >= req_max_b as usize
                                            || (!preview_trimmed
                                                && idx_preview
                                                    .is_some_and(|(pf, idx_max)| pf == fid && idx_max >= req_max_b));
                                        if can_serve_preview {
                                            let prefix_len =
                                                elmdb_projections::truncate_utf8_prefix(&p, req_max_b as usize).len();
                                            p.truncate(prefix_len);
                                            proj_fields.insert(fid, CanonicalValue::String(p));
                                        } else {
                                            deferred_mask.insert(fid);
                                        }
                                    } else {
                                        deferred_mask.insert(fid);
                                    }
                                }
                                elmdb_projections::CoveringFieldValue::Deferred => {
                                    deferred_mask.insert(fid);
                                }
                            }
                        }
                    }
                }
            }
            let row_bytes =
                64 + ext_id.len() + proj_fields.values().map(|v| 16 + estimate_value_bytes(v)).sum::<usize>();
            ctx.charge_heap(row_bytes)?;
            let row_idx = rows.len();
            rows.push(ProjectedRow {
                key: ek,
                id: ext_id,
                type_id: row_type_id,
                trashed,
                fields: proj_fields,
                extra: BTreeMap::new(),
            });
            let need_extra = record_all_fields && has_extra;
            if !deferred_mask.is_empty() || need_extra {
                deferred_fetches.push((ek, row_idx, deferred_mask, need_extra));
            }
        }
        // Fetch any `ReadFromPrimary` deferred fields or persisted `row.extra` in ascending
        // `EntityKey` order (0 fetches when all requested fields were inline and no `extra`!).
        if !deferred_fetches.is_empty() {
            deferred_fetches.sort_unstable_by_key(|(ek, _, _, _)| *ek);
            for (ek, row_idx, dmask, need_extra) in deferred_fetches.drain(..) {
                ctx.check_cancel()?;
                let mut extra_bytes = 0usize;
                if need_extra {
                    let full = read_packed_row(ctx.txn, &ctx.dbs, ek)?.ok_or_else(|| {
                        ElmdbError::new(
                            ErrorCode::Corrupted,
                            format!("covering index references missing primary entity {}", ek.0),
                        )
                    })?;
                    for (fid, mut val) in full.fields {
                        if dmask.contains(fid) {
                            apply_preview_truncation(&mut val, fid, preview_fields);
                            extra_bytes = extra_bytes.saturating_add(16 + estimate_value_bytes(&val));
                            rows[row_idx].fields.insert(fid, val);
                        }
                    }
                    for (k, v) in &full.extra {
                        extra_bytes = extra_bytes.saturating_add(24 + k.len() + estimate_value_bytes(v));
                    }
                    rows[row_idx].extra = full.extra;
                } else {
                    let partial = read_packed_row_projected(ctx.txn, &ctx.dbs, ek, |fid| dmask.contains(fid))?
                        .ok_or_else(|| {
                            ElmdbError::new(
                                ErrorCode::Corrupted,
                                format!("covering index references missing primary entity {}", ek.0),
                            )
                        })?;
                    for (fid, mut val) in partial.fields {
                        apply_preview_truncation(&mut val, fid, preview_fields);
                        extra_bytes = extra_bytes.saturating_add(16 + estimate_value_bytes(&val));
                        rows[row_idx].fields.insert(fid, val);
                    }
                }
                if extra_bytes > 0 {
                    ctx.charge_heap(extra_bytes)?;
                }
            }
        }
    }
    if let (Some(of), Some(last)) = (order_field, rows.last()) {
        if !preview_fields.contains_key(&of)
            && let Some(val) = last.fields.get(&of)
        {
            ctx.last_cursor_field_value = Some((last.key, of, val.clone()));
        } else if let Some((col_idx, hint)) = order_col_spec
            && let Some((last_ek, payload)) = cur.last_entry()
            && last_ek == last.key
            && let Some(val) = value::decode_compound_column(payload, col_idx, hint)?
        {
            ctx.last_cursor_field_value = Some((last.key, of, val));
        }
    }
    if defer_topk_record {
        if rows.len() == cap
            && let (Some(of), Some(dir), Some(last)) = (order_field, order_dir, rows.last())
        {
            let boundary_val = match &ctx.last_cursor_field_value {
                Some((k, f, v)) if *k == last.key && *f == of => v.clone(),
                _ => ctx.read_field(last.key, of)?.flatten().unwrap_or(CanonicalValue::Null),
            };
            ctx.recorder.record_topk_watermark(type_id, of, dir, &boundary_val, last.key);
        } else {
            ctx.recorder.record_subdb_range(index_id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
        }
    }
    if order_field.is_some() {
        ctx.explain.order_pushdown = Some(index_name);
    } else {
        rows.sort_by_key(|r| r.key);
    }
    ctx.explain.pushed_filters.push("CoveringRows".to_string());
    Ok(Some(rows))
}

fn eval_terminal<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    terminal: &TerminalSpec,
) -> Result<QueryResult> {
    match terminal {
        TerminalSpec::Exists => {
            // Demand clamping: pull at most 1 key and stop immediately!
            let mut stream = eval_stream(ctx, input, Some(1))?;
            let mut batch = KeyBatch::default();
            let found = stream.next_batch(ctx, 1, &mut batch)? && !batch.is_empty();
            ctx.explain.rows_returned = u64::from(found);
            Ok(QueryResult::Exists(found))
        }
        TerminalSpec::Count => {
            // Covering compound `Value` index count pushdown (zero bucket or row reads!).
            if !ctx.force_unoptimized
                && let LogicalNode::Filter { input: src, expr } = input
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref()
            {
                let mut conjuncts = Vec::new();
                flatten_and(expr, &mut conjuncts);
                if let Some(m) = ctx.find_best_compound_value_index(*type_id, &conjuncts, None)?
                    && m.covers_all_conjuncts(conjuncts.len())
                    && let Some(db) = ctx.open_index_ro(m.index_id)?
                    && !index_has_aux_spillover(ctx, db, &m)?
                {
                    let count = match m.byte_range {
                        None => {
                            ctx.recorder.record_subdb_range(m.index_id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
                            0
                        }
                        Some((ref start_inc, ref end_exc)) => {
                            if m.index_fields.len() == 1
                                && m.eq_conjuncts.len() == 1
                                && m.trailing_conjunct.is_none()
                                && let FilterExpr::Eq(_, val) = &conjuncts[m.eq_conjuncts[0]]
                            {
                                ctx.recorder.record_indexed_eq(m.index_id, hash_canonical_value(val));
                            } else {
                                ctx.recorder.record_subdb_range(m.index_id, start_inc, end_exc);
                            }
                            value::count_range_headers(ctx.txn, db, start_inc, end_exc)?
                        }
                    };
                    ctx.explain.count_pushdown = true;
                    ctx.explain.rows_returned = 1;
                    return Ok(QueryResult::Count(count));
                }
            }
            let mut stream = eval_stream(ctx, input, None)?;
            let mut batch = KeyBatch::default();
            let mut count = 0u64;
            while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                count = count.saturating_add(batch.len as u64);
            }
            ctx.explain.rows_returned = 1;
            Ok(QueryResult::Count(count))
        }
        TerminalSpec::Ids => {
            let stream = eval_stream(ctx, input, None)?;
            let pairs = collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?;
            ctx.last_emitted_pair = pairs.last().copied();
            let ids: Vec<EntityKey> = pairs.into_iter().map(|(k, _)| k).collect();
            ctx.explain.rows_returned = ids.len() as u64;
            Ok(QueryResult::Ids(ids))
        }
        TerminalSpec::Hits { fields, highlights } => {
            let stream = eval_stream(ctx, input, None)?;
            let pairs = collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?;
            let mut bm25_specs = Vec::new();
            if *highlights {
                collect_bm25f_specs(input, &mut bm25_specs);
            }
            let hits = materialize_hits(ctx, pairs, fields.as_ref(), *highlights, &bm25_specs)?;
            ctx.explain.rows_returned = hits.len() as u64;
            Ok(QueryResult::Hits(hits))
        }
        TerminalSpec::Rows { fields, preview_fields } => {
            if let Some(rows) = try_covering_rows(ctx, input, fields.as_ref(), preview_fields)? {
                ctx.last_emitted_pair = rows.last().map(|r| (r.key, 0.0));
                ctx.explain.rows_returned = rows.len() as u64;
                return Ok(QueryResult::Rows(rows));
            }
            let cursor_order_field = match input {
                LogicalNode::OrderSlice { order: OrderSpec::Field { field, .. }, limit: Some(l), .. } if *l > 0 => {
                    Some(*field)
                }
                _ => None,
            };
            let mut stream = eval_stream(ctx, input, None)?;
            let mut batch = KeyBatch::default();
            let mut rows = Vec::new();
            let mut sorted_fetch: Vec<EntityKey> = Vec::with_capacity(BATCH_SIZE);
            while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                let n = batch.len as usize;
                // Sorted, deduplicated primary-row fetch per batch (in ascending EntityKey order,
                // eliminating redundant fetches and ready for hardwood batched sorted descent).
                sorted_fetch.clear();
                for i in 0..n {
                    let ek = batch.keys[i];
                    if !ctx.row_cache.contains_key(&ek) && !ctx.raw_row_cache.contains_key(&ek) {
                        sorted_fetch.push(ek);
                    }
                }
                sorted_fetch.sort_unstable();
                sorted_fetch.dedup();
                let mut batch_raw: FxHashMap<EntityKey, KvBytes<'_>> =
                    FxHashMap::with_capacity_and_hasher(sorted_fetch.len(), Default::default());
                let mut batch_raw_bytes: usize = 0;
                for &ek in &sorted_fetch {
                    ctx.check_cancel()?;
                    if ctx.heap_used.saturating_add(batch_raw_bytes) >= ctx.budgets.max_heap_bytes {
                        break;
                    }
                    if let Some(raw) = ctx.txn.get(ctx.dbs.entities, &ek.to_ne_bytes())? {
                        batch_raw_bytes = batch_raw_bytes.saturating_add(raw.len().saturating_add(48));
                        batch_raw.insert(ek, raw);
                    }
                }

                for i in 0..n {
                    let ek = batch.keys[i];
                    let need_unprojected_cursor_field = cursor_order_field
                        .filter(|of| fields.as_ref().is_some_and(|fm| !fm.contains(*of)))
                        .filter(|_| i + 1 == n);
                    let mut unprojected_cursor_val: Option<CanonicalValue> = None;
                    let row_opt = if let Some(cached) = ctx.row_cache.get(&ek) {
                        if let Some(of) = need_unprojected_cursor_field {
                            unprojected_cursor_val =
                                Some(cached.fields.get(&of).cloned().unwrap_or(CanonicalValue::Null));
                        }
                        let mut cloned = cached.clone();
                        if let Some(fm) = fields {
                            cloned.fields.retain(|&fid, _| fm.contains(fid));
                        }
                        Some(cloned)
                    } else if let Some(raw) = ctx.take_raw_row(ek) {
                        let decoded = ctx.decode_row_from_raw(ek, &raw, fields.as_ref())?;
                        if let Some(of) = need_unprojected_cursor_field {
                            let val = decode_single_field(&raw, of, |fid| {
                                Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(ek, fid))?.map(std::borrow::Cow::into_owned))
                            })?;
                            unprojected_cursor_val = Some(val.unwrap_or(CanonicalValue::Null));
                        }
                        ctx.explain.rows_scanned += 1;
                        Some(decoded)
                    } else if let Some(raw) = batch_raw.get(&ek) {
                        let decoded = ctx.decode_row_from_raw(ek, raw, fields.as_ref())?;
                        if let Some(of) = need_unprojected_cursor_field {
                            let val = decode_single_field(raw, of, |fid| {
                                Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(ek, fid))?.map(std::borrow::Cow::into_owned))
                            })?;
                            unprojected_cursor_val = Some(val.unwrap_or(CanonicalValue::Null));
                        }
                        ctx.explain.rows_scanned += 1;
                        Some(decoded)
                    } else if let Some(raw) = ctx.txn.get(ctx.dbs.entities, &ek.to_ne_bytes())? {
                        let decoded = ctx.decode_row_from_raw(ek, &raw, fields.as_ref())?;
                        if let Some(of) = need_unprojected_cursor_field {
                            let val = decode_single_field(&raw, of, |fid| {
                                Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(ek, fid))?.map(std::borrow::Cow::into_owned))
                            })?;
                            unprojected_cursor_val = Some(val.unwrap_or(CanonicalValue::Null));
                        }
                        ctx.explain.rows_scanned += 1;
                        Some(decoded)
                    } else {
                        None
                    };
                    match fields {
                        Some(fm) => ctx.recorder.record_point_entity(ek, fm),
                        None => ctx.recorder.record_point_entity_all_fields(ek),
                    }
                    if let Some(row) = row_opt {
                        let mut proj_fields = row.fields;
                        let proj_extra = if fields.is_none() { row.extra } else { BTreeMap::new() };
                        let trashed = row.header.is_trashed();
                        ctx.last_emitted_pair = Some((ek, batch.scores[i]));
                        if let Some(of) = cursor_order_field {
                            if fields.as_ref().is_none_or(|fm| fm.contains(of)) {
                                ctx.last_cursor_field_value =
                                    Some((ek, of, proj_fields.get(&of).cloned().unwrap_or(CanonicalValue::Null)));
                            } else {
                                ctx.last_cursor_field_value = unprojected_cursor_val.map(|v| (ek, of, v));
                            }
                        }
                        if !preview_fields.is_empty() {
                            for (&fid, val) in &mut proj_fields {
                                apply_preview_truncation(val, fid, preview_fields);
                            }
                        }
                        let row_bytes = estimate_projected_row_bytes(&row.header.ext_id, &proj_fields, &proj_extra);
                        ctx.charge_heap(row_bytes)?;
                        rows.push(ProjectedRow {
                            key: ek,
                            id: row.header.ext_id,
                            type_id: row.header.type_id,
                            trashed,
                            fields: proj_fields,
                            extra: proj_extra,
                        });
                    }
                }
            }
            ctx.explain.rows_returned = rows.len() as u64;
            Ok(QueryResult::Rows(rows))
        }
        TerminalSpec::Sum(field) => {
            // Covering single-field `Value` index Sum pushdown (zero entity/bucket reads!).
            if !ctx.force_unoptimized
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
                && let Some(idx) = ctx.find_ready_value_index(*type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
                && let Some(db) = ctx.open_index_ro(idx.id)?
            {
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
                if !value::has_long_keys(ctx.txn, db)? && !value::has_unordered_keys(ctx.txn, db)? {
                    let mut acc = ExactSum::default();
                    let cancel = ctx.budgets.cancel;
                    value::for_each_range_header(
                        ctx.txn,
                        db,
                        value::RANGE_MAIN.0,
                        value::RANGE_MAIN.1,
                        |payload, count| {
                            if let Some(flag) = cancel
                                && flag.load(AtomicOrd::Relaxed)
                            {
                                return Err(ElmdbError::new(ErrorCode::Cancelled, "query cancelled"));
                            }
                            if let Some((hi, delta)) = value::decode_compound_numeric_pair(payload, 0)? {
                                let lo = delta as f64;
                                if !acc.add_repeated(hi, count) || (lo != 0.0 && !acc.add_repeated(lo, count)) {
                                    return Err(ElmdbError::new(ErrorCode::ResourceLimit, "sum overflowed finite f64"));
                                }
                            }
                            Ok(())
                        },
                    )?;
                    let total = acc
                        .try_total()
                        .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "sum overflowed finite f64"))?;
                    ctx.explain.pushed_filters.push("CoveringSum".to_string());
                    ctx.explain.rows_returned = 1;
                    return Ok(QueryResult::Sum(total));
                }
            }

            let mut stream = eval_stream(ctx, input, None)?;
            let mut batch = KeyBatch::default();
            let mut acc = ExactSum::default();
            let mut fmask = FieldMask::empty();
            fmask.insert(*field);
            while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                for i in 0..batch.len as usize {
                    let ek = batch.keys[i];
                    ctx.recorder.record_point_entity(ek, &fmask);
                    if let Some(overflowed) = ctx.with_field_view(ek, *field, |val_opt| {
                        let Some(val) = val_opt else { return Ok(false) };
                        let overflowed = match val {
                            ValueView::Ref(ScalarRef::Int(i)) | ValueView::Canon(&CanonicalValue::Int(i)) => {
                                // Split `i64` losslessly into two exact `f64` terms (`|i - hi| <= 512`)
                                // so `|i| > 2^53` never rounds before ExactSum accumulation.
                                let hi = i as f64;
                                let lo = (i128::from(i) - (hi as i128)) as f64;
                                !acc.add(hi) || (lo != 0.0 && !acc.add(lo))
                            }
                            ValueView::Ref(ScalarRef::Float(f)) | ValueView::Canon(&CanonicalValue::Float(f)) => {
                                !acc.add(f)
                            }
                            _ => false,
                        };
                        Ok(overflowed)
                    })? && overflowed
                    {
                        return Err(ElmdbError::new(ErrorCode::ResourceLimit, "sum overflowed finite f64"));
                    }
                }
            }
            let total = acc
                .try_total()
                .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "sum overflowed finite f64"))?;
            ctx.explain.rows_returned = 1;
            Ok(QueryResult::Sum(total))
        }
        TerminalSpec::MinMax(field) => {
            // 2-seek O(log N) covering single-field `Value` index MinMax pushdown (zero entity reads!).
            if !ctx.force_unoptimized
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
                && let Some(tdef) = ctx.schema.type_by_id(*type_id)
                && let Some(fdef) = tdef.field_by_id(*field)
                && let Some(hint) = field_decode_hint(&fdef.kind)
                && let Some(idx) = ctx.find_ready_value_index(*type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
                && let Some(db) = ctx.open_index_ro(idx.id)?
            {
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
                if !value::has_long_keys(ctx.txn, db)? && !value::has_unordered_keys(ctx.txn, db)? {
                    let mut cur = ctx.txn.cursor(db)?;
                    let min_v = match cur.seek_ge(value::RANGE_MAIN.0)? {
                        Some((k, _)) => match k
                            .strip_prefix(&[value::TAG_MAIN])
                            .and_then(|r| r.len().checked_sub(8).map(|n| &r[..n]))
                        {
                            Some(payload) if !payload.is_empty() => value::decode_compound_column(payload, 0, hint)?,
                            _ => None,
                        },
                        None => None,
                    };
                    let max_v = if min_v.is_some() {
                        let last = match cur.seek_ge(value::RANGE_MAIN.1)? {
                            Some(_) => cur.prev()?,
                            None => cur.last()?,
                        };
                        match last {
                            Some((k, _)) => match k
                                .strip_prefix(&[value::TAG_MAIN])
                                .and_then(|r| r.len().checked_sub(8).map(|n| &r[..n]))
                            {
                                Some(payload) if !payload.is_empty() => {
                                    value::decode_compound_column(payload, 0, hint)?
                                }
                                _ => None,
                            },
                            None => None,
                        }
                    } else {
                        None
                    };
                    ctx.explain.pushed_filters.push("CoveringMinMax".to_string());
                    ctx.explain.rows_returned = 1;
                    return Ok(QueryResult::MinMax { min: min_v, max: max_v });
                }
            }

            let mut stream = eval_stream(ctx, input, None)?;
            let mut batch = KeyBatch::default();
            let mut min_v: Option<CanonicalValue> = None;
            let mut max_v: Option<CanonicalValue> = None;
            let mut fmask = FieldMask::empty();
            fmask.insert(*field);
            while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                for i in 0..batch.len as usize {
                    let ek = batch.keys[i];
                    ctx.recorder.record_point_entity(ek, &fmask);
                    if let Some(Some(val)) = ctx.read_field(ek, *field)?
                        && !matches!(val, CanonicalValue::Null)
                    {
                        if min_v.as_ref().is_none_or(|cur| compare_values_total(&val, cur) == Ordering::Less) {
                            min_v = Some(val.clone());
                        }
                        if max_v.as_ref().is_none_or(|cur| compare_values_total(&val, cur) == Ordering::Greater) {
                            max_v = Some(val);
                        }
                    }
                }
            }
            ctx.explain.rows_returned = 1;
            Ok(QueryResult::MinMax { min: min_v, max: max_v })
        }
        TerminalSpec::GroupBy { field, counts_only } => {
            // Covering single-field `Value` index GroupBy(counts_only) pushdown (zero entity/bucket reads!).
            if *counts_only
                && !ctx.force_unoptimized
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
                && let Some(tdef) = ctx.schema.type_by_id(*type_id)
                && let Some(fdef) = tdef.field_by_id(*field)
                && let Some(hint) = field_decode_hint(&fdef.kind)
                && let Some(idx) = ctx.find_ready_value_index(*type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
                && let Some(db) = ctx.open_index_ro(idx.id)?
            {
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
                if !value::has_long_keys(ctx.txn, db)? && !value::has_unordered_keys(ctx.txn, db)? {
                    ctx.check_cancel()?;
                    let mut counts: Vec<(CanonicalValue, u64)> = Vec::new();
                    let without_n = value::count_without_keys(ctx.txn, db)?;
                    if without_n > 0 {
                        ctx.charge_heap(64)?;
                        counts.push((CanonicalValue::Null, without_n));
                    }
                    let cancel = ctx.budgets.cancel;
                    let mut heap_used = ctx.heap_used;
                    let max_heap = ctx.budgets.max_heap_bytes;
                    value::for_each_range_header(
                        ctx.txn,
                        db,
                        value::RANGE_MAIN.0,
                        value::RANGE_MAIN.1,
                        |payload, n| {
                            if let Some(flag) = cancel
                                && flag.load(AtomicOrd::Relaxed)
                            {
                                return Err(ElmdbError::new(ErrorCode::Cancelled, "query cancelled"));
                            }
                            if let Some(val) = value::decode_compound_column(payload, 0, hint)? {
                                heap_used = heap_used.saturating_add(48 + estimate_value_bytes(&val));
                                if heap_used > max_heap {
                                    return Err(ElmdbError::new(
                                        ErrorCode::ResourceLimit,
                                        format!("query exceeded heap budget ({max_heap} B)"),
                                    ));
                                }
                                counts.push((val, n));
                            }
                            Ok(())
                        },
                    )?;
                    ctx.heap_used = heap_used;
                    counts.sort_by(|a, b| compare_values_total(&a.0, &b.0));
                    ctx.explain.pushed_filters.push("CoveringGroupBy".to_string());
                    ctx.explain.rows_returned = counts.len() as u64;
                    return Ok(QueryResult::GroupCounts(counts));
                }
            }

            let mut stream = eval_stream(ctx, input, None)?;
            let mut batch = KeyBatch::default();
            let mut fmask = FieldMask::empty();
            fmask.insert(*field);
            if *counts_only {
                let mut counts_map: FxHashMap<Vec<u8>, (CanonicalValue, u64)> = FxHashMap::default();
                while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                    for i in 0..batch.len as usize {
                        let ek = batch.keys[i];
                        ctx.recorder.record_point_entity(ek, &fmask);
                        let key_val = ctx.read_field(ek, *field)?.flatten().unwrap_or(CanonicalValue::Null);
                        let gkey = canonical_group_key(&key_val);
                        if let Some((_, c)) = counts_map.get_mut(&gkey) {
                            *c += 1;
                        } else {
                            ctx.charge_heap(48 + gkey.len() + estimate_value_bytes(&key_val))?;
                            counts_map.insert(gkey, (key_val, 1));
                        }
                    }
                }
                let mut counts: Vec<(CanonicalValue, u64)> = counts_map.into_values().collect();
                counts.sort_by(|a, b| compare_values_total(&a.0, &b.0));
                ctx.explain.rows_returned = counts.len() as u64;
                Ok(QueryResult::GroupCounts(counts))
            } else {
                let mut groups_map: FxHashMap<Vec<u8>, (CanonicalValue, Vec<EntityKey>)> = FxHashMap::default();
                while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                    for i in 0..batch.len as usize {
                        let ek = batch.keys[i];
                        ctx.recorder.record_point_entity(ek, &fmask);
                        let key_val = ctx.read_field(ek, *field)?.flatten().unwrap_or(CanonicalValue::Null);
                        let gkey = canonical_group_key(&key_val);
                        if let Some((_, members)) = groups_map.get_mut(&gkey) {
                            ctx.charge_heap(8)?;
                            members.push(ek);
                        } else {
                            ctx.charge_heap(64 + gkey.len() + estimate_value_bytes(&key_val))?;
                            groups_map.insert(gkey, (key_val, vec![ek]));
                        }
                    }
                }
                let mut groups: Vec<(CanonicalValue, Vec<EntityKey>)> = groups_map.into_values().collect();
                groups.sort_by(|a, b| compare_values_total(&a.0, &b.0));
                ctx.explain.rows_returned = groups.len() as u64;
                Ok(QueryResult::Groups(groups))
            }
        }
        TerminalSpec::Degrees { rel_kinds, dir } => {
            let include_trashed = source_includes_trashed(input);
            let mut stream = eval_stream(ctx, input, None)?;
            let mut batch = KeyBatch::default();
            let mut out = Vec::new();
            let txn = ctx.txn;
            let dbs = ctx.dbs;
            let mut adj_cur = txn.cursor(dbs.adj)?;
            while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                for i in 0..batch.len as usize {
                    let ek = batch.keys[i];
                    if !is_entity_visible(ctx, ek, include_trashed)? {
                        continue;
                    }
                    ctx.recorder.record_edge_adj(ek, rel_kinds, *dir);
                    let mut deg = 0u64;
                    if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                        elmdb_engine::visit_adj_out_with_cursor(&mut adj_cur, ek, rel_kinds, |dst, _, _| {
                            if is_entity_visible(ctx, dst, include_trashed)? {
                                deg += 1;
                            }
                            Ok(())
                        })?;
                    }
                    if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                        elmdb_engine::visit_adj_in_with_cursor(&mut adj_cur, ek, rel_kinds, |src, _, _| {
                            if is_entity_visible(ctx, src, include_trashed)? {
                                deg += 1;
                            }
                            Ok(())
                        })?;
                    }
                    ctx.charge_heap(16)?;
                    out.push((ek, deg));
                }
            }
            ctx.explain.rows_returned = out.len() as u64;
            Ok(QueryResult::Degrees(out))
        }
    }
}

fn collect_all_pairs<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    mut stream: StreamOp,
    demand: u16,
) -> Result<Vec<(EntityKey, f64)>> {
    let mut batch = KeyBatch::default();
    let mut out = Vec::new();
    while stream.next_batch(ctx, demand, &mut batch)? {
        ctx.charge_heap((batch.len as usize) * 16)?;
        for i in 0..batch.len as usize {
            out.push((batch.keys[i], batch.scores[i]));
        }
    }
    Ok(out)
}

/// Evaluates any stream-producing `LogicalNode` into a pull-based `StreamOp` with optional
/// `limit_hint` enabling Top-K, BMW, HNSW, reverse index order, and `demand=1` early stop pushdowns!
fn eval_stream<R: KvRead>(ctx: &mut ExecCtx<'_, R>, node: &LogicalNode, limit_hint: Option<u64>) -> Result<StreamOp> {
    ctx.check_cancel()?;
    match node {
        LogicalNode::Source(src) => eval_source(ctx, src, limit_hint),
        LogicalNode::Filter { input, expr } => eval_filter(ctx, input, expr, limit_hint),
        LogicalNode::Score { input, spec } => eval_score(ctx, input, spec, limit_hint),
        LogicalNode::Traverse { input, spec } => eval_traverse(ctx, input, spec),
        LogicalNode::Distinct { input } => {
            let stream = eval_stream(ctx, input, None)?;
            let op = StreamOp::Distinct {
                input: Box::new(stream),
                seen: FxHashSet::default(),
                in_batch: Box::default(),
                in_pos: 0,
            };
            Ok(op.with_limit(limit_hint))
        }
        LogicalNode::OrderSlice { input, order, after, limit } => {
            eval_order_slice(ctx, input, order, after.as_ref(), *limit)
        }
        LogicalNode::GraphAnalyze { .. } | LogicalNode::Terminal { .. } => {
            Err(ElmdbError::new(ErrorCode::InvalidArgument, "unexpected terminal/graph node inside stream"))
        }
    }
}

fn eval_source<R: KvRead>(ctx: &mut ExecCtx<'_, R>, src: &SourceSpec, limit_hint: Option<u64>) -> Result<StreamOp> {
    if limit_hint == Some(0) {
        return Ok(StreamOp::empty());
    }
    match src {
        SourceSpec::Type { type_id, include_trashed } => {
            ctx.recorder.record_type_scan(*type_id);
            let op = StreamOp::TypeScan {
                type_id: *type_id,
                include_trashed: *include_trashed,
                after: None,
                pending: Vec::new(),
                pending_pos: 0,
                done: false,
            };
            Ok(op.with_limit(limit_hint))
        }
        SourceSpec::Types { type_ids, include_trashed } => {
            let mut uniq_types: Vec<TypeId> = type_ids.clone();
            uniq_types.sort_unstable();
            uniq_types.dedup();
            let mut legs = Vec::with_capacity(uniq_types.len());
            for tid in uniq_types {
                ctx.recorder.record_type_scan(tid);
                legs.push(TypeMergeLeg { type_id: tid, after: None, pending: Vec::new(), pending_pos: 0, done: false });
            }
            let op = StreamOp::TypesMerge { legs, include_trashed: *include_trashed, last_emitted: None };
            Ok(op.with_limit(limit_hint))
        }
        SourceSpec::AllEntities { include_trashed } => {
            ctx.recorder.record_all_entities();
            let op = StreamOp::AllEntities { include_trashed: *include_trashed, after_key: None, done: false };
            Ok(op.with_limit(limit_hint))
        }
        SourceSpec::LiteralKeys(keys) => {
            let cap = limit_hint.unwrap_or(u64::MAX).min(usize::MAX as u64) as usize;
            let mut out = Vec::new();
            let empty_mask = FieldMask::empty();
            for &ek in keys {
                ctx.check_cancel()?;
                // Record existence dependency even when absent so creating/destroying `ek` invalidates watches!
                ctx.recorder.record_point_entity(ek, &empty_mask);
                let exists = if ctx.row_cache.contains_key(&ek) || ctx.raw_row_cache.contains_key(&ek) {
                    true
                } else if let Some(raw) = ctx.txn.get(ctx.dbs.entities, &ek.to_ne_bytes())? {
                    ctx.cache_raw_row(ek, raw);
                    true
                } else {
                    false
                };
                if exists {
                    ctx.charge_heap(16)?;
                    out.push((ek, 0.0));
                    if out.len() >= cap {
                        break;
                    }
                }
            }
            Ok(StreamOp::from_vec(out))
        }
    }
}

/// Estimates selectivity/cardinality for a single pushdown conjunct in O(1) using `count_eq` /
/// bounded 16-key range probes, enabling rarest-first `AND` execution and early empty short-circuit.
fn estimate_conjunct_cost<R: KvRead>(ctx: &ExecCtx<'_, R>, type_id: TypeId, expr: &FilterExpr) -> Result<u64> {
    match expr {
        FilterExpr::Eq(field, CanonicalValue::Null) | FilterExpr::IsNull(field) => {
            if let Some(idx) = ctx.find_ready_value_index(type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
                && let Some(db) = ctx.open_index_ro(idx.id)?
            {
                return value::count_without_keys(ctx.txn, db);
            }
            Ok(u64::MAX / 2)
        }
        FilterExpr::Eq(field, val) => {
            if let Some(idx) = ctx.find_ready_value_index(type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
                && matches!(value::encode_compound_values(&[val]), ValueKeyClass::Indexed(_))
                && let Some(db) = ctx.open_index_ro(idx.id)?
            {
                return value::count_eq(ctx.txn, db, &[val]);
            }
            Ok(u64::MAX / 4)
        }
        FilterExpr::In(field, vals) => {
            if vals.is_empty() {
                return Ok(0);
            }
            if let Some(idx) = ctx.find_ready_value_index(type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
                && let Some(db) = ctx.open_index_ro(idx.id)?
            {
                let mut sum = 0u64;
                for v in vals {
                    if matches!(value::encode_compound_values(&[v]), ValueKeyClass::Indexed(_)) {
                        sum = sum.saturating_add(value::count_eq(ctx.txn, db, &[v])?);
                    } else {
                        return Ok(u64::MAX / 4);
                    }
                }
                if value::has_long_keys(ctx.txn, db)? {
                    sum = sum.saturating_add(16);
                }
                return Ok(sum);
            }
            Ok(u64::MAX / 4)
        }
        FilterExpr::Range { field, low, high } if low.is_some() || high.is_some() => {
            if let Some(idx) = ctx.find_ready_value_index(type_id, *field)?
                && let Some(db) = ctx.open_index_ro(idx.id)?
                && let value::CompoundBounds::Range(lo, hi) = value::compute_compound_bounds(
                    &[],
                    value::TrailingBound::Range {
                        low: low.as_ref().map(|(v, i)| (v, *i)),
                        high: high.as_ref().map(|(v, i)| (v, *i)),
                    },
                )
            {
                let (seen, exact) = value::probe_range_cardinality(ctx.txn, db, &lo, &hi, 16)?;
                return Ok(if exact { seen } else { seen.saturating_mul(8).max(256) });
            }
            Ok(u64::MAX / 3)
        }
        FilterExpr::StartsWith(field, prefix) => {
            if let Some(idx) = ctx.find_ready_value_index(type_id, *field)?
                && let Some(db) = ctx.open_index_ro(idx.id)?
                && let value::CompoundBounds::Range(lo, hi) =
                    value::compute_compound_bounds(&[], value::TrailingBound::StartsWith(prefix.as_str()))
            {
                let (seen, exact) = value::probe_range_cardinality(ctx.txn, db, &lo, &hi, 16)?;
                return Ok(if exact { seen } else { seen.saturating_mul(8).max(256) });
            }
            Ok(u64::MAX / 3)
        }
        FilterExpr::HasLink { target: Some(_), .. } => Ok(64),
        FilterExpr::Contains(_, _) | FilterExpr::Regex(_, _) => Ok(512),
        _ => Ok(u64::MAX / 2),
    }
}

fn eval_filter<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    expr: &FilterExpr,
    limit_hint: Option<u64>,
) -> Result<StreamOp> {
    // Attempt compound/single Value index, Trigram, or HasLink pushdown when sitting directly above
    // a live single-type Source!
    if !ctx.force_unoptimized
        && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
    {
        let mut conjuncts = Vec::new();
        flatten_and(expr, &mut conjuncts);

        // Fast path A: Compound (or single-column) `Value` index match covering a full equality
        // prefix (exact ascending `EntityKey` order!) or driving `limit_hint == Some(1)` (`Exists`).
        if let Some(m) = ctx.find_best_compound_value_index(*type_id, &conjuncts, None)?
            && let Some(db) = ctx.open_index_ro(m.index_id)?
        {
            let is_exact_key_order = m.eq_conjuncts.len() == m.index_fields.len();
            let all_consumed = m.covers_all_conjuncts(conjuncts.len());

            // Pure pull-based `ValueIndexChunkCursor` streaming (zero full-posting materialization!)
            // when no aux spillover exists AND either:
            // - keys are already in exact ascending `EntityKey` order (single posting list!), OR
            // - caller only wants 1 key (`Exists` early stop!).
            if (is_exact_key_order || limit_hint == Some(1))
                && (all_consumed || m.bound_cols() >= 2)
                && !index_has_aux_spillover(ctx, db, &m)?
            {
                let Some((start_inc, end_exc)) = m.byte_range.clone() else {
                    ctx.recorder.record_subdb_range(m.index_id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
                    ctx.explain.pushed_filters.push(format!("CompoundEmpty({})", m.index_name));
                    return Ok(StreamOp::empty());
                };
                if m.index_fields.len() == 1
                    && m.eq_conjuncts.len() == 1
                    && m.trailing_conjunct.is_none()
                    && let FilterExpr::Eq(_, val) = &conjuncts[m.eq_conjuncts[0]]
                {
                    ctx.recorder.record_indexed_eq(m.index_id, hash_canonical_value(val));
                } else {
                    ctx.recorder.record_subdb_range(m.index_id, &start_inc, &end_exc);
                }
                ctx.explain.pushed_filters.push(format!("ValueStream({})", m.index_name));
                let is_covering = ctx.schema.index_by_id(m.index_id).is_some_and(index_is_covering);
                let mut stream = StreamOp::ValueIndex {
                    db,
                    cursor: Box::new(ValueIndexChunkCursor::new(start_inc, end_exc, false)),
                    tmp: Vec::with_capacity(BATCH_SIZE),
                    is_covering,
                    order_col: None,
                };
                if !all_consumed {
                    let mut residual = Vec::new();
                    for (ci, c) in conjuncts.into_iter().enumerate() {
                        if !m.eq_conjuncts.contains(&ci) && m.trailing_conjunct != Some(ci) {
                            residual.push(c);
                        }
                    }
                    ctx.explain.residual_filters += residual.len();
                    let res_expr =
                        if residual.len() == 1 { residual.pop().unwrap() } else { FilterExpr::And(residual) };
                    stream = StreamOp::Filter {
                        input: Box::new(stream),
                        expr: res_expr,
                        include_trashed: false,
                        in_batch: Box::default(),
                        in_pos: 0,
                    };
                }
                return Ok(stream.with_limit(limit_hint));
            }
        }

        // General path B: Compound index + cardinality-ordered multi-index Leapfrog intersection!
        // First try to consume >= 2 conjuncts with a single compound index scan.
        let mut consumed = vec![false; conjuncts.len()];
        let mut index_lists: Vec<Vec<EntityKey>> = Vec::new();
        let mut residual: Vec<FilterExpr> = Vec::new();

        if let Some(m) = ctx.find_best_compound_value_index(*type_id, &conjuncts, None)?
            && m.bound_cols() >= 2
            && let Some(db) = ctx.open_index_ro(m.index_id)?
        {
            let has_aux = index_has_aux_spillover(ctx, db, &m)?;
            let mut keys = match m.byte_range.clone() {
                None => {
                    ctx.recorder.record_subdb_range(m.index_id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
                    Vec::new()
                }
                Some((start_inc, end_exc)) => {
                    ctx.recorder.record_subdb_range(m.index_id, &start_inc, &end_exc);
                    let is_covering = ctx.schema.index_by_id(m.index_id).is_some_and(index_is_covering);
                    let mut cur = ValueIndexChunkCursor::new(start_inc, end_exc, false);
                    let mut acc = Vec::new();
                    let mut chunk = Vec::with_capacity(BATCH_SIZE);
                    loop {
                        ctx.check_cancel()?;
                        chunk.clear();
                        let n = if ctx.collect_ext_ids {
                            cur.next_keys_with_ext_ids(ctx.txn, db, BATCH_SIZE, is_covering, &mut chunk)?
                        } else {
                            let mut ks = Vec::with_capacity(BATCH_SIZE);
                            let n = cur.next_keys(ctx.txn, db, BATCH_SIZE, &mut ks)?;
                            for ek in ks {
                                chunk.push((ek, None));
                            }
                            n
                        };
                        if n == 0 {
                            break;
                        }
                        ctx.charge_heap(n.saturating_mul(8))?;
                        for (ek, ext_id) in chunk.drain(..) {
                            ctx.record_resolved_ext_id(ek, ext_id);
                            acc.push(ek);
                        }
                    }
                    acc
                }
            };
            if has_aux {
                ctx.check_cancel()?;
                let long_ks = value::scan_long_keys(ctx.txn, db)?;
                ctx.charge_heap(long_ks.len().saturating_mul(8))?;
                keys.extend(long_ks);
                if !m.binds_all_columns() {
                    ctx.check_cancel()?;
                    let without_ks = value::scan_without_keys(ctx.txn, db)?;
                    ctx.charge_heap(without_ks.len().saturating_mul(8))?;
                    keys.extend(without_ks);
                    ctx.check_cancel()?;
                    let unordered_ks = value::scan_unordered_keys(ctx.txn, db)?;
                    ctx.charge_heap(unordered_ks.len().saturating_mul(8))?;
                    keys.extend(unordered_ks);
                }
            }
            ctx.explain.pushed_filters.push(format!("CompoundValue({})", m.index_name));
            for &ci in &m.eq_conjuncts {
                consumed[ci] = true;
                if has_aux {
                    residual.push(conjuncts[ci].clone());
                }
            }
            if let Some(ti) = m.trailing_conjunct {
                consumed[ti] = true;
                if has_aux {
                    residual.push(conjuncts[ti].clone());
                }
            }
            if keys.is_empty() {
                return Ok(StreamOp::empty());
            }
            index_lists.push(keys);
        }

        // Order remaining conjuncts by O(1) estimated cardinality ascending (rarest first!).
        let mut remaining_indices: Vec<(u64, usize)> = Vec::new();
        for (ci, c) in conjuncts.iter().enumerate() {
            if !consumed[ci] {
                let est = estimate_conjunct_cost(ctx, *type_id, c)?;
                remaining_indices.push((est, ci));
            }
        }
        remaining_indices.sort_by_key(|&(est, ci)| (est, ci));

        for (est, ci) in remaining_indices {
            ctx.check_cancel()?;
            let c = &conjuncts[ci];
            // If we already have a small candidate list (<= 64 keys) and the next conjunct's
            // estimated posting size is much larger (> 512), skip the secondary index scan and
            // evaluate it as a fast residual predicate on the tiny candidate set!
            if let Some(min_existing) = index_lists.iter().map(Vec::len).min()
                && min_existing <= 64
                // mutant-skip: replace > with >= in eval_filter
                // Heuristic threshold (`512` vs `513`) choosing residual evaluation over secondary index scan; output is identical.
                && est > 512
            {
                residual.push(c.clone());
                continue;
            }
            if let Some((keys, needs_residual, label)) = try_pushdown_conjunct(ctx, *type_id, c)? {
                ctx.explain.pushed_filters.push(label);
                if keys.is_empty() {
                    return Ok(StreamOp::empty());
                }
                ctx.charge_heap(keys.len().saturating_mul(8))?;
                index_lists.push(keys);
                if needs_residual {
                    residual.push(c.clone());
                }
            } else {
                residual.push(c.clone());
            }
        }

        if !index_lists.is_empty() {
            ctx.check_cancel()?;
            let candidates = leapfrog_intersect(index_lists);
            ctx.explain.residual_filters += residual.len();
            if candidates.is_empty() {
                return Ok(StreamOp::empty());
            }
            let pairs: Vec<(EntityKey, f64)> = candidates.into_iter().map(|k| (k, 0.0)).collect();
            let base = StreamOp::from_vec(pairs);
            if residual.is_empty() {
                return Ok(base.with_limit(limit_hint));
            }
            let res_expr = if residual.len() == 1 { residual.pop().unwrap() } else { FilterExpr::And(residual) };
            let filtered = StreamOp::Filter {
                input: Box::new(base),
                expr: res_expr,
                include_trashed: false,
                in_batch: Box::default(),
                in_pos: 0,
            };
            return Ok(filtered.with_limit(limit_hint));
        }
    }

    // Pipelined fallback: pull lazily from input stream and apply predicate per batch!
    let include_trashed = source_includes_trashed(input);
    let input_stream = eval_stream(ctx, input, None)?;
    ctx.explain.residual_filters += 1;
    let filtered = StreamOp::Filter {
        input: Box::new(input_stream),
        expr: expr.clone(),
        include_trashed,
        in_batch: Box::default(),
        in_pos: 0,
    };
    Ok(filtered.with_limit(limit_hint))
}

/// Attempts to push one `And` conjunct into a Ready Value index, Trigram index, or smaller-side `HasLink` adjacency!
/// Returns `Some((candidate_keys, needs_residual_verification, explain_label))`.
fn try_pushdown_conjunct<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    type_id: TypeId,
    conjunct: &FilterExpr,
) -> Result<Option<(Vec<EntityKey>, bool, String)>> {
    match conjunct {
        FilterExpr::IsNull(field) | FilterExpr::Eq(field, CanonicalValue::Null) => {
            let Some(idx) = ctx.find_ready_value_index_cached(type_id, *field)? else {
                return Ok(None);
            };
            if !matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1) {
                return Ok(None);
            }
            let Some(db) = ctx.open_index_ro(idx.id)? else {
                return Ok(None);
            };
            ctx.recorder.record_subdb_range(idx.id, value::RANGE_WITHOUT.0, value::RANGE_WITHOUT.1);
            let keys = value::scan_without_keys(ctx.txn, db)?;
            Ok(Some((keys, false, format!("ValueIsNull({})", idx.name))))
        }
        FilterExpr::Eq(field, val) => {
            let Some(idx) = ctx.find_ready_value_index_cached(type_id, *field)? else {
                return Ok(None);
            };
            let Some(db) = ctx.open_index_ro(idx.id)? else {
                return Ok(None);
            };
            let is_single = matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1);
            let is_covering = index_is_covering(idx);
            match value::encode_compound_values(&[val]) {
                ValueKeyClass::Indexed(_) => {
                    let mut keys = if is_single {
                        ctx.recorder.record_indexed_eq(idx.id, hash_canonical_value(val));
                        if ctx.collect_ext_ids {
                            let pairs = value::lookup_eq_with_ext_ids(ctx.txn, db, &[val], is_covering)?;
                            let mut out = Vec::with_capacity(pairs.len());
                            for (ek, ext_id) in pairs {
                                ctx.record_resolved_ext_id(ek, ext_id);
                                out.push(ek);
                            }
                            out
                        } else {
                            value::lookup_eq(ctx.txn, db, &[val])?
                        }
                    } else {
                        // Compound index: record exact `[start_inc, end_exc)` prefix in TAG_MAIN plus aux partitions!
                        match value::compute_compound_bounds(&[val], value::TrailingBound::None) {
                            value::CompoundBounds::Range(start_inc, end_exc) => {
                                ctx.recorder.record_subdb_range(idx.id, &start_inc, &end_exc);
                            }
                            _ => {
                                ctx.recorder.record_subdb_range(idx.id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
                            }
                        }
                        if ctx.collect_ext_ids {
                            let pairs = value::scan_range_with_ext_ids(
                                ctx.txn,
                                db,
                                Some((&[val], true)),
                                Some((&[val], true)),
                                false,
                                None,
                                is_covering,
                            )?;
                            let mut out = Vec::with_capacity(pairs.len());
                            for (ek, ext_id) in pairs {
                                ctx.record_resolved_ext_id(ek, ext_id);
                                out.push(ek);
                            }
                            out
                        } else {
                            value::scan_range(ctx.txn, db, Some((&[val], true)), Some((&[val], true)), false, None)?
                        }
                    };
                    // On a single-field index, an `Indexed(_)` scalar can NEVER match a row in `TAG_LONG`
                    // (which only holds >448 B strings/dangling refs), so skip `TAG_LONG` completely!
                    let mut needs_residual = false;
                    if !is_single {
                        ctx.recorder.record_subdb_range(idx.id, value::RANGE_AUX_ALL.0, value::RANGE_AUX_ALL.1);
                        let before = keys.len();
                        keys.extend(value::scan_long_keys(ctx.txn, db)?);
                        keys.extend(value::scan_without_keys(ctx.txn, db)?);
                        keys.extend(value::scan_unordered_keys(ctx.txn, db)?);
                        if keys.len() != before {
                            needs_residual = true;
                        }
                    }
                    Ok(Some((keys, needs_residual, format!("ValueEq({})", idx.name))))
                }
                ValueKeyClass::Long => {
                    // Long string > 448 B lives in `TAG_LONG` (and for compound indexes, possibly TAG_WITHOUT/TAG_UNORDERED).
                    if is_single {
                        ctx.recorder.record_subdb_range(idx.id, value::RANGE_LONG.0, value::RANGE_LONG.1);
                    } else {
                        ctx.recorder.record_subdb_range(idx.id, value::RANGE_AUX_ALL.0, value::RANGE_AUX_ALL.1);
                    }
                    let mut keys = value::scan_long_keys(ctx.txn, db)?;
                    if !is_single {
                        keys.extend(value::scan_without_keys(ctx.txn, db)?);
                        keys.extend(value::scan_unordered_keys(ctx.txn, db)?);
                    }
                    Ok(Some((keys, true, format!("ValueLongEq({})", idx.name))))
                }
                _ => Ok(None),
            }
        }
        FilterExpr::In(field, vals) => {
            if vals.is_empty() {
                return Ok(Some((Vec::new(), false, "EmptyIn".into())));
            }
            if vals.iter().any(|v| {
                matches!(
                    v,
                    CanonicalValue::Null
                        | CanonicalValue::Object(_)
                        | CanonicalValue::Array(_)
                        | CanonicalValue::Bytes(_)
                )
            }) {
                return Ok(None);
            }
            let Some(idx) = ctx.find_ready_value_index_cached(type_id, *field)? else {
                return Ok(None);
            };
            let Some(db) = ctx.open_index_ro(idx.id)? else {
                return Ok(None);
            };
            let is_single = matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1);
            let is_covering = index_is_covering(idx);
            let mut keys = Vec::new();
            let mut has_long = false;
            for v in vals {
                match value::encode_compound_values(&[v]) {
                    ValueKeyClass::Indexed(_) => {
                        if is_single {
                            ctx.recorder.record_indexed_eq(idx.id, hash_canonical_value(v));
                            if ctx.collect_ext_ids {
                                for (ek, ext_id) in value::lookup_eq_with_ext_ids(ctx.txn, db, &[v], is_covering)? {
                                    ctx.record_resolved_ext_id(ek, ext_id);
                                    keys.push(ek);
                                }
                            } else {
                                keys.extend(value::lookup_eq(ctx.txn, db, &[v])?);
                            }
                        } else {
                            match value::compute_compound_bounds(&[v], value::TrailingBound::None) {
                                value::CompoundBounds::Range(start_inc, end_exc) => {
                                    ctx.recorder.record_subdb_range(idx.id, &start_inc, &end_exc);
                                }
                                _ => {
                                    ctx.recorder.record_subdb_range(idx.id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
                                }
                            }
                            if ctx.collect_ext_ids {
                                for (ek, ext_id) in value::scan_range_with_ext_ids(
                                    ctx.txn,
                                    db,
                                    Some((&[v], true)),
                                    Some((&[v], true)),
                                    false,
                                    None,
                                    is_covering,
                                )? {
                                    ctx.record_resolved_ext_id(ek, ext_id);
                                    keys.push(ek);
                                }
                            } else {
                                keys.extend(value::scan_range(
                                    ctx.txn,
                                    db,
                                    Some((&[v], true)),
                                    Some((&[v], true)),
                                    false,
                                    None,
                                )?);
                            }
                        }
                    }
                    ValueKeyClass::Long => has_long = true,
                    _ => return Ok(None),
                }
            }
            let mut needs_residual = has_long;
            if !is_single {
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_AUX_ALL.0, value::RANGE_AUX_ALL.1);
                let before = keys.len();
                keys.extend(value::scan_long_keys(ctx.txn, db)?);
                keys.extend(value::scan_without_keys(ctx.txn, db)?);
                keys.extend(value::scan_unordered_keys(ctx.txn, db)?);
                if keys.len() != before {
                    needs_residual = true;
                }
            } else if has_long {
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_LONG.0, value::RANGE_LONG.1);
                keys.extend(value::scan_long_keys(ctx.txn, db)?);
            }
            Ok(Some((keys, needs_residual, format!("ValueIn({})", idx.name))))
        }
        FilterExpr::Range { field, low, high } => {
            // Fully open range matches TAG_UNORDERED too; fall back to primary scan for soundness.
            if low.is_none() && high.is_none() {
                return Ok(None);
            }
            // Cross-type bounds (e.g. Int(5) .. String("z") on an Any field) can never satisfy both bounds!
            if let (Some((lv, _)), Some((hv, _))) = (low, high)
                && compare_values(lv, hv).is_none()
            {
                return Ok(Some((Vec::new(), false, "EmptyRange".into())));
            }
            let Some(idx) = ctx.find_ready_value_index_cached(type_id, *field)? else {
                return Ok(None);
            };
            let Some(db) = ctx.open_index_ro(idx.id)? else {
                return Ok(None);
            };
            let is_single = matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1);
            let l_arr;
            let h_arr;
            let lo = match low {
                Some((v, inc)) => {
                    if !matches!(value::encode_compound_values(&[v]), ValueKeyClass::Indexed(_)) {
                        return Ok(None);
                    }
                    l_arr = [v];
                    Some((l_arr.as_slice(), *inc))
                }
                None => None,
            };
            let hi = match high {
                Some((v, inc)) => {
                    if !matches!(value::encode_compound_values(&[v]), ValueKeyClass::Indexed(_)) {
                        return Ok(None);
                    }
                    h_arr = [v];
                    Some((h_arr.as_slice(), *inc))
                }
                None => None,
            };
            let bounds = value::compute_compound_bounds(
                &[],
                value::TrailingBound::Range {
                    low: low.as_ref().map(|(v, inc)| (v, *inc)),
                    high: high.as_ref().map(|(v, inc)| (v, *inc)),
                },
            );
            let is_covering = index_is_covering(idx);
            let mut keys = match bounds {
                value::CompoundBounds::Range(start_inc, end_exc) => {
                    ctx.recorder.record_subdb_range(idx.id, &start_inc, &end_exc);
                    if ctx.collect_ext_ids {
                        let pairs = value::scan_range_with_ext_ids(ctx.txn, db, lo, hi, false, None, is_covering)?;
                        let mut out = Vec::with_capacity(pairs.len());
                        for (ek, ext_id) in pairs {
                            ctx.record_resolved_ext_id(ek, ext_id);
                            out.push(ek);
                        }
                        out
                    } else {
                        value::scan_range(ctx.txn, db, lo, hi, false, None)?
                    }
                }
                value::CompoundBounds::Empty => Vec::new(),
                value::CompoundBounds::Unindexable => return Ok(None),
            };
            let need_long = !is_single
                || matches!(low, Some((CanonicalValue::String(_) | CanonicalValue::DanglingRef(_), _)))
                || matches!(high, Some((CanonicalValue::String(_) | CanonicalValue::DanglingRef(_), _)));
            let mut needs_residual = false;
            if need_long {
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_LONG.0, value::RANGE_LONG.1);
                let long_keys = value::scan_long_keys(ctx.txn, db)?;
                if !long_keys.is_empty() {
                    needs_residual = true;
                    keys.extend(long_keys);
                }
            }
            if !is_single {
                ctx.recorder.record_subdb_range(
                    idx.id,
                    value::RANGE_WITHOUT_AND_UNORDERED.0,
                    value::RANGE_WITHOUT_AND_UNORDERED.1,
                );
                let without_keys = value::scan_without_keys(ctx.txn, db)?;
                let unordered_keys = value::scan_unordered_keys(ctx.txn, db)?;
                if !without_keys.is_empty() || !unordered_keys.is_empty() {
                    needs_residual = true;
                    keys.extend(without_keys);
                    keys.extend(unordered_keys);
                }
            }
            Ok(Some((keys, needs_residual, format!("ValueRange({})", idx.name))))
        }
        FilterExpr::StartsWith(field, prefix) => {
            let Some(idx) = ctx.find_ready_value_index_cached(type_id, *field)? else {
                return Ok(None);
            };
            let Some(db) = ctx.open_index_ro(idx.id)? else {
                return Ok(None);
            };
            let is_single = matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1);
            let is_covering = index_is_covering(idx);
            let mut keys = match value::compute_compound_bounds(&[], value::TrailingBound::StartsWith(prefix)) {
                value::CompoundBounds::Range(start_inc, end_exc) => {
                    ctx.recorder.record_subdb_range(idx.id, &start_inc, &end_exc);
                    if ctx.collect_ext_ids {
                        let pairs = value::scan_prefix_string_with_ext_ids(ctx.txn, db, prefix, None, is_covering)?;
                        let mut out = Vec::with_capacity(pairs.len());
                        for (ek, ext_id) in pairs {
                            ctx.record_resolved_ext_id(ek, ext_id);
                            out.push(ek);
                        }
                        out
                    } else {
                        value::scan_prefix_string(ctx.txn, db, prefix, None)?
                    }
                }
                _ => Vec::new(),
            };
            ctx.recorder.record_subdb_range(idx.id, value::RANGE_LONG.0, value::RANGE_LONG.1);
            let long_keys = value::scan_long_keys(ctx.txn, db)?;
            let mut needs_residual = !long_keys.is_empty();
            keys.extend(long_keys);
            if !is_single {
                ctx.recorder.record_subdb_range(
                    idx.id,
                    value::RANGE_WITHOUT_AND_UNORDERED.0,
                    value::RANGE_WITHOUT_AND_UNORDERED.1,
                );
                let without_keys = value::scan_without_keys(ctx.txn, db)?;
                let unordered_keys = value::scan_unordered_keys(ctx.txn, db)?;
                if !without_keys.is_empty() || !unordered_keys.is_empty() {
                    needs_residual = true;
                    keys.extend(without_keys);
                    keys.extend(unordered_keys);
                }
            }
            Ok(Some((keys, needs_residual, format!("ValuePrefix({})", idx.name))))
        }
        FilterExpr::Contains(field, needle) => {
            let trigs = trigram::extract_trigrams(needle);
            if trigs.is_empty() {
                return Ok(None);
            }
            let Some(idx) = ctx.find_ready_trigram_index_cached(type_id, *field)? else {
                return Ok(None);
            };
            let Some(db) = ctx.open_index_ro(idx.id)? else {
                return Ok(None);
            };
            ctx.recorder.record_subdb_range(idx.id, trigram::RANGE_ALL.0, trigram::RANGE_ALL.1);
            let keys = trigram::intersect_trigrams(ctx.txn, db, &trigs)?;
            Ok(Some((keys, true, format!("TrigramContains({})", idx.name))))
        }
        FilterExpr::Regex(field, pattern) => {
            let trigs = extract_regex_trigrams(pattern);
            if trigs.is_empty() {
                return Ok(None);
            }
            let Some(idx) = ctx.find_ready_trigram_index_cached(type_id, *field)? else {
                return Ok(None);
            };
            let Some(db) = ctx.open_index_ro(idx.id)? else {
                return Ok(None);
            };
            ctx.recorder.record_subdb_range(idx.id, trigram::RANGE_ALL.0, trigram::RANGE_ALL.1);
            let keys = trigram::intersect_trigrams(ctx.txn, db, &trigs)?;
            Ok(Some((keys, true, format!("TrigramRegex({})", idx.name))))
        }
        FilterExpr::HasLink { rel_kinds, dir, target: Some(target_key) } => {
            // Drive-from-smaller-side for `HasLink { target: X }`: verify target is live & record dependency!
            if !is_entity_visible(ctx, *target_key, false)? {
                return Ok(Some((Vec::new(), false, "HasLinkDriveFromTarget".into())));
            }
            let rev_dir = match dir {
                EdgeDir::Out => EdgeDir::In,
                EdgeDir::In => EdgeDir::Out,
                EdgeDir::Both => EdgeDir::Both,
            };
            ctx.recorder.record_edge_adj(*target_key, rel_kinds, rev_dir);
            let empty_mask = FieldMask::empty();
            let mut linked = Vec::new();
            if matches!(rev_dir, EdgeDir::In | EdgeDir::Both) {
                for (src, _, _) in scan_adj_in_raw(ctx.txn, &ctx.dbs, *target_key, rel_kinds)? {
                    // Record liveness/trash dependency for EVERY adjacent neighbor inspected!
                    ctx.recorder.record_point_entity(src, &empty_mask);
                    if let Some((tid, trashed)) = ctx.read_header_meta(src)?
                        && tid == type_id
                        && !trashed
                    {
                        linked.push(src);
                    }
                }
            }
            if matches!(rev_dir, EdgeDir::Out | EdgeDir::Both) {
                for (dst, _, _) in scan_adj_out_raw(ctx.txn, &ctx.dbs, *target_key, rel_kinds)? {
                    ctx.recorder.record_point_entity(dst, &empty_mask);
                    if let Some((tid, trashed)) = ctx.read_header_meta(dst)?
                        && tid == type_id
                        && !trashed
                    {
                        linked.push(dst);
                    }
                }
            }
            Ok(Some((linked, false, "HasLinkDriveFromTarget".into())))
        }
        _ => Ok(None),
    }
}

/// Shared subject/neighbor visibility check used uniformly across edge and graph operators.
fn is_entity_visible<R: KvRead>(ctx: &mut ExecCtx<'_, R>, key: EntityKey, include_trashed: bool) -> Result<bool> {
    ctx.recorder.record_point_entity(key, &FieldMask::empty());
    let cached = if let Some(&entry) = ctx.visibility_cache.get(&key) {
        entry
    } else {
        let state = ctx.read_header_meta(key)?.map(|(_, trashed)| trashed);
        // mutant-skip: replace < with (==|>|<=) in is_entity_visible
        // Performance cache cap: bounded memoization over immutable snapshot visibility has no semantic effect.
        if ctx.visibility_cache.len() < 8_192 {
            ctx.visibility_cache.insert(key, state);
        }
        state
    };
    let Some(trashed) = cached else {
        return Ok(false);
    };
    Ok(include_trashed || !trashed)
}

enum LazyPackedRow<'a> {
    Unloaded,
    Missing,
    CachedHit(PackedRowLayout),
    Loaded { raw: KvBytes<'a>, layout: PackedRowLayout },
}

impl<'a> LazyPackedRow<'a> {
    fn load<'b, R: KvRead>(
        &'b mut self,
        txn: &'a R,
        entities_db: SubDbHandle,
        rows_scanned: &mut u64,
        key: EntityKey,
    ) -> Result<Option<PackedRowRef<'b>>> {
        match self {
            LazyPackedRow::Missing => Ok(None),
            LazyPackedRow::CachedHit(_) => unreachable!("CachedHit handled via raw_row_cache"),
            LazyPackedRow::Loaded { raw, layout } => Ok(Some(layout.bind(raw)?)),
            LazyPackedRow::Unloaded => match txn.get(entities_db, &key.to_ne_bytes())? {
                None => {
                    *self = LazyPackedRow::Missing;
                    Ok(None)
                }
                Some(raw) => {
                    // Validate and extract offsets ONCE; subsequent conjuncts re-bind in O(1).
                    let layout = PackedRowLayout::parse(&raw)?;
                    *rows_scanned += 1;
                    *self = LazyPackedRow::Loaded { raw, layout };
                    match self {
                        LazyPackedRow::Loaded { raw, layout } => Ok(Some(layout.bind(raw)?)),
                        _ => unreachable!(),
                    }
                }
            },
        }
    }
}

fn eval_predicate_field<'a, R: KvRead, T>(
    ctx: &mut ExecCtx<'a, R>,
    key: EntityKey,
    field: FieldId,
    lazy_row: &mut LazyPackedRow<'a>,
    eval: impl FnOnce(Option<ValueView<'_>>) -> Result<T>,
) -> Result<Option<T>> {
    let mut m = FieldMask::empty();
    m.insert(field);
    ctx.recorder.record_point_entity(key, &m);
    if let Some(cached) = ctx.row_cache.get(&key) {
        return Ok(Some(eval(cached.fields.get(&field).map(ValueView::Canon))?));
    }
    if let Some(raw) = ctx.raw_row_cache.get(&key) {
        let row_ref = match lazy_row {
            LazyPackedRow::CachedHit(layout) => layout.bind(raw)?,
            _ => {
                let layout = PackedRowLayout::parse(raw)?;
                ctx.explain.rows_scanned += 1;
                *lazy_row = LazyPackedRow::CachedHit(layout);
                match lazy_row {
                    LazyPackedRow::CachedHit(layout) => layout.bind(raw)?,
                    _ => unreachable!(),
                }
            }
        };
        let val_opt = row_ref.get_field_ref(field, |fid| Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(key, fid))?))?;
        let view = val_opt.as_ref().map(|d| match d {
            DecodedFieldRef::Borrowed(vr) => ValueView::Ref(*vr),
            DecodedFieldRef::Owned(cv) => ValueView::Canon(cv),
        });
        return Ok(Some(eval(view)?));
    }
    let Some(row_ref) = lazy_row.load(ctx.txn, ctx.dbs.entities, &mut ctx.explain.rows_scanned, key)? else {
        return Ok(None);
    };
    let val_opt = row_ref.get_field_ref(field, |fid| Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(key, fid))?))?;
    let view = val_opt.as_ref().map(|d| match d {
        DecodedFieldRef::Borrowed(vr) => ValueView::Ref(*vr),
        DecodedFieldRef::Owned(cv) => ValueView::Canon(cv),
    });
    Ok(Some(eval(view)?))
}

fn eval_predicate<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    key: EntityKey,
    expr: &FilterExpr,
    include_trashed: bool,
) -> Result<bool> {
    let mut lazy_row = LazyPackedRow::Unloaded;
    let passed = eval_predicate_with_row(ctx, key, expr, include_trashed, &mut lazy_row)?;
    if passed && let LazyPackedRow::Loaded { raw, .. } = lazy_row {
        ctx.cache_raw_row(key, raw);
    }
    Ok(passed)
}

fn eval_predicate_with_row<'a, R: KvRead>(
    ctx: &mut ExecCtx<'a, R>,
    key: EntityKey,
    expr: &FilterExpr,
    include_trashed: bool,
    lazy_row: &mut LazyPackedRow<'a>,
) -> Result<bool> {
    match expr {
        FilterExpr::Eq(field, target) => {
            Ok(eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| match val_opt {
                Some(v) => Ok(value_view_equal(v, target)),
                None => Ok(matches!(target, CanonicalValue::Null)),
            })?
            .unwrap_or(false))
        }
        FilterExpr::Ne(field, target) => {
            let eq = eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| match val_opt {
                Some(v) => Ok(value_view_equal(v, target)),
                None => Ok(matches!(target, CanonicalValue::Null)),
            })?
            .unwrap_or(false);
            Ok(!eq)
        }
        FilterExpr::In(field, targets) => Ok(eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| {
            let val = val_opt.unwrap_or(ValueView::Ref(ScalarRef::Null));
            Ok(targets.iter().any(|t| value_view_equal(val, t)))
        })?
        .unwrap_or(false)),
        FilterExpr::Range { field, low, high } => Ok(eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| {
            let Some(val) = val_opt else { return Ok(false) };
            if val.is_null() {
                return Ok(false);
            }
            if let Some((lb, inc)) = low {
                match compare_value_view(val, lb) {
                    Some(Ordering::Less) => return Ok(false),
                    Some(Ordering::Equal) if !inc => return Ok(false),
                    None => return Ok(false),
                    _ => {}
                }
            }
            if let Some((hb, inc)) = high {
                match compare_value_view(val, hb) {
                    Some(Ordering::Greater) => return Ok(false),
                    Some(Ordering::Equal) if !inc => return Ok(false),
                    None => return Ok(false),
                    _ => {}
                }
            }
            Ok(true)
        })?
        .unwrap_or(false)),
        FilterExpr::StartsWith(field, prefix) => Ok(eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| {
            Ok(val_opt.and_then(ValueView::as_str).is_some_and(|s| s.starts_with(prefix.as_str())))
        })?
        .unwrap_or(false)),
        FilterExpr::Contains(field, needle) => {
            let low_needle = trigram::fold_case(needle);
            Ok(eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| match val_opt {
                Some(ValueView::Ref(ScalarRef::String(s))) => Ok(trigram::fold_case(s).contains(&low_needle)),
                Some(ValueView::Canon(CanonicalValue::String(s))) => Ok(trigram::fold_case(s).contains(&low_needle)),
                Some(ValueView::Canon(CanonicalValue::Array(items))) => Ok(items
                    .iter()
                    .any(|it| matches!(it, CanonicalValue::String(s) if trigram::fold_case(s).contains(&low_needle)))),
                _ => Ok(false),
            })?
            .unwrap_or(false))
        }
        FilterExpr::Regex(field, pattern) => {
            let mut m = FieldMask::empty();
            m.insert(*field);
            ctx.recorder.record_point_entity(key, &m);
            let re = ctx.regex_cache.get(pattern).ok_or_else(|| {
                ElmdbError::new(ErrorCode::Internal, format!("missing precompiled regex '{pattern}'"))
            })?;
            let eval_re = |val_opt: Option<ValueView<'_>>| match val_opt {
                Some(ValueView::Ref(ScalarRef::String(s))) => re.is_match(s),
                Some(ValueView::Canon(CanonicalValue::String(s))) => re.is_match(s),
                Some(ValueView::Canon(CanonicalValue::Array(items))) => {
                    items.iter().any(|it| matches!(it, CanonicalValue::String(s) if re.is_match(s)))
                }
                _ => false,
            };
            if let Some(cached) = ctx.row_cache.get(&key) {
                return Ok(eval_re(cached.fields.get(field).map(ValueView::Canon)));
            }
            if let Some(raw) = ctx.raw_row_cache.get(&key) {
                let row_ref = match lazy_row {
                    LazyPackedRow::CachedHit(layout) => layout.bind(raw)?,
                    _ => {
                        let layout = PackedRowLayout::parse(raw)?;
                        ctx.explain.rows_scanned += 1;
                        *lazy_row = LazyPackedRow::CachedHit(layout);
                        match lazy_row {
                            LazyPackedRow::CachedHit(layout) => layout.bind(raw)?,
                            _ => unreachable!(),
                        }
                    }
                };
                let val_opt =
                    row_ref.get_field_ref(*field, |fid| Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(key, fid))?))?;
                let view = val_opt.as_ref().map(|d| match d {
                    DecodedFieldRef::Borrowed(sr) => ValueView::Ref(*sr),
                    DecodedFieldRef::Owned(cv) => ValueView::Canon(cv),
                });
                return Ok(eval_re(view));
            }
            let Some(row_ref) = lazy_row.load(ctx.txn, ctx.dbs.entities, &mut ctx.explain.rows_scanned, key)? else {
                return Ok(false);
            };
            let val_opt =
                row_ref.get_field_ref(*field, |fid| Ok(ctx.txn.get(ctx.dbs.blobs, &blob_key(key, fid))?))?;
            let view = val_opt.as_ref().map(|d| match d {
                DecodedFieldRef::Borrowed(sr) => ValueView::Ref(*sr),
                DecodedFieldRef::Owned(cv) => ValueView::Canon(cv),
            });
            Ok(eval_re(view))
        }
        FilterExpr::IsNull(field) => {
            Ok(eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| Ok(val_opt.is_none_or(ValueView::is_null)))?
                .unwrap_or(false))
        }
        FilterExpr::IsPresent(field) => {
            let is_null =
                eval_predicate_field(ctx, key, *field, lazy_row, |val_opt| Ok(val_opt.is_none_or(ValueView::is_null)))?
                    .unwrap_or(false);
            Ok(!is_null)
        }
        FilterExpr::HasLink { rel_kinds, dir, target } => {
            if !is_entity_visible(ctx, key, include_trashed)? {
                return Ok(false);
            }
            if let Some(t) = target
                && !is_entity_visible(ctx, *t, include_trashed)?
            {
                return Ok(false);
            }
            ctx.recorder.record_edge_adj(key, rel_kinds, *dir);
            if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                let edges = scan_adj_out_raw(ctx.txn, &ctx.dbs, key, rel_kinds)?;
                for (dst, _, _) in edges {
                    if target.is_none_or(|t| t == dst) && is_entity_visible(ctx, dst, include_trashed)? {
                        return Ok(true);
                    }
                }
            }
            if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                let edges = scan_adj_in_raw(ctx.txn, &ctx.dbs, key, rel_kinds)?;
                for (src, _, _) in edges {
                    if target.is_none_or(|t| t == src) && is_entity_visible(ctx, src, include_trashed)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        FilterExpr::And(parts) => {
            for p in parts {
                if !eval_predicate_with_row(ctx, key, p, include_trashed, lazy_row)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FilterExpr::Or(parts) => {
            for p in parts {
                if eval_predicate_with_row(ctx, key, p, include_trashed, lazy_row)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        FilterExpr::Not(inner) => Ok(!eval_predicate_with_row(ctx, key, inner, include_trashed, lazy_row)?),
    }
}

fn score_index_id(spec: &ScoreSpec) -> Option<IndexId> {
    match spec {
        ScoreSpec::Bm25f { index_id, .. }
        | ScoreSpec::VectorNear { index_id, .. }
        | ScoreSpec::VectorLike { index_id, .. }
        | ScoreSpec::RankIndex { index_id } => Some(*index_id),
        ScoreSpec::FuzzyLabel { .. } | ScoreSpec::RecencyDecay { .. } | ScoreSpec::Fuse { .. } => None,
    }
}

fn eval_score<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    spec: &ScoreSpec,
    limit_hint: Option<u64>,
) -> Result<StreamOp> {
    // Allow direct index-driven BMW/HNSW/Rank/FuzzyLabel ONLY when `input` is an unfiltered live
    // single-type Source AND the target index belongs to that exact `type_id` (preventing cross-type leaks!).
    let cand_set: Option<FxHashSet<EntityKey>> = match input {
        LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) if score_index_id(spec).is_some() => {
            let idx_id = score_index_id(spec).expect("checked");
            let def = ctx
                .schema
                .index_by_id(idx_id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index {}", idx_id.0)))?;
            if def.type_id != *type_id {
                return Ok(StreamOp::empty());
            }
            None
        }
        LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false })
            if !ctx.force_unoptimized
                && let ScoreSpec::FuzzyLabel { field, .. } = spec
                && ctx
                    .find_ready_value_index(*type_id, *field)?
                    .is_some_and(|idx| matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)) =>
        {
            None
        }
        _ => {
            let stream = eval_stream(ctx, input, None)?;
            let pairs = collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?;
            ctx.charge_heap(pairs.len().saturating_mul(16))?;
            Some(pairs.into_iter().map(|(k, _)| k).collect())
        }
    };

    let scored = eval_score_signal(ctx, input, spec, cand_set.as_ref(), limit_hint)?;
    Ok(StreamOp::from_vec(scored))
}

/// Computes the case-aware DFA guidance decision for `cur` (a UTF-8 key from a sorted `Value`
/// index) against a Levenshtein `dfa` built on `query.to_lowercase()`.
///
/// Sound for ALL Unicode strings (including mixed ASCII case and non-ASCII characters whose
/// `.to_lowercase()` changes byte length or maps to ASCII like `U+212A`): never skips any string
/// `s > cur` where `dfa.eval(&s.to_lowercase())` is `Distance::Exact(_)`.
fn guide_fuzzy_dfa_key(dfa: &DFA, max_ext_len: usize, cur: &str) -> GuidedAction {
    let cur_low = elmdb_projections::trigram::fold_case(cur);
    if let Distance::Exact(d) = dfa.eval(&cur_low) {
        return GuidedAction::Accept(1.0 / (1.0 + (d as f64)));
    }

    // Walk `cur` character-by-character recording `(byte_offset, dfa_state_before_char)`.
    let bytes = cur.as_bytes();
    let mut trace: Vec<(usize, u32)> = Vec::with_capacity(cur.len().min(64) + 1);
    let mut st = dfa.initial_state();
    let mut dead_step: Option<usize> = None;

    for (byte_idx, ch) in cur.char_indices() {
        trace.push((byte_idx, st));
        if ch.is_ascii() {
            let lb = (ch as u8).to_ascii_lowercase();
            st = dfa.transition(st, lb);
        } else {
            for lc in ch.to_lowercase() {
                let folded = if lc == 'ς' { 'σ' } else { lc };
                let mut utf8 = [0u8; 4];
                for &b in folded.encode_utf8(&mut utf8).as_bytes() {
                    st = dfa.transition(st, b);
                }
            }
        }
        if st == SINK_STATE {
            dead_step = Some(trace.len() - 1);
            break;
        }
    }

    // Helper: append minimal lexicographical viable suffix bytes from non-sink state `ns`.
    let extend_min_viable = |target: &mut Vec<u8>, mut ns: u32| {
        let mut steps = 0usize;
        while !matches!(dfa.distance(ns), Distance::Exact(_)) && steps < max_ext_len {
            let mut found = None;
            for b in 0x00u8..=0x7F {
                let next = dfa.transition(ns, b.to_ascii_lowercase());
                if next != SINK_STATE {
                    found = Some((b, next));
                    break;
                }
            }
            if let Some((b, next)) = found {
                target.push(b);
                ns = next;
                steps += 1;
            } else {
                // Only non-ASCII bytes (>= 0xC2) can advance from `ns`.
                target.push(0xC2);
                break;
            }
        }
    };

    // If `cur` itself did not reach `SINK_STATE`, some extension of `cur` could still match:
    // jump to the smallest viable extension of `cur` (which is strictly > `cur`).
    if dead_step.is_none() {
        let mut target = bytes.to_vec();
        extend_min_viable(&mut target, st);
        if target.len() > bytes.len() {
            return GuidedAction::SeekTo(target);
        }
        // `st` has no viable outgoing bytes -> backtrack from the last character of `cur`.
    }

    let start_backtrack = dead_step.unwrap_or_else(|| trace.len().saturating_sub(1));
    for step_idx in (0..=start_backtrack).rev() {
        if step_idx >= trace.len() {
            continue;
        }
        let (byte_idx, st_before) = trace[step_idx];
        let cur_b = bytes[byte_idx];
        // mutant-skip: replace < with <= in guide_fuzzy_dfa_key
        // `byte_idx` is always a UTF-8 char boundary, so `cur_b` is never `0x80` (a continuation byte).
        if cur_b < 0x80 {
            // Try strictly larger ASCII bytes first (`0x00..=0x7F < 0xC2`, so never skips non-ASCII).
            for b in cur_b.saturating_add(1)..=0x7F {
                let ns = dfa.transition(st_before, b.to_ascii_lowercase());
                if ns != SINK_STATE {
                    let mut target = bytes[..byte_idx].to_vec();
                    target.push(b);
                    extend_min_viable(&mut target, ns);
                    return GuidedAction::SeekTo(target);
                }
            }
            // No larger ASCII byte is viable from `st_before`; jump to `0xC2` (start of valid
            // non-ASCII UTF-8) so we skip the entire dead ASCII range while visiting any Unicode
            // keys sharing `bytes[..byte_idx]`.
            let mut target = bytes[..byte_idx].to_vec();
            target.push(0xC2);
            return GuidedAction::SeekTo(target);
        } else {
            // Already at a non-ASCII lead byte at `byte_idx`: if this char itself drove us to sink,
            // skip past all strings sharing `cur[..char_end]` by incrementing the last byte of this char!
            if dead_step == Some(step_idx) {
                let ch = cur[byte_idx..].chars().next().expect("valid char boundary");
                let char_end = byte_idx + ch.len_utf8();
                let mut target = bytes[..char_end].to_vec();
                while let Some(last) = target.pop() {
                    // mutant-skip: replace < with <= in guide_fuzzy_dfa_key
                    // Valid UTF-8 bytes are always <= 0xF4 < u8::MAX; guard prevents u8 overflow on arbitrary byte slices.
                    if last < u8::MAX {
                        target.push(last + 1);
                        return GuidedAction::SeekTo(target);
                    }
                }
                return GuidedAction::Stop;
            }
            return GuidedAction::Skip;
        }
    }

    GuidedAction::Stop
}

fn eval_score_signal<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    spec: &ScoreSpec,
    candidates: Option<&FxHashSet<EntityKey>>,
    limit_hint: Option<u64>,
) -> Result<Vec<(EntityKey, f64)>> {
    ctx.check_cancel()?;
    match spec {
        ScoreSpec::Bm25f { index_id, query, require_all, prefix, phrase, top_k } => {
            let def = ctx
                .schema
                .index_by_id(*index_id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index {}", index_id.0)))?;
            if !matches!(&def.kind, IndexKind::Text { .. }) {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    format!("index '{}' is not a Text index", def.name),
                ));
            }
            // Record dependency BEFORE checking empty/uninitialized sub-DB so watches fire when first docs arrive!
            ctx.recorder.record_subdb_range(def.id, text::RANGE_ALL.0, text::RANGE_ALL.1);
            if !ctx.is_index_ready(*index_id)? {
                return Err(ElmdbError::new(ErrorCode::IndexNotReady, "text index is not ready"));
            }
            let Some(db) = ctx.open_index_ro(*index_id)? else {
                return Ok(Vec::new());
            };
            let k = top_k.or_else(|| limit_hint.map(|l| l.min(usize::MAX as u64) as usize)).unwrap_or(usize::MAX);
            if k == 0 {
                return Ok(Vec::new());
            }
            let normalized_phrase: Option<Vec<(String, u32)>> =
                phrase.as_ref().map(|terms| text::analyze_phrase(terms));

            if let Some(phrase_terms) = normalized_phrase {
                if phrase_terms.iter().any(|(t, _)| t.len() > text::MAX_TERM_BYTES) {
                    // An oversized (>128 B) phrase token cannot exist in the inverted index;
                    // short-circuit before running any widening BM25F scan.
                    return Ok(Vec::new());
                }
                let (q_terms, q_had_oversized) = text::analyze_query_terms(query);
                if q_terms.is_empty() && q_had_oversized {
                    // Query contained only >128 B word(s) that cannot exist in the index;
                    // do not silently fall back to phrase-only search.
                    return Ok(Vec::new());
                }
                let query_is_empty = q_terms.is_empty();
                if query_is_empty && phrase_terms.is_empty() {
                    return Ok(Vec::new());
                }
                let phrase_query_owned: Option<String> = if query_is_empty {
                    Some(phrase_terms.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(" "))
                } else {
                    None
                };
                let effective_query = phrase_query_owned.as_deref().unwrap_or(query);
                let effective_require_all = if query_is_empty { true } else { *require_all };
                let effective_prefix = if query_is_empty { false } else { *prefix };

                // Single-pass BMW with inline zero-zstd `TAG_POS` phrase verification (zero widening retries!).
                ctx.check_cancel()?;
                let (hits, _) = text::search_bmw_full(
                    ctx.txn,
                    db,
                    effective_query,
                    k,
                    effective_require_all,
                    effective_prefix,
                    Some(&phrase_terms),
                    candidates,
                )?;
                ctx.charge_heap(hits.len().saturating_mul(16))?;
                Ok(hits.into_iter().map(|h| (h.key, h.score)).collect())
            } else {
                let (hits, _) = text::search_bmw_with_prefix(ctx.txn, db, query, k, *require_all, *prefix, candidates)?;
                ctx.charge_heap(hits.len().saturating_mul(16))?;
                Ok(hits.into_iter().map(|h| (h.key, h.score)).collect())
            }
        }
        ScoreSpec::VectorNear { index_id, vector, top_k } => {
            let def = ctx
                .schema
                .index_by_id(*index_id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index {}", index_id.0)))?;
            if !matches!(&def.kind, IndexKind::Vector { .. }) {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    format!("index '{}' is not a Vector index", def.name),
                ));
            }
            ctx.recorder.record_subdb_range(def.id, elmdb_vec::hnsw::RANGE_ALL.0, elmdb_vec::hnsw::RANGE_ALL.1);
            if !ctx.is_index_ready(*index_id)? {
                return Err(ElmdbError::new(ErrorCode::IndexNotReady, "vector index is not ready"));
            }
            let Some(db) = ctx.open_index_ro(*index_id)? else {
                return Ok(Vec::new());
            };
            // Do NOT clamp `top_k` by `limit_hint`: `search_near`'s HNSW beam width (`ef_eff` / `rerank_k`)
            // scales with `top_k`, so clamping Page 1 (`limit_hint = Some(L)`) while Page 2 has `limit_hint = None`
            // would widen the approximate search on Page 2 and silently drop higher-scoring hits across pages.
            let hits = search_near(
                ctx.txn,
                &ctx.dbs,
                def,
                db,
                vector,
                SearchNearOpts { top_k: *top_k, candidates, best_chunk_per_entity: true },
            )?;
            ctx.charge_heap(hits.len().saturating_mul(16))?;
            Ok(hits.into_iter().map(|h| (h.key, h.score as f64)).collect())
        }
        ScoreSpec::VectorLike { index_id, seed, top_k } => {
            let def = ctx
                .schema
                .index_by_id(*index_id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index {}", index_id.0)))?;
            if !matches!(&def.kind, IndexKind::Vector { .. }) {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    format!("index '{}' is not a Vector index", def.name),
                ));
            }
            ctx.recorder.record_subdb_range(def.id, elmdb_vec::hnsw::RANGE_ALL.0, elmdb_vec::hnsw::RANGE_ALL.1);
            if !ctx.is_index_ready(*index_id)? {
                return Err(ElmdbError::new(ErrorCode::IndexNotReady, "vector index is not ready"));
            }
            let Some(db) = ctx.open_index_ro(*index_id)? else {
                return Ok(Vec::new());
            };
            let hits = search_like(ctx.txn, &ctx.dbs, def, db, *seed, *top_k, candidates)?;
            ctx.charge_heap(hits.len().saturating_mul(16))?;
            Ok(hits.into_iter().map(|h| (h.key, h.score as f64)).collect())
        }
        ScoreSpec::RankIndex { index_id } => {
            let def = ctx
                .schema
                .index_by_id(*index_id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index {}", index_id.0)))?;
            if !matches!(&def.kind, IndexKind::Rank { .. }) {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    format!("index '{}' is not a Rank index", def.name),
                ));
            }
            ctx.recorder.record_subdb_range(def.id, rank::RANGE_ALL.0, rank::RANGE_ALL.1);
            if !ctx.is_index_ready(*index_id)? {
                return Err(ElmdbError::new(ErrorCode::IndexNotReady, "rank index is not ready"));
            }
            let Some(db) = ctx.open_index_ro(*index_id)? else {
                return Ok(Vec::new());
            };
            match candidates {
                None => {
                    let lim = limit_hint.map(|l| l.min(usize::MAX as u64) as usize);
                    let out = rank::scan_ranked(ctx.txn, db, false, lim)?;
                    ctx.charge_heap(out.len().saturating_mul(16))?;
                    Ok(out)
                }
                Some(allowed) => {
                    let mut out = Vec::with_capacity(allowed.len());
                    for &ek in allowed {
                        ctx.check_cancel()?;
                        if let Some(score) = rank::rank_of(ctx.txn, db, ek)? {
                            ctx.charge_heap(16)?;
                            out.push((ek, score));
                        }
                    }
                    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    if let Some(l) = limit_hint {
                        out.truncate(l.min(usize::MAX as u64) as usize);
                    }
                    Ok(out)
                }
            }
        }
        ScoreSpec::FuzzyLabel { field, query, max_distance } => {
            if *max_distance > 2 {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    format!("fuzzyLabel maxDistance must be 0, 1, or 2 (got {max_distance})"),
                ));
            }
            let dist_cap = *max_distance;
            let q_low = elmdb_projections::trigram::fold_case(query);
            // Bound DFA heap footprint against `ExecBudgets::max_heap_bytes` (each state is 1 KiB,
            // with worst-case state multipliers of ~2 / ~12 / ~68 per UTF-8 byte for d = 0 / 1 / 2;
            // multi-byte UTF-8 sequences fan out intermediate states by distinct leading bytes).
            let states_per_byte: usize = match dist_cap {
                0 => 2,
                1 => 12,
                _ => 68,
            };
            let mut mb_prefixes = [false; 64];
            for &b in q_low.as_bytes() {
                if b >= 0xC0 {
                    mb_prefixes[(b - 0xC0) as usize] = true;
                }
            }
            let distinct_mb = mb_prefixes.iter().filter(|&&seen| seen).count();
            let mb_factor = if distinct_mb == 0 { 1 } else { 2usize.saturating_add(distinct_mb) };
            let est_dfa_bytes = q_low
                .len()
                .saturating_add(1)
                .saturating_mul(states_per_byte)
                .saturating_mul(mb_factor)
                .saturating_mul(1024);
            ctx.charge_heap(est_dfa_bytes)?;
            let builder = cached_levenshtein_builder(dist_cap);
            let dfa = builder.build_dfa(&q_low);
            let actual_dfa_bytes = dfa.num_states().saturating_mul(1024);
            if actual_dfa_bytes > est_dfa_bytes {
                ctx.charge_heap(actual_dfa_bytes - est_dfa_bytes)?;
            }

            // Fast path: DFA-guided B+Tree seek over a Ready single-field `Value` index!
            // Skips entire dead subtrees in O(seeks) without touching primary entity rows (plus
            // exact `TAG_LONG` fallback for strings > 448 B).
            if !ctx.force_unoptimized
                && candidates.is_none_or(|c| c.len() > 256)
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
                && let Some(idx) = ctx.find_ready_value_index(*type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
                && let Some(db) = ctx.open_index_ro(idx.id)?
            {
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
                ctx.recorder.record_subdb_range(idx.id, value::RANGE_LONG.0, value::RANGE_LONG.1);
                let max_ext_len = q_low.len().saturating_add(3);
                let cancel = ctx.budgets.cancel;
                let mut hits = value::scan_string_keys_guided(ctx.txn, db, |s| {
                    if let Some(flag) = cancel
                        && flag.load(AtomicOrd::Relaxed)
                    {
                        return Err(ElmdbError::new(ErrorCode::Cancelled, "query cancelled"));
                    }
                    Ok(guide_fuzzy_dfa_key(&dfa, max_ext_len, s))
                })?;
                ctx.charge_heap(hits.len().saturating_mul(16))?;
                if let Some(allowed) = candidates {
                    hits.retain(|(ek, _)| allowed.contains(ek));
                }

                // Exact `TAG_LONG` fallback for strings > 448 B (typically empty -> O(1) seek check!).
                if value::has_long_keys(ctx.txn, db)? {
                    let mut fmask = FieldMask::empty();
                    fmask.insert(*field);
                    for ek in value::scan_long_keys(ctx.txn, db)? {
                        ctx.check_cancel()?;
                        if let Some(allowed) = candidates
                            && !allowed.contains(&ek)
                        {
                            continue;
                        }
                        ctx.recorder.record_point_entity(ek, &fmask);
                        if let Some(Some(CanonicalValue::String(s))) = ctx.read_field(ek, *field)? {
                            let cand_low = elmdb_projections::trigram::fold_case(&s);
                            if let Distance::Exact(d) = dfa.eval(&cand_low) {
                                ctx.charge_heap(16)?;
                                hits.push((ek, 1.0 / (1.0 + (d as f64))));
                            }
                        }
                    }
                }
                hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                ctx.explain.pushed_filters.push("GuidedFuzzyDfa".to_string());
                return Ok(hits);
            }

            let keys: Vec<EntityKey> = match candidates {
                Some(set) => set.iter().copied().collect(),
                None => {
                    let s = eval_stream(ctx, input, None)?;
                    collect_all_pairs(ctx, s, BATCH_SIZE as u16)?.into_iter().map(|(k, _)| k).collect()
                }
            };
            let mut fmask = FieldMask::empty();
            fmask.insert(*field);
            let mut out = Vec::new();
            for ek in keys {
                ctx.check_cancel()?;
                ctx.recorder.record_point_entity(ek, &fmask);
                if let Some(Some(CanonicalValue::String(s))) = ctx.read_field(ek, *field)? {
                    let cand_low = elmdb_projections::trigram::fold_case(&s);
                    match dfa.eval(&cand_low) {
                        Distance::Exact(d) => {
                            ctx.charge_heap(16)?;
                            let score = 1.0 / (1.0 + (d as f64));
                            out.push((ek, score));
                        }
                        Distance::AtLeast(_) => {}
                    }
                }
            }
            out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            Ok(out)
        }
        ScoreSpec::RecencyDecay { field, now_ms, half_life_ms } => {
            if !half_life_ms.is_finite() || *half_life_ms <= 0.0 {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "half_life_ms must be > 0"));
            }
            let keys: Vec<EntityKey> = match candidates {
                Some(set) => set.iter().copied().collect(),
                None => {
                    let s = eval_stream(ctx, input, None)?;
                    collect_all_pairs(ctx, s, BATCH_SIZE as u16)?.into_iter().map(|(k, _)| k).collect()
                }
            };
            let mut fmask = FieldMask::empty();
            fmask.insert(*field);
            let mut out = Vec::with_capacity(keys.len());
            for ek in keys {
                ctx.check_cancel()?;
                ctx.recorder.record_point_entity(ek, &fmask);
                if let Some(Some(ms)) = ctx.with_field_view(ek, *field, |val_opt| {
                    Ok(match val_opt {
                        Some(
                            ValueView::Ref(ScalarRef::Timestamp { ms, .. })
                            | ValueView::Canon(&CanonicalValue::Timestamp { ms, .. })
                            | ValueView::Ref(ScalarRef::Int(ms))
                            | ValueView::Canon(&CanonicalValue::Int(ms)),
                        ) => Some(ms),
                        _ => None,
                    })
                })? {
                    ctx.charge_heap(16)?;
                    let age = now_ms.saturating_sub(ms).max(0) as f64;
                    let score = libm::pow(0.5, age / *half_life_ms);
                    out.push((ek, score));
                }
            }
            out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            Ok(out)
        }
        ScoreSpec::Fuse { inputs, method } => {
            if inputs.is_empty() {
                return Ok(Vec::new());
            }
            for (_, weight) in inputs {
                if !weight.is_finite() || *weight < 0.0 {
                    return Err(ElmdbError::new(ErrorCode::InvalidArgument, "Fuse weight must be finite and >= 0"));
                }
            }
            let mut fused: FxHashMap<EntityKey, f64> = FxHashMap::default();
            match *method {
                FuseMethod::Rrf { k } => {
                    if !k.is_finite() || k <= 0.0 {
                        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "RRF k must be > 0"));
                    }
                    for (sub_spec, weight) in inputs {
                        ctx.check_cancel()?;
                        if *weight == 0.0 {
                            continue;
                        }
                        let mut sub_hits = eval_score_signal(ctx, input, sub_spec, candidates, None)?;
                        sub_hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                        for (rank_0, (ek, _)) in sub_hits.into_iter().enumerate() {
                            if rank_0 & 255 == 0 {
                                ctx.check_cancel()?;
                            }
                            let contrib = *weight / (k + (rank_0 as f64) + 1.0);
                            let prev_len = fused.len();
                            *fused.entry(ek).or_insert(0.0) += contrib;
                            if fused.len() > prev_len {
                                ctx.charge_heap(24)?;
                            }
                        }
                    }
                }
                FuseMethod::LinearNormalized => {
                    for (sub_spec, weight) in inputs {
                        ctx.check_cancel()?;
                        if *weight == 0.0 {
                            continue;
                        }
                        let sub_hits = eval_score_signal(ctx, input, sub_spec, candidates, None)?;
                        if sub_hits.is_empty() {
                            continue;
                        }
                        let mut min_s = f64::INFINITY;
                        let mut max_s = f64::NEG_INFINITY;
                        for &(_, s) in &sub_hits {
                            if s.is_finite() {
                                min_s = min_s.min(s);
                                max_s = max_s.max(s);
                            }
                        }
                        if !min_s.is_finite() || !max_s.is_finite() {
                            continue;
                        }
                        let span = max_s - min_s;
                        let overflow_span = !span.is_finite();
                        let half_min = min_s * 0.5;
                        let half_span = (max_s * 0.5) - half_min;
                        for (idx, (ek, s)) in sub_hits.into_iter().enumerate() {
                            if idx & 255 == 0 {
                                ctx.check_cancel()?;
                            }
                            if !s.is_finite() {
                                continue;
                            }
                            // Guard `max == min` (never divides by zero!) AND `max - min == Inf` overflow!
                            let norm = if min_s == max_s {
                                if s > 0.0 { 1.0 } else { 0.0 }
                            } else if overflow_span {
                                (((s * 0.5) - half_min) / half_span).clamp(0.0, 1.0)
                            } else {
                                ((s - min_s) / span).clamp(0.0, 1.0)
                            };
                            let prev_len = fused.len();
                            *fused.entry(ek).or_insert(0.0) += *weight * norm;
                            if fused.len() > prev_len {
                                ctx.charge_heap(24)?;
                            }
                        }
                    }
                }
            }
            let mut out: Vec<(EntityKey, f64)> = fused.into_iter().collect();
            out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            if let Some(lim) = limit_hint {
                out.truncate(lim.min(usize::MAX as u64) as usize);
            }
            Ok(out)
        }
    }
}

fn eval_traverse<R: KvRead>(ctx: &mut ExecCtx<'_, R>, input: &LogicalNode, spec: &TraverseSpec) -> Result<StreamOp> {
    let include_trashed = source_includes_trashed(input);
    let stream = eval_stream(ctx, input, None)?;
    let seeds: Vec<EntityKey> =
        collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?.into_iter().map(|(k, _)| k).collect();

    match spec {
        TraverseSpec::Hops { rel_kinds, dir, min_hops, max_hops } => {
            let mut visited: FxHashMap<EntityKey, u32> = FxHashMap::default();
            let mut hidden: FxHashSet<EntityKey> = FxHashSet::default();
            let mut queue: VecDeque<(EntityKey, u32)> = VecDeque::new();
            let mut results = Vec::new();
            for s in seeds {
                ctx.check_cancel()?;
                if visited.contains_key(&s) || hidden.contains(&s) {
                    continue;
                }
                if !is_entity_visible(ctx, s, include_trashed)? {
                    if visited.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
                        return Err(ElmdbError::new(
                            ErrorCode::ResourceLimit,
                            "traversal exceeded max_traversal_visited budget",
                        ));
                    }
                    ctx.charge_heap(16)?;
                    hidden.insert(s);
                    continue;
                }
                if visited.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
                    return Err(ElmdbError::new(
                        ErrorCode::ResourceLimit,
                        "traversal exceeded max_traversal_visited budget",
                    ));
                }
                visited.insert(s, 0);
                ctx.charge_heap(32)?;
                queue.push_back((s, 0));
                if *min_hops == 0 {
                    results.push((s, 0.0));
                }
            }
            while let Some((u, depth)) = queue.pop_front() {
                ctx.check_cancel()?;
                if depth >= *max_hops {
                    continue;
                }
                ctx.recorder.record_edge_adj(u, rel_kinds, *dir);
                let mut nexts = Vec::new();
                if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                    for (dst, _, _) in scan_adj_out_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(dst);
                    }
                }
                if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                    for (src, _, _) in scan_adj_in_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(src);
                    }
                }
                nexts.sort_unstable();
                nexts.dedup();
                for v in nexts {
                    if visited.contains_key(&v) || hidden.contains(&v) {
                        continue;
                    }
                    if visited.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
                        return Err(ElmdbError::new(
                            ErrorCode::ResourceLimit,
                            "traversal exceeded max_traversal_visited budget",
                        ));
                    }
                    if !is_entity_visible(ctx, v, include_trashed)? {
                        ctx.charge_heap(16)?;
                        hidden.insert(v);
                        continue;
                    }
                    let nd = depth + 1;
                    visited.insert(v, nd);
                    ctx.charge_heap(32)?;
                    if nd >= *min_hops {
                        results.push((v, nd as f64));
                    }
                    if nd < *max_hops {
                        queue.push_back((v, nd));
                    }
                }
            }
            Ok(StreamOp::from_vec(results))
        }
        TraverseSpec::ShortestPath { rel_kinds, dir, target, max_hops } => {
            if !is_entity_visible(ctx, *target, include_trashed)? {
                return Ok(StreamOp::empty());
            }

            // Bidirectional BFS when `!ctx.force_unoptimized` and `max_hops >= 2`: expands the
            // smaller frontier one full level at a time, preserving exact shortest-path length
            // and deterministic lexicographically smallest path tie-breaking!
            if !ctx.force_unoptimized && *max_hops >= 2 {
                return eval_shortest_path_bidir(ctx, seeds, rel_kinds, *dir, *target, *max_hops, include_trashed);
            }

            let mut parent: FxHashMap<EntityKey, Option<EntityKey>> = FxHashMap::default();
            let mut hidden: FxHashSet<EntityKey> = FxHashSet::default();
            let mut queue: VecDeque<(EntityKey, u32)> = VecDeque::new();
            for s in seeds {
                ctx.check_cancel()?;
                if parent.contains_key(&s) || hidden.contains(&s) {
                    continue;
                }
                if !is_entity_visible(ctx, s, include_trashed)? {
                    if parent.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
                        return Err(ElmdbError::new(
                            ErrorCode::ResourceLimit,
                            "shortest-path exceeded max_traversal_visited budget",
                        ));
                    }
                    ctx.charge_heap(16)?;
                    hidden.insert(s);
                    continue;
                }
                if s == *target {
                    return Ok(StreamOp::from_vec(vec![(s, 0.0)]));
                }
                if parent.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
                    return Err(ElmdbError::new(
                        ErrorCode::ResourceLimit,
                        "shortest-path exceeded max_traversal_visited budget",
                    ));
                }
                parent.insert(s, None);
                ctx.charge_heap(32)?;
                queue.push_back((s, 0));
            }
            let mut found = false;
            while let Some((u, depth)) = queue.pop_front() {
                ctx.check_cancel()?;
                if depth >= *max_hops {
                    continue;
                }
                ctx.recorder.record_edge_adj(u, rel_kinds, *dir);
                let mut nexts = Vec::new();
                if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                    for (dst, _, _) in scan_adj_out_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(dst);
                    }
                }
                if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                    for (src, _, _) in scan_adj_in_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(src);
                    }
                }
                nexts.sort_unstable();
                nexts.dedup();
                for v in nexts {
                    if parent.contains_key(&v) || hidden.contains(&v) {
                        continue;
                    }
                    if parent.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
                        return Err(ElmdbError::new(
                            ErrorCode::ResourceLimit,
                            "shortest-path exceeded max_traversal_visited budget",
                        ));
                    }
                    if !is_entity_visible(ctx, v, include_trashed)? {
                        ctx.charge_heap(16)?;
                        hidden.insert(v);
                        continue;
                    }
                    parent.insert(v, Some(u));
                    ctx.charge_heap(32)?;
                    if v == *target {
                        found = true;
                        break;
                    }
                    queue.push_back((v, depth + 1));
                }
                if found {
                    break;
                }
            }
            if !found {
                return Ok(StreamOp::empty());
            }
            let mut path = Vec::new();
            let mut cur = Some(*target);
            while let Some(k) = cur {
                path.push(k);
                cur = parent.get(&k).copied().flatten();
            }
            path.reverse();
            let out: Vec<(EntityKey, f64)> = path.into_iter().enumerate().map(|(i, k)| (k, i as f64)).collect();
            Ok(StreamOp::from_vec(out))
        }
    }
}

fn eval_shortest_path_bidir<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    seeds: Vec<EntityKey>,
    rel_kinds: &[RelKindId],
    dir: EdgeDir,
    target: EntityKey,
    max_hops: u32,
    include_trashed: bool,
) -> Result<StreamOp> {
    ctx.explain.pushed_filters.push("BidirShortestPath".to_string());
    let rev_dir = match dir {
        EdgeDir::Out => EdgeDir::In,
        EdgeDir::In => EdgeDir::Out,
        EdgeDir::Both => EdgeDir::Both,
    };

    let mut hidden: FxHashSet<EntityKey> = FxHashSet::default();
    let mut fwd_dist: FxHashMap<EntityKey, u32> = FxHashMap::default();
    let mut fwd_preds: FxHashMap<EntityKey, Vec<EntityKey>> = FxHashMap::default();
    let mut seed_order: Vec<EntityKey> = Vec::new();
    let mut fwd_frontier: Vec<EntityKey> = Vec::new();
    for s in seeds {
        ctx.check_cancel()?;
        if fwd_dist.contains_key(&s) || hidden.contains(&s) {
            continue;
        }
        if !is_entity_visible(ctx, s, include_trashed)? {
            if fwd_dist.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
                return Err(ElmdbError::new(
                    ErrorCode::ResourceLimit,
                    "shortest-path exceeded max_traversal_visited budget",
                ));
            }
            ctx.charge_heap(16)?;
            hidden.insert(s);
            continue;
        }
        if s == target {
            return Ok(StreamOp::from_vec(vec![(s, 0.0)]));
        }
        if fwd_dist.len().saturating_add(hidden.len()) >= ctx.budgets.max_traversal_visited {
            return Err(ElmdbError::new(
                ErrorCode::ResourceLimit,
                "shortest-path exceeded max_traversal_visited budget",
            ));
        }
        fwd_dist.insert(s, 0);
        ctx.charge_heap(32)?;
        seed_order.push(s);
        fwd_frontier.push(s);
    }
    if fwd_frontier.is_empty() {
        return Ok(StreamOp::empty());
    }

    let mut bwd_dist: FxHashMap<EntityKey, u32> = FxHashMap::default();
    let mut bwd_succs: FxHashMap<EntityKey, Vec<EntityKey>> = FxHashMap::default();
    bwd_dist.insert(target, 0);
    ctx.charge_heap(32)?;
    let mut bwd_frontier: Vec<EntityKey> = vec![target];

    let mut d_fwd = 0u32;
    let mut d_bwd = 0u32;

    while !fwd_frontier.is_empty() && !bwd_frontier.is_empty() && d_fwd.saturating_add(d_bwd) < max_hops {
        // mutant-skip: replace <= with > in eval_shortest_path_bidir
        // Frontier-size balancing heuristic; expanding either frontier one full level at a time returns the identical shortest path.
        let expand_fwd = fwd_frontier.len() <= bwd_frontier.len();
        let mut next_frontier = Vec::new();
        let mut meeting_edges: Vec<(EntityKey, EntityKey)> = Vec::new();

        if expand_fwd {
            let next_d = d_fwd + 1;
            for u in std::mem::take(&mut fwd_frontier) {
                ctx.check_cancel()?;
                ctx.recorder.record_edge_adj(u, rel_kinds, dir);
                let mut nexts = Vec::new();
                if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                    for (dst, _, _) in scan_adj_out_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(dst);
                    }
                }
                if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                    for (src, _, _) in scan_adj_in_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(src);
                    }
                }
                nexts.sort_unstable();
                nexts.dedup();
                for v in nexts {
                    if bwd_dist.get(&v) == Some(&d_bwd) {
                        meeting_edges.push((u, v));
                        continue;
                    }
                    if fwd_dist.get(&v) == Some(&next_d) {
                        ctx.charge_heap(8)?;
                        fwd_preds.entry(v).or_default().push(u);
                        continue;
                    }
                    if fwd_dist.contains_key(&v) || hidden.contains(&v) {
                        continue;
                    }
                    let total_vis = fwd_dist.len().saturating_add(bwd_dist.len()).saturating_add(hidden.len());
                    if total_vis >= ctx.budgets.max_traversal_visited {
                        return Err(ElmdbError::new(
                            ErrorCode::ResourceLimit,
                            "shortest-path exceeded max_traversal_visited budget",
                        ));
                    }
                    if !is_entity_visible(ctx, v, include_trashed)? {
                        ctx.charge_heap(16)?;
                        hidden.insert(v);
                        continue;
                    }
                    fwd_dist.insert(v, next_d);
                    fwd_preds.insert(v, vec![u]);
                    ctx.charge_heap(40)?;
                    next_frontier.push(v);
                }
            }
            d_fwd = next_d;
            fwd_frontier = next_frontier;
        } else {
            let next_d = d_bwd + 1;
            for u in std::mem::take(&mut bwd_frontier) {
                ctx.check_cancel()?;
                ctx.recorder.record_edge_adj(u, rel_kinds, rev_dir);
                let mut nexts = Vec::new();
                if matches!(rev_dir, EdgeDir::Out | EdgeDir::Both) {
                    for (dst, _, _) in scan_adj_out_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(dst);
                    }
                }
                if matches!(rev_dir, EdgeDir::In | EdgeDir::Both) {
                    for (src, _, _) in scan_adj_in_raw(ctx.txn, &ctx.dbs, u, rel_kinds)? {
                        nexts.push(src);
                    }
                }
                nexts.sort_unstable();
                nexts.dedup();
                for v in nexts {
                    if fwd_dist.get(&v) == Some(&d_fwd) {
                        // In forward graph direction, edge is `v -> u`.
                        meeting_edges.push((v, u));
                        continue;
                    }
                    if bwd_dist.get(&v) == Some(&next_d) {
                        ctx.charge_heap(8)?;
                        bwd_succs.entry(v).or_default().push(u);
                        continue;
                    }
                    if bwd_dist.contains_key(&v) || hidden.contains(&v) {
                        continue;
                    }
                    let total_vis = fwd_dist.len().saturating_add(bwd_dist.len()).saturating_add(hidden.len());
                    if total_vis >= ctx.budgets.max_traversal_visited {
                        return Err(ElmdbError::new(
                            ErrorCode::ResourceLimit,
                            "shortest-path exceeded max_traversal_visited budget",
                        ));
                    }
                    if !is_entity_visible(ctx, v, include_trashed)? {
                        ctx.charge_heap(16)?;
                        hidden.insert(v);
                        continue;
                    }
                    bwd_dist.insert(v, next_d);
                    bwd_succs.insert(v, vec![u]);
                    ctx.charge_heap(40)?;
                    next_frontier.push(v);
                }
            }
            d_bwd = next_d;
            bwd_frontier = next_frontier;
        }

        if !meeting_edges.is_empty() {
            // Reconstruct the exact shortest-path DAG (`sp_adj`) from ALL meeting edges so we
            // select the unique path minimizing `(seed_input_rank, v_1, v_2, ..., target)` —
            // 100% identical to single-direction FIFO forward BFS!
            let mut sp_adj: FxHashMap<EntityKey, Vec<EntityKey>> = FxHashMap::default();
            let mut back_seen: FxHashSet<EntityKey> = FxHashSet::default();
            let mut back_q: VecDeque<EntityKey> = VecDeque::new();
            let mut fwd_seen: FxHashSet<EntityKey> = FxHashSet::default();
            let mut fwd_q: VecDeque<EntityKey> = VecDeque::new();

            for (u, v) in meeting_edges {
                sp_adj.entry(u).or_default().push(v);
                if back_seen.insert(u) {
                    back_q.push_back(u);
                }
                if fwd_seen.insert(v) {
                    fwd_q.push_back(v);
                }
            }
            while let Some(x) = back_q.pop_front() {
                if let Some(preds) = fwd_preds.get(&x) {
                    for &p in preds {
                        sp_adj.entry(p).or_default().push(x);
                        if back_seen.insert(p) {
                            back_q.push_back(p);
                        }
                    }
                }
            }
            while let Some(x) = fwd_q.pop_front() {
                if let Some(succs) = bwd_succs.get(&x) {
                    for &s in succs {
                        sp_adj.entry(x).or_default().push(s);
                        if fwd_seen.insert(s) {
                            fwd_q.push_back(s);
                        }
                    }
                }
            }

            let start = seed_order
                .iter()
                .copied()
                .find(|s| sp_adj.contains_key(s))
                .expect("at least one seed lies on a shortest path");
            let mut path = vec![start];
            let mut cur = start;
            while cur != target {
                let next = *sp_adj.get(&cur).and_then(|ns| ns.iter().min()).expect("shortest-path DAG reaches target");
                path.push(next);
                cur = next;
            }
            let out: Vec<(EntityKey, f64)> = path.into_iter().enumerate().map(|(i, k)| (k, i as f64)).collect();
            return Ok(StreamOp::from_vec(out));
        }
    }
    Ok(StreamOp::empty())
}

fn validate_cursor_matches_order(order: &OrderSpec, after: Option<&Cursor>) -> Result<()> {
    let Some(cursor) = after else {
        return Ok(());
    };
    let ok = matches!(
        (order, cursor),
        (_, Cursor::Offset(_))
            | (OrderSpec::EntityKey(_), Cursor::EntityKey(_))
            | (OrderSpec::Score(_), Cursor::Score { .. })
            | (OrderSpec::Field { .. }, Cursor::Field { .. })
    );
    if !ok {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "pagination cursor variant does not match OrderSpec"));
    }
    Ok(())
}

/// Bounded Top-K max-heap entry ordered in desired output order (`best < worst`) so `BinaryHeap::peek()`
/// always holds the worst retained candidate and `into_sorted_vec()` returns best-first!
struct TopKKeyEntry {
    key: EntityKey,
    score: f64,
    desc: bool,
}

impl PartialEq for TopKKeyEntry {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for TopKKeyEntry {}
impl PartialOrd for TopKKeyEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TopKKeyEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.desc { other.key.cmp(&self.key) } else { self.key.cmp(&other.key) }
    }
}

struct TopKScoreEntry {
    key: EntityKey,
    score: f64,
    desc: bool,
}

impl PartialEq for TopKScoreEntry {
    fn eq(&self, other: &Self) -> bool {
        self.score.total_cmp(&other.score) == Ordering::Equal && self.key == other.key
    }
}
impl Eq for TopKScoreEntry {}
impl PartialOrd for TopKScoreEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TopKScoreEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.desc {
            other.score.total_cmp(&self.score).then_with(|| self.key.cmp(&other.key))
        } else {
            self.score.total_cmp(&other.score).then_with(|| self.key.cmp(&other.key))
        }
    }
}

struct TopKFieldEntry {
    key: EntityKey,
    score: f64,
    val: CanonicalValue,
    desc: bool,
    coll: Option<Arc<elmdb_projections::CachedCollator>>,
}

impl PartialEq for TopKFieldEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for TopKFieldEntry {}
impl PartialOrd for TopKFieldEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TopKFieldEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        let ord = compare_with_collator(&self.val, &other.val, self.coll.as_deref());
        let ord = if self.desc { ord.reverse() } else { ord };
        ord.then_with(|| if self.desc { other.key.cmp(&self.key) } else { self.key.cmp(&other.key) })
    }
}

/// Runtime-bound ordering plan produced by [`bind_order_plan`]: resolves index handles,
/// encodes keyset cursor bytes once, verifies ICU collator stamps and aux-partition spillover,
/// and drives both physical execution and `explain.order_pushdown` from one single source of truth.
enum BoundOrderPlan<'a> {
    TypeKeyOrder {
        type_id: TypeId,
        include_trashed: bool,
        after_key: Option<EntityKey>,
        reverse: bool,
        offset: u64,
    },
    OrderIndex {
        idx: &'a IndexDef,
        db: SubDbHandle,
        collator: Arc<order::CachedCollator>,
        field: FieldId,
        reverse: bool,
        offset: u64,
    },
    ValueIndexScan {
        idx: &'a IndexDef,
        db: SubDbHandle,
        type_id: TypeId,
        field: FieldId,
        dir: OrderDir,
        offset: u64,
    },
    ValueKeyset {
        idx: &'a IndexDef,
        db: SubDbHandle,
        type_id: TypeId,
        field: FieldId,
        enc_val: Vec<u8>,
        after_key: EntityKey,
        reverse: bool,
    },
    CompoundValueOrder {
        matched: CompoundIndexMatch,
        db: SubDbHandle,
        type_id: TypeId,
        field: FieldId,
        conjuncts: Vec<FilterExpr>,
        reverse: bool,
        offset: u64,
    },
    /// Count-driven (`KvRead::count_in`) filter-vs-order pushdown: scans a single-field
    /// `Value` index on the order column and applies the filter streaming with early stop at `limit`.
    FilteredValueOrder {
        idx: &'a IndexDef,
        db: SubDbHandle,
        expr: FilterExpr,
        reverse: bool,
    },
    ScoreLimit {
        top_k_heap: bool,
    },
    TypesKeyOrder {
        type_ids: Vec<TypeId>,
        include_trashed: bool,
        after_key: Option<EntityKey>,
    },
    TopKHeap,
    FullSort,
}

impl BoundOrderPlan<'_> {
    fn order_pushdown_name(&self) -> Option<String> {
        match self {
            Self::OrderIndex { idx, .. }
            | Self::ValueIndexScan { idx, .. }
            | Self::ValueKeyset { idx, .. }
            | Self::FilteredValueOrder { idx, .. } => Some(idx.name.clone()),
            Self::CompoundValueOrder { matched, .. } => Some(matched.index_name.clone()),
            Self::TypeKeyOrder { .. }
            | Self::TypesKeyOrder { .. }
            | Self::ScoreLimit { .. }
            | Self::TopKHeap
            | Self::FullSort => None,
        }
    }
}

fn bind_order_plan<'a, R: KvRead>(
    ctx: &mut ExecCtx<'a, R>,
    input: &LogicalNode,
    order: &OrderSpec,
    after: Option<&Cursor>,
    limit: Option<u64>,
    cap: usize,
) -> Result<BoundOrderPlan<'a>> {
    if ctx.force_unoptimized {
        return Ok(BoundOrderPlan::FullSort);
    }
    let offset = match after {
        Some(Cursor::Offset(o)) => *o,
        _ => 0,
    };
    let is_none_or_offset = after.is_none() || matches!(after, Some(Cursor::Offset(_)));
    let fallback =
        if offset == 0 && cap <= TOP_K_HEAP_THRESHOLD { BoundOrderPlan::TopKHeap } else { BoundOrderPlan::FullSort };

    let chosen = if !ctx.order_plan_consumed
        && let Some(cached) = ctx.cached_strategy.and_then(|s| s.order_plan)
    {
        ctx.order_plan_consumed = true;
        cached
    } else {
        plan_order_slice(ctx.txn, &ctx.dbs, ctx.meta_cache, ctx.schema, ctx.collators, input, order, after, limit)?.0
    };

    match chosen {
        OrderPlan::TypeKeyOrder => {
            if let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed }) = input {
                match order {
                    OrderSpec::EntityKey(OrderDir::Asc) if !(*include_trashed && offset > 0) => {
                        let after_key = match after {
                            Some(Cursor::EntityKey(ck)) => Some(*ck),
                            _ => None,
                        };
                        return Ok(BoundOrderPlan::TypeKeyOrder {
                            type_id: *type_id,
                            include_trashed: *include_trashed,
                            after_key,
                            reverse: false,
                            offset,
                        });
                    }
                    OrderSpec::EntityKey(OrderDir::Desc) if !*include_trashed && is_none_or_offset => {
                        return Ok(BoundOrderPlan::TypeKeyOrder {
                            type_id: *type_id,
                            include_trashed: false,
                            after_key: None,
                            reverse: true,
                            offset,
                        });
                    }
                    _ => {}
                }
            }
            if let LogicalNode::Source(SourceSpec::Types { type_ids, include_trashed }) = input
                && matches!(order, OrderSpec::EntityKey(OrderDir::Asc))
                && (after.is_none() || matches!(after, Some(Cursor::EntityKey(_))))
            {
                let after_key = match after {
                    Some(Cursor::EntityKey(ck)) => Some(*ck),
                    _ => None,
                };
                return Ok(BoundOrderPlan::TypesKeyOrder {
                    type_ids: type_ids.clone(),
                    include_trashed: *include_trashed,
                    after_key,
                });
            }
            Ok(fallback)
        }
        OrderPlan::OrderIndex(idx_id) => {
            if is_none_or_offset
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
                && let OrderSpec::Field { field, dir, locale: Some(loc) } = order
                && let Some(idx) = ctx.schema.index_by_id(idx_id)
                && idx.type_id == *type_id
                && matches!(&idx.kind, IndexKind::Order { field: f, locale: l, .. } if *f == *field && l == loc)
                && let Some(db) = ctx.open_index_ro(idx_id)?
            {
                let collator = ctx.collators.get_or_build(loc)?;
                if order::stamp_matches(ctx.txn, db, &collator)? {
                    let reverse = *dir == OrderDir::Desc;
                    let can_offset = if offset == 0 {
                        true
                    } else if !reverse {
                        order::count_missing_keys(ctx.txn, db)?.is_some()
                    } else {
                        order::count_order_keys(ctx.txn, db)?.is_some()
                    };
                    if can_offset {
                        return Ok(BoundOrderPlan::OrderIndex { idx, db, collator, field: *field, reverse, offset });
                    }
                }
            }
            Ok(fallback)
        }
        OrderPlan::ValueIndexScan(idx_id) => {
            if is_none_or_offset
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
                && let OrderSpec::Field { field, dir, locale: None } = order
                && let Some(idx) = ctx.schema.index_by_id(idx_id)
                && idx.type_id == *type_id
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.as_slice() == [*field])
                && let Some(db) = ctx.open_index_ro(idx_id)?
            {
                ctx.check_cancel()?;
                if !value::has_long_keys(ctx.txn, db)?
                    && !value::has_without_keys(ctx.txn, db)?
                    && !value::has_unordered_keys(ctx.txn, db)?
                {
                    return Ok(BoundOrderPlan::ValueIndexScan {
                        idx,
                        db,
                        type_id: *type_id,
                        field: *field,
                        dir: *dir,
                        offset,
                    });
                }
            }
            Ok(fallback)
        }
        OrderPlan::ValueKeyset(idx_id) => {
            if let Some(Cursor::Field { value: cv, key: ck }) = after
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
                && let OrderSpec::Field { field, dir, locale: None } = order
                && let Some(idx) = ctx.schema.index_by_id(idx_id)
                && idx.type_id == *type_id
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.as_slice() == [*field])
                && let Some(db) = ctx.open_index_ro(idx_id)?
            {
                ctx.check_cancel()?;
                if !value::has_long_keys(ctx.txn, db)?
                    && !value::has_without_keys(ctx.txn, db)?
                    && !value::has_unordered_keys(ctx.txn, db)?
                    && let ValueKeyClass::Indexed(enc_val) = value::encode_compound_values(&[cv])
                {
                    return Ok(BoundOrderPlan::ValueKeyset {
                        idx,
                        db,
                        type_id: *type_id,
                        field: *field,
                        enc_val,
                        after_key: *ck,
                        reverse: *dir == OrderDir::Desc,
                    });
                }
            }
            Ok(fallback)
        }
        OrderPlan::CompoundValueOrder(idx_id) => {
            if is_none_or_offset
                && let LogicalNode::Filter { input: src, expr } = input
                && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref()
                && let OrderSpec::Field { field, dir, locale: None } = order
                && let Some(def) = ctx.schema.index_by_id(idx_id)
                && def.type_id == *type_id
            {
                let mut conjuncts = Vec::new();
                flatten_and(expr, &mut conjuncts);
                let matched = match match_compound_value_index_def_outcome(def, &conjuncts, Some(*field)) {
                    CompoundMatchOutcome::Matched(_, m) => Some(m),
                    CompoundMatchOutcome::Overflowed => {
                        // Warm-cache parity with cold cache and `try_covering_rows`: when a wider
                        // cached compound index overflows 502 B on long runtime literals, fall back
                        // to the best narrower ready compound/single-column index instead of FullSort/TopKHeap.
                        ctx.find_best_compound_value_index(*type_id, &conjuncts, Some(*field))?
                    }
                    CompoundMatchOutcome::NoMatch => None,
                };
                if let Some(m) = matched
                    && m.order_aligned
                    && (offset == 0 || m.covers_all_conjuncts(conjuncts.len()))
                    && let Some(db) = ctx.open_index_ro(m.index_id)?
                    && !index_has_aux_spillover(ctx, db, &m)?
                {
                    return Ok(BoundOrderPlan::CompoundValueOrder {
                        matched: m,
                        db,
                        type_id: *type_id,
                        field: *field,
                        conjuncts,
                        reverse: *dir == OrderDir::Desc,
                        offset,
                    });
                }
            }
            Ok(fallback)
        }
        OrderPlan::ScoreLimit { top_k_heap } => {
            if is_no_after(after)
                && matches!(order, OrderSpec::Score(OrderDir::Desc))
                && matches!(input, LogicalNode::Score { .. })
            {
                Ok(BoundOrderPlan::ScoreLimit { top_k_heap: top_k_heap && cap <= TOP_K_HEAP_THRESHOLD })
            } else {
                Ok(fallback)
            }
        }
        OrderPlan::TopKHeap => {
            if let Some(plan) = try_bind_filtered_value_order(ctx, input, order, after, limit)? {
                return Ok(plan);
            }
            Ok(fallback)
        }
        OrderPlan::FullSort => Ok(BoundOrderPlan::FullSort),
    }
}

/// Uses backend-provided O(log N) range counts (`KvRead::count_in`, supported by Hardwood's
/// counted B-tree) to choose between scanning the filter index + Top-K heap versus scanning a
/// single-field `Value` index on the order field and filtering until `limit` rows match.
///
/// Evaluated at bind time (never cached in `PlanCache`) so literal-dependent selectivity
/// (`status == "open"` matching 90% vs `status == "urgent"` matching 0.05%) picks the optimal
/// plan on every execution even on a warm plan cache.
fn try_bind_filtered_value_order<'a, R: KvRead>(
    ctx: &mut ExecCtx<'a, R>,
    input: &LogicalNode,
    order: &OrderSpec,
    after: Option<&Cursor>,
    limit: Option<u64>,
) -> Result<Option<BoundOrderPlan<'a>>> {
    if !is_no_after(after) {
        return Ok(None);
    }
    let Some(lim) = limit.filter(|&l| l > 0) else {
        return Ok(None);
    };
    let LogicalNode::Filter { input: src, expr } = input else {
        return Ok(None);
    };
    let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref() else {
        return Ok(None);
    };
    let OrderSpec::Field { field, dir, locale: None } = order else {
        return Ok(None);
    };

    // Find a ready single-field Value index on `(type_id, field)`.
    let mut order_idx: Option<&'a IndexDef> = None;
    for idx in &ctx.schema.indexes {
        if idx.type_id == *type_id
            && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.as_slice() == [*field])
            && ctx.is_index_ready(idx.id)?
        {
            order_idx = Some(idx);
            break;
        }
    }
    let Some(order_idx) = order_idx else {
        return Ok(None);
    };
    let Some(order_db) = ctx.open_index_ro(order_idx.id)? else {
        return Ok(None);
    };

    // Probe `count_in` on `dbs.adj` `TAG_TYPE_LIVE` (`0x05 || TypeId(2B BE) || EntityKey(8B BE)`)
    // FIRST so backends without counted trees (LMDB, SimKvStore) exit immediately, and so we get
    // the exact live entity cardinality of `type_id` in O(log N) even when `order_db` has duplicate values.
    let Some(type_count) = count_type_keys(ctx.txn, &ctx.dbs, *type_id, false)? else {
        return Ok(None);
    };
    if type_count == 0 {
        return Ok(None);
    }

    ctx.check_cancel()?;
    if value::has_long_keys(ctx.txn, order_db)?
        || value::has_without_keys(ctx.txn, order_db)?
        || value::has_unordered_keys(ctx.txn, order_db)?
    {
        return Ok(None);
    }

    let mut conjuncts = Vec::new();
    flatten_and(expr, &mut conjuncts);
    let Some(m) = ctx.find_best_compound_value_index(*type_id, &conjuncts, None)? else {
        return Ok(None);
    };
    // Require all conjuncts to be covered by the filter index so `filter_count` is not
    // overestimated by an unindexed highly selective residual predicate.
    if m.eq_conjuncts.len() + usize::from(m.trailing_conjunct.is_some()) != conjuncts.len() {
        return Ok(None);
    }
    let Some((start_inc, end_exc)) = &m.byte_range else {
        return Ok(None);
    };
    let Some(filter_db) = ctx.open_index_ro(m.index_id)? else {
        return Ok(None);
    };
    // Probe filter_db aux partitions directly without recording them on `ctx.recorder` so
    // choosing `FilteredValueOrder` never adds spurious watch dependencies on `filter_db`.
    if value::has_long_keys(ctx.txn, filter_db)?
        || (!m.binds_all_columns()
            && (value::has_without_keys(ctx.txn, filter_db)? || value::has_unordered_keys(ctx.txn, filter_db)?))
    {
        return Ok(None);
    }

    // Compute exact entity count for full-equality matches via O(1) `value::count_eq` (handles
    // bucketed postings where many entities share one `TAG_MAIN` key), or a conservative lower
    // bound via O(log N) `count_in` on distinct `TAG_MAIN` keys for range/prefix matches.
    let filter_count = if m.trailing_conjunct.is_none() && m.binds_all_columns() {
        let mut eq_vals: Vec<&CanonicalValue> = Vec::with_capacity(m.eq_conjuncts.len());
        for &ci in &m.eq_conjuncts {
            if let FilterExpr::Eq(_, v) = &conjuncts[ci] {
                eq_vals.push(v);
            } else {
                return Ok(None);
            }
        }
        value::count_eq(ctx.txn, filter_db, &eq_vals)?
    } else {
        let Some(distinct_vals) =
            ctx.txn.count_in(filter_db, Bound::Included(start_inc.as_slice()), Bound::Excluded(end_exc.as_slice()))?
        else {
            return Ok(None);
        };
        distinct_vals
    };
    let effective_filter = filter_count.min(type_count);
    if effective_filter == 0 {
        return Ok(None);
    }

    // Expected rows visited by scanning `order_db` until `lim` rows pass the filter is
    // `lim * (type_count / effective_filter)`. Require a 2x margin over scanning all
    // `effective_filter` rows via the filter index: `2 * lim * type_count < effective_filter^2`.
    let order_work = (lim as u128).saturating_mul(type_count as u128).saturating_mul(2);
    let filter_work = (effective_filter as u128).saturating_mul(effective_filter as u128);
    if order_work < filter_work {
        return Ok(Some(BoundOrderPlan::FilteredValueOrder {
            idx: order_idx,
            db: order_db,
            expr: expr.clone(),
            reverse: *dir == OrderDir::Desc,
        }));
    }
    Ok(None)
}

fn eval_order_slice<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    order: &OrderSpec,
    after: Option<&Cursor>,
    limit: Option<u64>,
) -> Result<StreamOp> {
    validate_cursor_matches_order(order, after)?;
    let cap = limit.unwrap_or(u64::MAX).min(usize::MAX as u64) as usize;
    if cap == 0 {
        return Ok(StreamOp::empty());
    }

    let bound = bind_order_plan(ctx, input, order, after, limit, cap)?;
    if let Some(name) = bound.order_pushdown_name() {
        ctx.explain.order_pushdown = Some(name);
    }

    let (score_hint, use_top_k_heap) = match bound {
        // Fast path #0: Direct `TAG_TYPE_LIVE` / `TAG_TYPE_LIST` scan (and O(log N) rank/select offset).
        BoundOrderPlan::TypeKeyOrder { type_id, include_trashed, after_key, reverse, offset } => {
            if offset > 0 || reverse {
                ctx.check_cancel()?;
                if let Some(total) = count_type_keys(ctx.txn, &ctx.dbs, type_id, false)? {
                    let expected = total.saturating_sub(offset).min(cap as u64);
                    let charge = usize::try_from(expected).unwrap_or(usize::MAX).saturating_mul(16);
                    ctx.charge_heap(charge)?;
                    if expected == 0 {
                        ctx.recorder.record_type_scan(type_id);
                        ctx.explain.pushed_filters.push("TypeKeyOrder".to_string());
                        return Ok(StreamOp::empty());
                    }
                    if let Some(keys) = scan_live_type_keys_by_offset(ctx.txn, &ctx.dbs, type_id, reverse, offset, cap)?
                    {
                        ctx.recorder.record_type_scan(type_id);
                        ctx.explain.pushed_filters.push("TypeKeyOrder".to_string());
                        return Ok(StreamOp::from_vec(keys.into_iter().map(|k| (k, 0.0)).collect()));
                    }
                }
                // Backend without counted B-tree: fall back to TopKHeap (when offset == 0 & small limit) or FullSort.
                (None, offset == 0 && cap <= TOP_K_HEAP_THRESHOLD)
            } else {
                ctx.recorder.record_type_scan(type_id);
                ctx.explain.pushed_filters.push("TypeKeyOrder".to_string());
                let stream = StreamOp::TypeScan {
                    type_id,
                    include_trashed,
                    after: after_key,
                    pending: Vec::new(),
                    pending_pos: 0,
                    done: false,
                };
                return Ok(stream.with_limit(limit));
            }
        }
        BoundOrderPlan::TypesKeyOrder { mut type_ids, include_trashed, after_key } => {
            type_ids.sort_unstable();
            type_ids.dedup();
            let mut legs = Vec::with_capacity(type_ids.len());
            for tid in type_ids {
                ctx.recorder.record_type_scan(tid);
                legs.push(TypeMergeLeg {
                    type_id: tid,
                    after: after_key,
                    pending: Vec::new(),
                    pending_pos: 0,
                    done: false,
                });
            }
            ctx.explain.pushed_filters.push("TypesKeyOrder".to_string());
            let stream = StreamOp::TypesMerge { legs, include_trashed, last_emitted: None };
            return Ok(stream.with_limit(limit));
        }
        // Fast path #1a: Chunked cancellable ICU-collated Order index scan (with O(log N) offset jump & ext_id capture).
        BoundOrderPlan::OrderIndex { idx, db, collator, field, reverse, offset } => {
            ctx.check_cancel()?;
            // Record BOTH TAG_ORDER and TAG_MISSING!
            ctx.recorder.record_subdb_range(idx.id, order::RANGE_DATA.0, order::RANGE_DATA.1);
            let cursor =
                order::OrderIndexChunkCursor::new(ctx.txn, db, collator, field, reverse, offset, ctx.collect_ext_ids)?;
            let stream = StreamOp::OrderIndex { cursor: Box::new(cursor), tmp: Vec::with_capacity(BATCH_SIZE) };
            return Ok(stream.with_limit(limit));
        }
        // Fast path #1b: Direct single-field Value index scan (`after: None | Offset`).
        BoundOrderPlan::ValueIndexScan { idx, db, type_id, field, dir, offset } => {
            let reverse = dir == OrderDir::Desc;
            let is_covering = index_is_covering(idx);
            let order_col = ctx
                .schema
                .type_by_id(type_id)
                .and_then(|td| td.field_by_id(field))
                .and_then(|fd| field_decode_hint(&fd.kind))
                .map(|hint| (field, 0usize, hint));
            if offset == 0 && !ctx.recorder.is_noop() && cap <= TOP_K_HEAP_THRESHOLD {
                let mut cur =
                    ValueIndexChunkCursor::new(value::RANGE_MAIN.0.to_vec(), value::RANGE_MAIN.1.to_vec(), reverse);
                let mut keys = Vec::with_capacity(cap.min(BATCH_SIZE));
                let mut chunk = Vec::with_capacity(BATCH_SIZE);
                // mutant-skip: replace < with <= in eval_order_slice
                // When `keys.len() == cap`, `want == 0` so `next_keys_with_ext_ids(..., 0)` immediately returns `0` and breaks.
                while keys.len() < cap {
                    ctx.check_cancel()?;
                    chunk.clear();
                    let want = (cap - keys.len()).min(BATCH_SIZE);
                    let n = cur.next_keys_with_ext_ids(ctx.txn, db, want, is_covering, &mut chunk)?;
                    if n == 0 {
                        break;
                    }
                    ctx.explain.batches_pulled += 1;
                    for (ek, ext_id) in chunk.drain(..) {
                        ctx.record_resolved_ext_id(ek, ext_id);
                        keys.push(ek);
                    }
                }
                if let Some((field_id, col_idx, hint)) = order_col
                    && let Some((last_ek, payload)) = cur.last_entry()
                    && let Some(val) = value::decode_compound_column(payload, col_idx, hint)?
                {
                    ctx.last_cursor_field_value = Some((last_ek, field_id, val));
                }
                ctx.charge_heap(keys.len().saturating_mul(16))?;
                if keys.len() == cap
                    && let Some(&boundary_key) = keys.last()
                {
                    let boundary_val = match &ctx.last_cursor_field_value {
                        Some((k, f, v)) if *k == boundary_key && *f == field => v.clone(),
                        _ => ctx.read_field(boundary_key, field)?.flatten().unwrap_or(CanonicalValue::Null),
                    };
                    ctx.recorder.record_topk_watermark(type_id, field, dir, &boundary_val, boundary_key);
                } else {
                    ctx.recorder.record_subdb_range(idx.id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
                }
                return Ok(StreamOp::from_vec(keys.into_iter().map(|k| (k, 0.0)).collect()));
            }
            // Record ALL 4 partitions (`TAG_MAIN..=TAG_LONG`) so inserting a long/null/unordered value invalidates!
            ctx.recorder.record_subdb_range(idx.id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
            let mut cur =
                ValueIndexChunkCursor::new(value::RANGE_MAIN.0.to_vec(), value::RANGE_MAIN.1.to_vec(), reverse);
            if offset > 0 {
                cur.skip_offset(ctx.txn, db, offset)?;
            }
            let stream = StreamOp::ValueIndex {
                db,
                cursor: Box::new(cur),
                tmp: Vec::with_capacity(BATCH_SIZE),
                is_covering,
                order_col,
            };
            return Ok(stream.with_limit(limit));
        }
        // Fast path #1c: Direct single-field Value index keyset seek (`Cursor::Field`).
        BoundOrderPlan::ValueKeyset { idx, db, type_id, field, enc_val, after_key, reverse } => {
            // Record ALL 4 partitions (`TAG_MAIN..=TAG_LONG`) so inserting a long/null/unordered value invalidates!
            ctx.recorder.record_subdb_range(idx.id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
            ctx.explain.pushed_filters.push(format!("ValueKeysetOrder({})", idx.name));
            let is_covering = index_is_covering(idx);
            let order_col = ctx
                .schema
                .type_by_id(type_id)
                .and_then(|td| td.field_by_id(field))
                .and_then(|fd| field_decode_hint(&fd.kind))
                .map(|hint| (field, 0usize, hint));
            let stream = StreamOp::ValueIndex {
                db,
                cursor: Box::new(ValueIndexChunkCursor::new_after_value(&enc_val, after_key, reverse)),
                tmp: Vec::with_capacity(BATCH_SIZE),
                is_covering,
                order_col,
            };
            return Ok(stream.with_limit(limit));
        }
        // Fast path #1d: Compound Value index Filter + aligned Order pushdown.
        BoundOrderPlan::CompoundValueOrder { matched: m, db, type_id, field, conjuncts, reverse, offset } => {
            let Some((start_inc, end_exc)) = m.byte_range.clone() else {
                ctx.recorder.record_subdb_range(m.index_id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
                ctx.explain.pushed_filters.push(format!("CompoundOrderEmpty({})", m.index_name));
                return Ok(StreamOp::empty());
            };
            ctx.recorder.record_subdb_range(m.index_id, &start_inc, &end_exc);
            ctx.explain.pushed_filters.push(format!("CompoundOrder({})", m.index_name));
            let is_covering = ctx.schema.index_by_id(m.index_id).is_some_and(index_is_covering);
            let mut residual = Vec::new();
            for (ci, c) in conjuncts.into_iter().enumerate() {
                if !m.eq_conjuncts.contains(&ci) && m.trailing_conjunct != Some(ci) {
                    residual.push(c);
                }
            }
            let order_col = if residual.is_empty() {
                m.index_fields.iter().position(|&f| f == field).and_then(|col_idx| {
                    ctx.schema
                        .type_by_id(type_id)
                        .and_then(|td| td.field_by_id(field))
                        .and_then(|fd| field_decode_hint(&fd.kind))
                        .map(|hint| (field, col_idx, hint))
                })
            } else {
                None
            };
            let mut cur = ValueIndexChunkCursor::new(start_inc, end_exc, reverse);
            if offset > 0 {
                cur.skip_offset(ctx.txn, db, offset)?;
            }
            let mut stream = StreamOp::ValueIndex {
                db,
                cursor: Box::new(cur),
                tmp: Vec::with_capacity(BATCH_SIZE),
                is_covering,
                order_col,
            };
            if !residual.is_empty() {
                ctx.explain.residual_filters += residual.len();
                let res_expr = if residual.len() == 1 { residual.pop().unwrap() } else { FilterExpr::And(residual) };
                stream = StreamOp::Filter {
                    input: Box::new(stream),
                    expr: res_expr,
                    include_trashed: false,
                    in_batch: Box::default(),
                    in_pos: 0,
                };
            }
            return Ok(stream.with_limit(limit));
        }
        // Fast path #1e: Count-driven (`Snap::count_in`) Order-index scan + streaming Filter + early stop.
        BoundOrderPlan::FilteredValueOrder { idx, db, expr, reverse } => {
            // Record ALL 4 partitions (`TAG_MAIN..=TAG_LONG`) so inserting a long/null/unordered value invalidates!
            ctx.recorder.record_subdb_range(idx.id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
            ctx.explain.pushed_filters.push(format!("FilteredValueOrder({})", idx.name));
            ctx.explain.residual_filters += 1;
            let is_covering = index_is_covering(idx);
            let base = StreamOp::ValueIndex {
                db,
                cursor: Box::new(ValueIndexChunkCursor::new(
                    value::RANGE_MAIN.0.to_vec(),
                    value::RANGE_MAIN.1.to_vec(),
                    reverse,
                )),
                tmp: Vec::with_capacity(BATCH_SIZE),
                is_covering,
                order_col: None,
            };
            let filtered = StreamOp::Filter {
                input: Box::new(base),
                expr,
                include_trashed: false,
                in_batch: Box::default(),
                in_pos: 0,
            };
            return Ok(filtered.with_limit(limit));
        }
        // Fast path #2: Push `limit` directly into `Score` when ordering by `Score(Desc)` with no cursor.
        BoundOrderPlan::ScoreLimit { top_k_heap } => (limit, top_k_heap),
        BoundOrderPlan::TopKHeap => (None, true),
        BoundOrderPlan::FullSort => (None, false),
    };

    let mut stream = eval_stream(ctx, input, score_hint)?;

    // Fast path #3: Bounded Top-K BinaryHeap pushdown (`O(N log K)` time, `O(K)` memory!).
    if use_top_k_heap {
        ctx.explain.pushed_filters.push("TopKHeap".to_string());
        let mut batch = KeyBatch::default();
        match order {
            OrderSpec::EntityKey(dir) => {
                let desc = *dir == OrderDir::Desc;
                let mut heap: BinaryHeap<TopKKeyEntry> = BinaryHeap::with_capacity(cap.min(256) + 1);
                while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                    for i in 0..batch.len as usize {
                        let k = batch.keys[i];
                        if let Some(Cursor::EntityKey(ck)) = after {
                            let ok = if desc { k < *ck } else { k > *ck };
                            if !ok {
                                continue;
                            }
                        }
                        let entry = TopKKeyEntry { key: k, score: batch.scores[i], desc };
                        if heap.len() < cap {
                            ctx.charge_heap(24)?;
                            heap.push(entry);
                        } else if let Some(worst) = heap.peek()
                            // mutant-skip: replace < with <= in eval_order_slice
                            // Replacing `worst` with an equal-key entry leaves the Top-K heap contents identical.
                            && entry < *worst
                        {
                            heap.pop();
                            heap.push(entry);
                        }
                    }
                }
                let out: Vec<(EntityKey, f64)> = heap.into_sorted_vec().into_iter().map(|e| (e.key, e.score)).collect();
                return Ok(StreamOp::from_vec(out));
            }
            OrderSpec::Score(dir) => {
                let desc = *dir == OrderDir::Desc;
                let mut heap: BinaryHeap<TopKScoreEntry> = BinaryHeap::with_capacity(cap.min(256) + 1);
                while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                    for i in 0..batch.len as usize {
                        let k = batch.keys[i];
                        let s = batch.scores[i];
                        if let Some(Cursor::Score { score: cs, key: ck }) = after {
                            let ok = if desc {
                                s.total_cmp(cs) == Ordering::Less || (s.total_cmp(cs) == Ordering::Equal && k > *ck)
                            } else {
                                s.total_cmp(cs) == Ordering::Greater || (s.total_cmp(cs) == Ordering::Equal && k > *ck)
                            };
                            if !ok {
                                continue;
                            }
                        }
                        let entry = TopKScoreEntry { key: k, score: s, desc };
                        if heap.len() < cap {
                            ctx.charge_heap(24)?;
                            heap.push(entry);
                        } else if let Some(worst) = heap.peek()
                            // mutant-skip: replace < with <= in eval_order_slice
                            // Replacing `worst` with an equal `(score, key)` entry leaves the Top-K heap contents identical.
                            && entry < *worst
                        {
                            heap.pop();
                            heap.push(entry);
                        }
                    }
                }
                let out: Vec<(EntityKey, f64)> = heap.into_sorted_vec().into_iter().map(|e| (e.key, e.score)).collect();
                return Ok(StreamOp::from_vec(out));
            }
            OrderSpec::Field { field, dir, locale } => {
                let desc = *dir == OrderDir::Desc;
                let coll = match locale {
                    Some(loc) => Some(ctx.collators.get_or_build(loc)?),
                    None => None,
                };
                let mut fmask = FieldMask::empty();
                fmask.insert(*field);
                let mut heap: BinaryHeap<TopKFieldEntry> = BinaryHeap::with_capacity(cap.min(256) + 1);
                while stream.next_batch(ctx, BATCH_SIZE as u16, &mut batch)? {
                    for i in 0..batch.len as usize {
                        ctx.check_cancel()?;
                        let ek = batch.keys[i];
                        let sc = batch.scores[i];
                        ctx.recorder.record_point_entity(ek, &fmask);
                        let val = ctx.read_field(ek, *field)?.flatten().unwrap_or(CanonicalValue::Null);
                        if let Some(Cursor::Field { value: cv, key: ck }) = after {
                            let ord = compare_with_collator(&val, cv, coll.as_deref());
                            let ord = if desc { ord.reverse() } else { ord };
                            let ord = ord.then_with(|| if desc { ck.cmp(&ek) } else { ek.cmp(ck) });
                            if ord != Ordering::Greater {
                                continue;
                            }
                        }
                        if heap.len() < cap {
                            let val_bytes = estimate_value_bytes(&val);
                            ctx.charge_heap(32 + val_bytes)?;
                            heap.push(TopKFieldEntry { key: ek, score: sc, val, desc, coll: coll.clone() });
                        } else if let Some(mut worst) = heap.peek_mut() {
                            let ord = compare_with_collator(&val, &worst.val, coll.as_deref());
                            let ord = if desc { ord.reverse() } else { ord };
                            let ord = ord.then_with(|| if desc { worst.key.cmp(&ek) } else { ek.cmp(&worst.key) });
                            if ord == Ordering::Less {
                                let old_bytes = estimate_value_bytes(&worst.val);
                                let new_bytes = estimate_value_bytes(&val);
                                match new_bytes.cmp(&old_bytes) {
                                    Ordering::Greater => ctx.charge_heap(new_bytes - old_bytes)?,
                                    Ordering::Less => {
                                        ctx.heap_used = ctx.heap_used.saturating_sub(old_bytes - new_bytes);
                                    }
                                    Ordering::Equal => {}
                                }
                                *worst = TopKFieldEntry { key: ek, score: sc, val, desc, coll: coll.clone() };
                            }
                        }
                    }
                }
                let out: Vec<(EntityKey, f64)> = heap.into_sorted_vec().into_iter().map(|e| (e.key, e.score)).collect();
                return Ok(StreamOp::from_vec(out));
            }
        }
    }

    let mut pairs = collect_all_pairs(ctx, stream, BATCH_SIZE as u16)?;

    match order {
        OrderSpec::EntityKey(dir) => {
            pairs.sort_by(|a, b| match dir {
                OrderDir::Asc => a.0.cmp(&b.0),
                OrderDir::Desc => b.0.cmp(&a.0),
            });
            if let Some(Cursor::EntityKey(ck)) = after {
                pairs.retain(|(k, _)| match dir {
                    OrderDir::Asc => k > ck,
                    OrderDir::Desc => k < ck,
                });
            }
        }
        OrderSpec::Score(dir) => {
            pairs.sort_by(|a, b| match dir {
                OrderDir::Desc => b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)),
                OrderDir::Asc => a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)),
            });
            if let Some(Cursor::Score { score: cs, key: ck }) = after {
                pairs.retain(|(k, s)| match dir {
                    OrderDir::Desc => {
                        s.total_cmp(cs) == Ordering::Less || (s.total_cmp(cs) == Ordering::Equal && k > ck)
                    }
                    OrderDir::Asc => {
                        s.total_cmp(cs) == Ordering::Greater || (s.total_cmp(cs) == Ordering::Equal && k > ck)
                    }
                });
            }
        }
        OrderSpec::Field { field, dir, locale } => {
            let coll = match locale {
                Some(loc) => Some(ctx.collators.get_or_build(loc)?),
                None => None,
            };
            let mut fmask = FieldMask::empty();
            fmask.insert(*field);
            let mut keyed: Vec<(EntityKey, f64, CanonicalValue)> = Vec::with_capacity(pairs.len());
            for (ek, sc) in pairs {
                ctx.check_cancel()?;
                ctx.recorder.record_point_entity(ek, &fmask);
                let val = ctx.read_field(ek, *field)?.flatten().unwrap_or(CanonicalValue::Null);
                ctx.charge_heap(24 + estimate_value_bytes(&val))?;
                keyed.push((ek, sc, val));
            }
            keyed.sort_by(|a, b| {
                let ord = compare_with_collator(&a.2, &b.2, coll.as_deref());
                let ord = if *dir == OrderDir::Desc { ord.reverse() } else { ord };
                ord.then_with(|| if *dir == OrderDir::Desc { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) })
            });
            if let Some(Cursor::Field { value: cv, key: ck }) = after {
                keyed.retain(|(k, _, v)| {
                    let ord = compare_with_collator(v, cv, coll.as_deref());
                    let ord = if *dir == OrderDir::Desc { ord.reverse() } else { ord };
                    let ord = ord.then_with(|| if *dir == OrderDir::Desc { ck.cmp(k) } else { k.cmp(ck) });
                    ord == Ordering::Greater
                });
            }
            pairs = keyed.into_iter().map(|(k, s, _)| (k, s)).collect();
        }
    }

    if let Some(Cursor::Offset(off)) = after {
        let skip = (*off).min(pairs.len() as u64) as usize;
        if skip > 0 {
            pairs.drain(..skip);
        }
    }
    pairs.truncate(cap);
    Ok(StreamOp::from_vec(pairs))
}

// ---------------------------------------------------------------------------
// Canonical value comparison & hashing helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ValueView<'a> {
    Ref(ScalarRef<'a>),
    Canon(&'a CanonicalValue),
}

impl<'a> ValueView<'a> {
    fn is_null(self) -> bool {
        matches!(self, Self::Ref(ScalarRef::Null) | Self::Canon(CanonicalValue::Null))
    }

    fn as_str(self) -> Option<&'a str> {
        match self {
            Self::Ref(ScalarRef::String(s)) => Some(s),
            Self::Canon(CanonicalValue::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }
}

fn compare_scalar_ref_numeric(a: ScalarRef<'_>, b: &CanonicalValue) -> Option<Ordering> {
    // IEEE 754 `partial_cmp` orders `-0.0 == +0.0`; guard finiteness on both sides for exact
    // parity with `elmdb_wire::compare_numeric` even for directly constructed `ScalarRef::Float`.
    match (a, b) {
        (ScalarRef::Int(x), CanonicalValue::Int(y)) => Some(x.cmp(y)),
        (ScalarRef::Float(x), CanonicalValue::Float(y)) if x.is_finite() && y.is_finite() => x.partial_cmp(y),
        (ScalarRef::Int(x), CanonicalValue::Float(y)) if y.is_finite() => Some(compare_int_float(x, *y)),
        (ScalarRef::Float(x), CanonicalValue::Int(y)) if x.is_finite() => Some(compare_int_float(*y, x).reverse()),
        _ => None,
    }
}

fn value_view_equal(a: ValueView<'_>, b: &CanonicalValue) -> bool {
    match a {
        ValueView::Canon(cv) => values_equal(cv, b),
        ValueView::Ref(sr) => {
            if let Some(ord) = compare_scalar_ref_numeric(sr, b) {
                return ord == Ordering::Equal;
            }
            match (sr, b) {
                (ScalarRef::Null, CanonicalValue::Null) => true,
                (ScalarRef::Bool(x), CanonicalValue::Bool(y)) => x == *y,
                (ScalarRef::Timestamp { ms: m1, ns: n1 }, CanonicalValue::Timestamp { ms: m2, ns: n2 }) => {
                    m1 == *m2 && n1 == *n2
                }
                (ScalarRef::EntityRef(x), CanonicalValue::EntityRef(y)) => x == *y,
                (ScalarRef::DanglingRef(x), CanonicalValue::DanglingRef(y)) => x == y.as_str(),
                (ScalarRef::String(x), CanonicalValue::String(y)) => x == y.as_str(),
                (ScalarRef::Bytes(x), CanonicalValue::Bytes(y)) => x == y.as_slice(),
                _ => false,
            }
        }
    }
}

fn compare_value_view(a: ValueView<'_>, b: &CanonicalValue) -> Option<Ordering> {
    match a {
        ValueView::Canon(cv) => compare_values(cv, b),
        ValueView::Ref(sr) => {
            if let Some(ord) = compare_scalar_ref_numeric(sr, b) {
                return Some(ord);
            }
            match (sr, b) {
                (ScalarRef::Bool(x), CanonicalValue::Bool(y)) => Some(x.cmp(y)),
                (ScalarRef::Timestamp { ms: m1, ns: n1 }, CanonicalValue::Timestamp { ms: m2, ns: n2 }) => {
                    Some(m1.cmp(m2).then_with(|| n1.cmp(n2)))
                }
                (ScalarRef::EntityRef(x), CanonicalValue::EntityRef(y)) => Some(x.cmp(y)),
                (ScalarRef::String(x), CanonicalValue::String(y)) => Some(x.cmp(y.as_str())),
                (ScalarRef::DanglingRef(x), CanonicalValue::DanglingRef(y)) => Some(x.cmp(y.as_str())),
                _ => None,
            }
        }
    }
}

fn values_equal(a: &CanonicalValue, b: &CanonicalValue) -> bool {
    if let Some(ord) = compare_numeric(a, b) {
        return ord == Ordering::Equal;
    }
    a == b
}

fn compare_values(a: &CanonicalValue, b: &CanonicalValue) -> Option<Ordering> {
    if let Some(ord) = compare_numeric(a, b) {
        return Some(ord);
    }
    match (a, b) {
        (CanonicalValue::Bool(x), CanonicalValue::Bool(y)) => Some(x.cmp(y)),
        (CanonicalValue::Timestamp { ms: m1, ns: n1 }, CanonicalValue::Timestamp { ms: m2, ns: n2 }) => {
            Some(m1.cmp(m2).then_with(|| n1.cmp(n2)))
        }
        (CanonicalValue::EntityRef(x), CanonicalValue::EntityRef(y)) => Some(x.cmp(y)),
        (CanonicalValue::String(x), CanonicalValue::String(y)) => Some(x.cmp(y)),
        (CanonicalValue::DanglingRef(x), CanonicalValue::DanglingRef(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn type_rank(v: &CanonicalValue) -> u8 {
    match v {
        CanonicalValue::Null => 0,
        CanonicalValue::Bool(_) => 1,
        CanonicalValue::Int(_) | CanonicalValue::Float(_) => 2,
        CanonicalValue::Timestamp { .. } => 3,
        CanonicalValue::EntityRef(_) => 4,
        CanonicalValue::String(_) => 5,
        CanonicalValue::DanglingRef(_) => 6,
        CanonicalValue::Bytes(_) => 7,
        CanonicalValue::Array(_) => 8,
        CanonicalValue::Object(_) => 9,
    }
}

fn cached_levenshtein_builder(dist: u8) -> &'static LevenshteinAutomatonBuilder {
    static B0: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
    static B1: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
    static B2: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
    match dist {
        0 => B0.get_or_init(|| LevenshteinAutomatonBuilder::new(0, true)),
        1 => B1.get_or_init(|| LevenshteinAutomatonBuilder::new(1, true)),
        _ => B2.get_or_init(|| LevenshteinAutomatonBuilder::new(2, true)),
    }
}

pub fn compare_values_total(a: &CanonicalValue, b: &CanonicalValue) -> Ordering {
    if let Some(ord) = compare_values(a, b) {
        return ord;
    }
    type_rank(a).cmp(&type_rank(b)).then_with(|| match (a, b) {
        (CanonicalValue::Float(x), CanonicalValue::Float(y)) => x.total_cmp(y),
        (CanonicalValue::Int(_), CanonicalValue::Float(y)) => {
            if y.is_sign_negative() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (CanonicalValue::Float(x), CanonicalValue::Int(_)) => {
            if x.is_sign_negative() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (CanonicalValue::Bytes(x), CanonicalValue::Bytes(y)) => x.cmp(y),
        (CanonicalValue::Array(xs), CanonicalValue::Array(ys)) => {
            for (x, y) in xs.iter().zip(ys.iter()) {
                let ord = compare_values_total(x, y);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            xs.len().cmp(&ys.len())
        }
        (CanonicalValue::Object(xs), CanonicalValue::Object(ys)) => {
            for ((kx, vx), (ky, vy)) in xs.iter().zip(ys.iter()) {
                let ord = kx.cmp(ky).then_with(|| compare_values_total(vx, vy));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            xs.len().cmp(&ys.len())
        }
        _ => Ordering::Equal,
    })
}

fn encode_canonical_value_key(val: &CanonicalValue, out: &mut Vec<u8>) {
    match val {
        CanonicalValue::Null => out.push(0x00),
        CanonicalValue::Bool(b) => {
            out.push(0x01);
            out.push(u8::from(*b));
        }
        CanonicalValue::Int(_) | CanonicalValue::Float(_) => {
            if let Some(num) = elmdb_wire::encode_numeric_index_key(val) {
                out.push(0x02);
                out.extend_from_slice(&num);
            } else if let CanonicalValue::Float(f) = val {
                out.push(0x03);
                if f.is_nan() {
                    out.push(2);
                } else if f.is_sign_negative() {
                    out.push(0);
                } else {
                    out.push(1);
                }
            }
        }
        CanonicalValue::Timestamp { ms, ns } => {
            out.push(0x04);
            out.extend_from_slice(&ms.to_le_bytes());
            out.extend_from_slice(&ns.to_le_bytes());
        }
        CanonicalValue::EntityRef(k) => {
            out.push(0x05);
            out.extend_from_slice(&k.to_le_bytes());
        }
        CanonicalValue::String(s) => {
            out.push(0x06);
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        CanonicalValue::DanglingRef(s) => {
            out.push(0x07);
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        CanonicalValue::Bytes(b) => {
            out.push(0x08);
            out.extend_from_slice(&(b.len() as u64).to_le_bytes());
            out.extend_from_slice(b);
        }
        CanonicalValue::Array(xs) => {
            out.push(0x09);
            out.extend_from_slice(&(xs.len() as u64).to_le_bytes());
            for x in xs {
                encode_canonical_value_key(x, out);
            }
        }
        CanonicalValue::Object(map) => {
            out.push(0x0A);
            out.extend_from_slice(&(map.len() as u64).to_le_bytes());
            for (k, v) in map {
                out.extend_from_slice(&(k.len() as u64).to_le_bytes());
                out.extend_from_slice(k.as_bytes());
                encode_canonical_value_key(v, out);
            }
        }
    }
}

fn canonical_group_key(val: &CanonicalValue) -> Vec<u8> {
    let mut out = Vec::new();
    match value::encode_compound_values(&[val]) {
        ValueKeyClass::Indexed(bytes) => {
            out.push(1);
            out.extend_from_slice(&bytes);
        }
        _ => {
            out.push(2);
            encode_canonical_value_key(val, &mut out);
        }
    }
    out
}

fn compare_with_collator(
    a: &CanonicalValue,
    b: &CanonicalValue,
    coll: Option<&elmdb_projections::CachedCollator>,
) -> Ordering {
    if let Some(c) = coll
        && let (CanonicalValue::String(sa), CanonicalValue::String(sb)) = (a, b)
    {
        return c.collator.compare(sa, sb);
    }
    compare_values_total(a, b)
}

/// Stable 64-bit value hash for Tier-1 `IndexedEq(IndexId, ValueHash64)` read tracking!
/// Uses `encode_compound_values` so `Int(5)` and `Float(5.0)` hash identically (both top-level and nested)!
pub fn hash_canonical_value(val: &CanonicalValue) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
    };
    match value::encode_compound_values(&[val]) {
        ValueKeyClass::Indexed(bytes) => {
            mix(&[1]);
            mix(&bytes);
        }
        _ => {
            let mut enc = Vec::new();
            encode_canonical_value_key(val, &mut enc);
            mix(&[2]);
            mix(&enc);
        }
    }
    h
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use elmdb_storage::KvMut;

    #[test]
    fn default_heap_budget_is_64_mib() {
        assert_eq!(DEFAULT_MAX_HEAP_BYTES, 64 * 1024 * 1024);
        assert_eq!(ExecBudgets::default().max_heap_bytes, 64 * 1024 * 1024);
        assert_eq!(GraphBuildOpts::default().max_heap_bytes, 64 * 1024 * 1024);
    }

    #[test]
    fn canonical_group_key_and_hash_unify_nested_numeric_variants() {
        let arr_int = CanonicalValue::Array(vec![CanonicalValue::Int(5), CanonicalValue::Int(0)]);
        let arr_flt = CanonicalValue::Array(vec![CanonicalValue::Float(5.0), CanonicalValue::Float(-0.0)]);
        assert_eq!(canonical_group_key(&arr_int), canonical_group_key(&arr_flt));
        assert_eq!(hash_canonical_value(&arr_int), hash_canonical_value(&arr_flt));

        let obj_int = CanonicalValue::object(vec![("n".into(), CanonicalValue::Int(42))]).unwrap();
        let obj_flt = CanonicalValue::object(vec![("n".into(), CanonicalValue::Float(42.0))]).unwrap();
        assert_eq!(canonical_group_key(&obj_int), canonical_group_key(&obj_flt));
        assert_eq!(hash_canonical_value(&obj_int), hash_canonical_value(&obj_flt));

        let nan1 = CanonicalValue::Float(f64::from_bits(0x7ff8_0000_0000_0001));
        let nan2 = CanonicalValue::Float(f64::from_bits(0xfff8_0000_0000_0002));
        assert_eq!(canonical_group_key(&nan1), canonical_group_key(&nan2));
        assert_eq!(hash_canonical_value(&nan1), hash_canonical_value(&nan2));
    }

    #[test]
    fn noop_recorder_and_topk_entry_eq_and_field_decode_hints() {
        assert!(NoopReadRecorder.is_noop());

        let k1 = TopKKeyEntry { key: EntityKey(1), score: 0.0, desc: false };
        let k2 = TopKKeyEntry { key: EntityKey(1), score: 1.0, desc: true };
        let k3 = TopKKeyEntry { key: EntityKey(2), score: 0.0, desc: false };
        assert!(k1 == k2);
        assert!(k1 != k3);

        let s1 = TopKScoreEntry { key: EntityKey(1), score: 1.5, desc: false };
        let s2 = TopKScoreEntry { key: EntityKey(1), score: 1.5, desc: true };
        let s3 = TopKScoreEntry { key: EntityKey(2), score: 1.5, desc: false };
        let s4 = TopKScoreEntry { key: EntityKey(1), score: 2.5, desc: false };
        assert!(s1 == s2);
        assert!(s1 != s3);
        assert!(s1 != s4);

        let f1 = TopKFieldEntry { key: EntityKey(1), score: 0.0, val: CanonicalValue::Int(5), desc: false, coll: None };
        let f2 = TopKFieldEntry { key: EntityKey(1), score: 1.0, val: CanonicalValue::Int(5), desc: false, coll: None };
        let f3 = TopKFieldEntry { key: EntityKey(2), score: 0.0, val: CanonicalValue::Int(5), desc: false, coll: None };
        assert!(f1 == f2);
        assert!(f1 != f3);

        assert_eq!(field_decode_hint(&FieldKind::Boolean), Some(ValueDecodeHint::Bool));
        assert_eq!(field_decode_hint(&FieldKind::Integer), Some(ValueDecodeHint::Int));
        assert_eq!(field_decode_hint(&FieldKind::Int64), Some(ValueDecodeHint::Int));
        assert_eq!(field_decode_hint(&FieldKind::Timestamp), Some(ValueDecodeHint::Timestamp));
        assert_eq!(
            field_decode_hint(&FieldKind::Ref {
                to: vec![TypeId(1)],
                on_delete: elmdb_engine::OnDeletePolicy::AllowDangling
            }),
            Some(ValueDecodeHint::Ref)
        );
        assert_eq!(field_decode_hint(&FieldKind::String), Some(ValueDecodeHint::String));
        assert_eq!(field_decode_hint(&FieldKind::Enum(vec!["a".into()])), Some(ValueDecodeHint::String));
        assert_eq!(field_decode_hint(&FieldKind::Number), None);
    }

    #[test]
    fn guide_fuzzy_dfa_key_covers_ascii_non_ascii_and_extension_bounds() {
        let builder = cached_levenshtein_builder(1);
        let dfa = builder.build_dfa("abcdef");

        // `extend_min_viable` respects exact `max_ext_len` boundary (`steps < max_ext_len`, `steps += 1`).
        let GuidedAction::SeekTo(ext2) = guide_fuzzy_dfa_key(&dfa, 2, "") else {
            panic!("expected SeekTo extension");
        };
        assert_eq!(ext2.len(), 2);

        // When `max_ext_len == 0` and `cur` is non-sink (`dead_step == None`), `target.len() == bytes.len()`
        // must NOT return `SeekTo(cur)` — it must backtrack to a strictly larger key.
        let dfa_abc = builder.build_dfa("abc");
        let GuidedAction::SeekTo(bt) = guide_fuzzy_dfa_key(&dfa_abc, 0, "a") else {
            panic!("expected SeekTo backtrack");
        };
        assert!(bt.as_slice() > b"a");

        // Dead ASCII key at index 2 (`"az"` is viable via `"azc"`, `"azz"` hits sink; `trace.len() == 3`, `3 - 1 == 2`).
        let GuidedAction::SeekTo(dead_ascii) = guide_fuzzy_dfa_key(&dfa_abc, 6, "azzz") else {
            panic!("expected SeekTo");
        };
        assert_eq!(dead_ascii, vec![b'a', b'z', 0xC2]);

        // Dead non-ASCII char increments last UTF-8 byte (`0xA9 + 1 == 0xAA`).
        let GuidedAction::SeekTo(dead_utf8) = guide_fuzzy_dfa_key(&dfa_abc, 6, "éé") else {
            panic!("expected SeekTo for dead non-ASCII");
        };
        assert_eq!(dead_utf8, vec![0xC3, 0xA9, 0xC3, 0xAA]);

        // Non-sink non-ASCII char with `max_ext_len == 0` (`dead_step == None != Some(step_idx)`) returns Skip.
        assert_eq!(guide_fuzzy_dfa_key(&dfa_abc, 0, "é"), GuidedAction::Skip);

        // Greek capital/final sigma fold uniformly to 'σ' via `trigram::fold_case` (no Skip fallback needed).
        let dfa_sigma = LevenshteinAutomatonBuilder::new(1, true).build_dfa("οδυσσευσ");
        assert_eq!(guide_fuzzy_dfa_key(&dfa_sigma, 32, "ΟΔΥΣΣΕΥΣ"), GuidedAction::Accept(1.0));
        assert_eq!(guide_fuzzy_dfa_key(&dfa_sigma, 32, "οδυσσευς"), GuidedAction::Accept(1.0));
        assert_eq!(guide_fuzzy_dfa_key(&dfa_sigma, 32, "οδυσσευσ"), GuidedAction::Accept(1.0));
        // Non-accepting Greek string with final sigma 'ς' exercises the `char_indices()` fold branch (kills `== -> !=`).
        let GuidedAction::SeekTo(greek_seek) = guide_fuzzy_dfa_key(&dfa_sigma, 32, "οδυσσευςzzzz") else {
            panic!("expected SeekTo for non-matching Greek suffix");
        };
        assert!(
            greek_seek.starts_with("οδυσσευς".as_bytes()),
            "final sigma must stay viable through prefix before 'zzzz', got {greek_seek:?}"
        );
    }

    #[test]
    fn estimate_conjunct_cost_covers_all_filter_variants() {
        use elmdb_engine::{Engine, RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_wire::WireOp;

        let store = SimKvStore::new(SimKvConfig::default());
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_projections(store, clock, Arc::clone(&reg) as _).unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("k".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        fields.insert("u".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "item_k".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["k".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        let mut types = BTreeMap::new();
        types.insert("Item".into(), RawType { fields, indexes, ..Default::default() });
        eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        let schema = eng.schema();
        let tid = schema.type_by_name("Item").unwrap().id;
        let fk = schema.type_by_id(tid).unwrap().field_by_name("k").unwrap().id;
        let fu = schema.type_by_id(tid).unwrap().field_by_name("u").unwrap().id;

        let ops: Vec<WireOp> = (0..5)
            .map(|i| WireOp::Create {
                type_name: "Item".into(),
                external_id: Some(format!("i{i}")),
                fields: vec![("k".into(), CanonicalValue::String("hit".into()))],
            })
            .collect();
        eng.execute_batch(&ops).unwrap();

        let (txn, snap_schema) = eng.begin_read_pinned().unwrap();
        let mut noop = NoopReadRecorder;
        let collators = CollatorCache::default();
        let ctx = ExecCtx {
            txn: &txn,
            dbs: eng.dbs(),
            schema: &snap_schema,
            scope: None,
            recorder: &mut noop,
            budgets: ExecBudgets::default(),
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            force_unoptimized: false,
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
            collect_ext_ids: false,
            cache_raw_rows: false,
            regex_cache: FxHashMap::default(),
            cached_strategy: None,
            order_plan_consumed: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            explain: ExplainPlan::default(),
        };

        // Indexed Eq returns exact cardinality (5), indexed Null/IsNull returns exact TAG_WITHOUT count (0), unindexed Eq returns `u64::MAX / 4`.
        assert_eq!(
            estimate_conjunct_cost(&ctx, tid, &FilterExpr::Eq(fk, CanonicalValue::String("hit".into()))).unwrap(),
            5
        );
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::Eq(fk, CanonicalValue::Null)).unwrap(), 0);
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::IsNull(fk)).unwrap(), 0);
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::IsNull(fu)).unwrap(), u64::MAX / 2);
        assert_eq!(
            estimate_conjunct_cost(&ctx, tid, &FilterExpr::Eq(fu, CanonicalValue::String("x".into()))).unwrap(),
            u64::MAX / 4
        );

        // In: empty -> 0, indexed -> sum (5), unindexable/Null element -> u64::MAX / 4, unindexed -> u64::MAX / 4.
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::In(fk, vec![])).unwrap(), 0);
        assert_eq!(
            estimate_conjunct_cost(&ctx, tid, &FilterExpr::In(fk, vec![CanonicalValue::String("hit".into())])).unwrap(),
            5
        );
        assert_eq!(
            estimate_conjunct_cost(&ctx, tid, &FilterExpr::In(fk, vec![CanonicalValue::Null])).unwrap(),
            u64::MAX / 4
        );
        assert_eq!(
            estimate_conjunct_cost(&ctx, tid, &FilterExpr::In(fu, vec![CanonicalValue::String("hit".into())])).unwrap(),
            u64::MAX / 4
        );

        // Range: low-only, high-only, unindexed, unbounded (falls to `_`).
        assert_eq!(
            estimate_conjunct_cost(
                &ctx,
                tid,
                &FilterExpr::Range { field: fk, low: Some((CanonicalValue::String("a".into()), true)), high: None },
            )
            .unwrap(),
            5
        );
        assert_eq!(
            estimate_conjunct_cost(
                &ctx,
                tid,
                &FilterExpr::Range { field: fk, low: None, high: Some((CanonicalValue::String("z".into()), true)) },
            )
            .unwrap(),
            5
        );
        assert_eq!(
            estimate_conjunct_cost(
                &ctx,
                tid,
                &FilterExpr::Range { field: fu, low: Some((CanonicalValue::String("a".into()), true)), high: None },
            )
            .unwrap(),
            u64::MAX / 3
        );
        assert_eq!(
            estimate_conjunct_cost(&ctx, tid, &FilterExpr::Range { field: fk, low: None, high: None }).unwrap(),
            u64::MAX / 2
        );

        // StartsWith indexed vs unindexed.
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::StartsWith(fk, "hi".into())).unwrap(), 5);
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::StartsWith(fu, "hi".into())).unwrap(), u64::MAX / 3);

        // HasLink(Some), Contains, Regex, and wildcard.
        assert_eq!(
            estimate_conjunct_cost(
                &ctx,
                tid,
                &FilterExpr::HasLink { rel_kinds: vec![], dir: EdgeDir::Out, target: Some(EntityKey(1)) },
            )
            .unwrap(),
            64
        );
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::Contains(fk, "hi".into())).unwrap(), 512);
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::Regex(fk, "hi".into())).unwrap(), 512);
        assert_eq!(estimate_conjunct_cost(&ctx, tid, &FilterExpr::IsPresent(fk)).unwrap(), u64::MAX / 2);

        // Exact row-bytes estimator test (covering ext_id, declared fields, and extra fields).
        let mut f = BTreeMap::new();
        f.insert(FieldId(1), CanonicalValue::String("abcd".into())); // 16 + (24 + 4) = 44
        f.insert(FieldId(2), CanonicalValue::Int(7)); // 16 + 16 = 32
        let mut ex = BTreeMap::new();
        ex.insert("ex".into(), CanonicalValue::String("123".into())); // 24 + 2 + (24 + 3) = 53
        let sample_row = PackedRow { header: RowHeader::new(tid, 2, "id123".into(), 1, 1, 1, 0), fields: f, extra: ex };
        assert_eq!(
            estimate_projected_row_bytes(&sample_row.header.ext_id, &sample_row.fields, &sample_row.extra),
            64 + 5 + 44 + 32 + 53
        );
    }

    #[test]
    fn stack3_cached_strategy_cursor_prefix_hits_and_bounds() {
        use crate::cache::CachedStrategy;
        use crate::graph::{CsrGraph, ExactSum, MAX_GRAPH_ITERATIONS, leiden_communities, ppr_cancellable};
        use elmdb_engine::{Engine, RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvMut, KvWrite};
        use elmdb_wire::WireOp;

        // 1. Two ready indexes of EACH kind on the same field prove `find_ready_{value,trigram,order}_index_cached`
        //    actually selects the `cached_strategy`'s second index rather than falling through to the first!
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_projections(
            SimKvStore::new(SimKvConfig::default()),
            SimClock::new(1_000),
            Arc::clone(&reg) as _,
        )
        .unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("k".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        fields.insert("other".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "val_a".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["k".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        indexes.insert(
            "val_b".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["k".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        indexes.insert("tri_a".into(), RawIndex { kind: RawIndexKind::Trigram { fields: vec!["k".into()] } });
        indexes.insert("tri_b".into(), RawIndex { kind: RawIndexKind::Trigram { fields: vec!["k".into()] } });
        indexes.insert(
            "ord_a".into(),
            RawIndex { kind: RawIndexKind::Order { field: "k".into(), locale: "en".into(), store_ext_id: true } },
        );
        indexes.insert(
            "ord_b".into(),
            RawIndex { kind: RawIndexKind::Order { field: "k".into(), locale: "en".into(), store_ext_id: true } },
        );
        indexes.insert("fts".into(), RawIndex { kind: RawIndexKind::Text { fields: vec![("k".into(), 1)] } });
        let mut types = BTreeMap::new();
        types.insert("T".into(), RawType { fields, indexes, ..Default::default() });
        eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        let mut bulk = Vec::new();
        for i in 0..70usize {
            bulk.push(WireOp::Create {
                type_name: "T".into(),
                external_id: Some(format!("e{i}")),
                fields: vec![("k".into(), CanonicalValue::String(format!("pre{i:02} hello")))],
            });
        }
        eng.execute_batch(&bulk).unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let td = sc.type_by_name("T").unwrap();
        let tid = td.id;
        let fk = td.field_by_name("k").unwrap().id;
        let f_other = td.field_by_name("other").unwrap().id;
        let id_of = |name: &str| sc.indexes.iter().find(|i| i.name == name).unwrap().id;
        let strat = CachedStrategy {
            access_label: "test".into(),
            chosen_index: Some(id_of("val_b")),
            use_count_pushdown: false,
            order_plan: Some(OrderPlan::OrderIndex(id_of("ord_b"))),
            use_trigram_index: Some(id_of("tri_b")),
        };
        let mut noop = NoopReadRecorder;
        let collators = CollatorCache::default();
        let mut ctx = ExecCtx {
            txn: &ro,
            dbs: eng.dbs(),
            schema: &sc,
            scope: None,
            recorder: &mut noop,
            budgets: ExecBudgets::default(),
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            force_unoptimized: false,
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
            collect_ext_ids: false,
            cache_raw_rows: false,
            regex_cache: FxHashMap::default(),
            cached_strategy: Some(&strat),
            order_plan_consumed: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            explain: ExplainPlan::default(),
        };
        assert_eq!(ctx.find_ready_value_index_cached(tid, fk).unwrap().unwrap().id, id_of("val_b"));
        assert_eq!(ctx.find_ready_trigram_index_cached(tid, fk).unwrap().unwrap().id, id_of("tri_b"));
        // Also exercise the public uncached optimizer entry points directly.
        assert_eq!(
            crate::optimizer::find_ready_value_index(&ro, &eng.dbs(), &sc, tid, fk).unwrap().unwrap().id,
            id_of("val_a")
        );
        assert!(crate::optimizer::find_ready_value_index(&ro, &eng.dbs(), &sc, TypeId(99), fk).unwrap().is_none());
        assert_eq!(
            crate::optimizer::find_ready_trigram_index(&ro, &eng.dbs(), &sc, tid, fk).unwrap().unwrap().id,
            id_of("tri_a")
        );
        assert!(crate::optimizer::find_ready_trigram_index(&ro, &eng.dbs(), &sc, TypeId(99), fk).unwrap().is_none());
        // Verify `bind_order_plan` consumes `cached_strategy.order_plan` (`ord_b`) on first call and falls back
        // to fresh `plan_order_slice` (`ord_a`) on a second/nested call (`order_plan_consumed == true`)!
        let ord_src = LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false });
        let ord_spec = OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: Some("en".into()) };
        let b1 = bind_order_plan(&mut ctx, &ord_src, &ord_spec, None, Some(3), 3).unwrap();
        assert_eq!(b1.order_pushdown_name().as_deref(), Some("ord_b"));
        let b2 = bind_order_plan(&mut ctx, &ord_src, &ord_spec, None, Some(3), 3).unwrap();
        assert_eq!(b2.order_pushdown_name().as_deref(), Some("ord_a"));
        // Defense-in-depth: mismatched `type_id`, `field`, `locale`, `ScoreLimit`, and `TopKHeap`
        // cached plans fall back cleanly instead of binding the wrong index or plan!
        assert!(ctx.find_ready_value_index_cached(TypeId(99), fk).unwrap().is_none());
        assert!(ctx.find_ready_value_index_cached(tid, f_other).unwrap().is_none());
        assert!(ctx.find_ready_trigram_index_cached(TypeId(99), fk).unwrap().is_none());
        assert!(ctx.find_ready_trigram_index_cached(tid, f_other).unwrap().is_none());
        let bad_type_src = LogicalNode::Source(SourceSpec::Type { type_id: TypeId(99), include_trashed: false });
        let bad_field_ord = OrderSpec::Field { field: f_other, dir: OrderDir::Asc, locale: Some("en".into()) };
        let bad_loc_ord = OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: Some("sv".into()) };
        for (src_n, ord_s) in [(&bad_type_src, &ord_spec), (&ord_src, &bad_field_ord), (&ord_src, &bad_loc_ord)] {
            ctx.order_plan_consumed = false;
            assert!(matches!(
                bind_order_plan(&mut ctx, src_n, ord_s, None, Some(3), 3).unwrap(),
                BoundOrderPlan::TopKHeap
            ));
        }
        // Mismatched ValueIndexScan / ValueKeyset / CompoundValueOrder / ScoreLimit / TopKHeap defense-in-depth:
        let strat_val = crate::cache::CachedStrategy {
            order_plan: Some(OrderPlan::ValueIndexScan(id_of("val_b"))),
            ..strat.clone()
        };
        ctx.cached_strategy = Some(&strat_val);
        let val_ord_ok = OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: None };
        let val_ord_bad = OrderSpec::Field { field: f_other, dir: OrderDir::Asc, locale: None };
        for (src_n, ord_s) in [(&bad_type_src, &val_ord_ok), (&ord_src, &val_ord_bad)] {
            ctx.order_plan_consumed = false;
            assert!(matches!(
                bind_order_plan(&mut ctx, src_n, ord_s, None, Some(3), 3).unwrap(),
                BoundOrderPlan::TopKHeap
            ));
        }
        let strat_ks =
            crate::cache::CachedStrategy { order_plan: Some(OrderPlan::ValueKeyset(id_of("val_b"))), ..strat.clone() };
        ctx.cached_strategy = Some(&strat_ks);
        let cur = Cursor::Field { value: CanonicalValue::String("a".into()), key: EntityKey(1) };
        for (src_n, ord_s) in [(&bad_type_src, &val_ord_ok), (&ord_src, &val_ord_bad)] {
            ctx.order_plan_consumed = false;
            assert!(matches!(
                bind_order_plan(&mut ctx, src_n, ord_s, Some(&cur), Some(3), 3).unwrap(),
                BoundOrderPlan::TopKHeap
            ));
        }
        let strat_comp = crate::cache::CachedStrategy {
            order_plan: Some(OrderPlan::CompoundValueOrder(id_of("val_b"))),
            ..strat.clone()
        };
        ctx.cached_strategy = Some(&strat_comp);
        let bad_filt = LogicalNode::Filter {
            input: Box::new(bad_type_src.clone()),
            expr: FilterExpr::Eq(fk, CanonicalValue::String("a".into())),
        };
        ctx.order_plan_consumed = false;
        assert!(matches!(
            bind_order_plan(&mut ctx, &bad_filt, &val_ord_ok, None, Some(3), 3).unwrap(),
            BoundOrderPlan::TopKHeap
        ));
        let strat_sl = crate::cache::CachedStrategy {
            order_plan: Some(OrderPlan::ScoreLimit { top_k_heap: true }),
            ..strat.clone()
        };
        ctx.cached_strategy = Some(&strat_sl);
        let score_node = LogicalNode::Score {
            input: Box::new(ord_src.clone()),
            spec: ScoreSpec::RecencyDecay { field: fk, half_life_ms: 1_000.0, now_ms: 100 },
        };
        let score_cur = Cursor::Score { score: 0.0, key: EntityKey(1) };
        // Mismatched input (not Score), mismatched dir (Asc), or after.is_some() -> fallback!
        ctx.order_plan_consumed = false;
        assert!(matches!(
            bind_order_plan(&mut ctx, &ord_src, &OrderSpec::Score(OrderDir::Desc), None, Some(3), 3).unwrap(),
            BoundOrderPlan::TopKHeap
        ));
        ctx.order_plan_consumed = false;
        assert!(matches!(
            bind_order_plan(&mut ctx, &score_node, &OrderSpec::Score(OrderDir::Asc), None, Some(3), 3).unwrap(),
            BoundOrderPlan::TopKHeap
        ));
        ctx.order_plan_consumed = false;
        assert!(matches!(
            bind_order_plan(&mut ctx, &score_node, &OrderSpec::Score(OrderDir::Desc), Some(&score_cur), Some(3), 3)
                .unwrap(),
            BoundOrderPlan::TopKHeap
        ));
        // Valid ScoreLimit with cap > TOP_K_HEAP_THRESHOLD clamps `top_k_heap` to false!
        ctx.order_plan_consumed = false;
        assert!(matches!(
            bind_order_plan(
                &mut ctx,
                &score_node,
                &OrderSpec::Score(OrderDir::Desc),
                None,
                None,
                TOP_K_HEAP_THRESHOLD + 1
            )
            .unwrap(),
            BoundOrderPlan::ScoreLimit { top_k_heap: false }
        ));
        // Cached `TopKHeap` with cap > TOP_K_HEAP_THRESHOLD falls back to `FullSort`!
        let strat_tk = crate::cache::CachedStrategy { order_plan: Some(OrderPlan::TopKHeap), ..strat.clone() };
        ctx.cached_strategy = Some(&strat_tk);
        ctx.order_plan_consumed = false;
        assert!(matches!(
            bind_order_plan(&mut ctx, &ord_src, &val_ord_ok, None, None, TOP_K_HEAP_THRESHOLD + 1).unwrap(),
            BoundOrderPlan::FullSort
        ));
        // `try_covering_rows` reuses `cached_strategy.order_plan` (`val_b` vs `val_a`) and guards
        // `type_id` / `fields` on both `ValueIndexScan` and `CompoundValueOrder`!
        let mut cov_k_fm = FieldMask::empty();
        cov_k_fm.insert(fk);
        let cov_unfilt_node = LogicalNode::OrderSlice {
            input: Box::new(ord_src.clone()),
            order: val_ord_ok.clone(),
            after: None,
            limit: Some(2),
        };
        let no_previews = BTreeMap::new();
        ctx.cached_strategy = Some(&strat_val);
        ctx.explain = ExplainPlan::default();
        assert!(try_covering_rows(&mut ctx, &cov_unfilt_node, Some(&cov_k_fm), &no_previews).unwrap().is_some());
        assert_eq!(ctx.explain.order_pushdown.as_deref(), Some("val_b"));
        // Mismatched `field` (`f_other`) on cached `ValueIndexScan(val_b)` with `cov_k_fm` (which `val_b`
        // covers!) must still reject `val_b` because `fields != [f_other]` (kills `&& -> ||` on line 1507)!
        let cov_other_node = LogicalNode::OrderSlice {
            input: Box::new(ord_src.clone()),
            order: val_ord_bad.clone(),
            after: None,
            limit: Some(2),
        };
        ctx.explain = ExplainPlan::default();
        assert!(try_covering_rows(&mut ctx, &cov_other_node, Some(&cov_k_fm), &no_previews).unwrap().is_none());
        // Cached `CompoundValueOrder(val_b)` picks `val_b` instead of `val_a`!
        let cov_comp_node = LogicalNode::OrderSlice {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(ord_src.clone()),
                expr: FilterExpr::Eq(fk, CanonicalValue::String("pre00".into())),
            }),
            order: val_ord_ok.clone(),
            after: None,
            limit: Some(2),
        };
        ctx.cached_strategy = Some(&strat_comp);
        ctx.explain = ExplainPlan::default();
        assert!(try_covering_rows(&mut ctx, &cov_comp_node, Some(&cov_k_fm), &no_previews).unwrap().is_some());
        assert_eq!(ctx.explain.order_pushdown.as_deref(), Some("val_b"));
        drop(ro);

        // 2. `materialize_hits` prefix highlights: ready index caps highlights to top-64 expanded terms,
        //    while `ExecMode::ForceUnoptimizedScan` does NOT restrict highlights to the index!
        let qe = QueryEngine::default();
        let fts_id = id_of("fts");
        let hits_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Score {
                    input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                    spec: ScoreSpec::Bm25f {
                        index_id: fts_id,
                        query: "pre".into(),
                        require_all: false,
                        prefix: true,
                        phrase: None,
                        top_k: Some(100),
                    },
                }),
                order: OrderSpec::Score(OrderDir::Desc),
                after: None,
                limit: Some(100),
            }),
            terminal: TerminalSpec::Hits { fields: None, highlights: true },
        });
        let opt_hits = qe.execute(&eng, &hits_plan, ExecBudgets::default()).unwrap();
        let QueryResult::Hits(ref opt_list) = opt_hits.result else { panic!("expected Hits") };
        assert_eq!(opt_list.len(), 64, "indexed prefix BM25F expands top-64 terms");
        assert!(opt_list.iter().all(|h| h.highlights.as_ref().is_some_and(|m| !m.is_empty())));
        assert!(opt_hits.next_cursor.is_some());

        // 3. `compute_next_cursor`: limit=Some(0), EntityKey order, CoveringRows, non-covering Rows, bare OrderSlice!
        let zero_lim = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::EntityKey(OrderDir::Asc),
                after: None,
                limit: Some(0),
            }),
            terminal: TerminalSpec::Ids,
        });
        assert!(qe.execute(&eng, &zero_lim, ExecBudgets::default()).unwrap().next_cursor.is_none());

        let ek_lim = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::EntityKey(OrderDir::Asc),
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        assert!(matches!(
            qe.execute(&eng, &ek_lim, ExecBudgets::default()).unwrap().next_cursor,
            Some(Cursor::EntityKey(_))
        ));

        let mut k_mask = FieldMask::empty();
        k_mask.insert(fk);
        let cov_rows = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Rows { fields: Some(k_mask), preview_fields: Default::default() },
        });
        assert!(matches!(
            qe.execute(&eng, &cov_rows, ExecBudgets::default()).unwrap().next_cursor,
            Some(Cursor::Field { .. })
        ));

        let full_rows = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Rows { fields: None, preview_fields: Default::default() },
        });
        assert!(matches!(
            qe.execute(&eng, &full_rows, ExecBudgets::default()).unwrap().next_cursor,
            Some(Cursor::Field { .. })
        ));

        // 4. `FuzzyLabel` exact `max_distance == 2` succeeds!
        let fz2 = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Score {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                spec: ScoreSpec::FuzzyLabel { field: fk, query: "pre00 hell".into(), max_distance: 2 },
            }),
            terminal: TerminalSpec::Ids,
        });
        assert!(qe.execute(&eng, &fz2, ExecBudgets::default()).is_ok());

        // 5. `ExactSum::add_repeated` rejects non-finite inputs + `ppr`/`leiden` accept exact `MAX_GRAPH_ITERATIONS`!
        let mut s = ExactSum::default();
        assert!(!s.add_repeated(f64::NAN, 1));
        assert!(!s.add_repeated(f64::INFINITY, 1));
        let g = CsrGraph {
            keys: vec![EntityKey(1), EntityKey(2)],
            offsets: vec![0, 1, 2],
            targets: vec![1, 0],
            weights: None,
        };
        assert!(ppr_cancellable(&g, &[(EntityKey(1), 1.0)], 0.85, MAX_GRAPH_ITERATIONS, 1e-6, None).is_ok());
        assert!(leiden_communities(&g, 1.0, 1, MAX_GRAPH_ITERATIONS, None).is_ok());

        // 6. PlanCache hit invalidates when an Order index stamp is corrupted WITHOUT bumping `maint_seq`!
        let ord_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: Some("en".into()) },
                after: None,
                limit: Some(3),
            }),
            terminal: TerminalSpec::Ids,
        });
        let o1 = qe.execute(&eng, &ord_plan, ExecBudgets::default()).unwrap();
        let o2 = qe.execute(&eng, &ord_plan, ExecBudgets::default()).unwrap();
        assert!(o2.explain.plan_cache_hit);
        assert!(o2.explain.order_pushdown.is_some());
        // Corrupt BOTH `ord_a` and `ord_b` stamps via raw write (no `maint_seq` bump!)
        {
            let mut w = eng.store().begin_write().unwrap();
            for name in ["ord_a", "ord_b"] {
                let def = sc.indexes.iter().find(|i| i.name == name).unwrap();
                let db = w.open_subdb(&def.tree_name(), DbFlags::DEFAULT).unwrap();
                w.put(db, &[0x00], &[0xEE; 32]).unwrap();
            }
            w.commit().unwrap();
        }
        let o3 = qe.execute(&eng, &ord_plan, ExecBudgets::default()).unwrap();
        assert!(!o3.explain.plan_cache_hit, "corrupted Order stamp must invalidate cached Order strategy");
        assert_eq!(o3.explain.order_pushdown, None);
        assert_eq!(o3.result, o1.result);

        // 7. Verify `try_pushdown_conjunct` actually pushes down In, Range, StartsWith, Contains, and Regex!
        for (filter, expected_tag) in [
            (FilterExpr::In(fk, vec![CanonicalValue::String("pre00 hello".into())]), "ValueIn("),
            (
                FilterExpr::Range {
                    field: fk,
                    low: Some((CanonicalValue::String("pre00".into()), true)),
                    high: Some((CanonicalValue::String("pre02".into()), true)),
                },
                "ValueRange(",
            ),
            (FilterExpr::StartsWith(fk, "pre00".into()), "ValuePrefix("),
            (FilterExpr::Contains(fk, "hello".into()), "TrigramContains("),
            (FilterExpr::Regex(fk, "hello".into()), "TrigramRegex("),
        ] {
            let p = LogicalPlan::new(LogicalNode::Terminal {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                    expr: filter,
                }),
                terminal: TerminalSpec::Ids,
            });
            let ans = qe.execute(&eng, &p, ExecBudgets::default()).unwrap();
            assert!(
                ans.explain.pushed_filters.iter().any(|s| s.contains(expected_tag)),
                "expected pushed filter tag {expected_tag} in {:?}",
                ans.explain.pushed_filters
            );
            if expected_tag.starts_with("Trigram") {
                assert!(
                    ans.explain.access_path.starts_with("TrigramIndex("),
                    "expected TrigramIndex access_path, got {}",
                    ans.explain.access_path
                );
                assert!(ans.explain.chosen_indexes.iter().any(|n| n.starts_with("tri_")));
            }
        }

        // 8. Stack 5: Top-K watermark recording on BOTH `try_covering_rows` and `eval_order_slice`,
        //    plus unbounded watched-scan streaming heap-budget check (kills non-equivalent skips at 1472 & 3970)!
        #[derive(Default)]
        struct CaptureRecorder {
            watermarks: usize,
            subdb_ranges: usize,
        }
        impl QueryReadRecorder for CaptureRecorder {
            fn record_subdb_range(&mut self, _index_id: IndexId, _low: &[u8], _high: &[u8]) {
                self.subdb_ranges += 1;
            }
            fn record_topk_watermark(
                &mut self,
                _type_id: TypeId,
                _field_id: FieldId,
                _dir: OrderDir,
                _boundary_val: &CanonicalValue,
                _boundary_key: EntityKey,
            ) {
                self.watermarks += 1;
            }
        }

        let mut cov_fm = FieldMask::empty();
        cov_fm.insert(fk);
        let cov_topk = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Rows { fields: Some(cov_fm.clone()), preview_fields: Default::default() },
        });
        let (ro, snap_sc) = eng.begin_read_pinned().unwrap();
        let mut rec_cov = CaptureRecorder::default();
        let cov_ans = qe.execute_in_txn(&eng, &ro, &snap_sc, &cov_topk, ExecBudgets::default(), &mut rec_cov).unwrap();
        assert!(cov_ans.explain.pushed_filters.iter().any(|s| s == "CoveringRows"));
        assert_eq!(rec_cov.watermarks, 1, "watched covering Top-K must record watermark (kills try_covering_rows !)");
        assert_eq!(rec_cov.subdb_ranges, 0, "watched covering Top-K must defer full subdb range");

        let ids_topk = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let mut rec_ids = CaptureRecorder::default();
        let _ = qe.execute_in_txn(&eng, &ro, &snap_sc, &ids_topk, ExecBudgets::default(), &mut rec_ids).unwrap();
        assert_eq!(
            rec_ids.watermarks, 1,
            "watched non-covering Top-K must record watermark (kills eval_order_slice !)"
        );
        assert_eq!(rec_ids.subdb_ranges, 0);

        // Unbounded (`limit: None`) watched OrderSlice with tiny heap budget (`max_heap_bytes = 64`):
        // must stream without charging eager Vec (`10 * 16 = 160 > 64`) -> kills `&& -> ||` in eval_order_slice!
        let unbounded_ord = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false })),
                order: OrderSpec::Field { field: fk, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: None,
            }),
            terminal: TerminalSpec::Count,
        });
        let mut rec_unb = CaptureRecorder::default();
        let tiny_budget = ExecBudgets { max_heap_bytes: 64, ..ExecBudgets::default() };
        let cnt_ans = qe.execute_in_txn(&eng, &ro, &snap_sc, &unbounded_ord, tiny_budget, &mut rec_unb).unwrap();
        assert_eq!(cnt_ans.result, QueryResult::Count(70));
        assert_eq!(rec_unb.watermarks, 0);
        assert!(rec_unb.subdb_ranges >= 1);
    }

    #[test]
    fn order_plan_aux_spillover_fallback_topk_cache_split_and_nested_order() {
        use elmdb_engine::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_wire::WireOp;

        // Verify `OrderPlan::order_index_id()` across all 8 variants.
        let sample_id = IndexId(7);
        assert_eq!(OrderPlan::TypeKeyOrder.order_index_id(), None);
        assert_eq!(OrderPlan::OrderIndex(sample_id).order_index_id(), Some(sample_id));
        assert_eq!(OrderPlan::ValueIndexScan(sample_id).order_index_id(), Some(sample_id));
        assert_eq!(OrderPlan::ValueKeyset(sample_id).order_index_id(), Some(sample_id));
        assert_eq!(OrderPlan::CompoundValueOrder(sample_id).order_index_id(), Some(sample_id));
        assert_eq!(OrderPlan::ScoreLimit { top_k_heap: true }.order_index_id(), None);
        assert_eq!(OrderPlan::ScoreLimit { top_k_heap: false }.order_index_id(), None);
        assert_eq!(OrderPlan::TopKHeap.order_index_id(), None);
        assert_eq!(OrderPlan::FullSort.order_index_id(), None);

        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_projections(
            SimKvStore::new(SimKvConfig::default()),
            SimClock::new(1_000),
            Arc::clone(&reg) as _,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("a".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        fields.insert("b".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        fields.insert("unindexed".into(), RawField { kind: RawFieldKind::Int64, optional: true, nullable: true });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "idx_b".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["b".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        indexes.insert(
            "idx_ab".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["a".into(), "b".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        let mut types = BTreeMap::new();
        types.insert("Item".into(), RawType { fields, indexes, ..Default::default() });
        eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        // Insert normal rows plus ONE row with a > 448 B `b` string so `idx_b` and `idx_ab` have `TAG_LONG` spillover!
        let long_b = "z".repeat(500);
        let ops = vec![
            WireOp::Create {
                type_name: "Item".into(),
                external_id: Some("i1".into()),
                fields: vec![
                    ("a".into(), CanonicalValue::String("g".into())),
                    ("b".into(), CanonicalValue::String("b1".into())),
                    ("unindexed".into(), CanonicalValue::Int(30)),
                ],
            },
            WireOp::Create {
                type_name: "Item".into(),
                external_id: Some("i2".into()),
                fields: vec![
                    ("a".into(), CanonicalValue::String("g".into())),
                    ("b".into(), CanonicalValue::String("b2".into())),
                    ("unindexed".into(), CanonicalValue::Int(10)),
                ],
            },
            WireOp::Create {
                type_name: "Item".into(),
                external_id: Some("i3".into()),
                fields: vec![
                    ("a".into(), CanonicalValue::String("g".into())),
                    ("b".into(), CanonicalValue::String(long_b)),
                    ("unindexed".into(), CanonicalValue::Int(20)),
                ],
            },
        ];
        eng.execute_batch(&ops).unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let td = sc.type_by_name("Item").unwrap();
        let tid = td.id;
        let fa = td.field_by_name("a").unwrap().id;
        let fb = td.field_by_name("b").unwrap().id;
        let fu = td.field_by_name("unindexed").unwrap().id;
        let k1 = elmdb_engine::lookup_ext_id_in_txn(&ro, &eng.dbs(), "i1").unwrap().unwrap();
        drop(ro);

        let qe = QueryEngine::default();
        let src = || LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false });

        // 1. Single-field `ValueIndexScan`, `ValueKeyset`, and `CompoundValueOrder` all fall back to `TopKHeap`
        //    when `TAG_LONG` aux spillover is present, and MUST report `explain.order_pushdown == None`!
        let scan_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(src()),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let scan_opt = qe.execute(&eng, &scan_plan, ExecBudgets::default()).unwrap();
        let scan_raw =
            qe.execute_with_mode(&eng, &scan_plan, ExecBudgets::default(), ExecMode::ForceUnoptimizedScan).unwrap();
        assert_eq!(scan_opt.result, scan_raw.result);
        assert_eq!(scan_opt.explain.order_pushdown, None, "aux-spillover fallback must leave order_pushdown None");
        assert!(scan_opt.explain.pushed_filters.iter().any(|s| s == "TopKHeap"));

        let keyset_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(src()),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: Some(Cursor::Field { value: CanonicalValue::String("b1".into()), key: k1 }),
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let ks_opt = qe.execute(&eng, &keyset_plan, ExecBudgets::default()).unwrap();
        let ks_raw =
            qe.execute_with_mode(&eng, &keyset_plan, ExecBudgets::default(), ExecMode::ForceUnoptimizedScan).unwrap();
        assert_eq!(ks_opt.result, ks_raw.result);
        assert_eq!(ks_opt.explain.order_pushdown, None, "aux-spillover keyset fallback must leave order_pushdown None");

        let comp_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(src()),
                    expr: FilterExpr::Eq(fa, CanonicalValue::String("g".into())),
                }),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let comp_opt = qe.execute(&eng, &comp_plan, ExecBudgets::default()).unwrap();
        let comp_raw =
            qe.execute_with_mode(&eng, &comp_plan, ExecBudgets::default(), ExecMode::ForceUnoptimizedScan).unwrap();
        assert_eq!(comp_opt.result, comp_raw.result);
        assert_eq!(
            comp_opt.explain.order_pushdown, None,
            "aux-spillover compound-order fallback must leave order_pushdown None"
        );

        // 2. PlanCache distinguishes `limit <= TOP_K_HEAP_THRESHOLD` (`TopKHeap`) vs `limit > TOP_K_HEAP_THRESHOLD` (`FullSort`)!
        let mk_unindexed = |lim: Option<u64>| {
            LogicalPlan::new(LogicalNode::Terminal {
                input: Box::new(LogicalNode::OrderSlice {
                    input: Box::new(src()),
                    order: OrderSpec::Field { field: fu, dir: OrderDir::Asc, locale: None },
                    after: None,
                    limit: lim,
                }),
                terminal: TerminalSpec::Ids,
            })
        };
        let topk_at_cap =
            qe.execute(&eng, &mk_unindexed(Some(TOP_K_HEAP_THRESHOLD as u64)), ExecBudgets::default()).unwrap();
        assert!(topk_at_cap.explain.pushed_filters.iter().any(|s| s == "TopKHeap"));
        let full_above_cap =
            qe.execute(&eng, &mk_unindexed(Some(TOP_K_HEAP_THRESHOLD as u64 + 1)), ExecBudgets::default()).unwrap();
        assert!(
            !full_above_cap.explain.plan_cache_hit,
            "limit above TOP_K_HEAP_THRESHOLD must not reuse TopKHeap cache entry"
        );
        assert!(!full_above_cap.explain.pushed_filters.iter().any(|s| s == "TopKHeap"));
        assert_eq!(topk_at_cap.result, full_above_cap.result);
        // Re-running `<= TOP_K_HEAP_THRESHOLD` hits the cached `TopKHeap` entry and returns exact sorted top-2 (`i2`, `i3`)!
        let topk_hit = qe.execute(&eng, &mk_unindexed(Some(2)), ExecBudgets::default()).unwrap();
        let topk_raw = qe
            .execute_with_mode(&eng, &mk_unindexed(Some(2)), ExecBudgets::default(), ExecMode::ForceUnoptimizedScan)
            .unwrap();
        assert!(topk_hit.explain.plan_cache_hit);
        assert!(topk_hit.explain.pushed_filters.iter().any(|s| s == "TopKHeap"));
        assert_eq!(topk_hit.result, topk_raw.result);

        // Verify exact `LimitShape` classification in `PlanShapeKey` (`None` vs `BoundedTopK` vs `Large`).
        let k_none = crate::cache::PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &mk_unindexed(None));
        let k_edge = crate::cache::PlanShapeKey::from_plan(
            LockScopeId::DEFAULT,
            1,
            0,
            &mk_unindexed(Some(TOP_K_HEAP_THRESHOLD as u64)),
        );
        let k_large = crate::cache::PlanShapeKey::from_plan(
            LockScopeId::DEFAULT,
            1,
            0,
            &mk_unindexed(Some(TOP_K_HEAP_THRESHOLD as u64 + 1)),
        );
        assert!(matches!(
            k_none.root,
            crate::cache::NodeShape::Terminal { input, .. }
                if matches!(*input, crate::cache::NodeShape::OrderSlice { limit: crate::cache::LimitShape::None, .. })
        ));
        assert!(matches!(
            k_edge.root,
            crate::cache::NodeShape::Terminal { input, .. }
                if matches!(*input, crate::cache::NodeShape::OrderSlice { limit: crate::cache::LimitShape::BoundedTopK, .. })
        ));
        assert!(matches!(
            k_large.root,
            crate::cache::NodeShape::Terminal { input, .. }
                if matches!(*input, crate::cache::NodeShape::OrderSlice { limit: crate::cache::LimitShape::Large, .. })
        ));

        // 3. `TypeKeyOrder` with `include_trashed: true` (non-live base_type!) is planned and cached cleanly!
        let tk_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: true })),
                order: OrderSpec::EntityKey(OrderDir::Asc),
                after: Some(Cursor::EntityKey(k1)),
                limit: Some(5),
            }),
            terminal: TerminalSpec::Ids,
        });
        let tk1 = qe.execute(&eng, &tk_plan, ExecBudgets::default()).unwrap();
        let tk2 = qe.execute(&eng, &tk_plan, ExecBudgets::default()).unwrap();
        let tk_raw =
            qe.execute_with_mode(&eng, &tk_plan, ExecBudgets::default(), ExecMode::ForceUnoptimizedScan).unwrap();
        assert_eq!(tk1.result, tk_raw.result);
        assert!(tk2.explain.plan_cache_hit);
        assert!(tk2.explain.pushed_filters.iter().any(|s| s == "TypeKeyOrder"));

        // 4. Nested `OrderSlice`: outer consumes cached `order_plan`, inner plans independently (`order_plan_consumed == true`)!
        let nested_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::OrderSlice {
                    input: Box::new(src()),
                    order: OrderSpec::EntityKey(OrderDir::Asc),
                    after: None,
                    limit: Some(2),
                }),
                order: OrderSpec::Field { field: fu, dir: OrderDir::Desc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let nested_opt = qe.execute(&eng, &nested_plan, ExecBudgets::default()).unwrap();
        let nested_raw =
            qe.execute_with_mode(&eng, &nested_plan, ExecBudgets::default(), ExecMode::ForceUnoptimizedScan).unwrap();
        assert_eq!(nested_opt.result, nested_raw.result);
        assert!(nested_opt.explain.pushed_filters.iter().any(|s| s == "TypeKeyOrder"));
        assert!(nested_opt.explain.pushed_filters.iter().any(|s| s == "TopKHeap"));

        // 5. `OrderSpec::Score(Asc)` over `LogicalNode::Score` must NOT select `OrderPlan::ScoreLimit`!
        let (ro2, sc2) = eng.begin_read_pinned().unwrap();
        let score_asc_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Score {
                    input: Box::new(src()),
                    spec: ScoreSpec::RecencyDecay { field: fu, half_life_ms: 1_000.0, now_ms: 100 },
                }),
                order: OrderSpec::Score(OrderDir::Asc),
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let (strat_asc, _) =
            optimize_plan(&ro2, &eng.dbs(), &sc2, &CollatorCache::default(), &score_asc_plan, None).unwrap();
        assert_eq!(strat_asc.order_plan, Some(OrderPlan::TopKHeap));
    }

    #[test]
    fn plan_cache_range_and_compound_overflow_cursor_chosen_index_and_covering_reuse() {
        use elmdb_engine::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_wire::WireOp;

        let mut fields = BTreeMap::new();
        for fname in ["a", "b", "c", "extra"] {
            fields.insert(fname.into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        }
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "idx_ab".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["a".into(), "b".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        indexes.insert(
            "idx_ac".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["a".into(), "c".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        indexes.insert(
            "idx_b".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["b".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        let raw_schema = RawSchema { types, relations: BTreeMap::new() };

        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_projections(
            SimKvStore::new(SimKvConfig::default()),
            SimClock::new(1_000),
            Arc::clone(&reg) as _,
        )
        .unwrap();
        eng.set_schema(&raw_schema).unwrap();
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("d1".into()),
                fields: vec![
                    ("a".into(), CanonicalValue::String("x".into())),
                    ("b".into(), CanonicalValue::String("b1".into())),
                    ("c".into(), CanonicalValue::String("y".into())),
                    ("extra".into(), CanonicalValue::String("e1".into())),
                ],
            },
            WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("d2".into()),
                fields: vec![
                    ("a".into(), CanonicalValue::String("x".into())),
                    ("b".into(), CanonicalValue::String("b2".into())),
                    ("c".into(), CanonicalValue::String("y".into())),
                    ("extra".into(), CanonicalValue::String("e2".into())),
                ],
            },
        ])
        .unwrap();

        let sc = eng.schema();
        let td = sc.type_by_name("Doc").unwrap();
        let tid = td.id;
        let fa = td.field_by_name("a").unwrap().id;
        let fb = td.field_by_name("b").unwrap().id;
        let fc = td.field_by_name("c").unwrap().id;
        let f_extra = td.field_by_name("extra").unwrap().id;
        let idx_ab_id = sc.indexes.iter().find(|i| i.name == "idx_ab").unwrap().id;
        let idx_ac_id = sc.indexes.iter().find(|i| i.name == "idx_ac").unwrap().id;
        let idx_b_id = sc.indexes.iter().find(|i| i.name == "idx_b").unwrap().id;
        let src = || LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false });

        let (ro, _) = eng.begin_read_pinned().unwrap();
        let collators = CollatorCache::default();
        let cache = PlanCache::new(64);

        // 1. Unindexable `Range` bound (> 448 B) MUST NOT poison PlanCache for a normal `Range` query,
        //    and cross-type `Range` must produce a distinct PlanShapeKey from same-type `Range`.
        let long_str = "z".repeat(460);
        let range_long_lo = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Range {
                    field: fb,
                    low: Some((CanonicalValue::String(long_str.clone()), true)),
                    high: None,
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        let range_short_lo = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Range {
                    field: fb,
                    low: Some((CanonicalValue::String("a".into()), true)),
                    high: None,
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        let range_long_hi = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Range { field: fb, low: None, high: Some((CanonicalValue::String(long_str), true)) },
            }),
            terminal: TerminalSpec::Ids,
        });
        let range_short_hi = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Range {
                    field: fb,
                    low: None,
                    high: Some((CanonicalValue::String("z".into()), true)),
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        let range_cross = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Range {
                    field: fb,
                    low: Some((CanonicalValue::Int(1), true)),
                    high: Some((CanonicalValue::String("z".into()), true)),
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        let range_same = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Range {
                    field: fb,
                    low: Some((CanonicalValue::String("a".into()), true)),
                    high: Some((CanonicalValue::String("z".into()), true)),
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        assert_ne!(
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &range_long_lo),
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &range_short_lo)
        );
        assert_ne!(
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &range_long_hi),
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &range_short_hi)
        );
        assert_ne!(
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &range_cross),
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &range_same)
        );

        // Direct check of `is_indexable_field_cursor` (kills `-> true` mutant).
        assert!(!crate::cache::is_indexable_field_cursor(None));
        assert!(!crate::cache::is_indexable_field_cursor(Some(&Cursor::Field {
            value: CanonicalValue::Null,
            key: EntityKey(1),
        })));
        assert!(crate::cache::is_indexable_field_cursor(Some(&Cursor::Field {
            value: CanonicalValue::Int(1),
            key: EntityKey(1),
        })));

        let (_, hit1) = optimize_plan(&ro, &eng.dbs(), &sc, &collators, &range_long_lo, Some(&cache)).unwrap();
        assert!(!hit1);
        let (strat_short, hit2) =
            optimize_plan(&ro, &eng.dbs(), &sc, &collators, &range_short_lo, Some(&cache)).unwrap();
        assert!(!hit2, "unindexable Range must not poison normal Range shape");
        assert!(strat_short.chosen_index.is_some());

        // 2. Compound `> 502 B` overflow (`Eq(a, 300B) AND Eq(b, 300B)`) bypasses `PlanCache::put` so
        //    normal short `Eq(a) AND Eq(b)` of the identical PlanShapeKey is never poisoned!
        let ov_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(src()),
                    expr: FilterExpr::And(vec![
                        FilterExpr::Eq(fa, CanonicalValue::String("a".repeat(300))),
                        FilterExpr::Eq(fb, CanonicalValue::String("b".repeat(300))),
                    ]),
                }),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(5),
            }),
            terminal: TerminalSpec::Ids,
        });
        let ok_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(src()),
                    expr: FilterExpr::And(vec![
                        FilterExpr::Eq(fa, CanonicalValue::String("x".into())),
                        FilterExpr::Eq(fb, CanonicalValue::String("b1".into())),
                    ]),
                }),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(5),
            }),
            terminal: TerminalSpec::Ids,
        });
        assert_eq!(
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &ov_plan),
            PlanShapeKey::from_plan(LockScopeId::DEFAULT, 1, 0, &ok_plan)
        );
        let (ov_strat, ov_hit) = optimize_plan(&ro, &eng.dbs(), &sc, &collators, &ov_plan, Some(&cache)).unwrap();
        assert!(!ov_hit);
        assert_eq!(ov_strat.order_plan, Some(OrderPlan::CompoundValueOrder(idx_b_id)));
        let (ok_strat, ok_hit) = optimize_plan(&ro, &eng.dbs(), &sc, &collators, &ok_plan, Some(&cache)).unwrap();
        assert!(!ok_hit, "compound overflow must skip PlanCache::put so short queries are not poisoned");
        assert_eq!(ok_strat.order_plan, Some(OrderPlan::CompoundValueOrder(idx_ab_id)));

        // Also verify Filter-only compound overflow skips PlanCache::put (kills `compound_overflow |= overflow` on Filter).
        let ov_filt_only = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::And(vec![
                    FilterExpr::Eq(fa, CanonicalValue::String("a".repeat(300))),
                    FilterExpr::Eq(fc, CanonicalValue::String("c".repeat(300))),
                ]),
            }),
            terminal: TerminalSpec::Ids,
        });
        let ok_filt_only = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::And(vec![
                    FilterExpr::Eq(fa, CanonicalValue::String("x".into())),
                    FilterExpr::Eq(fc, CanonicalValue::String("y".into())),
                ]),
            }),
            terminal: TerminalSpec::Ids,
        });
        let _ = optimize_plan(&ro, &eng.dbs(), &sc, &collators, &ov_filt_only, Some(&cache)).unwrap();
        let (ok_f_strat, ok_f_hit) =
            optimize_plan(&ro, &eng.dbs(), &sc, &collators, &ok_filt_only, Some(&cache)).unwrap();
        assert!(!ok_f_hit, "filter-only compound overflow must skip PlanCache::put");
        assert_eq!(ok_f_strat.chosen_index, Some(idx_ac_id));

        // 3. `after.is_some()` on `OrderSlice(Filter(Eq(a) AND Eq(c)), Field(b))` MUST choose 2-column
        //    filter index `idx_ac` (NOT 1-column `idx_ab`!), whereas `after: None` chooses `CompoundValueOrder(idx_ab)`.
        let filter_ac = || LogicalNode::Filter {
            input: Box::new(src()),
            expr: FilterExpr::And(vec![
                FilterExpr::Eq(fa, CanonicalValue::String("x".into())),
                FilterExpr::Eq(fc, CanonicalValue::String("y".into())),
            ]),
        };
        let no_after_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(filter_ac()),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(5),
            }),
            terminal: TerminalSpec::Ids,
        });
        let with_after_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(filter_ac()),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: Some(Cursor::Field { value: CanonicalValue::String("b1".into()), key: EntityKey(1) }),
                limit: Some(5),
            }),
            terminal: TerminalSpec::Ids,
        });
        let (s_no_after, _) = optimize_plan(&ro, &eng.dbs(), &sc, &collators, &no_after_plan, None).unwrap();
        assert_eq!(s_no_after.order_plan, Some(OrderPlan::CompoundValueOrder(idx_ab_id)));
        assert_eq!(s_no_after.chosen_index, Some(idx_ab_id));
        let (s_with_after, _) = optimize_plan(&ro, &eng.dbs(), &sc, &collators, &with_after_plan, None).unwrap();
        assert_eq!(s_with_after.order_plan, Some(OrderPlan::TopKHeap));
        assert_eq!(
            s_with_after.chosen_index,
            Some(idx_ac_id),
            "after.is_some() must choose 2-col filter index idx_ac instead of unusable order_aligned idx_ab"
        );
        drop(ro);

        // Warm-cache overflow parity: once `ok_plan` warms `CompoundValueOrder(idx_ab)` in PlanCache,
        // executing `ov_plan` hits the warm cache AND `bind_order_plan` falls back to narrower `idx_b`
        // (matching cold cache and `try_covering_rows` instead of dropping to `TopKHeap`).
        let qe_warm = QueryEngine::default();
        let warm_ok = qe_warm.execute(&eng, &ok_plan, ExecBudgets::default()).unwrap();
        assert_eq!(warm_ok.explain.order_pushdown.as_deref(), Some("idx_ab"));
        let warm_ov = qe_warm.execute(&eng, &ov_plan, ExecBudgets::default()).unwrap();
        assert!(warm_ov.explain.plan_cache_hit, "same PlanShapeKey must hit warm cache");
        assert_eq!(
            warm_ov.explain.order_pushdown.as_deref(),
            Some("idx_b"),
            "warm-cache compound overflow in bind_order_plan must fall back to narrower order-aligned idx_b"
        );

        // 4. Covering rows with `cached_strategy.order_plan` (`ValueIndexScan` and `CompoundValueOrder`)
        //    hit CoveringRows, while non-covered `f_extra` falls back cleanly before opening the sub-DB.
        let qe = QueryEngine::default();
        let mut cov_fm = FieldMask::empty();
        cov_fm.insert(fb);
        let cov_val_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(src()),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Rows { fields: Some(cov_fm), preview_fields: Default::default() },
        });
        let cov_val_ans = qe.execute(&eng, &cov_val_plan, ExecBudgets::default()).unwrap();
        assert!(cov_val_ans.explain.pushed_filters.iter().any(|s| s == "CoveringRows"));

        let mut ab_fm = FieldMask::empty();
        ab_fm.insert(fa);
        ab_fm.insert(fb);
        let cov_comp_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(src()),
                    expr: FilterExpr::Eq(fa, CanonicalValue::String("x".into())),
                }),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Rows { fields: Some(ab_fm), preview_fields: Default::default() },
        });
        let cov_comp_ans = qe.execute(&eng, &cov_comp_plan, ExecBudgets::default()).unwrap();
        assert!(cov_comp_ans.explain.pushed_filters.iter().any(|s| s == "CoveringRows"));

        let mut noncov_fm = FieldMask::empty();
        noncov_fm.insert(f_extra);
        let noncov_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(src()),
                order: OrderSpec::Field { field: fb, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Rows { fields: Some(noncov_fm), preview_fields: Default::default() },
        });
        let noncov_ans = qe.execute(&eng, &noncov_plan, ExecBudgets::default()).unwrap();
        assert!(!noncov_ans.explain.pushed_filters.iter().any(|s| s == "CoveringRows"));
    }

    #[test]
    fn jaccard_cardinality_hint_and_exec_jaccard_and_csr_post_collect_budget() {
        use elmdb_engine::{RawEndpoint, RawField, RawFieldKind, RawRelation, RawSchema, RawType};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{KvMut, KvWrite};
        use elmdb_wire::{EntityTarget, WireOp};

        let mut fields = BTreeMap::new();
        fields.insert("grp".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        let mut types = BTreeMap::new();
        types.insert("N".into(), RawType { fields, ..Default::default() });
        let ep = vec![RawEndpoint { source: "N".into(), target: "N".into() }];
        let mut relations = BTreeMap::new();
        relations.insert(
            "r11".into(),
            RawRelation { endpoints: ep.clone(), cardinality: Cardinality::OneToOne, ..Default::default() },
        );
        relations.insert(
            "r1m".into(),
            RawRelation { endpoints: ep.clone(), cardinality: Cardinality::OneToMany, ..Default::default() },
        );
        relations.insert(
            "rm1".into(),
            RawRelation { endpoints: ep.clone(), cardinality: Cardinality::ManyToOne, ..Default::default() },
        );
        relations.insert(
            "rmm".into(),
            RawRelation { endpoints: ep, cardinality: Cardinality::ManyToMany, ..Default::default() },
        );

        let eng = Engine::open(SimKvStore::new(SimKvConfig::default()), SimClock::new(1_000)).unwrap();
        eng.set_schema(&RawSchema { types, relations }).unwrap();
        let sc = eng.schema();
        let r11 = sc.relation_by_name("r11").unwrap().id;
        let r1m = sc.relation_by_name("r1m").unwrap().id;
        let rm1 = sc.relation_by_name("rm1").unwrap().id;
        let rmm = sc.relation_by_name("rmm").unwrap().id;

        // Exhaustive check of `jaccard_cardinality_hint` across all cardinalities, directions, and arities.
        assert_eq!(jaccard_cardinality_hint(&sc, &[r11], EdgeDir::Out), JaccardCardinalityHint::AlwaysEmpty);
        assert_eq!(jaccard_cardinality_hint(&sc, &[r11], EdgeDir::In), JaccardCardinalityHint::AlwaysEmpty);
        assert_eq!(jaccard_cardinality_hint(&sc, &[r11], EdgeDir::Both), JaccardCardinalityHint::General);
        assert_eq!(jaccard_cardinality_hint(&sc, &[r1m], EdgeDir::Out), JaccardCardinalityHint::AlwaysEmpty);
        assert_eq!(jaccard_cardinality_hint(&sc, &[r1m], EdgeDir::In), JaccardCardinalityHint::SinglePeerUnique);
        assert_eq!(jaccard_cardinality_hint(&sc, &[r1m], EdgeDir::Both), JaccardCardinalityHint::General);
        assert_eq!(jaccard_cardinality_hint(&sc, &[rm1], EdgeDir::Out), JaccardCardinalityHint::SinglePeerUnique);
        assert_eq!(jaccard_cardinality_hint(&sc, &[rm1], EdgeDir::In), JaccardCardinalityHint::AlwaysEmpty);
        assert_eq!(jaccard_cardinality_hint(&sc, &[rm1], EdgeDir::Both), JaccardCardinalityHint::General);
        assert_eq!(jaccard_cardinality_hint(&sc, &[rmm], EdgeDir::Out), JaccardCardinalityHint::General);
        assert_eq!(jaccard_cardinality_hint(&sc, &[rmm], EdgeDir::In), JaccardCardinalityHint::General);
        assert_eq!(jaccard_cardinality_hint(&sc, &[], EdgeDir::Out), JaccardCardinalityHint::General);
        assert_eq!(jaccard_cardinality_hint(&sc, &[r11, rm1], EdgeDir::Out), JaccardCardinalityHint::General);
        assert_eq!(jaccard_cardinality_hint(&sc, &[RelKindId(999)], EdgeDir::Out), JaccardCardinalityHint::General);

        // End-to-end Jaccard on AlwaysEmpty, SinglePeerUnique (Out/In), and ManyToMany with parallel edges!
        let mut ops = Vec::new();
        for name in ["a", "b", "c", "d"] {
            ops.push(WireOp::Create {
                type_name: "N".into(),
                external_id: Some(name.into()),
                fields: vec![("grp".into(), CanonicalValue::String("g".into()))],
            });
        }
        let mk_link = |kind: &str, s: &str, d: &str| WireOp::Link {
            rel_kind: kind.into(),
            source: EntityTarget::ExternalId(s.into()),
            target: EntityTarget::ExternalId(d.into()),
            weight: None,
            info: None,
        };
        ops.push(mk_link("r11", "a", "c"));
        ops.push(mk_link("rm1", "a", "c"));
        ops.push(mk_link("rm1", "b", "c"));
        ops.push(mk_link("r1m", "c", "a"));
        ops.push(mk_link("r1m", "c", "b"));
        ops.push(mk_link("rmm", "a", "c"));
        ops.push(mk_link("rmm", "b", "c"));
        ops.push(mk_link("rmm", "b", "d"));
        ops.push(mk_link("rmm", "b", "c"));
        eng.execute_batch(&ops).unwrap();

        let (ro, _) = eng.begin_read_pinned().unwrap();
        let dbs = eng.dbs();
        let ka = elmdb_engine::lookup_ext_id_in_txn(&ro, &dbs, "a").unwrap().unwrap();
        let kb = elmdb_engine::lookup_ext_id_in_txn(&ro, &dbs, "b").unwrap().unwrap();
        let kc = elmdb_engine::lookup_ext_id_in_txn(&ro, &dbs, "c").unwrap().unwrap();
        drop(ro);

        let tid = sc.type_by_name("N").unwrap().id;
        let f_grp = sc.type_by_name("N").unwrap().field_by_name("grp").unwrap().id;
        let qe = QueryEngine::default();
        let src = || LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false });

        // AlwaysEmpty cases match ForceUnoptimizedScan and return empty; verify Optimized performs
        // 0 adj reads while ForceUnoptimizedScan genuinely runs the General path (`> 0` adj reads)!
        struct AdjCountRecorder(usize);
        impl QueryReadRecorder for AdjCountRecorder {
            fn record_edge_adj(&mut self, _: EntityKey, _: &[RelKindId], _: EdgeDir) {
                self.0 += 1;
            }
        }
        let (ro_chk, sc_chk) = eng.begin_read_pinned().unwrap();
        for (rk, dir, seed) in [(r11, EdgeDir::Out, ka), (r1m, EdgeDir::Out, kc), (rm1, EdgeDir::In, kc)] {
            let plan = LogicalPlan::new(LogicalNode::GraphAnalyze {
                input: Box::new(src()),
                spec: GraphAnalyzeSpec::Jaccard { rel_kinds: vec![rk], dir, seed, top_k: 5 },
            });
            let mut rec_opt = AdjCountRecorder(0);
            let opt = qe.execute_in_txn(&eng, &ro_chk, &sc_chk, &plan, ExecBudgets::default(), &mut rec_opt).unwrap();
            let mut rec_raw = AdjCountRecorder(0);
            let raw = qe
                .execute_in_txn_with_mode(
                    &eng,
                    &ro_chk,
                    &sc_chk,
                    &plan,
                    ExecBudgets::default(),
                    &mut rec_raw,
                    ExecMode::ForceUnoptimizedScan,
                )
                .unwrap();
            assert_eq!(opt.result, raw.result);
            assert_eq!(opt.result, QueryResult::Hits(vec![]));
            assert_eq!(rec_opt.0, 0, "Optimized AlwaysEmpty must record 0 adj reads");
            assert!(rec_raw.0 > 0, "ForceUnoptimizedScan must bypass AlwaysEmpty and scan adj");
        }
        drop(ro_chk);

        for (rk, dir, expected_score) in [(rm1, EdgeDir::Out, 1.0), (r1m, EdgeDir::In, 1.0), (rmm, EdgeDir::Out, 0.5)] {
            let plan = LogicalPlan::new(LogicalNode::GraphAnalyze {
                input: Box::new(src()),
                spec: GraphAnalyzeSpec::Jaccard { rel_kinds: vec![rk], dir, seed: ka, top_k: 5 },
            });
            let opt = qe.execute(&eng, &plan, ExecBudgets::default()).unwrap();
            let raw =
                qe.execute_with_mode(&eng, &plan, ExecBudgets::default(), ExecMode::ForceUnoptimizedScan).unwrap();
            assert_eq!(opt.result, raw.result);
            let QueryResult::Hits(hits) = opt.result else { panic!("expected Hits") };
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].key, kb);
            assert!((hits[0].score - expected_score).abs() < 1e-12);
        }

        // `get_or_build_csr` general input path (`Filter(Source(Type))` -> WeakComponents):
        // 1. First run caches under `CsrSourceKey::Nodes`; second run hits `CsrCache::get_by_nodes` with zero clone.
        let filtered_csr_plan = LogicalPlan::new(LogicalNode::GraphAnalyze {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Eq(f_grp, CanonicalValue::String("g".into())),
            }),
            spec: GraphAnalyzeSpec::WeakComponents { rel_kinds: vec![rm1] },
        });
        let full_res = qe.execute(&eng, &filtered_csr_plan, ExecBudgets::default()).unwrap();
        assert!(matches!(full_res.result, QueryResult::GraphGroups(_)));
        let hit_res = qe.execute(&eng, &filtered_csr_plan, ExecBudgets::default()).unwrap();
        assert!(hit_res.explain.pushed_filters.iter().any(|s| s == "CsrCacheHit"));

        // 2. Exact budget (`32 collect + 60 CSR + 48 work = 140 B`) succeeds (`139 B` fails),
        //    while `max_heap_bytes = 80` (`remaining = 48 < 56`) fails inside `CsrGraph::build_tracked` on both paths.
        qe.clear_cache();
        let tight_ok = ExecBudgets { max_heap_bytes: 140, ..ExecBudgets::default() };
        assert!(qe.execute(&eng, &filtered_csr_plan, tight_ok).is_ok());
        qe.clear_cache();
        let tight_under = ExecBudgets { max_heap_bytes: 139, ..ExecBudgets::default() };
        assert_eq!(qe.execute(&eng, &filtered_csr_plan, tight_under).unwrap_err().code, ErrorCode::ResourceLimit);

        qe.clear_cache();
        let tight = ExecBudgets { max_heap_bytes: 80, ..ExecBudgets::default() };
        let cached_err = qe.execute(&eng, &filtered_csr_plan, tight).unwrap_err();
        assert_eq!(cached_err.code, ErrorCode::ResourceLimit);
        assert!(
            cached_err.message.contains("graph projection"),
            "general CSR cached path must fail inside CsrGraph::build_tracked before allocating full CSR, got: {}",
            cached_err.message
        );
        let uncached_err =
            qe.execute_with_mode(&eng, &filtered_csr_plan, tight, ExecMode::ForceUnoptimizedScan).unwrap_err();
        assert_eq!(uncached_err.code, ErrorCode::ResourceLimit);
        assert!(
            uncached_err.message.contains("graph projection"),
            "general CSR uncached path must fail inside CsrGraph::build_tracked before allocating full CSR, got: {}",
            uncached_err.message
        );

        // 3. Monotonic retry-uncached when `!include_trashed` filters out trashed keys:
        //    Create 9 trashed entities (`t0..t8`) plus 3 live (`a, b, c`) = 12 existing keys in `LiteralKeys`,
        //    and 55 extra `rmm` edges `a -> b` (58 live edges total: `approx_bytes = 3*12 + 58*4 = 268 B`,
        //    `heap_bytes = 3*8 + 4*4 + 58*4 = 272 B`, `work = 3*12 = 36 B`).
        //    `LiteralKeys` charges `12*16 = 192 B` + `collect_all_keys` `12*8 = 96 B` = `288 B`;
        //    `key_bytes = 12*8 + 1*2 = 98 B`, `12*12 = 144 B` -> cache-key threshold `remaining >= 242 B`.
        let mut trash_ops = Vec::new();
        for i in 0..9 {
            trash_ops.push(WireOp::Create {
                type_name: "N".into(),
                external_id: Some(format!("t{i}")),
                fields: vec![],
            });
            trash_ops.push(WireOp::Trash { target: EntityTarget::ExternalId(format!("t{i}")) });
        }
        for _ in 0..55 {
            trash_ops.push(mk_link("rmm", "a", "b"));
        }
        eng.execute_batch(&trash_ops).unwrap();
        let (ro_lit, _) = eng.begin_read_pinned().unwrap();
        let mut lit_keys = vec![ka, kb, kc];
        for i in 0..9 {
            lit_keys.push(elmdb_engine::lookup_ext_id_in_txn(&ro_lit, &eng.dbs(), &format!("t{i}")).unwrap().unwrap());
        }
        drop(ro_lit);
        let cliff_plan = LogicalPlan::new(LogicalNode::GraphAnalyze {
            input: Box::new(LogicalNode::Source(SourceSpec::LiteralKeys(lit_keys.clone()))),
            spec: GraphAnalyzeSpec::WeakComponents { rel_kinds: vec![rmm] },
        });
        // At `max_heap_bytes = 600` (`remaining = 312 >= 242`): `cache_key = Some(...)` -> `build_max_heap = 214 < 268`
        // fails, then uncached retry with `retry_opts.max_heap_bytes = 312 >= 268` SUCCEEDS (`288 + 272 + 36 = 596 <= 600`)!
        qe.clear_cache();
        assert!(qe.execute(&eng, &cliff_plan, ExecBudgets { max_heap_bytes: 600, ..ExecBudgets::default() }).is_ok());
        // At `max_heap_bytes = 530` (`remaining = 242 >= 242`, initial `opts.max_heap_bytes = 530 >= 268`):
        // `cache_key = Some(...)` -> first build fails (`144 < 268`), retry MUST use `remaining = 242 < 268` and fail
        // INSIDE `CsrGraph::build_tracked` ("graph projection") before allocating full CSR (kills deleting `max_heap_bytes`)!
        qe.clear_cache();
        let retry_err =
            qe.execute(&eng, &cliff_plan, ExecBudgets { max_heap_bytes: 530, ..ExecBudgets::default() }).unwrap_err();
        assert_eq!(retry_err.code, ErrorCode::ResourceLimit);
        assert!(
            retry_err.message.contains("graph projection"),
            "retry must fail inside CsrGraph::build_tracked, got: {}",
            retry_err.message
        );

        // Non-ResourceLimit error inside `build_tracked_csr` must NOT retry (kills `e.code == ResourceLimit -> true`).
        let store_corrupt = SimKvStore::new(SimKvConfig::default());
        let eng_c = Engine::open(store_corrupt.clone(), SimClock::new(1_000)).unwrap();
        let mut s_c = RawSchema::default();
        s_c.types.insert("N".into(), RawType::default());
        eng_c.set_schema(&s_c).unwrap();
        eng_c
            .execute_batch(&[WireOp::Create { type_name: "N".into(), external_id: Some("bad".into()), fields: vec![] }])
            .unwrap();
        let k_bad = eng_c.get_row("bad").unwrap().unwrap().key;
        {
            let mut w = eng_c.store().begin_write().unwrap();
            w.put(eng_c.dbs().entities, &k_bad.to_ne_bytes(), &[0xFF]).unwrap();
            w.commit().unwrap();
        }
        struct EntCountRec(usize);
        impl QueryReadRecorder for EntCountRec {
            fn record_point_entity(&mut self, _: EntityKey, _: &FieldMask) {
                self.0 += 1;
            }
        }
        let corrupt_plan = LogicalPlan::new(LogicalNode::GraphAnalyze {
            input: Box::new(LogicalNode::Source(SourceSpec::LiteralKeys(vec![k_bad]))),
            spec: GraphAnalyzeSpec::WeakComponents { rel_kinds: vec![] },
        });
        let (ro_c, sc_c) = eng_c.begin_read_pinned().unwrap();
        let mut rec_c = EntCountRec(0);
        let qe_c = QueryEngine::default();
        assert_eq!(
            qe_c.execute_in_txn(&eng_c, &ro_c, &sc_c, &corrupt_plan, ExecBudgets::default(), &mut rec_c)
                .unwrap_err()
                .code,
            ErrorCode::Corrupted
        );
        // 1 call in `eval_source(LiteralKeys)` + 1 call in `build_tracked_csr` == 2 (would be 3 if retried!).
        assert_eq!(rec_c.0, 2, "non-ResourceLimit error in build_tracked_csr must not retry");
    }

    #[test]
    fn zero_copy_predicate_single_scan_and_all_value_variants() {
        use elmdb_engine::{RawField, RawFieldKind, RawSchema, RawType};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_wire::WireOp;

        let mut fields = BTreeMap::new();
        fields.insert("s".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        fields.insert("n".into(), RawField { kind: RawFieldKind::Number, optional: true, nullable: true });
        fields.insert("i".into(), RawField { kind: RawFieldKind::Int64, optional: true, nullable: true });
        fields.insert("b".into(), RawField { kind: RawFieldKind::Boolean, optional: true, nullable: true });
        fields.insert("ts".into(), RawField { kind: RawFieldKind::Timestamp, optional: true, nullable: true });
        fields.insert("raw".into(), RawField { kind: RawFieldKind::Bytes, optional: true, nullable: true });
        fields.insert(
            "tags".into(),
            RawField {
                kind: RawFieldKind::List { of: Box::new(RawFieldKind::String) },
                optional: true,
                nullable: true,
            },
        );
        fields.insert("zstd_s".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        fields.insert("blob_s".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });

        let mut types = BTreeMap::new();
        types.insert("Item".into(), RawType { fields, ..Default::default() });
        let raw = RawSchema { types, relations: BTreeMap::new() };

        let store = SimKvStore::new(SimKvConfig::default());
        let clock = SimClock::new(10_000);
        let eng = Engine::open(store, clock).unwrap();
        eng.set_schema(&raw).unwrap();
        let sc = eng.schema();
        let td = sc.type_by_name("Item").unwrap();
        let tid = td.id;
        let f_s = td.field_by_name("s").unwrap().id;
        let f_n = td.field_by_name("n").unwrap().id;
        let f_i = td.field_by_name("i").unwrap().id;
        let f_b = td.field_by_name("b").unwrap().id;
        let f_ts = td.field_by_name("ts").unwrap().id;
        let f_raw = td.field_by_name("raw").unwrap().id;
        let f_tags = td.field_by_name("tags").unwrap().id;
        let f_zstd = td.field_by_name("zstd_s").unwrap().id;
        let f_blob = td.field_by_name("blob_s").unwrap().id;

        let zstd_payload = "needle-zstd-".repeat(40);
        let blob_payload = "needle-blob-".repeat(450);
        let ops = vec![
            WireOp::Create {
                type_name: "Item".into(),
                external_id: Some("e1".into()),
                fields: vec![
                    ("s".into(), CanonicalValue::String("alpha-one".into())),
                    ("n".into(), CanonicalValue::float(0.0).unwrap()),
                    ("i".into(), CanonicalValue::Int(10)),
                    ("b".into(), CanonicalValue::Bool(true)),
                    ("ts".into(), CanonicalValue::Timestamp { ms: 5_000, ns: 100 }),
                    ("raw".into(), CanonicalValue::Bytes(vec![1, 2, 3])),
                    ("tags".into(), CanonicalValue::Array(vec![CanonicalValue::String("RustLang".into())])),
                    ("zstd_s".into(), CanonicalValue::String(zstd_payload.clone())),
                    ("blob_s".into(), CanonicalValue::String(blob_payload.clone())),
                ],
            },
            WireOp::Create {
                type_name: "Item".into(),
                external_id: Some("e2".into()),
                fields: vec![
                    ("s".into(), CanonicalValue::String("beta-two".into())),
                    ("n".into(), CanonicalValue::float(25.5).unwrap()),
                    ("i".into(), CanonicalValue::Int((1i64 << 53) + 1)),
                    ("b".into(), CanonicalValue::Bool(false)),
                    ("ts".into(), CanonicalValue::Timestamp { ms: 9_000, ns: 0 }),
                    ("raw".into(), CanonicalValue::Bytes(vec![9, 8])),
                    ("tags".into(), CanonicalValue::Array(vec![CanonicalValue::String("Other".into())])),
                ],
            },
            WireOp::Create {
                type_name: "Item".into(),
                external_id: Some("e3".into()),
                fields: vec![("s".into(), CanonicalValue::Null), ("i".into(), CanonicalValue::Int(-(1i64 << 53)))],
            },
        ];
        eng.execute_batch(&ops).unwrap();
        let (ro, _) = eng.begin_read_pinned().unwrap();
        let dbs = eng.dbs();
        let k1 = elmdb_engine::lookup_ext_id_in_txn(&ro, &dbs, "e1").unwrap().unwrap();
        let k2 = elmdb_engine::lookup_ext_id_in_txn(&ro, &dbs, "e2").unwrap().unwrap();
        let k3 = elmdb_engine::lookup_ext_id_in_txn(&ro, &dbs, "e3").unwrap().unwrap();
        drop(ro);

        let qe = QueryEngine::default();
        let src = || LogicalNode::Source(SourceSpec::Type { type_id: tid, include_trashed: false });

        // Multi-conjunct AND across 10 predicates must parse `PackedRowRef` ONCE per row (`rows_scanned == 3`)!
        let multi_and = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::And(vec![
                    FilterExpr::StartsWith(f_s, "alpha".into()),
                    FilterExpr::Eq(f_n, CanonicalValue::Int(0)),
                    FilterExpr::Range {
                        field: f_i,
                        low: Some((CanonicalValue::float(9.5).unwrap(), true)),
                        high: Some((CanonicalValue::float(10.5).unwrap(), false)),
                    },
                    FilterExpr::Eq(f_b, CanonicalValue::Bool(true)),
                    FilterExpr::Range {
                        field: f_ts,
                        low: Some((CanonicalValue::Timestamp { ms: 5_000, ns: 50 }, true)),
                        high: Some((CanonicalValue::Timestamp { ms: 5_000, ns: 200 }, true)),
                    },
                    FilterExpr::Eq(f_raw, CanonicalValue::Bytes(vec![1, 2, 3])),
                    FilterExpr::Contains(f_tags, "rust".into()),
                    FilterExpr::Regex(f_zstd, "needle-zstd".into()),
                    FilterExpr::Contains(f_blob, "needle-blob".into()),
                    FilterExpr::IsPresent(f_s),
                ]),
            }),
            terminal: TerminalSpec::Ids,
        });
        let out = qe.execute(&eng, &multi_and, ExecBudgets::default()).unwrap();
        assert_eq!(out.result, QueryResult::Ids(vec![k1]));
        assert_eq!(out.explain.rows_scanned, 3, "multi-conjunct And must scan each candidate row once");

        // Exact > 2^53 Int vs Float comparison via zero-copy ValueRef: `(1 << 53) + 1 > (1 << 53) as f64`.
        let p53_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Range {
                    field: f_i,
                    low: Some((CanonicalValue::float((1i64 << 53) as f64).unwrap(), false)),
                    high: None,
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        assert_eq!(qe.execute(&eng, &p53_plan, ExecBudgets::default()).unwrap().result, QueryResult::Ids(vec![k2]));

        // IsNull matches explicit Null (e3) and absent fields; Ne matches non-equal rows.
        let null_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter { input: Box::new(src()), expr: FilterExpr::IsNull(f_s) }),
            terminal: TerminalSpec::Ids,
        });
        assert_eq!(qe.execute(&eng, &null_plan, ExecBudgets::default()).unwrap().result, QueryResult::Ids(vec![k3]));

        // Sum & RecencyDecay zero-copy paths.
        let sum_plan =
            LogicalPlan::new(LogicalNode::Terminal { input: Box::new(src()), terminal: TerminalSpec::Sum(f_n) });
        assert_eq!(qe.execute(&eng, &sum_plan, ExecBudgets::default()).unwrap().result, QueryResult::Sum(25.5));

        let decay_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Score {
                input: Box::new(src()),
                spec: ScoreSpec::RecencyDecay { field: f_ts, half_life_ms: 4_000.0, now_ms: 10_000 },
            }),
            terminal: TerminalSpec::Ids,
        });
        assert_eq!(
            qe.execute(&eng, &decay_plan, ExecBudgets::default()).unwrap().result,
            QueryResult::Ids(vec![k2, k1])
        );

        // Sum on Int64 (exact cancellation of `2^53 + 1` and `-2^53` plus `10` == `11.0`) & `rows_scanned`.
        let sum_i_plan =
            LogicalPlan::new(LogicalNode::Terminal { input: Box::new(src()), terminal: TerminalSpec::Sum(f_i) });
        let sum_i_out = qe.execute(&eng, &sum_i_plan, ExecBudgets::default()).unwrap();
        assert_eq!(sum_i_out.result, QueryResult::Sum(11.0));
        assert_eq!(sum_i_out.explain.rows_scanned, 3);

        // Ne, Not, and Regex over Array.
        let ne_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::And(vec![
                    FilterExpr::Ne(f_s, CanonicalValue::String("alpha-one".into())),
                    FilterExpr::Not(Box::new(FilterExpr::IsNull(f_s))),
                    FilterExpr::Regex(f_tags, "^Oth".into()),
                ]),
            }),
            terminal: TerminalSpec::Ids,
        });
        assert_eq!(qe.execute(&eng, &ne_plan, ExecBudgets::default()).unwrap().result, QueryResult::Ids(vec![k2]));

        // Standalone Regex filter must load via LazyPackedRow::Unloaded and increment rows_scanned for every row.
        let solo_re_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(src()),
                expr: FilterExpr::Regex(f_zstd, "needle-zstd".into()),
            }),
            terminal: TerminalSpec::Ids,
        });
        let solo_re_out = qe.execute(&eng, &solo_re_plan, ExecBudgets::default()).unwrap();
        assert_eq!(solo_re_out.result, QueryResult::Ids(vec![k1]));
        assert_eq!(solo_re_out.explain.rows_scanned, 3);

        // Exhaustive unit checks for `value_view_equal` and `compare_value_view` across all `ScalarRef` variants.
        assert!(value_view_equal(ValueView::Ref(ScalarRef::Null), &CanonicalValue::Null));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::Null), &CanonicalValue::Bool(false)));
        assert!(value_view_equal(ValueView::Ref(ScalarRef::Int(7)), &CanonicalValue::Int(7)));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::Int(7)), &CanonicalValue::Int(8)));
        assert!(value_view_equal(ValueView::Ref(ScalarRef::Float(0.0)), &CanonicalValue::Float(-0.0)));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::Float(1.0)), &CanonicalValue::Float(2.0)));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::Float(1.0)), &CanonicalValue::Float(f64::NAN)));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::Int(1)), &CanonicalValue::Float(f64::INFINITY)));
        assert!(value_view_equal(ValueView::Ref(ScalarRef::Float(5.0)), &CanonicalValue::Int(5)));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::Float(5.5)), &CanonicalValue::Int(5)));
        assert!(value_view_equal(
            ValueView::Ref(ScalarRef::Timestamp { ms: 10, ns: 20 }),
            &CanonicalValue::Timestamp { ms: 10, ns: 20 }
        ));
        assert!(!value_view_equal(
            ValueView::Ref(ScalarRef::Timestamp { ms: 10, ns: 20 }),
            &CanonicalValue::Timestamp { ms: 10, ns: 21 }
        ));
        assert!(!value_view_equal(
            ValueView::Ref(ScalarRef::Timestamp { ms: 10, ns: 20 }),
            &CanonicalValue::Timestamp { ms: 11, ns: 20 }
        ));
        assert!(value_view_equal(ValueView::Ref(ScalarRef::EntityRef(42)), &CanonicalValue::EntityRef(42)));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::EntityRef(42)), &CanonicalValue::EntityRef(43)));
        assert!(value_view_equal(
            ValueView::Ref(ScalarRef::DanglingRef("a")),
            &CanonicalValue::DanglingRef("a".into())
        ));
        assert!(!value_view_equal(
            ValueView::Ref(ScalarRef::DanglingRef("a")),
            &CanonicalValue::DanglingRef("b".into())
        ));
        assert!(value_view_equal(ValueView::Ref(ScalarRef::String("hi")), &CanonicalValue::String("hi".into())));
        assert!(!value_view_equal(ValueView::Ref(ScalarRef::String("hi")), &CanonicalValue::String("lo".into())));

        assert_eq!(
            compare_value_view(ValueView::Ref(ScalarRef::Bool(false)), &CanonicalValue::Bool(true)),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_value_view(ValueView::Ref(ScalarRef::EntityRef(1)), &CanonicalValue::EntityRef(2)),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_value_view(ValueView::Ref(ScalarRef::String("a")), &CanonicalValue::String("b".into())),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_value_view(ValueView::Ref(ScalarRef::DanglingRef("a")), &CanonicalValue::DanglingRef("b".into())),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_value_view(ValueView::Ref(ScalarRef::Float(0.0)), &CanonicalValue::Float(-0.0)),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_value_view(ValueView::Ref(ScalarRef::Float(1.0)), &CanonicalValue::Float(f64::INFINITY)),
            None
        );
        assert_eq!(
            compare_value_view(ValueView::Ref(ScalarRef::Float(f64::INFINITY)), &CanonicalValue::Float(1.0)),
            None
        );
        assert_eq!(compare_value_view(ValueView::Ref(ScalarRef::Float(f64::INFINITY)), &CanonicalValue::Int(1)), None);
        assert_eq!(compare_value_view(ValueView::Ref(ScalarRef::Int(1)), &CanonicalValue::Float(f64::NAN)), None);
    }

    #[test]
    fn try_bind_filtered_value_order_selects_matching_single_field_index() {
        use elmdb_engine::catalog::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_engine::commit::Engine;
        use elmdb_projections::registry::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvBytes, KvCursor, KvRead, StorageError, SubDbHandle};
        use elmdb_wire::WireOp;
        use std::ops::Bound;

        /// Thin `KvRead` wrapper that enables `count_in` over `SimKvStore` so selectivity-driven
        /// `FilteredValueOrder` planning is directly exercised in `elmdb-query` unit tests.
        struct CountedRead<'a, R: KvRead>(&'a R);

        impl<'a, R: KvRead> KvRead for CountedRead<'a, R> {
            type Cursor<'c>
                = R::Cursor<'c>
            where
                Self: 'c;

            fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
                self.0.get(db, key)
            }

            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.0.cursor(db)
            }

            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.0.entries(db)
            }

            fn count_in(
                &self,
                db: SubDbHandle,
                start: Bound<&[u8]>,
                end: Bound<&[u8]>,
            ) -> std::result::Result<Option<u64>, StorageError> {
                let mut cur = self.0.cursor(db)?;
                let mut entry = match start {
                    Bound::Unbounded => cur.first()?,
                    Bound::Included(k) => cur.seek_ge(k)?,
                    Bound::Excluded(k) => match cur.seek_ge(k)? {
                        Some((found, _)) if found.as_ref() == k => cur.next()?,
                        other => other,
                    },
                };
                let mut count = 0u64;
                while let Some((k, _)) = entry {
                    let in_end = match end {
                        Bound::Unbounded => true,
                        Bound::Included(hi) => k.as_ref() <= hi,
                        Bound::Excluded(hi) => k.as_ref() < hi,
                    };
                    if !in_end {
                        break;
                    }
                    count += 1;
                    entry = cur.next()?;
                }
                Ok(Some(count))
            }

            fn txnid(&self) -> u64 {
                self.0.txnid()
            }

            fn is_read_only(&self) -> bool {
                self.0.is_read_only()
            }

            fn open_subdb_existing(
                &self,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.0.open_subdb_existing(name, flags)
            }

            fn is_integer_key(&self, db: SubDbHandle) -> std::result::Result<bool, StorageError> {
                self.0.is_integer_key(db)
            }
        }

        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_projections(
            SimKvStore::new(SimKvConfig::default()),
            SimClock::new(1_000),
            Arc::clone(&reg) as _,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("status".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        fields.insert("priority".into(), RawField { kind: RawFieldKind::Integer, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "a_idx_status".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["status".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        indexes.insert(
            "b_idx_compound".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["priority".into(), "status".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        indexes.insert(
            "z_idx_priority".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["priority".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        let mut types = BTreeMap::new();
        types.insert("Task".into(), RawType { fields, indexes, ..Default::default() });
        eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        let ops: Vec<WireOp> = (0..40i64)
            .map(|i| WireOp::Create {
                type_name: "Task".into(),
                external_id: Some(format!("t-{i:02}")),
                fields: vec![
                    ("status".into(), CanonicalValue::String(if i < 36 { "open" } else { "urgent" }.into())),
                    ("priority".into(), CanonicalValue::Int(i)),
                ],
            })
            .collect();
        eng.execute_batch(&ops).unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let task_t = sc.type_by_name("Task").unwrap();
        let f_status = task_t.field_by_name("status").unwrap().id;
        let f_priority = task_t.field_by_name("priority").unwrap().id;

        let counted_ro = CountedRead(&ro);
        let mut noop = NoopReadRecorder;
        let collators = CollatorCache::default();
        let mut ctx = ExecCtx {
            txn: &counted_ro,
            dbs: eng.dbs(),
            schema: &sc,
            scope: None,
            recorder: &mut noop,
            budgets: ExecBudgets::default(),
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            force_unoptimized: false,
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
            collect_ext_ids: false,
            cache_raw_rows: false,
            regex_cache: FxHashMap::default(),
            cached_strategy: None,
            order_plan_consumed: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            explain: ExplainPlan::default(),
        };

        let open_filter = LogicalNode::Filter {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: task_t.id, include_trashed: false })),
            expr: FilterExpr::Eq(f_status, CanonicalValue::String("open".into())),
        };
        let order = OrderSpec::Field { field: f_priority, dir: OrderDir::Asc, locale: None };
        let bound = try_bind_filtered_value_order(&mut ctx, &open_filter, &order, None, Some(5)).unwrap();
        match bound {
            Some(BoundOrderPlan::FilteredValueOrder { idx, .. }) => {
                assert_eq!(idx.name, "z_idx_priority");
                assert_eq!(idx.type_id, task_t.id);
            }
            _ => panic!("expected FilteredValueOrder(z_idx_priority)"),
        }

        // Low-selectivity filter ("urgent": 4 of 40 rows -> 2*5*40=400 >= 4*4=16) must decline.
        let urgent_filter = LogicalNode::Filter {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: task_t.id, include_trashed: false })),
            expr: FilterExpr::Eq(f_status, CanonicalValue::String("urgent".into())),
        };
        assert!(try_bind_filtered_value_order(&mut ctx, &urgent_filter, &order, None, Some(5)).unwrap().is_none());
    }

    #[test]
    fn count_type_keys_fast_path_respects_force_unoptimized_records_once_and_sets_explain() {
        use elmdb_engine::catalog::{RawField, RawFieldKind, RawSchema, RawType};
        use elmdb_engine::commit::Engine;
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvBytes, KvCursor, KvRead, StorageError, SubDbHandle};
        use elmdb_wire::{EntityTarget, WireOp};
        use std::cell::Cell;
        use std::ops::Bound;

        struct SpyCountedRead<'a, R: KvRead> {
            inner: &'a R,
            count_in_calls: Cell<usize>,
            entity_db: SubDbHandle,
            entity_get_calls: Cell<usize>,
        }

        impl<'a, R: KvRead> KvRead for SpyCountedRead<'a, R> {
            type Cursor<'c>
                = R::Cursor<'c>
            where
                Self: 'c;

            fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
                if db == self.entity_db {
                    self.entity_get_calls.set(self.entity_get_calls.get() + 1);
                }
                self.inner.get(db, key)
            }

            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.inner.cursor(db)
            }

            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.inner.entries(db)
            }

            fn count_in(
                &self,
                db: SubDbHandle,
                start: Bound<&[u8]>,
                end: Bound<&[u8]>,
            ) -> std::result::Result<Option<u64>, StorageError> {
                self.count_in_calls.set(self.count_in_calls.get() + 1);
                let mut cur = self.inner.cursor(db)?;
                let mut entry = match start {
                    Bound::Unbounded => cur.first()?,
                    Bound::Included(k) => cur.seek_ge(k)?,
                    Bound::Excluded(k) => match cur.seek_ge(k)? {
                        Some((found, _)) if found.as_ref() == k => cur.next()?,
                        other => other,
                    },
                };
                let mut count = 0u64;
                while let Some((k, _)) = entry {
                    let in_end = match end {
                        Bound::Unbounded => true,
                        Bound::Included(hi) => k.as_ref() <= hi,
                        Bound::Excluded(hi) => k.as_ref() < hi,
                    };
                    if !in_end {
                        break;
                    }
                    count += 1;
                    entry = cur.next()?;
                }
                Ok(Some(count))
            }

            fn txnid(&self) -> u64 {
                self.inner.txnid()
            }

            fn is_read_only(&self) -> bool {
                self.inner.is_read_only()
            }

            fn open_subdb_existing(
                &self,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_existing(name, flags)
            }

            fn is_integer_key(&self, db: SubDbHandle) -> std::result::Result<bool, StorageError> {
                self.inner.is_integer_key(db)
            }
        }

        #[derive(Default)]
        struct SpyRecorder {
            type_scans: Vec<TypeId>,
        }

        impl QueryReadRecorder for SpyRecorder {
            fn record_type_scan(&mut self, type_id: TypeId) {
                self.type_scans.push(type_id);
            }
        }

        let eng = Engine::open(SimKvStore::new(SimKvConfig::default()), SimClock::new(1_000)).unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("n".into(), RawField { kind: RawFieldKind::Integer, optional: false, nullable: false });
        let mut types = BTreeMap::new();
        types.insert("A".into(), RawType { fields: fields.clone(), indexes: BTreeMap::new(), ..Default::default() });
        types.insert("B".into(), RawType { fields, indexes: BTreeMap::new(), ..Default::default() });
        eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        eng.execute_batch(&[
            WireOp::Create {
                type_name: "A".into(),
                external_id: Some("a1".into()),
                fields: vec![("n".into(), CanonicalValue::Int(1))],
            },
            WireOp::Create {
                type_name: "A".into(),
                external_id: Some("a2".into()),
                fields: vec![("n".into(), CanonicalValue::Int(2))],
            },
            WireOp::Create {
                type_name: "B".into(),
                external_id: Some("b1".into()),
                fields: vec![("n".into(), CanonicalValue::Int(3))],
            },
            WireOp::Trash { target: EntityTarget::ExternalId("a2".into()) },
        ])
        .unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let tid_a = sc.type_by_name("A").unwrap().id;
        let tid_b = sc.type_by_name("B").unwrap().id;
        let qe = QueryEngine::new(16);

        let single_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid_a, include_trashed: false })),
            terminal: TerminalSpec::Count,
        });
        let multi_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Types {
                type_ids: vec![tid_a, tid_b, tid_a],
                include_trashed: true,
            })),
            terminal: TerminalSpec::Count,
        });

        // 1. Optimized mode with counted backend: uses `count_in`, sets `count_pushdown = true`, records once per type.
        let spy_ro = SpyCountedRead {
            inner: &ro,
            count_in_calls: Cell::new(0),
            entity_db: eng.dbs().entities,
            entity_get_calls: Cell::new(0),
        };
        let mut rec = SpyRecorder::default();
        let out_opt = qe
            .execute_with_dbs(
                &spy_ro,
                eng.dbs(),
                &sc,
                &single_plan,
                ExecBudgets::default(),
                &mut rec,
                ExecMode::Optimized,
            )
            .unwrap();
        assert_eq!(out_opt.result, QueryResult::Count(1));
        assert!(out_opt.explain.count_pushdown, "count fast path must report explain.count_pushdown == true");
        assert_eq!(spy_ro.count_in_calls.get(), 1);
        assert_eq!(rec.type_scans, vec![tid_a]);

        let spy_ro_multi = SpyCountedRead {
            inner: &ro,
            count_in_calls: Cell::new(0),
            entity_db: eng.dbs().entities,
            entity_get_calls: Cell::new(0),
        };
        let mut rec_multi = SpyRecorder::default();
        let out_multi = qe
            .execute_with_dbs(
                &spy_ro_multi,
                eng.dbs(),
                &sc,
                &multi_plan,
                ExecBudgets::default(),
                &mut rec_multi,
                ExecMode::Optimized,
            )
            .unwrap();
        assert_eq!(out_multi.result, QueryResult::Count(3));
        assert!(out_multi.explain.count_pushdown, "Types count fast path must report explain.count_pushdown == true");
        assert_eq!(spy_ro_multi.count_in_calls.get(), 4);
        assert_eq!(rec_multi.type_scans, vec![tid_a, tid_b]);

        // 2. ForceUnoptimizedScan must NEVER take the `count_type_keys` fast path (differential oracle independence).
        let spy_ro_unopt = SpyCountedRead {
            inner: &ro,
            count_in_calls: Cell::new(0),
            entity_db: eng.dbs().entities,
            entity_get_calls: Cell::new(0),
        };
        let mut rec_unopt = SpyRecorder::default();
        let out_unopt = qe
            .execute_with_dbs(
                &spy_ro_unopt,
                eng.dbs(),
                &sc,
                &single_plan,
                ExecBudgets::default(),
                &mut rec_unopt,
                ExecMode::ForceUnoptimizedScan,
            )
            .unwrap();
        assert_eq!(out_unopt.result, QueryResult::Count(1));
        assert_eq!(spy_ro_unopt.count_in_calls.get(), 0, "ForceUnoptimizedScan must bypass count_type_keys fast path");
        assert!(!out_unopt.explain.count_pushdown);

        // 3. Non-counted backend (plain SimKvStore returning None): must NOT double-record `record_type_scan`.
        let mut rec_sim_single = SpyRecorder::default();
        let out_sim_single = qe
            .execute_with_dbs(
                &ro,
                eng.dbs(),
                &sc,
                &single_plan,
                ExecBudgets::default(),
                &mut rec_sim_single,
                ExecMode::Optimized,
            )
            .unwrap();
        assert_eq!(out_sim_single.result, QueryResult::Count(1));
        assert_eq!(
            rec_sim_single.type_scans,
            vec![tid_a],
            "non-counted fallback must record type scan once, not twice"
        );

        let mut rec_sim_multi = SpyRecorder::default();
        let out_sim_multi = qe
            .execute_with_dbs(
                &ro,
                eng.dbs(),
                &sc,
                &multi_plan,
                ExecBudgets::default(),
                &mut rec_sim_multi,
                ExecMode::Optimized,
            )
            .unwrap();
        assert_eq!(out_sim_multi.result, QueryResult::Count(3));
        assert_eq!(
            rec_sim_multi.type_scans,
            vec![tid_a, tid_b],
            "non-counted Types fallback must record each type scan once, not twice"
        );

        // 4. Kill mutants on `StreamOp::next_batch` (`*include_trashed || ctx.force_unoptimized`) and
        //    `eval_source(Types)` (`ctx.force_unoptimized && !*include_trashed`):
        //    4a. Single-type `include_trashed: true` in Optimized mode must return BOTH live + trashed.
        let single_trashed_ids = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: tid_a, include_trashed: true })),
            terminal: TerminalSpec::Ids,
        });
        let out_st = qe
            .execute_with_dbs(
                &ro,
                eng.dbs(),
                &sc,
                &single_trashed_ids,
                ExecBudgets::default(),
                &mut NoopReadRecorder,
                ExecMode::Optimized,
            )
            .unwrap();
        assert!(matches!(out_st.result, QueryResult::Ids(ref v) if v.len() == 2));

        //    4b. Multi-type `include_trashed: true` in ForceUnoptimizedScan must return all 3 entities (incl. trashed).
        let multi_trashed_ids = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Types {
                type_ids: vec![tid_a, tid_b],
                include_trashed: true,
            })),
            terminal: TerminalSpec::Ids,
        });
        let out_mt_unopt = qe
            .execute_with_dbs(
                &ro,
                eng.dbs(),
                &sc,
                &multi_trashed_ids,
                ExecBudgets::default(),
                &mut NoopReadRecorder,
                ExecMode::ForceUnoptimizedScan,
            )
            .unwrap();
        assert!(matches!(out_mt_unopt.result, QueryResult::Ids(ref v) if v.len() == 3));

        //    4c. Multi-type `include_trashed: false` in Optimized mode must do 0 `dbs.entities` reads!
        let multi_live_ids = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Types {
                type_ids: vec![tid_a, tid_b],
                include_trashed: false,
            })),
            terminal: TerminalSpec::Ids,
        });
        let spy_live = SpyCountedRead {
            inner: &ro,
            count_in_calls: Cell::new(0),
            entity_db: eng.dbs().entities,
            entity_get_calls: Cell::new(0),
        };
        let out_ml_opt = qe
            .execute_with_dbs(
                &spy_live,
                eng.dbs(),
                &sc,
                &multi_live_ids,
                ExecBudgets::default(),
                &mut NoopReadRecorder,
                ExecMode::Optimized,
            )
            .unwrap();
        assert!(matches!(out_ml_opt.result, QueryResult::Ids(ref v) if v.len() == 2));
        assert_eq!(
            spy_live.entity_get_calls.get(),
            0,
            "Optimized Types(include_trashed=false) must read 0 entity headers"
        );
    }

    /// M5: `try_covering_rows` over rows with large unprojected fields must NOT populate
    /// `raw_row_cache` with dead unprojected row bytes and starve `max_heap_bytes`.
    #[test]
    fn m5_covering_rows_must_not_starve_heap_budget_with_unprojected_raw_row_cache() {
        use elmdb_engine::catalog::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_engine::commit::Engine;
        use elmdb_projections::registry::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_wire::WireOp;

        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_projections(
            SimKvStore::new(SimKvConfig::default()),
            SimClock::new(1_000),
            Arc::clone(&reg) as _,
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("score".into(), RawField { kind: RawFieldKind::Integer, optional: false, nullable: false });
        fields.insert("body".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "by_score".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["score".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, indexes, ..Default::default() });
        eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        // 120 docs each with a 3,000-byte unprojected inline `body` and an 8-byte indexed `score`.
        // Projected output `{ score }` for 120 rows needs ~17 KiB (fits easily in 28 KiB),
        // but if `try_covering_rows` caches unprojected `body` rows up to `max_heap_bytes / 2` (14 KiB),
        // only 14 KiB remain for the output -> `BudgetExceeded`!
        let ops: Vec<WireOp> = (0..120i64)
            .map(|i| {
                // Pseudo-random xorshift64 printable ASCII (~3,500 B, below 4 KiB blob spill
                // threshold) so per-field zstd cannot compress it away.
                let mut x = (i as u64).wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let body: String = (0..3500usize)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        (b'!' + (x % 90) as u8) as char
                    })
                    .collect();
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some(format!("doc-{i:04}")),
                    fields: vec![
                        ("score".into(), CanonicalValue::Int(i)),
                        ("body".into(), CanonicalValue::String(body)),
                    ],
                }
            })
            .collect();
        eng.execute_batch(&ops).unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let td = sc.type_by_name("Doc").unwrap();
        let f_score = td.field_by_name("score").unwrap().id;
        let mut mask = FieldMask::empty();
        mask.insert(f_score);

        let plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td.id, include_trashed: false })),
                order: OrderSpec::Field { field: f_score, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(120),
            }),
            terminal: TerminalSpec::Rows { fields: Some(mask), preview_fields: Default::default() },
        });

        let qe = QueryEngine::new(16);
        let mut noop = NoopReadRecorder;
        // Tight heap budget (20 KiB): fits 120 projected `{ score }` rows (~15 KiB),
        // but fails with `BudgetExceeded` if `try_covering_rows` burns 10 KiB on dead `raw_row_cache`!
        let tight = ExecBudgets { max_heap_bytes: 20 * 1024, ..ExecBudgets::default() };
        let out = qe
            .execute_with_dbs(&ro, eng.dbs(), &sc, &plan, tight, &mut noop, ExecMode::Optimized)
            .expect("covering projection of 120 int fields must fit in 20 KiB without caching unprojected body bytes");
        match out.result {
            QueryResult::Rows(rows) => assert_eq!(rows.len(), 120),
            other => panic!("expected Rows(120), got {other:?}"),
        }
    }

    #[test]
    fn read_header_meta_caches_live_rows_and_skips_caching_trashed_rows() {
        use elmdb_engine::catalog::{RawField, RawFieldKind, RawSchema, RawType};
        use elmdb_engine::commit::Engine;
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_wire::{EntityTarget, WireOp};
        use std::collections::BTreeMap;

        let store = SimKvStore::new(SimKvConfig::default());
        let clock = SimClock::new(1_000);
        let eng = Engine::open(store, clock).unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("title".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
        let mut types = BTreeMap::new();
        types.insert("Doc".into(), RawType { fields, ..Default::default() });
        eng.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        eng.execute_batch(&[
            WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("live-1".into()),
                fields: vec![("title".into(), CanonicalValue::String("alive".into()))],
            },
            WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("trashed-1".into()),
                fields: vec![("title".into(), CanonicalValue::String("binned".into()))],
            },
            WireOp::Trash { target: EntityTarget::ExternalId("trashed-1".into()) },
        ])
        .unwrap();
        let live_key = eng.get_row("live-1").unwrap().expect("live row").key;
        let trashed_key = eng.get_row("trashed-1").unwrap().expect("trashed row").key;

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let collators = CollatorCache::default();
        let mut noop = NoopReadRecorder;
        let mut ctx = ExecCtx {
            txn: &ro,
            schema: &sc,
            dbs: eng.dbs(),
            scope: None,
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            cached_strategy: None,
            order_plan_consumed: false,
            budgets: ExecBudgets::default(),
            recorder: &mut noop,
            explain: ExplainPlan::default(),
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
            collect_ext_ids: false,
            cache_raw_rows: true,
            regex_cache: FxHashMap::default(),
            force_unoptimized: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
        };

        // Live row: `read_header_meta` must cache raw bytes so subsequent reads avoid a second get.
        let (_, is_trashed_live) = ctx.read_header_meta(live_key).unwrap().expect("live row exists");
        assert!(!is_trashed_live);
        assert!(ctx.raw_row_cache.contains_key(&live_key), "live row must be cached in raw_row_cache");

        // Trashed row: `read_header_meta` must NOT pollute `raw_row_cache`.
        let (_, is_trashed_binned) = ctx.read_header_meta(trashed_key).unwrap().expect("trashed row exists");
        assert!(is_trashed_binned);
        assert!(!ctx.raw_row_cache.contains_key(&trashed_key), "trashed row must not be cached in raw_row_cache");

        // `with_field_view` hitting `raw_row_cache` must increment `explain.rows_scanned += 1`
        // (kills `+= -> -=` and `+= -> *=` at `with_field_view`).
        let title_fid = sc.type_by_name("Doc").unwrap().field_by_name("title").unwrap().id;
        for expected_scans in 1..=2u64 {
            let seen = ctx
                .with_field_view(live_key, title_fid, |v| {
                    Ok(matches!(v, Some(ValueView::Ref(ScalarRef::String("alive")))))
                })
                .unwrap();
            assert_eq!(seen, Some(true));
            assert_eq!(ctx.explain.rows_scanned, expected_scans);
        }

        // `read_field` returns decoded `CanonicalValue` from `raw_row_cache`.
        assert_eq!(ctx.read_field(live_key, title_fid).unwrap(), Some(Some(CanonicalValue::String("alive".into()))));

        // `take_raw_row` must return the cached bytes and release `heap_used`.
        assert!(ctx.heap_used > 0);
        let raw = ctx.take_raw_row(live_key).expect("live row must be present in raw_row_cache");
        assert!(!raw.is_empty());
        assert_eq!(ctx.heap_used, 0);
        assert!(ctx.take_raw_row(live_key).is_none());
    }

    #[test]
    fn eval_terminal_batch_fetch_cursor_field_fuzzy_dfa_and_rank_not_ready() {
        use elmdb_engine::catalog::{
            RawEndpoint, RawField, RawFieldKind, RawIndex, RawIndexKind, RawRelation, RawSchema, RawType,
        };
        use elmdb_projections::state::{BuildState, write_build_state};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{KvBytes, KvRead, StorageError, SubDbHandle};
        use elmdb_wire::{EntityTarget, WireOp};
        use std::sync::Mutex;

        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();

        let mut raw = RawSchema::default();
        let mut fields = BTreeMap::new();
        fields.insert("title".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false });
        fields.insert("priority".into(), RawField { kind: RawFieldKind::Integer, optional: true, nullable: false });
        fields.insert("pad".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false });
        let mut note_indexes = BTreeMap::new();
        note_indexes.insert(
            "idx_note_title".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["title".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        raw.types.insert("Note".into(), RawType { fields, indexes: note_indexes, ..Default::default() });
        let mut other_indexes = BTreeMap::new();
        other_indexes.insert(
            "idx_other_rank".into(),
            RawIndex { kind: RawIndexKind::Rank { relations: vec!["REL".into()], weighted: false } },
        );
        raw.types.insert("Other".into(), RawType { indexes: other_indexes, ..Default::default() });
        raw.relations.insert(
            "REL".into(),
            RawRelation {
                endpoints: vec![RawEndpoint { source: "Other".into(), target: "Other".into() }],
                ..Default::default()
            },
        );
        eng.set_schema(&raw).unwrap();

        let pad = "x".repeat(400);
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "Note".into(),
                external_id: Some("n1".into()),
                fields: vec![
                    ("title".into(), CanonicalValue::String("alpha".into())),
                    ("priority".into(), CanonicalValue::Int(10)),
                    ("pad".into(), CanonicalValue::String(pad.clone())),
                ],
            },
            WireOp::Create {
                type_name: "Note".into(),
                external_id: Some("n2".into()),
                fields: vec![
                    ("title".into(), CanonicalValue::String("beta".into())),
                    ("priority".into(), CanonicalValue::Int(20)),
                    ("pad".into(), CanonicalValue::String(pad.clone())),
                ],
            },
            WireOp::Create {
                type_name: "Note".into(),
                external_id: Some("n3".into()),
                fields: vec![
                    ("title".into(), CanonicalValue::String("gamma".into())),
                    ("priority".into(), CanonicalValue::Int(30)),
                    ("pad".into(), CanonicalValue::String(pad)),
                ],
            },
            WireOp::Create { type_name: "Other".into(), external_id: Some("o1".into()), fields: vec![] },
            WireOp::Create { type_name: "Other".into(), external_id: Some("o2".into()), fields: vec![] },
            WireOp::Link {
                rel_kind: "REL".into(),
                source: EntityTarget::ExternalId("o1".into()),
                target: EntityTarget::ExternalId("o2".into()),
                weight: None,
                info: None,
            },
        ])
        .unwrap();

        let sc_init = eng.schema();
        let note_tid = sc_init.type_by_name("Note").unwrap().id;
        let other_tid = sc_init.type_by_name("Other").unwrap().id;
        let rel_id = sc_init.relation_by_name("REL").unwrap().id;
        let title_fid = sc_init.type_by_name("Note").unwrap().field_by_name("title").unwrap().id;
        let prio_fid = sc_init.type_by_name("Note").unwrap().field_by_name("priority").unwrap().id;
        let title_idx_def = sc_init.indexes.iter().find(|i| i.name == "idx_note_title").unwrap().clone();
        let other_rank_def = sc_init.indexes.iter().find(|i| i.name == "idx_other_rank").unwrap().clone();
        let other_rank_id = other_rank_def.id;
        let n1_key = eng.get_row("n1").unwrap().unwrap().key;

        // Populate `idx_note_title` Ready and `idx_other_rank` (then mark rank Building to test `IndexNotReady`).
        eng.run_maintenance_write(|txn, _schema, dbs| {
            let vdb = txn.open_subdb(&title_idx_def.tree_name(), DbFlags::DEFAULT)?;
            let n1_row = elmdb_engine::read_packed_row(txn, dbs, n1_key)?.unwrap();
            elmdb_projections::value::apply_delta(
                txn,
                dbs,
                elmdb_projections::value::ValueIndexSpec {
                    db: vdb,
                    index_name: "idx_note_title",
                    fields: &[title_fid],
                    unique: false,
                    store_ext_id: true,
                    include: &[],
                    preview_field: None,
                },
                n1_key,
                None,
                Some(&n1_row),
            )?;
            write_build_state(txn, dbs, title_idx_def.id, &BuildState::Ready)?;
            let db = txn.open_subdb(&other_rank_def.tree_name(), DbFlags::DEFAULT)?;
            elmdb_projections::rank::rebuild_in_txn(txn, dbs, db, other_tid, &[rel_id], false, true)?;
            write_build_state(
                txn,
                dbs,
                other_rank_id,
                &BuildState::Building { built_up_to: EntityKey(0), high_water: EntityKey(10) },
            )?;
            Ok(())
        })
        .unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let collators = CollatorCache::default();
        let mut title_only = FieldMask::empty();
        title_only.insert(title_fid);
        let note_src = LogicalNode::Source(SourceSpec::Type { type_id: note_tid, include_trashed: false });

        // 1. `eval_terminal` cursor_order_field (`*l > 0`) with unprojected order field `priority`.
        let order_node = LogicalNode::OrderSlice {
            input: Box::new(note_src.clone()),
            order: OrderSpec::Field { field: prio_fid, dir: OrderDir::Asc, locale: None },
            after: None,
            limit: Some(1),
        };
        let mut noop = NoopReadRecorder;
        let mut ctx_cur = ExecCtx {
            txn: &ro,
            schema: &sc,
            dbs: eng.dbs(),
            scope: None,
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            cached_strategy: None,
            order_plan_consumed: false,
            budgets: ExecBudgets::default(),
            recorder: &mut noop,
            explain: ExplainPlan::default(),
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            cache_raw_rows: true,
            regex_cache: FxHashMap::default(),
            force_unoptimized: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            collect_ext_ids: false,
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
        };
        let _ = eval_terminal(
            &mut ctx_cur,
            &order_node,
            &TerminalSpec::Rows { fields: Some(title_only.clone()), preview_fields: Default::default() },
        )
        .unwrap();
        assert_eq!(
            ctx_cur.last_cursor_field_value.map(|(_, _, v)| v),
            Some(CanonicalValue::Int(10)),
            "limit > 0 with unprojected order field must capture last_cursor_field_value"
        );

        // 2. `eval_terminal` `batch_raw` sorted prefetch (`>= -> <`) and fallback `rows_scanned += 1` (`+= -> *=`).
        struct EntityGetSpy<'a, R: KvRead> {
            inner: &'a R,
            entities_db: SubDbHandle,
            keys_seen: Mutex<Vec<u64>>,
        }
        impl<'a, R: KvRead> KvRead for EntityGetSpy<'a, R> {
            type Cursor<'c>
                = R::Cursor<'c>
            where
                Self: 'c;
            fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
                if db == self.entities_db && key.len() == 8 {
                    let ek = u64::from_ne_bytes(key.try_into().unwrap());
                    self.keys_seen.lock().unwrap().push(ek);
                }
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

        let desc_node = LogicalNode::OrderSlice {
            input: Box::new(note_src.clone()),
            order: OrderSpec::EntityKey(OrderDir::Desc),
            after: None,
            limit: Some(3),
        };
        let spy = EntityGetSpy { inner: &ro, entities_db: eng.dbs().entities, keys_seen: Mutex::new(Vec::new()) };
        let mut noop_spy = NoopReadRecorder;
        let mut ctx_spy = ExecCtx {
            txn: &spy,
            schema: &sc,
            dbs: eng.dbs(),
            scope: None,
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            cached_strategy: None,
            order_plan_consumed: false,
            budgets: ExecBudgets::default(),
            recorder: &mut noop_spy,
            explain: ExplainPlan::default(),
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            cache_raw_rows: true,
            regex_cache: FxHashMap::default(),
            force_unoptimized: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            collect_ext_ids: false,
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
        };
        let _ = eval_terminal(
            &mut ctx_spy,
            &desc_node,
            &TerminalSpec::Rows { fields: Some(title_only.clone()), preview_fields: Default::default() },
        )
        .unwrap();
        assert_eq!(ctx_spy.explain.rows_scanned, 3);
        let seen = spy.keys_seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        assert!(
            seen.windows(2).all(|w| w[0] < w[1]),
            "batch_raw sorted prefetch must read entities in ascending EntityKey order, got {seen:?}"
        );

        // Tight max_heap_bytes so batch_raw prefetches 1-2 rows and breaks, forcing the fallback
        // `ctx.txn.get` path to execute `ctx.explain.rows_scanned += 1` on the remaining row.
        let mut noop_tight = NoopReadRecorder;
        let mut ctx_tight = ExecCtx {
            txn: &ro,
            schema: &sc,
            dbs: eng.dbs(),
            scope: None,
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            cached_strategy: None,
            order_plan_consumed: false,
            budgets: ExecBudgets { max_heap_bytes: 500, ..ExecBudgets::default() },
            recorder: &mut noop_tight,
            explain: ExplainPlan::default(),
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            cache_raw_rows: true,
            regex_cache: FxHashMap::default(),
            force_unoptimized: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            collect_ext_ids: false,
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
        };
        let _ = eval_terminal(
            &mut ctx_tight,
            &desc_node,
            &TerminalSpec::Rows { fields: Some(title_only), preview_fields: Default::default() },
        )
        .unwrap();
        assert_eq!(ctx_tight.explain.rows_scanned, 3);

        // 3. `eval_score` `FuzzyLabel` fast path (uses GuidedFuzzyDfa on ready single-field Value index)
        // AND `eval_score_signal` `RankIndex` not-ready check (`!ctx.is_index_ready`).
        let mut noop_score = NoopReadRecorder;
        let mut ctx = ExecCtx {
            txn: &ro,
            schema: &sc,
            dbs: eng.dbs(),
            scope: None,
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            cached_strategy: None,
            order_plan_consumed: false,
            budgets: ExecBudgets::default(),
            recorder: &mut noop_score,
            explain: ExplainPlan::default(),
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            cache_raw_rows: true,
            regex_cache: FxHashMap::default(),
            force_unoptimized: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            collect_ext_ids: false,
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
        };
        let fuzzy = ScoreSpec::FuzzyLabel { field: title_fid, query: "alpha".into(), max_distance: 1 };
        let stream = eval_score(&mut ctx, &note_src, &fuzzy, None).unwrap();
        let hits = collect_all_pairs(&mut ctx, stream, 16).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            ctx.explain.pushed_filters.iter().any(|s| s == "GuidedFuzzyDfa"),
            "ready single-field Value index must take GuidedFuzzyDfa fast path"
        );

        // Not-ready Rank index must return `ErrorCode::IndexNotReady`.
        let rank_err =
            eval_score_signal(&mut ctx, &note_src, &ScoreSpec::RankIndex { index_id: other_rank_id }, None, None)
                .unwrap_err();
        assert_eq!(rank_err.code, ErrorCode::IndexNotReady);

        // Mark `idx_other_rank` Ready, then verify:
        // (a) `RankIndex` succeeds when Ready (kills `delete !` on `!ctx.is_index_ready`), and
        // (b) `Fuse` over `Source(Type(Note))` with `RankIndex(Other)` returns empty (kills match-guard `-> true`).
        drop(ro);
        eng.run_maintenance_write(|txn, _schema, dbs| {
            write_build_state(txn, dbs, other_rank_id, &BuildState::Ready)?;
            Ok(())
        })
        .unwrap();
        let (ro2, sc2) = eng.begin_read_pinned().unwrap();
        let mut noop2 = NoopReadRecorder;
        let mut ctx2 = ExecCtx {
            txn: &ro2,
            schema: &sc2,
            dbs: eng.dbs(),
            scope: None,
            collators: &collators,
            csr_cache: None,
            meta_cache: None,
            cached_strategy: None,
            order_plan_consumed: false,
            budgets: ExecBudgets::default(),
            recorder: &mut noop2,
            explain: ExplainPlan::default(),
            heap_used: 0,
            row_cache: FxHashMap::default(),
            raw_row_cache: FxHashMap::default(),
            visibility_cache: FxHashMap::default(),
            cache_raw_rows: true,
            regex_cache: FxHashMap::default(),
            force_unoptimized: false,
            last_emitted_pair: None,
            last_cursor_field_value: None,
            collect_ext_ids: false,
            resolved_ext_ids: FxHashMap::default(),
            resolved_ext_ids_bytes: 0,
        };
        let ready_hits =
            eval_score_signal(&mut ctx2, &note_src, &ScoreSpec::RankIndex { index_id: other_rank_id }, None, None)
                .unwrap();
        assert!(!ready_hits.is_empty(), "ready rank index on Other should have entries");

        let fuse_spec = ScoreSpec::Fuse {
            inputs: vec![(ScoreSpec::RankIndex { index_id: other_rank_id }, 1.0)],
            method: FuseMethod::Rrf { k: 60.0 },
        };
        let fuse_stream = eval_score(&mut ctx2, &note_src, &fuse_spec, None).unwrap();
        let fuse_hits = collect_all_pairs(&mut ctx2, fuse_stream, 16).unwrap();
        assert!(fuse_hits.is_empty(), "Fuse on Note source must filter out Other rank hits");
    }

    #[test]
    fn stage1c_shared_query_engine_isolates_caches_across_dbs_and_unscoped_bypass_and_count_guard() {
        use std::collections::BTreeMap;

        use elmdb_engine::{Engine, RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::state::{BuildState, write_build_state};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::DbFlags;
        use elmdb_wire::WireOp;

        let make_eng = |_path: &str, idx_field: &str, rows: &[(&str, &str, &str)]| {
            let store = SimKvStore::new(SimKvConfig::default());
            let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
            let mut raw = RawSchema::default();
            let mut fields = BTreeMap::new();
            fields.insert("a".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
            fields.insert("b".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
            let mut indexes = BTreeMap::new();
            indexes.insert(
                "idx_primary".into(),
                RawIndex {
                    kind: RawIndexKind::Value {
                        fields: vec![idx_field.into()],
                        unique: false,
                        store_ext_id: true,
                        include: vec![],
                        preview_field: None,
                    },
                },
            );
            raw.types.insert("Item".into(), RawType { fields, indexes, ..Default::default() });
            let mut other_fields = BTreeMap::new();
            other_fields.insert("a".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
            raw.types.insert("Other".into(), RawType { fields: other_fields, ..Default::default() });
            eng.set_schema(&raw).unwrap();

            let ops: Vec<WireOp> = rows
                .iter()
                .map(|(id, a, b)| WireOp::Create {
                    type_name: "Item".into(),
                    external_id: Some((*id).into()),
                    fields: vec![
                        ("a".into(), CanonicalValue::String((*a).into())),
                        ("b".into(), CanonicalValue::String((*b).into())),
                    ],
                })
                .collect();
            eng.execute_batch(&ops).unwrap();

            let sc = eng.schema();
            let idx_def = sc.indexes.iter().find(|d| d.name == "idx_primary").unwrap().clone();
            let fid = sc.type_by_name("Item").unwrap().field_by_name(idx_field).unwrap().id;
            let keys: Vec<EntityKey> = rows.iter().map(|(id, _, _)| eng.get_row(id).unwrap().unwrap().key).collect();
            eng.run_maintenance_write(|txn, _schema, dbs| {
                let vdb = txn.open_subdb(&idx_def.tree_name(), DbFlags::DEFAULT)?;
                for k in &keys {
                    let row = elmdb_engine::read_packed_row(txn, dbs, *k)?.unwrap();
                    elmdb_projections::value::apply_delta(
                        txn,
                        dbs,
                        elmdb_projections::value::ValueIndexSpec {
                            db: vdb,
                            index_name: "idx_primary",
                            fields: &[fid],
                            unique: false,
                            store_ext_id: true,
                            include: &[],
                            preview_field: None,
                        },
                        *k,
                        None,
                        Some(&row),
                    )?;
                }
                write_build_state(txn, dbs, idx_def.id, &BuildState::Ready)?;
                Ok(())
            })
            .unwrap();
            eng
        };

        // Two distinct engines with IDENTICAL (schema_epoch=1, maint_seq=1) and index id 1 on DIFFERENT fields (`a` vs `b`)!
        let eng_a = make_eng("/sim-a", "a", &[("a1", "hit", "miss"), ("a2", "hit", "miss")]);
        let eng_b = make_eng("/sim-b", "b", &[("b1", "hit", "miss"), ("b2", "other", "hit"), ("b3", "other", "hit")]);

        let qe = QueryEngine::new(64);
        let item_tid = eng_a.schema().type_by_name("Item").unwrap().id;
        let f_a = eng_a.schema().type_by_name("Item").unwrap().field_by_name("a").unwrap().id;
        let f_b = eng_b.schema().type_by_name("Item").unwrap().field_by_name("b").unwrap().id;
        let other_tid = eng_a.schema().type_by_name("Other").unwrap().id;

        let count_a_plan = LogicalPlan {
            root: LogicalNode::Terminal {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(LogicalNode::Source(SourceSpec::Type {
                        type_id: item_tid,
                        include_trashed: false,
                    })),
                    expr: FilterExpr::Eq(f_a, CanonicalValue::String("hit".into())),
                }),
                terminal: TerminalSpec::Count,
            },
        };

        // Execute on Engine A (populates PlanCache with `chosen_index = Some(idx_primary)` + `use_count_pushdown = true`),
        // then execute IDENTICAL plan on Engine B (where `idx_primary` indexes `b`, NOT `a`!).
        let out_a = qe.execute(&eng_a, &count_a_plan, ExecBudgets::default()).unwrap();
        assert!(matches!(out_a.result, QueryResult::Count(2)));
        assert!(out_a.explain.access_path.starts_with("O1CountPushdown"));
        assert_eq!(out_a.explain.rows_scanned, 0);

        let out_b = qe.execute(&eng_b, &count_a_plan, ExecBudgets::default()).unwrap();
        assert!(
            matches!(out_b.result, QueryResult::Count(1)),
            "shared QueryEngine must not reuse Engine A's PlanCache entry on Engine B; got {:?}",
            out_b.result
        );
        assert!(
            !out_b.explain.access_path.starts_with("O1CountPushdown"),
            "Engine B has no index on field `a` and must not take O1CountPushdown"
        );

        // Unscoped `execute_with_dbs` must bypass PlanCache completely (`scope: None`).
        qe.clear_cache();
        let (ro_a, sc_a) = eng_a.begin_read_pinned().unwrap();
        let maint_a = elmdb_engine::read_maint_seq(&ro_a, &eng_a.dbs()).unwrap();
        let mut noop = NoopReadRecorder;
        let out_unscoped = qe
            .execute_with_dbs(
                &ro_a,
                eng_a.dbs(),
                &sc_a,
                &count_a_plan,
                ExecBudgets::default(),
                &mut noop,
                ExecMode::Optimized,
            )
            .unwrap();
        assert!(matches!(out_unscoped.result, QueryResult::Count(2)));
        assert_eq!(qe.cache_stats().entries, 0, "unscoped execute_with_dbs must not insert into PlanCache");

        // Directly verify the `Count` fast-path defense-in-depth guard at lines 1126-1131 rejects a poisoned
        // `PlanCache` entry whose `chosen_index` belongs to a different field (`f_b`), different type (`Other`),
        // or `include_trashed: true`.
        let idx_a_id = sc_a.indexes.iter().find(|d| d.name == "idx_primary").unwrap().id;
        let poisoned_strat = crate::CachedStrategy {
            access_label: "O1CountPushdown(poisoned)".into(),
            chosen_index: Some(idx_a_id),
            use_count_pushdown: true,
            order_plan: None,
            use_trigram_index: None,
        };
        let scope_a = eng_a.store_lock_scope_id();
        drop(ro_a);

        // 1. Mismatched field (`f_b` vs index on `f_a`): must NOT return 2 from index on `f_a`, must fall back and return 0!
        let wrong_field_plan = LogicalPlan {
            root: LogicalNode::Terminal {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(LogicalNode::Source(SourceSpec::Type {
                        type_id: item_tid,
                        include_trashed: false,
                    })),
                    expr: FilterExpr::Eq(f_b, CanonicalValue::String("hit".into())),
                }),
                terminal: TerminalSpec::Count,
            },
        };
        qe.plan_cache.put(
            crate::PlanShapeKey::from_plan(scope_a, sc_a.epoch, maint_a, &wrong_field_plan),
            poisoned_strat.clone(),
        );
        let wrong_field_out = qe.execute(&eng_a, &wrong_field_plan, ExecBudgets::default()).unwrap();
        assert!(matches!(wrong_field_out.result, QueryResult::Count(0)));
        assert!(wrong_field_out.explain.rows_scanned > 0);

        // 2. Mismatched type (`Other` vs index on `Item`): must fall back and return 0!
        let wrong_type_plan = LogicalPlan {
            root: LogicalNode::Terminal {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(LogicalNode::Source(SourceSpec::Type {
                        type_id: other_tid,
                        include_trashed: false,
                    })),
                    expr: FilterExpr::Eq(f_a, CanonicalValue::String("hit".into())),
                }),
                terminal: TerminalSpec::Count,
            },
        };
        qe.plan_cache.put(
            crate::PlanShapeKey::from_plan(scope_a, sc_a.epoch, maint_a, &wrong_type_plan),
            poisoned_strat.clone(),
        );
        let wrong_type_out = qe.execute(&eng_a, &wrong_type_plan, ExecBudgets::default()).unwrap();
        assert!(matches!(wrong_type_out.result, QueryResult::Count(0)));

        // 3. `include_trashed: true` must bypass O1CountPushdown even when `chosen_index` matches `(type_id, [field])`!
        let trashed_plan = LogicalPlan {
            root: LogicalNode::Terminal {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: item_tid, include_trashed: true })),
                    expr: FilterExpr::Eq(f_a, CanonicalValue::String("hit".into())),
                }),
                terminal: TerminalSpec::Count,
            },
        };
        qe.plan_cache.put(crate::PlanShapeKey::from_plan(scope_a, sc_a.epoch, maint_a, &trashed_plan), poisoned_strat);
        let trashed_out = qe.execute(&eng_a, &trashed_plan, ExecBudgets::default()).unwrap();
        assert!(matches!(trashed_out.result, QueryResult::Count(2)));
        assert!(trashed_out.explain.rows_scanned > 0, "include_trashed: true must bypass O1CountPushdown");
    }

    #[test]
    fn stage3a_covering_preview_zero_primary_gets_and_untruncated_order_cursor() {
        use elmdb_engine::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{KvBytes, KvRead, SubDbHandle};
        use elmdb_wire::WireOp;
        use std::cell::Cell;
        use std::sync::Arc;

        struct CountingReadTxn<'a, R: KvRead> {
            inner: &'a R,
            entities_db: SubDbHandle,
            entity_gets: Cell<usize>,
        }
        impl<R: KvRead> KvRead for CountingReadTxn<'_, R> {
            type Cursor<'b>
                = R::Cursor<'b>
            where
                Self: 'b;
            fn get(
                &self,
                db: SubDbHandle,
                key: &[u8],
            ) -> std::result::Result<Option<KvBytes<'_>>, elmdb_storage::StorageError> {
                if db == self.entities_db {
                    self.entity_gets.set(self.entity_gets.get() + 1);
                }
                self.inner.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, elmdb_storage::StorageError> {
                self.inner.cursor(db)
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, elmdb_storage::StorageError> {
                self.inner.entries(db)
            }
            fn open_subdb_existing(
                &self,
                name: &str,
                flags: elmdb_storage::DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, elmdb_storage::StorageError> {
                self.inner.open_subdb_existing(name, flags)
            }
            fn txnid(&self) -> u64 {
                self.inner.txnid()
            }
        }

        let mut fields = BTreeMap::new();
        fields.insert("k".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false });
        fields.insert("meta".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false });
        fields.insert("text".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false });

        let mut indexes = BTreeMap::new();
        // Two tied single-field covering indexes on `k` (kills `BestSingleCovering` `> -> >=` tie-break!).
        indexes.insert(
            "idx_a".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["k".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec!["meta".into(), "text".into()],
                    preview_field: Some(("text".into(), 100)),
                },
            },
        );
        indexes.insert(
            "idx_b".into(),
            RawIndex {
                kind: RawIndexKind::Value {
                    fields: vec!["k".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec!["meta".into(), "text".into()],
                    preview_field: Some(("text".into(), 100)),
                },
            },
        );
        let schema = RawSchema {
            types: BTreeMap::from([(
                "Doc".into(),
                RawType { fields, indexes, additional_fields: false, ..Default::default() },
            )]),
            relations: BTreeMap::new(),
        };
        let store = SimKvStore::new(SimKvConfig::default());
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_options(store, SimClock::default(), reg as _, false).unwrap();
        eng.set_schema(&schema).unwrap();

        // Row 1: emoji right at byte 98 so `DeferredWithPreview` has len=98 (< idx_max=100, `preview_trimmed == false`).
        // Row 2: metadata-heavy so `preview_trimmed == true` (trimmed preview < 100 B).
        let emoji_text = format!("{}🦀{}", "x".repeat(98), "y".repeat(2000));
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("d1".into()),
                fields: vec![
                    ("k".into(), CanonicalValue::String("alpha-001".into())),
                    ("meta".into(), CanonicalValue::String("ok".into())),
                    ("text".into(), CanonicalValue::String(emoji_text)),
                ],
            },
            WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("d2".into()),
                fields: vec![
                    ("k".into(), CanonicalValue::String("alpha-002".into())),
                    ("meta".into(), CanonicalValue::String("m".repeat(800))),
                    ("text".into(), CanonicalValue::String("z".repeat(2000))),
                ],
            },
        ])
        .unwrap();

        let td = eng.schema().type_by_name("Doc").unwrap().clone();
        let f_k = td.field_by_name("k").unwrap().id;
        let f_text = td.field_by_name("text").unwrap().id;
        let qe = QueryEngine::default();
        let (ro, sc) = eng.begin_read_pinned().unwrap();

        // 1. Covering preview on `d1` (emoji boundary, `preview_trimmed == false`) must do 0 primary entity gets
        //    for `cap = 0`, `cap = 50`, `cap = 98` (exact p.len()), `cap = 99` (< idx_max), and `cap = 100` (== idx_max),
        //    and MUST fetch primary (1 entity get) for `cap = 101` (> idx_max)!
        let mut fm = FieldMask::empty();
        fm.insert(f_k);
        fm.insert(f_text);
        for (cap, expect_gets) in [(0u16, 0usize), (50, 0), (98, 0), (99, 0), (100, 0), (101, 1)] {
            let mut previews = BTreeMap::new();
            previews.insert(f_text, cap);
            let plan = LogicalPlan::new(LogicalNode::Terminal {
                input: Box::new(LogicalNode::OrderSlice {
                    input: Box::new(LogicalNode::Filter {
                        input: Box::new(LogicalNode::Source(SourceSpec::Type {
                            type_id: td.id,
                            include_trashed: false,
                        })),
                        expr: FilterExpr::Eq(f_k, CanonicalValue::String("alpha-001".into())),
                    }),
                    order: OrderSpec::Field { field: f_k, dir: OrderDir::Asc, locale: None },
                    after: None,
                    limit: Some(1),
                }),
                terminal: TerminalSpec::Rows { fields: Some(fm.clone()), preview_fields: previews },
            });
            let c_ro = CountingReadTxn { inner: &ro, entities_db: eng.dbs().entities, entity_gets: Cell::new(0) };
            let out =
                qe.execute_in_txn(&eng, &c_ro, &sc, &plan, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
            assert_eq!(c_ro.entity_gets.get(), expect_gets, "entity_gets mismatch for cap={cap}");
            let QueryResult::Rows(rows) = out.result else { panic!("expected Rows") };
            assert_eq!(rows.len(), 1);
            let expected_len = match cap {
                0 => 0,
                50 => 50,
                98..=100 => 98, // 4-byte emoji at byte 98..102 not split!
                101 => 98,      // emoji at 98..102 still does not fit in 101 B!
                _ => unreachable!(),
            };
            let CanonicalValue::String(s) = &rows[0].fields[&f_text] else { panic!("expected String") };
            assert_eq!(s.len(), expected_len, "preview len mismatch at cap={cap}");
        }

        // 1b. Covering preview on `d2` (`preview_trimmed == true`, trimmed len L = 84 < idx_max = 100):
        //     cap = 83 (0 gets, kills `>= -> ==`), cap = 84 (0 gets, kills `>= -> >`), cap = 85 (1 get)!
        for (cap, expect_gets) in [(83u16, 0usize), (84, 0), (85, 1)] {
            let mut previews = BTreeMap::new();
            previews.insert(f_text, cap);
            let plan = LogicalPlan::new(LogicalNode::Terminal {
                input: Box::new(LogicalNode::OrderSlice {
                    input: Box::new(LogicalNode::Filter {
                        input: Box::new(LogicalNode::Source(SourceSpec::Type {
                            type_id: td.id,
                            include_trashed: false,
                        })),
                        expr: FilterExpr::Eq(f_k, CanonicalValue::String("alpha-002".into())),
                    }),
                    order: OrderSpec::Field { field: f_k, dir: OrderDir::Asc, locale: None },
                    after: None,
                    limit: Some(1),
                }),
                terminal: TerminalSpec::Rows { fields: Some(fm.clone()), preview_fields: previews },
            });
            let c_ro = CountingReadTxn { inner: &ro, entities_db: eng.dbs().entities, entity_gets: Cell::new(0) };
            let out =
                qe.execute_in_txn(&eng, &c_ro, &sc, &plan, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
            assert_eq!(c_ro.entity_gets.get(), expect_gets, "d2 trimmed preview entity_gets mismatch for cap={cap}");
            let QueryResult::Rows(rows) = out.result else { panic!("expected Rows") };
            assert_eq!(rows.len(), 1);
            let CanonicalValue::String(s) = &rows[0].fields[&f_text] else { panic!("expected String") };
            assert_eq!(s.len(), cap as usize, "d2 trimmed preview len mismatch at cap={cap}");
        }

        // 2. Tied single-field covering indexes deterministically pick `idx_a` first (`>` not `>=`),
        //    AND ordering by a field ALSO present in `preview_fields` keeps `next_cursor` UNTRUNCATED!
        let mut key_previews = BTreeMap::new();
        key_previews.insert(f_k, 5);
        let page1_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td.id, include_trashed: false })),
                order: OrderSpec::Field { field: f_k, dir: OrderDir::Asc, locale: None },
                after: None,
                limit: Some(1),
            }),
            terminal: TerminalSpec::Rows { fields: Some(fm.clone()), preview_fields: key_previews.clone() },
        });
        let p1 = qe.execute_in_txn(&eng, &ro, &sc, &page1_plan, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        assert_eq!(p1.explain.order_pushdown.as_deref(), Some("idx_a"));
        let QueryResult::Rows(r1) = &p1.result else { panic!("expected Rows") };
        assert_eq!(r1[0].fields.get(&f_k), Some(&CanonicalValue::String("alpha".into())));
        let next_cur = p1.next_cursor.expect("expected next_cursor");
        assert_eq!(
            next_cur,
            Cursor::Field { value: CanonicalValue::String("alpha-001".into()), key: r1[0].key },
            "next_cursor must hold untruncated order field value even when order field is in preview_fields"
        );
        // Page 2 resumes cleanly from the untruncated cursor and returns `d2`!
        let page2_plan = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td.id, include_trashed: false })),
                order: OrderSpec::Field { field: f_k, dir: OrderDir::Asc, locale: None },
                after: Some(next_cur),
                limit: Some(1),
            }),
            terminal: TerminalSpec::Rows { fields: Some(fm), preview_fields: key_previews },
        });
        let p2 = qe.execute_in_txn(&eng, &ro, &sc, &page2_plan, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        let QueryResult::Rows(r2) = p2.result else { panic!("expected Rows") };
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].id, "d2");
    }

    #[test]
    fn stage3b_covering_minmax_types_merge_isnull_and_topk_refund() {
        use elmdb_engine::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_projections::{BuildPolicy, ProjectionRegistry};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_wire::WireOp;

        let store = SimKvStore::new(SimKvConfig::default());
        let clock = SimClock::new(1_000);
        let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
        let eng = Engine::open_with_options(store, clock, reg, false).unwrap();

        let raw = RawSchema {
            types: BTreeMap::from([
                (
                    "M".into(),
                    RawType {
                        fields: BTreeMap::from([
                            ("n".into(), RawField { kind: RawFieldKind::Integer, optional: true, nullable: true }),
                            ("s".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true }),
                            ("a".into(), RawField { kind: RawFieldKind::Any, optional: true, nullable: true }),
                        ]),
                        indexes: BTreeMap::from([
                            (
                                "by_n".into(),
                                RawIndex {
                                    kind: RawIndexKind::Value {
                                        fields: vec!["n".into()],
                                        unique: false,
                                        store_ext_id: true,
                                        include: vec![],
                                        preview_field: None,
                                    },
                                },
                            ),
                            (
                                "by_s".into(),
                                RawIndex {
                                    kind: RawIndexKind::Value {
                                        fields: vec!["s".into()],
                                        unique: false,
                                        store_ext_id: true,
                                        include: vec![],
                                        preview_field: None,
                                    },
                                },
                            ),
                            (
                                "by_a".into(),
                                RawIndex {
                                    kind: RawIndexKind::Value {
                                        fields: vec!["a".into()],
                                        unique: false,
                                        store_ext_id: true,
                                        include: vec![],
                                        preview_field: None,
                                    },
                                },
                            ),
                        ]),
                        ..Default::default()
                    },
                ),
                (
                    "A".into(),
                    RawType {
                        fields: BTreeMap::from([(
                            "label".into(),
                            RawField { kind: RawFieldKind::String, optional: false, nullable: false },
                        )]),
                        indexes: BTreeMap::from([(
                            "ord_label".into(),
                            RawIndex {
                                kind: RawIndexKind::Order {
                                    field: "label".into(),
                                    locale: "en".into(),
                                    store_ext_id: true,
                                },
                            },
                        )]),
                        ..Default::default()
                    },
                ),
                (
                    "B".into(),
                    RawType {
                        fields: BTreeMap::from([(
                            "label".into(),
                            RawField { kind: RawFieldKind::String, optional: false, nullable: false },
                        )]),
                        ..Default::default()
                    },
                ),
                (
                    "C".into(),
                    RawType {
                        fields: BTreeMap::from([
                            ("k".into(), RawField { kind: RawFieldKind::Integer, optional: false, nullable: false }),
                            ("v".into(), RawField { kind: RawFieldKind::String, optional: false, nullable: false }),
                        ]),
                        indexes: BTreeMap::from([(
                            "by_kv".into(),
                            RawIndex {
                                kind: RawIndexKind::Value {
                                    fields: vec!["k".into(), "v".into()],
                                    unique: false,
                                    store_ext_id: true,
                                    include: vec![],
                                    preview_field: None,
                                },
                            },
                        )]),
                        ..Default::default()
                    },
                ),
                (
                    "H".into(),
                    RawType {
                        fields: BTreeMap::from([(
                            "lines".into(),
                            RawField {
                                kind: RawFieldKind::List { of: Box::new(RawFieldKind::String) },
                                optional: false,
                                nullable: false,
                            },
                        )]),
                        indexes: BTreeMap::from([(
                            "txt_lines".into(),
                            RawIndex { kind: RawIndexKind::Text { fields: vec![("lines".into(), 1)] } },
                        )]),
                        ..Default::default()
                    },
                ),
            ]),
            relations: BTreeMap::new(),
        };
        eng.set_schema(&raw).unwrap();

        let qe = QueryEngine::new(64);
        let sc = eng.schema();
        let td_m = sc.type_by_name("M").unwrap();
        let td_a = sc.type_by_name("A").unwrap();
        let td_b = sc.type_by_name("B").unwrap();
        let f_n = td_m.field_by_name("n").unwrap().id;
        let f_s = td_m.field_by_name("s").unwrap().id;
        let f_a = td_m.field_by_name("a").unwrap().id;

        // 1. Empty table CoveringMinMax returns (None, None) with 0 entity_gets.
        {
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            let plan = LogicalPlan::new(LogicalNode::Terminal {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
                terminal: TerminalSpec::MinMax(f_n),
            });
            let out = qe.execute_in_txn(&eng, &ro, &sc, &plan, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
            assert!(out.explain.pushed_filters.iter().any(|s| s == "CoveringMinMax"));
            assert_eq!(out.result, QueryResult::MinMax { min: None, max: None });
        }

        // Seed mixed values: nulls, ints, >448 B long strings (forcing TAG_LONG fallback on `s`), and mixed `Any` types.
        let long_s = format!("zzz-{}", "x".repeat(460));
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "M".into(),
                external_id: Some("m-null".into()),
                fields: vec![("n".into(), CanonicalValue::Null), ("s".into(), CanonicalValue::Null)],
            },
            WireOp::Create {
                type_name: "M".into(),
                external_id: Some("m-1".into()),
                fields: vec![
                    ("n".into(), CanonicalValue::Int(-10)),
                    ("s".into(), CanonicalValue::String("beta".into())),
                    ("a".into(), CanonicalValue::Int(100)),
                ],
            },
            WireOp::Create {
                type_name: "M".into(),
                external_id: Some("m-2".into()),
                fields: vec![
                    ("n".into(), CanonicalValue::Int(42)),
                    ("s".into(), CanonicalValue::String(long_s.clone())),
                    ("a".into(), CanonicalValue::String("str-after-int".into())),
                ],
            },
            WireOp::Create {
                type_name: "M".into(),
                external_id: Some("m-3".into()),
                fields: vec![
                    ("n".into(), CanonicalValue::Int(7)),
                    ("s".into(), CanonicalValue::String("alpha".into())),
                    ("a".into(), CanonicalValue::Bool(true)),
                ],
            },
            WireOp::Create {
                type_name: "A".into(),
                external_id: Some("a1".into()),
                fields: vec![("label".into(), CanonicalValue::String("a-one".into()))],
            },
            WireOp::Create {
                type_name: "B".into(),
                external_id: Some("b1".into()),
                fields: vec![("label".into(), CanonicalValue::String("b-one".into()))],
            },
            WireOp::Create {
                type_name: "A".into(),
                external_id: Some("a2".into()),
                fields: vec![("label".into(), CanonicalValue::String("a-two".into()))],
            },
        ])
        .unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();

        // 2. Homogeneous integer MinMax uses CoveringMinMax (min=-10, max=42).
        let plan_n = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
            terminal: TerminalSpec::MinMax(f_n),
        });
        let out_n = qe.execute_in_txn(&eng, &ro, &sc, &plan_n, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        assert!(out_n.explain.pushed_filters.iter().any(|s| s == "CoveringMinMax"));
        assert_eq!(
            out_n.result,
            QueryResult::MinMax { min: Some(CanonicalValue::Int(-10)), max: Some(CanonicalValue::Int(42)) }
        );

        // 3. String index with a TAG_LONG entry (>448 B) falls back safely to scan and returns exact long max.
        let plan_s = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
            terminal: TerminalSpec::MinMax(f_s),
        });
        let out_s = qe.execute_in_txn(&eng, &ro, &sc, &plan_s, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        assert!(
            !out_s.explain.pushed_filters.iter().any(|s| s == "CoveringMinMax"),
            "TAG_LONG must disqualify CoveringMinMax (kills && -> ||)"
        );
        assert_eq!(
            out_s.result,
            QueryResult::MinMax {
                min: Some(CanonicalValue::String("alpha".into())),
                max: Some(CanonicalValue::String(long_s.clone())),
            }
        );

        // 4. Heterogeneous `Any` field does NOT use CoveringMinMax (falls back to scan cleanly).
        let plan_a = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
            terminal: TerminalSpec::MinMax(f_a),
        });
        let out_a = qe.execute_in_txn(&eng, &ro, &sc, &plan_a, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        assert!(!out_a.explain.pushed_filters.iter().any(|s| s == "CoveringMinMax"));

        // 5. `IsNull` and `Eq(Null)` both push down to `by_n` (`TAG_WITHOUT`) and return `m-null`.
        let m_null_key = eng.get_row("m-null").unwrap().unwrap().key;
        for expr in [FilterExpr::IsNull(f_n), FilterExpr::Eq(f_n, CanonicalValue::Null)] {
            let plan = LogicalPlan::new(LogicalNode::Terminal {
                input: Box::new(LogicalNode::Filter {
                    input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
                    expr,
                }),
                terminal: TerminalSpec::Ids,
            });
            let out = qe.execute_in_txn(&eng, &ro, &sc, &plan, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
            assert!(
                out.explain.pushed_filters.iter().any(|s| s == "ValueIsNull(by_n)"),
                "expected ValueIsNull(by_n) pushdown, got {:?}",
                out.explain.pushed_filters
            );
            let QueryResult::Ids(ids) = out.result else { panic!("expected Ids") };
            assert_eq!(ids, vec![m_null_key]);
        }

        // 6. Streaming `TypesMerge` + `TypesKeyOrder` yields sorted entity keys across A and B,
        //    and keyset `after: Cursor::EntityKey(...)` resumes cleanly.
        let plan_tm = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Types {
                    type_ids: vec![td_a.id, td_b.id],
                    include_trashed: false,
                })),
                order: OrderSpec::EntityKey(OrderDir::Asc),
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let out_tm =
            qe.execute_in_txn(&eng, &ro, &sc, &plan_tm, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        assert!(
            out_tm.explain.pushed_filters.iter().any(|s| s == "TypesKeyOrder"),
            "expected TypesKeyOrder pushdown, got {:?}",
            out_tm.explain.pushed_filters
        );
        assert!(out_tm.explain.batches_pulled >= 1, "TypesMerge must increment batches_pulled");
        let k_a1 = eng.get_row("a1").unwrap().unwrap().key;
        let k_b1 = eng.get_row("b1").unwrap().unwrap().key;
        let k_a2 = eng.get_row("a2").unwrap().unwrap().key;
        assert!(k_a1 < k_b1 && k_b1 < k_a2);
        let QueryResult::Ids(tm_ids) = out_tm.result else { panic!("expected Ids") };
        assert_eq!(tm_ids, vec![k_a1, k_b1]);
        let plan_tm_p2 = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Types {
                    type_ids: vec![td_a.id, td_b.id],
                    include_trashed: false,
                })),
                order: OrderSpec::EntityKey(OrderDir::Asc),
                after: Some(Cursor::EntityKey(tm_ids[0])),
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let out_tm_p2 =
            qe.execute_in_txn(&eng, &ro, &sc, &plan_tm_p2, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        assert!(out_tm_p2.explain.pushed_filters.iter().any(|s| s == "TypesKeyOrder"));
        let QueryResult::Ids(tm_ids_p2) = out_tm_p2.result else { panic!("expected Ids") };
        assert_eq!(tm_ids_p2, vec![k_b1, k_a2]);

        // 6b. Streaming `OrderIndex` increments `batches_pulled` (`+= -> *=` mutant guard).
        let f_a_label = td_a.field_by_name("label").unwrap().id;
        let plan_ord = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_a.id, include_trashed: false })),
                order: OrderSpec::Field { field: f_a_label, dir: OrderDir::Asc, locale: Some("en".into()) },
                after: None,
                limit: Some(2),
            }),
            terminal: TerminalSpec::Ids,
        });
        let out_ord =
            qe.execute_in_txn(&eng, &ro, &sc, &plan_ord, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        assert_eq!(out_ord.explain.order_pushdown.as_deref(), Some("ord_label"));
        assert!(out_ord.explain.batches_pulled >= 1, "OrderIndex stream must increment batches_pulled");

        // 7. `TopKFieldEntry` exact heap-budget arithmetic (kills all `- -> + /` mutants on both shrink and grow!):
        //    Sequence on unindexed `B.label` (`Asc, limit: 1`):
        //      - `b-big` ("z"*400, est 424 B): initial push -> heap_used = 32 + 424 = 456 B
        //      - `b-tiny` ("m", est 25 B): shrink refund -> 456 - (424 - 25) = 57 B
        //      - `b-grow` ("a"*420, est 444 B): grow charge -> 57 + (444 - 25) = 476 B
        //    Peak = 476 + 16 (`collect_all_pairs` `(EntityKey, f64)`) = 492 B:
        //    Budget 496 MUST PASS (492 <= 496), killing grow `+` (526) & shrink `/` (859).
        //    Budget 488 MUST FAIL (492 > 488), killing shrink `+` (442) & grow `/` (90).
        drop(ro);
        eng.execute_batch(&[
            WireOp::Destroy { target: elmdb_wire::EntityTarget::ExternalId("b1".into()) },
            WireOp::Create {
                type_name: "B".into(),
                external_id: Some("b-big".into()),
                fields: vec![("label".into(), CanonicalValue::String("z".repeat(400)))],
            },
            WireOp::Create {
                type_name: "B".into(),
                external_id: Some("b-tiny".into()),
                fields: vec![("label".into(), CanonicalValue::String("m".into()))],
            },
            WireOp::Create {
                type_name: "B".into(),
                external_id: Some("b-grow".into()),
                fields: vec![("label".into(), CanonicalValue::String("a".repeat(420)))],
            },
        ])
        .unwrap();
        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let f_b_label = sc.type_by_name("B").unwrap().field_by_name("label").unwrap().id;
        let plan_topk_exact = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::OrderSlice {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_b.id, include_trashed: false })),
                order: OrderSpec::Field { field: f_b_label, dir: OrderDir::Asc, locale: Some("en".into()) },
                after: None,
                limit: Some(1),
            }),
            terminal: TerminalSpec::Ids,
        });
        let out_tk_ok = qe
            .execute_in_txn(
                &eng,
                &ro,
                &sc,
                &plan_topk_exact,
                ExecBudgets { max_heap_bytes: 496, ..ExecBudgets::default() },
                &mut NoopReadRecorder,
            )
            .unwrap();
        let QueryResult::Ids(tk_ids) = out_tk_ok.result else { panic!("expected Ids") };
        assert_eq!(tk_ids.len(), 1);
        let err_tk_mid = qe
            .execute_in_txn(
                &eng,
                &ro,
                &sc,
                &plan_topk_exact,
                ExecBudgets { max_heap_bytes: 488, ..ExecBudgets::default() },
                &mut NoopReadRecorder,
            )
            .unwrap_err();
        assert_eq!(err_tk_mid.code, ErrorCode::ResourceLimit);

        // 8. `materialize_hits` enforces exact `max_heap_bytes` (kills `+ -> -` on `ext_id.len()` at
        //    both loaded_rows and proj_row charges, plus `+= -> *=` on `rows_scanned`).
        //    Exact peak: 64 (`collect_all_pairs`, 4*16) + 896 (`loaded_rows`) + 896 (`proj_row`) = 1856 B.
        //    Mutating `+ ext_id.len()` -> `- ext_id.len()` lowers peak by 30 B to 1826 B -> passes at 1852!
        let mut fm_s = FieldMask::empty();
        fm_s.insert(f_s);
        let plan_hits = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
            terminal: TerminalSpec::Hits { fields: Some(fm_s), highlights: false },
        });
        let ok_hits = qe
            .execute_in_txn(
                &eng,
                &ro,
                &sc,
                &plan_hits,
                ExecBudgets { max_heap_bytes: 1_856, ..ExecBudgets::default() },
                &mut NoopReadRecorder,
            )
            .unwrap();
        assert_eq!(ok_hits.explain.rows_scanned, 4);
        let QueryResult::Hits(hits) = ok_hits.result else { panic!("expected Hits") };
        assert_eq!(hits.len(), 4);
        let too_tight = ExecBudgets { max_heap_bytes: 1_852, ..ExecBudgets::default() };
        let err_hits = qe.execute_in_txn(&eng, &ro, &sc, &plan_hits, too_tight, &mut NoopReadRecorder).unwrap_err();
        assert_eq!(err_hits.code, ErrorCode::ResourceLimit);

        // 9. `Range` `need_long` predicate (`!is_single || low_is_str || high_is_str`) with >448 B `TAG_LONG` rows:
        //    (a) single-field `M.by_s` one-sided `low=Some("y"), high=None` -> includes `m-2` (`long_s`)
        //    (b) single-field `M.by_s` one-sided `low=None, high=Some("zzzz")` -> includes `m-2` (`long_s`)
        //    (c) compound `(k: Int, v: String)` `C.by_kv` `Int` range while `v` is >448 B -> includes `c1`
        drop(ro);
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "A".into(),
                external_id: Some("a-trash".into()),
                fields: vec![("label".into(), CanonicalValue::String("a-trashed".into()))],
            },
            WireOp::Trash { target: elmdb_wire::EntityTarget::ExternalId("a-trash".into()) },
            WireOp::Create {
                type_name: "C".into(),
                external_id: Some("c1".into()),
                fields: vec![
                    ("k".into(), CanonicalValue::Int(5)),
                    ("v".into(), CanonicalValue::String("p".repeat(460))),
                ],
            },
            WireOp::Create {
                type_name: "C".into(),
                external_id: Some("c2".into()),
                fields: vec![
                    ("k".into(), CanonicalValue::Int(99)),
                    ("v".into(), CanonicalValue::String("q".repeat(460))),
                ],
            },
            WireOp::Create {
                type_name: "H".into(),
                external_id: Some("h1".into()),
                fields: vec![(
                    "lines".into(),
                    CanonicalValue::Array(vec![
                        CanonicalValue::String("alpha beta gamma ab你好".into()),
                        CanonicalValue::String("beta gamma".into()),
                    ]),
                )],
            },
        ])
        .unwrap();
        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let td_c = sc.type_by_name("C").unwrap();
        let f_ck = td_c.field_by_name("k").unwrap().id;
        let td_h = sc.type_by_name("H").unwrap();
        let txt_h_id = sc.indexes.iter().find(|i| i.type_id == td_h.id && i.name == "txt_lines").unwrap().id;

        // 9a. ForceUnoptimizedScan `TypesMerge` skips trashed `a-trash` cleanly (kills `+=` mutant on `pending_pos`).
        let plan_types_unopt = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Source(SourceSpec::Types {
                type_ids: vec![td_a.id, td_b.id],
                include_trashed: false,
            })),
            terminal: TerminalSpec::Ids,
        });
        let out_tu = qe
            .execute_in_txn_with_mode(
                &eng,
                &ro,
                &sc,
                &plan_types_unopt,
                ExecBudgets::default(),
                &mut NoopReadRecorder,
                ExecMode::ForceUnoptimizedScan,
            )
            .unwrap();
        let QueryResult::Ids(tu_ids) = out_tu.result else { panic!("expected Ids") };
        assert_eq!(tu_ids.len(), 5, "2 live A + 3 live B, excluding trashed a-trash");

        // 9b. Short exact `Eq` skips `TAG_LONG` (keeping `count_pushdown == true` even with `long_s` in `TAG_LONG`),
        //     while one-sided low/high String ranges on single-col `by_s` and Int range on compound `by_kv` scan `TAG_LONG`.
        let plan_short_eq_cnt = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
                expr: FilterExpr::Eq(f_s, CanonicalValue::String("beta".into())),
            }),
            terminal: TerminalSpec::Count,
        });
        let out_short_eq_cnt = qe
            .execute_in_txn(&eng, &ro, &sc, &plan_short_eq_cnt, ExecBudgets::default(), &mut NoopReadRecorder)
            .unwrap();
        assert_eq!(out_short_eq_cnt.result, QueryResult::Count(1));
        assert!(
            out_short_eq_cnt.explain.count_pushdown,
            "short exact Eq count must stay on covering count pushdown even when TAG_LONG is populated"
        );

        let plan_r_lo = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
                expr: FilterExpr::Range {
                    field: f_s,
                    low: Some((CanonicalValue::String("y".into()), true)),
                    high: None,
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        let QueryResult::Ids(r_lo_ids) = qe
            .execute_in_txn(&eng, &ro, &sc, &plan_r_lo, ExecBudgets::default(), &mut NoopReadRecorder)
            .unwrap()
            .result
        else {
            panic!("expected Ids")
        };
        assert_eq!(r_lo_ids.len(), 1, "one-sided low String range must include TAG_LONG m-2");

        let plan_r_hi = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
                expr: FilterExpr::Range {
                    field: f_s,
                    low: None,
                    high: Some((CanonicalValue::String("zzzz".into()), true)),
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        let QueryResult::Ids(r_hi_ids) = qe
            .execute_in_txn(&eng, &ro, &sc, &plan_r_hi, ExecBudgets::default(), &mut NoopReadRecorder)
            .unwrap()
            .result
        else {
            panic!("expected Ids")
        };
        assert_eq!(r_hi_ids.len(), 3, "one-sided high String range must include TAG_LONG m-2 plus alpha & beta");

        let plan_r_cmp = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_c.id, include_trashed: false })),
                expr: FilterExpr::Range {
                    field: f_ck,
                    low: Some((CanonicalValue::Int(1), true)),
                    high: Some((CanonicalValue::Int(10), true)),
                },
            }),
            terminal: TerminalSpec::Ids,
        });
        let QueryResult::Ids(r_cmp_ids) = qe
            .execute_in_txn(&eng, &ro, &sc, &plan_r_cmp, ExecBudgets::default(), &mut NoopReadRecorder)
            .unwrap()
            .result
        else {
            panic!("expected Ids")
        };
        assert_eq!(r_cmp_ids.len(), 1, "compound (Int, String) range must scan TAG_LONG and filter out c2");

        // 9c. Compound-index leading-col `Eq` & `In` with non-matching `TAG_LONG` row `c2` (kills `!is_single`
        //     and `keys.len() != before` mutants), plus single-col `In` containing a >448 B `long_s` (kills `has_long`).
        let plan_eq_cmp = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_c.id, include_trashed: false })),
                expr: FilterExpr::Eq(f_ck, CanonicalValue::Int(5)),
            }),
            terminal: TerminalSpec::Ids,
        });
        let QueryResult::Ids(eq_cmp_ids) = qe
            .execute_in_txn(&eng, &ro, &sc, &plan_eq_cmp, ExecBudgets::default(), &mut NoopReadRecorder)
            .unwrap()
            .result
        else {
            panic!("expected Ids")
        };
        assert_eq!(eq_cmp_ids.len(), 1, "compound Eq must include TAG_LONG c1 and filter out c2");

        let plan_in_cmp = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_c.id, include_trashed: false })),
                expr: FilterExpr::In(f_ck, vec![CanonicalValue::Int(5)]),
            }),
            terminal: TerminalSpec::Ids,
        });
        let QueryResult::Ids(in_cmp_ids) = qe
            .execute_in_txn(&eng, &ro, &sc, &plan_in_cmp, ExecBudgets::default(), &mut NoopReadRecorder)
            .unwrap()
            .result
        else {
            panic!("expected Ids")
        };
        assert_eq!(in_cmp_ids.len(), 1, "compound In must include TAG_LONG c1 and filter out c2");

        let plan_in_long = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Filter {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_m.id, include_trashed: false })),
                expr: FilterExpr::In(f_s, vec![CanonicalValue::String("alpha".into()), CanonicalValue::String(long_s)]),
            }),
            terminal: TerminalSpec::Ids,
        });
        let QueryResult::Ids(in_long_ids) = qe
            .execute_in_txn(&eng, &ro, &sc, &plan_in_long, ExecBudgets::default(), &mut NoopReadRecorder)
            .unwrap()
            .result
        else {
            panic!("expected Ids")
        };
        assert_eq!(in_long_ids.len(), 2, "single-col In with >448 B string must scan TAG_LONG for m-2 plus m-3");

        // 10. `materialize_hits` highlight merging across 2 BM25F specs:
        //     - overlapping spans `(0, 0, 10)` + `(0, 6, 16)` -> `(0, 0, 16)` (kills `<= -> ==`, `<= -> >`, `== -> !=`)
        //     - adjacent spans `(0, 17, 19)` + `(0, 19, 21)` (UTF-16) -> `(0, 17, 21)` (kills `<= -> <`)
        //     - distinct element span `(1, 0, 10)` stays separate (kills `&& -> ||`)
        //     - exact `hl_bytes = 32 + 5 + 3*24 = 109 B` heap budget kills `+ -> -/*` and `* -> +//`.
        let plan_hl = LogicalPlan::new(LogicalNode::Terminal {
            input: Box::new(LogicalNode::Score {
                input: Box::new(LogicalNode::Source(SourceSpec::Type { type_id: td_h.id, include_trashed: false })),
                spec: ScoreSpec::Fuse {
                    inputs: vec![
                        (
                            ScoreSpec::Bm25f {
                                index_id: txt_h_id,
                                query: "ab".into(),
                                require_all: false,
                                prefix: false,
                                phrase: Some(vec!["alpha".into(), "beta".into()]),
                                top_k: None,
                            },
                            1.0,
                        ),
                        (
                            ScoreSpec::Bm25f {
                                index_id: txt_h_id,
                                query: "你好".into(),
                                require_all: false,
                                prefix: false,
                                phrase: Some(vec!["beta".into(), "gamma".into()]),
                                top_k: None,
                            },
                            1.0,
                        ),
                    ],
                    method: FuseMethod::Rrf { k: 60.0 },
                },
            }),
            terminal: TerminalSpec::Hits { fields: None, highlights: true },
        });
        let out_hl =
            qe.execute_in_txn(&eng, &ro, &sc, &plan_hl, ExecBudgets::default(), &mut NoopReadRecorder).unwrap();
        let QueryResult::Hits(hl_hits) = out_hl.result else { panic!("expected Hits") };
        assert_eq!(hl_hits.len(), 1);
        let spans = hl_hits[0].highlights.as_ref().unwrap().get("lines").unwrap();
        assert_eq!(spans, &vec![(0, 0, 16), (0, 17, 21), (1, 0, 10)]);
        // Find exact heap peak by verifying tight pass/fail bounds around `hl_bytes = 109 B` (exact peak = 402 B):
        let mut peak = 300usize;
        while qe
            .execute_in_txn(
                &eng,
                &ro,
                &sc,
                &plan_hl,
                ExecBudgets { max_heap_bytes: peak, ..ExecBudgets::default() },
                &mut NoopReadRecorder,
            )
            .is_err()
        {
            peak += 1;
            assert!(peak < 600, "unexpectedly high highlight heap peak");
        }
        assert_eq!(peak, 402, "exact highlight peak must equal 402 B (kills hl_bytes arithmetic mutants)");
        assert!(
            qe.execute_in_txn(
                &eng,
                &ro,
                &sc,
                &plan_hl,
                ExecBudgets { max_heap_bytes: peak - 1, ..ExecBudgets::default() },
                &mut NoopReadRecorder,
            )
            .is_err()
        );
    }
}
