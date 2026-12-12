//! Rule & cost optimizer, regex-HIR trigram literal extraction, `Spread`-adaptive
//! multi-index Leapfrog intersection, and structured `ExplainPlan` telemetry.

use std::sync::Arc;

use elmdb_engine::{
    CompiledSchema, EntityKey, FieldId, IndexDef, IndexId, IndexKind, SystemDbs, TypeId, read_maint_seq,
};
use elmdb_projections::{
    BuildState,
    state::read_build_state,
    trigram,
    value::{self, TrailingBound},
};
use elmdb_storage::locks::sync::RwLock;
use elmdb_storage::{DbFlags, KvRead, LockScopeId, SubDbHandle};
use elmdb_wire::{CanonicalValue, ElmdbError, ErrorCode, Result, compare_numeric};
use regex_syntax::hir::{Hir, HirKind};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// Snapshot-immutable cache of `meta["maint_seq"]`, per-index `BuildState::Ready`, order-index
/// collator stamp checks, and opened index `SubDbHandle`s for a single read-only `(scope, txnid,
/// schema_epoch)` snapshot.
pub(crate) struct SnapshotMetaCache {
    scope: LockScopeId,
    txnid: u64,
    schema_epoch: u64,
    maint_seq: u64,
    ready: RwLock<FxHashMap<IndexId, bool>>,
    order_stamps: RwLock<FxHashMap<IndexId, bool>>,
    handles: RwLock<FxHashMap<IndexId, Option<SubDbHandle>>>,
}

impl SnapshotMetaCache {
    pub(crate) fn new(scope: LockScopeId, txnid: u64, schema_epoch: u64, maint_seq: u64) -> Self {
        Self {
            scope,
            txnid,
            schema_epoch,
            maint_seq,
            ready: RwLock::new(FxHashMap::default()),
            order_stamps: RwLock::new(FxHashMap::default()),
            handles: RwLock::new(FxHashMap::default()),
        }
    }

    #[inline]
    pub(crate) fn matches(&self, scope: LockScopeId, txnid: u64, schema_epoch: u64) -> bool {
        self.scope == scope && self.txnid == txnid && self.schema_epoch == schema_epoch
    }

    #[inline]
    pub(crate) fn maint_seq(&self) -> u64 {
        self.maint_seq
    }

    pub(crate) fn is_index_ready<R: KvRead>(&self, txn: &R, dbs: &SystemDbs, index_id: IndexId) -> Result<bool> {
        if let Some(&v) = self.ready.read().unwrap_or_else(|e| e.into_inner()).get(&index_id) {
            return Ok(v);
        }
        let v = is_index_ready(txn, dbs, index_id)?;
        self.ready.write().unwrap_or_else(|e| e.into_inner()).insert(index_id, v);
        Ok(v)
    }

    pub(crate) fn open_index_ro<R: KvRead>(
        &self,
        txn: &R,
        schema: &CompiledSchema,
        index_id: IndexId,
    ) -> Result<Option<SubDbHandle>> {
        if let Some(&h) = self.handles.read().unwrap_or_else(|e| e.into_inner()).get(&index_id) {
            return Ok(h);
        }
        let def = schema
            .index_by_id(index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        let h = txn.open_subdb_existing(&def.tree_name(), DbFlags::DEFAULT)?;
        self.handles.write().unwrap_or_else(|e| e.into_inner()).insert(index_id, h);
        Ok(h)
    }

    pub(crate) fn order_index_stamp_matches<R: KvRead>(
        &self,
        txn: &R,
        schema: &CompiledSchema,
        collators: &elmdb_projections::CollatorCache,
        def: &IndexDef,
        locale: &str,
    ) -> Result<bool> {
        if let Some(&ok) = self.order_stamps.read().unwrap_or_else(|e| e.into_inner()).get(&def.id) {
            return Ok(ok);
        }
        let Some(db) = self.open_index_ro(txn, schema, def.id)? else {
            self.order_stamps.write().unwrap_or_else(|e| e.into_inner()).insert(def.id, false);
            return Ok(false);
        };
        let cached = collators.get_or_build(locale)?;
        let ok = elmdb_projections::order::stamp_matches(txn, db, &cached)?;
        self.order_stamps.write().unwrap_or_else(|e| e.into_inner()).insert(def.id, ok);
        Ok(ok)
    }
}

#[inline]
pub(crate) fn is_index_ready_cached<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    index_id: IndexId,
) -> Result<bool> {
    match meta {
        Some(m) => m.is_index_ready(txn, dbs, index_id),
        None => is_index_ready(txn, dbs, index_id),
    }
}

use crate::cache::{
    CachedStrategy, OrderPlan, PlanCache, PlanShapeKey, TOP_K_HEAP_THRESHOLD, is_indexable_field_cursor,
};
use crate::ir::{Cursor, FilterExpr, LogicalNode, LogicalPlan, OrderDir, OrderSpec, SourceSpec, TerminalSpec};

/// Structured `EXPLAIN` output showing chosen physical access paths, pushed predicates,
/// plan-cache hit status, and execution counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplainPlan {
    pub access_path: String,
    pub chosen_indexes: Vec<String>,
    pub pushed_filters: Vec<String>,
    pub residual_filters: usize,
    pub count_pushdown: bool,
    pub order_pushdown: Option<String>,
    pub plan_cache_hit: bool,
    pub batches_pulled: u64,
    pub rows_scanned: u64,
    pub rows_returned: u64,
}

/// Checks whether `index_id` is persisted in `BuildState::Ready`.
pub fn is_index_ready<R: KvRead>(txn: &R, dbs: &SystemDbs, index_id: IndexId) -> Result<bool> {
    Ok(matches!(read_build_state(txn, dbs, index_id)?, None | Some(BuildState::Ready)))
}

