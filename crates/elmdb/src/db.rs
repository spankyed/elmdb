//! Unified clean-room elmdb v2 `Database` facade composing:
//! `elmdb-hardwood` + `elmdb-os` + `elmdb-engine` + `elmdb-projections` + `elmdb-vec` + `elmdb-query` + `elmdb-invalidation`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64 as StdAtomicU64;
use std::sync::{Arc, Weak};
use std::time::Duration;

use rustc_hash::{FxHashMap, FxHashSet};

use elmdb_engine::{
    BatchOutcome, BeforeCommitHook, CompiledSchema, DB_FORMAT_MAGIC, DB_FORMAT_VERSION, Engine, EntityKey,
    HookRoundSnapshot, IndexId, IndexKind, MAX_HOOK_ROUNDS, RawSchema, RelKey, StoredEdge, StoredRow, TxnCtx, TypeMask,
    check_primary_integrity, count_type_keys, get_counter_in_txn, list_counters_in_txn, lookup_ext_id_in_txn,
    read_commit_seq, read_maint_seq, read_relations_in_filtered_in_txn, read_relations_in_in_txn,
    read_relations_out_filtered_in_txn, read_relations_out_in_txn, read_single_field, read_stored_row,
    row::decode_row_header, scan_type_keys,
};
use elmdb_hardwood::{
    ChangedEntities, ChangedPosition, CursorAdvanceSpec, Durability, DurabilityCallback, ExternalChangeListener,
    FeedDeltaEntry, HardwoodDirectReadTxn, HardwoodError, HardwoodKvStore, StoredCursorValue, TREE_META,
    js_safe_to_seq, seq_to_js_safe, u64_to_seq,
};
use elmdb_invalidation::{
    LiveQueryHub, MAX_BACKWARD_CLOCK_STEP_MS, NextDue, TickResult, WatchId, WatchPolicy, clamp_watch_now_ms,
};
use elmdb_projections::{BuildPolicy, IndexStatus as ProjIndexStatus, ProjectionRegistry, rank};
use elmdb_query::{EdgeDir, ExecBudgets, LogicalPlan, QueryEngine, QueryOutput};
use elmdb_storage::locks::sync::{AtomicU64, Condvar, Mutex, Ordering};
use elmdb_storage::{DbFlags, DurabilityMode, KvCursor, KvRead, OsVfs, StorageError, SystemClock};
use elmdb_vec::{
    DEFAULT_DRAIN_BATCH, PENDING_BACKPRESSURE_THRESHOLD, VectorProjection, drain_pending_batch_with_receipt,
    read_entity_embeddings, vector_health_in_txn,
};
use elmdb_wire::{CanonicalValue, ElmdbError, EntityTarget, ErrorCode, Result, WireOp, decode_batch};

use crate::group_commit::GroupCommitQueue;
use crate::lifecycle::{DbLifecycle, LifecycleGuard};
use crate::protocol::{
    BatchResult, CanonicalQueryAnswer, CanonicalQuerySpec, CanonicalRelationRow, CanonicalRow, CheckReport,
    DatabaseStats, IndexStatus, OpenReport, QueryAnswer, QuerySpec, RelationRow, RestoredReport, Row, Schema,
    SchemaChange, compile_query_spec, compile_query_spec_canonical, materialize_query_answer,
    materialize_query_answer_canonical,
};

type EngineHandle = Engine<HardwoodKvStore, OsVfs, SystemClock>;

const BACKUP_MARKER: &str = ".elmdb-backup";

static NEXT_STAGING_NONCE: StdAtomicU64 = StdAtomicU64::new(1);
static NEXT_DB_ID: StdAtomicU64 = StdAtomicU64::new(1);
/// High bit tag distinguishing host `beforeCommit` hook IDs from engine Rust hook IDs.
/// Kept at bit 48 so every hook ID stays exact within IEEE-754 JS safe integers (`< 2^53`).
const HOST_HOOK_ID_FLAG: u64 = 1u64 << 48;

/// Options controlling `Database::transact_scoped` / `Database::transact_scoped_receipt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransactOptions {
    /// Whether `beforeCommit` hooks fire on the outermost commit (default `true`).
    /// Pass `false` for projection catch-up chunks that must bypass hooks.
    pub run_before_commit: bool,
    /// When `true`, ensures the committed transaction is synced durably before returning (default `false`).
    pub wait_durable: bool,
    /// Optional commit sequence that must still be held in database history under the writer lock
    /// before the callback executes (default `None`). If recovery lost the commit, the transaction
    /// aborts before running the callback with [`ErrorCode::DurabilityLost`].
    pub holds: Option<u64>,
}

impl Default for TransactOptions {
    fn default() -> Self {
        Self { run_before_commit: true, wait_durable: false, holds: None }
    }
}

enum ReadViewTxn<'a, 's> {
    Direct(&'a HardwoodDirectReadTxn<'s>),
    Active(&'a elmdb_storage::GatedWriteTxn<'s, HardwoodKvStore, OsVfs>),
}

/// Zero-hop read-only view pinned to ONE `hardwood` snapshot (or active transaction for RYOW).
///
/// Created by [`Database::read_scoped`]. Every read executed through this view shares a single
/// snapshot with zero actor-thread hops on the reading thread, and works on `read_only: true`
/// database handles.
pub struct ReadView<'a, 's> {
    db: &'a Database,
    eng: &'a EngineHandle,
    txn: ReadViewTxn<'a, 's>,
    schema: &'a Arc<CompiledSchema>,
}

impl<'a, 's> ReadView<'a, 's> {
    /// Returns the pinned compiled schema active for this snapshot.
    #[must_use]
    pub fn schema(&self) -> &Arc<CompiledSchema> {
        self.schema
    }

    /// Returns the JS-safe committed snapshot sequence of this pinned view.
    ///
    /// Inside a dirty active `transact_scoped`, returns `reads_from_seq` (the committed base
    /// snapshot sequence), never the uncommitted pending `commit_seq`.
    #[must_use]
    pub fn read_seq(&self) -> u64 {
        match self.txn {
            ReadViewTxn::Direct(ro) => ro.txnid(),
            ReadViewTxn::Active(tx) => tx.reads_from_seq().unwrap_or_else(|| tx.txnid()),
        }
    }

    /// Reads a raw `StoredRow` by external ID within this pinned snapshot.
    pub fn get_row(&self, ext_id: &str) -> Result<Option<StoredRow>> {
        let dbs = self.eng.dbs();
        match self.txn {
            ReadViewTxn::Direct(ro) => {
                let Some(key) = lookup_ext_id_in_txn(ro, &dbs, ext_id)? else {
                    return Ok(None);
                };
                read_stored_row(ro, self.schema, &dbs, key)
            }
            ReadViewTxn::Active(tx) => {
                let Some(key) = lookup_ext_id_in_txn(tx, &dbs, ext_id)? else {
                    return Ok(None);
                };
                read_stored_row(tx, self.schema, &dbs, key)
            }
        }
    }

    /// Reads one entity row and resolves all `EntityRef` fields within this pinned snapshot.
    pub fn get_row_resolved(&self, ext_id: &str) -> Result<Option<Row>> {
        self.get_canonical_row_resolved(ext_id).map(|opt| opt.map(CanonicalRow::into_json))
    }

    /// Reads one lossless canonical entity row within this pinned snapshot.
    pub fn get_canonical_row_resolved(&self, ext_id: &str) -> Result<Option<CanonicalRow>> {
        let dbs = self.eng.dbs();
        match self.txn {
            ReadViewTxn::Direct(ro) => read_canonical_row_resolved_in_txn(ro, self.schema, &dbs, ext_id),
            ReadViewTxn::Active(tx) => read_canonical_row_resolved_in_txn(tx, self.schema, &dbs, ext_id),
        }
    }

    /// Reads and resolves a single field of `ext_id` via O(log F) `FieldDir` binary search.
    pub fn get_field(&self, ext_id: &str, field_name: &str) -> Result<Option<CanonicalValue>> {
        let dbs = self.eng.dbs();
        match self.txn {
            ReadViewTxn::Direct(ro) => read_single_field(ro, self.schema, &dbs, ext_id, field_name),
            ReadViewTxn::Active(tx) => read_single_field(tx, self.schema, &dbs, ext_id, field_name),
        }
    }

    /// Reads edges for `ext_id` within this pinned snapshot.
    pub fn get_edges(&self, ext_id: &str, rel_kind: Option<&str>, dir: EdgeDir) -> Result<Vec<StoredEdge>> {
        let dbs = self.eng.dbs();
        let mut out = Vec::new();
        match self.txn {
            ReadViewTxn::Direct(ro) => {
                if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                    out.extend(read_relations_out_in_txn(ro, self.schema, &dbs, ext_id, rel_kind)?);
                }
                if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                    out.extend(read_relations_in_in_txn(ro, self.schema, &dbs, ext_id, rel_kind)?);
                }
            }
            ReadViewTxn::Active(tx) => {
                if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                    out.extend(read_relations_out_in_txn(tx, self.schema, &dbs, ext_id, rel_kind)?);
                }
                if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                    out.extend(read_relations_in_in_txn(tx, self.schema, &dbs, ext_id, rel_kind)?);
                }
            }
        }
        Ok(out)
    }

    /// Reads edges for `ext_id` with resolved endpoint string IDs within this pinned snapshot.
    pub fn get_edges_resolved(&self, ext_id: &str, rel_kind: Option<&str>, dir: EdgeDir) -> Result<Vec<RelationRow>> {
        self.get_canonical_edges_resolved(ext_id, rel_kind, dir)
            .map(|edges| edges.into_iter().map(CanonicalRelationRow::into_json).collect())
    }

    /// Reads edges for `ext_id` with lossless canonical `info` payloads within this pinned snapshot.
    pub fn get_canonical_edges_resolved(
        &self,
        ext_id: &str,
        rel_kind: Option<&str>,
        dir: EdgeDir,
    ) -> Result<Vec<CanonicalRelationRow>> {
        self.get_canonical_edges_resolved_filtered(ext_id, rel_kind, dir, None)
    }

    /// Reads edges for `ext_id` with optional `target_id` filter within this pinned snapshot.
    pub fn get_canonical_edges_resolved_filtered(
        &self,
        ext_id: &str,
        rel_kind: Option<&str>,
        dir: EdgeDir,
        target_id: Option<&str>,
    ) -> Result<Vec<CanonicalRelationRow>> {
        let dbs = self.eng.dbs();
        match self.txn {
            ReadViewTxn::Direct(ro) => {
                read_canonical_edges_resolved_in_txn(ro, self.schema, &dbs, ext_id, rel_kind, dir, target_id)
            }
            ReadViewTxn::Active(tx) => {
                read_canonical_edges_resolved_in_txn(tx, self.schema, &dbs, ext_id, rel_kind, dir, target_id)
            }
        }
    }

    /// Reads generic transactional counter `name` (`0` if unset) within this pinned snapshot.
    pub fn get_counter(&self, name: &str) -> Result<u64> {
        let dbs = self.eng.dbs();
        match self.txn {
            ReadViewTxn::Direct(ro) => get_counter_in_txn(ro, &dbs, name),
            ReadViewTxn::Active(tx) => get_counter_in_txn(tx, &dbs, name),
        }
    }

    /// Lists all generic transactional counters within this pinned snapshot.
    pub fn list_counters(&self) -> Result<BTreeMap<String, u64>> {
        let dbs = self.eng.dbs();
        match self.txn {
            ReadViewTxn::Direct(ro) => list_counters_in_txn(ro, &dbs),
            ReadViewTxn::Active(tx) => list_counters_in_txn(tx, &dbs),
        }
    }

    /// Reads bounded entity deltas from `TREE_FEED` pinned strictly to this snapshot's `read_seq`.
    pub fn changed_since(&self, types: &[&str], position: &ChangedPosition, limit: usize) -> Result<ChangedEntities> {
        let upper = u64_to_seq(self.read_seq());
        match self.txn {
            ReadViewTxn::Direct(ro) => {
                ro.changed_since(types, position, upper, limit).map_err(|e| ElmdbError::from(StorageError::from(e)))
            }
            ReadViewTxn::Active(tx) => {
                let hw_tx = tx
                    .as_owned_txn()
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "missing owned hardwood write txn"))?;
                hw_tx
                    .changed_since_in_tx(types, position, upper, limit)
                    .map_err(|e| ElmdbError::from(StorageError::from(e)))
            }
        }
    }

    /// Reads projection cursor `name` within this pinned snapshot.
    pub fn read_cursor(&self, name: &str) -> Result<Option<StoredCursorValue>> {
        match self.txn {
            ReadViewTxn::Direct(ro) => ro.read_cursor(name).map_err(|e| ElmdbError::from(StorageError::from(e))),
            ReadViewTxn::Active(tx) => {
                let hw_tx = tx
                    .as_owned_txn()
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "missing owned hardwood write txn"))?;
                hw_tx.read_cursor_in_tx(name).map_err(|e| ElmdbError::from(StorageError::from(e)))
            }
        }
    }

    /// Executes a compiled `LogicalPlan` within this pinned snapshot.
    pub fn execute_query(&self, plan: &LogicalPlan, budgets: ExecBudgets<'_>) -> Result<QueryOutput> {
        let mut noop = elmdb_query::NoopReadRecorder;
        match self.txn {
            ReadViewTxn::Direct(ro) => {
                self.db.query_engine.execute_in_txn(self.eng, ro, self.schema, plan, budgets, &mut noop)
            }
            ReadViewTxn::Active(tx) => {
                self.db.query_engine.execute_in_txn(self.eng, tx, self.schema, plan, budgets, &mut noop)
            }
        }
    }

    /// Compiles, executes, and materializes a `QuerySpec` within this pinned snapshot.
    pub fn execute_query_spec(&self, spec: &QuerySpec, budgets: ExecBudgets<'_>) -> Result<QueryAnswer> {
        let dbs = self.eng.dbs();
        let mut noop = elmdb_query::NoopReadRecorder;
        match self.txn {
            ReadViewTxn::Direct(ro) => {
                let mut lookup_ext = |ext_id: &str| lookup_ext_id_in_txn(ro, &dbs, ext_id);
                let plan = compile_query_spec(self.schema, spec, &mut lookup_ext)?;
                let out = self.db.query_engine.execute_in_txn(self.eng, ro, self.schema, &plan, budgets, &mut noop)?;
                let explain = spec.explain.then_some(&out.explain);
                let resolved_ext_ids = &out.resolved_ext_ids;
                let mut lookup_key = |ek: EntityKey| {
                    if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                        return Ok(Some(ext_id.clone()));
                    }
                    lookup_key_ext_id_in_txn(ro, &dbs, ek)
                };
                materialize_query_answer(
                    self.schema,
                    &plan,
                    out.result,
                    explain,
                    out.next_cursor.as_ref(),
                    &mut lookup_key,
                )
            }
            ReadViewTxn::Active(tx) => {
                let mut lookup_ext = |ext_id: &str| lookup_ext_id_in_txn(tx, &dbs, ext_id);
                let plan = compile_query_spec(self.schema, spec, &mut lookup_ext)?;
                let out = self.db.query_engine.execute_in_txn(self.eng, tx, self.schema, &plan, budgets, &mut noop)?;
                let explain = spec.explain.then_some(&out.explain);
                let resolved_ext_ids = &out.resolved_ext_ids;
                let mut lookup_key = |ek: EntityKey| {
                    if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                        return Ok(Some(ext_id.clone()));
                    }
                    lookup_key_ext_id_in_txn(tx, &dbs, ek)
                };
                materialize_query_answer(
                    self.schema,
                    &plan,
                    out.result,
                    explain,
                    out.next_cursor.as_ref(),
                    &mut lookup_key,
                )
            }
        }
    }

    /// Compiles, executes, and materializes a lossless `CanonicalQuerySpec` within this pinned snapshot.
    pub fn execute_query_spec_canonical(
        &self,
        spec: &CanonicalQuerySpec,
        budgets: ExecBudgets<'_>,
    ) -> Result<CanonicalQueryAnswer> {
        let dbs = self.eng.dbs();
        let mut noop = elmdb_query::NoopReadRecorder;
        match self.txn {
            ReadViewTxn::Direct(ro) => {
                let mut lookup_ext = |ext_id: &str| lookup_ext_id_in_txn(ro, &dbs, ext_id);
                let plan = compile_query_spec_canonical(self.schema, spec, &mut lookup_ext)?;
                let out = self.db.query_engine.execute_in_txn(self.eng, ro, self.schema, &plan, budgets, &mut noop)?;
                let explain = spec.spec.explain.then_some(&out.explain);
                let resolved_ext_ids = &out.resolved_ext_ids;
                let mut lookup_key = |ek: EntityKey| {
                    if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                        return Ok(Some(ext_id.clone()));
                    }
                    lookup_key_ext_id_in_txn(ro, &dbs, ek)
                };
                materialize_query_answer_canonical(
                    self.schema,
                    &plan,
                    out.result,
                    explain,
                    out.next_cursor.as_ref(),
                    &mut lookup_key,
                )
            }
            ReadViewTxn::Active(tx) => {
                let mut lookup_ext = |ext_id: &str| lookup_ext_id_in_txn(tx, &dbs, ext_id);
                let plan = compile_query_spec_canonical(self.schema, spec, &mut lookup_ext)?;
                let out = self.db.query_engine.execute_in_txn(self.eng, tx, self.schema, &plan, budgets, &mut noop)?;
                let explain = spec.spec.explain.then_some(&out.explain);
                let resolved_ext_ids = &out.resolved_ext_ids;
                let mut lookup_key = |ek: EntityKey| {
                    if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                        return Ok(Some(ext_id.clone()));
                    }
                    lookup_key_ext_id_in_txn(tx, &dbs, ek)
                };
                materialize_query_answer_canonical(
                    self.schema,
                    &plan,
                    out.result,
                    explain,
                    out.next_cursor.as_ref(),
                    &mut lookup_key,
                )
            }
        }
    }
}

/// Deterministic post-commit receipt returned by `Database::transact_scoped_receipt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedTransactReceipt<R> {
    pub value: R,
    pub seq: Option<u64>,
    /// Exact snapshot sequence read by this unit (for zero-write durability gating: `seq.unwrap_or(read_seq)`).
    pub read_seq: u64,
    pub durable: bool,
}

/// Entity delta record delivered to host/JS `beforeCommit` hooks.
#[derive(Debug, Clone)]
pub struct HostEntityDelta {
    pub id: String,
    pub type_name: String,
    pub op: &'static str,
}

/// Edge delta record delivered to host/JS `beforeCommit` hooks.
#[derive(Debug, Clone)]
pub struct HostEdgeDelta {
    pub rel_kind: String,
    pub op: &'static str,
    pub source_id: String,
    pub target_id: String,
}

/// Per-round delta payload delivered to host/JS `beforeCommit` hooks (with pending `commit_seq`).
#[derive(Debug, Clone)]
pub struct HostHookDelta {
    pub commit_seq: u64,
    pub entities: Vec<HostEntityDelta>,
    pub edges: Vec<HostEdgeDelta>,
}

/// Host/JS synchronous `beforeCommit` callback invoked while the active transaction savepoint is parked
/// on the calling thread, allowing full RYOW `get`, `query`, `next_counter`, and `pending_commit_seq`.
pub type HostBeforeCommitFn = Arc<dyn Fn(&HostHookDelta) -> Result<Option<Vec<u8>>> + Send + Sync>;

struct RegisteredHostHook {
    id: u64,
    wants: TypeMask,
    callback: HostBeforeCommitFn,
}

type ScopedCommitMeta = (u64, elmdb_storage::CommitReceipt, bool);

#[derive(Debug, Clone, Copy)]
struct MapFullGrowInfo {
    map_size_before: usize,
    hooks_invoked: bool,
}

struct ActiveTxnSlot {
    canonical_dir: PathBuf,
    ctx: Option<TxnCtx<'static, HardwoodKvStore, OsVfs, SystemClock>>,
    commit_seq: Option<u64>,
    read_seq: u64,
    depth: usize,
    map_full_count: u64,
    hooks_invoked: bool,
    cursors_touched: bool,
    cursors_touched_stack: Vec<bool>,
}

impl ActiveTxnSlot {
    fn record_result<T>(&mut self, res: Result<T>) -> Result<T> {
        if let Err(ref err) = res
            && err.is_map_full()
        {
            self.map_full_count = self.map_full_count.saturating_add(1);
        }
        res
    }
}

elmdb_storage::locks::sync::thread_local! {
    static ACTIVE_TXNS: RefCell<FxHashMap<u64, ActiveTxnSlot>> = RefCell::new(FxHashMap::default());
    static ACTIVE_READ_SCOPES: RefCell<FxHashMap<u64, usize>> = RefCell::new(FxHashMap::default());
}

#[inline]
fn try_with_active_txns<R>(f: impl FnOnce(&RefCell<FxHashMap<u64, ActiveTxnSlot>>) -> R) -> Option<R> {
    #[cfg(not(any(loom, shuttle)))]
    return ACTIVE_TXNS.try_with(f).ok();
    #[cfg(any(loom, shuttle))]
    Some(ACTIVE_TXNS.with(f))
}

#[inline]
fn try_with_active_read_scopes<R>(f: impl FnOnce(&RefCell<FxHashMap<u64, usize>>) -> R) -> Option<R> {
    #[cfg(not(any(loom, shuttle)))]
    return ACTIVE_READ_SCOPES.try_with(f).ok();
    #[cfg(any(loom, shuttle))]
    Some(ACTIVE_READ_SCOPES.with(f))
}

struct ReadScopeGuard {
    db_id: u64,
}

impl ReadScopeGuard {
    fn enter(db_id: u64) -> Self {
        let _ = try_with_active_read_scopes(|m| {
            let mut map = m.borrow_mut();
            *map.entry(db_id).or_insert(0) += 1;
        });
        Self { db_id }
    }
}

impl Drop for ReadScopeGuard {
    fn drop(&mut self) {
        let _ = try_with_active_read_scopes(|m| {
            if let Ok(mut map) = m.try_borrow_mut()
                && let Some(count) = map.get_mut(&self.db_id)
            {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(&self.db_id);
                }
            }
        });
    }
}

const MAX_SNAPSHOT_EXPIRED_RETRIES: usize = 3;

#[inline]
fn retry_on_snapshot_expired<R>(mut f: impl FnMut() -> Result<R>) -> Result<R> {
    let mut attempt = 0usize;
    loop {
        match f() {
            Err(err) if err.code == ErrorCode::SnapshotExpired && attempt < MAX_SNAPSHOT_EXPIRED_RETRIES => {
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// Default periodic sync interval for `DurabilityMode::Grouped` (`250 ms`).
pub const DEFAULT_GROUP_COMMIT_INTERVAL: Duration = Duration::from_millis(250);

/// Options for opening a `Database`.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    pub read_only: bool,
    pub durability: DurabilityMode,
    pub build_policy: BuildPolicy,
    pub map_size: Option<usize>,
    pub max_dbs: Option<u32>,
    pub max_readers: Option<u32>,
    pub plan_cache_capacity: usize,
    pub watch_turn_slice_ms: u64,
    /// Periodic durability sync interval when `durability == DurabilityMode::Grouped` (`Duration::ZERO` disables timer).
    pub group_commit_interval: Duration,
    /// Optional minimum retained freelist bytes ceiling in `Grouped` mode (`max(min, file_size / 4)`).
    pub freelist_backpressure_min_bytes: Option<u64>,
    /// Test-only journal segment retention cap forwarded to `hardwood::Options::feed_cap_segments`
    /// (`api-decisions.md` §5, §14). Never exposed on the production admin surface.
    pub unsafe_test_feed_cap_segments: Option<u64>,
    /// Optional explicit owner-thread ID for zero-hop direct reads (used by `Database.openAsync`
    /// when opening on a libuv worker thread while reads run on the JS event-loop thread).
    #[doc(hidden)]
    pub owner_thread: Option<std::thread::ThreadId>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            durability: DurabilityMode::Strict,
            build_policy: BuildPolicy::DeferredWatermark,
            map_size: None,
            max_dbs: None,
            max_readers: None,
            plan_cache_capacity: elmdb_query::DEFAULT_PLAN_CACHE_CAP,
            watch_turn_slice_ms: elmdb_invalidation::DEFAULT_TURN_SLICE_MS,
            group_commit_interval: DEFAULT_GROUP_COMMIT_INTERVAL,
            freelist_backpressure_min_bytes: None,
            unsafe_test_feed_cap_segments: None,
            owner_thread: None,
        }
    }
}

struct GroupedSyncWorker {
    mu: Arc<Mutex<bool>>,
    cv: Arc<Condvar>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl GroupedSyncWorker {
    fn start(lifecycle: Weak<DbLifecycle<EngineHandle>>, interval: Duration) -> Option<Self> {
        let mu = Arc::new(Mutex::new(false));
        let cv = Arc::new(Condvar::new());
        let t_mu = Arc::clone(&mu);
        let t_cv = Arc::clone(&cv);
        let builder = std::thread::Builder::new().name("elmdb-group-sync".into());
        let handle = builder
            .spawn(move || {
                loop {
                    {
                        let guard = t_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *guard {
                            break;
                        }
                        let (guard, _) =
                            t_cv.wait_timeout(guard, interval).unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *guard {
                            break;
                        }
                    }
                    let Some(lc) = lifecycle.upgrade() else {
                        break;
                    };
                    let Ok(eng) = lc.enter_op() else {
                        break;
                    };
                    match eng.gate().has_unsynced_commits() {
                        Ok(true) => {
                            if eng.sync().is_err() {
                                // Gate is now poisoned; stop periodic syncs cleanly.
                                break;
                            }
                        }
                        Ok(false) => {}
                        Err(_) => break,
                    }
                }
            })
            .ok()?;
        Some(Self { mu, cv, handle: Mutex::new(Some(handle)) })
    }

    fn signal_stop(&self) {
        let mut stopped = self.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *stopped = true;
        self.cv.notify_all();
    }

    fn join(&self) {
        if let Some(handle) = self.handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            let _ = handle.join();
        }
    }

    fn shutdown(&self, join: bool) {
        self.signal_stop();
        if join {
            self.join();
        }
    }
}

impl Drop for GroupedSyncWorker {
    fn drop(&mut self) {
        self.shutdown(true);
    }
}

/// Controls what target directories `backup_into` is permitted to overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupInto {
    /// Only into a non-existent or empty directory.
    New,
    /// Into a non-existent, empty, or previously created elmdb backup directory (`.elmdb-backup`).
    Backups,
}

/// Primary entity or relation record yielded sequentially by [`Database::visit_primary`].
#[derive(Debug, Clone)]
pub enum PrimaryRecord {
    Entity(StoredRow),
    Relation(StoredEdge),
}

/// Unified embedded elmdb v2 database handle (thread-safe, MVCC lock-free reads, serialized writes).
///
/// Holding `engine` inside `DbLifecycle<EngineHandle>` with a `SeqCst` handshake + `Condvar` drain
/// guarantees `close()` / `close_at_exit()` drops `LmdbStore` (`mdb_env_close`) deterministically
/// once active operations drain, releasing macOS LMDB named POSIX semaphores.
pub struct Database {
    id: u64,
    grouped_sync: Option<GroupedSyncWorker>,
    lifecycle: Arc<DbLifecycle<EngineHandle>>,
    store: HardwoodKvStore,
    registry: Arc<ProjectionRegistry<HardwoodKvStore, OsVfs>>,
    query_engine: QueryEngine,
    hub: LiveQueryHub,
    last_watch_now_ms: AtomicU64,
    host_hooks: Mutex<Vec<RegisteredHostHook>>,
    next_host_hook_id: AtomicU64,
    strict_group_queue: GroupCommitQueue<Vec<WireOp>, Result<BatchOutcome>>,
    dir: PathBuf,
    canonical_dir: PathBuf,
    read_only: bool,
    durability: DurabilityMode,
    open_report: OpenReport,
}

impl Drop for Database {
    fn drop(&mut self) {
        if !self.lifecycle.closed.load(Ordering::SeqCst) {
            let _ = self.close_at_exit(Duration::from_secs(1));
        }
    }
}

type OpGuard<'a> = LifecycleGuard<'a, EngineHandle>;

struct DirCleanupGuard(Option<PathBuf>);
impl DirCleanupGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

impl Database {
    /// Opens an existing database or creates a new one in `dir` backed by `HardwoodKvStore`.
    pub fn open(dir: impl AsRef<Path>, opts: OpenOptions) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let store = HardwoodKvStore::open_with_owner_thread(
            &dir,
            opts.read_only,
            opts.unsafe_test_feed_cap_segments,
            opts.owner_thread,
        )
        .map_err(ElmdbError::from)?;
        let hw_report = store.open_report();
        let was_fresh = store.was_fresh();
        let boot_id = elmdb_os::platform_boot_id();
        let registry = Arc::new(ProjectionRegistry::new(opts.build_policy).with_external(Arc::new(VectorProjection)));
        let (engine, _report) = Engine::open_with_options(
            store.clone(),
            OsVfs::with_boot_id(boot_id),
            SystemClock::default(),
            dir.clone(),
            opts.durability,
            Arc::clone(&registry) as _,
            opts.read_only,
        )?;
        if let Some(min_bytes) = opts.freelist_backpressure_min_bytes {
            engine.gate().set_freelist_backpressure_min_bytes(min_bytes);
        }
        if !opts.read_only {
            registry.mark_mismatched_order_indexes_rebuilding(&engine)?;
        }
        let observed_seq =
            seq_to_js_safe(store.committed().map_err(StorageError::from)?).map_err(StorageError::from)?;
        let open_report = match hw_report.restored {
            Some(restored) => OpenReport {
                status: "rebootRolledBack".to_owned(),
                durable_txnid: restored.sequence,
                observed_txnid: observed_seq,
                valid_slots: 0,
                restored: Some(RestoredReport { sequence: restored.sequence }),
            },
            None => OpenReport {
                status: if was_fresh { "fresh".to_owned() } else { "clean".to_owned() },
                durable_txnid: Some(observed_seq),
                observed_txnid: observed_seq,
                valid_slots: 0,
                restored: None,
            },
        };
        let hub = LiveQueryHub::from_engine(&engine, opts.watch_turn_slice_ms)?;
        let lifecycle = Arc::new(DbLifecycle::new(engine));
        let grouped_sync =
            if !opts.read_only && opts.durability == DurabilityMode::Grouped && !opts.group_commit_interval.is_zero() {
                GroupedSyncWorker::start(Arc::downgrade(&lifecycle), opts.group_commit_interval)
            } else {
                None
            };

        let canonical_dir = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        Ok(Self {
            id: NEXT_DB_ID.fetch_add(1, Ordering::Relaxed),
            store,
            lifecycle,
            grouped_sync,
            registry,
            query_engine: QueryEngine::new(opts.plan_cache_capacity),
            hub,
            last_watch_now_ms: AtomicU64::new(0),
            host_hooks: Mutex::new(Vec::new()),
            next_host_hook_id: AtomicU64::new(1),
            strict_group_queue: GroupCommitQueue::new(),
            dir,
            canonical_dir,
            read_only: opts.read_only,
            durability: opts.durability,
            open_report,
        })
    }

    #[inline]
    fn observe_watch_clock(&self, now_ms: u64) {
        let clamped = clamp_watch_now_ms(now_ms);
        let mut prev = self.last_watch_now_ms.load(Ordering::Relaxed);
        loop {
            let next =
                if prev.saturating_sub(clamped) <= MAX_BACKWARD_CLOCK_STEP_MS { prev.max(clamped) } else { clamped };
            if next == prev {
                break;
            }
            match self.last_watch_now_ms.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
    }

    #[inline]
    fn watch_clock_ms(&self) -> u64 {
        self.last_watch_now_ms.load(Ordering::Relaxed)
    }

    #[inline]
    fn enter_op(&self) -> Result<OpGuard<'_>> {
        self.lifecycle.enter_op()
    }

    #[inline]
    fn require_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(ElmdbError::new(ErrorCode::ReadOnly, "database was opened read-only"));
        }
        Ok(())
    }

    #[inline]
    fn has_active_txn(&self) -> bool {
        try_with_active_txns(|m| m.try_borrow().map_or(true, |map| map.contains_key(&self.id))).unwrap_or(false)
    }

    #[inline]
    fn has_other_active_txn(&self) -> bool {
        try_with_active_txns(|m| m.try_borrow().map_or(true, |map| map.keys().any(|&other_id| other_id != self.id)))
            .unwrap_or(false)
    }

    #[inline]
    fn forbid_cross_db_write(&self, op_name: &str) -> Result<()> {
        if self.has_other_active_txn() {
            return Err(ElmdbError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "'{op_name}' cannot write to a different Database while an active transact() or beforeCommit hook is open on this thread"
                ),
            ));
        }
        Ok(())
    }

    /// Enforces `docs/v3/api-decisions.md` §2 item 4: reads through a second `Database` handle
    /// opened on the *same* path in the same process are refused while an active `transact()` is
    /// open on this thread (while reads on *different* databases remain permitted).
    #[inline]
    fn forbid_same_path_other_handle_read(&self, op_name: &str) -> Result<()> {
        let same_path_active = try_with_active_txns(|m| {
            m.try_borrow().is_ok_and(|map| {
                map.iter().any(|(&other_id, slot)| other_id != self.id && slot.canonical_dir == self.canonical_dir)
            })
        })
        .unwrap_or(false);
        if same_path_active {
            return Err(ElmdbError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "'{op_name}' cannot read through a second Database handle on the same path while an active transact() is open on this thread"
                ),
            ));
        }
        Ok(())
    }

    #[inline]
    pub fn has_active_read_scope(&self) -> bool {
        try_with_active_read_scopes(|m| m.try_borrow().is_ok_and(|map| map.get(&self.id).copied().unwrap_or(0) > 0))
            .unwrap_or(false)
    }

    #[inline]
    fn forbid_inside_read_scope(&self, op_name: &str) -> Result<()> {
        if self.has_active_read_scope() {
            return Err(ElmdbError::new(
                ErrorCode::ReadOnly,
                format!("'{op_name}' cannot be called inside a read-only read() scope"),
            ));
        }
        Ok(())
    }

    #[inline]
    fn forbid_inside_txn(&self, op_name: &str) -> Result<()> {
        self.forbid_inside_read_scope(op_name)?;
        if self.has_active_txn() {
            return Err(ElmdbError::new(
                ErrorCode::InvalidArgument,
                format!("'{op_name}' cannot be called inside an active transact() or beforeCommit hook"),
            ));
        }
        self.forbid_cross_db_write(op_name)
    }

    fn with_active_ctx<R>(
        &self,
        f: impl FnOnce(&TxnCtx<'static, HardwoodKvStore, OsVfs, SystemClock>) -> Result<R>,
    ) -> Result<R> {
        ACTIVE_TXNS.with(|m| {
            let map = m.try_borrow().map_err(|_| {
                ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    "cannot call Database methods re-entrantly inside a Rust beforeCommit hook; use the TxnCtx argument instead",
                )
            })?;
            let slot = map
                .get(&self.id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "expected active transaction on calling thread"))?;
            let ctx = slot.ctx.as_ref().ok_or_else(|| {
                ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    "cannot call Database methods re-entrantly while a Rust beforeCommit hook owns &mut TxnCtx; use the TxnCtx argument instead",
                )
            })?;
            f(ctx)
        })
    }

    fn with_active_ctx_mut<R>(
        &self,
        f: impl FnOnce(&mut TxnCtx<'static, HardwoodKvStore, OsVfs, SystemClock>) -> Result<R>,
    ) -> Result<R> {
        ACTIVE_TXNS.with(|m| {
            let mut map = m.try_borrow_mut().map_err(|_| {
                ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    "cannot call Database methods re-entrantly inside a Rust beforeCommit hook; use the TxnCtx argument instead",
                )
            })?;
            let slot = map
                .get_mut(&self.id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "expected active transaction on calling thread"))?;
            let res = {
                let ctx = slot.ctx.as_mut().ok_or_else(|| {
                    ElmdbError::new(
                        ErrorCode::InvalidArgument,
                        "cannot call Database methods re-entrantly while a Rust beforeCommit hook owns &mut TxnCtx; use the TxnCtx argument instead",
                    )
                })?;
                let out = f(ctx);
                if slot.commit_seq.is_none() {
                    slot.commit_seq = ctx.pending_commit_seq();
                }
                out
            };
            slot.record_result(res)
        })
    }

    /// Returns `true` if the current thread is inside an active `transact()` or `beforeCommit` unit on this handle.
    pub fn in_unit(&self) -> bool {
        self.has_active_txn()
    }

    /// Returns the newest committed `hardwood::Seq` (JS-safe `u64`) in O(1).
    pub fn last_commit(&self) -> Result<u64> {
        let _eng = self.enter_op()?;
        if self.has_active_txn() {
            return ACTIVE_TXNS.with(|m| {
                let map = m.borrow();
                let slot = map
                    .get(&self.id)
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "expected active transaction"))?;
                Ok(slot.read_seq)
            });
        }
        self.forbid_same_path_other_handle_read("lastCommit")?;
        let seq = self.store.committed().map_err(|e| ElmdbError::from(StorageError::from(e)))?;
        seq_to_js_safe(seq).map_err(|e| ElmdbError::from(StorageError::from(e)))
    }

    /// Returns the pending monotonic commit sequence number if currently inside `transact()` or `beforeCommit`,
    /// or `None` outside an active write transaction.
    pub fn pending_commit_seq(&self) -> Option<u64> {
        try_with_active_txns(|m| m.try_borrow().ok().and_then(|map| map.get(&self.id).and_then(|slot| slot.commit_seq)))
            .flatten()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Queries durability state of `seq` (`Durability::{Durable, NotYet, Lost}`) strictly read-only
    /// without syncing or recovering a poisoned session (`apack-state#187` §4).
    pub fn durable(&self, seq: u64) -> Result<Durability> {
        let _eng = self.enter_op()?;
        self.forbid_inside_txn("durable")?;
        let s = js_safe_to_seq(seq).map_err(|e| ElmdbError::from(StorageError::from(e)))?;
        self.store.durable(s).map_err(|e| ElmdbError::from(StorageError::from(e)))
    }

    /// Enqueues an off-thread durability wait on this database's lazy coalescing durability worker
    /// (`apack-state#187` §4). Never blocks the calling thread on a sync.
    pub fn wait_durable_async(&self, seq: u64, on_settled: DurabilityCallback) {
        if self.lifecycle.closed.load(Ordering::SeqCst) {
            on_settled(Err(HardwoodError::Closed));
            return;
        }
        let s = match js_safe_to_seq(seq) {
            Ok(s) => s,
            Err(err) => {
                on_settled(Err(err));
                return;
            }
        };
        self.store.wait_durable_async(s, on_settled);
    }

    /// Total number of sync rounds (`wait_durable` calls) issued by this database's lazy durability
    /// worker so far (lock-free, zero actor hops).
    #[must_use]
    pub fn durability_worker_sync_count(&self) -> u64 {
        self.store.durability_worker_sync_count()
    }

    /// Rebuilds the live `Engine` handle against the existing `HardwoodKvStore` under an exclusive
    /// lifecycle barrier (`with_exclusive_replace`), preserving Rust `beforeCommit` hooks, reusing
    /// `self.registry`, validating collator versions, and refreshing caches + watches.
    fn rebuild_engine_after_replacement(
        &self,
        old_engine: &Arc<EngineHandle>,
    ) -> Result<(EngineHandle, u64, u64, u64)> {
        let boot_id = elmdb_os::platform_boot_id();
        let (new_engine, _) = Engine::open_with_options(
            self.store.clone(),
            OsVfs::with_boot_id(boot_id),
            SystemClock::default(),
            self.dir.clone(),
            self.durability,
            Arc::clone(&self.registry) as _,
            self.read_only,
        )?;
        if !self.read_only {
            self.registry.mark_mismatched_order_indexes_rebuilding(&new_engine)?;
        }
        let (commit_seq, maint_seq, schema_epoch) = retry_on_snapshot_expired(|| {
            new_engine.with_read_pinned(|ro, ro_schema| {
                let seq = read_commit_seq(ro, &new_engine.dbs())?;
                let maint = read_maint_seq(ro, &new_engine.dbs())?;
                Ok((seq, maint, ro_schema.epoch))
            })
        })?;
        // Transfer hooks LAST so any fallible step above cannot strip `old_engine`'s hooks on error.
        new_engine.take_hooks_from(old_engine);
        Ok((new_engine, commit_seq, maint_seq, schema_epoch))
    }

    /// Atomically replaces this open database's contents with the hardwood database at `source_dir`
    /// in one fenced commit (`api-decisions.md` §16), refreshing caches and active watches.
    pub fn replace_with(&self, source_dir: impl AsRef<Path>) -> Result<()> {
        self.require_writable()?;
        self.forbid_inside_txn("replaceWith")?;
        let source = source_dir.as_ref();
        self.lifecycle.with_exclusive_replace(|old_eng| {
            let _rc = self
                .store
                .replace_with_dir_validated(source, |snap| {
                    let magic = snap.get(TREE_META, b"format_magic")?.ok_or_else(|| {
                        HardwoodError::Corrupted("source database meta is missing elmdb format_magic".to_owned())
                    })?;
                    if magic.as_slice() != DB_FORMAT_MAGIC {
                        return Err(HardwoodError::Corrupted(format!(
                            "unrecognized source elmdb format_magic ({} bytes)",
                            magic.len()
                        )));
                    }
                    let ver_bytes = snap.get(TREE_META, b"format_version")?.ok_or_else(|| {
                        HardwoodError::Corrupted("source database meta is missing elmdb format_version".to_owned())
                    })?;
                    let ver_arr: [u8; 4] = ver_bytes.as_slice().try_into().map_err(|_| {
                        HardwoodError::Corrupted("corrupt source elmdb format_version length".to_owned())
                    })?;
                    let ver = u32::from_le_bytes(ver_arr);
                    if ver != DB_FORMAT_VERSION {
                        return Err(HardwoodError::Corrupted(format!(
                            "unsupported elmdb database format_version {ver} (expected {DB_FORMAT_VERSION})"
                        )));
                    }
                    Ok(())
                })
                .map_err(|e| ElmdbError::from(StorageError::from(e)))?;
            self.query_engine.clear_cache();
            let (new_eng, committed, maint_seq, schema_epoch) = self.rebuild_engine_after_replacement(old_eng)?;
            self.hub.reset_clocks_for_replacement(committed, maint_seq, schema_epoch, self.watch_clock_ms());
            Ok((Some(new_eng), ()))
        })?;
        Ok(())
    }

    /// Empties all entities, relations, counters, indexes, feed, and cursors in place while
    /// preserving the declared schema and refreshing active watches (`api-decisions.md` §16).
    pub fn clear(&self) -> Result<()> {
        self.require_writable()?;
        self.forbid_inside_txn("clear")?;
        // Omit `idx_state_*` keys so all declared indexes reset cleanly to empty `BuildState::Ready`
        // rather than retaining stale `Building`/`Rebuilding` progress over an empty database.
        const PRESERVE_META_KEYS: &[&[u8]] =
            &[b"format_magic", b"format_version", b"schema", b"subdb_pool", b"schema_epoch"];
        self.lifecycle.with_exclusive_replace(|old_eng| {
            let _rc = self
                .store
                .clear_with_meta(&[], PRESERVE_META_KEYS)
                .map_err(|e| ElmdbError::from(StorageError::from(e)))?;
            self.query_engine.clear_cache();
            let (new_eng, committed, maint_seq, schema_epoch) = self.rebuild_engine_after_replacement(old_eng)?;
            self.hub.reset_clocks_for_replacement(committed, maint_seq, schema_epoch, self.watch_clock_ms());
            Ok((Some(new_eng), ()))
        })?;
        Ok(())
    }

    /// Empties this open database in place while keeping its declared schema and incrementing
    /// `replacement_epoch` so other handles are fenced with `DATA_REPLACED` (`api-decisions.md` §16).
    pub fn reset(&self) -> Result<()> {
        self.clear()
    }

    /// Returns `Ok(Some(epoch))` if another handle/process replaced, cleared, or reset this
    /// database since this handle opened or last adopted; `Ok(None)` otherwise (`api-decisions.md` §16).
    pub fn replaced_elsewhere(&self) -> Result<Option<u64>> {
        let _eng = self.enter_op()?;
        self.forbid_inside_txn("replacedElsewhere")?;
        retry_on_snapshot_expired(|| {
            self.store.replaced_elsewhere().map_err(|e| ElmdbError::from(StorageError::from(e)))
        })
    }

    /// Adopts replacement `epoch` if it still matches head `meta["replacement_epoch"]`, clearing
    /// this handle's `DATA_REPLACED` write fence and refreshing schema/caches/watches.
    pub fn adopt_replacement(&self, epoch: u64) -> Result<bool> {
        self.forbid_inside_txn("adoptReplacement")?;
        self.lifecycle.with_exclusive_replace(|old_eng| {
            let adopted = retry_on_snapshot_expired(|| {
                self.store.adopt_replacement(epoch).map_err(|e| ElmdbError::from(StorageError::from(e)))
            })?;
            if adopted {
                self.query_engine.clear_cache();
                let (new_eng, committed, maint_seq, schema_epoch) = self.rebuild_engine_after_replacement(old_eng)?;
                self.hub.reset_clocks_for_replacement(committed, maint_seq, schema_epoch, self.watch_clock_ms());
                Ok((Some(new_eng), true))
            } else {
                Ok((None, false))
            }
        })
    }

    /// Reads bounded entity deltas from `TREE_FEED` (`api-decisions.md` §14).
    ///
    /// Inside an active unit, strictly bounds the scan at `<= BE(read_seq)` and never calls
    /// `Db::changes()`.
    pub fn changed_since(&self, types: &[&str], position: &ChangedPosition, limit: usize) -> Result<ChangedEntities> {
        let _eng = self.enter_op()?;
        if self.has_active_txn() {
            let read_seq = ACTIVE_TXNS.with(|m| {
                m.borrow()
                    .get(&self.id)
                    .map(|s| s.read_seq)
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "expected active transaction"))
            })?;
            return self.with_active_ctx(|ctx| {
                let hw_tx = ctx
                    .txn()
                    .as_owned_txn()
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "missing owned hardwood write txn"))?;
                hw_tx
                    .changed_since_in_tx(types, position, u64_to_seq(read_seq), limit)
                    .map_err(|e| ElmdbError::from(StorageError::from(e)))
            });
        }
        self.forbid_same_path_other_handle_read("changedSince")?;
        retry_on_snapshot_expired(|| {
            self.store.changed_since(types, position, limit).map_err(|e| ElmdbError::from(StorageError::from(e)))
        })
    }

    /// Reads projection cursor `name` (RYOW inside an active unit, snapshot read outside).
    pub fn read_cursor(&self, name: &str) -> Result<Option<StoredCursorValue>> {
        let _eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| {
                let hw_tx = ctx
                    .txn()
                    .as_owned_txn()
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "missing owned hardwood write txn"))?;
                hw_tx.read_cursor_in_tx(name).map_err(|e| ElmdbError::from(StorageError::from(e)))
            });
        }
        self.forbid_same_path_other_handle_read("cursor")?;
        retry_on_snapshot_expired(|| self.store.read_cursor(name).map_err(|e| ElmdbError::from(StorageError::from(e))))
    }

    /// Advances (or creates) projection cursor `name` inside an active unit with `(native_pin, rev)` CAS.
    pub fn advance_cursor(
        &self,
        name: &str,
        expected: Option<&StoredCursorValue>,
        spec: &CursorAdvanceSpec,
    ) -> Result<StoredCursorValue> {
        let _eng = self.enter_op()?;
        self.forbid_inside_read_scope("advanceCursor")?;
        self.require_writable()?;
        if !self.has_active_txn() {
            return Err(ElmdbError::new(
                ErrorCode::InvalidArgument,
                "advanceCursor() must be called inside an active transact() unit",
            ));
        }
        let stored = self.with_active_ctx_mut(|ctx| {
            ctx.ensure_write_ready()?;
            let hw_tx = ctx
                .txn_mut_clean()
                .as_owned_txn_mut()
                .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "missing owned hardwood write txn"))?;
            let stored = hw_tx
                .advance_cursor_in_tx(name, expected, spec)
                .map_err(|e| ElmdbError::from(StorageError::from(e)))?;
            ctx.mark_dirty();
            Ok(stored)
        })?;
        ACTIVE_TXNS.with(|m| {
            if let Some(slot) = m.borrow_mut().get_mut(&self.id) {
                slot.cursors_touched = true;
            }
        });
        Ok(stored)
    }

    /// Resets (removes) projection cursor `name` (participating in savepoints inside an active unit,
    /// or committing standalone outside a unit).
    pub fn reset_cursor(&self, name: &str) -> Result<bool> {
        let _eng = self.enter_op()?;
        self.forbid_inside_read_scope("resetCursor")?;
        self.require_writable()?;
        if self.has_active_txn() {
            let existed = self.with_active_ctx_mut(|ctx| {
                ctx.ensure_write_ready()?;
                let hw_tx = ctx
                    .txn_mut_clean()
                    .as_owned_txn_mut()
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "missing owned hardwood write txn"))?;
                let existed = hw_tx.reset_cursor_in_tx(name).map_err(|e| ElmdbError::from(StorageError::from(e)))?;
                if existed {
                    ctx.mark_dirty();
                }
                Ok(existed)
            })?;
            if existed {
                ACTIVE_TXNS.with(|m| {
                    if let Some(slot) = m.borrow_mut().get_mut(&self.id) {
                        slot.cursors_touched = true;
                    }
                });
            }
            return Ok(existed);
        }
        self.store.reset_cursor_standalone(name).map_err(|e| ElmdbError::from(StorageError::from(e)))
    }

    /// Subscribes a listener invoked when another process commits to this database (even with zero
    /// live watches registered; `api-decisions.md` §15).
    pub fn on_found_elsewhere(&self, listener: ExternalChangeListener) -> Result<u64> {
        let _eng = self.enter_op()?;
        self.forbid_inside_txn("onFoundElsewhere")?;
        self.store.on_found_elsewhere(listener).map_err(|e| ElmdbError::from(StorageError::from(e)))
    }

    /// Unsubscribes a listener previously registered via [`Self::on_found_elsewhere`].
    pub fn off_found_elsewhere(&self, id: u64) -> bool {
        self.store.off_found_elsewhere(id)
    }

    /// Polls for commits authored by other processes since the previous check, refreshing active
    /// watches when external changes are observed (`api-decisions.md` §15).
    pub fn changed_elsewhere(&self) -> Result<bool> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("changedElsewhere")?;
        let found = retry_on_snapshot_expired(|| {
            self.store.changed_elsewhere().map_err(|e| ElmdbError::from(StorageError::from(e)))
        })?;
        if found {
            retry_on_snapshot_expired(|| self.hub.catch_up_cross_process(&eng, self.watch_clock_ms()))?;
        }
        Ok(found)
    }

    pub fn open_report(&self) -> &OpenReport {
        &self.open_report
    }

    pub fn registry(&self) -> &Arc<ProjectionRegistry<HardwoodKvStore, OsVfs>> {
        &self.registry
    }

    pub fn hub(&self) -> &LiveQueryHub {
        &self.hub
    }

    fn fresh_schema(&self, eng: &EngineHandle) -> Result<Arc<CompiledSchema>> {
        retry_on_snapshot_expired(|| eng.with_read_pinned(|_ro, schema| Ok(Arc::clone(schema))))
    }

    pub fn schema(&self) -> Result<Arc<CompiledSchema>> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| Ok(Arc::clone(ctx.schema())));
        }
        self.forbid_same_path_other_handle_read("schema")?;
        self.fresh_schema(&eng)
    }

    /// Sets or evolves the database schema (O(1) type/field renames, `Archived` types, deferred index builds).
    pub fn set_schema(&self, schema: &Schema) -> Result<SchemaChange> {
        let raw = RawSchema::from(schema);
        self.set_raw_schema(&raw)
    }

    /// Monotonically declares additional types, fields, indexes, or relations without archiving omitted definitions.
    pub fn declare_schema(&self, partial: &Schema) -> Result<SchemaChange> {
        let raw = RawSchema::from(partial);
        self.declare_raw_schema(&raw)
    }

    pub fn set_raw_schema(&self, raw: &RawSchema) -> Result<SchemaChange> {
        self.apply_schema_change("setSchema", |eng| eng.set_schema(raw))
    }

    pub fn declare_raw_schema(&self, partial: &RawSchema) -> Result<SchemaChange> {
        self.apply_schema_change("declareSchema", |eng| eng.declare_schema(partial))
    }

    fn apply_schema_change(
        &self,
        op_name: &str,
        f: impl FnOnce(&EngineHandle) -> Result<(Arc<CompiledSchema>, elmdb_engine::SchemaDiff)>,
    ) -> Result<SchemaChange> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn(op_name)?;
        let prev_epoch = eng.schema().epoch;
        let (compiled, diff) = f(&eng)?;
        if compiled.epoch != prev_epoch {
            let (seq, maint_seq, epoch) = retry_on_snapshot_expired(|| {
                eng.with_read_pinned(|ro, ro_schema| {
                    let seq = read_commit_seq(ro, &eng.dbs())?;
                    let maint_seq = read_maint_seq(ro, &eng.dbs())?;
                    Ok((seq, maint_seq, ro_schema.epoch))
                })
            })?;
            self.hub.notify_schema_change_with_maint(seq, epoch, maint_seq, self.watch_clock_ms());
            self.query_engine.clear_cache();
        }
        Ok(SchemaChange::from_diff(&compiled, &diff))
    }

    pub fn rename_type(&self, old_type: &str, new_type: &str, rewrite_ids: bool) -> Result<u64> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("renameType")?;
        let compiled = eng.rename_type(old_type, new_type, rewrite_ids)?;
        let (seq, maint_seq, epoch) = retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, ro_schema| {
                let seq = read_commit_seq(ro, &eng.dbs())?;
                let maint_seq = read_maint_seq(ro, &eng.dbs())?;
                Ok((seq, maint_seq, ro_schema.epoch))
            })
        })?;
        self.hub.notify_schema_change_with_maint(seq, epoch, maint_seq, self.watch_clock_ms());
        self.query_engine.clear_cache();
        Ok(compiled.epoch)
    }

    pub fn rename_field(&self, type_name: &str, old_field: &str, new_field: &str) -> Result<u64> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("renameField")?;
        let compiled = eng.rename_field(type_name, old_field, new_field)?;
        let (seq, maint_seq, epoch) = retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, ro_schema| {
                let seq = read_commit_seq(ro, &eng.dbs())?;
                let maint_seq = read_maint_seq(ro, &eng.dbs())?;
                Ok((seq, maint_seq, ro_schema.epoch))
            })
        })?;
        self.hub.notify_schema_change_with_maint(seq, epoch, maint_seq, self.watch_clock_ms());
        self.query_engine.clear_cache();
        Ok(compiled.epoch)
    }

    pub fn rename_relation(&self, old_rel: &str, new_rel: &str) -> Result<u64> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("renameRelation")?;
        let compiled = eng.rename_relation(old_rel, new_rel)?;
        let (seq, maint_seq, epoch) = retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, ro_schema| {
                let seq = read_commit_seq(ro, &eng.dbs())?;
                let maint_seq = read_maint_seq(ro, &eng.dbs())?;
                Ok((seq, maint_seq, ro_schema.epoch))
            })
        })?;
        self.hub.notify_schema_change_with_maint(seq, epoch, maint_seq, self.watch_clock_ms());
        self.query_engine.clear_cache();
        Ok(compiled.epoch)
    }

    fn active_map_full_count(&self) -> u64 {
        try_with_active_txns(|m| {
            m.try_borrow().ok().and_then(|map| map.get(&self.id).map(|s| s.map_full_count)).unwrap_or(0)
        })
        .unwrap_or(0)
    }

    /// Runs a strictly-synchronous read-only callback against ONE pinned MVCC snapshot on the
    /// owner thread with zero actor-thread hops (or joins an active `transact_scoped` for RYOW).
    ///
    /// Works on both writable and `read_only: true` databases. Every read performed via the
    /// supplied [`ReadView`] shares the same snapshot without re-opening `hardwood::Snap`.
    /// Mutating, maintenance, and `close()` operations invoked while a `read_scoped` is active on
    /// this handle fail immediately with `ErrorCode::ReadOnly`.
    pub fn read_scoped<R>(&self, f: impl FnOnce(&ReadView<'_, '_>) -> Result<R>) -> Result<R> {
        let eng = self.enter_op()?;
        let _read_scope = ReadScopeGuard::enter(self.id);
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| {
                let view = ReadView { db: self, eng: &eng, txn: ReadViewTxn::Active(ctx.txn()), schema: ctx.schema() };
                f(&view)
            });
        }
        self.forbid_same_path_other_handle_read("read")?;
        eng.with_read_pinned(|ro, schema| {
            let view = ReadView { db: self, eng: &eng, txn: ReadViewTxn::Direct(ro), schema };
            f(&view)
        })
    }

    /// Evaluates durability of a read snapshot sequence `read_seq` matching `transact_scoped_receipt`
    /// zero-write semantics (`read_seq == 0` -> `true`, `DurabilityMode::Unsafe` -> `false`,
    /// otherwise propagates `store.durable(...)`).
    pub fn is_read_seq_durable(&self, read_seq: u64) -> Result<bool> {
        if self.has_active_txn() {
            return Ok(false);
        }
        if read_seq == 0 {
            return Ok(true);
        }
        if self.durability == DurabilityMode::Unsafe {
            return Ok(false);
        }
        Ok(self.store.durable(u64_to_seq(read_seq)).map_err(|e| ElmdbError::from(StorageError::from(e)))?
            == Durability::Durable)
    }

    /// Runs a strictly-synchronous read-only callback inside [`Self::read_scoped`] and returns a
    /// [`ScopedTransactReceipt`] matching [`Self::transact_scoped_receipt`] zero-write semantics
    /// (`seq: None`, exact `read_seq`, and `durable` honoring `DurabilityMode::Unsafe` and
    /// propagating durability query errors).
    pub fn read_scoped_receipt<R>(
        &self,
        f: impl FnOnce(&ReadView<'_, '_>) -> Result<R>,
    ) -> Result<ScopedTransactReceipt<R>> {
        let (value, read_seq) = self.read_scoped(|view| {
            let value = f(view)?;
            Ok((value, view.read_seq()))
        })?;
        let durable = self.is_read_seq_durable(read_seq)?;
        Ok(ScopedTransactReceipt { value, seq: None, read_seq, durable })
    }

    /// Runs a strictly-synchronous callback inside an atomic LMDB write transaction with native nested savepoints.
    ///
    /// - Outer `transact_scoped`: opens an LMDB `RwTxn`, runs `f()`, runs `beforeCommit` hooks ONCE on commit
    ///   (unless `opts.run_before_commit == false`), commits atomically, and notifies `LiveQueryHub` once.
    /// - Nested `transact_scoped` (called re-entrantly on the same thread & database): opens a native LMDB
    ///   savepoint; returning `Err` rolls back ONLY the inner savepoint while outer writes stay visible via RYOW.
    ///   `beforeCommit` never fires on inner savepoint release.
    pub fn transact_scoped<R>(&self, opts: TransactOptions, f: impl FnOnce() -> Result<R>) -> Result<R> {
        Ok(self.transact_scoped_receipt(opts, f)?.value)
    }

    /// Executes `f` inside an atomic transaction (or nested savepoint) and returns a deterministic
    /// post-commit receipt `{ value, seq, read_seq, durable }`.
    pub fn transact_scoped_receipt<R>(
        &self,
        opts: TransactOptions,
        f: impl FnOnce() -> Result<R>,
    ) -> Result<ScopedTransactReceipt<R>> {
        let eng = self.enter_op()?;
        self.forbid_inside_read_scope("transact")?;
        self.require_writable()?;
        self.forbid_cross_db_write("transact")?;
        if self.has_active_txn() {
            if opts.wait_durable {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    "waitDurable: true cannot be used inside a nested transaction",
                ));
            }
            if opts.holds.is_some() {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    "holds cannot be used inside a nested transaction",
                ));
            }
            let (result, _) = self.transact_scoped_with_receipt(&eng, opts, f);
            let (value, read_seq, _) = result?;
            return Ok(ScopedTransactReceipt { value, seq: None, read_seq, durable: false });
        }
        let mode = eng.gate().mode();
        let op = crate::diagnostics::Op::transact(mode);
        let res = op.in_scope(|| {
            let (result, map_full) = self.transact_scoped_with_receipt(&eng, opts, f);
            if let Some(info) = map_full {
                // `OuterGuard` has dropped and released L2 + L3; grow idempotently and PROPAGATE any
                // grow failure (e.g. DurabilityFailed/Poisoned/Corrupted) so callers never receive a
                // misleadingly retryable STORAGE_FULL when growth cannot succeed.
                eng.gate().grow_map(Some(info.map_size_before.saturating_mul(2)))?;
                op.record_growth();
            }
            let (value, read_seq, meta) = result?;
            match meta {
                None => {
                    let durable = if read_seq == 0 {
                        true
                    } else if mode == DurabilityMode::Unsafe {
                        false
                    } else {
                        self.store.durable(u64_to_seq(read_seq)).map_err(|e| ElmdbError::from(StorageError::from(e)))?
                            == Durability::Durable
                    };
                    Ok(ScopedTransactReceipt { value, seq: None, read_seq, durable })
                }
                Some((seq, _commit_receipt, durable)) => {
                    Ok(ScopedTransactReceipt { value, seq: Some(seq), read_seq, durable })
                }
            }
        });
        op.ended(res)
    }

    #[allow(clippy::type_complexity)]
    fn transact_scoped_with_receipt<R>(
        &self,
        eng: &OpGuard<'_>,
        opts: TransactOptions,
        f: impl FnOnce() -> Result<R>,
    ) -> (Result<(R, u64, Option<ScopedCommitMeta>)>, Option<MapFullGrowInfo>) {
        if self.has_active_txn() {
            let (sp_depth, outer_read_seq) = match ACTIVE_TXNS.with(|m| -> Result<(u32, u64)> {
                let mut map = m.try_borrow_mut().map_err(|_| {
                    ElmdbError::new(
                        ErrorCode::InvalidArgument,
                        "cannot nest transact() inside a Rust beforeCommit hook; use the TxnCtx argument instead",
                    )
                })?;
                let slot = map
                    .get_mut(&self.id)
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "expected active transaction"))?;
                let outer_read_seq = slot.read_seq;
                let depth_res = {
                    let ctx = slot.ctx.as_mut().ok_or_else(|| {
                        ElmdbError::new(
                            ErrorCode::InvalidArgument,
                            "cannot nest transact() while a Rust beforeCommit hook owns &mut TxnCtx; use the TxnCtx argument instead",
                        )
                    })?;
                    ctx.push_savepoint()
                };
                let depth = slot.record_result(depth_res)?;
                let prev_touched = slot.cursors_touched;
                slot.cursors_touched_stack.push(prev_touched);
                slot.depth += 1;
                Ok((depth, outer_read_seq))
            }) {
                Ok(pair) => pair,
                Err(err) => return (Err(err), None),
            };

            struct NestedGuard {
                db_id: u64,
                sp_depth: u32,
                armed: bool,
            }
            impl Drop for NestedGuard {
                fn drop(&mut self) {
                    if self.armed {
                        let _ = try_with_active_txns(|m| {
                            if let Ok(mut map) = m.try_borrow_mut()
                                && let Some(slot) = map.get_mut(&self.db_id)
                            {
                                if let Some(ctx) = slot.ctx.as_mut() {
                                    ctx.abort_savepoint(self.sp_depth);
                                }
                                if let Some(prev) = slot.cursors_touched_stack.pop() {
                                    slot.cursors_touched = prev;
                                }
                                slot.depth = slot.depth.saturating_sub(1);
                            }
                        });
                    }
                }
            }

            let mut guard = NestedGuard { db_id: self.id, sp_depth, armed: true };
            let res = f();
            guard.armed = false;
            return match res {
                Ok(val) => {
                    let commit_res = ACTIVE_TXNS.with(|m| -> Result<()> {
                        let mut map = m.borrow_mut();
                        let Some(slot) = map.get_mut(&self.id) else {
                            return Err(ElmdbError::new(ErrorCode::Closed, "active transaction was aborted"));
                        };
                        let commit_res = match slot.ctx.as_mut() {
                            Some(ctx) => ctx.commit_savepoint(sp_depth),
                            None => {
                                Err(ElmdbError::new(ErrorCode::Internal, "active txn ctx missing on savepoint commit"))
                            }
                        };
                        let commit_res = slot.record_result(commit_res);
                        if let Some(prev) = slot.cursors_touched_stack.pop()
                            && commit_res.is_err()
                        {
                            slot.cursors_touched = prev;
                        }
                        slot.depth = slot.depth.saturating_sub(1);
                        commit_res
                    });
                    (commit_res.map(|()| (val, outer_read_seq, None)), None)
                }
                Err(err) => {
                    ACTIVE_TXNS.with(|m| {
                        let mut map = m.borrow_mut();
                        if let Some(slot) = map.get_mut(&self.id) {
                            if let Some(ctx) = slot.ctx.as_mut() {
                                ctx.abort_savepoint(sp_depth);
                            }
                            if let Some(prev) = slot.cursors_touched_stack.pop() {
                                slot.cursors_touched = prev;
                            }
                            slot.depth = slot.depth.saturating_sub(1);
                        }
                    });
                    (Err(err), None)
                }
            };
        }

        // Outermost transaction on this thread: capture `map_size` right after `begin_owned_txn()`
        // succeeds (capturing any proactive map growth) so if this attempt aborts with `MDB_MAP_FULL`,
        // concurrent threads target the exact overflowed `before * 2` idempotently after `OuterGuard`
        // drops and releases L2 + L3.
        let mut map_size_before = eng.gate().map_size();
        let mut saw_map_full = false;
        let mut hooks_invoked = false;
        let result = (|| -> Result<(R, u64, Option<ScopedCommitMeta>)> {
            let mut ctx = eng.arc().begin_owned_txn()?;
            if let Some(req_seq) = opts.holds {
                let target = js_safe_to_seq(req_seq).map_err(|e| ElmdbError::from(StorageError::from(e)))?;
                let held = ctx
                    .txn_mut_clean()
                    .as_owned_txn_mut()
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "expected owned hardwood txn for holds check"))?
                    .holds_in_tx(target)
                    .map_err(|e| ElmdbError::from(StorageError::from(e)))?;
                if !held {
                    return Err(ElmdbError::new(
                        ErrorCode::DurabilityLost,
                        format!("commit sequence {req_seq} is no longer held in database history"),
                    ));
                }
            }
            map_size_before = eng.gate().map_size();
            let commit_seq = ctx.pending_commit_seq();
            let read_seq = ctx.txn().reads_from_seq().unwrap_or_else(|| commit_seq.unwrap_or(0).saturating_sub(1));
            ACTIVE_TXNS.with(|m| -> Result<()> {
                let mut map = m.try_borrow_mut().map_err(|_| {
                    ElmdbError::new(
                        ErrorCode::InvalidArgument,
                        "re-entrant transaction start while active transaction map is borrowed",
                    )
                })?;
                map.insert(
                    self.id,
                    ActiveTxnSlot {
                        canonical_dir: self.canonical_dir.clone(),
                        ctx: Some(ctx),
                        commit_seq,
                        read_seq,
                        depth: 1,
                        map_full_count: 0,
                        hooks_invoked: false,
                        cursors_touched: false,
                        cursors_touched_stack: Vec::new(),
                    },
                );
                Ok(())
            })?;

            struct OuterGuard<'a> {
                db_id: u64,
                armed: bool,
                saw_map_full: &'a mut bool,
                hooks_invoked: &'a mut bool,
            }
            impl Drop for OuterGuard<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        let _ = try_with_active_txns(|m| {
                            if let Ok(mut map) = m.try_borrow_mut()
                                && let Some(slot) = map.remove(&self.db_id)
                            {
                                // Dropping `ActiveTxnSlot` aborts the root LMDB RwTxn and releases WriterLock.
                                *self.saw_map_full = slot.map_full_count != 0;
                                *self.hooks_invoked = slot.hooks_invoked;
                            }
                        });
                    }
                }
            }

            let mut guard = OuterGuard {
                db_id: self.id,
                armed: true,
                saw_map_full: &mut saw_map_full,
                hooks_invoked: &mut hooks_invoked,
            };
            let value = f()?;
            if opts.run_before_commit {
                self.run_combined_hook_cascade(eng)?;
            }
            guard.armed = false;
            drop(guard);
            let slot = ACTIVE_TXNS
                .with(|m| m.borrow_mut().remove(&self.id))
                .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "active txn slot missing on commit"))?;
            hooks_invoked = slot.hooks_invoked;
            let mut ctx =
                slot.ctx.ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "active txn ctx missing on commit"))?;
            let committed_schema = Arc::clone(ctx.schema());
            finalize_hardwood_feed_and_cursors(&mut ctx, slot.cursors_touched)?;
            let committed = ctx.finish_and_commit_with_sync(true, opts.wait_durable)?;
            let out_meta = match committed {
                Some(outcome) => {
                    if let Some(ref s) = outcome.summary {
                        self.hub.notify_commit(&committed_schema, s, self.watch_clock_ms());
                    }
                    Some((outcome.commit_seq, outcome.receipt, outcome.durable))
                }
                None => None,
            };
            Ok((value, read_seq, out_meta))
        })();
        let map_full = match &result {
            Err(err) if err.is_map_full() || saw_map_full => Some(MapFullGrowInfo { map_size_before, hooks_invoked }),
            _ => None,
        };
        (result, map_full)
    }

    fn run_combined_hook_cascade(&self, eng: &EngineHandle) -> Result<()> {
        for round in 0..=MAX_HOOK_ROUNDS {
            let round_snap = self.with_active_ctx_mut(|ctx| ctx.take_hook_round())?;
            let Some(snap) = round_snap else {
                return Ok(());
            };
            let matching_host: Vec<HostBeforeCommitFn> = {
                let guard = self.host_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .iter()
                    .filter(|h| h.wants.intersects(&snap.touched_types))
                    .map(|h| Arc::clone(&h.callback))
                    .collect()
            };
            let has_rust = eng.has_matching_hooks(&snap.touched_types);
            if matching_host.is_empty() && !has_rust {
                self.with_active_ctx_mut(|ctx| ctx.finish_hook_round())?;
                return Ok(());
            }
            if round == MAX_HOOK_ROUNDS {
                return Err(ElmdbError::new(
                    ErrorCode::HookCycleLimit,
                    format!("beforeCommit hook cascade exceeded {MAX_HOOK_ROUNDS} rounds"),
                ));
            }
            let host_delta = if !matching_host.is_empty() {
                Some(self.with_active_ctx(|ctx| build_host_hook_delta(ctx, &snap))?)
            } else {
                None
            };
            if has_rust {
                // Temporarily take `ctx` out of `ACTIVE_TXNS` so NO `RefCell` borrow is held across the
                // Rust `beforeCommit` callback. Re-entering `&Database` from the callback sees the slot
                // present (`has_active_txn() == true`) with `ctx == None`, returning `InvalidArgument`
                // cleanly instead of panicking with `BorrowMutError` or deadlocking on `WriterLock`.
                let taken_ctx =
                    ACTIVE_TXNS.with(|m| -> Result<TxnCtx<'static, HardwoodKvStore, OsVfs, SystemClock>> {
                        let mut map = m.borrow_mut();
                        map.get_mut(&self.id)
                            .and_then(|slot| slot.ctx.take())
                            .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "active txn ctx missing for rust hook"))
                    })?;
                let mut restore = RestoreCtxGuard { db_id: self.id, ctx: Some(taken_ctx) };
                let rust_res = restore
                    .ctx
                    .as_mut()
                    .expect("taken_ctx")
                    .run_rust_hooks_for_round(&snap.touched_types)
                    .and_then(|()| restore.ctx.as_mut().expect("taken_ctx").flush_projections());
                let rust_invoked = restore.ctx.as_ref().expect("taken_ctx").hooks_invoked();
                drop(restore);
                if rust_invoked {
                    ACTIVE_TXNS.with(|m| {
                        if let Ok(mut map) = m.try_borrow_mut()
                            && let Some(slot) = map.get_mut(&self.id)
                        {
                            slot.hooks_invoked = true;
                        }
                    });
                }
                rust_res?;
            }
            if let Some(ref delta) = host_delta {
                for cb in matching_host {
                    ACTIVE_TXNS.with(|m| {
                        if let Ok(mut map) = m.try_borrow_mut()
                            && let Some(slot) = map.get_mut(&self.id)
                        {
                            slot.hooks_invoked = true;
                        }
                    });
                    // Snapshot `map_full_count` per callback so a caught MapFull earlier in the transaction
                    // cannot let a later hook spoof or forward a foreign database's `STORAGE_FULL`.
                    let map_full_before = self.active_map_full_count();
                    // No RefCell borrow is held while calling `cb`, so JS hooks can freely call
                    // `get`, `query`, `nextCounter`, `pendingCommitSeq`, `executeWireBatch`, and nested `transact`!
                    match cb(delta) {
                        Ok(Some(wire_bytes)) => {
                            decode_batch(&wire_bytes).and_then(|dec| {
                                self.with_active_ctx_mut(|ctx| ctx.exec_batch_and_flush(&dec.ops).map(|_| ()))
                            })?;
                        }
                        Ok(None) => {}
                        Err(mut err) => {
                            if err.is_map_full() && self.active_map_full_count() == map_full_before {
                                // Only honor `StorageFull` from a host hook as `MapFull` if this callback
                                // actually hit `MDB_MAP_FULL` on this database (never on a spoofed or foreign error).
                                err = ElmdbError::new(ErrorCode::HookAborted, err.message);
                            }
                            return Err(err);
                        }
                    }
                }
            }
            self.with_active_ctx_mut(|ctx| ctx.finish_hook_round())?;
        }
        Ok(())
    }

    /// Executes an atomic batch of `WireOp` mutations, automatically joining an active `transact_scoped`
    /// (with instant RYOW projection flushing) or running as its own atomic transaction.
    pub fn execute_batch(&self, ops: &[WireOp]) -> Result<BatchOutcome> {
        let eng = self.enter_op()?;
        self.forbid_inside_read_scope("executeBatch")?;
        self.require_writable()?;
        self.forbid_cross_db_write("executeBatch")?;
        if self.has_active_txn() {
            return self.with_active_ctx_mut(|ctx| {
                let created_ids = ctx.exec_batch_and_flush(ops)?;
                Ok(BatchOutcome {
                    commit_seq: ctx.commit_seq(),
                    receipt: elmdb_storage::CommitReceipt { txnid: 0, roots_sha256: [0u8; 32] },
                    created_ids,
                    summary: None,
                })
            });
        }
        let op = crate::diagnostics::Op::write(eng.gate().mode());
        let res = op.in_scope(|| {
            // Leader-follower group-commit coalescing for concurrent `Strict` standalone batches
            // when no JS/host `beforeCommit` hooks are registered (preserving single-thread JS confinement).
            let host_hooks_empty = self.host_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty();
            if should_coalesce_strict_batch(eng.gate().mode(), ops.is_empty(), host_hooks_empty) {
                return self.strict_group_queue.submit(
                    ops.to_vec(),
                    |batches| self.execute_coalesced_strict_batches(&eng, batches, &op),
                    || Err(ElmdbError::new(ErrorCode::Internal, "group-commit leader panicked")),
                );
            }
            self.execute_batch_single(&eng, ops, &op)
        });
        op.ended(res)
    }

    fn execute_batch_single(
        &self,
        eng: &OpGuard<'_>,
        ops: &[WireOp],
        op: &crate::diagnostics::Op,
    ) -> Result<BatchOutcome> {
        // Single choke point: standalone batches route through `transact_scoped_with_receipt` so host/JS
        // `beforeCommit` hooks enjoy identical RYOW `get`/`query`/`nextCounter`/`pendingCommitSeq` and we return
        // the exact committed `(commit_seq, CommitReceipt)` (never a phantom seq on empty/no-op batches!).
        // Retries automatically strictly on LMDB `MDB_MAP_FULL` by doubling `map_size` once per attempt under
        // L2 `MapGate::write()` (avoiding redundant Grouped fsync pairs).
        let (created_ids, _read_seq, committed) = 'retry: {
            for attempt in 0..=8 {
                match self.transact_scoped_with_receipt(eng, TransactOptions::default(), || {
                    self.with_active_ctx_mut(|ctx| ctx.exec_batch_and_flush(ops))
                }) {
                    (Ok(res), _) => break 'retry res,
                    (Err(err), Some(info)) if err.is_map_full() => {
                        let target = info.map_size_before.saturating_mul(2);
                        eng.gate().grow_map(Some(target))?;
                        op.record_growth();
                        if info.hooks_invoked || attempt == 8 {
                            // Never silently re-run `beforeCommit` hooks (or loop past 8 retries):
                            // the map has grown once; surface `STORAGE_FULL` so the caller explicitly retries.
                            return Err(err);
                        }
                    }
                    (Err(err), _) => return Err(err),
                }
            }
            unreachable!("retry loop returns on final attempt")
        };
        let (commit_seq, receipt) = match committed {
            Some((seq, receipt, _durable)) => (seq, receipt),
            None => retry_on_snapshot_expired(|| {
                eng.with_read_pinned(|ro, _| {
                    let seq = read_commit_seq(ro, &eng.dbs())?;
                    let txnid = ro.txnid();
                    Ok((seq, elmdb_storage::CommitReceipt { txnid, roots_sha256: [0u8; 32] }))
                })
            })?,
        };
        Ok(BatchOutcome { commit_seq, receipt, created_ids, summary: None })
    }

    /// Executes 1..=64 coalesced `Strict`-mode standalone batches inside ONE leader LMDB write
    /// transaction, ONE `fdatasync(data.mdb)`, and ONE `synced.v2` seal, isolating each batch
    /// inside its own native nested savepoint.
    ///
    /// **Caller Isolation Guarantee:** Any batch that may trigger a registered Rust `beforeCommit`
    /// hook is NEVER coalesced into a shared transaction with unrelated sibling batches — it runs
    /// solo in its own transaction wrapped in `catch_unwind` so neither a sibling's `MDB_MAP_FULL`
    /// nor a panicking Rust hook can fail innocent sibling callers.
    fn execute_coalesced_strict_batches(
        &self,
        eng: &OpGuard<'_>,
        batches: Vec<Vec<WireOp>>,
        op: &crate::diagnostics::Op,
    ) -> Vec<Result<BatchOutcome>> {
        if batches.len() == 1 {
            return vec![self.execute_batch_single(eng, &batches[0], op)];
        }
        let n = batches.len();
        let mut final_outcomes: Vec<Option<Result<BatchOutcome>>> = (0..n).map(|_| None).collect();

        // Partition batches into definitely-hookless batches (safe to coalesce in one Strict leader txn)
        // vs potentially-hook-matching batches (executed solo with per-batch `catch_unwind` isolation).
        // If a host/JS hook was registered while followers were queued, route all batches through the
        // `solo_indices` `catch_unwind` loop so a panicking hook still cannot fail innocent siblings.
        let mut active_indices: Vec<usize> = Vec::with_capacity(n);
        let mut solo_indices: Vec<usize> = Vec::new();
        if !self.host_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty() {
            solo_indices.extend(0..n);
        } else {
            let hook_mask = eng.hook_type_mask();
            if hook_mask.is_empty() {
                active_indices.extend(0..n);
            } else {
                let schema = eng.schema();
                for (idx, ops) in batches.iter().enumerate() {
                    if batch_is_definitely_hookless(&schema, ops, &hook_mask) {
                        active_indices.push(idx);
                    } else {
                        solo_indices.push(idx);
                    }
                }
            }
        }

        if active_indices.len() == 1 {
            solo_indices.push(active_indices.pop().expect("len == 1"));
        }

        for _attempt in 0..=8 {
            if active_indices.is_empty() {
                break;
            }
            let mut ctx = match eng.arc().begin_owned_txn() {
                Ok(c) => c,
                Err(err) => {
                    for &idx in &active_indices {
                        final_outcomes[idx] = Some(Err(ElmdbError::new(err.code, err.message.clone())));
                    }
                    break;
                }
            };
            let map_size_before = eng.gate().map_size();

            let mut batch_created: Vec<(usize, Vec<String>)> = Vec::with_capacity(active_indices.len());
            let mut attempt_errors: Vec<(usize, ElmdbError)> = Vec::new();
            let mut deferred_solo: Vec<usize> = Vec::new();
            let mut map_full_err: Option<ElmdbError> = None;

            for &idx in &active_indices {
                enum CoalescedStep {
                    Ok(Vec<String>),
                    NeedsSoloHook,
                    Err(ElmdbError),
                }
                let step: CoalescedStep = (|| {
                    let mut sp_guard = match ctx.begin_savepoint_guard() {
                        Ok(g) => g,
                        Err(e) => return CoalescedStep::Err(e),
                    };
                    let created = match sp_guard.exec_batch_and_flush(&batches[idx]) {
                        Ok(c) => c,
                        Err(e) => return CoalescedStep::Err(e),
                    };
                    match sp_guard.take_hook_round() {
                        Ok(Some(snap)) => {
                            if eng.has_matching_hooks(&snap.touched_types) {
                                // A Rust hook registered concurrently while this coalesced txn started:
                                // roll back ONLY this batch's savepoint (dropping `sp_guard`) and run it
                                // solo after the hookless coalesced txn commits.
                                let _ = sp_guard.finish_hook_round();
                                return CoalescedStep::NeedsSoloHook;
                            }
                            if let Err(e) = sp_guard.finish_hook_round() {
                                return CoalescedStep::Err(e);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => return CoalescedStep::Err(e),
                    }
                    match sp_guard.commit() {
                        Ok(()) => CoalescedStep::Ok(created),
                        Err(e) => CoalescedStep::Err(e),
                    }
                })();
                match step {
                    CoalescedStep::Ok(created) => batch_created.push((idx, created)),
                    CoalescedStep::NeedsSoloHook => deferred_solo.push(idx),
                    CoalescedStep::Err(err) if err.is_map_full() => {
                        map_full_err = Some(err);
                        break;
                    }
                    CoalescedStep::Err(err) => attempt_errors.push((idx, err)),
                }
            }

            // Preserve any hook-bearing batches discovered mid-loop BEFORE branching on `MapFull`
            // so retries never re-execute them and retry exhaustion never turns them into `STORAGE_FULL`.
            move_deferred_to_solo(&mut active_indices, &mut solo_indices, deferred_solo);

            if map_full_err.is_none() {
                if batch_created.is_empty() {
                    drop(ctx);
                    for (idx, err) in attempt_errors {
                        final_outcomes[idx] = Some(Err(err));
                    }
                    break;
                }
                let committed_schema = Arc::clone(ctx.schema());
                let commit_res =
                    finalize_hardwood_feed_and_cursors(&mut ctx, false).and_then(|()| ctx.finish_and_commit(true));
                match classify_coalesced_commit_result(commit_res) {
                    CoalescedCommitAction::Committed(committed) => {
                        let meta_res = match committed {
                            Some((seq, receipt, sum)) => {
                                if let Some(ref s) = sum {
                                    self.hub.notify_commit(&committed_schema, s, self.watch_clock_ms());
                                }
                                Ok((seq, receipt))
                            }
                            None => retry_on_snapshot_expired(|| {
                                eng.with_read_pinned(|ro, _| {
                                    let seq = read_commit_seq(ro, &eng.dbs())?;
                                    let txnid = ro.txnid();
                                    Ok((seq, elmdb_storage::CommitReceipt { txnid, roots_sha256: [0u8; 32] }))
                                })
                            }),
                        };
                        for (idx, err) in attempt_errors {
                            final_outcomes[idx] = Some(Err(err));
                        }
                        match meta_res {
                            Ok((commit_seq, receipt)) => {
                                for (idx, created_ids) in batch_created {
                                    final_outcomes[idx] =
                                        Some(Ok(BatchOutcome { commit_seq, receipt, created_ids, summary: None }));
                                }
                            }
                            Err(err) => {
                                for (idx, _) in batch_created {
                                    final_outcomes[idx] = Some(Err(ElmdbError::new(err.code, err.message.clone())));
                                }
                            }
                        }
                        break;
                    }
                    CoalescedCommitAction::RetryMapFull(err) => {
                        map_full_err = Some(err);
                    }
                    CoalescedCommitAction::Fail(err) => {
                        for (idx, aerr) in attempt_errors {
                            final_outcomes[idx] = Some(Err(aerr));
                        }
                        for (idx, _) in batch_created {
                            final_outcomes[idx] = Some(Err(ElmdbError::new(err.code, err.message.clone())));
                        }
                        break;
                    }
                }
            } else {
                drop(ctx);
            }

            let _mf_err = map_full_err.expect("only MapFull reaches retry path");
            let target = map_size_before.saturating_mul(2);
            if eng.gate().grow_map(Some(target)).is_err() {
                break;
            }
            op.record_growth();
            active_indices.retain(|&idx| final_outcomes[idx].is_none());
        }

        // Any batch still unresolved in `active_indices` (after exhausting coalesced `MapFull`
        // retries or a `grow_map` failure) falls back to solo execution so innocent siblings
        // commit or receive their real per-batch error while only an oversized batch returns `STORAGE_FULL`.
        solo_indices.append(&mut active_indices);

        // Execute every potentially-hook-matching batch solo with `catch_unwind` isolation so a
        // panicking Rust `beforeCommit` hook ONLY fails its own caller and never aborts siblings.
        for idx in solo_indices {
            if final_outcomes[idx].is_some() {
                continue;
            }
            let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.execute_batch_single(eng, &batches[idx], op)
            })) {
                Ok(res) => res,
                Err(payload) => {
                    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                        format!("beforeCommit hook panicked: {s}")
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        format!("beforeCommit hook panicked: {s}")
                    } else {
                        "beforeCommit hook panicked".to_owned()
                    };
                    Err(ElmdbError::new(ErrorCode::HookAborted, msg))
                }
            };
            final_outcomes[idx] = Some(outcome);
        }

        final_outcomes
            .into_iter()
            .map(|o| o.unwrap_or_else(|| Err(ElmdbError::new(ErrorCode::Internal, "missing group-commit outcome"))))
            .collect()
    }

    /// Decodes a binary `elmdb-wire` batch buffer, executes it atomically, and returns `BatchResult`.
    pub fn execute_wire_batch(&self, payload: &[u8]) -> Result<BatchResult> {
        let decoded = decode_batch(payload)?;
        let outcome = self.execute_batch(&decoded.ops)?;
        Ok(BatchResult {
            commit_seq: outcome.commit_seq,
            txnid: outcome.receipt.txnid,
            created_ids: outcome.created_ids,
        })
    }

    /// Atomically increments generic transactional counter `name` (`1, 2, ...`).
    /// Joins active `transact_scoped` / `beforeCommit` savepoints and rolls back cleanly on abort.
    pub fn next_counter(&self, name: &str) -> Result<u64> {
        self.next_counter_bounded(name, u64::MAX)
    }

    /// Atomically increments generic transactional counter `name` iff the new value is `<= max_value`
    /// (never mutating or committing LMDB when the bound would be exceeded).
    pub fn next_counter_bounded(&self, name: &str, max_value: u64) -> Result<u64> {
        let eng = self.enter_op()?;
        self.forbid_inside_read_scope("nextCounter")?;
        self.require_writable()?;
        self.forbid_cross_db_write("nextCounter")?;
        if self.has_active_txn() {
            return self.with_active_ctx_mut(|ctx| ctx.next_counter_bounded(name, max_value));
        }
        eng.next_counter_bounded(name, max_value)
    }

    /// Reads generic transactional counter `name` (`0` if unset), seeing uncommitted writes inside `transact`.
    pub fn get_counter(&self, name: &str) -> Result<u64> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| ctx.get_counter(name));
        }
        self.forbid_same_path_other_handle_read("getCounter")?;
        retry_on_snapshot_expired(|| eng.get_counter(name))
    }

    /// Sets generic transactional counter `name` to `value` (rolls back on savepoint/txn abort).
    pub fn set_counter(&self, name: &str, value: u64) -> Result<()> {
        let eng = self.enter_op()?;
        self.forbid_inside_read_scope("setCounter")?;
        self.require_writable()?;
        self.forbid_cross_db_write("setCounter")?;
        if self.has_active_txn() {
            return self.with_active_ctx_mut(|ctx| ctx.set_counter(name, value));
        }
        eng.set_counter(name, value)
    }

    /// Runs an atomic read-write closure inside a single LMDB write transaction (Rust `&mut TxnCtx` API).
    /// Routes through the unified `transact_scoped` hook/commit pipeline so both Rust and host/JS
    /// `beforeCommit` hooks run, live watches receive direct delta notifications, and read-only/empty
    /// closures abort cleanly without bumping `commit_seq`.
    pub fn transact<R>(
        &self,
        f: impl FnOnce(&mut TxnCtx<'_, HardwoodKvStore, OsVfs, SystemClock>) -> Result<R>,
    ) -> Result<R> {
        self.forbid_inside_txn("transact")?;
        self.transact_scoped(TransactOptions::default(), || {
            // Temporarily take `ctx` out of `ACTIVE_TXNS` while keeping the slot present (`ctx: None`),
            // so any re-entrant `&Database` call inside `f` returns `InvalidArgument` cleanly instead
            // of panicking with `BorrowMutError` or deadlocking on `WriterLock`.
            let taken_ctx = ACTIVE_TXNS.with(|m| -> Result<TxnCtx<'static, HardwoodKvStore, OsVfs, SystemClock>> {
                let mut map = m.borrow_mut();
                map.get_mut(&self.id)
                    .and_then(|slot| slot.ctx.take())
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "active txn ctx missing for transact"))
            })?;
            let mut restore = RestoreCtxGuard { db_id: self.id, ctx: Some(taken_ctx) };
            let res = f(restore.ctx.as_mut().expect("taken_ctx"));
            drop(restore);
            res
        })
    }

    pub fn register_before_commit(&self, hook: BeforeCommitHook<HardwoodKvStore, OsVfs, SystemClock>) -> Result<u64> {
        let eng = self.enter_op()?;
        self.forbid_inside_read_scope("registerBeforeCommit")?;
        self.require_writable()?;
        Ok(eng.register_before_commit(hook))
    }

    /// Registers a host/JS `beforeCommit` hook that runs with the active transaction parked on the thread,
    /// enabling full RYOW `get`, `query`, `next_counter`, and `pending_commit_seq` inside the callback.
    pub fn register_host_before_commit(&self, wants: TypeMask, callback: HostBeforeCommitFn) -> Result<u64> {
        let _eng = self.enter_op()?;
        self.forbid_inside_read_scope("registerBeforeCommit")?;
        self.require_writable()?;
        let id = HOST_HOOK_ID_FLAG | self.next_host_hook_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.host_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.lifecycle.closed.load(Ordering::SeqCst) {
            return Err(ElmdbError::new(ErrorCode::Closed, "database is closed"));
        }
        guard.push(RegisteredHostHook { id, wants, callback });
        Ok(id)
    }

    pub fn unregister_before_commit(&self, id: u64) -> bool {
        if (id & HOST_HOOK_ID_FLAG) != 0 {
            let removed = {
                let mut guard = self.host_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.iter().position(|h| h.id == id).map(|pos| guard.remove(pos))
            };
            let found = removed.is_some();
            // Drop hook closure strictly outside `self.host_hooks` mutex (no re-entrant drop deadlock).
            drop(removed);
            return found;
        }
        let Ok(eng) = self.enter_op() else {
            return false;
        };
        eng.unregister_before_commit(id)
    }

    pub fn get_row(&self, ext_id: &str) -> Result<Option<StoredRow>> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| ctx.get_row(ext_id));
        }
        self.forbid_same_path_other_handle_read("get")?;
        retry_on_snapshot_expired(|| eng.get_row(ext_id))
    }

    /// Reads one entity row and resolves all `EntityRef` fields inside ONE single pinned snapshot (or active txn).
    pub fn get_row_resolved(&self, ext_id: &str) -> Result<Option<Row>> {
        self.get_canonical_row_resolved(ext_id).map(|opt| opt.map(CanonicalRow::into_json))
    }

    /// Reads one lossless canonical entity row (preserving `Timestamp`/`Bytes`/`i64`) inside ONE pinned snapshot.
    pub fn get_canonical_row_resolved(&self, ext_id: &str) -> Result<Option<CanonicalRow>> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| {
                read_canonical_row_resolved_in_txn(ctx.txn(), ctx.schema(), &ctx.dbs(), ext_id)
            });
        }
        self.forbid_same_path_other_handle_read("get")?;
        retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, schema| read_canonical_row_resolved_in_txn(ro, schema, &eng.dbs(), ext_id))
        })
    }

    /// Reads and resolves a single field of `ext_id` via O(log F) `FieldDir` binary search
    /// without decoding sibling fields (joining an active transaction when present).
    pub fn get_field(&self, ext_id: &str, field_name: &str) -> Result<Option<CanonicalValue>> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| ctx.get_field(ext_id, field_name));
        }
        self.forbid_same_path_other_handle_read("getField")?;
        retry_on_snapshot_expired(|| eng.get_field(ext_id, field_name))
    }

    /// Reads edges for `ext_id` inside ONE single pinned snapshot (or active txn).
    pub fn get_edges(&self, ext_id: &str, rel_kind: Option<&str>, dir: EdgeDir) -> Result<Vec<StoredEdge>> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| {
                let dbs = ctx.dbs();
                let mut out = Vec::new();
                if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                    out.extend(read_relations_out_in_txn(ctx.txn(), ctx.schema(), &dbs, ext_id, rel_kind)?);
                }
                if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                    out.extend(read_relations_in_in_txn(ctx.txn(), ctx.schema(), &dbs, ext_id, rel_kind)?);
                }
                Ok(out)
            });
        }
        self.forbid_same_path_other_handle_read("getEdges")?;
        retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, schema| {
                let dbs = eng.dbs();
                let mut out = Vec::new();
                if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
                    out.extend(read_relations_out_in_txn(ro, schema, &dbs, ext_id, rel_kind)?);
                }
                if matches!(dir, EdgeDir::In | EdgeDir::Both) {
                    out.extend(read_relations_in_in_txn(ro, schema, &dbs, ext_id, rel_kind)?);
                }
                Ok(out)
            })
        })
    }

    /// Reads edges for `ext_id` and resolves all endpoint `EntityKey -> ext_id` inside ONE single pinned snapshot (or active txn).
    pub fn get_edges_resolved(&self, ext_id: &str, rel_kind: Option<&str>, dir: EdgeDir) -> Result<Vec<RelationRow>> {
        self.get_canonical_edges_resolved(ext_id, rel_kind, dir)
            .map(|edges| edges.into_iter().map(CanonicalRelationRow::into_json).collect())
    }

    /// Reads edges for `ext_id` with lossless canonical `info` payloads inside ONE pinned snapshot (or active txn).
    pub fn get_canonical_edges_resolved(
        &self,
        ext_id: &str,
        rel_kind: Option<&str>,
        dir: EdgeDir,
    ) -> Result<Vec<CanonicalRelationRow>> {
        self.get_canonical_edges_resolved_filtered(ext_id, rel_kind, dir, None)
    }

    /// Reads edges for `ext_id` with optional `target_id` endpoint filter inside ONE single pinned snapshot (or active txn).
    pub fn get_canonical_edges_resolved_filtered(
        &self,
        ext_id: &str,
        rel_kind: Option<&str>,
        dir: EdgeDir,
        target_id: Option<&str>,
    ) -> Result<Vec<CanonicalRelationRow>> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| {
                read_canonical_edges_resolved_in_txn(
                    ctx.txn(),
                    ctx.schema(),
                    &ctx.dbs(),
                    ext_id,
                    rel_kind,
                    dir,
                    target_id,
                )
            });
        }
        self.forbid_same_path_other_handle_read("getEdges")?;
        retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, schema| {
                read_canonical_edges_resolved_in_txn(ro, schema, &eng.dbs(), ext_id, rel_kind, dir, target_id)
            })
        })
    }

    /// Sets primary vector embeddings for `ext_id` on `index_name` (O(1) commit into `embeddings` + `vec_pending`),
    /// resolving `ext_id` and its type-scoped vector index atomically inside ONE write txn (zero TOCTOU / ambiguity)
    /// and notifying live vector watches immediately using the exact atomic `MaintReceipt`.
    pub fn set_embeddings(&self, index_name: &str, ext_id: &str, vectors: &[Vec<f32>]) -> Result<()> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("setEmbeddings")?;
        let (_idx_id, slot, _hint, mr) = elmdb_vec::set_entity_embeddings_by_ext_id(&eng, index_name, ext_id, vectors)?;
        self.hub.notify_subdb_write_with_maint(
            mr.seq,
            mr.schema_epoch,
            mr.maint_seq,
            slot,
            &[0x01],
            self.watch_clock_ms(),
        );
        Ok(())
    }

    /// Executes a typed integer-ID `LogicalPlan` directly (with full RYOW inside an active `transact_scoped`).
    pub fn execute_query(&self, plan: &LogicalPlan, budgets: ExecBudgets<'_>) -> Result<QueryOutput> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| {
                let mut noop = elmdb_query::NoopReadRecorder;
                self.query_engine.execute_in_txn(&eng, ctx.txn(), ctx.schema(), plan, budgets, &mut noop)
            });
        }
        self.forbid_same_path_other_handle_read("query")?;
        retry_on_snapshot_expired(|| self.query_engine.execute(&eng, plan, budgets))
    }

    /// Shared single-snapshot (or active `transact()` RYOW) execution harness for `execute_query_spec`
    /// and `execute_query_spec_canonical`.
    fn execute_query_spec_with<A>(
        &self,
        want_explain: bool,
        budgets: ExecBudgets<'_>,
        mut compile: impl FnMut(
            &elmdb_engine::CompiledSchema,
            &mut dyn FnMut(&str) -> Result<Option<EntityKey>>,
        ) -> Result<LogicalPlan>,
        mut materialize: impl FnMut(
            &elmdb_engine::CompiledSchema,
            &LogicalPlan,
            elmdb_query::QueryResult,
            Option<&elmdb_query::ExplainPlan>,
            Option<&elmdb_query::Cursor>,
            &mut dyn FnMut(EntityKey) -> Result<Option<String>>,
        ) -> Result<A>,
    ) -> Result<A> {
        let eng = self.enter_op()?;
        if self.has_active_txn() {
            return self.with_active_ctx(|ctx| {
                let dbs = ctx.dbs();
                let schema = ctx.schema();
                let txn = ctx.txn();
                let mut lookup_ext = |ext_id: &str| lookup_ext_id_in_txn(txn, &dbs, ext_id);
                let plan = compile(schema, &mut lookup_ext)?;
                let mut noop = elmdb_query::NoopReadRecorder;
                let out = self.query_engine.execute_in_txn(&eng, txn, schema, &plan, budgets, &mut noop)?;
                let explain = want_explain.then_some(&out.explain);
                let resolved_ext_ids = &out.resolved_ext_ids;
                let mut lookup_key = |ek: EntityKey| {
                    if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                        return Ok(Some(ext_id.clone()));
                    }
                    lookup_key_ext_id_in_txn(txn, &dbs, ek)
                };
                materialize(schema, &plan, out.result, explain, out.next_cursor.as_ref(), &mut lookup_key)
            });
        }
        self.forbid_same_path_other_handle_read("query")?;
        retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, schema| {
                let dbs = eng.dbs();
                let mut lookup_ext = |ext_id: &str| lookup_ext_id_in_txn(ro, &dbs, ext_id);
                let plan = compile(schema, &mut lookup_ext)?;
                let mut noop = elmdb_query::NoopReadRecorder;
                let out = self.query_engine.execute_in_txn(&eng, ro, schema, &plan, budgets, &mut noop)?;
                let explain = want_explain.then_some(&out.explain);
                let resolved_ext_ids = &out.resolved_ext_ids;
                let mut lookup_key = |ek: EntityKey| {
                    if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                        return Ok(Some(ext_id.clone()));
                    }
                    lookup_key_ext_id_in_txn(ro, &dbs, ek)
                };
                materialize(schema, &plan, out.result, explain, out.next_cursor.as_ref(), &mut lookup_key)
            })
        })
    }

    /// Parses a string-named `QuerySpec` once at the boundary, executes it inside a single pinned MVCC
    /// snapshot (or active `transact()` for full RYOW), and materializes the external string-ID `QueryAnswer`
    /// in a single pass without cloning `spec` or building an intermediate `CanonicalQueryAnswer`.
    pub fn execute_query_spec(&self, spec: &QuerySpec, budgets: ExecBudgets<'_>) -> Result<QueryAnswer> {
        self.execute_query_spec_with(
            spec.explain,
            budgets,
            |schema, lookup_ext| compile_query_spec(schema, spec, lookup_ext),
            |schema, plan, result, explain, next_cursor, lookup_key| {
                materialize_query_answer(schema, plan, result, explain, next_cursor, lookup_key)
            },
        )
    }

    /// Executes a lossless `CanonicalQuerySpec` (preserving native `Date`/`Uint8Array`/`BigInt` literals
    /// and returning lossless `CanonicalQueryAnswer` without JSON expansion).
    pub fn execute_query_spec_canonical(
        &self,
        spec: &CanonicalQuerySpec,
        budgets: ExecBudgets<'_>,
    ) -> Result<CanonicalQueryAnswer> {
        self.execute_query_spec_with(
            spec.spec.explain,
            budgets,
            |schema, lookup_ext| compile_query_spec_canonical(schema, spec, lookup_ext),
            |schema, plan, result, explain, next_cursor, lookup_key| {
                materialize_query_answer_canonical(schema, plan, result, explain, next_cursor, lookup_key)
            },
        )
    }

    // -----------------------------------------------------------------------
    // Sans-I/O Live Query & Watch Hub Methods (Single-Snapshot Atomic)
    // -----------------------------------------------------------------------

    pub fn register_query_watch(
        &self,
        spec: &QuerySpec,
        policy: WatchPolicy,
        now_ms: u64,
    ) -> Result<(WatchId, QueryAnswer)> {
        let canonical = CanonicalQuerySpec::from_json_spec(spec.clone());
        let (wid, ans) = self.register_query_watch_canonical(&canonical, policy, now_ms)?;
        Ok((wid, ans.into_json()))
    }

    pub fn register_query_watch_canonical(
        &self,
        spec: &CanonicalQuerySpec,
        policy: WatchPolicy,
        now_ms: u64,
    ) -> Result<(WatchId, CanonicalQueryAnswer)> {
        self.observe_watch_clock(now_ms);
        let eng = self.enter_op()?;
        self.forbid_inside_txn("registerWatch")?;
        let dbs = eng.dbs();
        retry_on_snapshot_expired(|| {
            self.hub.register_query_watch_in_snapshot(
                &eng,
                &self.query_engine,
                ExecBudgets::default(),
                policy,
                now_ms,
                1,
                |ro, schema, exec, notes| {
                    let plan = compile_query_spec_canonical(schema, spec, |ext_id| {
                        let found = lookup_ext_id_in_txn(ro, &dbs, ext_id)?;
                        match found {
                            Some(key) => notes.resolved_ext_ids.push(key),
                            None => notes.unresolved_ext_id = true,
                        }
                        Ok(found)
                    })?;
                    let out = exec(&plan)?;
                    let explain = spec.spec.explain.then_some(&out.explain);
                    let resolved_ext_ids = &out.resolved_ext_ids;
                    let ans = materialize_query_answer_canonical(
                        schema,
                        &plan,
                        out.result,
                        explain,
                        out.next_cursor.as_ref(),
                        |ek| {
                            if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                                return Ok(Some(ext_id.clone()));
                            }
                            lookup_key_ext_id_in_txn(ro, &dbs, ek)
                        },
                    )?;
                    let h = ans.watch_hash_128();
                    Ok((ans, Some(h)))
                },
            )
        })
    }

    pub fn rerun_query_watch(
        &self,
        watch_id: WatchId,
        spec: &QuerySpec,
        now_ms: u64,
        cost_ms: u64,
    ) -> Result<(QueryAnswer, bool)> {
        let canonical = CanonicalQuerySpec::from_json_spec(spec.clone());
        let (ans, changed) = self.rerun_query_watch_canonical(watch_id, &canonical, now_ms, cost_ms)?;
        Ok((ans.into_json(), changed))
    }

    pub fn rerun_query_watch_canonical(
        &self,
        watch_id: WatchId,
        spec: &CanonicalQuerySpec,
        now_ms: u64,
        cost_ms: u64,
    ) -> Result<(CanonicalQueryAnswer, bool)> {
        self.observe_watch_clock(now_ms);
        let eng = self.enter_op()?;
        self.forbid_inside_txn("rerunWatch")?;
        let dbs = eng.dbs();
        retry_on_snapshot_expired(|| {
            self.hub.rerun_query_watch_in_snapshot(
                watch_id,
                &eng,
                &self.query_engine,
                ExecBudgets::default(),
                now_ms,
                cost_ms,
                |ro, schema, exec, notes| {
                    let plan = compile_query_spec_canonical(schema, spec, |ext_id| {
                        let found = lookup_ext_id_in_txn(ro, &dbs, ext_id)?;
                        match found {
                            Some(key) => notes.resolved_ext_ids.push(key),
                            None => notes.unresolved_ext_id = true,
                        }
                        Ok(found)
                    })?;
                    let out = exec(&plan)?;
                    let explain = spec.spec.explain.then_some(&out.explain);
                    let resolved_ext_ids = &out.resolved_ext_ids;
                    let ans = materialize_query_answer_canonical(
                        schema,
                        &plan,
                        out.result,
                        explain,
                        out.next_cursor.as_ref(),
                        |ek| {
                            if let Some(ext_id) = resolved_ext_ids.get(&ek) {
                                return Ok(Some(ext_id.clone()));
                            }
                            lookup_key_ext_id_in_txn(ro, &dbs, ek)
                        },
                    )?;
                    let h = ans.watch_hash_128();
                    Ok((ans, Some(h)))
                },
            )
        })
    }

    pub fn unregister_watch(&self, id: WatchId) -> bool {
        self.hub.unregister_watch(id)
    }

    pub fn catch_up_cross_process(&self, now_ms: u64) -> Result<Vec<WatchId>> {
        self.observe_watch_clock(now_ms);
        let eng = self.enter_op()?;
        self.forbid_inside_txn("catchUpCrossProcess")?;
        retry_on_snapshot_expired(|| self.hub.catch_up_cross_process(&eng, now_ms))
    }

    pub fn tick_watches(&self, now_ms: u64) -> TickResult {
        self.observe_watch_clock(now_ms);
        self.hub.tick(now_ms)
    }

    pub fn next_due_watch(&self, now_ms: u64, elapsed_turn_ms: u64) -> NextDue {
        self.observe_watch_clock(now_ms);
        self.hub.next_due(now_ms, elapsed_turn_ms)
    }

    pub fn begin_watch_run(&self, id: WatchId) -> bool {
        self.hub.begin_run(id)
    }

    pub fn abort_watch_run(&self, id: WatchId, requeue_dirty: bool, now_ms: u64) -> bool {
        self.observe_watch_clock(now_ms);
        self.hub.abort_run(id, requeue_dirty, now_ms)
    }

    pub fn caught_up(&self, now_ms: u64, soon: bool) -> bool {
        self.observe_watch_clock(now_ms);
        self.hub.caught_up(now_ms, soon)
    }

    pub fn watches_settled(&self) -> bool {
        self.hub.watches_settled()
    }

    pub fn stop_watches(&self) {
        self.hub.stop_watches();
    }

    // -----------------------------------------------------------------------
    // Maintenance, Integrity, Stats & Backup
    // -----------------------------------------------------------------------

    /// Drives one cooperative bounded chunk of deferred index builds, HNSW pending drains, and PageRank pushes,
    /// notifying `LiveQueryHub` immediately per committed maintenance transaction!
    pub fn drive_background_work(&self, max_entities: usize) -> Result<bool> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("driveBackgroundWork")?;
        let mut more = false;
        let now_ms = self.watch_clock_ms();

        if let Some(mr) = self.registry.drive_build_chunk_with_receipt(&eng, max_entities.max(1))? {
            more = true;
            self.hub.notify_full_rebuild_with_maint(mr.seq, mr.schema_epoch, mr.maint_seq, now_ms);
        }
        let schema = self.fresh_schema(&eng)?;
        let snap_epoch = schema.epoch;
        for def in &schema.indexes {
            match &def.kind {
                IndexKind::Vector { .. } => {
                    // Churn-aware adaptive drain batch: read health from a pinned RO snapshot so
                    // concurrent slot swaps (`compact_now` + `set_schema`) never read a recycled slot.
                    let adaptive_batch = retry_on_snapshot_expired(|| {
                        eng.with_read_pinned(|ro, ro_schema| {
                            let Some(ro_def) = ro_schema.index_by_id(def.id) else {
                                return Ok(None);
                            };
                            let batch = if let Some(db) =
                                ro.open_subdb_existing(&ro_def.subdb_slot().name(), DbFlags::DEFAULT)?
                            {
                                let h = vector_health_in_txn(ro, db, ro_def)?;
                                adaptive_vec_drain_batch(h.pending_count, max_entities)
                            } else {
                                DEFAULT_DRAIN_BATCH
                            };
                            Ok(Some(batch))
                        })
                    })?;
                    let Some(adaptive_batch) = adaptive_batch else {
                        continue;
                    };
                    let Some((dr, receipt)) = ignore_stale_index_race(
                        &eng,
                        snap_epoch,
                        drain_pending_batch_with_receipt(&eng, def.id, adaptive_batch),
                    )?
                    else {
                        continue;
                    };
                    if let Some((slot, mr)) = receipt {
                        self.hub.notify_subdb_write_with_maint(
                            mr.seq,
                            mr.schema_epoch,
                            mr.maint_seq,
                            slot,
                            &[0x01],
                            now_ms,
                        );
                    }
                    if dr.processed > 0 || dr.needs_compaction {
                        more = true;
                        if dr.needs_compaction {
                            let Some((_, cmr)) = ignore_stale_index_race(
                                &eng,
                                snap_epoch,
                                elmdb_vec::compact_now_with_receipt(&eng, def.id),
                            )?
                            else {
                                continue;
                            };
                            self.hub.notify_schema_change_with_maint(cmr.seq, cmr.schema_epoch, cmr.maint_seq, now_ms);
                        }
                    }
                }
                IndexKind::Rank { .. } => {
                    let push_budget = rank_drain_budget(max_entities);
                    let Some((pushes, receipt)) = ignore_stale_index_race(
                        &eng,
                        snap_epoch,
                        rank::drain_rank_chunk_with_receipt(&eng, def.id, push_budget),
                    )?
                    else {
                        continue;
                    };
                    if let Some((slot, mr)) = receipt {
                        self.hub.notify_subdb_write_with_maint(
                            mr.seq,
                            mr.schema_epoch,
                            mr.maint_seq,
                            slot,
                            &[0x01],
                            now_ms,
                        );
                    }
                    if pushes > 0 {
                        more = true;
                    }
                }
                _ => {}
            }
        }
        Ok(more)
    }

    /// Drains up to `max_batch` pending vector index entries for `index_name` WITHOUT triggering
    /// automatic HNSW compaction. Returns the number of drained entries.
    pub fn drain_vector_pending(&self, index_name: &str, max_batch: usize) -> Result<usize> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("drain_vector_pending")?;
        self.require_writable()?;
        let schema = self.fresh_schema(&eng)?;
        let def = schema
            .indexes
            .iter()
            .find(|i| i.name == index_name && matches!(i.kind, IndexKind::Vector { .. }))
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown vector index '{index_name}'")))?;
        let (dr, receipt) = drain_pending_batch_with_receipt(&eng, def.id, max_batch.max(1))?;
        if let Some((slot, mr)) = receipt {
            self.hub.notify_subdb_write_with_maint(
                mr.seq,
                mr.schema_epoch,
                mr.maint_seq,
                slot,
                &[0x01],
                self.watch_clock_ms(),
            );
        }
        Ok(dr.processed)
    }

    /// Explicitly compacts a vector index in-place via shadow HNSW slot swap (`compact_now`),
    /// reclaiming tombstoned nodes without rebuilding from scratch.
    pub fn compact_vector_index(&self, index_name: &str) -> Result<()> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("compact_vector_index")?;
        self.require_writable()?;
        let schema = self.fresh_schema(&eng)?;
        let def = schema
            .indexes
            .iter()
            .find(|i| i.name == index_name && matches!(i.kind, IndexKind::Vector { .. }))
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown vector index '{index_name}'")))?;
        let (_, cmr) = elmdb_vec::compact_now_with_receipt(&eng, def.id)?;
        self.hub.notify_schema_change_with_maint(cmr.seq, cmr.schema_epoch, cmr.maint_seq, self.watch_clock_ms());
        Ok(())
    }

    /// Flushes LMDB pages and seals `synced.v2` durably WITHOUT draining deferred index builds,
    /// HNSW pending queues, or PageRank push queues — cheap, predictable durability sync.
    pub fn sync(&self) -> Result<()> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("sync")?;
        self.require_writable()?;
        eng.sync()?;
        Ok(())
    }

    /// Completes all pending deferred index builds, HNSW pending queues, PageRank push queues, notifies watches
    /// immediately per committed maintenance chunk, and fsyncs cleanly.
    pub fn flush(&self) -> Result<()> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("flush")?;
        self.require_writable()?;
        let now_ms = self.watch_clock_ms();
        while let Some(mr) = self.registry.drive_build_chunk_with_receipt(&eng, 2048)? {
            self.hub.notify_full_rebuild_with_maint(mr.seq, mr.schema_epoch, mr.maint_seq, now_ms);
        }
        let schema = self.fresh_schema(&eng)?;
        let snap_epoch = schema.epoch;
        for def in &schema.indexes {
            match &def.kind {
                IndexKind::Vector { .. } => {
                    let needs_compact = loop {
                        let Some((dr, receipt)) = ignore_stale_index_race(
                            &eng,
                            snap_epoch,
                            drain_pending_batch_with_receipt(&eng, def.id, DEFAULT_DRAIN_BATCH),
                        )?
                        else {
                            break false;
                        };
                        if let Some((slot, mr)) = receipt {
                            self.hub.notify_subdb_write_with_maint(
                                mr.seq,
                                mr.schema_epoch,
                                mr.maint_seq,
                                slot,
                                &[0x01],
                                now_ms,
                            );
                        }
                        if dr.processed == 0 {
                            break dr.needs_compaction;
                        }
                    };
                    if needs_compact {
                        let Some((_, cmr)) = ignore_stale_index_race(
                            &eng,
                            snap_epoch,
                            elmdb_vec::compact_now_with_receipt(&eng, def.id),
                        )?
                        else {
                            continue;
                        };
                        self.hub.notify_schema_change_with_maint(cmr.seq, cmr.schema_epoch, cmr.maint_seq, now_ms);
                    }
                }
                IndexKind::Rank { .. } => {
                    while let Some((pushes, receipt)) = ignore_stale_index_race(
                        &eng,
                        snap_epoch,
                        rank::drain_rank_chunk_with_receipt(&eng, def.id, rank::FLUSH_PUSH_BUDGET),
                    )? {
                        if let Some((slot, mr)) = receipt {
                            self.hub.notify_subdb_write_with_maint(
                                mr.seq,
                                mr.schema_epoch,
                                mr.maint_seq,
                                slot,
                                &[0x01],
                                now_ms,
                            );
                        }
                        if pushes == 0 {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        eng.sync()?;
        Ok(())
    }

    pub fn index_status(&self) -> Result<Vec<IndexStatus>> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("indexStatus")?;
        // Read `BuildState` and live vector/rank health inside ONE pinned RO MVCC snapshot so
        // concurrent `set_schema` / `drive_background_work` commits can never produce a torn status!
        retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, schema| {
                let dbs = eng.dbs();
                let mut out = Vec::with_capacity(schema.indexes.len());
                for def in &schema.indexes {
                    let state = self.registry.effective_build_state(ro, &eng, &dbs, def)?;
                    let st = ProjIndexStatus { index_id: def.id, name: def.name.clone(), slot: def.slot, state };
                    let mut item = IndexStatus::from_proj(schema, &st);
                    match &def.kind {
                        IndexKind::Vector { .. } => {
                            if let Some(db) = ro.open_subdb_existing(&def.subdb_slot().name(), DbFlags::DEFAULT)? {
                                let h = vector_health_in_txn(ro, db, def)?;
                                item.pending_count = Some(h.pending_count);
                                item.tombstone_ratio = Some(h.tombstone_ratio);
                            } else {
                                item.pending_count = Some(0);
                                item.tombstone_ratio = Some(0.0);
                            }
                        }
                        IndexKind::Rank { .. } => {
                            if let Some(db) = ro.open_subdb_existing(&def.subdb_slot().name(), DbFlags::DEFAULT)? {
                                let h = rank::rank_health_in_txn(ro, db)?;
                                item.rank_residual_l1 = Some(h.residual_l1);
                            } else {
                                item.rank_residual_l1 = Some(0.0);
                            }
                        }
                        _ => {}
                    }
                    out.push(item);
                }
                Ok(out)
            })
        })
    }

    pub fn check(&self, index_name: Option<&str>) -> Result<CheckReport> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("check")?;
        let schema = self.fresh_schema(&eng)?;
        let idx_id = match index_name {
            Some(name) => Some(resolve_unique_index_id(&schema, name)?),
            None => None,
        };
        let proj_report = self.registry.check(&eng, idx_id)?;
        let mut report = CheckReport::from_proj(proj_report);
        if idx_id.is_none() {
            let primary_mismatches =
                eng.with_read_pinned_kept(|ro, ro_schema| check_primary_integrity(ro, ro_schema, &eng.dbs(), 16))?;
            if !primary_mismatches.is_empty() {
                report.clean = false;
                report.mismatches.extend(primary_mismatches);
            }
        }
        Ok(report)
    }

    pub fn rebuild(&self, index_name: Option<&str>) -> Result<()> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("rebuild")?;
        let op = crate::diagnostics::Op::rebuild(eng.gate().mode());
        let res = op.in_scope(|| {
            let schema = self.fresh_schema(&eng)?;
            let idx_id = match index_name {
                Some(name) => {
                    let id = resolve_unique_index_id(&schema, name)?;
                    if let Some(def) = schema.index_by_id(id) {
                        let type_name = schema.type_by_id(def.type_id).map_or("", |t| t.name.as_str());
                        op.record_rebuild_target(type_name, &def.name);
                    }
                    Some(id)
                }
                None => None,
            };
            let (_, mr) = self.registry.rebuild_with_receipt(&eng, idx_id)?;
            self.query_engine.clear_cache();
            self.hub.notify_full_rebuild_with_maint(mr.seq, mr.schema_epoch, mr.maint_seq, self.watch_clock_ms());
            Ok(())
        });
        op.ended(res)
    }

    /// Destroys all entities belonging to an archived type in a single atomic transaction.
    /// Routes through `transact_scoped_with_receipt` so both Rust and host/JS `beforeCommit` hooks
    /// run, live watches receive direct deltas, 0-row purges abort without bumping `commit_seq`,
    /// and `MDB_MAP_FULL` grows and retries automatically when zero hooks were invoked.
    pub fn purge_archived(&self, type_name: &str) -> Result<u64> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("purgeArchived")?;
        self.forbid_cross_db_write("purgeArchived")?;
        for attempt in 0..=8 {
            match self.transact_scoped_with_receipt(&eng, TransactOptions::default(), || {
                self.with_active_ctx_mut(|tx| {
                    let td = tx.schema().types.iter().find(|t| t.name == type_name).ok_or_else(|| {
                        ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}'"))
                    })?;
                    if !td.archived {
                        return Err(ElmdbError::new(
                            ErrorCode::InvalidArgument,
                            format!("type '{type_name}' is active; only archived types can be purged"),
                        ));
                    }
                    let rows = tx.list_by_type(type_name, true)?;
                    let count = rows.len() as u64;
                    for row in rows {
                        tx.exec(&WireOp::Destroy { target: EntityTarget::ExternalId(row.id) })?;
                    }
                    Ok(count)
                })
            }) {
                (Ok((count, _, _)), _) => return Ok(count),
                (Err(err), Some(info)) if err.is_map_full() => {
                    let target = info.map_size_before.saturating_mul(2);
                    eng.gate().grow_map(Some(target))?;
                    if info.hooks_invoked || attempt == 8 {
                        return Err(err);
                    }
                }
                (Err(err), _) => return Err(err),
            }
        }
        unreachable!("retry loop returns on final attempt")
    }

    pub fn stats(&self) -> Result<DatabaseStats> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("stats")?;
        let (
            schema_epoch,
            index_count,
            txnid,
            commit_seq,
            freelist_pages,
            type_counts,
            hnsw_pending_count,
            hnsw_tombstone_ratio,
            rank_residual_l1,
        ) = retry_on_snapshot_expired(|| {
            eng.with_read_pinned(|ro, schema| {
                let dbs = eng.dbs();
                let txnid = ro.txnid();
                let commit_seq = txnid;
                let freelist_pages = ro.freelist_pages()?;
                let mut type_counts = BTreeMap::new();
                for td in &schema.types {
                    let cnt = match count_type_keys(ro, &dbs, td.id, true)? {
                        Some(c) => c,
                        None => scan_type_keys(ro, &dbs, td.id)?.len() as u64,
                    };
                    type_counts.insert(td.name.clone(), cnt);
                }
                let mut hnsw_pending_count = 0u64;
                let mut hnsw_tombstone_ratio = 0.0f64;
                let mut rank_residual_l1 = 0.0f64;
                for def in &schema.indexes {
                    match &def.kind {
                        IndexKind::Vector { .. } => {
                            if let Some(db) = ro.open_subdb_existing(&def.subdb_slot().name(), DbFlags::DEFAULT)? {
                                let h = vector_health_in_txn(ro, db, def)?;
                                hnsw_pending_count = hnsw_pending_count.saturating_add(h.pending_count);
                                hnsw_tombstone_ratio = hnsw_tombstone_ratio.max(h.tombstone_ratio);
                            }
                        }
                        IndexKind::Rank { .. } => {
                            if let Some(db) = ro.open_subdb_existing(&def.subdb_slot().name(), DbFlags::DEFAULT)? {
                                let h = rank::rank_health_in_txn(ro, db)?;
                                rank_residual_l1 += h.residual_l1;
                            }
                        }
                        _ => {}
                    }
                }
                Ok((
                    schema.epoch,
                    schema.indexes.len(),
                    txnid,
                    commit_seq,
                    freelist_pages,
                    type_counts,
                    hnsw_pending_count,
                    hnsw_tombstone_ratio,
                    rank_residual_l1,
                ))
            })
        })?;
        let inv = self.hub.stats();
        let pc = self.query_engine.cache_stats();
        let gate = eng.gate();
        Ok(DatabaseStats {
            schema_epoch,
            commit_seq,
            txnid,
            type_counts,
            index_count,
            active_watches: inv.active_watches,
            tier2_live_ranges: inv.tier2_live_ranges,
            tier2_slab_bytes: inv.tier2_slab_bytes,
            plan_cache_hits: pc.hits,
            plan_cache_misses: pc.misses,
            map_size_bytes: gate.map_size() as u64,
            page_size_bytes: gate.page_size() as u64,
            hnsw_pending_count,
            hnsw_tombstone_ratio,
            rank_residual_l1,
            freelist_pages,
        })
    }

    /// Creates a consistent live compacted backup into `target` with a verified `synced.v2` durability sidecar,
    /// swapping atomically when replacing an existing backup so crashes never destroy the previous backup.
    pub fn backup_into(&self, target: impl AsRef<Path>, into: BackupInto) -> Result<()> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("backup")?;
        let target = target.as_ref();
        let (clean_target, existing) = crate::fs_publish::normalize_non_symlink_target_dir(target)?;
        let target = clean_target.as_path();
        crate::fs_publish::ensure_not_self_or_descendant(&self.dir, target)?;

        if let Some(meta) = existing {
            if !meta.is_dir() {
                return Err(ElmdbError::new(
                    ErrorCode::AlreadyExists,
                    format!("backup target '{}' is not a directory", target.display()),
                ));
            }
            let mut entries = fs::read_dir(target)
                .map_err(|e| ElmdbError::new(ErrorCode::Io, format!("cannot read backup target: {e}")))?;
            let is_empty = entries.next().is_none();
            if !is_empty {
                match into {
                    BackupInto::New => {
                        return Err(ElmdbError::new(
                            ErrorCode::AlreadyExists,
                            format!("backup target '{}' is not empty", target.display()),
                        ));
                    }
                    BackupInto::Backups => {
                        if !target.join(BACKUP_MARKER).exists() {
                            return Err(ElmdbError::new(
                                ErrorCode::AlreadyExists,
                                format!(
                                    "refusing to overwrite non-backup directory '{}' (missing {BACKUP_MARKER})",
                                    target.display()
                                ),
                            ));
                        }
                    }
                }
            }
        }

        let parent = crate::fs_publish::parent_dir(target);
        fs::create_dir_all(parent)
            .map_err(|e| ElmdbError::new(ErrorCode::Io, format!("cannot create backup parent: {e}")))?;

        let pid = std::process::id();
        let nonce = NEXT_STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
        // Acquire sibling run-lock FIRST so `cleanup` drops BEFORE `_run_lock` (reverse drop order)
        // and no concurrent backup's stray sweep can ever touch our in-flight `-tmp`/`-old` dirs.
        let run_lock = crate::fs_publish::BackupRunLock::acquire(parent, pid, nonce)?;
        crate::fs_publish::cleanup_stray_backup_dirs(parent, Some(target), Some(run_lock.run_key()));

        let staging = parent.join(format!(".elmdb-backup-tmp-{pid}-{nonce}"));
        let mut cleanup = DirCleanupGuard(Some(staging.clone()));

        eng.gate().copy_compacted(&staging)?;
        {
            use std::io::Write;
            let mut marker = fs::File::create(staging.join(BACKUP_MARKER))
                .map_err(|e| ElmdbError::new(ErrorCode::Io, format!("cannot create backup marker: {e}")))?;
            marker
                .write_all(b"elmdb-v2-backup\n")
                .map_err(|e| ElmdbError::new(ErrorCode::Io, format!("cannot write backup marker: {e}")))?;
            marker.sync_all().map_err(|e| ElmdbError::new(ErrorCode::Io, format!("cannot sync backup marker: {e}")))?;
        }

        // Re-validate self-overwrite right before publishing so a concurrent symlink/mount race cannot bypass it.
        crate::fs_publish::ensure_not_self_or_descendant(&self.dir, target)?;
        match into {
            BackupInto::New => crate::fs_publish::atomic_publish_dir_new(&staging, target)?,
            BackupInto::Backups => {
                crate::fs_publish::atomic_publish_dir_replace(&staging, target, BACKUP_MARKER, nonce)?;
            }
        }
        cleanup.disarm();
        drop(run_lock);
        Ok(())
    }

    pub fn close(&self) -> Result<()> {
        self.close_inner(Some(Duration::from_secs(5)), true)
    }

    pub fn close_within(&self, timeout: Option<Duration>) -> Result<()> {
        self.close_inner(timeout, true)
    }

    pub fn close_at_exit(&self, timeout: Duration) -> Result<()> {
        self.close_inner(Some(timeout), false)
    }

    /// Marks the database closed, waits for active operations to drain (using `Condvar` + `SeqCst` handshake),
    /// syncs if drained & writable, and immediately drops the underlying `Engine<LmdbStore>` (`mdb_env_close`).
    /// Concurrent `close()` callers wait until closing finishes instead of returning prematurely.
    fn close_inner(&self, timeout: Option<Duration>, propagate_sync_err: bool) -> Result<()> {
        let in_self_read_scope = self.has_active_read_scope();
        if propagate_sync_err {
            self.forbid_inside_read_scope("close")?;
        }
        let in_self_txn = self.has_active_txn();
        if propagate_sync_err && in_self_txn {
            self.forbid_inside_txn("close")?;
        }
        if !propagate_sync_err && in_self_txn {
            // Process exit while a transact() is still on the calling thread's stack:
            // abort its thread-local RwTxn immediately and skip waiting on our own OpGuard.
            let _ = try_with_active_txns(|m| {
                if let Ok(mut map) = m.try_borrow_mut() {
                    let _ = map.remove(&self.id);
                }
            });
        }
        let in_self_op = in_self_txn || in_self_read_scope;
        struct ClearHostHooksOnDrop<'a>(&'a Mutex<Vec<RegisteredHostHook>>);
        impl Drop for ClearHostHooksOnDrop<'_> {
            fn drop(&mut self) {
                let taken = {
                    let mut guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    std::mem::take(&mut *guard)
                };
                drop(taken);
            }
        }
        // Release host hook closures even on panic unwind to break any
        // `Database -> host_hooks -> Arc<Database>` reference cycles on closed handles.
        let _clear_hooks = ClearHostHooksOnDrop(&self.host_hooks);
        // Signal the periodic Grouped sync worker to stop without blocking so `close_within(Some(timeout))`
        // strictly honors `timeout` even if the worker is currently blocked inside `eng.sync()` waiting
        // on an active writer; `lifecycle.close` drains the worker's `OpGuard` within `timeout`, and we
        // only join the thread after drain succeeds (and never during `close_at_exit`).
        if let Some(ref worker) = self.grouped_sync {
            worker.signal_stop();
        }
        let read_only = self.read_only;
        let mut closed_store = false;
        let close_res = self.lifecycle.close(
            timeout,
            propagate_sync_err,
            read_only,
            in_self_op,
            || self.hub.stop_watches(),
            |eng| {
                // Skip unbounded `eng.sync()` when `close_at_exit` skipped draining active ops so
                // `close_at_exit` remains strictly bounded by `timeout` (a clean `close_with_timeout`
                // still shuts down the durability worker's final sync pass within budget).
                let sync_res = if read_only || in_self_op {
                    Ok(())
                } else if !propagate_sync_err {
                    if self.durability == DurabilityMode::Unsafe {
                        Ok(())
                    } else {
                        self.store.sync_at_exit(timeout.unwrap_or(Duration::from_secs(1))).map_err(ElmdbError::from)
                    }
                } else {
                    eng.sync()
                };
                self.store.close_with_timeout(if propagate_sync_err { None } else { timeout });
                closed_store = true;
                drop(eng);
                sync_res
            },
        );
        if !closed_store {
            // Even when active-op drain timed out (including `close_at_exit` / `Drop`, where
            // `lifecycle.close` returns `Ok(())` without invoking `on_drained_close`), close the
            // underlying store within a small bounded budget so pending `waitDurable` waiters
            // settle with `Closed` and `GroupedSyncWorker::drop` never blocks indefinitely.
            let fallback_budget = timeout.map_or(Duration::from_millis(50), |t| t.min(Duration::from_millis(50)));
            self.store.close_with_timeout(Some(fallback_budget));
        }
        if close_res.is_ok()
            && propagate_sync_err
            && let Some(ref worker) = self.grouped_sync
        {
            worker.join();
        }
        close_res
    }

    /// Restores retired `__archived_*` declared field definitions and values during lossless `dump::load`.
    /// Restores primary entities with exact `EntityKey`s and `SEQ_ENTITY_KEY` HWM during `dump::load`.
    pub(crate) fn restore_loaded_entities(
        &self,
        entities: &[elmdb_engine::LoadedEntitySpec],
        next_entity_key_hwm: u64,
    ) -> Result<()> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("restore_loaded_entities")?;
        eng.restore_loaded_entities(entities, next_entity_key_hwm)
    }

    /// Restores primary relations with exact `RelKey`s and `SEQ_REL_KEY` HWM during `dump::load`.
    pub(crate) fn restore_loaded_relations(
        &self,
        relations: &[elmdb_engine::LoadedRelationSpec],
        next_rel_key_hwm: u64,
    ) -> Result<()> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("restore_loaded_relations")?;
        eng.restore_loaded_relations(relations, next_rel_key_hwm)
    }

    /// Restores retired `__archived_*` declared field definitions, values, and per-field archived
    /// flags on archived types during lossless `dump::load`.
    pub(crate) fn restore_loaded_retired_fields(
        &self,
        retired_defs: &[(String, String, elmdb_engine::RawField)],
        retired_values: &[(String, Vec<(String, CanonicalValue)>)],
        archived_type_fields: &[(String, String)],
    ) -> Result<()> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("restore_loaded_retired_fields")?;
        eng.restore_loaded_retired_fields(retired_defs, retired_values, archived_type_fields)
    }

    /// Restores persisted entity and relation timestamps during lossless `dump::load`.
    pub(crate) fn restore_loaded_timestamps(
        &self,
        entity_timestamps: &[(String, i64, i64, i64)],
        edge_timestamps: &[(String, String, String, i64)],
    ) -> Result<()> {
        let eng = self.enter_op()?;
        self.require_writable()?;
        self.forbid_inside_txn("restore_loaded_timestamps")?;
        eng.restore_loaded_timestamps(entity_timestamps, edge_timestamps)
    }

    /// Streams all primary entities and outgoing relations from a single pinned MVCC read snapshot
    /// with O(out_degree) working memory per entity.
    pub fn visit_primary(&self, mut on_record: impl FnMut(PrimaryRecord) -> Result<()>) -> Result<()> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("visit_primary")?;
        eng.with_read_pinned_kept(|ro, schema| {
            let dbs = eng.dbs();
            let mut cur = ro.cursor(dbs.entities)?;
            let mut item = cur.first()?;
            while let Some((k, _)) = item {
                if k.len() == 8 {
                    let ek = EntityKey::from_ne_bytes(k.as_ref().try_into().expect("8"));
                    if let Some(row) = read_stored_row(ro, schema, &dbs, ek)? {
                        let ext_id = row.id.clone();
                        on_record(PrimaryRecord::Entity(row))?;
                        for edge in read_relations_out_in_txn(ro, schema, &dbs, &ext_id, None)? {
                            on_record(PrimaryRecord::Relation(edge))?;
                        }
                    }
                }
                item = cur.next()?;
            }
            Ok(())
        })
    }

    pub(crate) fn snapshot_for_dump(&self) -> Result<DumpSnapshot> {
        let eng = self.enter_op()?;
        self.forbid_inside_txn("dump")?;
        eng.with_read_pinned_kept(|ro, schema| {
            let dbs = eng.dbs();

            let mut rows = Vec::new();
            {
                let mut cur = ro.cursor(dbs.entities)?;
                let mut item = cur.first()?;
                while let Some((k, _)) = item {
                    if k.len() == 8 {
                        let ek = EntityKey::from_ne_bytes(k.as_ref().try_into().expect("8"));
                        if let Some(row_and_extra) = elmdb_engine::read_raw_dump_row(ro, schema, &dbs, ek)? {
                            rows.push(row_and_extra);
                        }
                    }
                    item = cur.next()?;
                }
            }

            let mut edges = Vec::new();
            for (r, _) in &rows {
                edges.extend(read_relations_out_in_txn(ro, schema, &dbs, &r.id, None)?);
            }

            let mut embeddings = Vec::new();
            for def in &schema.indexes {
                if let IndexKind::Vector { dims, .. } = &def.kind {
                    for (r, _) in &rows {
                        if r.type_id != def.type_id {
                            continue;
                        }
                        let vecs = read_entity_embeddings(ro, &dbs, def.id, r.key, *dims as usize)?;
                        if !vecs.is_empty() {
                            embeddings.push((def.name.clone(), r.id.clone(), vecs));
                        }
                    }
                }
            }
            let counters = list_counters_in_txn(ro, &dbs)?;
            let cursors = ro
                .list_cursors_for_dump()
                .map_err(|e| ElmdbError::from(StorageError::from(e)))?
                .into_iter()
                .map(|c| (c.name, c.value.version, c.caught_up))
                .collect();
            let (next_entity_key, next_rel_key) = elmdb_engine::read_sequence_hwms_in_txn(ro, &dbs)?;
            Ok(DumpSnapshot {
                schema: Arc::clone(schema),
                rows,
                edges,
                embeddings,
                counters,
                cursors,
                next_entity_key,
                next_rel_key,
            })
        })
    }
}