/// Finds a ready `Value` index on `(type_id, field)` whose leading field is `field`.
pub fn find_ready_value_index<'a, R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    schema: &'a CompiledSchema,
    type_id: TypeId,
    field: FieldId,
) -> Result<Option<&'a IndexDef>> {
    find_ready_value_index_with_meta(txn, dbs, None, schema, type_id, field)
}

pub(crate) fn find_ready_value_index_with_meta<'a, R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &'a CompiledSchema,
    type_id: TypeId,
    field: FieldId,
) -> Result<Option<&'a IndexDef>> {
    let mut fallback = None;
    for def in &schema.indexes {
        if def.type_id != type_id {
            continue;
        }
        if let IndexKind::Value { fields, .. } = &def.kind
            && fields.first() == Some(&field)
            && is_index_ready_cached(txn, dbs, meta, def.id)?
        {
            if fields.len() == 1 {
                return Ok(Some(def));
            }
            if fallback.is_none() {
                fallback = Some(def);
            }
        }
    }
    Ok(fallback)
}

/// Matched compound (or single-column) `Value` index access plan over flattened `AND` conjuncts
/// and an optional aligned `OrderSpec::Field { field, locale: None, .. }`.
#[derive(Debug, Clone)]
pub struct CompoundIndexMatch {
    pub index_id: IndexId,
    pub index_name: String,
    pub index_fields: Vec<FieldId>,
    /// Indices into `conjuncts` matched as contiguous equality prefix `index_fields[0..m]`.
    pub eq_conjuncts: Vec<usize>,
    /// Optional index into `conjuncts` matched as trailing `Range` or `StartsWith` on `index_fields[m]`.
    pub trailing_conjunct: Option<usize>,
    /// True iff scanning this index in forward/reverse order produces exact `OrderSpec` + `EntityKey` tie-break order.
    pub order_aligned: bool,
    /// Exact half-open `TAG_MAIN` byte range `[start_inc, end_exc)`, or `None` when provably empty.
    pub byte_range: Option<(Vec<u8>, Vec<u8>)>,
}

impl CompoundIndexMatch {
    pub fn bound_cols(&self) -> usize {
        self.eq_conjuncts.len() + usize::from(self.trailing_conjunct.is_some())
    }

    /// True iff every conjunct index `0..total_conjuncts` is consumed by this compound match
    /// (zero residual filters remaining — safe even if a schema defines duplicate index fields).
    pub fn covers_all_conjuncts(&self, total_conjuncts: usize) -> bool {
        (0..total_conjuncts).all(|ci| self.eq_conjuncts.contains(&ci) || self.trailing_conjunct == Some(ci))
    }

    /// True when every column of the index is bound by an equality or trailing range/prefix predicate,
    /// guaranteeing matching rows cannot spill into `TAG_WITHOUT` or `TAG_UNORDERED`.
    pub fn binds_all_columns(&self) -> bool {
        self.bound_cols() == self.index_fields.len()
    }
}

pub(crate) fn bounds_comparable(a: &CanonicalValue, b: &CanonicalValue) -> bool {
    if compare_numeric(a, b).is_some() {
        return true;
    }
    matches!(
        (a, b),
        (CanonicalValue::Bool(_), CanonicalValue::Bool(_))
            | (CanonicalValue::Timestamp { .. }, CanonicalValue::Timestamp { .. })
            | (CanonicalValue::EntityRef(_), CanonicalValue::EntityRef(_))
            | (CanonicalValue::String(_), CanonicalValue::String(_))
            | (CanonicalValue::DanglingRef(_), CanonicalValue::DanglingRef(_))
    )
}

pub(crate) type CompoundMatchScore = (bool, usize, usize, bool, std::cmp::Reverse<usize>);

/// Outcome of matching a single `Value` `IndexDef` against conjuncts + optional order field.
pub(crate) enum CompoundMatchOutcome {
    Matched(CompoundMatchScore, CompoundIndexMatch),
    /// Individual bound values were indexable, but their combined compound key exceeded
    /// `MAX_VALUE_INDEX_PAYLOAD_BYTES` (502 B), so `PlanCache` must not cache this fallback decision.
    Overflowed,
    NoMatch,
}