pub(crate) struct DumpSnapshot {
    pub schema: Arc<CompiledSchema>,
    pub rows: Vec<(StoredRow, BTreeMap<String, CanonicalValue>)>,
    pub edges: Vec<StoredEdge>,
    pub embeddings: Vec<(String, String, Vec<Vec<f32>>)>,
    pub counters: BTreeMap<String, u64>,
    pub cursors: Vec<(String, u32, bool)>,
    pub next_entity_key: u64,
    pub next_rel_key: u64,
}

fn batch_is_definitely_hookless(schema: &CompiledSchema, ops: &[WireOp], hook_mask: &TypeMask) -> bool {
    if hook_mask.is_empty() {
        return true;
    }
    if hook_mask.is_all() {
        return false;
    }
    ops.iter().all(|op| match op {
        WireOp::Create { type_name, .. } | WireOp::Upsert { type_name, .. } => {
            schema.type_by_name(type_name).is_some_and(|td| !hook_mask.contains(td.id))
        }
        _ => false,
    })
}

fn read_canonical_row_resolved_in_txn<R: KvRead>(
    ro: &R,
    schema: &CompiledSchema,
    dbs: &elmdb_engine::SystemDbs,
    ext_id: &str,
) -> Result<Option<CanonicalRow>> {
    let Some(ek) = lookup_ext_id_in_txn(ro, dbs, ext_id)? else {
        return Ok(None);
    };
    let Some(stored) = read_stored_row(ro, schema, dbs, ek)? else {
        return Ok(None);
    };
    let mut cache: FxHashMap<EntityKey, String> = FxHashMap::default();
    let mut resolve_key = |k: EntityKey| -> Result<String> {
        if let Some(cached) = cache.get(&k) {
            return Ok(cached.clone());
        }
        let resolved = lookup_key_ext_id_in_txn(ro, dbs, k)?.unwrap_or_else(|| format!("__deleted:{}", k.0));
        cache.insert(k, resolved.clone());
        Ok(resolved)
    };
    Ok(Some(CanonicalRow::from_stored_resolved(&stored, &mut resolve_key)?))
}

fn read_canonical_edges_resolved_in_txn<R: KvRead>(
    ro: &R,
    schema: &CompiledSchema,
    dbs: &elmdb_engine::SystemDbs,
    ext_id: &str,
    rel_kind: Option<&str>,
    dir: EdgeDir,
    target_id: Option<&str>,
) -> Result<Vec<CanonicalRelationRow>> {
    let target_key = match target_id {
        Some(tid) => match ro.get(dbs.ext_id, tid.as_bytes())? {
            Some(bytes) if bytes.len() == 8 => Some(EntityKey(u64::from_le_bytes(bytes.as_ref().try_into().unwrap()))),
            Some(_) => return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt ext_id entry")),
            None => return Ok(Vec::new()),
        },
        None => None,
    };
    let mut raw = Vec::new();
    if matches!(dir, EdgeDir::Out | EdgeDir::Both) {
        raw.extend(read_relations_out_filtered_in_txn(ro, schema, dbs, ext_id, rel_kind, target_key)?);
    }
    if matches!(dir, EdgeDir::In | EdgeDir::Both) {
        let in_edges = read_relations_in_filtered_in_txn(ro, schema, dbs, ext_id, rel_kind, target_key)?;
        if dir == EdgeDir::Both && !raw.is_empty() {
            // Deduplicate self-loops (`src == dst`) so `EdgeDir::Both` emits each edge once.
            let seen: FxHashSet<RelKey> = raw.iter().map(|e| e.key).collect();
            raw.extend(in_edges.into_iter().filter(|e| !seen.contains(&e.key)));
        } else {
            raw.extend(in_edges);
        }
    }
    let mut cache: FxHashMap<EntityKey, String> = FxHashMap::default();
    let mut out = Vec::with_capacity(raw.len());
    for e in &raw {
        let src_id = if let Some(s) = cache.get(&e.src) {
            s.clone()
        } else {
            let s = lookup_key_ext_id_in_txn(ro, dbs, e.src)?.unwrap_or_else(|| format!("__deleted:{}", e.src.0));
            cache.insert(e.src, s.clone());
            s
        };
        let dst_id = if let Some(s) = cache.get(&e.dst) {
            s.clone()
        } else {
            let s = lookup_key_ext_id_in_txn(ro, dbs, e.dst)?.unwrap_or_else(|| format!("__deleted:{}", e.dst.0));
            cache.insert(e.dst, s.clone());
            s
        };
        let mut resolve_key = |k: EntityKey| -> Result<String> {
            if let Some(cached) = cache.get(&k) {
                return Ok(cached.clone());
            }
            let resolved = lookup_key_ext_id_in_txn(ro, dbs, k)?.unwrap_or_else(|| format!("__deleted:{}", k.0));
            cache.insert(k, resolved.clone());
            Ok(resolved)
        };
        out.push(CanonicalRelationRow::from_stored_resolved(e, src_id, dst_id, &mut resolve_key)?);
    }
    Ok(out)
}