/// Matches a single `Value` `IndexDef` against `conjuncts` and an optional `order_field`
/// (with `locale: None`), distinguishing compound key overflow from a structural non-match.
pub(crate) fn match_compound_value_index_def_outcome(
    def: &IndexDef,
    conjuncts: &[FilterExpr],
    order_field: Option<FieldId>,
) -> CompoundMatchOutcome {
    let IndexKind::Value { fields, .. } = &def.kind else {
        return CompoundMatchOutcome::NoMatch;
    };
    if fields.is_empty() {
        return CompoundMatchOutcome::NoMatch;
    }

    // 1. Match longest contiguous equality prefix `fields[0..m]` (never binding the same
    //    conjunct index twice if a schema declares duplicate field names in an index).
    let mut eq_conjuncts: Vec<usize> = Vec::new();
    let mut eq_vals: Vec<&CanonicalValue> = Vec::new();
    for &col_fid in fields {
        let found = conjuncts.iter().enumerate().find_map(|(ci, expr)| {
            if !eq_conjuncts.contains(&ci)
                && let FilterExpr::Eq(f, v) = expr
                && *f == col_fid
                && value::is_single_value_indexable(v)
            {
                Some((ci, v))
            } else {
                None
            }
        });
        if let Some((ci, v)) = found {
            eq_conjuncts.push(ci);
            eq_vals.push(v);
        } else {
            break;
        }
    }

    let m = eq_conjuncts.len();

    // 2. Match optional trailing `Range` or `StartsWith` on `fields[m]`.
    let mut trailing_conjunct: Option<usize> = None;
    let mut trailing_bound = TrailingBound::None;
    let mut cross_type_empty = false;
    if m < fields.len() {
        let trail_fid = fields[m];
        for (ci, expr) in conjuncts.iter().enumerate() {
            if eq_conjuncts.contains(&ci) {
                continue;
            }
            match expr {
                FilterExpr::Range { field, low, high } if *field == trail_fid && (low.is_some() || high.is_some()) => {
                    if let (Some((lv, _)), Some((hv, _))) = (low, high)
                        && !bounds_comparable(lv, hv)
                    {
                        trailing_conjunct = Some(ci);
                        cross_type_empty = true;
                        break;
                    }
                    let lo_ok = low.as_ref().is_none_or(|(v, _)| value::is_single_value_indexable(v));
                    let hi_ok = high.as_ref().is_none_or(|(v, _)| value::is_single_value_indexable(v));
                    if lo_ok && hi_ok {
                        trailing_conjunct = Some(ci);
                        trailing_bound = TrailingBound::Range {
                            low: low.as_ref().map(|(v, inc)| (v, *inc)),
                            high: high.as_ref().map(|(v, inc)| (v, *inc)),
                        };
                        break;
                    }
                }
                FilterExpr::StartsWith(field, prefix) if *field == trail_fid => {
                    trailing_conjunct = Some(ci);
                    trailing_bound = TrailingBound::StartsWith(prefix.as_str());
                    break;
                }
                FilterExpr::Eq(..)
                | FilterExpr::Ne(..)
                | FilterExpr::In(..)
                | FilterExpr::Range { .. }
                | FilterExpr::IsPresent(..)
                | FilterExpr::IsNull(..)
                | FilterExpr::StartsWith(..)
                | FilterExpr::Contains(..)
                | FilterExpr::Regex(..)
                | FilterExpr::HasLink { .. }
                | FilterExpr::And(..)
                | FilterExpr::Or(..)
                | FilterExpr::Not(..) => {}
            }
        }
    }

    if eq_conjuncts.is_empty() && trailing_conjunct.is_none() {
        return CompoundMatchOutcome::NoMatch;
    }

    let byte_range = if cross_type_empty {
        None
    } else {
        match value::compute_compound_bounds(&eq_vals, trailing_bound) {
            value::CompoundBounds::Range(lo, hi) => Some((lo, hi)),
            value::CompoundBounds::Empty => None,
            value::CompoundBounds::Unindexable => return CompoundMatchOutcome::Overflowed,
        }
    };

    // 3. Verify exact order alignment including `EntityKey` tie-break preservation:
    //    - `order_field == fields[m]` AND `m + 1 == fields.len()` (last column of index -> exact `(field, EntityKey)` order!)
    //    - OR `m == fields.len()` AND `fields.contains(order_field)` (constant bound -> single posting list in exact `EntityKey` order!).
    let order_aligned = match order_field {
        Some(of) => {
            (m < fields.len() && fields[m] == of && m + 1 == fields.len())
                || (m == fields.len() && fields.contains(&of))
        }
        None => false,
    };

    let bound_cols = eq_conjuncts.len() + usize::from(trailing_conjunct.is_some());
    let exact_arity = bound_cols == fields.len();
    let score = (order_aligned, bound_cols, eq_conjuncts.len(), exact_arity, std::cmp::Reverse(fields.len()));

    let candidate = CompoundIndexMatch {
        index_id: def.id,
        index_name: def.name.clone(),
        index_fields: fields.clone(),
        eq_conjuncts,
        trailing_conjunct,
        order_aligned,
        byte_range,
    };
    CompoundMatchOutcome::Matched(score, candidate)
}

/// Matches a single `Value` `IndexDef` against `conjuncts` and an optional `order_field`
/// (with `locale: None`), returning `(score, CompoundIndexMatch)` when at least one prefix column binds.
pub(crate) fn match_compound_value_index_def(
    def: &IndexDef,
    conjuncts: &[FilterExpr],
    order_field: Option<FieldId>,
) -> Option<(CompoundMatchScore, CompoundIndexMatch)> {
    match match_compound_value_index_def_outcome(def, conjuncts, order_field) {
        CompoundMatchOutcome::Matched(score, m) => Some((score, m)),
        CompoundMatchOutcome::Overflowed | CompoundMatchOutcome::NoMatch => None,
    }
}

fn find_best_compound_value_index_tracked<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &CompiledSchema,
    type_id: TypeId,
    conjuncts: &[FilterExpr],
    order_field: Option<FieldId>,
) -> Result<(Option<CompoundIndexMatch>, bool)> {
    let mut best: Option<(CompoundMatchScore, CompoundIndexMatch)> = None;
    let mut any_overflow = false;

    for def in &schema.indexes {
        if def.type_id != type_id {
            continue;
        }
        match match_compound_value_index_def_outcome(def, conjuncts, order_field) {
            CompoundMatchOutcome::NoMatch => continue,
            CompoundMatchOutcome::Overflowed => {
                any_overflow = true;
                continue;
            }
            CompoundMatchOutcome::Matched(score, candidate) => {
                if !is_index_ready_cached(txn, dbs, meta, def.id)? {
                    continue;
                }
                if best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
                    best = Some((score, candidate));
                }
            }
        }
    }

    Ok((best.map(|(_, m)| m), any_overflow))
}

/// Selects the highest-scoring ready `Value` index for `conjuncts` and optional `order_field`
/// (with `locale: None`), maximizing order alignment, bound column prefix length, and exact arity.
pub fn find_best_compound_value_index<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    schema: &CompiledSchema,
    type_id: TypeId,
    conjuncts: &[FilterExpr],
    order_field: Option<FieldId>,
) -> Result<Option<CompoundIndexMatch>> {
    find_best_compound_value_index_with_meta(txn, dbs, None, schema, type_id, conjuncts, order_field)
}