fn build_host_hook_delta(
    ctx: &TxnCtx<'static, HardwoodKvStore, OsVfs, SystemClock>,
    snap: &HookRoundSnapshot,
) -> Result<HostHookDelta> {
    let sc = ctx.schema();
    let entities =
        snap.entity_deltas
            .iter()
            .filter_map(|d| {
                if d.before.is_none() && d.after.is_none() {
                    return None;
                }
                let type_name = sc.type_by_id(d.type_id).map(|t| t.name.clone()).unwrap_or_default();
                let id = d.after.as_ref().or(d.before.as_ref()).map(|r| r.header.ext_id.clone()).unwrap_or_default();
                let op =
                    match (&d.before, &d.after) {
                        (None, Some(_)) => "create",
                        (Some(_), None) => "destroy",
                        (Some(b), Some(a)) if b.header.is_trashed() != a.header.is_trashed() => {
                            if a.header.is_trashed() { "trash" } else { "restore" }
                        }
                        _ => "update",
                    };
                Some(HostEntityDelta { id, type_name, op })
            })
            .collect();
    let mut edges = Vec::with_capacity(snap.edge_deltas.len());
    for e in &snap.edge_deltas {
        if e.before.is_none() && e.after.is_none() {
            continue;
        }
        let rel_kind = sc.relation_by_id(e.kind).map(|r| r.name.clone()).unwrap_or_default();
        let op = match (&e.before, &e.after) {
            (None, Some(_)) => "link",
            (Some(_), None) => "unlink",
            _ => "update",
        };
        let endpoints = e.after.as_ref().or(e.before.as_ref()).map(|pe| (pe.src, pe.dst));
        let (source_id, target_id) = match endpoints {
            Some((src_key, dst_key)) => (
                ctx.resolve_ext_id(src_key)?.unwrap_or_else(|| format!("__deleted:{}", src_key.0)),
                ctx.resolve_ext_id(dst_key)?.unwrap_or_else(|| format!("__deleted:{}", dst_key.0)),
            ),
            None => (String::new(), String::new()),
        };
        edges.push(HostEdgeDelta { rel_kind, op, source_id, target_id });
    }
    Ok(HostHookDelta { commit_seq: snap.commit_seq, entities, edges })
}

struct RestoreCtxGuard {
    db_id: u64,
    ctx: Option<TxnCtx<'static, HardwoodKvStore, OsVfs, SystemClock>>,
}

/// Writes same-commit `TREE_FEED` entries for all coalesced entity mutations and living relation
/// endpoints, and prunes `TREE_FEED` below `min(active cursors)` once at unit commit finalization
/// whenever any cursor was advanced or reset in this unit (`api-decisions.md` §14).
fn finalize_hardwood_feed_and_cursors(
    ctx: &mut TxnCtx<'_, HardwoodKvStore, OsVfs, SystemClock>,
    cursors_touched: bool,
) -> Result<()> {
    if !ctx.is_dirty() {
        return Ok(());
    }
    ctx.ensure_write_ready()?;
    ctx.flush_projections()?;
    let commit_seq = u64_to_seq(ctx.commit_seq());
    let schema = Arc::clone(ctx.schema());
    let mut entries: Vec<FeedDeltaEntry> = Vec::new();
    let mut destroyed_keys: FxHashSet<EntityKey> = FxHashSet::default();

    for d in ctx.entity_deltas() {
        let Some(row) = d.after.as_ref().or(d.before.as_ref()) else {
            continue;
        };
        let destroyed = d.after.is_none();
        if destroyed {
            destroyed_keys.insert(d.key);
        }
        if let Some(tdef) = schema.type_by_id(d.type_id) {
            entries.push(FeedDeltaEntry {
                entity_id: row.header.ext_id.clone(),
                type_name: tdef.name.clone(),
                destroyed,
            });
        }
    }

    let edge_endpoints: Vec<EntityKey> = ctx
        .edge_deltas()
        .into_iter()
        .filter_map(|e| e.after.as_ref().or(e.before.as_ref()))
        .flat_map(|edge| [edge.src, edge.dst])
        .collect();
    for key in edge_endpoints {
        if destroyed_keys.contains(&key) {
            continue;
        }
        if let Some(raw) = ctx.txn().get(ctx.dbs().entities, &key.to_ne_bytes())? {
            let (hdr, _) = decode_row_header(&raw)?;
            if let Some(tdef) = schema.type_by_id(hdr.type_id) {
                entries.push(FeedDeltaEntry { entity_id: hdr.ext_id, type_name: tdef.name.clone(), destroyed: false });
            }
        }
    }

    if let Some(hw_tx) = ctx.txn_mut().as_owned_txn_mut() {
        if !entries.is_empty() {
            hw_tx.write_feed_entries_in_tx(commit_seq, entries).map_err(|e| ElmdbError::from(StorageError::from(e)))?;
        }
        if cursors_touched {
            hw_tx.prune_feed_to_active_cursors_in_tx().map_err(|e| ElmdbError::from(StorageError::from(e)))?;
        }
    }
    Ok(())
}

impl Drop for RestoreCtxGuard {
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            let _ = try_with_active_txns(|m| {
                if let Ok(mut map) = m.try_borrow_mut()
                    && let Some(slot) = map.get_mut(&self.db_id)
                {
                    slot.ctx = Some(ctx);
                }
            });
        }
    }
}

fn resolve_unique_index_id(schema: &CompiledSchema, name: &str) -> Result<IndexId> {
    // Check exact unqualified matches first so dotted index names (e.g. `v1.emb`) resolve cleanly.
    let exact: Vec<_> = schema.indexes.iter().filter(|i| i.name == name).collect();
    if exact.len() == 1 {
        return Ok(exact[0].id);
    }
    if exact.len() > 1 {
        let qualified: Vec<String> = exact
            .iter()
            .map(|i| {
                let tn = schema.type_by_id(i.type_id).map_or("?", |t| t.name.as_str());
                format!("{tn}.{}", i.name)
            })
            .collect();
        return Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            format!(
                "ambiguous index name '{name}' matches multiple types ({}); qualify as 'TypeName.{name}'",
                qualified.join(", ")
            ),
        ));
    }
    if let Some((type_name, idx_name)) = name.split_once('.') {
        let tdef = schema
            .type_by_name_any(type_name)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}'")))?;
        return schema
            .indexes
            .iter()
            .find(|i| i.type_id == tdef.id && i.name == idx_name)
            .map(|i| i.id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index '{name}'")));
    }
    Err(ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index '{name}'")))
}

fn lookup_key_ext_id_in_txn<R: KvRead>(
    ro: &R,
    dbs: &elmdb_engine::SystemDbs,
    key: EntityKey,
) -> Result<Option<String>> {
    let Some(raw) = ro.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let (hdr, _) = decode_row_header(&raw)?;
    Ok(Some(hdr.ext_id))
}