pub(crate) fn find_best_compound_value_index_with_meta<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &CompiledSchema,
    type_id: TypeId,
    conjuncts: &[FilterExpr],
    order_field: Option<FieldId>,
) -> Result<Option<CompoundIndexMatch>> {
    Ok(find_best_compound_value_index_tracked(txn, dbs, meta, schema, type_id, conjuncts, order_field)?.0)
}

/// Finds a ready `Order` index on `(type_id, field, locale)` whose persisted ICU collator stamp
/// matches the current binary's collator.
pub fn find_ready_order_index<'a, R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    schema: &'a CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    type_id: TypeId,
    field: FieldId,
    locale: &str,
) -> Result<Option<&'a IndexDef>> {
    find_ready_order_index_with_meta(txn, dbs, None, schema, collators, type_id, field, locale)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn find_ready_order_index_with_meta<'a, R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &'a CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    type_id: TypeId,
    field: FieldId,
    locale: &str,
) -> Result<Option<&'a IndexDef>> {
    for def in &schema.indexes {
        if def.type_id != type_id {
            continue;
        }
        if let IndexKind::Order { field: f, locale: loc, .. } = &def.kind
            && *f == field
            && loc == locale
            && is_index_ready_cached(txn, dbs, meta, def.id)?
            && order_index_stamp_matches_cached(txn, schema, collators, meta, def, loc)?
        {
            return Ok(Some(def));
        }
    }
    Ok(None)
}

fn order_index_stamp_matches_cached<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    meta: Option<&SnapshotMetaCache>,
    def: &IndexDef,
    locale: &str,
) -> Result<bool> {
    if let Some(m) = meta {
        return m.order_index_stamp_matches(txn, schema, collators, def, locale);
    }
    let Some(db) = txn.open_subdb_existing(&def.tree_name(), elmdb_storage::DbFlags::DEFAULT)? else {
        return Ok(false);
    };
    let cached = collators.get_or_build(locale)?;
    elmdb_projections::order::stamp_matches(txn, db, &cached)
}

/// Finds a ready `Trigram` index on `type_id` covering `field`.
pub fn find_ready_trigram_index<'a, R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    schema: &'a CompiledSchema,
    type_id: TypeId,
    field: FieldId,
) -> Result<Option<&'a IndexDef>> {
    find_ready_trigram_index_with_meta(txn, dbs, None, schema, type_id, field)
}

pub(crate) fn find_ready_trigram_index_with_meta<'a, R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &'a CompiledSchema,
    type_id: TypeId,
    field: FieldId,
) -> Result<Option<&'a IndexDef>> {
    for def in &schema.indexes {
        if def.type_id != type_id {
            continue;
        }
        if let IndexKind::Trigram { fields } = &def.kind
            && fields.contains(&field)
            && is_index_ready_cached(txn, dbs, meta, def.id)?
        {
            return Ok(Some(def));
        }
    }
    Ok(None)
}

/// Extracts required lowercase 3-char trigrams from a `regex` pattern via a single `regex_syntax::hir` parse
/// (including small `HirKind::Class` expansions up to 8 chars, matching v2 spec §5.2!).
pub fn extract_regex_trigrams(pattern: &str) -> Vec<String> {
    let Ok(hir) = regex_syntax::parse(pattern) else {
        return Vec::new();
    };
    let mut literals = Vec::new();
    collect_required_literals(&hir, &mut literals);
    let mut out = Vec::new();
    for lit in literals {
        out.extend(trigram::extract_trigrams(&lit));
    }
    out.sort();
    out.dedup();
    out
}

fn collect_required_literals(hir: &Hir, out: &mut Vec<String>) {
    match hir.kind() {
        HirKind::Literal(lit) => {
            if let Ok(s) = std::str::from_utf8(&lit.0) {
                out.push(s.to_owned());
            }
        }
        HirKind::Capture(cap) => collect_required_literals(&cap.sub, out),
        HirKind::Concat(subs) => {
            // Merge adjacent literal / small single-char class pieces into contiguous substrings!
            let mut runs: Vec<String> = vec![String::new()];
            for sub in subs {
                match sub.kind() {
                    HirKind::Literal(lit) => {
                        if let Ok(s) = std::str::from_utf8(&lit.0) {
                            for r in &mut runs {
                                r.push_str(s);
                            }
                        } else {
                            flush_runs(&mut runs, out);
                        }
                    }
                    HirKind::Class(cls) => {
                        if let Some(chars) = expand_small_class(cls, 8)
                            && runs.len().saturating_mul(chars.len()) <= 8
                        {
                            let mut next = Vec::with_capacity(runs.len() * chars.len());
                            for r in &runs {
                                for &c in &chars {
                                    let mut nr = r.clone();
                                    nr.push(c);
                                    next.push(nr);
                                }
                            }
                            runs = next;
                        } else {
                            flush_runs(&mut runs, out);
                        }
                    }
                    HirKind::Capture(cap) => {
                        flush_runs(&mut runs, out);
                        collect_required_literals(&cap.sub, out);
                    }
                    _ => flush_runs(&mut runs, out),
                }
            }
            flush_runs(&mut runs, out);
        }
        HirKind::Repetition(rep) if rep.min >= 1 => {
            collect_required_literals(&rep.sub, out);
        }
        _ => {}
    }
}

fn flush_runs(runs: &mut Vec<String>, out: &mut Vec<String>) {
    if runs.len() == 1 {
        if runs[0].chars().count() >= 3 {
            out.push(std::mem::take(&mut runs[0]));
        } else {
            runs[0].clear();
        }
    } else if runs.len() > 1 {
        // Take trigrams common to ALL expanded branches!
        let mut common = trigram::extract_trigrams(&runs[0]);
        for r in &runs[1..] {
            let other = trigram::extract_trigrams(r);
            common.retain(|t| other.binary_search(t).is_ok());
        }
        out.extend(common);
        runs.clear();
        runs.push(String::new());
    }
}

fn expand_small_class(cls: &regex_syntax::hir::Class, max_chars: usize) -> Option<Vec<char>> {
    let mut out = Vec::new();
    match cls {
        regex_syntax::hir::Class::Unicode(u) => {
            for r in u.ranges() {
                for c in r.start()..=r.end() {
                    out.push(c);
                    if out.len() > max_chars {
                        return None;
                    }
                }
            }
        }
        regex_syntax::hir::Class::Bytes(b) => {
            for r in b.ranges() {
                for byte in r.start()..=r.end() {
                    if !byte.is_ascii() {
                        return None;
                    }
                    out.push(byte as char);
                    if out.len() > max_chars {
                        return None;
                    }
                }
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// `Spread`-adaptive multi-list Leapfrog sorted `EntityKey` intersection.
///
/// Uses exponential galloping seek when one list is much longer than the other,
/// running in `O(min_len * log(max_len / min_len))` instead of `O(sum_lens)`!
pub fn leapfrog_intersect(mut lists: Vec<Vec<EntityKey>>) -> Vec<EntityKey> {
    if lists.is_empty() {
        return Vec::new();
    }
    for l in &mut lists {
        l.sort_unstable();
        l.dedup();
        if l.is_empty() {
            return Vec::new();
        }
    }
    if lists.len() == 1 {
        return lists.pop().unwrap();
    }
    // Sort lists ascending by cardinality so the rarest list drives the leapfrog!
    lists.sort_by_key(Vec::len);

    let mut pos = vec![0usize; lists.len()];
    let mut out = Vec::with_capacity(lists[0].len());
    let mut max_key = lists[0][0];
    let mut p = 0usize;
    let k = lists.len();

    loop {
        let min_key = lists[p][pos[p]];
        if min_key == max_key {
            // Check if all lists are aligned on `max_key`!
            let mut all_eq = true;
            for i in 0..k {
                if lists[i][pos[i]] != max_key {
                    all_eq = false;
                    let target = max_key;
                    let next_idx = gallop_ge(&lists[i], pos[i], target);
                    if next_idx >= lists[i].len() {
                        return out;
                    }
                    pos[i] = next_idx;
                    if lists[i][next_idx] > max_key {
                        max_key = lists[i][next_idx];
                    }
                }
            }
            if all_eq {
                out.push(max_key);
                pos[0] += 1;
                if pos[0] >= lists[0].len() {
                    return out;
                }
                max_key = lists[0][pos[0]];
                p = 1 % k;
            }
        } else {
            let next_idx = gallop_ge(&lists[p], pos[p], max_key);
            if next_idx >= lists[p].len() {
                return out;
            }
            pos[p] = next_idx;
            if lists[p][next_idx] > max_key {
                max_key = lists[p][next_idx];
            }
            p = (p + 1) % k;
        }
    }
}

/// Exponential galloping search for the smallest index `>= start` with `slice[idx] >= target`.
#[inline]
fn gallop_ge(slice: &[EntityKey], start: usize, target: EntityKey) -> usize {
    if start >= slice.len() || slice[start] >= target {
        return start;
    }
    let mut step = 1usize;
    let mut lo = start;
    let mut hi = (start + step).min(slice.len());
    while hi < slice.len() && slice[hi] < target {
        lo = hi;
        step = step.saturating_mul(2);
        hi = start.saturating_add(step).min(slice.len());
    }
    lo + slice[lo..hi].partition_point(|&k| k < target)
}

/// Flattens top-level `FilterExpr::And` conjuncts into a flat list for pushdown analysis.
pub fn flatten_and(expr: &FilterExpr, out: &mut Vec<FilterExpr>) {
    match expr {
        FilterExpr::And(parts) => {
            for p in parts {
                flatten_and(p, out);
            }
        }
        other => out.push(other.clone()),
    }
}

/// Computes (or fetches from `PlanCache`) the high-level access strategy for `plan`.
pub fn optimize_plan<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    schema: &CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    plan: &LogicalPlan,
    cache: Option<&PlanCache>,
) -> Result<(CachedStrategy, bool)> {
    let (strat, hit) = optimize_plan_with_meta(
        Some(elmdb_storage::locks::LockScopeId::DEFAULT),
        txn,
        dbs,
        None,
        schema,
        collators,
        plan,
        cache,
    )?;
    Ok((Arc::unwrap_or_clone(strat), hit))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn optimize_plan_with_meta<R: KvRead>(
    scope: Option<elmdb_storage::locks::LockScopeId>,
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    plan: &LogicalPlan,
    cache: Option<&PlanCache>,
) -> Result<(Arc<CachedStrategy>, bool)> {
    let maint_seq = match meta {
        Some(m) => m.maint_seq(),
        None => read_maint_seq(txn, dbs)?,
    };
    let shape_key = scope.map(|s| PlanShapeKey::from_plan(s, schema.epoch, maint_seq, plan));
    if let (Some(c), Some(key)) = (cache, shape_key.as_ref())
        && let Some(hit) = c.get(key)
    {
        // Verify any cached index is still Ready (and stamp-valid for Order indexes).
        let valid = hit.chosen_index.is_none_or(|id| is_index_ready_cached(txn, dbs, meta, id).unwrap_or(false))
            && hit.order_index_id().is_none_or(|id| {
                if !is_index_ready_cached(txn, dbs, meta, id).unwrap_or(false) {
                    return false;
                }
                if let Some(def) = schema.index_by_id(id)
                    && let IndexKind::Order { locale, .. } = &def.kind
                {
                    return order_index_stamp_matches_cached(txn, schema, collators, meta, def, locale)
                        .unwrap_or(false);
                }
                true
            })
            && hit.use_trigram_index.is_none_or(|id| is_index_ready_cached(txn, dbs, meta, id).unwrap_or(false));
        if valid {
            return Ok((hit, true));
        }
    }

    let (strategy, any_not_ready) = compute_strategy(txn, dbs, meta, schema, collators, &plan.root)?;
    if let (Some(c), Some(key)) = (cache, shape_key)
        && !any_not_ready
    {
        c.put(key, strategy.clone());
    }
    Ok((Arc::new(strategy), false))
}

fn any_index_not_ready_for_type<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    type_id: TypeId,
) -> Result<bool> {
    for idx in &schema.indexes {
        if idx.type_id == type_id {
            if !is_index_ready_cached(txn, dbs, meta, idx.id)? {
                return Ok(true);
            }
            if let IndexKind::Order { locale, .. } = &idx.kind
                && !order_index_stamp_matches_cached(txn, schema, collators, meta, idx, locale)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Returns `true` when `after` imposes no pagination boundary (`None` or `Some(Cursor::Offset(0))`).
#[inline]
pub(crate) fn is_no_after(after: Option<&Cursor>) -> bool {
    after.is_none() || matches!(after, Some(Cursor::Offset(0)))
}

/// Single authoritative ordering planner shared by `compute_strategy` (`PlanCache`) and
/// `exec::order_slice::eval_order_slice` (for nested or uncached `OrderSlice` nodes).
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_order_slice<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    input: &LogicalNode,
    order: &OrderSpec,
    after: Option<&Cursor>,
    limit: Option<u64>,
) -> Result<(OrderPlan, Option<CompoundIndexMatch>, bool)> {
    // 1. Direct `TAG_TYPE_LIVE` / `TAG_TYPE_LIST` scan for `OrderSpec::EntityKey` on single-type `Source(Type)`.
    if let LogicalNode::Source(SourceSpec::Type { include_trashed, .. }) = input {
        match order {
            OrderSpec::EntityKey(OrderDir::Asc)
                if !(*include_trashed && matches!(after, Some(Cursor::Offset(o)) if *o > 0)) =>
            {
                return Ok((OrderPlan::TypeKeyOrder, None, false));
            }
            OrderSpec::EntityKey(OrderDir::Desc)
                if !*include_trashed && (after.is_none() || matches!(after, Some(Cursor::Offset(_)))) =>
            {
                return Ok((OrderPlan::TypeKeyOrder, None, false));
            }
            OrderSpec::EntityKey(_) | OrderSpec::Score(_) | OrderSpec::Field { .. } => {}
        }
    }
    if let LogicalNode::Source(SourceSpec::Types { .. }) = input
        && matches!(order, OrderSpec::EntityKey(OrderDir::Asc))
        && (after.is_none() || matches!(after, Some(Cursor::EntityKey(_))))
    {
        return Ok((OrderPlan::TypeKeyOrder, None, false));
    }

    let is_none_or_offset = after.is_none() || matches!(after, Some(Cursor::Offset(_)));
    let has_nonzero_offset = matches!(after, Some(Cursor::Offset(o)) if *o > 0);

    // 2. Direct Order/Value index scan or keyset seek on unfiltered live `Source(Type)`.
    if let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = input
        && let OrderSpec::Field { field, locale, .. } = order
    {
        if let Some(loc) = locale {
            if is_none_or_offset
                && let Some(idx) =
                    find_ready_order_index_with_meta(txn, dbs, meta, schema, collators, *type_id, *field, loc)?
            {
                return Ok((OrderPlan::OrderIndex(idx.id), None, false));
            }
        } else {
            let supports_value_order = is_none_or_offset || is_indexable_field_cursor(after);
            if supports_value_order
                && let Some(idx) = find_ready_value_index_with_meta(txn, dbs, meta, schema, *type_id, *field)?
                && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
            {
                let plan =
                    if is_none_or_offset { OrderPlan::ValueIndexScan(idx.id) } else { OrderPlan::ValueKeyset(idx.id) };
                return Ok((plan, None, false));
            }
        }
    }

    // 3. Compound `Value` index Filter + aligned Order pushdown (`after: None | Offset`, `locale: None`).
    //    Guarded so keyset-paginated queries never bias `chosen_index` toward an unusable `order_aligned`
    //    index over a more selective pure-filter compound index.
    let mut compound_overflow = false;
    if is_none_or_offset
        && let LogicalNode::Filter { input: src, expr } = input
        && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref()
        && let OrderSpec::Field { field, locale: None, .. } = order
    {
        let mut conjuncts = Vec::new();
        flatten_and(expr, &mut conjuncts);
        let (matched, overflow) =
            find_best_compound_value_index_tracked(txn, dbs, meta, schema, *type_id, &conjuncts, Some(*field))?;
        compound_overflow = overflow;
        if let Some(m) = matched {
            let offset_ok = !has_nonzero_offset || m.covers_all_conjuncts(conjuncts.len());
            if m.order_aligned && offset_ok {
                return Ok((OrderPlan::CompoundValueOrder(m.index_id), Some(m), compound_overflow));
            }
            let top_k_heap = !has_nonzero_offset && limit.is_some_and(|l| l <= TOP_K_HEAP_THRESHOLD as u64);
            return Ok((
                if top_k_heap { OrderPlan::TopKHeap } else { OrderPlan::FullSort },
                Some(m),
                compound_overflow,
            ));
        }
    }

    let top_k_heap = !has_nonzero_offset && limit.is_some_and(|l| l <= TOP_K_HEAP_THRESHOLD as u64);

    // 4. Push `limit` into `LogicalNode::Score` for `OrderSpec::Score(Desc)` with no cursor.
    if is_no_after(after)
        && matches!(order, OrderSpec::Score(OrderDir::Desc))
        && matches!(input, LogicalNode::Score { .. })
    {
        return Ok((OrderPlan::ScoreLimit { top_k_heap }, None, compound_overflow));
    }

    // 5. Bounded `TopKHeap` vs `FullSort`.
    Ok((if top_k_heap { OrderPlan::TopKHeap } else { OrderPlan::FullSort }, None, compound_overflow))
}

fn compute_strategy<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    meta: Option<&SnapshotMetaCache>,
    schema: &CompiledSchema,
    collators: &elmdb_projections::CollatorCache,
    root: &LogicalNode,
) -> Result<(CachedStrategy, bool)> {
    // Detect `Terminal(Count)` over `Filter(Eq)` over `Source(Type { include_trashed: false })` -> O(1) count pushdown!
    // Must verify BOTH `is_single_value_indexable` AND single-field Value index (`fields.len() == 1`).
    if let LogicalNode::Terminal { input, terminal: TerminalSpec::Count } = root
        && let LogicalNode::Filter { input: src, expr: FilterExpr::Eq(field, val) } = input.as_ref()
        && value::is_single_value_indexable(val)
        && let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref()
        && let Some(idx) = find_ready_value_index_with_meta(txn, dbs, meta, schema, *type_id, *field)?
        && matches!(&idx.kind, IndexKind::Value { fields, .. } if fields.len() == 1)
    {
        let any_not_ready = any_index_not_ready_for_type(txn, dbs, meta, schema, collators, *type_id)?;
        return Ok((
            CachedStrategy {
                access_label: format!("O1CountPushdown({})", idx.name),
                chosen_index: Some(idx.id),
                use_count_pushdown: true,
                order_plan: None,
                use_trigram_index: None,
            },
            any_not_ready,
        ));
    }

    // Walk down to find base `(TypeId, include_trashed)`, any Filter, and any OrderSlice!
    let mut base_type: Option<TypeId> = None;
    let mut chosen_index: Option<IndexId> = None;
    let mut order_plan: Option<OrderPlan> = None;
    let mut use_trigram_index: Option<IndexId> = None;
    let mut compound_overflow = false;
    let mut access_label = "PrimaryScan".to_owned();

    // Find source type first.
    let mut cur = root;
    loop {
        match cur {
            LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) => {
                base_type = Some(*type_id);
                break;
            }
            LogicalNode::Source(_) => break,
            LogicalNode::Filter { input, .. }
            | LogicalNode::Score { input, .. }
            | LogicalNode::Traverse { input, .. }
            | LogicalNode::GraphAnalyze { input, .. }
            | LogicalNode::Distinct { input }
            | LogicalNode::OrderSlice { input, .. }
            | LogicalNode::Terminal { input, .. } => cur = input.as_ref(),
        }
    }

    // Walk down from `root` to plan the outermost `OrderSlice` (all source/order kinds) and any
    // direct live-source `Filter` index pushdown.
    let mut walk = root;
    loop {
        match walk {
            LogicalNode::OrderSlice { input, order, after, limit } => {
                if order_plan.is_none() {
                    let (op, comp_match, overflow) =
                        plan_order_slice(txn, dbs, meta, schema, collators, input, order, after.as_ref(), *limit)?;
                    order_plan = Some(op);
                    compound_overflow |= overflow;
                    if let Some(m) = comp_match {
                        chosen_index = Some(m.index_id);
                        access_label = format!("ValueIndex({})", m.index_name);
                    }
                }
                walk = input.as_ref();
            }
            LogicalNode::Filter { input, expr } => {
                if let Some(tid) = base_type
                    && matches!(
                        input.as_ref(),
                        LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) if *type_id == tid
                    )
                {
                    let mut conjuncts = Vec::new();
                    flatten_and(expr, &mut conjuncts);
                    if chosen_index.is_none() {
                        let (matched, overflow) =
                            find_best_compound_value_index_tracked(txn, dbs, meta, schema, tid, &conjuncts, None)?;
                        compound_overflow |= overflow;
                        if let Some(m) = matched {
                            chosen_index = Some(m.index_id);
                            access_label = format!("ValueIndex({})", m.index_name);
                        }
                    }
                    for c in &conjuncts {
                        match c {
                            FilterExpr::Eq(f, _)
                            | FilterExpr::In(f, _)
                            | FilterExpr::Range { field: f, .. }
                            | FilterExpr::StartsWith(f, _) => {
                                if chosen_index.is_none()
                                    && let Some(idx) =
                                        find_ready_value_index_with_meta(txn, dbs, meta, schema, tid, *f)?
                                {
                                    chosen_index = Some(idx.id);
                                    access_label = format!("ValueIndex({})", idx.name);
                                }
                            }
                            FilterExpr::Contains(f, _) | FilterExpr::Regex(f, _) => {
                                if use_trigram_index.is_none()
                                    && let Some(idx) =
                                        find_ready_trigram_index_with_meta(txn, dbs, meta, schema, tid, *f)?
                                {
                                    use_trigram_index = Some(idx.id);
                                    if chosen_index.is_none() {
                                        access_label = format!("TrigramIndex({})", idx.name);
                                    }
                                }
                            }
                            FilterExpr::Ne(..)
                            | FilterExpr::IsPresent(..)
                            | FilterExpr::IsNull(..)
                            | FilterExpr::HasLink { .. }
                            | FilterExpr::And(..)
                            | FilterExpr::Or(..)
                            | FilterExpr::Not(..) => {}
                        }
                    }
                }
                walk = input.as_ref();
            }
            LogicalNode::Source(_) => break,
            LogicalNode::Score { input, .. }
            | LogicalNode::Traverse { input, .. }
            | LogicalNode::GraphAnalyze { input, .. }
            | LogicalNode::Distinct { input }
            | LogicalNode::Terminal { input, .. } => walk = input.as_ref(),
        }
    }

    let any_not_ready = match base_type {
        Some(tid) => any_index_not_ready_for_type(txn, dbs, meta, schema, collators, tid)?,
        None => false,
    };
    Ok((
        CachedStrategy { access_label, chosen_index, use_count_pushdown: false, order_plan, use_trigram_index },
        any_not_ready || compound_overflow,
    ))
}

#[cfg(test)]
mod phase2_optimizer_tests {
    use super::*;

    #[test]
    fn bounds_comparable_and_binds_all_columns() {
        assert!(bounds_comparable(&CanonicalValue::Int(1), &CanonicalValue::Float(2.0)));
        assert!(bounds_comparable(&CanonicalValue::Bool(false), &CanonicalValue::Bool(true)));
        assert!(!bounds_comparable(&CanonicalValue::Int(1), &CanonicalValue::String("a".into())));
        assert!(!bounds_comparable(&CanonicalValue::Null, &CanonicalValue::Null));

        let m_full = CompoundIndexMatch {
            index_id: IndexId(1),
            index_name: "idx".into(),
            index_fields: vec![FieldId(1), FieldId(2)],
            eq_conjuncts: vec![0],
            trailing_conjunct: Some(1),
            order_aligned: true,
            byte_range: None,
        };
        assert!(m_full.binds_all_columns());
        let mut m_part = m_full;
        m_part.trailing_conjunct = None;
        assert!(!m_part.binds_all_columns());
    }

    #[test]
    fn snapshot_meta_cache_order_index_and_not_ready_type_filter() {
        use elmdb_engine::catalog::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_engine::{Engine, EntityKey};
        use elmdb_projections::state::{BuildState, write_build_state};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{DbFlags, KvMut, LockScopeId};
        use std::collections::BTreeMap;

        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();

        let mut raw = RawSchema::default();
        let mut fields = BTreeMap::new();
        fields.insert("title".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false });
        let mut a_indexes = BTreeMap::new();
        a_indexes.insert(
            "idx_a_order".into(),
            RawIndex {
                kind: RawIndexKind::Order { field: "title".into(), locale: "en-US".into(), store_ext_id: true },
            },
        );
        raw.types.insert("A".into(), RawType { fields: fields.clone(), indexes: a_indexes, ..Default::default() });
        let mut b_indexes = BTreeMap::new();
        b_indexes.insert(
            "idx_b_val".into(),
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
        raw.types.insert("B".into(), RawType { fields, indexes: b_indexes, ..Default::default() });
        eng.set_schema(&raw).unwrap();

        let sc_init = eng.schema();
        let idx_a = sc_init.indexes.iter().find(|i| i.name == "idx_a_order").unwrap().clone();
        let idx_b_id = sc_init.indexes.iter().find(|i| i.name == "idx_b_val").unwrap().id;
        let collators = elmdb_projections::CollatorCache::default();
        let cached_col = collators.get_or_build("en-US").unwrap();
        // Stamp `idx_a_order` Ready and mark `idx_b_val` Building.
        eng.run_maintenance_write(|txn, _schema, dbs| {
            let db = txn.open_subdb(&idx_a.tree_name(), DbFlags::DEFAULT)?;
            elmdb_projections::order::write_stamp(txn, db, &cached_col)?;
            write_build_state(txn, dbs, idx_a.id, &BuildState::Ready)?;
            write_build_state(
                txn,
                dbs,
                idx_b_id,
                &BuildState::Building { built_up_to: EntityKey(0), high_water: EntityKey(10) },
            )?;
            Ok(())
        })
        .unwrap();

        let (ro, sc) = eng.begin_read_pinned().unwrap();
        let tid_a = sc.type_by_name("A").unwrap().id;
        let tid_b = sc.type_by_name("B").unwrap().id;
        let title_a = sc.type_by_name("A").unwrap().field_by_name("title").unwrap().id;

        // 1. `SnapshotMetaCache::maint_seq` returns exact value (not constant 1).
        let meta0 = SnapshotMetaCache::new(LockScopeId::fresh(), 1, 1, 0);
        assert_eq!(meta0.maint_seq(), 0);
        let meta7 = SnapshotMetaCache::new(LockScopeId::fresh(), 1, 1, 7);
        assert_eq!(meta7.maint_seq(), 7);

        // 2. `find_ready_order_index` returns `Some(idx_a_order)`.
        let found = find_ready_order_index(&ro, &eng.dbs(), &sc, &collators, tid_a, title_a, "en-US").unwrap();
        assert_eq!(found.map(|i| i.name.as_str()), Some("idx_a_order"));

        // 3. `any_index_not_ready_for_type` is `false` for A (ready) and `true` for B (not ready).
        assert!(!any_index_not_ready_for_type(&ro, &eng.dbs(), None, &sc, &collators, tid_a).unwrap());
        assert!(any_index_not_ready_for_type(&ro, &eng.dbs(), None, &sc, &collators, tid_b).unwrap());

        // 4. `find_best_compound_value_index` returns `Some(idx_b_val)` once `idx_b_val` is Ready.
        drop(ro);
        eng.run_maintenance_write(|txn, _schema, dbs| {
            write_build_state(txn, dbs, idx_b_id, &BuildState::Ready)?;
            Ok(())
        })
        .unwrap();
        let (ro2, sc2) = eng.begin_read_pinned().unwrap();
        let title_b = sc2.type_by_name("B").unwrap().field_by_name("title").unwrap().id;
        let conjunct = crate::ir::FilterExpr::Eq(title_b, elmdb_wire::CanonicalValue::String("x".into()));
        let best = find_best_compound_value_index(&ro2, &eng.dbs(), &sc2, tid_b, &[conjunct], None).unwrap();
        assert_eq!(best.map(|m| m.index_name), Some("idx_b_val".to_owned()));
    }
}