#[inline]
fn should_coalesce_strict_batch(mode: DurabilityMode, ops_empty: bool, host_hooks_empty: bool) -> bool {
    mode == DurabilityMode::Strict && !ops_empty && host_hooks_empty
}

enum CoalescedCommitAction<T> {
    Committed(T),
    RetryMapFull(ElmdbError),
    Fail(ElmdbError),
}

fn move_deferred_to_solo(active: &mut Vec<usize>, solo: &mut Vec<usize>, deferred: Vec<usize>) {
    for idx in deferred {
        active.retain(|&a| a != idx);
        solo.push(idx);
    }
}

fn classify_coalesced_commit_result<T>(res: Result<T>) -> CoalescedCommitAction<T> {
    match res {
        Ok(v) => CoalescedCommitAction::Committed(v),
        Err(err) if err.is_map_full() => CoalescedCommitAction::RetryMapFull(err),
        Err(err) => CoalescedCommitAction::Fail(err),
    }
}

fn is_stale_index_race(eng: &EngineHandle, snap_epoch: u64, err: &ElmdbError) -> bool {
    err.code == ErrorCode::UnknownIndex && eng.schema().epoch != snap_epoch
}

fn ignore_stale_index_race<T>(eng: &EngineHandle, snap_epoch: u64, res: Result<T>) -> Result<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(e) if is_stale_index_race(eng, snap_epoch, &e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Computes bounded adaptive HNSW drain batch size under pending backpressure.
#[inline]
fn adaptive_vec_drain_batch(pending_count: u64, max_entities: usize) -> usize {
    if pending_count > PENDING_BACKPRESSURE_THRESHOLD {
        max_entities.clamp(DEFAULT_DRAIN_BATCH, 256)
    } else {
        DEFAULT_DRAIN_BATCH
    }
}

fn rank_drain_budget(max_entities: usize) -> usize {
    max_entities.clamp(1, rank::FLUSH_PUSH_BUDGET)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durability_mode_propagates_to_hardwood_gate() {
        use elmdb_storage::KvStore;
        for mode in [DurabilityMode::Strict, DurabilityMode::Grouped, DurabilityMode::Unsafe] {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(dir.path(), OpenOptions { durability: mode, ..Default::default() }).unwrap();
            let guard = db.lifecycle.handle.read().unwrap();
            let eng = guard.as_ref().unwrap();
            assert_eq!(eng.gate().mode(), mode);
            assert!(eng.gate().store().has_native_durability());
            drop(guard);
            db.close().unwrap();
        }
    }

    #[test]
    fn batch_b_close_within_timeout_reports_error_for_writable_readonly_and_concurrent_waiters() {
        // 1. Writable DB: active op blocks drain -> `close_within` returns DurabilityFailed,
        //    concurrent waiter with shorter timeout times out cleanly, concurrent waiter without
        //    shorter timeout sees recorded DurabilityFailed, and `close_at_exit` returns Ok(()).
        {
            let dir = tempfile::tempdir().unwrap();
            let db = Arc::new(Database::open(dir.path(), OpenOptions::default()).unwrap());
            let held_op = db.enter_op().unwrap();

            let db_closer = Arc::clone(&db);
            let closer = std::thread::spawn(move || db_closer.close_within(Some(Duration::from_millis(500))));
            while !db.lifecycle.closed.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            // Waiter with shorter timeout fails immediately on waiter deadline (writable -> DurabilityFailed).
            let waiter_err = db.close_within(Some(Duration::from_millis(15))).unwrap_err();
            assert_eq!(waiter_err.code, ErrorCode::DurabilityFailed);
            assert!(waiter_err.message.contains("concurrent close"), "got: {}", waiter_err.message);
            // `close_at_exit` waiter timing out returns Ok(()).
            db.close_at_exit(Duration::from_millis(15)).unwrap();
            // Unbounded waiter waits for closer to finish and sees the recorded DurabilityFailed.
            let db_waiter = Arc::clone(&db);
            let waiter = std::thread::spawn(move || db_waiter.close());

            let err1 = closer.join().unwrap().unwrap_err();
            assert_eq!(err1.code, ErrorCode::DurabilityFailed);
            let err2 = waiter.join().unwrap().unwrap_err();
            assert_eq!(err2.code, ErrorCode::DurabilityFailed);
            db.close_at_exit(Duration::from_millis(10)).unwrap();
            drop(held_op);
        }

        // 1b. Concurrent waiter with generous timeout waits for a succeeding closer and returns Ok(()).
        {
            let dir = tempfile::tempdir().unwrap();
            let db = Arc::new(Database::open(dir.path(), OpenOptions::default()).unwrap());
            let held_op = db.enter_op().unwrap();

            let db_closer = Arc::clone(&db);
            let closer = std::thread::spawn(move || db_closer.close_within(Some(Duration::from_secs(5))));
            while !db.lifecycle.closed.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let db_waiter = Arc::clone(&db);
            let waiter = std::thread::spawn(move || db_waiter.close_within(Some(Duration::from_secs(5))));
            std::thread::sleep(Duration::from_millis(25));
            drop(held_op);

            closer.join().unwrap().unwrap();
            waiter.join().unwrap().unwrap();
        }

        // 2. First closer via `close_at_exit` on active-op drain timeout returns Ok(()) (does not propagate).
        {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
            let held_op = db.enter_op().unwrap();
            db.close_at_exit(Duration::from_millis(15)).unwrap();
            assert_eq!(db.close().unwrap_err().code, ErrorCode::DurabilityFailed);
            drop(held_op);
        }

        // 3. Read-only DB: active op blocks drain -> `close_within` and concurrent waiter return DatabaseLocked.
        {
            let dir = tempfile::tempdir().unwrap();
            let rw = Database::open(dir.path(), OpenOptions::default()).unwrap();
            rw.close().unwrap();

            let ro =
                Arc::new(Database::open(dir.path(), OpenOptions { read_only: true, ..Default::default() }).unwrap());
            let held_op = ro.enter_op().unwrap();
            let ro_closer = Arc::clone(&ro);
            let closer = std::thread::spawn(move || ro_closer.close_within(Some(Duration::from_millis(500))));
            while !ro.lifecycle.closed.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let ro_waiter_err = ro.close_within(Some(Duration::from_millis(15))).unwrap_err();
            assert_eq!(ro_waiter_err.code, ErrorCode::DatabaseLocked);
            assert!(ro_waiter_err.message.contains("concurrent close"), "got: {}", ro_waiter_err.message);
            let err = closer.join().unwrap().unwrap_err();
            assert_eq!(err.code, ErrorCode::DatabaseLocked);
            assert_eq!(ro.close().unwrap_err().code, ErrorCode::DatabaseLocked);
            drop(held_op);
        }

        // 4. Clean drain on writable DB succeeds and second `close()` is idempotent Ok(()).
        {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
            db.close().unwrap();
            db.close().unwrap();
        }
    }

    #[test]
    fn batch_b_fs_publish_guards_self_descendant_and_atomic_file_no_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src_db");
        let sibling = dir.path().join("sibling_backup");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        // Self, descendant, lexical `..` into self, and ancestor rejected; sibling on same filesystem allowed.
        assert_eq!(
            crate::fs_publish::ensure_not_self_or_descendant(&src, &src).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            crate::fs_publish::ensure_not_self_or_descendant(&src, &src.join("nested/sub")).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            crate::fs_publish::ensure_not_self_or_descendant(&src, &src.join("missing/../sub")).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        // `..` starting OUTSIDE `src` and resolving INTO `src` (kills `normalize_absolute`/`ParentDir` mutants on Linux).
        assert_eq!(
            crate::fs_publish::ensure_not_self_or_descendant(&src, &dir.path().join("missing/../src_db"))
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            crate::fs_publish::ensure_not_self_or_descendant(&src, &dir.path().join("missing/../src_db/child"))
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            crate::fs_publish::ensure_not_self_or_descendant(&src, dir.path()).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        crate::fs_publish::ensure_not_self_or_descendant(&src, &sibling).unwrap();
        crate::fs_publish::ensure_not_self_or_descendant(&src, &dir.path().join("nonexistent_sibling")).unwrap();

        // `atomic_publish_file_no_overwrite` publishes into new path and refuses to overwrite existing file.
        let tmp1 = dir.path().join(".tmp1");
        let target = dir.path().join("out.json");
        fs::write(&tmp1, b"first").unwrap();
        crate::fs_publish::atomic_publish_file_no_overwrite(&tmp1, &target).unwrap();
        assert!(!tmp1.exists());
        assert_eq!(fs::read(&target).unwrap(), b"first");

        let tmp2 = dir.path().join(".tmp2");
        fs::write(&tmp2, b"second").unwrap();
        let err = crate::fs_publish::atomic_publish_file_no_overwrite(&tmp2, &target).unwrap_err();
        assert_eq!(err.code, ErrorCode::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"first", "existing target file must remain intact");
        let _ = fs::remove_file(&tmp2);

        // Non-AlreadyExists errors map to Io (missing source file / missing target parent / regular file on Windows).
        assert_eq!(
            crate::fs_publish::atomic_publish_file_no_overwrite(&dir.path().join("no_such_tmp"), &dir.path().join("x"))
                .unwrap_err()
                .code,
            ErrorCode::Io
        );
        let stage_io = dir.path().join("stage_io");
        fs::create_dir_all(&stage_io).unwrap();
        assert_eq!(
            crate::fs_publish::atomic_publish_dir_new(&stage_io, &dir.path().join("no_such_parent/child"))
                .unwrap_err()
                .code,
            ErrorCode::Io
        );
        let reg_file = dir.path().join("regular_file.txt");
        fs::write(&reg_file, b"file").unwrap();
        let reg_err = crate::fs_publish::atomic_publish_dir_new(&stage_io, &reg_file).unwrap_err();
        #[cfg(unix)]
        assert_eq!(reg_err.code, ErrorCode::AlreadyExists);
        #[cfg(not(unix))]
        assert_eq!(reg_err.code, ErrorCode::Io);

        // `atomic_publish_dir_new` directly rejects non-empty target dir with AlreadyExists.
        let non_empty = dir.path().join("non_empty_dir");
        fs::create_dir_all(&non_empty).unwrap();
        fs::write(non_empty.join("f.txt"), b"x").unwrap();
        let stage_ne = dir.path().join("stage_ne");
        fs::create_dir_all(&stage_ne).unwrap();
        assert_eq!(
            crate::fs_publish::atomic_publish_dir_new(&stage_ne, &non_empty).unwrap_err().code,
            ErrorCode::AlreadyExists
        );

        // `atomic_publish_dir_replace` publishes into non-existent target, existing empty target,
        // rejects non-backup non-empty target, and rejects symlink target.
        let fresh_target = dir.path().join("fresh_replace_target");
        crate::fs_publish::atomic_publish_dir_replace(&stage_ne, &fresh_target, BACKUP_MARKER, 1).unwrap();
        assert!(fresh_target.exists());

        let empty_replace_target = dir.path().join("empty_replace_target");
        fs::create_dir_all(&empty_replace_target).unwrap();
        let stage_empty = dir.path().join("stage_empty");
        fs::create_dir_all(&stage_empty).unwrap();
        fs::write(stage_empty.join("ok.txt"), b"ok").unwrap();
        crate::fs_publish::atomic_publish_dir_replace(&stage_empty, &empty_replace_target, BACKUP_MARKER, 2).unwrap();
        assert_eq!(fs::read(empty_replace_target.join("ok.txt")).unwrap(), b"ok");

        assert_eq!(
            crate::fs_publish::atomic_publish_dir_replace(&stage_io, &non_empty, BACKUP_MARKER, 3).unwrap_err().code,
            ErrorCode::AlreadyExists
        );

        #[cfg(unix)]
        {
            let link_target = dir.path().join("symlink_backup");
            std::os::unix::fs::symlink(&fresh_target, &link_target).unwrap();
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_replace(&stage_io, &link_target, BACKUP_MARKER, 4)
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidArgument
            );
            // Item 1.6 + P2-1: `atomic_publish_dir_new` & `atomic_publish_dir_replace` ALSO reject symlink
            // targets WITH OR WITHOUT trailing path separators without removing or following the symlink!
            let link_with_slash = PathBuf::from(format!("{}/", link_target.display()));
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_new(&stage_io, &link_target).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_new(&stage_io, &link_with_slash).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_replace(&stage_io, &link_with_slash, BACKUP_MARKER, 5)
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidArgument
            );
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_new(&stage_io, &dir.path().join(".")).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_new(&stage_io, Path::new("")).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_new(&stage_io, Path::new(".")).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
            // Non-NotFound error (`ENOTDIR` traversing through a regular file) maps to `ErrorCode::Io`!
            assert_eq!(
                crate::fs_publish::atomic_publish_dir_new(&stage_io, &reg_file.join("child")).unwrap_err().code,
                ErrorCode::Io
            );
            assert_eq!(
                crate::fs_publish::ensure_not_self_or_descendant(&src, &reg_file.join("child")).unwrap_err().code,
                ErrorCode::Io
            );
            assert!(
                fs::symlink_metadata(&link_target).unwrap().file_type().is_symlink(),
                "symlink target must remain intact after failed atomic_publish_dir_new"
            );

            // Item 1.5: Symlink into `src/sub` + `../nonexistent_leaf` MUST be caught BEFORE lexical `..`!
            let src_sub = src.join("sub");
            fs::create_dir_all(&src_sub).unwrap();
            let sym_into_src = dir.path().join("sym_to_src_sub");
            std::os::unix::fs::symlink(&src_sub, &sym_into_src).unwrap();
            assert_eq!(
                crate::fs_publish::ensure_not_self_or_descendant(&src, &sym_into_src.join("../new_leaf"))
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidArgument
            );
            assert_eq!(
                crate::fs_publish::ensure_not_self_or_descendant(&src, &sym_into_src.join("..")).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
            // Dangling symlink pointing into `src` must also be rejected fail-closed!
            let dangling = dir.path().join("dangling_into_src");
            std::os::unix::fs::symlink(src.join("nonexistent_child"), &dangling).unwrap();
            assert_eq!(
                crate::fs_publish::ensure_not_self_or_descendant(&src, &dangling).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
            // Symlink to a valid sibling + `../other_nonexistent` is ALLOWED.
            let sib_sub = sibling.join("nested");
            fs::create_dir_all(&sib_sub).unwrap();
            let sym_sib = dir.path().join("sym_sib");
            std::os::unix::fs::symlink(&sib_sub, &sym_sib).unwrap();
            crate::fs_publish::ensure_not_self_or_descendant(&src, &sym_sib.join("../ok_leaf")).unwrap();
        }

        // `parent_dir` returns `.` for bare filenames and real parent for nested paths.
        assert_eq!(crate::fs_publish::parent_dir(Path::new("dump.json")), Path::new("."));
        assert_eq!(crate::fs_publish::parent_dir(&target), dir.path());

        // Phase 0B: `ensure_paths_disjoint` & `publish_file_create_new_fallback` + `dump`/`load`/`backup` guards.
        let dump_file = dir.path().join("export.json");
        fs::write(&dump_file, b"{}").unwrap();
        assert_eq!(
            crate::fs_publish::ensure_paths_disjoint(&dump_file, &dump_file).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            crate::fs_publish::ensure_paths_disjoint(&dump_file, dir.path()).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        crate::fs_publish::ensure_paths_disjoint(&dump_file, &dir.path().join("other_dir")).unwrap();

        let fb_tmp = dir.path().join("fb.tmp");
        let fb_dst = dir.path().join("fb.dst");
        fs::write(&fb_tmp, b"fallback-payload").unwrap();
        crate::fs_publish::publish_file_create_new_fallback(&fb_tmp, &fb_dst).unwrap();
        assert_eq!(fs::read(&fb_dst).unwrap(), b"fallback-payload");
        assert!(!fb_tmp.exists());
        let fb_tmp2 = dir.path().join("fb2.tmp");
        fs::write(&fb_tmp2, b"second").unwrap();
        assert_eq!(
            crate::fs_publish::publish_file_create_new_fallback(&fb_tmp2, &fb_dst).unwrap_err().code,
            ErrorCode::AlreadyExists
        );
        assert_eq!(fs::read(&fb_dst).unwrap(), b"fallback-payload");
        // Missing source cleans up the newly created empty `target`!
        let fb_clean = dir.path().join("fb_clean.dst");
        assert_eq!(
            crate::fs_publish::publish_file_create_new_fallback(&dir.path().join("missing.tmp"), &fb_clean)
                .unwrap_err()
                .code,
            ErrorCode::Io
        );
        assert!(!fb_clean.exists(), "fallback must remove partial destination on copy failure");

        // `atomic_publish_file_no_overwrite_with`: CrossesDevices falls back & succeeds (kills `false`),
        // while non-fallback I/O errors fail without falling back (kills `true`).
        let exdev_tmp = dir.path().join("exdev.tmp");
        let exdev_dst = dir.path().join("exdev.dst");
        fs::write(&exdev_tmp, b"exdev-ok").unwrap();
        crate::fs_publish::atomic_publish_file_no_overwrite_with(&exdev_tmp, &exdev_dst, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
        })
        .unwrap();
        assert_eq!(fs::read(&exdev_dst).unwrap(), b"exdev-ok");

        let no_fb_tmp = dir.path().join("nofb.tmp");
        let no_fb_dst = dir.path().join("nofb.dst");
        fs::write(&no_fb_tmp, b"must-not-publish").unwrap();
        assert_eq!(
            crate::fs_publish::atomic_publish_file_no_overwrite_with(&no_fb_tmp, &no_fb_dst, |_, _| {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            })
            .unwrap_err()
            .code,
            ErrorCode::Io
        );
        assert!(!no_fb_dst.exists(), "non-EXDEV hard_link error must not silently fall back");

        // Replacing an existing backup MUST clean up `.elmdb-backup-old-*` (kills `OldAsideCleanup::drop -> ()`).
        let live_dir = dir.path().join("live_db_0b");
        let live_db = Database::open(&live_dir, OpenOptions::default()).unwrap();
        let bak_dir = dir.path().join("bak_replace_0b");
        live_db.backup_into(&bak_dir, BackupInto::New).unwrap();
        live_db.backup_into(&bak_dir, BackupInto::Backups).unwrap();
        let stray_old = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().starts_with(".elmdb-backup-old-"));
        assert!(!stray_old, "atomic_publish_dir_replace must clean up .elmdb-backup-old-*");

        // `dump` refuses self/descendant target; `load` refuses overlapping or non-dir target; `backup_into` refuses regular file without leaking staging dir.
        assert_eq!(
            crate::dump::dump(&live_db, live_dir.join("inside.json")).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        let good_dump = dir.path().join("good_0b.json");
        crate::dump::dump(&live_db, &good_dump).unwrap();
        assert_eq!(crate::dump::load(&good_dump, dir.path()).unwrap_err().code, ErrorCode::InvalidArgument);
        let file_as_backup = dir.path().join("regular_file_target");
        fs::write(&file_as_backup, b"not a dir").unwrap();
        assert_eq!(crate::dump::load(&good_dump, &file_as_backup).unwrap_err().code, ErrorCode::AlreadyExists);
        assert_eq!(live_db.backup_into(&file_as_backup, BackupInto::New).unwrap_err().code, ErrorCode::AlreadyExists);
        let stray_tmp = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().starts_with(".elmdb-backup-tmp-"));
        assert!(!stray_tmp, "backup_into must validate target before creating .elmdb-backup-tmp-*");
        live_db.close().unwrap();
    }

    #[test]
    fn pr268_batch1_transact_map_full_grows_for_retry_and_cross_db_nested_locks_and_backup_unacked() {
        use std::collections::BTreeMap;

        use elmdb_wire::{CanonicalValue, WireOp};

        use crate::protocol::{FieldDefinition, FieldSpec, Schema, TypeDefinition};

        // 1. Item 1.4: `transact_scoped()` hitting `MDB_MAP_FULL` grows the map after aborting (without re-running
        //    the closure) so an immediate caller retry succeeds cleanly!
        let dir1 = tempfile::tempdir().unwrap();
        let db1 = Database::open(
            dir1.path(),
            OpenOptions { map_size: Some(128 * 1024), durability: DurabilityMode::Grouped, ..OpenOptions::default() },
        )
        .unwrap();
        let mut fields_def = BTreeMap::new();
        fields_def.insert("body".into(), FieldDefinition { kind: FieldSpec::String, optional: false, nullable: false });
        let mut types = BTreeMap::new();
        types.insert(
            "doc".into(),
            TypeDefinition {
                fields: fields_def,
                indexes: BTreeMap::new(),
                additional_fields: false,
                short_code: None,
                change_order: false,
                declared_by: None,
            },
        );
        let schema = Schema { dollar_schema: None, types, relations: BTreeMap::new() };
        db1.set_schema(&schema).unwrap();

        let _initial_map = db1.stats().unwrap().map_size_bytes;
        // Generate genuinely incompressible ASCII payloads (8 * 32 KiB = 256 KiB) so zstd blob compression
        // cannot shrink them and the first transact_scoped() deterministically hits MDB_MAP_FULL on 4/16/64 KiB pages.
        let payloads: Vec<String> = (0..8u64)
            .map(|i| {
                let mut s = String::with_capacity(32 * 1024);
                let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ (i.wrapping_add(1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
                for _ in 0..(32 * 1024) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    s.push((b'!' + (x % 93) as u8) as char);
                }
                s
            })
            .collect();
        let mut calls = 0usize;
        db1.transact_scoped(TransactOptions::default(), || {
            calls += 1;
            for (i, payload) in payloads.iter().enumerate() {
                db1.execute_batch(&[WireOp::Create {
                    type_name: "doc".into(),
                    external_id: Some(format!("doc_{i}")),
                    fields: vec![("body".into(), CanonicalValue::String(payload.clone()))],
                }])?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 1, "hardwood commits large batches without fixed LMDB map_size limits");
        assert!(db1.get_row("doc_7").unwrap().is_some());

        // 2. Item 1.8: Cross-DB nested read inside `db1.transact_scoped()` works in debug builds without lock-tracker panic!
        let dir2 = tempfile::tempdir().unwrap();
        let db2 = Database::open(dir2.path(), OpenOptions::default()).unwrap();
        db2.set_schema(&schema).unwrap();
        db2.execute_batch(&[WireOp::Create {
            type_name: "doc".into(),
            external_id: Some("other".into()),
            fields: vec![("body".into(), CanonicalValue::String("from_db2".into()))],
        }])
        .unwrap();

        let read_body = db1
            .transact_scoped(TransactOptions::default(), || {
                let fetched = db2.get_row("other")?.expect("db2 row visible inside db1.transact_scoped()");
                let text = match fetched.fields.get("body") {
                    Some(CanonicalValue::String(s)) => s.clone(),
                    other => panic!("unexpected value: {other:?}"),
                };
                db1.execute_batch(&[WireOp::Create {
                    type_name: "doc".into(),
                    external_id: Some("copied".into()),
                    fields: vec![("body".into(), CanonicalValue::String(text.clone()))],
                }])?;
                Ok(text)
            })
            .unwrap();
        assert_eq!(read_body, "from_db2");
        assert!(db1.get_row("copied").unwrap().is_some());

        // 3. Hardwood uses no `synced.v2` sidecar, and corrupting `data` header fails closed with `Corrupted`.
        let dir3 = tempfile::tempdir().unwrap();
        {
            let db3 = Database::open(
                dir3.path(),
                OpenOptions { durability: DurabilityMode::Grouped, ..OpenOptions::default() },
            )
            .unwrap();
            db3.set_schema(&schema).unwrap();
            db3.flush().unwrap();
            db3.close().unwrap();
        }
        assert!(!dir3.path().join(elmdb_storage::SYNC_SIDECAR_NAME).exists());
        let data_path = dir3.path().join("data");
        let mut data_bytes = fs::read(&data_path).unwrap();
        data_bytes[32] ^= 0xff;
        fs::write(&data_path, &data_bytes).unwrap();
        let err =
            Database::open(dir3.path(), OpenOptions { durability: DurabilityMode::Grouped, ..OpenOptions::default() })
                .err()
                .expect("corrupted hardwood data header must fail closed");
        assert_eq!(err.code, ErrorCode::Corrupted);
    }

    #[test]
    fn nested_transact_panic_aborts_savepoint_and_restores_outer_txn() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "Task": {
                    "fields": { "title": { "type": "string", "optional": true } }
                }
            }
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();

        db.transact_scoped(TransactOptions::default(), || {
            db.execute_batch(&[WireOp::Create {
                type_name: "Task".into(),
                external_id: Some("outer".into()),
                fields: vec![("title".into(), CanonicalValue::String("keep".into()))],
            }])?;
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = db.transact_scoped(TransactOptions::default(), || -> Result<()> {
                    db.execute_batch(&[WireOp::Create {
                        type_name: "Task".into(),
                        external_id: Some("inner".into()),
                        fields: vec![("title".into(), CanonicalValue::String("abort".into()))],
                    }])?;
                    panic!("inner savepoint panic");
                });
            }));
            assert!(caught.is_err());
            // Outer transaction must still commit cleanly after NestedGuard::drop aborted the inner savepoint.
            Ok(())
        })
        .unwrap();

        assert!(db.get_row("outer").unwrap().is_some());
        assert!(db.get_row("inner").unwrap().is_none(), "panicking nested transact must roll back its savepoint");
    }

    #[test]
    fn visit_primary_streams_entities_and_relations_and_enforces_contracts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Doc": { "fields": { "title": { "type": "string" } } } },
            "relations": { "refs": { "cardinality": "manyToMany" } }
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();
        db.execute_batch(&[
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
            WireOp::Link {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: "refs".into(),
                target: EntityTarget::ExternalId("d2".into()),
                weight: None,
                info: Some(CanonicalValue::String("payload".into())),
            },
        ])
        .unwrap();

        let mut entities = 0usize;
        let mut relations = 0usize;
        db.visit_primary(|rec| {
            match rec {
                PrimaryRecord::Entity(r) => {
                    assert!(r.id == "d1" || r.id == "d2");
                    entities += 1;
                }
                PrimaryRecord::Relation(e) => {
                    assert_eq!(e.kind_name, "refs");
                    relations += 1;
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!((entities, relations), (2, 1));

        // Propagates callback error immediately from both Entity and Relation callbacks.
        let err = db
            .visit_primary(|_| Err(ElmdbError::new(ErrorCode::Cancelled, "stop entity")))
            .expect_err("entity callback error must abort visit_primary");
        assert_eq!(err.code, ErrorCode::Cancelled);

        let rel_err = db
            .visit_primary(|rec| match rec {
                PrimaryRecord::Entity(_) => Ok(()),
                PrimaryRecord::Relation(_) => Err(ElmdbError::new(ErrorCode::Cancelled, "stop relation")),
            })
            .expect_err("relation callback error must abort visit_primary");
        assert_eq!(rel_err.code, ErrorCode::Cancelled);

        // Forbidden inside an active transact_scoped.
        let in_txn = db.transact_scoped(TransactOptions::default(), || db.visit_primary(|_| Ok(())));
        assert!(in_txn.is_err());

        // Forbidden after close().
        db.close().unwrap();
        assert_eq!(db.visit_primary(|_| Ok(())).unwrap_err().code, ErrorCode::Closed);
    }

    #[test]
    fn open_read_only_propagates_flag_to_lmdb_store_and_get_field_works_in_and_out_of_txn() {
        use elmdb_storage::KvStore;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "$schema": "https://elmdb.dev/schema/2.json",
            "types": {
                "Doc": {
                    "fields": { "title": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();
        db.execute_batch(&[WireOp::Create {
            type_name: "Doc".into(),
            external_id: Some("d1".into()),
            fields: vec![("title".into(), CanonicalValue::String("v1".into()))],
        }])
        .unwrap();
        assert_eq!(db.get_field("d1", "title").unwrap(), Some(CanonicalValue::String("v1".into())));
        assert_eq!(db.get_field("d1", "nonexistent").unwrap(), None);
        assert_eq!(db.get_field("missing", "title").unwrap(), None);

        // RYOW inside an active transaction sees uncommitted writes via `get_field`.
        db.transact_scoped(TransactOptions::default(), || {
            db.execute_batch(&[WireOp::Patch {
                target: EntityTarget::ExternalId("d1".into()),
                fields: vec![("title".into(), CanonicalValue::String("v2".into()))],
            }])?;
            assert_eq!(db.get_field("d1", "title")?, Some(CanonicalValue::String("v2".into())));
            Ok(())
        })
        .unwrap();
        assert_eq!(db.get_field("d1", "title").unwrap(), Some(CanonicalValue::String("v2".into())));
        db.flush().unwrap();
        db.close().unwrap();

        // Opening read-only must propagate `read_only: true` all the way to `LmdbStore`, not just `Database`.
        let ro = Database::open(dir.path(), OpenOptions { read_only: true, ..Default::default() }).unwrap();
        assert_eq!(ro.get_field("d1", "title").unwrap(), Some(CanonicalValue::String("v2".into())));
        {
            let eng = ro.enter_op().unwrap();
            let store = eng.gate().store();
            store.lock_map_read();
            assert!(
                store.begin_write(()).is_err(),
                "HardwoodKvStore opened with read_only: true must reject write transactions"
            );
        }
        ro.close().unwrap();
        assert_eq!(ro.get_field("d1", "title").unwrap_err().code, ErrorCode::Closed);
    }

    #[test]
    fn read_only_open_propagates_to_lmdb_store_and_backup_cleans_stray_dirs() {
        use elmdb_storage::KvStore;
        let dir = tempfile::tempdir().unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "Note": {
                    "fields": { "title": { "type": "string" } },
                    "indexes": {}
                }
            },
            "relations": {}
        }))
        .unwrap();

        {
            let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
            db.set_schema(&schema).unwrap();
            db.execute_batch(&[WireOp::Create {
                type_name: "Note".into(),
                external_id: Some("n1".into()),
                fields: vec![("title".into(), CanonicalValue::String("hello".into()))],
            }])
            .unwrap();
            db.close().unwrap();
        }

        // 1. `read_only: true` MUST propagate into `LmdbConfig` so the underlying `LmdbStore`
        //    itself is opened `MDB_RDONLY` and rejects direct `begin_write` calls.
        let ro_db = Database::open(dir.path(), OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        assert!(ro_db.get_row("n1").unwrap().is_some());
        {
            let eng = ro_db.enter_op().unwrap();
            let store = eng.gate().store();
            store.lock_map_read();
            assert!(
                store.begin_write(()).is_err(),
                "HardwoodKvStore opened with read_only: true must reject write transactions"
            );
        }
        ro_db.close().unwrap();

        // 2. Stray `.elmdb-backup-{tmp,old}-*` directories (both unlocked and lockless) are reclaimed
        //    on the next `backup_into`, while a locked in-flight run and unrelated directories survive.
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let bak_parent = tempfile::tempdir().unwrap();
        let stray_tmp = bak_parent.path().join(".elmdb-backup-tmp-999999-1");
        let stray_old = bak_parent.path().join(".elmdb-backup-old-999999-2");
        let stray_lock = bak_parent.path().join(".elmdb-backup-run-999999-1.lock");
        let keep_other = bak_parent.path().join("unrelated-dir");
        fs::create_dir(&stray_tmp).unwrap();
        fs::create_dir(&stray_old).unwrap();
        fs::write(&stray_lock, b"").unwrap();
        fs::create_dir(&keep_other).unwrap();

        let active_lock = crate::fs_publish::BackupRunLock::acquire(bak_parent.path(), 888_888, 7).unwrap();
        let active_tmp = bak_parent.path().join(".elmdb-backup-tmp-888888-7");
        fs::create_dir(&active_tmp).unwrap();

        let bak_target = bak_parent.path().join("live-bak");
        db.backup_into(&bak_target, BackupInto::New).unwrap();
        assert!(bak_target.join("data").exists());
        assert!(!stray_tmp.exists(), "stray -tmp- dir with unlocked lockfile must be cleaned up");
        assert!(!stray_old.exists(), "lockless stray -old- dir must be cleaned up");
        assert!(!stray_lock.exists(), "stale unlocked backup run lockfile must be cleaned up");
        assert!(active_tmp.exists(), "in-flight backup protected by held BackupRunLock must NOT be deleted");
        assert!(keep_other.exists(), "unrelated sibling directory must NOT be deleted");

        drop(active_lock);
        // Once the active run's lock is dropped (simulating a crash), the next replace cleans it up!
        db.backup_into(&bak_target, BackupInto::Backups).unwrap();
        assert!(!active_tmp.exists(), "previously active -tmp- dir must be cleaned up after lock release");
        db.close().unwrap();
    }

    #[test]
    fn adaptive_vec_drain_batch_scales_only_above_backpressure_threshold() {
        assert_eq!(adaptive_vec_drain_batch(0, 512), DEFAULT_DRAIN_BATCH);
        assert_eq!(adaptive_vec_drain_batch(PENDING_BACKPRESSURE_THRESHOLD, 512), DEFAULT_DRAIN_BATCH);
        assert_eq!(adaptive_vec_drain_batch(PENDING_BACKPRESSURE_THRESHOLD + 1, 512), 256);
        assert_eq!(adaptive_vec_drain_batch(PENDING_BACKPRESSURE_THRESHOLD + 1, 100), 100);
        assert_eq!(adaptive_vec_drain_batch(PENDING_BACKPRESSURE_THRESHOLD + 1, 10), DEFAULT_DRAIN_BATCH);
    }

    #[test]
    fn execute_coalesced_strict_batches_autogrows_on_mid_batch_map_full() {
        use crate::protocol::{FieldDefinition, FieldSpec, TypeDefinition};
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(
            dir.path(),
            OpenOptions { durability: DurabilityMode::Strict, map_size: Some(512 * 1024), ..OpenOptions::default() },
        )
        .unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("payload".into(), FieldDefinition { kind: FieldSpec::String, optional: false, nullable: false });
        let mut types = BTreeMap::new();
        types.insert("Bulk".into(), TypeDefinition { fields, indexes: BTreeMap::new(), ..Default::default() });
        db.set_schema(&Schema { dollar_schema: None, types, relations: BTreeMap::new() }).unwrap();

        let make_incompressible = |mut x: u64, len: usize| -> String {
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s.push((0x21u8 + ((x as u8) % 94)) as char);
            }
            s
        };
        let b0 = vec![WireOp::Create {
            type_name: "Bulk".into(),
            external_id: Some("b0".into()),
            fields: vec![("payload".into(), CanonicalValue::String(make_incompressible(0x1111_2222, 240 * 1024)))],
        }];
        let b1 = vec![WireOp::Create {
            type_name: "Bulk".into(),
            external_id: Some("b1".into()),
            fields: vec![("payload".into(), CanonicalValue::String(make_incompressible(0x3333_4444, 320 * 1024)))],
        }];

        let _initial_map = db.stats().unwrap().map_size_bytes;
        let outcomes = {
            let eng = db.enter_op().unwrap();
            let op = crate::diagnostics::Op::write(eng.gate().mode());
            db.execute_coalesced_strict_batches(&eng, vec![b0, b1], &op)
        };
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].is_ok(), "batch 0 failed: {:?}", outcomes[0]);
        assert!(outcomes[1].is_ok(), "batch 1 failed: {:?}", outcomes[1]);
        assert!(db.get_row("b0").unwrap().is_some());
        assert!(db.get_row("b1").unwrap().is_some());

        // Verify `move_deferred_to_solo` removes deferred indices from `active` and appends to `solo`.
        let mut active = vec![0, 1, 2];
        let mut solo = vec![9];
        move_deferred_to_solo(&mut active, &mut solo, vec![1]);
        assert_eq!(active, vec![0, 2]);
        assert_eq!(solo, vec![9, 1]);

        // Verify an invalid duplicate sibling coalesced alongside a valid batch and a MapFull-triggering
        // batch preserves its exact non-MapFull error while valid siblings auto-grow and commit.
        let dup_b = vec![WireOp::Create {
            type_name: "Bulk".into(),
            external_id: Some("b0".into()),
            fields: vec![("payload".into(), CanonicalValue::String("dup".into()))],
        }];
        let small_ok = vec![WireOp::Create {
            type_name: "Bulk".into(),
            external_id: Some("b_small".into()),
            fields: vec![("payload".into(), CanonicalValue::String("ok".into()))],
        }];
        let big_grow = vec![WireOp::Create {
            type_name: "Bulk".into(),
            external_id: Some("b_big".into()),
            fields: vec![("payload".into(), CanonicalValue::String(make_incompressible(0x5555_6666, 900 * 1024)))],
        }];
        let mix = {
            let eng = db.enter_op().unwrap();
            let op = crate::diagnostics::Op::write(eng.gate().mode());
            db.execute_coalesced_strict_batches(&eng, vec![dup_b, small_ok, big_grow], &op)
        };
        assert_eq!(mix.len(), 3);
        assert_eq!(mix[0].as_ref().unwrap_err().code, ErrorCode::EntityAlreadyExists);
        assert!(mix[1].is_ok(), "innocent small sibling must succeed: {:?}", mix[1]);
        assert!(mix[2].is_ok(), "large sibling must auto-grow and succeed: {:?}", mix[2]);
        db.close().unwrap();
    }

    #[test]
    fn grouped_sync_worker_signal_stop_join_shutdown_and_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(
            tmp.path(),
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::ZERO,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. `signal_stop()` + `join()` wakes a 60s sleeping worker promptly and clears `handle`.
        let w1 = GroupedSyncWorker::start(Arc::downgrade(&db.lifecycle), Duration::from_secs(60)).unwrap();
        let t0 = std::time::Instant::now();
        w1.signal_stop();
        w1.join();
        assert!(t0.elapsed() < Duration::from_secs(5), "signal_stop must wake sleeping worker immediately");
        assert!(w1.handle.lock().unwrap().is_none(), "join must take and join thread handle");

        // 2. `shutdown(true)` wakes and joins a 60s sleeping worker promptly.
        let w2 = GroupedSyncWorker::start(Arc::downgrade(&db.lifecycle), Duration::from_secs(60)).unwrap();
        let t1 = std::time::Instant::now();
        w2.shutdown(true);
        assert!(t1.elapsed() < Duration::from_secs(5), "shutdown(true) must wake and join worker");
        assert!(w2.handle.lock().unwrap().is_none());

        // 3. `Drop` wakes and joins a 60s sleeping worker promptly (verified via `Arc::strong_count` on `mu`).
        let w3 = GroupedSyncWorker::start(Arc::downgrade(&db.lifecycle), Duration::from_secs(60)).unwrap();
        let mu_probe = Arc::downgrade(&w3.mu);
        let t2 = std::time::Instant::now();
        drop(w3);
        assert!(t2.elapsed() < Duration::from_secs(5), "Drop must wake and join worker");
        assert_eq!(mu_probe.strong_count(), 0, "worker thread must have exited before Drop returned");

        db.close().unwrap();
    }

    #[test]
    fn stack3_is_stale_index_race_checks_code_and_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let eng = db.enter_op().unwrap();
        let epoch0 = eng.schema().epoch;
        let unk = ElmdbError::new(ErrorCode::UnknownIndex, "gone");
        let io = ElmdbError::new(ErrorCode::Io, "io");
        assert!(!is_stale_index_race(&eng, epoch0, &unk), "same epoch must NOT swallow UnknownIndex");
        assert!(is_stale_index_race(&eng, epoch0 + 1, &unk), "differing epoch with UnknownIndex is stale race");
        assert!(!is_stale_index_race(&eng, epoch0 + 1, &io), "non-UnknownIndex must NOT be swallowed");
        assert_eq!(ignore_stale_index_race(&eng, epoch0, Ok(7u32)).unwrap(), Some(7u32));
        assert_eq!(ignore_stale_index_race::<u32>(&eng, epoch0 + 1, Err(unk.clone())).unwrap(), None);
        assert_eq!(ignore_stale_index_race::<u32>(&eng, epoch0, Err(unk)).unwrap_err().code, ErrorCode::UnknownIndex);
        assert_eq!(ignore_stale_index_race::<u32>(&eng, epoch0 + 1, Err(io)).unwrap_err().code, ErrorCode::Io);
        drop(eng);
        db.close().unwrap();
    }

    #[test]
    fn stack4_observe_watch_clock_boundaries_and_batch_hookless_partition() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "Hooked": { "fields": { "x": { "type": "string" } }, "indexes": {} },
                "Plain": { "fields": { "x": { "type": "string" } }, "indexes": {} }
            },
            "relations": {}
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();

        // 1. `observe_watch_clock` exact forward + `MAX_BACKWARD_CLOCK_STEP_MS` boundary + outlier recovery:
        let base = 10_000_000u64;
        db.observe_watch_clock(base);
        assert_eq!(db.watch_clock_ms(), base);
        db.observe_watch_clock(base - MAX_BACKWARD_CLOCK_STEP_MS);
        assert_eq!(db.watch_clock_ms(), base, "exact MAX_BACKWARD_CLOCK_STEP_MS must stay monotonic");
        db.observe_watch_clock(base - MAX_BACKWARD_CLOCK_STEP_MS - 1);
        assert_eq!(
            db.watch_clock_ms(),
            base - MAX_BACKWARD_CLOCK_STEP_MS - 1,
            "beyond MAX_BACKWARD_CLOCK_STEP_MS must re-anchor"
        );
        db.observe_watch_clock(u64::MAX);
        assert_eq!(db.watch_clock_ms(), elmdb_invalidation::MAX_WATCH_NOW_MS);

        // 2. `batch_is_definitely_hookless` covers empty mask, TypeMask::all, non-matching Create,
        //    matching Create, and Patch (unknown TypeId -> conservative false):
        let compiled = db.schema().unwrap();
        let hooked_tid = compiled.type_by_name("Hooked").unwrap().id;
        let mut hmask = TypeMask::empty();
        hmask.insert(hooked_tid);
        let create_plain = vec![WireOp::Create {
            type_name: "Plain".into(),
            external_id: Some("p1".into()),
            fields: vec![("x".into(), CanonicalValue::String("a".into()))],
        }];
        let create_hooked = vec![WireOp::Create {
            type_name: "Hooked".into(),
            external_id: Some("h1".into()),
            fields: vec![("x".into(), CanonicalValue::String("a".into()))],
        }];
        let patch_any = vec![WireOp::Patch {
            target: EntityTarget::ExternalId("p1".into()),
            fields: vec![("x".into(), CanonicalValue::String("b".into()))],
        }];
        assert!(batch_is_definitely_hookless(&compiled, &create_hooked, &TypeMask::empty()));
        assert!(!batch_is_definitely_hookless(&compiled, &create_plain, &TypeMask::all()));
        assert!(batch_is_definitely_hookless(&compiled, &create_plain, &hmask));
        assert!(!batch_is_definitely_hookless(&compiled, &create_hooked, &hmask));
        assert!(!batch_is_definitely_hookless(&compiled, &patch_any, &hmask));

        // 3. `execute_coalesced_strict_batches` with 1 Plain + 1 Hooked batch routes both cleanly,
        //    and a non-MapFull error (AlreadyExists) in batch 0 MUST NOT trigger MapFull retry or fail sibling batch 1
        //    (kills `CoalescedStep::Err(err) if err.is_map_full() -> true` at line 1105!):
        let eng = db.enter_op().unwrap();
        let _hid = eng.register_before_commit(BeforeCommitHook { wants: hmask, callback: Arc::new(|_| Ok(())) });
        let op = crate::diagnostics::Op::write(DurabilityMode::Strict);
        let outcomes = db.execute_coalesced_strict_batches(&eng, vec![create_plain.clone(), create_hooked], &op);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].is_ok());
        assert!(outcomes[1].is_ok());

        let map_before = eng.gate().map_size();
        let create_plain2 = vec![WireOp::Create {
            type_name: "Plain".into(),
            external_id: Some("p2".into()),
            fields: vec![("x".into(), CanonicalValue::String("c".into()))],
        }];
        let mixed = db.execute_coalesced_strict_batches(&eng, vec![create_plain, create_plain2], &op);
        assert_eq!(mixed.len(), 2);
        assert_eq!(mixed[0].as_ref().unwrap_err().code, ErrorCode::EntityAlreadyExists);
        assert!(mixed[1].is_ok(), "sibling batch must commit cleanly despite batch 0 AlreadyExists");
        assert_eq!(eng.gate().map_size(), map_before, "non-MapFull batch error must not grow map");

        // 4. Host-hook fallback inside `execute_coalesced_strict_batches` MUST still isolate a
        //    panicking hook to its own batch so sibling callers succeed cleanly (never unwinding into GroupCommitQueue).
        let _host_id = db
            .register_host_before_commit(
                TypeMask::all(),
                Arc::new(|delta| {
                    if delta.entities.iter().any(|e| e.type_name == "Hooked") {
                        panic!("injected host hook panic");
                    }
                    Ok(None)
                }),
            )
            .unwrap();
        let create_hooked2 = vec![WireOp::Create {
            type_name: "Hooked".into(),
            external_id: Some("h2".into()),
            fields: vec![("x".into(), CanonicalValue::String("boom".into()))],
        }];
        let create_plain3 = vec![WireOp::Create {
            type_name: "Plain".into(),
            external_id: Some("p3".into()),
            fields: vec![("x".into(), CanonicalValue::String("safe".into()))],
        }];
        let host_outcomes = db.execute_coalesced_strict_batches(&eng, vec![create_hooked2, create_plain3], &op);
        assert_eq!(host_outcomes.len(), 2);
        assert_eq!(host_outcomes[0].as_ref().unwrap_err().code, ErrorCode::HookAborted);
        assert!(host_outcomes[1].is_ok(), "sibling batch must succeed when host hook panics on batch 0");

        drop(eng);
        db.close().unwrap();
    }

    #[test]
    fn stack5_strict_coalescing_routing_host_hook_fallback_and_commit_err_classification() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Exhaustive routing predicate check (`should_coalesce_strict_batch`):
        assert!(should_coalesce_strict_batch(DurabilityMode::Strict, false, true));
        assert!(!should_coalesce_strict_batch(DurabilityMode::Grouped, false, true));
        assert!(!should_coalesce_strict_batch(DurabilityMode::Unsafe, false, true));
        assert!(!should_coalesce_strict_batch(DurabilityMode::Strict, true, true));
        assert!(!should_coalesce_strict_batch(DurabilityMode::Strict, false, false));

        // 2. Commit error classification (`classify_coalesced_commit_result`):
        assert!(matches!(classify_coalesced_commit_result(Ok(1u32)), CoalescedCommitAction::Committed(1)));
        assert!(matches!(
            classify_coalesced_commit_result::<u32>(
                Err(elmdb_storage::StorageError::MapFull { map_size: 4096 }.into())
            ),
            CoalescedCommitAction::RetryMapFull(_)
        ));
        assert!(matches!(
            classify_coalesced_commit_result::<u32>(Err(ElmdbError::new(ErrorCode::StorageFull, "disk full"))),
            CoalescedCommitAction::Fail(_)
        ));
        assert!(matches!(
            classify_coalesced_commit_result::<u32>(Err(ElmdbError::new(ErrorCode::Io, "io"))),
            CoalescedCommitAction::Fail(_)
        ));

        // 3. Host hook registered while `execute_coalesced_strict_batches` runs multi-batch slice MUST
        //    fall back to `execute_batch_single` and fire the host hook for EVERY batch (kills `delete !` at 1015)!
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions { durability: DurabilityMode::Strict, ..Default::default() })
            .unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Item": { "fields": { "v": { "type": "string" } }, "indexes": {} } },
            "relations": {}
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hc = Arc::clone(&hook_calls);
        let hid = db
            .register_host_before_commit(
                TypeMask::all(),
                Arc::new(move |_snap| {
                    hc.fetch_add(1, Ordering::SeqCst);
                    Ok(None)
                }),
            )
            .unwrap();
        let eng = db.enter_op().unwrap();
        let op = crate::diagnostics::Op::write(DurabilityMode::Strict);
        let b0 = vec![WireOp::Create {
            type_name: "Item".into(),
            external_id: Some("i0".into()),
            fields: vec![("v".into(), CanonicalValue::String("a".into()))],
        }];
        let b1 = vec![WireOp::Create {
            type_name: "Item".into(),
            external_id: Some("i1".into()),
            fields: vec![("v".into(), CanonicalValue::String("b".into()))],
        }];
        let outcomes = db.execute_coalesced_strict_batches(&eng, vec![b0, b1], &op);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].is_ok());
        assert!(outcomes[1].is_ok());
        assert_eq!(hook_calls.load(Ordering::SeqCst), 2, "host hook must run for every batch");
        drop(eng);
        db.unregister_before_commit(hid);
        db.close().unwrap();

        // 4. `drain_vector_pending` + `compact_vector_index` exercise unknown-index rejection,
        //    pending drain without auto-compaction, and explicit shadow-slot compaction!
        let vdir = tempfile::tempdir().unwrap();
        let vdb = Database::open(vdir.path(), OpenOptions::default()).unwrap();
        let vschema: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "V": {
                    "fields": { "t": { "type": "string" } },
                    "indexes": {
                        "val_t": { "kind": "value", "fields": ["t"] },
                        "emb": { "kind": "vector", "fields": ["t"], "dims": 4, "quantization": "sq8" }
                    }
                }
            },
            "relations": {}
        }))
        .unwrap();
        vdb.set_schema(&vschema).unwrap();
        assert_eq!(vdb.drain_vector_pending("missing", 8).unwrap_err().code, ErrorCode::UnknownIndex);
        assert_eq!(vdb.drain_vector_pending("val_t", 8).unwrap_err().code, ErrorCode::UnknownIndex);
        assert_eq!(vdb.compact_vector_index("missing").unwrap_err().code, ErrorCode::UnknownIndex);
        assert_eq!(vdb.compact_vector_index("val_t").unwrap_err().code, ErrorCode::UnknownIndex);
        vdb.execute_batch(&[
            WireOp::Create {
                type_name: "V".into(),
                external_id: Some("v1".into()),
                fields: vec![("t".into(), CanonicalValue::String("a".into()))],
            },
            WireOp::Create {
                type_name: "V".into(),
                external_id: Some("v2".into()),
                fields: vec![("t".into(), CanonicalValue::String("b".into()))],
            },
        ])
        .unwrap();
        vdb.set_embeddings("emb", "v1", &[vec![1.0, 0.0, 0.0, 0.0]]).unwrap();
        vdb.set_embeddings("emb", "v2", &[vec![0.0, 1.0, 0.0, 0.0]]).unwrap();
        assert_eq!(vdb.drain_vector_pending("emb", 1).unwrap(), 1);
        assert_eq!(vdb.drain_vector_pending("emb", 10).unwrap(), 1);
        assert_eq!(vdb.drain_vector_pending("emb", 10).unwrap(), 0);
        // Destroy v1 to leave a tombstone, drain without compact, then compact explicitly.
        vdb.execute_batch(&[WireOp::Destroy { target: EntityTarget::ExternalId("v1".into()) }]).unwrap();
        let _ = vdb.drain_vector_pending("emb", 10).unwrap();
        vdb.compact_vector_index("emb").unwrap();
        let st = vdb.index_status().unwrap().into_iter().find(|s| s.name == "emb").unwrap();
        assert_eq!(st.tombstone_ratio, Some(0.0));
        vdb.close().unwrap();
    }

    #[test]
    fn drive_background_work_honors_rank_push_budget() {
        assert_eq!(rank_drain_budget(0), 1);
        assert_eq!(rank_drain_budget(1), 1);
        assert_eq!(rank_drain_budget(64), 64);
        assert_eq!(rank_drain_budget(10_000), 10_000);
        assert_eq!(rank_drain_budget(usize::MAX), rank::FLUSH_PUSH_BUDGET);

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions { durability: DurabilityMode::Unsafe, ..Default::default() })
            .unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "Doc": {
                    "fields": { "name": { "type": "string" } },
                    "indexes": { "r": { "kind": "rank", "relations": ["refs"], "weighted": false } }
                }
            },
            "relations": {
                "refs": { "cardinality": "manyToMany" }
            }
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();

        // Create 8 nodes in a ring so all 8 are initially dirty; `drive_background_work(1)` must
        // execute at most 1 push per call (requiring > 4 calls to converge, not converging in 1 call).
        let mut ops = Vec::new();
        for i in 0..8 {
            ops.push(WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("d{i}")),
                fields: vec![("name".into(), CanonicalValue::String(format!("d{i}")))],
            });
        }
        for i in 0..8 {
            ops.push(WireOp::Link {
                source: EntityTarget::ExternalId(format!("d{i}")),
                rel_kind: "refs".into(),
                target: EntityTarget::ExternalId(format!("d{}", (i + 1) % 8)),
                weight: None,
                info: None,
            });
        }
        db.execute_batch(&ops).unwrap();

        for step in 0..4 {
            assert!(
                db.drive_background_work(1).unwrap(),
                "drive_background_work(1) converged too early on step {step}; push budget floor was raised"
            );
        }
        // Now drain to convergence with a normal budget (64).
        let mut ticks = 0;
        while db.drive_background_work(64).unwrap() {
            ticks += 1;
            assert!(ticks < 64, "rank index failed to converge within 64 ticks");
        }
        assert!(ticks > 0);
        assert!(!db.drive_background_work(64).unwrap());
        db.close().unwrap();
    }

    #[cfg(not(loom))]
    #[test]
    fn hardwood_feed_cursors_elsewhere_replace_and_close_at_exit_contract() {
        use elmdb_hardwood::{CursorPassTarget, CursorPositionTarget, Seq};

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let schema_json = serde_json::json!({
            "types": {
                "Doc": {
                    "fields": { "title": { "type": "string" } },
                    "indexes": { "by_title": { "kind": "value", "fields": ["title"] } }
                }
            },
            "relations": {
                "refs": { "from": "Doc", "to": "Doc" }
            }
        });
        let schema: Schema = serde_json::from_value(schema_json).unwrap();
        db.set_schema(&schema).unwrap();

        // 1. Feed entries across create, update, link/unlink (living endpoint), and destroy (destroyed endpoint skipped).
        let r1 = db
            .execute_batch(&[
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
            ])
            .unwrap();
        let c1 = db.changed_since(&["Doc"], &ChangedPosition::at(Seq::NONE), 64).unwrap();
        assert_eq!(c1.ids, vec!["d1", "d2"]);
        assert!(c1.destroyed.is_empty());
        assert!(c1.done);

        // Link d1 -> d2 touches both living endpoints; destroy d2 + unlink records d2 destroyed and d1 living.
        db.execute_batch(&[WireOp::Link {
            source: EntityTarget::ExternalId("d1".into()),
            rel_kind: "refs".into(),
            target: EntityTarget::ExternalId("d2".into()),
            weight: None,
            info: None,
        }])
        .unwrap();
        let c2 = db.changed_since(&["Doc"], &c1.next, 64).unwrap();
        assert_eq!(c2.ids, vec!["d1", "d2"]);

        db.execute_batch(&[WireOp::Destroy { target: EntityTarget::ExternalId("d2".into()) }]).unwrap();
        let c3 = db.changed_since(&["Doc"], &c2.next, 64).unwrap();
        assert_eq!(c3.ids, vec!["d1"]);
        assert_eq!(c3.destroyed, vec!["d2"]);

        // 2. Durability queries + wait_durable_async settle.
        assert_eq!(db.durable(r1.commit_seq).unwrap(), Durability::Durable);
        let (tx_d, rx_d) = std::sync::mpsc::channel();
        db.wait_durable_async(
            r1.commit_seq,
            Box::new(move |res| {
                let _ = tx_d.send(res);
            }),
        );
        assert!(matches!(
            rx_d.recv().unwrap().unwrap(),
            elmdb_hardwood::WaitDurableOutcome::Durable { durable_seq }
                if elmdb_hardwood::seq_to_u64(durable_seq) >= r1.commit_seq
        ));

        // 3. Cursors: read_cursor, advance_cursor (error outside txn, RYOW inside txn, prune), reset_cursor (in-txn & standalone).
        assert!(db.read_cursor("idx").unwrap().is_none());
        assert!(!db.reset_cursor("idx").unwrap());
        let spec = CursorAdvanceSpec {
            position: CursorPositionTarget::Concrete(c3.next.clone()),
            pass: CursorPassTarget::None,
            version: 1,
        };
        assert_eq!(db.advance_cursor("idx", None, &spec).unwrap_err().code, ErrorCode::InvalidArgument);

        db.transact_scoped(TransactOptions::default(), || {
            // Inside txn: changed_since bounded at read_seq, read_cursor RYOW, advance_cursor + reset_cursor.
            let in_tx_changes = db.changed_since(&["Doc"], &ChangedPosition::at(Seq::NONE), 64)?;
            assert!(in_tx_changes.ids.contains(&"d1".to_owned()));
            let cur = db.advance_cursor("idx", None, &spec)?;
            assert_eq!(cur.version, 1);
            assert_eq!(db.read_cursor("idx")?.unwrap().rev, cur.rev);
            assert!(!db.reset_cursor("missing_cursor")?);
            Ok(())
        })
        .unwrap();
        assert!(db.read_cursor("idx").unwrap().is_some());

        db.transact_scoped(TransactOptions::default(), || {
            assert!(db.reset_cursor("idx")?);
            assert!(db.read_cursor("idx")?.is_none());
            Ok(())
        })
        .unwrap();
        assert!(db.read_cursor("idx").unwrap().is_none());

        db.transact_scoped(TransactOptions::default(), || {
            db.advance_cursor("idx2", None, &spec)?;
            Ok(())
        })
        .unwrap();
        assert!(db.reset_cursor("idx2").unwrap());
        assert!(!db.reset_cursor("idx2").unwrap());

        // 4. External change listener + changed_elsewhere + replace_with / clear / reset / replaced_elsewhere / adopt_replacement.
        let db2 = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let hits = Arc::new(StdAtomicU64::new(0));
        let hits_cb = Arc::clone(&hits);
        let listener_id = db2
            .on_found_elsewhere(Arc::new(move |_| {
                hits_cb.fetch_add(1, Ordering::SeqCst);
            }))
            .unwrap();
        assert!(!db2.changed_elsewhere().unwrap());
        db.execute_batch(&[WireOp::Patch {
            target: EntityTarget::ExternalId("d1".into()),
            fields: vec![("title".into(), CanonicalValue::String("updated".into()))],
        }])
        .unwrap();
        assert!(db2.changed_elsewhere().unwrap());
        assert!(!db2.changed_elsewhere().unwrap());
        assert!(db2.off_found_elsewhere(listener_id));
        assert!(!db2.off_found_elsewhere(listener_id));

        assert_eq!(db2.replaced_elsewhere().unwrap(), None);
        db.reset().unwrap();
        let epoch = db2.replaced_elsewhere().unwrap().expect("reset bumps replacement epoch");
        assert!(!db2.adopt_replacement(epoch + 99).unwrap());
        assert!(db2.adopt_replacement(epoch).unwrap());
        assert_eq!(db2.replaced_elsewhere().unwrap(), None);

        let src_dir = tempfile::tempdir().unwrap();
        let src_db = Database::open(src_dir.path(), OpenOptions::default()).unwrap();
        src_db.set_schema(&schema).unwrap();
        src_db
            .execute_batch(&[WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("from_src".into()),
                fields: vec![("title".into(), CanonicalValue::String("src".into()))],
            }])
            .unwrap();
        src_db.close().unwrap();
        db.replace_with(src_dir.path()).unwrap();
        assert!(db.get_row("from_src").unwrap().is_some());
        // Multi-chunk value index rebuild (exact 512 entities = 2 chunks of 256) verifies
        // `swap_index_slot_chunked` executes via the chunked path (1 reserve + 2 chunks = 3 commits,
        // not the 7-commit contended fallback or 4-commit off-by-one `>=` loop) and leaves `check()` clean.
        let bulk: Vec<WireOp> = (0..511)
            .map(|i| WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("bulk-{i:03}")),
                fields: vec![("title".into(), CanonicalValue::String(format!("t-{i:03}")))],
            })
            .collect();
        db.execute_batch(&bulk).unwrap();
        let seq_before_rebuild = elmdb_hardwood::seq_to_u64(db.store.committed().unwrap());
        db.rebuild(Some("by_title")).unwrap();
        let seq_after_rebuild = elmdb_hardwood::seq_to_u64(db.store.committed().unwrap());
        assert_eq!(
            seq_after_rebuild - seq_before_rebuild,
            3,
            "512-entity chunked rebuild must take 1 reserve + 2 chunk commits (not fallback or off-by-one)",
        );
        let chk = db.check(Some("by_title")).unwrap();
        assert!(chk.clean, "multi-chunk rebuild must leave index clean: {:?}", chk.mismatches);
        db2.close().unwrap();

        // 5. `wait_durable_async` after close reports Closed, and `close()` vs `close_at_exit()`
        //    distinguish `propagate_sync_err`: when the actor thread is already stopped, `close()`
        //    goes through `eng.sync()` and errors, while `close_at_exit()` falls back to direct sync.
        db.close().unwrap();
        let (tx_c, rx_c) = std::sync::mpsc::channel();
        db.wait_durable_async(
            0,
            Box::new(move |res| {
                let _ = tx_c.send(res);
            }),
        );
        assert!(matches!(rx_c.recv().unwrap(), Err(HardwoodError::Closed)));

        let dir_close = tempfile::tempdir().unwrap();
        let db_err =
            Database::open(dir_close.path(), OpenOptions { durability: DurabilityMode::Grouped, ..Default::default() })
                .unwrap();
        db_err.store.close_with_timeout(None);
        assert!(db_err.close().is_err(), "close() must propagate eng.sync() failure when actor is closed");

        let dir_exit = tempfile::tempdir().unwrap();
        let db_exit =
            Database::open(dir_exit.path(), OpenOptions { durability: DurabilityMode::Grouped, ..Default::default() })
                .unwrap();
        db_exit.store.close_with_timeout(None);
        db_exit
            .close_at_exit(Duration::from_millis(500))
            .expect("close_at_exit() must use sync_at_exit fallback when actor is closed");

        // `close_at_exit()` swallows its own return error (`propagate_sync_err == false`) while
        // recording the sync outcome for subsequent `close()` callers: on `Grouped` it must invoke
        // `sync_at_exit` (recording an error when the closed actor's directory is gone), while on
        // `Unsafe` it must skip `sync_at_exit` (recording `Ok(())`).
        let dir_grouped_gone = tempfile::tempdir().unwrap();
        let db_grouped_gone = Database::open(
            dir_grouped_gone.path(),
            OpenOptions { durability: DurabilityMode::Grouped, ..Default::default() },
        )
        .unwrap();
        db_grouped_gone.store.close_with_timeout(None);
        std::fs::remove_dir_all(dir_grouped_gone.path()).unwrap();
        db_grouped_gone.close_at_exit(Duration::from_millis(500)).unwrap();
        assert!(
            db_grouped_gone.close().is_err(),
            "close_at_exit() on Grouped mode must invoke sync_at_exit and record its error",
        );

        let dir_unsafe_gone = tempfile::tempdir().unwrap();
        let db_unsafe_gone = Database::open(
            dir_unsafe_gone.path(),
            OpenOptions { durability: DurabilityMode::Unsafe, ..Default::default() },
        )
        .unwrap();
        db_unsafe_gone.store.close_with_timeout(None);
        std::fs::remove_dir_all(dir_unsafe_gone.path()).unwrap();
        db_unsafe_gone.close_at_exit(Duration::from_millis(500)).unwrap();
        db_unsafe_gone.close().expect("close_at_exit() on Unsafe mode must skip sync_at_exit");
    }

    #[test]
    fn read_view_read_cursor_nested_scope_guard_and_retry_boundary() {
        // 1. `ReadView::read_cursor` returns stored cursor value inside `read_scoped`.
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions { durability: DurabilityMode::Unsafe, ..Default::default() })
            .unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Note": { "fields": { "t": { "type": "string" } } } },
            "relations": { "LINKS": { "endpoints": [{ "source": "Note", "target": "Note" }] } }
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("n1".into()),
            fields: vec![("t".into(), CanonicalValue::String("hi".into()))],
        }])
        .unwrap();
        let pos = db.last_commit().unwrap();
        let stored = db
            .transact_scoped(TransactOptions::default(), || {
                db.advance_cursor(
                    "proj/test",
                    None,
                    &CursorAdvanceSpec {
                        position: elmdb_hardwood::CursorPositionTarget::Concrete(ChangedPosition::at(
                            js_safe_to_seq(pos).unwrap(),
                        )),
                        pass: elmdb_hardwood::CursorPassTarget::None,
                        version: 7,
                    },
                )
            })
            .unwrap();
        let cursor = db.read_scoped(|view| view.read_cursor("proj/test")).unwrap();
        assert_eq!(cursor, Some(stored));
        let missing = db.read_scoped(|view| view.read_cursor("proj/absent")).unwrap();
        assert!(missing.is_none());

        // 2. Nested `ReadScopeGuard::drop` must keep the outer scope registered when inner drops
        // (kills `if *count == 0` -> `if *count != 0` mutant in `ReadScopeGuard::drop`).
        db.read_scoped(|_| {
            db.read_scoped(|_| Ok(()))?;
            // Outer read_scoped is STILL active here: writes must still be refused!
            let err = db
                .execute_batch(&[WireOp::Create {
                    type_name: "Note".into(),
                    external_id: Some("n2".into()),
                    fields: vec![("t".into(), CanonicalValue::String("blocked".into()))],
                }])
                .expect_err("write must still be refused after inner nested read_scoped drops");
            assert_eq!(err.code, ErrorCode::ReadOnly);
            Ok(())
        })
        .unwrap();
        // After outer read_scoped drops, writes succeed again.
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("n2".into()),
            fields: vec![("t".into(), CanonicalValue::String("ok".into()))],
        }])
        .unwrap();

        // 3. `retry_on_snapshot_expired` executes at most `MAX_SNAPSHOT_EXPIRED_RETRIES + 1` attempts
        // (kills `attempt < MAX_SNAPSHOT_EXPIRED_RETRIES` -> `<=`, `&& -> ||`, and `+= -> *=` mutants).
        let mut always_fail_calls = 0usize;
        let err = retry_on_snapshot_expired::<()>(|| {
            always_fail_calls += 1;
            assert!(
                always_fail_calls <= MAX_SNAPSHOT_EXPIRED_RETRIES + 2,
                "retry_on_snapshot_expired entered an infinite retry loop"
            );
            Err(ElmdbError::new(ErrorCode::SnapshotExpired, "expired"))
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::SnapshotExpired);
        assert_eq!(
            always_fail_calls,
            MAX_SNAPSHOT_EXPIRED_RETRIES + 1,
            "must run initial attempt + exact MAX_SNAPSHOT_EXPIRED_RETRIES retries"
        );

        let mut non_expired_calls = 0usize;
        let non_exp_err = retry_on_snapshot_expired::<()>(|| {
            non_expired_calls += 1;
            assert!(non_expired_calls <= 2, "must not retry non-SnapshotExpired errors");
            Err(ElmdbError::new(ErrorCode::InvalidArgument, "bad arg"))
        })
        .unwrap_err();
        assert_eq!(non_exp_err.code, ErrorCode::InvalidArgument);
        assert_eq!(non_expired_calls, 1);

        let mut succeed_on_last_calls = 0usize;
        let ok = retry_on_snapshot_expired(|| {
            succeed_on_last_calls += 1;
            if succeed_on_last_calls <= MAX_SNAPSHOT_EXPIRED_RETRIES {
                Err(ElmdbError::new(ErrorCode::SnapshotExpired, "expired"))
            } else {
                Ok(99u64)
            }
        })
        .unwrap();
        assert_eq!(ok, 99);
        assert_eq!(succeed_on_last_calls, MAX_SNAPSHOT_EXPIRED_RETRIES + 1);

        // 4. Exhaustive `ReadView` coverage (both Direct and Active txn), `next_counter_bounded`,
        // `apply_schema_change` cache clear, `is_read_seq_durable`, and `close_inner`.
        db.execute_batch(&[WireOp::Link {
            rel_kind: "LINKS".into(),
            source: EntityTarget::ExternalId("n1".into()),
            target: EntityTarget::ExternalId("n2".into()),
            weight: None,
            info: None,
        }])
        .unwrap();
        assert_eq!(db.next_counter_bounded("c1", 10).unwrap(), 1);
        assert_eq!(db.next_counter_bounded("c1", 10).unwrap(), 2);

        let q = crate::QuerySpec {
            source: crate::QuerySource::Type { type_name: "Note".into(), include_trashed: false },
            steps: vec![],
            terminal: Some(crate::QueryTerminal::Count),
            explain: false,
        };
        let assert_read_view = |v: &ReadView<'_, '_>| -> Result<()> {
            assert!(v.schema().type_by_name("Note").is_some());
            assert!(v.read_seq() > 0);
            assert!(v.get_row("n1")?.is_some());
            assert!(v.get_row("missing")?.is_none());
            assert!(v.get_row_resolved("n1")?.is_some());
            assert!(v.get_canonical_row_resolved("n1")?.is_some());
            assert_eq!(v.get_field("n1", "t")?, Some(CanonicalValue::String("hi".into())));
            assert_eq!(v.get_edges("n1", Some("LINKS"), EdgeDir::Out)?.len(), 1);
            assert_eq!(v.get_edges("n2", Some("LINKS"), EdgeDir::In)?.len(), 1);
            assert_eq!(v.get_edges("n1", Some("LINKS"), EdgeDir::Both)?.len(), 1);
            assert_eq!(v.get_edges_resolved("n1", Some("LINKS"), EdgeDir::Out)?.len(), 1);
            assert_eq!(v.get_canonical_edges_resolved("n1", Some("LINKS"), EdgeDir::Out)?.len(), 1);
            assert_eq!(
                v.get_canonical_edges_resolved_filtered("n1", Some("LINKS"), EdgeDir::Out, Some("n2"))?.len(),
                1
            );
            assert!(v.get_canonical_edges_resolved_filtered("n1", Some("LINKS"), EdgeDir::Out, Some("n1"))?.is_empty());
            assert_eq!(v.get_counter("c1")?, 2);
            assert_eq!(v.list_counters()?.get("c1"), Some(&2));
            assert!(!v.changed_since(&["Note"], &ChangedPosition::at(elmdb_hardwood::Seq::NONE), 10)?.ids.is_empty());
            assert!(v.read_cursor("proj/test")?.is_some());
            let plan = compile_query_spec(v.schema(), &q, &mut |_: &str| Ok(None))?;
            let out = v.execute_query(&plan, ExecBudgets::default())?;
            assert!(matches!(out.result, elmdb_query::QueryResult::Count(2)));
            let ans = v.execute_query_spec(&q, ExecBudgets::default())?;
            assert!(matches!(ans.body, crate::QueryAnswerBody::Count { count: 2 }));
            Ok(())
        };
        db.read_scoped(assert_read_view).unwrap();
        db.transact_scoped(TransactOptions::default(), || db.read_scoped(assert_read_view)).unwrap();

        // Populate query plan cache, then apply a real schema change (epoch bumps) and confirm
        // cache clears.
        let _ = db.execute_query_spec(&q, ExecBudgets::default()).unwrap();
        assert!(db.query_engine.cache_stats().entries >= 1);
        let schema2: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Note": { "fields": { "t": { "type": "string" }, "extra": { "type": "string", "optional": true } } } },
            "relations": { "LINKS": { "endpoints": [{ "source": "Note", "target": "Note" }] } }
        }))
        .unwrap();
        db.set_schema(&schema2).unwrap();
        assert_eq!(db.query_engine.cache_stats().entries, 0, "schema epoch change must clear plan cache");

        // `is_read_seq_durable`: Strict DB is durable immediately after commit, Grouped (no timer) is not.
        let dir_safe = tempfile::tempdir().unwrap();
        let db_safe = Database::open(
            dir_safe.path(),
            OpenOptions { durability: DurabilityMode::Strict, ..OpenOptions::default() },
        )
        .unwrap();
        assert!(db_safe.is_read_seq_durable(0).unwrap());
        db_safe.set_schema(&schema).unwrap();
        let safe_seq = db_safe.last_commit().unwrap();
        assert!(safe_seq > 0);
        assert!(db_safe.is_read_seq_durable(safe_seq).unwrap());
        db_safe.close().unwrap();

        let dir_grp = tempfile::tempdir().unwrap();
        let db_grp = Database::open(
            dir_grp.path(),
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::ZERO,
                ..OpenOptions::default()
            },
        )
        .unwrap();
        assert!(db_grp.is_read_seq_durable(0).unwrap());
        assert_eq!(db_grp.durability_worker_sync_count(), 0);
        db_grp.set_schema(&schema).unwrap();
        let grp_seq = db_grp.last_commit().unwrap();
        assert!(grp_seq > 0);
        assert!(!db_grp.is_read_seq_durable(grp_seq).unwrap());
        let wait_seq = |seq: u64| {
            let (tx, rx) = std::sync::mpsc::channel();
            db_grp.wait_durable_async(
                seq,
                Box::new(move |res| {
                    let _ = tx.send(res);
                }),
            );
            rx.recv().unwrap().unwrap()
        };
        let out1 = wait_seq(grp_seq);
        assert!(matches!(out1, elmdb_hardwood::WaitDurableOutcome::Durable { .. }));
        assert_eq!(db_grp.durability_worker_sync_count(), 1);
        db_grp
            .execute_batch(&[WireOp::Create {
                type_name: "Note".into(),
                external_id: Some("g1".into()),
                fields: vec![("t".into(), CanonicalValue::String("v1".into()))],
            }])
            .unwrap();
        let grp_seq2 = db_grp.last_commit().unwrap();
        let out2 = wait_seq(grp_seq2);
        assert!(matches!(out2, elmdb_hardwood::WaitDurableOutcome::Durable { .. }));
        assert_eq!(db_grp.durability_worker_sync_count(), 2);
        db_grp.close().unwrap();

        // `close()` inside `read_scoped` is rejected with `ReadOnly`; outside it closes the handle.
        db.read_scoped(|_| {
            assert_eq!(db.close().unwrap_err().code, ErrorCode::ReadOnly);
            Ok(())
        })
        .unwrap();
        db.close().unwrap();
        assert_eq!(db.get_row("n1").unwrap_err().code, ErrorCode::Closed);
    }

    #[test]
    fn stage1a_drop_closes_unclosed_database_and_owner_thread_override_enables_zero_hop_read() {
        let dir = tempfile::tempdir().unwrap();
        let main_tid = std::thread::current().id();
        let path = dir.path().to_path_buf();
        // Open on a background thread with `owner_thread: Some(main_tid)` (simulating `openAsync`).
        let db = std::thread::spawn(move || {
            Database::open(
                &path,
                OpenOptions {
                    durability: DurabilityMode::Grouped,
                    owner_thread: Some(main_tid),
                    ..OpenOptions::default()
                },
            )
            .unwrap()
        })
        .join()
        .unwrap();

        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Note": { "fields": { "t": { "type": "string" } } } },
            "relations": {}
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("d1".into()),
            fields: vec![("t".into(), CanonicalValue::String("dropped".into()))],
        }])
        .unwrap();

        // Nested `read_scoped` + `last_commit` on main thread works without actor re-entrancy failure.
        let (title, head) = db
            .read_scoped(|v| {
                let row = v.get_row("d1")?.expect("d1");
                let head = db.last_commit()?;
                Ok((row.fields.get("t").cloned(), head))
            })
            .unwrap();
        assert_eq!(title, Some(CanonicalValue::String("dropped".into())));
        assert!(head > 0);

        // Intentionally drop WITHOUT calling `db.close()`: `Drop` must mark lifecycle closed and
        // sync/close cleanly so a subsequent open sees the committed data without leaking the actor thread.
        let lc = Arc::clone(&db.lifecycle);
        assert!(!lc.closed.load(Ordering::SeqCst));
        drop(db);
        assert!(lc.closed.load(Ordering::SeqCst), "Database::Drop must close lifecycle");

        let reopened = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let row = reopened.get_row("d1").unwrap().expect("d1 persisted across Drop");
        assert_eq!(row.fields.get("t"), Some(&CanonicalValue::String("dropped".into())));
        reopened.close().unwrap();
    }

    #[test]
    fn stage1a_close_at_exit_drain_timeout_still_closes_store_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(
            dir.path(),
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::from_secs(60),
                ..OpenOptions::default()
            },
        )
        .unwrap();
        // Hold a LifecycleGuard so `close_at_exit` hits drain timeout (`on_drained_close` skipped).
        let held = db.lifecycle.enter_op().unwrap();
        db.close_at_exit(Duration::from_millis(20)).unwrap();
        // Store must ALREADY be closed so pending `waitDurable` settles with `Closed` and Drop never hangs.
        assert!(matches!(db.store.committed(), Err(elmdb_hardwood::HardwoodError::Closed)));
        drop(held);
        drop(db);
    }

    #[test]
    fn stage1b_transact_holds_kept_recovery_lost_commit_zero_write_and_nested() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(
            dir.path(),
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::ZERO,
                ..OpenOptions::default()
            },
        )
        .unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Note": { "fields": { "t": { "type": "string" } } } },
            "relations": {}
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();

        // Commit S1 durably.
        let r1 = db
            .transact_scoped_receipt(TransactOptions::default(), || {
                db.execute_batch(&[WireOp::Create {
                    type_name: "Note".into(),
                    external_id: Some("n1".into()),
                    fields: vec![("t".into(), CanonicalValue::String("kept".into()))],
                }])
            })
            .unwrap();
        let s1 = r1.seq.expect("s1 committed");
        db.sync().unwrap();

        // Snapshot on-disk files with S1 durable, before S2.
        let crash_dir = tempfile::tempdir().unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == "data" || name_str.starts_with("journal-") {
                std::fs::copy(entry.path(), crash_dir.path().join(&name)).unwrap();
            }
        }

        // Commit S2 on live DB (not present in crash_dir).
        let r2 = db
            .transact_scoped_receipt(TransactOptions::default(), || {
                db.execute_batch(&[WireOp::Create {
                    type_name: "Note".into(),
                    external_id: Some("n2".into()),
                    fields: vec![("t".into(), CanonicalValue::String("lost".into()))],
                }])
            })
            .unwrap();
        let s2 = r2.seq.expect("s2 committed");

        // Nested transaction with `holds` is rejected with InvalidArgument.
        let nested_err = db
            .transact_scoped(TransactOptions::default(), || {
                db.transact_scoped(TransactOptions { holds: Some(s2), ..TransactOptions::default() }, || Ok(()))
            })
            .unwrap_err();
        assert_eq!(nested_err.code, ErrorCode::InvalidArgument);

        // Zero-write transaction with `holds: Some(s2)` succeeds, returns `seq: None`, and does NOT advance `last_commit`.
        let head_before = db.last_commit().unwrap();
        let ro_holds = db
            .transact_scoped_receipt(TransactOptions { holds: Some(s2), ..TransactOptions::default() }, || {
                db.get_row("n2")
            })
            .unwrap();
        assert!(ro_holds.seq.is_none());
        assert_eq!(ro_holds.read_seq, head_before);
        assert_eq!(db.last_commit().unwrap(), head_before);

        // Out-of-range `holds: Some(u64::MAX)` returns `InvalidArgument` (consistent with `durable()` / `wait_durable_async()`).
        let bad_seq_err = db
            .transact_scoped_receipt(TransactOptions { holds: Some(u64::MAX), ..TransactOptions::default() }, || Ok(()))
            .unwrap_err();
        assert_eq!(bad_seq_err.code, ErrorCode::InvalidArgument);

        // `holds: Some(0)` (Seq::NONE) always passes.
        let zero_holds = db
            .transact_scoped_receipt(TransactOptions { holds: Some(0), ..TransactOptions::default() }, || Ok(7u32))
            .unwrap();
        assert_eq!(zero_holds.value, 7);
        assert!(zero_holds.seq.is_none());

        // `holds` on a `read_only: true` DB handle returns `ReadOnly`.
        let ro_db = Database::open(dir.path(), OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        let ro_err = ro_db
            .transact_scoped(TransactOptions { holds: Some(s1), ..TransactOptions::default() }, || Ok(()))
            .unwrap_err();
        assert_eq!(ro_err.code, ErrorCode::ReadOnly);
        ro_db.close().unwrap();
        db.close().unwrap();

        // Inject torn journal tail past S1 in `crash_dir` and reopen -> real hardwood recovery bumps epoch!
        let seg = std::fs::read_dir(crash_dir.path())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("journal-")))
            .expect("journal segment");
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&seg).unwrap();
            f.seek(SeekFrom::Start(4 * 4096)).unwrap();
            f.write_all(&[0xAA; 2 * 4096]).unwrap();
            f.sync_all().unwrap();
        }
        let rec = Database::open(
            crash_dir.path(),
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::ZERO,
                ..OpenOptions::default()
            },
        )
        .unwrap();
        assert!(rec.open_report().restored.is_some(), "crash_dir must report restored");

        // Lost commit S2 is refused BEFORE callback runs with `ErrorCode::DurabilityLost` and zero writes.
        let mut called = false;
        let lost_err = rec
            .transact_scoped_receipt(TransactOptions { holds: Some(s2), ..TransactOptions::default() }, || {
                called = true;
                rec.execute_batch(&[WireOp::Create {
                    type_name: "Note".into(),
                    external_id: Some("should-not-exist".into()),
                    fields: vec![("t".into(), CanonicalValue::String("bad".into()))],
                }])
            })
            .unwrap_err();
        assert_eq!(lost_err.code, ErrorCode::DurabilityLost);
        assert!(!called, "callback must NOT run when holds check fails");
        assert!(rec.get_row("should-not-exist").unwrap().is_none());

        // Kept commit S1 SUCCEEDS across recovery epoch bump and commits cleanly!
        let kept_res = rec
            .transact_scoped_receipt(TransactOptions { holds: Some(s1), ..TransactOptions::default() }, || {
                let in_cb_head = rec.last_commit()?;
                rec.execute_batch(&[WireOp::Create {
                    type_name: "Note".into(),
                    external_id: Some("n3".into()),
                    fields: vec![("t".into(), CanonicalValue::String("after-recovery".into()))],
                }])?;
                Ok(in_cb_head)
            })
            .unwrap();
        assert!(
            u64_to_seq(kept_res.value).epoch() > u64_to_seq(s1).epoch(),
            "last_commit() inside callback must already reflect the new recovery epoch (got {}, s1={})",
            kept_res.value,
            s1
        );
        assert!(kept_res.seq.expect("n3 committed") > kept_res.value);
        assert!(rec.get_row("n3").unwrap().is_some());
        rec.close().unwrap();
    }

    #[test]
    fn stage1c_clear_and_replace_with_reset_watch_clocks_and_accept_subsequent_commits() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Note": { "fields": { "t": { "type": "string" } } } },
            "relations": {}
        }))
        .unwrap();
        db.set_schema(&schema).unwrap();

        // Advance `commit_seq` several times before registering a live watch.
        for i in 0..5 {
            db.execute_batch(&[WireOp::Create {
                type_name: "Note".into(),
                external_id: Some(format!("n{i}")),
                fields: vec![("t".into(), CanonicalValue::String(format!("v{i}")))],
            }])
            .unwrap();
        }
        use crate::QueryAnswerBody;
        let spec: QuerySpec = serde_json::from_value(serde_json::json!({
            "source": { "kind": "type", "typeName": "Note" },
            "terminal": { "kind": "count" }
        }))
        .unwrap();
        let policy = WatchPolicy { min_gap_ms: 0, ..WatchPolicy::default() };
        let (wid, init_ans) = db.register_query_watch(&spec, policy, 100).unwrap();
        assert!(matches!(init_ans.body, QueryAnswerBody::Count { count: 5 }));
        assert!(db.watches_settled());

        // 1. `clear()` resets engine state and re-anchors hub clocks to the post-clear commit_seq:
        //    watch becomes dirty, reruns cleanly, settles with count 0, and receives the very next
        //    commit without dropping it!
        db.clear().unwrap();
        let post_clear_seq = db.last_commit().unwrap();
        assert_eq!(db.hub.stats().latest_seq, post_clear_seq);
        assert_eq!(db.tick_watches(200).due_ids, vec![wid]);
        let (after_clear, changed) = db.rerun_query_watch(wid, &spec, 200, 1).unwrap();
        assert!(changed);
        assert!(matches!(after_clear.body, QueryAnswerBody::Count { count: 0 }));
        assert!(db.watches_settled(), "watch must settle cleanly after clear() without livelock");

        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("post-clear".into()),
            fields: vec![("t".into(), CanonicalValue::String("fresh".into()))],
        }])
        .unwrap();
        assert_eq!(db.tick_watches(300).due_ids, vec![wid], "post-clear commit must dirty watch");
        let (after_put, changed2) = db.rerun_query_watch(wid, &spec, 300, 1).unwrap();
        assert!(changed2);
        assert!(matches!(after_put.body, QueryAnswerBody::Count { count: 1 }));
        assert!(db.watches_settled());

        // 2. `replace_with()` from a donor DB with strictly LOWER commit_seq: watch reruns,
        //    delivers the donor's count, settles, and receives subsequent writes at lower seq!
        let donor_dir = tempfile::tempdir().unwrap();
        let donor = Database::open(donor_dir.path(), OpenOptions::default()).unwrap();
        donor.set_schema(&schema).unwrap();
        donor
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Note".into(),
                    external_id: Some("d1".into()),
                    fields: vec![("t".into(), CanonicalValue::String("donor1".into()))],
                },
                WireOp::Create {
                    type_name: "Note".into(),
                    external_id: Some("d2".into()),
                    fields: vec![("t".into(), CanonicalValue::String("donor2".into()))],
                },
            ])
            .unwrap();
        let donor_seq = donor.last_commit().unwrap();
        donor.close().unwrap();

        // Bump target's `schema_epoch` above donor's epoch before replacing so `replace_with` lowers
        // `schema_epoch` (2 -> 1), verifying neither `InvalidationIndex` nor `WatchScheduler` stalls!
        let schema_v2: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Note": { "fields": { "t": { "type": "string" }, "extra": { "type": "string", "optional": true } } } },
            "relations": {}
        }))
        .unwrap();
        db.set_schema(&schema_v2).unwrap();
        for i in 0..4 {
            db.execute_batch(&[WireOp::Create {
                type_name: "Note".into(),
                external_id: Some(format!("pre-rep-{i}")),
                fields: vec![("t".into(), CanonicalValue::String("x".into()))],
            }])
            .unwrap();
        }
        let _ = db.rerun_query_watch(wid, &spec, 400, 1).unwrap();
        let pre_rep_seq = db.hub.stats().latest_seq;
        assert!(pre_rep_seq > donor_seq, "target seq ({pre_rep_seq}) must exceed donor seq ({donor_seq})");

        db.replace_with(donor_dir.path()).unwrap();
        let post_rep_seq = db.last_commit().unwrap();
        assert_eq!(
            db.hub.stats().latest_seq,
            post_rep_seq,
            "replace_with must reset hub latest_seq to post-replace commit_seq"
        );
        assert_eq!(db.hub.stats().latest_maint_seq, 0);
        assert_eq!(db.tick_watches(500).due_ids, vec![wid]);
        let (after_rep, changed3) = db.rerun_query_watch(wid, &spec, 500, 1).unwrap();
        assert!(changed3);
        assert!(matches!(after_rep.body, QueryAnswerBody::Count { count: 2 }));
        assert!(db.watches_settled());

        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("post-rep".into()),
            fields: vec![("t".into(), CanonicalValue::String("after".into()))],
        }])
        .unwrap();
        assert_eq!(db.tick_watches(600).due_ids, vec![wid]);
        let (after_rep_put, changed4) = db.rerun_query_watch(wid, &spec, 600, 1).unwrap();
        assert!(changed4);
        assert!(matches!(after_rep_put.body, QueryAnswerBody::Count { count: 3 }));
        assert!(db.watches_settled());

        assert!(!db.changed_elsewhere().unwrap());

        // 3. `catch_up_cross_process` detects commits written by a second handle on the same directory
        //    and returns the dirtied watch IDs.
        let db2 = Database::open(dir.path(), OpenOptions::default()).unwrap();
        let (wid2, init2) = db2.register_query_watch(&spec, policy, 700).unwrap();
        assert!(matches!(init2.body, QueryAnswerBody::Count { count: 3 }));
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("xhandle".into()),
            fields: vec![("t".into(), CanonicalValue::String("from-db1".into()))],
        }])
        .unwrap();
        let dirtied = db2.catch_up_cross_process(710).unwrap();
        assert_eq!(dirtied, vec![wid2], "catch_up_cross_process must return dirtied watch IDs");
        db2.close().unwrap();

        db.close().unwrap();
    }
}
