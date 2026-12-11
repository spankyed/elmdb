use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use elmdb_storage::locks::sync::{AtomicU64, Ordering};
use elmdb_storage::{
    Clock, CommitReceipt, DbFlags, KvCursor, KvMut, KvRead, KvStore, KvWrite, LockScopeId, MetaLock,
    OrderedArcMutexGuard, SchemaEpochLock, StorageError, SubDbHandle, WriterLock,
};
use elmdb_wire::{
    CanonicalValue, CommitReturnFlags, ElmdbError, EntityTarget, ErrorCode, Result, WireOp, decode_batch,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::catalog::{
    Cardinality, CompiledSchema, FieldDef, FieldKind, IndexKind, OnDeletePolicy, RawSchema, SchemaDiff, TypeDef,
    index_tree_name,
};
use crate::ids::{EntityKey, FieldId, FieldMask, IndexId, RelKey, RelKindId, TypeId, TypeMask};
use crate::row::{
    INLINE_BLOB_THRESHOLD, MAX_EXT_ID_BYTES, PackedEdge, PackedRow, PackedRowRef, RowHeader, blob_field_ids_of,
    blob_key, decode_row, decode_row_header, decode_row_skipping_blobs, decode_single_field, encode_row,
    encode_row_with_reuse_preserving_blobs, patch_row_timestamps_in_place,
};
#[cfg(test)]
use crate::row::{encode_row_with_reuse, extra_maps_identical_repr};

/// Maximum cascade rounds for `beforeCommit` hooks before aborting with `HookCycleLimit`.
pub const MAX_HOOK_ROUNDS: usize = 8;
/// Maximum entity keys listed individually in a `CrossProcCommitSummary` before falling back to type-level.
pub const CROSS_PROC_ENTITY_CAP: usize = 64;

// `meta` sub-DB keys
/// Magic bytes stored in `meta["format_magic"]` identifying a native elmdb v2 database.
pub const DB_FORMAT_MAGIC: &[u8; 8] = b"ELMDBV2\0";
/// On-disk database format version stored in `meta["format_version"]`.
/// Current on-disk database format version (format 8: `commit_log` tree retired in favor of
/// backend change journals, named per-index generation trees `idx/<id>/<tree_gen>`, and
/// inline-capped covering values).
pub const DB_FORMAT_VERSION: u32 = 8;

const META_FORMAT_MAGIC_KEY: &[u8] = b"format_magic";
const META_FORMAT_VERSION_KEY: &[u8] = b"format_version";
const META_SCHEMA_KEY: &[u8] = b"schema";
const META_STAGING_TREES_KEY: &[u8] = b"staging_trees";
const META_COMMIT_SEQ_KEY: &[u8] = b"commit_seq";
const META_MAINT_SEQ_KEY: &[u8] = b"maint_seq";
const META_SCHEMA_EPOCH_KEY: &[u8] = b"schema_epoch";

// `sequences` sub-DB keys
const SEQ_ENTITY_KEY: &[u8] = b"\x01entity";
const SEQ_REL_KEY: &[u8] = b"\x01rel";
const SEQ_COUNTER_PREFIX: u8 = 0x02;
const SEQ_AUTO_ID_PREFIX: u8 = 0x03;
const MAX_COUNTER_NAME_BYTES: usize = 128;

// `adj` sub-DB 1-byte table tags
const TAG_ADJ_OUT: u8 = 0x01;
const TAG_ADJ_IN: u8 = 0x02;
const TAG_ADJ_BY_KIND: u8 = 0x03;
const TAG_REF_IN: u8 = 0x04;
const TAG_TYPE_LIVE: u8 = 0x05;
const TAG_TYPE_TRASHED: u8 = 0x06;

/// Fixed primary & system sub-database handles.
#[derive(Debug, Clone, Copy)]
pub struct SystemDbs {
    pub meta: SubDbHandle,
    pub ext_id: SubDbHandle,
    pub entities: SubDbHandle,
    pub blobs: SubDbHandle,
    pub relations: SubDbHandle,
    pub embeddings: SubDbHandle,
    pub sequences: SubDbHandle,
    pub adj: SubDbHandle,
}

impl SystemDbs {
    pub fn open_or_create<W: KvMut>(txn: &mut W) -> Result<Self> {
        Ok(Self {
            meta: txn.open_subdb("meta", DbFlags::DEFAULT)?,
            ext_id: txn.open_subdb("ext_id", DbFlags::DEFAULT)?,
            entities: txn.open_subdb("entities", DbFlags::INTEGER_KEY)?,
            blobs: txn.open_subdb("blobs", DbFlags::DEFAULT)?,
            relations: txn.open_subdb("relations", DbFlags::INTEGER_KEY)?,
            embeddings: txn.open_subdb("embeddings", DbFlags::DEFAULT)?,
            sequences: txn.open_subdb("sequences", DbFlags::DEFAULT)?,
            adj: txn.open_subdb("adj", DbFlags::DEFAULT)?,
        })
    }
}

/// Coalesced per-entity mutation passed to `ProjectionSink` (called at most once per entity per flush).
#[derive(Debug, Clone)]
pub struct EntityDelta {
    pub key: EntityKey,
    pub type_id: TypeId,
    pub before: Option<PackedRow>,
    pub after: Option<PackedRow>,
    pub changed_fields: FieldMask,
    pub liveness_changed: bool,
}

/// Coalesced per-edge mutation passed to `ProjectionSink`.
#[derive(Debug, Clone)]
pub struct EdgeDelta {
    pub key: RelKey,
    pub kind: RelKindId,
    pub before: Option<PackedEdge>,
    pub after: Option<PackedEdge>,
}

/// Extension seam allowing `elmdb-projections` to maintain secondary, order, text, trigram,
/// vector, and PageRank projections atomically inside the active write transaction.
pub trait ProjectionSink<S: KvStore>: Send + Sync {
    fn apply_deltas(
        &self,
        txn: &mut S::RwTxn,
        schema: &CompiledSchema,
        dbs: &SystemDbs,
        entity_deltas: &[EntityDelta],
        edge_deltas: &[EdgeDelta],
    ) -> Result<()>;

    fn on_schema_change(
        &self,
        txn: &mut S::RwTxn,
        schema: &CompiledSchema,
        dbs: &SystemDbs,
        diff: &SchemaDiff,
    ) -> Result<()>;
}

/// No-op default projection sink (used when running `elmdb-engine` standalone before projections attach).
#[derive(Debug, Default)]
pub struct NoopProjectionSink;

impl<S: KvStore> ProjectionSink<S> for NoopProjectionSink {
    fn apply_deltas(
        &self,
        _txn: &mut S::RwTxn,
        _schema: &CompiledSchema,
        _dbs: &SystemDbs,
        _entity_deltas: &[EntityDelta],
        _edge_deltas: &[EdgeDelta],
    ) -> Result<()> {
        Ok(())
    }

    fn on_schema_change(
        &self,
        _txn: &mut S::RwTxn,
        _schema: &CompiledSchema,
        _dbs: &SystemDbs,
        _diff: &SchemaDiff,
    ) -> Result<()> {
        Ok(())
    }
}

/// Result of [`Engine::read_cross_proc_catchup_snapshot`]: `(schema, tip_maint, tip_seq, summaries)`.
pub type CrossProcCatchupSnapshot = (Arc<CompiledSchema>, u64, u64, Option<Vec<CrossProcCommitSummary>>);

/// Compact cross-process commit summary derived in memory from storage change journals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossProcCommitSummary {
    pub seq: u64,
    /// Exact `meta["commit_seq"]` value immediately preceding this commit (supports both dense `+1`
    /// counters and non-contiguous epoch-tagged hardwood `Seq`s without false-positive gaps).
    pub prev_seq: u64,
    pub schema_epoch: u64,
    pub touched_types: Vec<TypeId>,
    pub touched_rel_kinds: Vec<RelKindId>,
    /// `Some(keys)` when <= 64 entities were touched; `None` signals type-level invalidation.
    pub touched_entities: Option<Vec<EntityKey>>,
}

/// In-process rich commit summary emitted after every commit (feeds `CommitRing` & watches).
#[derive(Debug, Clone)]
pub struct CommitDeltaSummary {
    pub seq: u64,
    /// Exact `meta["commit_seq"]` value immediately preceding this commit.
    pub prev_seq: u64,
    pub maint_seq: u64,
    pub schema_epoch: u64,
    pub touched_types: TypeMask,
    pub touched_rel_kinds: Vec<RelKindId>,
    pub entity_deltas: Vec<EntityDelta>,
    pub edge_deltas: Vec<EdgeDelta>,
}

/// Exact logical clocks atomically captured inside a committed maintenance or slot-swap write transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintReceipt {
    pub seq: u64,
    pub schema_epoch: u64,
    pub maint_seq: u64,
    pub receipt: CommitReceipt,
}

/// Result returned from `Engine::execute_batch`.
#[derive(Debug, Clone)]
pub struct BatchOutcome {
    pub commit_seq: u64,
    pub receipt: CommitReceipt,
    /// External IDs created in slot order (`0..create_count`).
    pub created_ids: Vec<String>,
    pub summary: Option<CommitDeltaSummary>,
}

/// Public decoded row returned from read APIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRow {
    pub key: EntityKey,
    pub id: String,
    pub type_name: String,
    pub type_id: TypeId,
    pub trashed: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub trashed_at_ms: i64,
    pub fields: BTreeMap<String, CanonicalValue>,
}

/// Public decoded relation returned from read APIs.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredEdge {
    pub key: RelKey,
    pub kind_name: String,
    pub kind_id: RelKindId,
    pub src: EntityKey,
    pub dst: EntityKey,
    pub weight: f64,
    pub created_at_ms: i64,
    pub info: Option<CanonicalValue>,
}

/// Synchronous `beforeCommit` hook registered with a `TypeMask` filter.
pub type BeforeCommitFn<S, C> = Arc<dyn Fn(&mut HookCtx<'_, S, C>) -> Result<()> + Send + Sync>;

pub struct BeforeCommitHook<S: KvStore, C: Clock> {
    pub wants: TypeMask,
    pub callback: BeforeCommitFn<S, C>,
}

struct RegisteredHook<S: KvStore, C: Clock> {
    id: u64,
    hook: BeforeCommitHook<S, C>,
}

/// Write transaction paired with `Engine`'s L2 `WriterLock` guard.
///
/// Field drop order is load-bearing: `txn` MUST be declared before `_writer_guard` so an aborted
/// or unwound write transaction closes before releasing `WriterLock`.
struct EngineWriteTxn<S: KvStore> {
    txn: S::RwTxn,
    _writer_guard: OrderedArcMutexGuard<()>,
}

impl<S: KvStore> EngineWriteTxn<S> {
    fn commit(self) -> std::result::Result<CommitReceipt, StorageError> {
        let Self { txn, _writer_guard } = self;
        let receipt = txn.commit()?;
        drop(_writer_guard);
        Ok(receipt)
    }

    fn into_parts(self) -> (S::RwTxn, OrderedArcMutexGuard<()>) {
        (self.txn, self._writer_guard)
    }
}

impl<S: KvStore> Deref for EngineWriteTxn<S> {
    type Target = S::RwTxn;

    fn deref(&self) -> &Self::Target {
        &self.txn
    }
}

impl<S: KvStore> DerefMut for EngineWriteTxn<S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.txn
    }
}

/// Core database engine parameterized over `KvStore` and `Clock`.
pub struct Engine<S: KvStore, C: Clock> {
    store: Arc<S>,
    /// L2 lock serializing write transactions and enforcing `L1 -> L2 -> L3` debug ordering.
    writer_lock: WriterLock<()>,
    read_only: bool,
    clock: C,
    dbs: SystemDbs,
    /// L1 lock guarding live `CompiledSchema` snapshot.
    schema_state: SchemaEpochLock<SchemaState>,
    /// L3 lock guarding registered `beforeCommit` hooks.
    hooks: MetaLock<HookRegistry<S, C>>,
    projections: Arc<dyn ProjectionSink<S>>,
}

struct SchemaState {
    schema: Arc<CompiledSchema>,
    /// Exact snapshot `txnid` last verified to match `schema.epoch`.
    /// Re-allocated fresh on every `schema` transition so an old reader can never match a new epoch.
    verified_seq: Arc<AtomicU64>,
}

struct HookRegistry<S: KvStore, C: Clock> {
    next_id: u64,
    hooks: Vec<RegisteredHook<S, C>>,
}

impl<S: KvStore, C: Clock> Default for HookRegistry<S, C> {
    fn default() -> Self {
        Self { next_id: 1, hooks: Vec::new() }
    }
}

/// Per-flush accumulator that folds multiple mutations to the same entity/edge into one delta.
#[derive(Clone)]
struct DeltaBatch {
    entities: BTreeMap<EntityKey, EntityDelta>,
    edges: BTreeMap<RelKey, EdgeDelta>,
    edge_endpoint_types: FxHashMap<RelKey, (Option<TypeId>, Option<TypeId>)>,
    touched_types: TypeMask,
    touched_rel_kinds: BTreeSet<RelKindId>,
}

impl DeltaBatch {
    fn new() -> Self {
        Self {
            entities: BTreeMap::new(),
            edges: BTreeMap::new(),
            edge_endpoint_types: FxHashMap::default(),
            touched_types: TypeMask::empty(),
            touched_rel_kinds: BTreeSet::new(),
        }
    }

    /// Returns `true` if a create+destroy net no-op removed an entry (so `touched_types` may need recomputation).
    fn record_entity(
        &mut self,
        key: EntityKey,
        type_id: TypeId,
        before: Option<PackedRow>,
        after: Option<PackedRow>,
        changed_fields: FieldMask,
        liveness_changed: bool,
    ) -> bool {
        match self.entities.get_mut(&key) {
            Some(existing) => {
                if existing.before.is_none() && after.is_none() {
                    // Created and destroyed in the same transaction -> net no-op.
                    self.entities.remove(&key);
                    true
                } else {
                    if let (Some(eb), Some(nb)) = (&mut existing.before, before.as_ref()) {
                        for (&fid, val) in &nb.fields {
                            if !existing.changed_fields.contains(fid) && !eb.fields.contains_key(&fid) {
                                eb.fields.insert(fid, val.clone());
                            }
                        }
                    }
                    existing.changed_fields.union_with(&changed_fields);
                    existing.liveness_changed |= liveness_changed;
                    existing.after = after;
                    self.touched_types.insert(type_id);
                    false
                }
            }
            None => {
                if before.is_some() || after.is_some() {
                    self.entities
                        .insert(key, EntityDelta { key, type_id, before, after, changed_fields, liveness_changed });
                    self.touched_types.insert(type_id);
                }
                false
            }
        }
    }

    /// Returns `true` if a link+unlink net no-op removed an entry.
    fn record_edge(
        &mut self,
        key: RelKey,
        kind: RelKindId,
        before: Option<PackedEdge>,
        after: Option<PackedEdge>,
        endpoint_types: (Option<TypeId>, Option<TypeId>),
    ) -> bool {
        match self.edges.get_mut(&key) {
            Some(existing) => {
                if existing.before.is_none() && after.is_none() {
                    // Linked and unlinked in the same transaction -> net no-op.
                    self.edges.remove(&key);
                    self.edge_endpoint_types.remove(&key);
                    true
                } else {
                    existing.after = after;
                    let entry = self.edge_endpoint_types.entry(key).or_insert((None, None));
                    if let Some(t) = endpoint_types.0 {
                        entry.0 = Some(t);
                        self.touched_types.insert(t);
                    }
                    if let Some(t) = endpoint_types.1 {
                        entry.1 = Some(t);
                        self.touched_types.insert(t);
                    }
                    self.touched_rel_kinds.insert(kind);
                    false
                }
            }
            None => {
                if before.is_some() || after.is_some() {
                    self.edges.insert(key, EdgeDelta { key, kind, before, after });
                    self.edge_endpoint_types.insert(key, endpoint_types);
                    self.touched_rel_kinds.insert(kind);
                    if let Some(t) = endpoint_types.0 {
                        self.touched_types.insert(t);
                    }
                    if let Some(t) = endpoint_types.1 {
                        self.touched_types.insert(t);
                    }
                }
                false
            }
        }
    }

    fn recompute_touched(&mut self) {
        let mut types = TypeMask::empty();
        for d in self.entities.values() {
            types.insert(d.type_id);
        }
        let mut rels = BTreeSet::new();
        for (&rk, e) in &self.edges {
            rels.insert(e.kind);
            if let Some(&(src_ty, dst_ty)) = self.edge_endpoint_types.get(&rk) {
                if let Some(t) = src_ty {
                    types.insert(t);
                }
                if let Some(t) = dst_ty {
                    types.insert(t);
                }
            }
        }
        self.touched_types = types;
        self.touched_rel_kinds = rels;
    }

    fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.edges.is_empty()
    }
}

enum EngineRef<'a, S: KvStore, C: Clock> {
    Borrowed(&'a Engine<S, C>),
    Owned(Arc<Engine<S, C>>),
}

impl<S: KvStore, C: Clock> std::ops::Deref for EngineRef<'_, S, C> {
    type Target = Engine<S, C>;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(e) => e,
            Self::Owned(e) => e,
        }
    }
}

/// Append-only undo entry enabling O(1) savepoint push and O(ops_in_savepoint) abort without
/// deep-cloning accumulated `DeltaBatch` maps across `transact()` statements.
enum DeltaUndo {
    PendingEntity(EntityKey, Option<EntityDelta>),
    PendingEdge(RelKey, Option<EdgeDelta>, Option<(Option<TypeId>, Option<TypeId>)>),
    RoundEntity(EntityKey, Option<EntityDelta>),
    RoundEdge(RelKey, Option<EdgeDelta>, Option<(Option<TypeId>, Option<TypeId>)>),
    TotalEntity(EntityKey, Option<EntityDelta>),
    TotalEdge(RelKey, Option<EdgeDelta>, Option<(Option<TypeId>, Option<TypeId>)>),
    PendingReplaced(DeltaBatch),
    RoundReplaced(DeltaBatch),
}

struct SavepointMark {
    depth: u32,
    undo_len: usize,
    dirty: bool,
    round_touched_types: TypeMask,
}

/// Panic-safe RAII guard for a nested savepoint on [`TxnCtx`].
///
/// Automatically rolls back BOTH storage mutations and in-memory delta/hook accumulators on drop
/// unless [`commit`](Self::commit) or [`commit_no_flush`](Self::commit_no_flush) succeeds.
pub struct SavepointGuard<'b, 'a, S: KvStore, C: Clock> {
    ctx: &'b mut TxnCtx<'a, S, C>,
    depth: u32,
    armed: bool,
}

impl<'a, S: KvStore, C: Clock> SavepointGuard<'_, 'a, S, C> {
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// Flushes projections and merges this savepoint into its parent. On error, the savepoint is
    /// rolled back cleanly before returning.
    pub fn commit(mut self) -> Result<()> {
        let depth = self.depth;
        let res = self.ctx.commit_savepoint(depth);
        if res.is_ok() {
            self.armed = false;
        }
        res
    }

    /// Merges this savepoint into its parent without flushing projections (for callers that batch
    /// multiple ops before one projection flush). On error, rolls back cleanly.
    pub fn commit_no_flush(mut self) -> Result<()> {
        let depth = self.depth;
        let res = self.ctx.commit_savepoint_no_flush(depth);
        if res.is_ok() {
            self.armed = false;
        }
        res
    }
}

impl<'a, S: KvStore, C: Clock> std::ops::Deref for SavepointGuard<'_, 'a, S, C> {
    type Target = TxnCtx<'a, S, C>;

    fn deref(&self) -> &Self::Target {
        self.ctx
    }
}

impl<S: KvStore, C: Clock> std::ops::DerefMut for SavepointGuard<'_, '_, S, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.ctx
    }
}

impl<S: KvStore, C: Clock> Drop for SavepointGuard<'_, '_, S, C> {
    fn drop(&mut self) {
        if self.armed {
            self.ctx.abort_savepoint(self.depth);
        }
    }
}

/// Snapshot of one `beforeCommit` round's deltas (used by host/JS hook runners).
#[derive(Debug, Clone)]
pub struct HookRoundSnapshot {
    pub commit_seq: u64,
    pub touched_types: TypeMask,
    pub entity_deltas: Vec<EntityDelta>,
    pub edge_deltas: Vec<EdgeDelta>,
}

/// Active write-transaction context exposed to `transact()` and `beforeCommit` hooks.
pub struct TxnCtx<'a, S: KvStore, C: Clock> {
    engine: EngineRef<'a, S, C>,
    /// Underlying store write transaction. Declared BEFORE `_writer_guard` so drop order always
    /// aborts/closes the write transaction before releasing `Engine::writer_lock`.
    txn: S::RwTxn,
    _writer_guard: OrderedArcMutexGuard<()>,
    schema: Arc<CompiledSchema>,
    prev_commit_seq: u64,
    commit_seq: u64,
    /// `true` once the underlying write transaction has upgraded to a writer (always `true` for
    /// eager backends; `false` until first write on lazy `hardwood::Unit` transactions).
    write_upgraded: bool,
    now_ms: i64,
    /// True once any entity, edge, counter, or external mutation was applied inside this transaction.
    dirty: bool,
    /// Accumulated deltas for the whole transaction (used for in-process `CommitDeltaSummary`).
    total_deltas: DeltaBatch,
    /// Deltas produced in the current round (delivered to `beforeCommit` hooks on the next round).
    round_deltas: DeltaBatch,
    /// Snapshot of deltas visible to the currently executing `beforeCommit` hook round.
    active_hook_deltas: Option<DeltaBatch>,
    /// Types touched in the current round (triggers `beforeCommit` cascade).
    round_touched_types: TypeMask,
    /// Pending un-flushed deltas (flushed to `ProjectionSink` after every statement / batch).
    pending_deltas: DeltaBatch,
    /// O(1) savepoint watermark stack referencing `delta_undo`.
    saved_marks: Vec<SavepointMark>,
    /// Append-only delta undo log populated only while at least one savepoint is active.
    delta_undo: Vec<DeltaUndo>,
    /// True once any `beforeCommit` hook callback has actually been invoked in this attempt.
    hooks_invoked: bool,
}

/// Alias exposed to `beforeCommit` callbacks (same capabilities, inside a nested savepoint).
pub type HookCtx<'a, S, C> = TxnCtx<'a, S, C>;

impl<S: KvStore, C: Clock> Engine<S, C> {
    /// Opens an engine with the default no-op projection sink.
    pub fn open(store: S, clock: C) -> Result<Self> {
        Self::open_with_projections(store, clock, Arc::new(NoopProjectionSink))
    }

    /// Opens an engine with a custom `ProjectionSink` (e.g. `ProjectionRegistry`).
    pub fn open_with_projections(store: S, clock: C, projections: Arc<dyn ProjectionSink<S>>) -> Result<Self> {
        Self::open_with_options(store, clock, projections, false)
    }

    /// Opens an engine with explicit `read_only` enforcement (never opens a write transaction when `read_only == true`).
    pub fn open_with_options(
        store: S,
        clock: C,
        projections: Arc<dyn ProjectionSink<S>>,
        read_only: bool,
    ) -> Result<Self> {
        let store = Arc::new(store);
        let lock_scope = store.lock_scope_id();
        let writer_lock = WriterLock::new_in_scope(lock_scope, ());

        // Try read-only fast path first so reopening an existing DB never performs an
        // unnecessary write transaction on startup. Also fail closed on unknown/corrupt
        // `format_magic`/`format_version`, incompatible system sub-DBs, or a non-empty foreign
        // database (`ro.txnid() > 0` without elmdb `meta`).
        let existing = open_existing_db_ro(&*store)?;

        let (dbs, schema, has_orphaned_staging) = match existing {
            Some(loaded) => loaded,
            None => {
                if read_only {
                    return Err(ElmdbError::new(
                        ErrorCode::NoDatabase,
                        "database directory is not initialized and cannot be initialized in read-only mode",
                    ));
                }
                finish_open_under_write_lock(&*store, &writer_lock)?
            }
        };

        if has_orphaned_staging && !read_only {
            let _guard = writer_lock.lock_arc();
            let mut txn = store.begin_write()?;
            txn.mark_maintains()?;
            let live_schema = load_schema(&txn, &dbs)?;
            reclaim_staging_trees(&mut txn, &dbs, &live_schema)?;
            txn.commit()?;
        }

        let engine = Self {
            store,
            writer_lock,
            read_only,
            clock,
            dbs,
            schema_state: SchemaEpochLock::new_in_scope(
                lock_scope,
                SchemaState { schema: Arc::new(schema), verified_seq: Arc::new(AtomicU64::new(0)) },
            ),
            hooks: MetaLock::new_in_scope(lock_scope, HookRegistry::default()),
            projections,
        };
        Ok(engine)
    }

    pub fn dbs(&self) -> SystemDbs {
        self.dbs
    }

    pub fn store_lock_scope_id(&self) -> LockScopeId {
        self.store.lock_scope_id()
    }

    /// Transfers all registered Rust `beforeCommit` hooks from `old` into `self` during an
    /// in-place whole-DB replacement / clear / reset reload so hooks are never silently dropped.
    ///
    /// Releases `old.hooks` before acquiring `self.hooks` so both engines sharing the same
    /// `LockScopeId` never violate debug `MetaLock` non-reentrancy checks.
    pub fn take_hooks_from(&self, old: &Self) {
        let (next_id, hooks) = {
            let mut src = old.hooks.lock();
            (src.next_id, std::mem::take(&mut src.hooks))
        };
        let mut dst = self.hooks.lock();
        dst.next_id = next_id;
        dst.hooks = hooks;
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn clock(&self) -> &C {
        &self.clock
    }

    /// Returns the currently cached `Arc<CompiledSchema>`.
    pub fn schema(&self) -> Arc<CompiledSchema> {
        Arc::clone(&self.schema_state.read().schema)
    }

    /// Registers a synchronous `beforeCommit` hook filtered by `TypeMask`; returns its unregister ID.
    pub fn register_before_commit(&self, hook: BeforeCommitHook<S, C>) -> u64 {
        let mut reg = self.hooks.lock();
        let id = reg.next_id;
        reg.next_id += 1;
        reg.hooks.push(RegisteredHook { id, hook });
        id
    }

    pub fn unregister_before_commit(&self, id: u64) -> bool {
        let mut reg = self.hooks.lock();
        let before = reg.hooks.len();
        reg.hooks.retain(|h| h.id != id);
        reg.hooks.len() != before
    }

    pub fn has_matching_hooks(&self, touched: &TypeMask) -> bool {
        let reg = self.hooks.lock();
        reg.hooks.iter().any(|h| h.hook.wants.intersects(touched))
    }

    pub fn has_any_hooks(&self) -> bool {
        !self.hooks.lock().hooks.is_empty()
    }

    /// Returns the union of all `TypeMask`s registered across Rust `beforeCommit` hooks
    /// (`TypeMask::empty()` when no Rust hooks are registered).
    pub fn hook_type_mask(&self) -> TypeMask {
        let reg = self.hooks.lock();
        let mut mask = TypeMask::empty();
        for h in &reg.hooks {
            mask.union_with(&h.hook.wants);
        }
        mask
    }

    /// Flushes all committed writes to stable storage.
    pub fn sync(&self) -> Result<()> {
        self.store.sync()?;
        Ok(())
    }

    fn begin_write_txn(&self) -> Result<EngineWriteTxn<S>> {
        if self.read_only {
            return Err(StorageError::ReadOnly.into());
        }
        let guard = self.writer_lock.lock_arc();
        let txn = self.store.begin_write()?;
        Ok(EngineWriteTxn { txn, _writer_guard: guard })
    }

    fn begin_lazy_write_txn(&self) -> Result<EngineWriteTxn<S>> {
        if self.read_only {
            return Err(StorageError::ReadOnly.into());
        }
        let guard = self.writer_lock.lock_arc();
        let txn = self.store.begin_lazy_write()?;
        Ok(EngineWriteTxn { txn, _writer_guard: guard })
    }

    /// Compiles and installs a new schema, retiring dropped index slots via O(1) `truncate`
    /// without calling `mdb_dbi_close()` and without holding `SchemaEpochLock` (L1) across I/O or builds.
    pub fn set_schema(&self, raw: &RawSchema) -> Result<(Arc<CompiledSchema>, SchemaDiff)> {
        self.apply_schema_evolution(false, |_| Ok(raw.clone()))
    }

    /// Monotonically merges `partial` into the active schema in one atomic write transaction,
    /// preserving all omitted types, fields, indexes, and relations untouched while refusing
    /// incompatible re-declarations with `INVALID_SCHEMA`. Identical re-declarations are an
    /// idempotent zero-write no-op (no epoch bump, no commit, no fsync).
    pub fn declare_schema(&self, partial: &RawSchema) -> Result<(Arc<CompiledSchema>, SchemaDiff)> {
        self.apply_schema_evolution(true, |cur| crate::catalog::merge_additive_schema(cur, partial))
    }

    fn apply_schema_evolution(
        &self,
        allow_noop: bool,
        build_raw: impl Fn(&CompiledSchema) -> Result<RawSchema>,
    ) -> Result<(Arc<CompiledSchema>, SchemaDiff)> {
        let (mut txn, _) = self.begin_write_with_fresh_schema()?;
        let cur_schema = load_schema(&*txn, &self.dbs)?;
        let raw = build_raw(&cur_schema)?;
        if allow_noop && raw == cur_schema.to_raw_schema() {
            drop(txn);
            return Ok((Arc::new(cur_schema), SchemaDiff::default()));
        }
        let (compiled, diff) = CompiledSchema::compile(&raw, Some(&cur_schema))?;
        validate_schema_tightening(&*txn, &self.dbs, &cur_schema, &compiled)?;

        // Drop any orphaned staging trees and retired index trees cleanly.
        reclaim_staging_trees(&mut *txn, &self.dbs, &compiled)?;
        for tree in &diff.retired_trees {
            let _ = txn.drop_subdb(tree)?;
        }
        // Purge any primary embeddings owned by removed/recreated indexes so `dbs.embeddings` never leaks!
        for &old_idx_id in &diff.removed_indexes {
            let prefix = old_idx_id.0.to_be_bytes();
            let mut to_del = Vec::new();
            {
                let mut cur = txn.cursor(self.dbs.embeddings)?;
                let mut entry = cur.seek_ge(&prefix)?;
                while let Some((k, _)) = entry {
                    if !k.starts_with(&prefix) {
                        break;
                    }
                    to_del.push(k.to_vec());
                    entry = cur.next()?;
                }
            }
            for k in to_del {
                txn.del(self.dbs.embeddings, &k)?;
            }
        }
        // Pre-open all active index trees at root write txn so readers see their handles immediately.
        for def in &compiled.indexes {
            let _ = txn.open_subdb(&def.tree_name(), DbFlags::DEFAULT)?;
        }

        self.projections.on_schema_change(&mut *txn, &compiled, &self.dbs, &diff)?;

        let seq = self.next_commit_seq(&*txn)?;
        persist_schema(&mut *txn, &self.dbs, &compiled, seq)?;
        txn.commit()?;

        let arc = Arc::new(compiled);
        self.publish_schema_monotonic(Arc::clone(&arc));
        Ok((arc, diff))
    }

    /// O(1) metadata rename of a field (0 rows rewritten, 0 indexes rebuilt).
    pub fn rename_field(&self, type_name: &str, old_field: &str, new_field: &str) -> Result<Arc<CompiledSchema>> {
        self.apply_schema_rename(|schema| schema.rename_field(type_name, old_field, new_field))
    }

    /// O(1) metadata rename of a relation kind (0 edges rewritten).
    pub fn rename_relation(&self, old_rel: &str, new_rel: &str) -> Result<Arc<CompiledSchema>> {
        self.apply_schema_rename(|schema| schema.rename_relation(old_rel, new_rel))
    }

    /// O(1) metadata rename of a type (external IDs stay immutable by default; optional `rewrite_ids`
    /// rewrites `<old>-<suffix>` prefixes in `ext_id` and `PackedRow` headers only).
    pub fn rename_type(&self, old_type: &str, new_type: &str, rewrite_ids: bool) -> Result<Arc<CompiledSchema>> {
        let (mut txn, _) = self.begin_write_with_fresh_schema()?;
        let cur_schema = load_schema(&*txn, &self.dbs)?;
        let type_id = cur_schema
            .type_by_name(old_type)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{old_type}'")))?
            .id;
        let next = cur_schema.rename_type(old_type, new_type)?;
        let seq = self.next_commit_seq(&*txn)?;
        let now_ms = self.clock.now_ms();

        if rewrite_ids {
            let prefix = format!("{old_type}-");
            let keys = scan_type_keys(&*txn, &self.dbs, type_id)?;
            let mut rewritten_deltas: Vec<EntityDelta> = Vec::new();
            for key in keys {
                let raw = txn
                    .get(self.dbs.entities, &key.to_ne_bytes())?
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "type_list points to missing entity"))?
                    .to_vec();
                let (hdr, _) = decode_row_header(&raw)?;
                if let Some(suffix) = hdr.ext_id.strip_prefix(&prefix) {
                    let new_ext = format!("{new_type}-{suffix}");
                    if new_ext.len() > MAX_EXT_ID_BYTES {
                        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "rewritten external ID > 256 B"));
                    }
                    let before_row = decode_row(&raw, |fid| {
                        Ok(txn.get(self.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
                    })?;
                    let mut row = before_row.clone();
                    txn.del(self.dbs.ext_id, row.header.ext_id.as_bytes())?;
                    if !txn.put_no_overwrite(self.dbs.ext_id, new_ext.as_bytes(), &key.0.to_le_bytes())? {
                        return Err(ElmdbError::new(
                            ErrorCode::EntityAlreadyExists,
                            format!("rewritten ID '{new_ext}' collides with an existing entity"),
                        ));
                    }
                    row.header.ext_id = new_ext;
                    row.header.updated_seq = seq;
                    row.header.updated_at_ms = now_ms;
                    let enc = encode_row(&row)?;
                    txn.put(self.dbs.entities, &key.to_ne_bytes(), &enc.row_bytes)?;
                    rewritten_deltas.push(EntityDelta {
                        key,
                        type_id,
                        before: Some(before_row),
                        after: Some(row),
                        changed_fields: FieldMask::empty(),
                        liveness_changed: false,
                    });
                }
            }
            if !rewritten_deltas.is_empty() {
                self.projections.apply_deltas(&mut *txn, &next, &self.dbs, &rewritten_deltas, &[])?;
            }
        }

        persist_schema(&mut *txn, &self.dbs, &next, seq)?;
        txn.commit()?;

        let arc = Arc::new(next);
        self.publish_schema_monotonic(Arc::clone(&arc));
        Ok(arc)
    }

    fn apply_schema_rename<F>(&self, mut f: F) -> Result<Arc<CompiledSchema>>
    where
        F: FnMut(&CompiledSchema) -> Result<CompiledSchema>,
    {
        let (mut txn, _) = self.begin_write_with_fresh_schema()?;
        let cur_schema = load_schema(&*txn, &self.dbs)?;
        let next = f(&cur_schema)?;
        let seq = self.next_commit_seq(&*txn)?;
        persist_schema(&mut *txn, &self.dbs, &next, seq)?;
        txn.commit()?;
        let arc = Arc::new(next);
        self.publish_schema_monotonic(Arc::clone(&arc));
        Ok(arc)
    }

    pub fn publish_schema_monotonic(&self, schema: Arc<CompiledSchema>) {
        let mut state = self.schema_state.write();
        if schema.epoch > state.schema.epoch {
            state.schema = schema;
            state.verified_seq = Arc::new(AtomicU64::new(0));
        }
    }

    fn record_verified_schema_seq(&self, schema_epoch: u64, txnid: u64) {
        if txnid == 0 {
            return;
        }
        let state = self.schema_state.read();
        if state.schema.epoch == schema_epoch {
            state.verified_seq.store(txnid, Ordering::Release);
        }
    }

    /// Acquires a write transaction and its exact matching `Arc<CompiledSchema>` with zero TOCTOU
    /// race and strict `L1 -> L2 -> L3` lock ordering (never holds L1 during the write transaction body!).
    fn begin_write_with_fresh_schema(&self) -> Result<(EngineWriteTxn<S>, Arc<CompiledSchema>)> {
        self.begin_write_with_fresh_schema_mode(false)
    }

    fn begin_write_with_fresh_schema_mode(&self, lazy: bool) -> Result<(EngineWriteTxn<S>, Arc<CompiledSchema>)> {
        {
            let guard = self.schema_state.read();
            let txn = if lazy { self.begin_lazy_write_txn()? } else { self.begin_write_txn()? };
            let disk_epoch = read_schema_epoch(&*txn, &self.dbs)?;
            if guard.schema.epoch == disk_epoch {
                let schema = Arc::clone(&guard.schema);
                drop(guard);
                return Ok((txn, schema));
            }
            // Drop L2 before taking L1.write() to uphold strict L1 -> L2 -> L3 order.
        }
        let mut state = self.schema_state.write();
        let txn = if lazy { self.begin_lazy_write_txn()? } else { self.begin_write_txn()? };
        let disk_epoch = read_schema_epoch(&*txn, &self.dbs)?;
        if disk_epoch <= state.schema.epoch {
            let schema = Arc::clone(&state.schema);
            drop(state);
            return Ok((txn, schema));
        }
        let schema = load_schema(&*txn, &self.dbs)?;
        state.schema = Arc::new(schema);
        state.verified_seq = Arc::new(AtomicU64::new(0));
        let published = Arc::clone(&state.schema);
        drop(state);
        Ok((txn, published))
    }

    /// Atomically rebuilds or compacts an index into a fresh generation tree (`idx/<id>/<gen+1>`),
    /// flips the index's active `tree_gen` in `meta`, and drops the retired tree cleanly.
    pub fn swap_index_tree<T, F>(&self, index_id: IndexId, mut f: F) -> Result<(T, MaintReceipt)>
    where
        F: FnMut(
            &mut S::RwTxn,
            &CompiledSchema,
            &SystemDbs,
            SubDbHandle, // current active sub-DB
            SubDbHandle, // clean staging sub-DB
        ) -> Result<T>,
    {
        let (mut txn, _) = self.begin_write_with_fresh_schema()?;
        let mut schema = load_schema(&*txn, &self.dbs)?;
        reclaim_staging_trees(&mut *txn, &self.dbs, &schema)?;
        let idx_pos = schema
            .indexes
            .iter()
            .position(|i| i.id == index_id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
        let old_name = schema.indexes[idx_pos].tree_name();
        let staging_gen = schema.indexes[idx_pos]
            .tree_gen
            .checked_add(1)
            .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "index tree generation overflow"))?;
        let staging_name = index_tree_name(index_id, staging_gen);
        let old_db = txn.open_subdb(&old_name, DbFlags::DEFAULT)?;
        let _ = txn.drop_subdb(&staging_name)?;
        let staging_db = txn.open_subdb(&staging_name, DbFlags::DEFAULT)?;

        let out = f(&mut *txn, &schema, &self.dbs, old_db, staging_db)?;

        // Flip active generation -> staging and drop the retired tree cleanly.
        schema.indexes[idx_pos].tree_gen = staging_gen;
        schema.epoch = schema.epoch.saturating_add(1);
        let _ = txn.drop_subdb(&old_name)?;

        let seq = self.next_commit_seq(&*txn)?;
        let maint_seq = bump_maint_seq(&mut *txn, &self.dbs)?;
        persist_schema(&mut *txn, &self.dbs, &schema, seq)?;
        let schema_epoch = schema.epoch;
        let receipt = txn.commit()?;
        self.publish_schema_monotonic(Arc::new(schema));
        Ok((out, MaintReceipt { seq, schema_epoch, maint_seq, receipt }))
    }

    /// Rebuilds an index into an invisible generation staging tree (`idx/<id>/<gen+1>`) in bounded
    /// `chunk_size` entity commits before atomically flipping `tree_gen` on the final commit.
    ///
    /// Records the staging tree name in `meta["staging_trees"]` inside the first commit so any
    /// crash mid-rebuild is automatically reclaimed on the next writable open, schema evolution,
    /// or rebuild (zero leaked staging trees!).
    pub fn swap_index_tree_chunked<Init, Chunk, Finish>(
        &self,
        index_id: IndexId,
        chunk_size: usize,
        mut init: Init,
        mut chunk: Chunk,
        mut finish: Finish,
    ) -> Result<MaintReceipt>
    where
        Init: FnMut(&mut S::RwTxn, &CompiledSchema, &SystemDbs, &crate::IndexDef, SubDbHandle) -> Result<()>,
        Chunk: FnMut(
            &mut S::RwTxn,
            &CompiledSchema,
            &SystemDbs,
            &crate::IndexDef,
            SubDbHandle,
            &[EntityKey],
        ) -> Result<()>,
        Finish: FnMut(&mut S::RwTxn, &SystemDbs, IndexId) -> Result<()>,
    {
        if chunk_size == 0 {
            let ((), mr) = self.swap_index_tree(index_id, |txn, schema, dbs, _old_db, staging_db| {
                let def = schema.index_by_id(index_id).ok_or_else(|| {
                    ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0))
                })?;
                init(txn, schema, dbs, def, staging_db)?;
                let keys = scan_type_keys(txn, dbs, def.type_id)?;
                chunk(txn, schema, dbs, def, staging_db, &keys)?;
                finish(txn, dbs, index_id)
            })?;
            return Ok(mr);
        }

        let cleanup_staging = |staging_name: &str| {
            if let Ok((mut txn, _)) = self.begin_write_with_fresh_schema() {
                let _ = txn.mark_maintains();
                let Ok(schema) = load_schema(&*txn, &self.dbs) else {
                    return;
                };
                let Ok(mut staged) = read_staging_trees(&*txn, &self.dbs) else {
                    return;
                };
                // Only drop `staging_name` if it is STILL registered as our staging tree AND is NOT
                // a live active index tree (protects against a concurrent `swap_index_tree` that
                // reclaimed our staging tree and promoted the same generation name as live!).
                let is_tracked_staging = staged.iter().any(|t| t == staging_name);
                let is_live_index = schema.indexes.iter().any(|i| i.tree_name() == staging_name);
                if is_tracked_staging {
                    if !is_live_index {
                        let _ = txn.drop_subdb(staging_name);
                    }
                    staged.retain(|t| t != staging_name);
                    if write_staging_trees(&mut *txn, &self.dbs, &staged).is_ok() {
                        let _ = txn.commit();
                    }
                }
            }
        };

        for _attempt in 0..3 {
            // 1. Reclaim any prior orphaned staging trees, register the new staging tree in `meta`,
            //    and run index initialization (e.g. order collator stamp).
            let (staging_gen, staging_name, type_id, base_commit_seq, base_schema_epoch) = {
                let (mut txn, _) = self.begin_write_with_fresh_schema()?;
                txn.mark_maintains()?;
                let schema = load_schema(&*txn, &self.dbs)?;
                reclaim_staging_trees(&mut *txn, &self.dbs, &schema)?;
                let idx_pos = schema.indexes.iter().position(|i| i.id == index_id).ok_or_else(|| {
                    ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0))
                })?;
                let def = &schema.indexes[idx_pos];
                let type_id = def.type_id;
                let staging_gen = def
                    .tree_gen
                    .checked_add(1)
                    .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "index tree generation overflow"))?;
                let staging_name = index_tree_name(index_id, staging_gen);
                let _ = txn.drop_subdb(&staging_name)?;
                let staging_db = txn.open_subdb(&staging_name, DbFlags::DEFAULT)?;
                init(&mut *txn, &schema, &self.dbs, def, staging_db)?;
                let base_commit_seq = read_commit_seq(&*txn, &self.dbs)?;
                let base_schema_epoch = schema.epoch;
                write_staging_trees(&mut *txn, &self.dbs, std::slice::from_ref(&staging_name))?;
                txn.commit()?;
                (staging_gen, staging_name, type_id, base_commit_seq, base_schema_epoch)
            };

            // 2. Populate `staging_name` in bounded chunks, swapping atomically on the final chunk.
            let mut after: Option<EntityKey> = None;
            loop {
                let (mut txn, _) = match self.begin_write_with_fresh_schema() {
                    Ok(pair) => pair,
                    Err(err) => {
                        cleanup_staging(&staging_name);
                        return Err(err);
                    }
                };
                if let Err(err) = txn.mark_maintains() {
                    drop(txn);
                    cleanup_staging(&staging_name);
                    return Err(err.into());
                }
                let cur_commit_seq = match read_commit_seq(&*txn, &self.dbs) {
                    Ok(s) => s,
                    Err(err) => {
                        drop(txn);
                        cleanup_staging(&staging_name);
                        return Err(err);
                    }
                };
                let cur_schema_epoch = match read_schema_epoch(&*txn, &self.dbs) {
                    Ok(e) => e,
                    Err(err) => {
                        drop(txn);
                        cleanup_staging(&staging_name);
                        return Err(err);
                    }
                };
                if (cur_commit_seq, cur_schema_epoch) != (base_commit_seq, base_schema_epoch) {
                    drop(txn);
                    cleanup_staging(&staging_name);
                    break;
                }
                // Verify our staging tree was NOT reclaimed mid-rebuild by a concurrent writable
                // opener or sibling chunked rebuild (which commit without bumping `commit_seq` / `schema_epoch`).
                let staged_now = match read_staging_trees(&*txn, &self.dbs) {
                    Ok(s) => s,
                    Err(err) => {
                        drop(txn);
                        cleanup_staging(&staging_name);
                        return Err(err);
                    }
                };
                if !staged_now.iter().any(|t| t == &staging_name) {
                    drop(txn);
                    break;
                }
                let mut schema = match load_schema(&*txn, &self.dbs) {
                    Ok(s) => s,
                    Err(err) => {
                        drop(txn);
                        cleanup_staging(&staging_name);
                        return Err(err);
                    }
                };
                let Some(idx_pos) = schema.indexes.iter().position(|i| i.id == index_id) else {
                    drop(txn);
                    cleanup_staging(&staging_name);
                    return Err(ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)));
                };
                // Use `open_subdb_existing` (NEVER `open_subdb`) so a dropped staging tree is
                // detected and retried rather than silently recreated empty!
                let staging_db = match txn.open_subdb_existing(&staging_name, DbFlags::DEFAULT) {
                    Ok(Some(db)) => db,
                    Ok(None) => {
                        drop(txn);
                        break;
                    }
                    Err(err) => {
                        drop(txn);
                        cleanup_staging(&staging_name);
                        return Err(err.into());
                    }
                };
                let keys = match scan_type_keys_in_range(&*txn, &self.dbs, type_id, after, None, chunk_size + 1) {
                    Ok(k) => k,
                    Err(err) => {
                        drop(txn);
                        cleanup_staging(&staging_name);
                        return Err(err);
                    }
                };
                let has_more = keys.len() > chunk_size;
                let batch = if has_more { &keys[..chunk_size] } else { &keys[..] };
                if let Err(err) = chunk(&mut *txn, &schema, &self.dbs, &schema.indexes[idx_pos], staging_db, batch) {
                    drop(txn);
                    cleanup_staging(&staging_name);
                    return Err(err);
                }

                if has_more {
                    after = batch.last().copied();
                    if let Err(err) = txn.commit() {
                        cleanup_staging(&staging_name);
                        return Err(err.into());
                    }
                } else {
                    // Final atomic swap commit: flip active `tree_gen`, clear staging list, drop old tree.
                    let old_name = schema.indexes[idx_pos].tree_name();
                    let finalize_res = (|| -> Result<(MaintReceipt, CompiledSchema)> {
                        schema.indexes[idx_pos].tree_gen = staging_gen;
                        schema.epoch = schema.epoch.saturating_add(1);
                        let _ = txn.drop_subdb(&old_name)?;
                        let mut staged = read_staging_trees(&*txn, &self.dbs)?;
                        staged.retain(|t| t != &staging_name);
                        write_staging_trees(&mut *txn, &self.dbs, &staged)?;
                        finish(&mut *txn, &self.dbs, index_id)?;

                        let seq = self.next_commit_seq(&*txn)?;
                        let maint_seq = bump_maint_seq(&mut *txn, &self.dbs)?;
                        persist_schema(&mut *txn, &self.dbs, &schema, seq)?;
                        let schema_epoch = schema.epoch;
                        let receipt = txn.commit()?;
                        Ok((MaintReceipt { seq, schema_epoch, maint_seq, receipt }, schema))
                    })();
                    match finalize_res {
                        Ok((mr, next_schema)) => {
                            self.publish_schema_monotonic(Arc::new(next_schema));
                            return Ok(mr);
                        }
                        Err(err) => {
                            cleanup_staging(&staging_name);
                            return Err(err);
                        }
                    }
                }
            }
        }

        // Contended fallback: single-transaction atomic ping-pong rebuild guarantees progress.
        let ((), mr) = self.swap_index_tree(index_id, |txn, schema, dbs, _old_db, staging_db| {
            let def = schema
                .index_by_id(index_id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index id {}", index_id.0)))?;
            init(txn, schema, dbs, def, staging_db)?;
            let keys = scan_type_keys(txn, dbs, def.type_id)?;
            chunk(txn, schema, dbs, def, staging_db, &keys)?;
            finish(txn, dbs, index_id)
        })?;
        Ok(mr)
    }

    /// Runs a lock-order-safe maintenance write transaction (used by chunked index builders,
    /// `rebuild()`, vector drain, and ping-pong compaction) with zero schema-epoch TOCTOU
    /// and exact atomic `(seq, schema_epoch, maint_seq)` capture.
    pub fn run_maintenance_write<T, F>(&self, mut f: F) -> Result<(T, MaintReceipt)>
    where
        F: FnMut(&mut S::RwTxn, &Arc<CompiledSchema>, &SystemDbs) -> Result<T>,
    {
        let (mut txn, schema) = self.begin_write_with_fresh_schema()?;
        let out = f(&mut *txn, &schema, &self.dbs)?;
        let seq = read_commit_seq(&*txn, &self.dbs)?;
        let maint_seq = bump_maint_seq(&mut *txn, &self.dbs)?;
        let schema_epoch = schema.epoch;
        let receipt = txn.commit()?;
        Ok((out, MaintReceipt { seq, schema_epoch, maint_seq, receipt }))
    }

    /// Runs a conditional maintenance write transaction: if `f` returns `Ok(None)` (e.g. a concurrent
    /// drainer already finished the pending work), the transaction aborts cleanly without bumping
    /// `maint_seq` or committing.
    pub fn run_maintenance_write_opt<T, F>(&self, mut f: F) -> Result<Option<(T, MaintReceipt)>>
    where
        F: FnMut(&mut S::RwTxn, &Arc<CompiledSchema>, &SystemDbs) -> Result<Option<T>>,
    {
        let (mut txn, schema) = self.begin_write_with_fresh_schema()?;
        let Some(out) = f(&mut *txn, &schema, &self.dbs)? else {
            drop(txn);
            return Ok(None);
        };
        let seq = read_commit_seq(&*txn, &self.dbs)?;
        let maint_seq = bump_maint_seq(&mut *txn, &self.dbs)?;
        let schema_epoch = schema.epoch;
        let receipt = txn.commit()?;
        Ok(Some((out, MaintReceipt { seq, schema_epoch, maint_seq, receipt })))
    }

    /// Executes a binary `elmdb-wire` batch frame in one atomic commit.
    pub fn execute_wire_batch(&self, frame: &[u8]) -> Result<BatchOutcome> {
        let decoded = decode_batch(frame)?;
        self.execute_batch_with_flags(&decoded.ops, decoded.return_flags)
    }

    /// Executes a slice of `WireOp`s (supporting `EntityTarget::BatchSlot` intra-batch refs)
    /// in one atomic commit through `CommitPipeline` -> `ProjectionSink` -> `beforeCommit` cascade.
    pub fn execute_batch(&self, ops: &[WireOp]) -> Result<BatchOutcome> {
        self.execute_batch_with_flags(ops, CommitReturnFlags::RESULTS.union(CommitReturnFlags::FULL_CHANGESET))
    }

    pub fn execute_batch_with_flags(&self, ops: &[WireOp], flags: CommitReturnFlags) -> Result<BatchOutcome> {
        let (txn, schema) = self.begin_write_with_fresh_schema()?;
        let (txn, _writer_guard) = txn.into_parts();
        let prev_commit_seq = read_commit_seq(&txn, &self.dbs)?;
        let commit_seq = self.next_commit_seq(&txn)?;
        let now_ms = self.clock.now_ms();

        let mut ctx = TxnCtx {
            engine: EngineRef::Borrowed(self),
            txn,
            _writer_guard,
            schema,
            prev_commit_seq,
            commit_seq,
            write_upgraded: true,
            now_ms,
            dirty: false,
            total_deltas: DeltaBatch::new(),
            round_deltas: DeltaBatch::new(),
            active_hook_deltas: None,
            round_touched_types: TypeMask::empty(),
            pending_deltas: DeltaBatch::new(),
            saved_marks: Vec::new(),
            delta_undo: Vec::new(),
            hooks_invoked: false,
        };

        let mut batch_slots: Vec<(EntityKey, String)> = Vec::new();
        for op in ops {
            ctx.apply_op(op, &mut batch_slots)?;
        }
        ctx.flush_projections()?;
        ctx.run_before_commit_cascade()?;

        let created_ids: Vec<String> = batch_slots.into_iter().map(|(_, id)| id).collect();
        match ctx.finish_and_commit(flags.contains(CommitReturnFlags::FULL_CHANGESET))? {
            Some((committed_seq, receipt, summary_out)) => {
                Ok(BatchOutcome { commit_seq: committed_seq, receipt, created_ids, summary: summary_out })
            }
            None => {
                let (current_seq, txnid) = self
                    .store
                    .with_read(|ro| -> Result<(u64, u64)> { Ok((read_commit_seq(ro, &self.dbs)?, ro.txnid())) })?;
                Ok(BatchOutcome {
                    commit_seq: current_seq,
                    receipt: CommitReceipt { txnid },
                    created_ids,
                    summary: None,
                })
            }
        }
    }

    /// Begins an owned `'static` (but `!Send`) write `TxnCtx` for callback-scoped synchronous
    /// `Database::transact(fn)` with native nested savepoints and full read-your-own-writes.
    pub fn begin_owned_txn(self: &Arc<Self>) -> Result<TxnCtx<'static, S, C>>
    where
        S: 'static,
        C: 'static,
    {
        let (txn, schema) = self.begin_write_with_fresh_schema_mode(true)?;
        let (txn, _writer_guard) = txn.into_parts();
        let is_lazy = txn.reads_from_seq().is_some() && txn.commit_seq_override().is_none();
        let (prev_commit_seq, commit_seq, write_upgraded) = if is_lazy {
            (0, 0, false)
        } else {
            let prev = read_commit_seq(&txn, &self.dbs)?;
            let next = self.next_commit_seq(&txn)?;
            (prev, next, true)
        };
        let now_ms = self.clock.now_ms();
        Ok(TxnCtx {
            engine: EngineRef::Owned(Arc::clone(self)),
            txn,
            _writer_guard,
            schema,
            prev_commit_seq,
            commit_seq,
            write_upgraded,
            now_ms,
            dirty: false,
            total_deltas: DeltaBatch::new(),
            round_deltas: DeltaBatch::new(),
            active_hook_deltas: None,
            round_touched_types: TypeMask::empty(),
            pending_deltas: DeltaBatch::new(),
            saved_marks: Vec::new(),
            delta_undo: Vec::new(),
            hooks_invoked: false,
        })
    }
}

/// Specification for one primary entity restored internally by `dump::load`.
#[derive(Debug, Clone)]
pub struct LoadedEntitySpec {
    pub key: EntityKey,
    pub id: String,
    pub type_name: String,
    pub trashed: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub trashed_at_ms: i64,
    /// Declared field values (may include `String(ext_id)` for live `EntityRef`s or `DanglingRef(ext_id)`
    /// for explicitly dangling refs; retired `__archived_*` fields are restored in `restore_loaded_retired_fields`).
    pub fields: Vec<(String, CanonicalValue)>,
    pub extra: BTreeMap<String, CanonicalValue>,
}

/// Specification for one primary relation restored internally by `dump::load`.
#[derive(Debug, Clone)]
pub struct LoadedRelationSpec {
    pub key: RelKey,
    pub rel_kind: String,
    pub source_id: String,
    pub target_id: String,
    pub weight: f64,
    pub created_at_ms: i64,
    pub info: Option<CanonicalValue>,
}

fn validate_external_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > MAX_EXT_ID_BYTES {
        return Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            format!("external ID length {} out of 1..={MAX_EXT_ID_BYTES}", id.len()),
        ));
    }
    if id.contains('\0') {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "external ID cannot contain NUL byte"));
    }
    if id.starts_with("__deleted:") {
        return Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            "external ID cannot start with reserved prefix '__deleted:'",
        ));
    }
    Ok(())
}

fn validate_field_kind_with_resolver<F>(
    kind: &FieldKind,
    val: &CanonicalValue,
    path: &str,
    allow_dangling: bool,
    resolve_ref: &mut F,
) -> Result<CanonicalValue>
where
    F: FnMut(&[TypeId], &str) -> Result<EntityKey>,
{
    match (kind, val) {
        (FieldKind::String, CanonicalValue::String(_))
        | (FieldKind::Boolean, CanonicalValue::Bool(_))
        | (FieldKind::Bytes, CanonicalValue::Bytes(_))
        | (FieldKind::Timestamp, CanonicalValue::Timestamp { .. }) => Ok(val.clone()),
        (FieldKind::Object, CanonicalValue::Object(_)) | (FieldKind::Any, _) => {
            if val.contains_internal_ref() {
                return Err(ElmdbError::new(
                    ErrorCode::ValidationFailed,
                    format!("field '{path}' cannot contain internal EntityRef/DanglingRef"),
                ));
            }
            Ok(val.clone())
        }
        (FieldKind::Timestamp, CanonicalValue::Int(ms)) => Ok(CanonicalValue::Timestamp { ms: *ms, ns: 0 }),
        (FieldKind::Number, CanonicalValue::Int(i)) => Ok(CanonicalValue::Int(*i)),
        (FieldKind::Number, CanonicalValue::Float(f)) => CanonicalValue::float(*f),
        (FieldKind::Int64, CanonicalValue::Int(_)) => Ok(val.clone()),
        (FieldKind::Integer, CanonicalValue::Int(i))
            if (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(i) =>
        {
            Ok(CanonicalValue::Int(*i))
        }
        (FieldKind::Integer, CanonicalValue::Float(f))
            if f.fract() == 0.0 && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(f) =>
        {
            Ok(CanonicalValue::Int(*f as i64))
        }
        (FieldKind::Enum(allowed), CanonicalValue::String(s)) if allowed.iter().any(|a| a == s) => {
            Ok(CanonicalValue::String(s.clone()))
        }
        (FieldKind::Ref { to, .. }, CanonicalValue::String(ext_id)) => {
            let target_key = resolve_ref(to, ext_id)?;
            Ok(CanonicalValue::EntityRef(target_key.0))
        }
        (FieldKind::Ref { .. }, CanonicalValue::DanglingRef(ext)) if allow_dangling => {
            Ok(CanonicalValue::DanglingRef(ext.clone()))
        }
        (FieldKind::Ref { .. }, CanonicalValue::EntityRef(_) | CanonicalValue::DanglingRef(_)) => Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            format!(
                "field '{path}' does not accept raw internal EntityRef/DanglingRef in client writes; pass an external ID string"
            ),
        )),
        (FieldKind::List(elem_kind), CanonicalValue::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(validate_field_kind_with_resolver(elem_kind, item, path, allow_dangling, resolve_ref)?);
            }
            Ok(CanonicalValue::Array(out))
        }
        _ => Err(ElmdbError::new(
            ErrorCode::ValidationFailed,
            format!("value does not match declared field type for '{path}'"),
        )),
    }
}

fn validate_and_resolve_loaded_field<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    kind: &FieldKind,
    val: &CanonicalValue,
    path: &str,
) -> Result<CanonicalValue> {
    validate_field_kind_with_resolver(kind, val, path, true, &mut |to, ext_id| {
        let target_key = lookup_ext_id_in_txn(txn, dbs, ext_id)?.ok_or_else(|| {
            ElmdbError::new(ErrorCode::EntityNotFound, format!("loaded ref target '{ext_id}' not found"))
        })?;
        let raw = txn
            .get(dbs.entities, &target_key.to_ne_bytes())?
            .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "missing entity row for ext_id"))?;
        let (hdr, _) = decode_row_header(&raw)?;
        if !to.contains(&hdr.type_id) {
            return Err(ElmdbError::new(
                ErrorCode::ValidationFailed,
                format!("loaded ref target '{ext_id}' has disallowed type"),
            ));
        }
        Ok(target_key)
    })
}

/// Reads the persisted `(next_entity_key, next_rel_key)` sequence high-water marks in `txn`.
pub fn read_sequence_hwms_in_txn<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<(u64, u64)> {
    let entity_hwm = match txn.get(dbs.sequences, SEQ_ENTITY_KEY)? {
        Some(bytes) => decode_u64_le(&bytes, "SEQ_ENTITY_KEY")?,
        None => 0,
    };
    let rel_hwm = match txn.get(dbs.sequences, SEQ_REL_KEY)? {
        Some(bytes) => decode_u64_le(&bytes, "SEQ_REL_KEY")?,
        None => 0,
    };
    Ok((entity_hwm, rel_hwm))
}

impl<S: KvStore, C: Clock> Engine<S, C> {
    /// Restores primary entities with their exact `EntityKey`s, `SEQ_ENTITY_KEY` high-water mark,
    /// `ext_id`, `type_list`, live `EntityRef`s, preserved `DanglingRef`s (never re-bound to reused IDs),
    /// `ref_in`, `extra`, trashed flags, and timestamps.
    ///
    /// Used exclusively by `dump::load` (which subsequently runs `db.rebuild(None)`).
    pub fn restore_loaded_entities(&self, entities: &[LoadedEntitySpec], next_entity_key_hwm: u64) -> Result<()> {
        for e in entities {
            validate_external_id(&e.id)?;
            if e.key.0 == 0 {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "loaded EntityKey must be >= 1"));
            }
            for (k, v) in &e.extra {
                if k == "__proto__" || k.starts_with("__archived_") {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!("reserved field name '{k}' is not permitted"),
                    ));
                }
                v.validate_canonical()?;
                if v.contains_internal_ref() {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!("extra field '{k}' cannot contain internal EntityRef/DanglingRef"),
                    ));
                }
            }
        }
        let (_, _) = self.run_maintenance_write(|txn, schema, dbs| {
            let seq = read_commit_seq(txn, dbs)?;
            let mut max_key = next_entity_key_hwm;
            // Pass 1: register `ext_id`, `type_list`, and stub entity headers so forward/cyclic refs
            // resolve cleanly in Pass 2.
            for e in entities {
                let tdef = schema.type_by_name_any(&e.type_name).ok_or_else(|| {
                    ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{}' in dump", e.type_name))
                })?;
                max_key = max_key.max(e.key.0);
                if !txn.put_no_overwrite(dbs.ext_id, e.id.as_bytes(), &e.key.0.to_le_bytes())? {
                    return Err(ElmdbError::new(
                        ErrorCode::EntityAlreadyExists,
                        format!("duplicate external ID '{}' in dump", e.id),
                    ));
                }
                let mut stub = PackedRow {
                    header: RowHeader::new(
                        tdef.id,
                        0,
                        e.id.clone(),
                        seq,
                        e.created_at_ms,
                        e.updated_at_ms,
                        e.trashed_at_ms,
                    ),
                    fields: BTreeMap::new(),
                    extra: BTreeMap::new(),
                };
                apply_entity_trash_state(
                    txn,
                    dbs,
                    tdef.id,
                    e.key,
                    TrashTransition::Create { row: &mut stub, trashed: e.trashed },
                )?;
                let enc_stub = encode_row(&stub)?;
                if !txn.put_no_overwrite(dbs.entities, &e.key.to_ne_bytes(), &enc_stub.row_bytes)? {
                    return Err(ElmdbError::new(
                        ErrorCode::EntityAlreadyExists,
                        format!("duplicate EntityKey {} in dump", e.key.0),
                    ));
                }
            }

            // Pass 2: validate/resolve declared fields (including live EntityRef & preserved DanglingRef),
            // write `ref_in`, blobs, and final packed rows.
            for e in entities {
                let tdef = schema.type_by_name_any(&e.type_name).expect("type validated in pass 1");
                let mut declared = BTreeMap::new();
                let mut seen_fields: FxHashSet<&str> = FxHashSet::default();
                for (fname, raw_val) in &e.fields {
                    if !seen_fields.insert(fname.as_str()) {
                        return Err(ElmdbError::new(
                            ErrorCode::ValidationFailed,
                            format!("duplicate field '{fname}' on loaded entity '{}'", e.id),
                        ));
                    }
                    raw_val.validate_canonical()?;
                    let fdef = tdef
                        .field_by_name(fname)
                        .or_else(|| tdef.fields().iter().rev().find(|f| f.name == *fname))
                        .ok_or_else(|| {
                            ElmdbError::new(
                                ErrorCode::UnknownField,
                                format!("unknown field '{fname}' on type '{}'", e.type_name),
                            )
                        })?;
                    let resolved = if matches!(raw_val, CanonicalValue::Null) {
                        if !fdef.nullable {
                            return Err(ElmdbError::new(
                                ErrorCode::ValidationFailed,
                                format!("field '{}.{fname}' is not nullable", e.type_name),
                            ));
                        }
                        CanonicalValue::Null
                    } else {
                        validate_and_resolve_loaded_field(txn, dbs, &fdef.kind, raw_val, fname)?
                    };
                    let mut refs = FxHashSet::default();
                    collect_entity_refs(&resolved, fdef.id, &mut refs);
                    for (target_key, fid) in refs {
                        txn.put(dbs.adj, &ref_in_key(target_key, e.key, fid), &[])?;
                    }
                    declared.insert(fdef.id, resolved);
                }
                let mut row = PackedRow {
                    header: RowHeader::new(
                        tdef.id,
                        declared.len() as u16,
                        e.id.clone(),
                        seq,
                        e.created_at_ms,
                        e.updated_at_ms,
                        e.trashed_at_ms,
                    ),
                    fields: declared,
                    extra: e.extra.clone(),
                };
                apply_entity_trash_state(
                    txn,
                    dbs,
                    tdef.id,
                    e.key,
                    TrashTransition::StampUnchanged { row: &mut row, trashed: e.trashed },
                )?;
                let enc = encode_row(&row)?;
                for (fid, blob_bytes) in enc.blobs {
                    txn.put(dbs.blobs, &blob_key(e.key, fid), &blob_bytes)?;
                }
                txn.put(dbs.entities, &e.key.to_ne_bytes(), &enc.row_bytes)?;
            }

            let cur_hwm = match txn.get(dbs.sequences, SEQ_ENTITY_KEY)? {
                Some(bytes) => decode_u64_le(&bytes, "SEQ_ENTITY_KEY")?,
                None => 0,
            };
            let final_hwm = cur_hwm.max(max_key);
            txn.put(dbs.sequences, SEQ_ENTITY_KEY, &final_hwm.to_le_bytes())?;
            Ok(())
        })?;
        Ok(())
    }

    /// Restores primary relations with their exact `RelKey`s, `SEQ_REL_KEY` high-water mark,
    /// `adj` out/in/by_kind entries, and timestamps inside `retry_on_map_full`.
    pub fn restore_loaded_relations(&self, relations: &[LoadedRelationSpec], next_rel_key_hwm: u64) -> Result<()> {
        for r in relations {
            if r.key.0 == 0 {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "loaded RelKey must be >= 1"));
            }
            if !r.weight.is_finite() {
                return Err(ElmdbError::new(ErrorCode::ValidationFailed, "relation weight must be finite"));
            }
            if let Some(ref info) = r.info {
                info.validate_canonical()?;
                if info.contains_internal_ref() {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        "relation info cannot contain internal EntityRef/DanglingRef",
                    ));
                }
            }
        }
        let (_, _) = self.run_maintenance_write(|txn, schema, dbs| {
            let mut max_rel_key = next_rel_key_hwm;
            for r in relations {
                let rdef = schema.relation_by_name_any(&r.rel_kind).ok_or_else(|| {
                    ElmdbError::new(ErrorCode::UnknownRelation, format!("unknown relation '{}' in dump", r.rel_kind))
                })?;
                let norm_weight = if r.weight == 0.0 { 0.0 } else { r.weight };
                if !rdef.weighted && norm_weight != 1.0 {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!("relation '{}' is unweighted", rdef.name),
                    ));
                }
                let src = lookup_ext_id_in_txn(txn, dbs, &r.source_id)?.ok_or_else(|| {
                    ElmdbError::new(
                        ErrorCode::EntityNotFound,
                        format!("loaded relation source '{}' not found", r.source_id),
                    )
                })?;
                let dst = lookup_ext_id_in_txn(txn, dbs, &r.target_id)?.ok_or_else(|| {
                    ElmdbError::new(
                        ErrorCode::EntityNotFound,
                        format!("loaded relation target '{}' not found", r.target_id),
                    )
                })?;
                let src_raw = txn.get(dbs.entities, &src.to_ne_bytes())?.ok_or_else(|| {
                    ElmdbError::new(ErrorCode::EntityNotFound, format!("loaded source entity {src:?} not found"))
                })?;
                let dst_raw = txn.get(dbs.entities, &dst.to_ne_bytes())?.ok_or_else(|| {
                    ElmdbError::new(ErrorCode::EntityNotFound, format!("loaded target entity {dst:?} not found"))
                })?;
                let (src_hdr, _) = decode_row_header(&src_raw)?;
                let (dst_hdr, _) = decode_row_header(&dst_raw)?;
                if !rdef.endpoints.is_empty() && !rdef.endpoints.contains(&(src_hdr.type_id, dst_hdr.type_id)) {
                    return Err(ElmdbError::new(
                        ErrorCode::EndpointMismatch,
                        format!("relation '{}' does not allow these endpoint types", rdef.name),
                    ));
                }
                check_cardinality_in_txn(txn, dbs, rdef, src, dst)?;
                if rdef.acyclic && (src == dst || reachable_via_in_txn(txn, dbs, rdef.id, dst, src)?) {
                    return Err(ElmdbError::new(
                        ErrorCode::CycleDetected,
                        format!("relation '{}' would introduce a cycle", rdef.name),
                    ));
                }
                max_rel_key = max_rel_key.max(r.key.0);
                let edge = PackedEdge {
                    key: r.key,
                    kind: rdef.id,
                    src,
                    dst,
                    weight: norm_weight,
                    created_at_ms: r.created_at_ms,
                    info: r.info.clone(),
                };
                if !txn.put_no_overwrite(dbs.relations, &r.key.to_ne_bytes(), &edge.encode())? {
                    return Err(ElmdbError::new(
                        ErrorCode::RelationAlreadyExists,
                        format!("duplicate RelKey {} in dump", r.key.0),
                    ));
                }
                let mut val = [0u8; 16];
                val[0..8].copy_from_slice(&edge.dst.to_be_bytes());
                val[8..16].copy_from_slice(&edge.weight.to_bits().to_le_bytes());
                txn.put(dbs.adj, &adj_key(TAG_ADJ_OUT, edge.src, edge.kind, edge.key), &val)?;
                val[0..8].copy_from_slice(&edge.src.to_be_bytes());
                txn.put(dbs.adj, &adj_key(TAG_ADJ_IN, edge.dst, edge.kind, edge.key), &val)?;
                txn.put(dbs.adj, &adj_by_kind_key(edge.kind, edge.key), &[])?;
            }
            let cur_hwm = match txn.get(dbs.sequences, SEQ_REL_KEY)? {
                Some(bytes) => decode_u64_le(&bytes, "SEQ_REL_KEY")?,
                None => 0,
            };
            let final_hwm = cur_hwm.max(max_rel_key);
            txn.put(dbs.sequences, SEQ_REL_KEY, &final_hwm.to_le_bytes())?;
            Ok(())
        })?;
        Ok(())
    }

    /// Restores retired `__archived_*` declared field definitions, their per-entity values, and
    /// per-field `archived: true` flags on archived types during lossless `dump::load` inside
    /// `retry_on_map_full` with fresh on-disk schema reads and monotonic schema publication.
    pub fn restore_loaded_retired_fields(
        &self,
        retired_defs: &[(String, String, crate::catalog::RawField)],
        retired_values: &[(String, Vec<(String, CanonicalValue)>)],
        archived_type_fields: &[(String, String)],
    ) -> Result<()> {
        if retired_defs.is_empty() && retired_values.is_empty() && archived_type_fields.is_empty() {
            return Ok(());
        }
        for (tname, fname, _) in retired_defs {
            if !fname.starts_with("__archived_")
                || fname.len() > crate::catalog::MAX_SYNTHETIC_ARCHIVED_NAME_LEN
                || fname.contains('\0')
            {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidSchema,
                    format!("invalid retired archived field name '{tname}.{fname}'"),
                ));
            }
        }
        let (mut txn, _) = self.begin_write_with_fresh_schema()?;
        let mut next_schema = load_schema(&*txn, &self.dbs)?;
        let type_name_to_id: BTreeMap<String, TypeId> =
            next_schema.types.iter().map(|t| (t.name.clone(), t.id)).collect();
        for (type_name, retired_name, rfield) in retired_defs {
            let td = next_schema.types.iter_mut().find(|t| t.name == *type_name).ok_or_else(|| {
                ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}' for retired field"))
            })?;
            if td.fields().iter().any(|f| f.name == *retired_name) {
                continue;
            }
            let kind = crate::catalog::compile_detached_field_kind(
                &rfield.kind,
                &type_name_to_id,
                true,
                &format!("types.{type_name}.fields.{retired_name}"),
            )?;
            let fid = FieldId(td.next_field_id);
            td.next_field_id = td
                .next_field_id
                .checked_add(1)
                .ok_or_else(|| ElmdbError::new(ErrorCode::InvalidSchema, "FieldId u16 space exhausted"))?;
            td.fields_mut().push(FieldDef {
                id: fid,
                name: retired_name.clone(),
                kind,
                optional: rfield.optional,
                nullable: rfield.nullable,
                archived: true,
            });
        }
        for (type_name, fname) in archived_type_fields {
            if let Some(td) = next_schema.types.iter_mut().find(|t| t.archived && t.name == *type_name) {
                for f in td.fields_mut() {
                    if f.name == *fname {
                        f.archived = true;
                    }
                }
            }
        }
        next_schema.epoch = next_schema.epoch.saturating_add(1);
        let seq = self.next_commit_seq(&*txn)?;
        persist_schema(&mut *txn, &self.dbs, &next_schema, seq)?;
        let next_maint = read_maint_seq(&*txn, &self.dbs)?.saturating_add(1);
        txn.put(self.dbs.meta, META_MAINT_SEQ_KEY, &next_maint.to_le_bytes())?;

        for (ext_id, field_vals) in retired_values {
            let Some(key) = lookup_ext_id_in_txn(&*txn, &self.dbs, ext_id)? else {
                continue;
            };
            let Some(raw) = txn.get(self.dbs.entities, &key.to_ne_bytes())? else {
                continue;
            };
            let prev_blobs: FxHashSet<FieldId> = blob_field_ids_of(&raw)?.into_iter().collect();
            let mut packed = decode_row(&raw, |fid| {
                Ok(txn.get(self.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
            })?;
            let Some(td) = next_schema.type_by_id(packed.header.type_id) else {
                continue;
            };
            for (fname, raw_val) in field_vals {
                raw_val.validate_canonical()?;
                let Some(fdef) = td.fields().iter().find(|f| f.archived && f.name == *fname) else {
                    continue;
                };
                let resolved = if matches!(raw_val, CanonicalValue::Null) {
                    CanonicalValue::Null
                } else {
                    validate_and_resolve_loaded_field(&*txn, &self.dbs, &fdef.kind, raw_val, fname)?
                };
                let mut refs = FxHashSet::default();
                collect_entity_refs(&resolved, fdef.id, &mut refs);
                for (target_key, fid) in refs {
                    txn.put(self.dbs.adj, &ref_in_key(target_key, key, fid), &[])?;
                }
                packed.fields.insert(fdef.id, resolved);
            }
            packed.header.field_count = packed.fields.len() as u16;
            let enc = encode_row(&packed)?;
            let new_blob_set: FxHashSet<FieldId> = enc.blob_field_ids.iter().copied().collect();
            for (fid, blob_bytes) in enc.blobs {
                txn.put(self.dbs.blobs, &blob_key(key, fid), &blob_bytes)?;
            }
            for old_fid in prev_blobs {
                if !new_blob_set.contains(&old_fid) {
                    txn.del(self.dbs.blobs, &blob_key(key, old_fid))?;
                }
            }
            txn.put(self.dbs.entities, &key.to_ne_bytes(), &enc.row_bytes)?;
        }

        txn.commit()?;
        self.publish_schema_monotonic(Arc::new(next_schema));
        Ok(())
    }

    /// Restores schemaless `additionalFields` (`packed.extra`) onto loaded entities inside a single
    /// maintenance transaction (used by `dump::load` so extra fields — including those shadowing
    /// archived declared fields or residing on trashed/archived rows — round-trip with exact storage tier).
    pub fn restore_loaded_extra_fields(&self, extras: &[(String, BTreeMap<String, CanonicalValue>)]) -> Result<()> {
        if extras.is_empty() {
            return Ok(());
        }
        for (_, fields) in extras {
            for (k, v) in fields {
                if k == "__proto__" || k.starts_with("__archived_") {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!("reserved field name '{k}' is not permitted"),
                    ));
                }
                v.validate_canonical()?;
                if v.contains_internal_ref() {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!("extra field '{k}' cannot contain internal EntityRef/DanglingRef"),
                    ));
                }
            }
        }
        let (_, _) = self.run_maintenance_write(|txn, _schema, dbs| {
            for (ext_id, extra_fields) in extras {
                let Some(key) = lookup_ext_id_in_txn(txn, dbs, ext_id)? else {
                    continue;
                };
                let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
                    continue;
                };
                let prev_blobs: FxHashSet<FieldId> = blob_field_ids_of(&raw)?.into_iter().collect();
                let mut packed = decode_row(&raw, |fid| {
                    Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
                })?;
                for (k, v) in extra_fields {
                    packed.extra.insert(k.clone(), v.clone());
                }
                let enc = encode_row(&packed)?;
                let new_blob_set: FxHashSet<FieldId> = enc.blob_field_ids.iter().copied().collect();
                for (fid, blob_bytes) in enc.blobs {
                    txn.put(dbs.blobs, &blob_key(key, fid), &blob_bytes)?;
                }
                for old_fid in prev_blobs {
                    if !new_blob_set.contains(&old_fid) {
                        txn.del(dbs.blobs, &blob_key(key, old_fid))?;
                    }
                }
                txn.put(dbs.entities, &key.to_ne_bytes(), &enc.row_bytes)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Restores persisted entity and relation timestamps during lossless `dump::load` without
    /// altering field payloads, edges, or derived projections.
    pub fn restore_loaded_timestamps(
        &self,
        entity_timestamps: &[(String, i64, i64, i64)],
        edge_timestamps: &[(String, String, String, i64)],
    ) -> Result<()> {
        use std::collections::VecDeque;

        if entity_timestamps.is_empty() && edge_timestamps.is_empty() {
            return Ok(());
        }
        let (_, _) = self.run_maintenance_write(|txn, schema, dbs| {
            for (ext_id, created_at_ms, updated_at_ms, trashed_at_ms) in entity_timestamps {
                let Some(key) = lookup_ext_id_in_txn(txn, dbs, ext_id)? else {
                    continue;
                };
                let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
                    continue;
                };
                let mut raw_owned = raw.into_owned();
                patch_row_timestamps_in_place(&mut raw_owned, *created_at_ms, *updated_at_ms, *trashed_at_ms)?;
                txn.put(dbs.entities, &key.to_ne_bytes(), &raw_owned)?;
            }

            if !edge_timestamps.is_empty() {
                let mut queues: FxHashMap<(RelKindId, EntityKey, EntityKey), VecDeque<i64>> = FxHashMap::default();
                for (rel_kind, src_ext, dst_ext, created_at_ms) in edge_timestamps {
                    let Some(rdef) = schema.relations.iter().find(|r| r.name == *rel_kind) else {
                        continue;
                    };
                    let Some(src) = lookup_ext_id_in_txn(txn, dbs, src_ext)? else {
                        continue;
                    };
                    let Some(dst) = lookup_ext_id_in_txn(txn, dbs, dst_ext)? else {
                        continue;
                    };
                    queues.entry((rdef.id, src, dst)).or_default().push_back(*created_at_ms);
                }
                let mut updates: Vec<(RelKey, Vec<u8>)> = Vec::new();
                {
                    let mut cur = txn.cursor(dbs.relations)?;
                    let mut item = cur.first()?;
                    while let Some((k, v)) = item {
                        if k.len() == 8 {
                            let rk = RelKey::from_ne_bytes(k.as_ref().try_into().expect("8"));
                            let mut edge = PackedEdge::decode(rk, &v)?;
                            if let Some(q) = queues.get_mut(&(edge.kind, edge.src, edge.dst))
                                && let Some(ts) = q.pop_front()
                            {
                                edge.created_at_ms = ts;
                                updates.push((rk, edge.encode()));
                            }
                        }
                        item = cur.next()?;
                    }
                }
                for (rk, bytes) in updates {
                    txn.put(dbs.relations, &rk.to_ne_bytes(), &bytes)?;
                }
            }

            Ok(())
        })?;
        Ok(())
    }

    /// Executes a synchronous read-modify-write transaction with nested savepoints
    /// and a final bounded `beforeCommit` cascade.
    pub fn transact<T, F>(&self, f: F) -> Result<(T, CommitReceipt)>
    where
        F: FnOnce(&mut TxnCtx<'_, S, C>) -> Result<T>,
    {
        let (txn, schema) = self.begin_write_with_fresh_schema()?;
        let (txn, _writer_guard) = txn.into_parts();
        let prev_commit_seq = read_commit_seq(&txn, &self.dbs)?;
        let commit_seq = self.next_commit_seq(&txn)?;
        let now_ms = self.clock.now_ms();

        let mut ctx = TxnCtx {
            engine: EngineRef::Borrowed(self),
            txn,
            _writer_guard,
            schema,
            prev_commit_seq,
            commit_seq,
            write_upgraded: true,
            now_ms,
            dirty: false,
            total_deltas: DeltaBatch::new(),
            round_deltas: DeltaBatch::new(),
            active_hook_deltas: None,
            round_touched_types: TypeMask::empty(),
            pending_deltas: DeltaBatch::new(),
            saved_marks: Vec::new(),
            delta_undo: Vec::new(),
            hooks_invoked: false,
        };

        let value = f(&mut ctx)?;
        ctx.flush_projections()?;
        ctx.run_before_commit_cascade()?;
        match ctx.finish_and_commit(false)? {
            Some((_seq, receipt, _)) => Ok((value, receipt)),
            None => {
                let txnid = self.store.with_read(|ro| -> Result<u64> { Ok(ro.txnid()) })?;
                Ok((value, CommitReceipt { txnid }))
            }
        }
    }

    /// Atomically increments named transactional counter `name` by 1 and returns the new value (`1, 2, ...`).
    pub fn next_counter(&self, name: &str) -> Result<u64> {
        self.next_counter_bounded(name, u64::MAX)
    }

    /// Atomically increments named transactional counter `name` by 1 iff the resulting value is
    /// `<= max_value` (never mutating or committing storage if the bound would be exceeded).
    pub fn next_counter_bounded(&self, name: &str, max_value: u64) -> Result<u64> {
        let mut txn = self.begin_write_txn()?;
        let next = next_counter_bounded_in_txn(&mut *txn, &self.dbs, name, max_value)?;
        txn.commit()?;
        Ok(next)
    }

    /// Reads the current value of named counter `name` (`0` if never incremented).
    pub fn get_counter(&self, name: &str) -> Result<u64> {
        self.store.with_read(|ro| get_counter_in_txn(ro, &self.dbs, name))
    }

    /// Sets named transactional counter `name` to `value`.
    pub fn set_counter(&self, name: &str, value: u64) -> Result<()> {
        let mut txn = self.begin_write_txn()?;
        set_counter_in_txn(&mut *txn, &self.dbs, name, value)?;
        txn.commit()?;
        Ok(())
    }

    /// Lists all named counters (for lossless `dump()`).
    pub fn list_counters(&self) -> Result<BTreeMap<String, u64>> {
        self.store.with_read(|ro| list_counters_in_txn(ro, &self.dbs))
    }

    /// Reads a complete entity row by external ID using a single pinned MVCC snapshot.
    pub fn get_row(&self, ext_id: &str) -> Result<Option<StoredRow>> {
        self.with_read_pinned(|ro, schema| {
            let Some(key_bytes) = ro.get(self.dbs.ext_id, ext_id.as_bytes())? else {
                return Ok(None);
            };
            let key = EntityKey(u64::from_le_bytes(
                key_bytes
                    .as_ref()
                    .try_into()
                    .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt ext_id key bytes"))?,
            ));
            read_stored_row(ro, schema, &self.dbs, key)
        })
    }

    /// Reads a complete entity row by internal `EntityKey(u64)`.
    pub fn get_row_by_key(&self, key: EntityKey) -> Result<Option<StoredRow>> {
        self.with_read_pinned(|ro, schema| read_stored_row(ro, schema, &self.dbs, key))
    }

    /// Reads a single declared field via O(log F) binary search without decoding sibling fields or blobs.
    pub fn get_field(&self, ext_id: &str, field_name: &str) -> Result<Option<CanonicalValue>> {
        self.with_read_pinned(|ro, schema| read_single_field(ro, schema, &self.dbs, ext_id, field_name))
    }

    /// Resolves an internal `EntityKey(u64)` to its external string ID (zero row decompression).
    pub fn resolve_ext_id(&self, key: EntityKey) -> Result<Option<String>> {
        self.with_read_pinned(|ro, _| {
            let Some(raw) = ro.get(self.dbs.entities, &key.to_ne_bytes())? else {
                return Ok(None);
            };
            Ok(Some(decode_row_header(&raw)?.0.ext_id))
        })
    }

    /// Lists all entities of `type_name` (active or archived).
    pub fn list_by_type(&self, type_name: &str, include_trashed: bool) -> Result<Vec<StoredRow>> {
        self.with_read_pinned(|ro, schema| {
            let tdef = schema
                .type_by_name_any(type_name)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}'")))?;
            let keys = if include_trashed {
                scan_type_keys(ro, &self.dbs, tdef.id)?
            } else {
                scan_live_type_keys_in_range(ro, &self.dbs, tdef.id, None, None, usize::MAX)?
            };
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(row) = read_stored_row(ro, schema, &self.dbs, key)? {
                    out.push(row);
                }
            }
            Ok(out)
        })
    }

    /// Lists outgoing relations from `ext_id`, optionally filtered by `rel_kind`.
    pub fn relations_out(&self, ext_id: &str, rel_kind: Option<&str>) -> Result<Vec<StoredEdge>> {
        self.with_read_pinned(|ro, schema| {
            read_relations_for_ext_id(ro, schema, &self.dbs, TAG_ADJ_OUT, ext_id, rel_kind, None)
        })
    }

    /// Lists incoming relations to `ext_id`, optionally filtered by `rel_kind`.
    pub fn relations_in(&self, ext_id: &str, rel_kind: Option<&str>) -> Result<Vec<StoredEdge>> {
        self.with_read_pinned(|ro, schema| {
            read_relations_for_ext_id(ro, schema, &self.dbs, TAG_ADJ_IN, ext_id, rel_kind, None)
        })
    }

    /// Captures `(schema, tip_maint, tip_seq, summaries_opt)` for cross-process watch catch-up
    /// directly from storage change journals (`KvStore::journal_changes_since`), eliminating the
    /// persisted `commit_log` sub-DB.
    ///
    /// - Reads `(schema, tip_maint, tip_seq)` atomically inside one `with_read_pinned` snapshot.
    /// - Returns `Ok((schema, tip_maint, tip_seq, Some(Vec::new())))` immediately when
    ///   `tip_seq <= since_seq` (0 journal calls).
    /// - Calls `store.journal_changes_since(since_seq)` outside any active `RoTxn` (zero actor
    ///   re-entrancy on foreign threads) and decodes per-commit `(touched_types, touched_rel_kinds,
    ///   touched_entities)` from `meta`, `adj`, and `entities` point keys.
    /// - Fails strictly safe (`None`) on journal wrap, read-only handles, schema/maint/replacement/
    ///   embeddings/broad writes, unrecognized keys, or entities destroyed before their `TypeId`
    ///   can be resolved.
    pub fn read_cross_proc_catchup_snapshot(&self, since_seq: u64) -> Result<CrossProcCatchupSnapshot> {
        let (schema, tip_maint, tip_seq, tip_rep_epoch) = self.with_read_pinned(|ro, schema| {
            let tip_maint = read_maint_seq(ro, &self.dbs)?;
            let tip_seq = read_commit_seq(ro, &self.dbs)?;
            let tip_rep_epoch = ro.get(self.dbs.meta, b"replacement_epoch")?.map(|b| b.into_owned());
            Ok((Arc::clone(schema), tip_maint, tip_seq, tip_rep_epoch))
        })?;
        if tip_seq <= since_seq {
            return Ok((schema, tip_maint, tip_seq, Some(Vec::new())));
        }
        let Some(journal_commits) = self.store.journal_changes_since(since_seq)? else {
            return Ok((schema, tip_maint, tip_seq, None));
        };

        struct PendingCommit {
            seq: u64,
            touched_types: BTreeSet<TypeId>,
            touched_rel_kinds: BTreeSet<RelKindId>,
            touched_entities: BTreeSet<EntityKey>,
            entities_needing_type: Vec<EntityKey>,
        }

        let mut pending: Vec<PendingCommit> = Vec::new();
        let mut all_entities_needing_type: BTreeSet<EntityKey> = BTreeSet::new();

        for commit in journal_commits {
            if commit.txnid > tip_seq {
                break;
            }
            if commit.maintains || commit.has_broad_change {
                return Ok((schema, tip_maint, tip_seq, None));
            }
            let mut saw_commit_seq = false;
            let mut touched_types: BTreeSet<TypeId> = BTreeSet::new();
            let mut touched_rel_kinds: BTreeSet<RelKindId> = BTreeSet::new();
            let mut touched_entities: BTreeSet<EntityKey> = BTreeSet::new();
            let mut known_type_entities: FxHashSet<EntityKey> = FxHashSet::default();
            let mut entity_keys: Vec<EntityKey> = Vec::new();

            for (tree, key) in &commit.point_keys {
                match tree.as_str() {
                    "meta" => {
                        if key.as_slice() == META_COMMIT_SEQ_KEY {
                            saw_commit_seq = true;
                        } else if key.starts_with(b"cursor_env/") || key.as_slice() == b"feed_deleted_through" {
                            // Cursor/feed housekeeping metadata does not affect entity/query watches.
                        } else {
                            return Ok((schema, tip_maint, tip_seq, None));
                        }
                    }
                    "adj" => match key.first().copied() {
                        Some(TAG_TYPE_LIVE | TAG_TYPE_TRASHED) if key.len() == 11 => {
                            let tid = TypeId(u16::from_be_bytes([key[1], key[2]]));
                            let ek = EntityKey(u64::from_be_bytes(key[3..11].try_into().expect("8 bytes")));
                            touched_types.insert(tid);
                            touched_entities.insert(ek);
                            known_type_entities.insert(ek);
                        }
                        Some(TAG_ADJ_OUT | TAG_ADJ_IN | TAG_REF_IN) if key.len() == 19 => {
                            // Edge endpoint and inverse-ref keys always co-occur with `TAG_ADJ_BY_KIND`
                            // or the owning entity's `entities`/`adj` write in the same commit.
                        }
                        Some(TAG_ADJ_BY_KIND) if key.len() == 11 => {
                            let rk = RelKindId(u16::from_be_bytes([key[1], key[2]]));
                            touched_rel_kinds.insert(rk);
                        }
                        _ => return Ok((schema, tip_maint, tip_seq, None)),
                    },
                    "entities" => {
                        let Ok(arr): std::result::Result<[u8; 8], _> = key.as_slice().try_into() else {
                            return Ok((schema, tip_maint, tip_seq, None));
                        };
                        let ek = EntityKey(u64::from_be_bytes(arr));
                        touched_entities.insert(ek);
                        entity_keys.push(ek);
                    }
                    _ => return Ok((schema, tip_maint, tip_seq, None)),
                }
            }

            if !saw_commit_seq {
                if touched_entities.is_empty() && touched_rel_kinds.is_empty() {
                    continue;
                }
                return Ok((schema, tip_maint, tip_seq, None));
            }

            let mut entities_needing_type = Vec::new();
            for ek in entity_keys {
                if !known_type_entities.contains(&ek) {
                    entities_needing_type.push(ek);
                    all_entities_needing_type.insert(ek);
                }
            }
            pending.push(PendingCommit {
                seq: commit.txnid,
                touched_types,
                touched_rel_kinds,
                touched_entities,
                entities_needing_type,
            });
        }

        if pending.last().map(|p| p.seq) != Some(tip_seq) {
            return Ok((schema, tip_maint, tip_seq, None));
        }

        let mut resolved_types: FxHashMap<EntityKey, TypeId> = FxHashMap::default();
        if !all_entities_needing_type.is_empty() {
            let fail_safe = self.with_read_pinned(|ro, ro_schema| {
                // Guard Step 1 -> Step 3 against concurrent `replace_with`/`clear`/schema/maint
                // changes that could reuse an `EntityKey` for a different `TypeId`.
                if (
                    ro_schema.epoch,
                    read_maint_seq(ro, &self.dbs)?,
                    ro.get(self.dbs.meta, b"replacement_epoch")?.as_deref(),
                ) != (schema.epoch, tip_maint, tip_rep_epoch.as_deref())
                {
                    return Ok(true);
                }
                for &ek in &all_entities_needing_type {
                    let Some(raw) = ro.get(self.dbs.entities, &ek.to_ne_bytes())? else {
                        return Ok(true);
                    };
                    let (hdr, _) = decode_row_header(&raw)?;
                    resolved_types.insert(ek, hdr.type_id);
                }
                Ok(false)
            })?;
            if fail_safe {
                return Ok((schema, tip_maint, tip_seq, None));
            }
        }

        let mut expected_prev = since_seq;
        let mut out = Vec::with_capacity(pending.len());
        for mut p in pending {
            debug_assert!(p.seq > expected_prev);
            for ek in p.entities_needing_type {
                let &tid = resolved_types.get(&ek).expect("all entities resolved in Step 3");
                p.touched_types.insert(tid);
            }
            let touched_entities = if p.touched_entities.len() <= CROSS_PROC_ENTITY_CAP {
                Some(p.touched_entities.into_iter().collect())
            } else {
                None
            };
            out.push(CrossProcCommitSummary {
                seq: p.seq,
                prev_seq: expected_prev,
                schema_epoch: schema.epoch,
                touched_types: p.touched_types.into_iter().collect(),
                touched_rel_kinds: p.touched_rel_kinds.into_iter().collect(),
                touched_entities,
            });
            expected_prev = p.seq;
        }
        Ok((schema, tip_maint, tip_seq, Some(out)))
    }

    /// Reads cross-process commit summaries with `seq > since_seq` derived from storage change
    /// journals. Returns `Ok(None)` when the caller must perform full invalidation.
    pub fn read_commit_summaries_since(&self, since_seq: u64) -> Result<Option<Vec<CrossProcCommitSummary>>> {
        Ok(self.read_cross_proc_catchup_snapshot(since_seq)?.3)
    }

    /// Resolves the exact `Arc<CompiledSchema>` for an already-open tracked read snapshot `ro`,
    /// reading `meta["maint_seq"]`, `meta["replacement_epoch"]`, and `meta["schema_epoch"]` so
    /// hardwood's tracked `Ranges` automatically observe schema, maintenance, and replacement
    /// commits. Returns `(schema, needs_publish)` so callers can invoke
    /// [`Self::publish_schema_monotonic`] *outside* the snapshot without violating lock order.
    pub fn resolve_schema_for_tracked_txn<R: KvRead>(&self, ro: &R) -> Result<(Arc<CompiledSchema>, bool)> {
        let _ = read_maint_seq(ro, &self.dbs)?;
        let _ = ro.get(self.dbs.meta, b"replacement_epoch")?;
        let disk_epoch = read_schema_epoch(ro, &self.dbs)?;
        let cached = self.schema();
        match disk_epoch.cmp(&cached.epoch) {
            std::cmp::Ordering::Equal => Ok((cached, false)),
            std::cmp::Ordering::Greater => Ok((Arc::new(load_schema(ro, &self.dbs)?), true)),
            std::cmp::Ordering::Less => Ok((Arc::new(load_schema(ro, &self.dbs)?), false)),
        }
    }

    /// Executes `f` inside a single read-only snapshot pinned to its matching `Arc<CompiledSchema>`,
    /// directly on the calling thread with zero actor hops (`KvStore::with_read`).
    ///
    /// On native-durability stores (`HardwoodKvStore`), skips the `meta["schema_epoch"]` B-tree
    /// descent whenever the snapshot's monotonic `txnid` matches `verified_seq` for the cached schema.
    pub fn with_read_pinned<R>(
        &self,
        f: impl FnOnce(&S::DirectRoTxn<'_>, &Arc<CompiledSchema>) -> Result<R>,
    ) -> Result<R> {
        self.with_read_pinned_inner(false, f)
    }

    /// Executes `f` inside a kept read snapshot (`with_read_kept`) pinned to its exact
    /// `Arc<CompiledSchema>`, reserved for long-running maintenance scans (`dump`,
    /// `visit_primary`, `check`, `backup`).
    pub fn with_read_pinned_kept<R>(
        &self,
        f: impl FnOnce(&S::DirectRoTxn<'_>, &Arc<CompiledSchema>) -> Result<R>,
    ) -> Result<R> {
        self.with_read_pinned_inner(true, f)
    }

    fn with_read_pinned_inner<R>(
        &self,
        kept: bool,
        f: impl FnOnce(&S::DirectRoTxn<'_>, &Arc<CompiledSchema>) -> Result<R>,
    ) -> Result<R> {
        enum Step<R> {
            Done(R),
            Reload { schema: CompiledSchema, disk_epoch: u64 },
        }
        let mut f = Some(f);
        loop {
            let (cached, verified_seq) = {
                let st = self.schema_state.read();
                (Arc::clone(&st.schema), Arc::clone(&st.verified_seq))
            };
            let run_step = |ro: &S::DirectRoTxn<'_>| -> Result<Step<R>> {
                let seq = ro.txnid();
                if seq != 0 && verified_seq.load(Ordering::Acquire) == seq {
                    let func = f.take().expect("with_read_pinned closure invoked once");
                    return Ok(Step::Done(func(ro, &cached)?));
                }
                let disk_epoch = read_schema_epoch(ro, &self.dbs)?;
                if cached.epoch == disk_epoch {
                    if seq != 0 {
                        verified_seq.store(seq, Ordering::Release);
                    }
                    let func = f.take().expect("with_read_pinned closure invoked once");
                    return Ok(Step::Done(func(ro, &cached)?));
                }
                if disk_epoch < cached.epoch {
                    let historical = load_schema(ro, &self.dbs)?;
                    let func = f.take().expect("with_read_pinned closure invoked once");
                    return Ok(Step::Done(func(ro, &Arc::new(historical))?));
                }
                let schema = load_schema(ro, &self.dbs)?;
                Ok(Step::Reload { schema, disk_epoch })
            };
            let step = if kept { self.store.with_read_kept(run_step)? } else { self.store.with_read(run_step)? };
            match step {
                Step::Done(res) => return Ok(res),
                Step::Reload { schema, disk_epoch } => {
                    let mut state = self.schema_state.write();
                    if disk_epoch > state.schema.epoch {
                        state.schema = Arc::new(schema);
                        state.verified_seq = Arc::new(AtomicU64::new(0));
                    }
                }
            }
        }
    }

    /// Opens a read-only transaction pinned to the exact `Arc<CompiledSchema>` for its MVCC snapshot.
    ///
    /// Monotonicity invariant: only advances shared `schema_state` when `disk_epoch > cached.epoch`.
    /// If a concurrent writer already advanced `schema_state` ahead of `ro`'s snapshot
    /// (`disk_epoch < cached.epoch`), deserializes the snapshot's historical schema locally so
    /// shared state never regresses backwards!
    pub fn begin_read_pinned(&self) -> Result<(S::RoTxn<'_>, Arc<CompiledSchema>)> {
        loop {
            let (cached, verified_seq) = {
                let st = self.schema_state.read();
                (Arc::clone(&st.schema), Arc::clone(&st.verified_seq))
            };
            let ro = self.store.begin_read()?;
            let seq = ro.txnid();
            if seq != 0 && verified_seq.load(Ordering::Acquire) == seq {
                return Ok((ro, cached));
            }
            let disk_epoch = read_schema_epoch(&ro, &self.dbs)?;
            if cached.epoch == disk_epoch {
                if seq != 0 {
                    verified_seq.store(seq, Ordering::Release);
                }
                return Ok((ro, cached));
            }
            if disk_epoch < cached.epoch {
                let historical = load_schema(&ro, &self.dbs)?;
                return Ok((ro, Arc::new(historical)));
            }
            let schema = load_schema(&ro, &self.dbs)?;
            drop(ro);
            {
                let mut state = self.schema_state.write();
                if disk_epoch > state.schema.epoch {
                    state.schema = Arc::new(schema);
                    state.verified_seq = Arc::new(AtomicU64::new(0));
                }
            }
        }
    }

    fn next_commit_seq(&self, txn: &S::RwTxn) -> Result<u64> {
        if let Some(seq) = txn.commit_seq_override() {
            return Ok(seq);
        }
        Ok(read_commit_seq(txn, &self.dbs)?.saturating_add(1))
    }
}

/// Outcome of committing a non-empty `TxnCtx` via `finish_and_commit_with_sync`.
#[derive(Debug)]
pub struct TxnCommitOutcome {
    pub commit_seq: u64,
    pub receipt: CommitReceipt,
    pub durable: bool,
    pub summary: Option<CommitDeltaSummary>,
}

impl<'a, S: KvStore, C: Clock> TxnCtx<'a, S, C> {
    pub fn schema(&self) -> &Arc<CompiledSchema> {
        &self.schema
    }

    /// Returns coalesced entity deltas for the current `beforeCommit` hook round (or the whole txn outside hooks).
    pub fn entity_deltas(&self) -> Vec<&EntityDelta> {
        self.active_hook_deltas.as_ref().unwrap_or(&self.total_deltas).entities.values().collect()
    }

    /// Returns coalesced edge deltas for the current `beforeCommit` hook round (or the whole txn outside hooks).
    pub fn edge_deltas(&self) -> Vec<&EdgeDelta> {
        self.active_hook_deltas.as_ref().unwrap_or(&self.total_deltas).edges.values().collect()
    }

    /// Resolves an internal `EntityKey` to its external string ID within this transaction.
    pub fn resolve_ext_id(&self, key: EntityKey) -> Result<Option<String>> {
        let Some(raw) = self.txn.get(self.engine.dbs.entities, &key.to_ne_bytes())? else {
            return Ok(None);
        };
        Ok(Some(decode_row_header(&raw)?.0.ext_id))
    }

    /// Pending monotonic commit sequence number assigned to this write transaction.
    pub fn commit_seq(&self) -> u64 {
        self.commit_seq
    }

    /// Pending monotonic commit sequence number, or `None` if this lazy unit has not yet upgraded
    /// to a writer.
    pub fn pending_commit_seq(&self) -> Option<u64> {
        if self.write_upgraded { Some(self.commit_seq) } else { None }
    }

    /// Upgrades a lazy read-to-write unit into a writer transaction on its first write, verifying
    /// tracked read ranges and capturing `prev_commit_seq` + `commit_seq` under the writer lock.
    /// No-op once already upgraded or on eager storage backends.
    pub fn ensure_write_ready(&mut self) -> Result<()> {
        if self.write_upgraded {
            return Ok(());
        }
        self.txn.ensure_write_upgraded()?;
        self.prev_commit_seq = read_commit_seq(&self.txn, &self.engine.dbs)?;
        self.commit_seq = self.engine.next_commit_seq(&self.txn)?;
        self.write_upgraded = true;
        Ok(())
    }

    /// Returns `true` if any write (entity, edge, counter, or external mutation) occurred in this transaction.
    pub fn is_dirty(&self) -> bool {
        self.dirty || !self.pending_deltas.is_empty() || !self.total_deltas.is_empty()
    }

    /// Marks this transaction dirty (e.g. after an out-of-band embedding write on `txn_mut()`).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Returns a read/write reference to the underlying `S::RwTxn` for RYOW queries and projections.
    pub fn txn(&self) -> &S::RwTxn {
        &self.txn
    }

    /// Returns a mutable reference to the underlying `S::RwTxn` and marks the transaction dirty
    /// so raw sub-DB writes are never silently aborted by `finish_and_commit`.
    pub fn txn_mut(&mut self) -> &mut S::RwTxn {
        self.dirty = true;
        &mut self.txn
    }

    /// Returns a mutable reference to the underlying `S::RwTxn` WITHOUT pre-marking the
    /// transaction dirty (callers MUST call [`Self::mark_dirty`] iff a mutation actually occurred).
    pub fn txn_mut_clean(&mut self) -> &mut S::RwTxn {
        &mut self.txn
    }

    pub fn dbs(&self) -> SystemDbs {
        self.engine.dbs
    }

    /// Atomically increments named counter `name` inside this transaction (rolls back on savepoint/txn abort).
    pub fn next_counter(&mut self, name: &str) -> Result<u64> {
        self.next_counter_bounded(name, u64::MAX)
    }

    /// Atomically increments named counter `name` inside this transaction iff the resulting value
    /// is `<= max_value` (never mutating LMDB or marking dirty when the bound would be exceeded).
    pub fn next_counter_bounded(&mut self, name: &str, max_value: u64) -> Result<u64> {
        self.ensure_write_ready()?;
        let next = next_counter_bounded_in_txn(&mut self.txn, &self.engine.dbs, name, max_value)?;
        self.dirty = true;
        Ok(next)
    }

    /// Reads named counter `name` inside this transaction (full read-your-own-writes).
    pub fn get_counter(&self, name: &str) -> Result<u64> {
        get_counter_in_txn(&self.txn, &self.engine.dbs, name)
    }

    /// Sets named counter `name` inside this transaction (rolls back on savepoint/txn abort).
    pub fn set_counter(&mut self, name: &str, value: u64) -> Result<()> {
        self.ensure_write_ready()?;
        set_counter_in_txn(&mut self.txn, &self.engine.dbs, name, value)?;
        self.dirty = true;
        Ok(())
    }

    /// Executes a batch of wire ops inside an atomic nested savepoint, supporting intra-batch `BatchSlot` refs,
    /// and immediately flushes projections so subsequent reads/queries in the same transaction see fresh indexes.
    /// Any mid-batch or projection error (e.g. `UniqueViolation`) rolls back both LMDB writes and delta accumulators.
    pub fn exec_batch_and_flush(&mut self, ops: &[WireOp]) -> Result<Vec<String>> {
        self.savepoint(|ctx| {
            let mut slots = Vec::new();
            for op in ops {
                ctx.apply_op(op, &mut slots)?;
            }
            ctx.flush_projections()?;
            Ok(slots.into_iter().map(|(_, ext_id)| ext_id).collect())
        })
    }

    fn record_pending_entity(
        &mut self,
        key: EntityKey,
        type_id: TypeId,
        before: Option<PackedRow>,
        after: Option<PackedRow>,
        changed_fields: FieldMask,
        liveness_changed: bool,
    ) {
        if !self.saved_marks.is_empty() {
            self.delta_undo.push(DeltaUndo::PendingEntity(key, self.pending_deltas.entities.get(&key).cloned()));
        }
        let _ = self.pending_deltas.record_entity(key, type_id, before, after, changed_fields, liveness_changed);
    }

    fn record_pending_edge(
        &mut self,
        key: RelKey,
        kind: RelKindId,
        before: Option<PackedEdge>,
        after: Option<PackedEdge>,
        endpoint_types: (Option<TypeId>, Option<TypeId>),
    ) {
        if !self.saved_marks.is_empty() {
            self.delta_undo.push(DeltaUndo::PendingEdge(
                key,
                self.pending_deltas.edges.get(&key).cloned(),
                self.pending_deltas.edge_endpoint_types.get(&key).copied(),
            ));
        }
        let _ = self.pending_deltas.record_edge(key, kind, before, after, endpoint_types);
    }

    /// Opens an explicit native LMDB nested savepoint and pushes an O(1) watermark onto the delta undo log.
    pub fn push_savepoint(&mut self) -> Result<u32> {
        let depth = self.txn.begin_savepoint()?;
        self.saved_marks.push(SavepointMark {
            depth,
            undo_len: self.delta_undo.len(),
            dirty: self.dirty,
            round_touched_types: self.round_touched_types.clone(),
        });
        Ok(depth)
    }

    /// Opens a panic-safe RAII [`SavepointGuard`] that automatically rolls back LMDB and delta state on drop.
    pub fn begin_savepoint_guard(&mut self) -> Result<SavepointGuard<'_, 'a, S, C>> {
        let depth = self.push_savepoint()?;
        Ok(SavepointGuard { ctx: self, depth, armed: true })
    }

    fn commit_savepoint_no_flush(&mut self, depth: u32) -> Result<()> {
        let actual = self.txn.savepoint_depth();
        if depth == 0 || depth != actual {
            return Err(elmdb_storage::StorageError::SavepointMismatch { expected: depth, actual }.into());
        }
        if let Err(err) = self.txn.commit_savepoint(depth) {
            self.abort_savepoint(depth);
            return Err(err.into());
        }
        if let Some(pos) = self.saved_marks.iter().rposition(|m| m.depth == depth) {
            self.saved_marks.truncate(pos);
            if self.saved_marks.is_empty() {
                self.delta_undo.clear();
            }
        }
        Ok(())
    }

    /// Commits (merges into parent) the top-most explicit nested savepoint without firing `beforeCommit`.
    /// On any error (after validating `depth`), aborts the savepoint and restores delta/dirty state cleanly.
    pub fn commit_savepoint(&mut self, depth: u32) -> Result<()> {
        let actual = self.txn.savepoint_depth();
        if depth == 0 || depth != actual {
            return Err(elmdb_storage::StorageError::SavepointMismatch { expected: depth, actual }.into());
        }
        if let Err(err) = self.flush_projections() {
            self.abort_savepoint(depth);
            return Err(err);
        }
        self.commit_savepoint_no_flush(depth)
    }

    /// Aborts (rolls back) the top-most explicit nested savepoint and replays the delta undo log in O(ops).
    pub fn abort_savepoint(&mut self, depth: u32) {
        if depth == 0 {
            return;
        }
        while self.txn.savepoint_depth() >= depth {
            let d = self.txn.savepoint_depth();
            if self.txn.abort_savepoint(d).is_err() {
                break;
            }
        }
        if let Some(pos) = self.saved_marks.iter().rposition(|m| m.depth == depth) {
            let mark = self.saved_marks.swap_remove(pos);
            self.saved_marks.truncate(pos);
            let mut round_touched_dirty = false;
            for entry in self.delta_undo.drain(mark.undo_len..).rev() {
                match entry {
                    DeltaUndo::PendingEntity(k, prev) => match prev {
                        Some(d) => {
                            self.pending_deltas.entities.insert(k, d);
                        }
                        None => {
                            self.pending_deltas.entities.remove(&k);
                        }
                    },
                    DeltaUndo::PendingEdge(k, prev, prev_ep) => {
                        match prev {
                            Some(e) => {
                                self.pending_deltas.edges.insert(k, e);
                            }
                            None => {
                                self.pending_deltas.edges.remove(&k);
                            }
                        }
                        match prev_ep {
                            Some(ep) => {
                                self.pending_deltas.edge_endpoint_types.insert(k, ep);
                            }
                            None => {
                                self.pending_deltas.edge_endpoint_types.remove(&k);
                            }
                        }
                    }
                    DeltaUndo::RoundEntity(k, prev) => {
                        round_touched_dirty = true;
                        match prev {
                            Some(d) => {
                                self.round_deltas.entities.insert(k, d);
                            }
                            None => {
                                self.round_deltas.entities.remove(&k);
                            }
                        }
                    }
                    DeltaUndo::RoundEdge(k, prev, prev_ep) => {
                        round_touched_dirty = true;
                        match prev {
                            Some(e) => {
                                self.round_deltas.edges.insert(k, e);
                            }
                            None => {
                                self.round_deltas.edges.remove(&k);
                            }
                        }
                        match prev_ep {
                            Some(ep) => {
                                self.round_deltas.edge_endpoint_types.insert(k, ep);
                            }
                            None => {
                                self.round_deltas.edge_endpoint_types.remove(&k);
                            }
                        }
                    }
                    DeltaUndo::TotalEntity(k, prev) => match prev {
                        Some(d) => {
                            self.total_deltas.entities.insert(k, d);
                        }
                        None => {
                            self.total_deltas.entities.remove(&k);
                        }
                    },
                    DeltaUndo::TotalEdge(k, prev, prev_ep) => {
                        match prev {
                            Some(e) => {
                                self.total_deltas.edges.insert(k, e);
                            }
                            None => {
                                self.total_deltas.edges.remove(&k);
                            }
                        }
                        match prev_ep {
                            Some(ep) => {
                                self.total_deltas.edge_endpoint_types.insert(k, ep);
                            }
                            None => {
                                self.total_deltas.edge_endpoint_types.remove(&k);
                            }
                        }
                    }
                    DeltaUndo::PendingReplaced(batch) => {
                        self.pending_deltas = batch;
                    }
                    DeltaUndo::RoundReplaced(batch) => {
                        round_touched_dirty = false;
                        self.round_deltas = batch;
                        self.active_hook_deltas = None;
                    }
                }
            }
            if round_touched_dirty {
                self.round_deltas.touched_types = mark.round_touched_types.clone();
            }
            self.round_touched_types = mark.round_touched_types;
            self.dirty = mark.dirty;
            if self.saved_marks.is_empty() {
                self.delta_undo.clear();
            }
        }
    }

    /// Takes the current round's pending deltas for a host-driven `beforeCommit` hook round.
    /// Returns `Ok(None)` when no types were touched in the latest round.
    pub fn take_hook_round(&mut self) -> Result<Option<HookRoundSnapshot>> {
        self.flush_projections()?;
        if self.round_touched_types.is_empty() {
            return Ok(None);
        }
        let touched_types = std::mem::replace(&mut self.round_touched_types, TypeMask::empty());
        let deltas = std::mem::replace(&mut self.round_deltas, DeltaBatch::new());
        if !self.saved_marks.is_empty() {
            self.delta_undo.push(DeltaUndo::RoundReplaced(deltas.clone()));
        }
        let entity_deltas: Vec<EntityDelta> = deltas.entities.values().cloned().collect();
        let edge_deltas: Vec<EdgeDelta> = deltas.edges.values().cloned().collect();
        self.active_hook_deltas = Some(deltas);
        Ok(Some(HookRoundSnapshot { commit_seq: self.commit_seq, touched_types, entity_deltas, edge_deltas }))
    }

    /// Runs registered Rust `Engine` `beforeCommit` hooks matching `touched_types` for the current round.
    pub fn run_rust_hooks_for_round(&mut self, touched_types: &TypeMask) -> Result<()> {
        let matching: Vec<BeforeCommitFn<S, C>> = {
            let reg = self.engine.hooks.lock();
            reg.hooks
                .iter()
                .filter(|h| h.hook.wants.intersects(touched_types))
                .map(|h| Arc::clone(&h.hook.callback))
                .collect()
        };
        for cb in matching {
            self.hooks_invoked = true;
            cb(self)?;
        }
        Ok(())
    }

    /// Returns `true` if any `beforeCommit` hook callback was actually invoked in this transaction attempt.
    pub fn hooks_invoked(&self) -> bool {
        self.hooks_invoked
    }

    /// Clears `active_hook_deltas` at the end of a host-driven hook round.
    pub fn finish_hook_round(&mut self) -> Result<()> {
        self.active_hook_deltas = None;
        self.flush_projections()
    }

    /// Finalizes `meta["commit_seq"]` and commits the root transaction, returning `(commit_seq, receipt, summary)`.
    /// If `is_dirty()` is false, aborts without bumping `commit_seq` or `txnid` and returns `Ok(None)`.
    pub fn finish_and_commit(
        self,
        want_summary: bool,
    ) -> Result<Option<(u64, CommitReceipt, Option<CommitDeltaSummary>)>> {
        Ok(self.finish_and_commit_with_sync(want_summary, false)?.map(|o| (o.commit_seq, o.receipt, o.summary)))
    }

    /// Finalizes `meta["commit_seq"]` and commits the root transaction, sealing durability under the
    /// same `WriterLock` when `force_sync` is `true`. Returns `Ok(None)` when `!is_dirty()`.
    pub fn finish_and_commit_with_sync(
        mut self,
        want_summary: bool,
        force_sync: bool,
    ) -> Result<Option<TxnCommitOutcome>> {
        self.flush_projections()?;
        if !self.is_dirty() {
            if let Some(poison) = self.txn.unit_poison_error() {
                self.txn.abort();
                return Err(poison.into());
            }
            self.txn.abort();
            return Ok(None);
        }
        self.ensure_write_ready()?;
        self.total_deltas.recompute_touched();
        self.txn.put(self.engine.dbs.meta, META_COMMIT_SEQ_KEY, &self.commit_seq.to_le_bytes())?;
        let commit_seq = self.commit_seq;
        let (receipt, durable, summary) = self.commit_with_summary_and_sync(want_summary, force_sync)?;
        Ok(Some(TxnCommitOutcome { commit_seq, receipt, durable, summary }))
    }

    /// Executes a batch of wire ops inside an atomic nested savepoint (without eagerly flushing
    /// projections), supporting intra-batch `BatchSlot` refs. Any failing op rolls back the entire
    /// batch (LMDB writes and delta accumulators) atomically, including on panic unwind.
    pub fn exec_batch(&mut self, ops: &[WireOp]) -> Result<Vec<String>> {
        let mut guard = self.begin_savepoint_guard()?;
        let mut slots = Vec::new();
        for op in ops {
            guard.apply_op(op, &mut slots)?;
        }
        guard.commit_no_flush()?;
        Ok(slots.into_iter().map(|(_, ext_id)| ext_id).collect())
    }

    pub fn get_row(&self, ext_id: &str) -> Result<Option<StoredRow>> {
        let Some(key_bytes) = self.txn.get(self.engine.dbs.ext_id, ext_id.as_bytes())? else {
            return Ok(None);
        };
        let key = EntityKey(decode_u64_le(&key_bytes, "ext_id")?);
        read_stored_row(&self.txn, &self.schema, &self.engine.dbs, key)
    }

    pub fn get_field(&self, ext_id: &str, field_name: &str) -> Result<Option<CanonicalValue>> {
        read_single_field(&self.txn, &self.schema, &self.engine.dbs, ext_id, field_name)
    }

    pub fn relations_out(&self, ext_id: &str, rel_kind: Option<&str>) -> Result<Vec<StoredEdge>> {
        read_relations_for_ext_id(&self.txn, &self.schema, &self.engine.dbs, TAG_ADJ_OUT, ext_id, rel_kind, None)
    }

    pub fn relations_in(&self, ext_id: &str, rel_kind: Option<&str>) -> Result<Vec<StoredEdge>> {
        read_relations_for_ext_id(&self.txn, &self.schema, &self.engine.dbs, TAG_ADJ_IN, ext_id, rel_kind, None)
    }

    pub fn list_by_type(&self, type_name: &str, include_trashed: bool) -> Result<Vec<StoredRow>> {
        let tdef = self
            .schema
            .type_by_name_any(type_name)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}'")))?;
        let keys = if include_trashed {
            scan_type_keys(&self.txn, &self.engine.dbs, tdef.id)?
        } else {
            scan_live_type_keys_in_range(&self.txn, &self.engine.dbs, tdef.id, None, None, usize::MAX)?
        };
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(row) = read_stored_row(&self.txn, &self.schema, &self.engine.dbs, key)? {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// Executes a single `WireOp` atomically inside a native nested savepoint and flushes its
    /// coalesced delta to `ProjectionSink` so subsequent reads inside the same transaction see fresh indexes.
    pub fn exec(&mut self, op: &WireOp) -> Result<Option<String>> {
        self.savepoint(|ctx| {
            let mut slots = Vec::new();
            ctx.apply_op(op, &mut slots)?;
            ctx.flush_projections()?;
            Ok(slots.into_iter().next().map(|(_, id)| id))
        })
    }

    /// Executes `f` inside a native LMDB nested savepoint, rolling back BOTH LMDB state AND
    /// in-memory delta/hook accumulators cleanly on `Err` OR panic unwind.
    pub fn savepoint<T, F>(&mut self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        let mut guard = self.begin_savepoint_guard()?;
        let value = f(&mut guard)?;
        guard.commit()?;
        Ok(value)
    }

    /// Flushes all pending entity and edge deltas into derived projections for RYOW visibility.
    /// Runs `apply_deltas` inside a panic-safe nested savepoint so any projection error (e.g.
    /// `UniqueViolation`) or unwind rolls back partial index updates and preserves `pending_deltas`.
    pub fn flush_projections(&mut self) -> Result<()> {
        if self.pending_deltas.is_empty() {
            return Ok(());
        }
        let entity_vec: Vec<EntityDelta> = self.pending_deltas.entities.values().cloned().collect();
        let edge_vec: Vec<EdgeDelta> = self.pending_deltas.edges.values().cloned().collect();

        let projections = &self.engine.projections;
        let schema = &self.schema;
        let dbs = &self.engine.dbs;
        self.txn.with_savepoint(|txn| projections.apply_deltas(txn, schema, dbs, &entity_vec, &edge_vec))?;

        self.dirty = true;
        let track_undo = !self.saved_marks.is_empty();
        let batch = std::mem::replace(&mut self.pending_deltas, DeltaBatch::new());
        let ep_map = if track_undo {
            let map = batch.edge_endpoint_types.clone();
            self.delta_undo.push(DeltaUndo::PendingReplaced(batch));
            map
        } else {
            batch.edge_endpoint_types
        };

        let mut round_removed = false;
        for d in entity_vec {
            if track_undo {
                self.delta_undo.push(DeltaUndo::RoundEntity(d.key, self.round_deltas.entities.get(&d.key).cloned()));
                self.delta_undo.push(DeltaUndo::TotalEntity(d.key, self.total_deltas.entities.get(&d.key).cloned()));
            }
            round_removed |= self.round_deltas.record_entity(
                d.key,
                d.type_id,
                d.before.clone(),
                d.after.clone(),
                d.changed_fields.clone(),
                d.liveness_changed,
            );
            let _ = self.total_deltas.record_entity(
                d.key,
                d.type_id,
                d.before,
                d.after,
                d.changed_fields,
                d.liveness_changed,
            );
        }
        for e in edge_vec {
            let ep = ep_map.get(&e.key).copied().unwrap_or((None, None));
            if track_undo {
                self.delta_undo.push(DeltaUndo::RoundEdge(
                    e.key,
                    self.round_deltas.edges.get(&e.key).cloned(),
                    self.round_deltas.edge_endpoint_types.get(&e.key).copied(),
                ));
                self.delta_undo.push(DeltaUndo::TotalEdge(
                    e.key,
                    self.total_deltas.edges.get(&e.key).cloned(),
                    self.total_deltas.edge_endpoint_types.get(&e.key).copied(),
                ));
            }
            round_removed |= self.round_deltas.record_edge(e.key, e.kind, e.before.clone(), e.after.clone(), ep);
            let _ = self.total_deltas.record_edge(e.key, e.kind, e.before, e.after, ep);
        }
        if round_removed {
            self.round_deltas.recompute_touched();
        }
        self.round_touched_types = self.round_deltas.touched_types.clone();
        Ok(())
    }

    fn run_before_commit_cascade(&mut self) -> Result<()> {
        for round in 0..=MAX_HOOK_ROUNDS {
            if self.round_touched_types.is_empty() {
                self.active_hook_deltas = None;
                return Ok(());
            }
            let matching: Vec<BeforeCommitFn<S, C>> = {
                let reg = self.engine.hooks.lock();
                reg.hooks
                    .iter()
                    .filter(|h| h.hook.wants.intersects(&self.round_touched_types))
                    .map(|h| Arc::clone(&h.hook.callback))
                    .collect()
            };
            if matching.is_empty() {
                self.active_hook_deltas = None;
                return Ok(());
            }
            if round == MAX_HOOK_ROUNDS {
                self.active_hook_deltas = None;
                return Err(ElmdbError::new(
                    ErrorCode::HookCycleLimit,
                    format!("beforeCommit hook cascade exceeded {MAX_HOOK_ROUNDS} rounds"),
                ));
            }
            let mut guard = self.begin_savepoint_guard()?;
            guard.round_touched_types = TypeMask::empty();
            let deltas = std::mem::replace(&mut guard.round_deltas, DeltaBatch::new());
            guard.delta_undo.push(DeltaUndo::RoundReplaced(deltas.clone()));
            guard.active_hook_deltas = Some(deltas);
            for cb in matching {
                guard.hooks_invoked = true;
                if let Err(err) = cb(&mut guard) {
                    guard.active_hook_deltas = None;
                    return Err(err);
                }
            }
            guard.active_hook_deltas = None;
            guard.commit()?;
        }
        Ok(())
    }

    fn commit_with_summary_and_sync(
        self,
        want_summary: bool,
        force_sync: bool,
    ) -> Result<(CommitReceipt, bool, Option<CommitDeltaSummary>)> {
        let maint_seq = if want_summary { read_maint_seq(&self.txn, &self.engine.dbs)? } else { 0 };
        let receipt = self.txn.commit()?;
        drop(self._writer_guard);
        if force_sync {
            self.engine.store.sync_seq(receipt.txnid)?;
        }
        let durable = force_sync;
        self.engine.record_verified_schema_seq(self.schema.epoch, receipt.txnid);
        let summary = want_summary.then(|| CommitDeltaSummary {
            seq: self.commit_seq,
            prev_seq: self.prev_commit_seq,
            maint_seq,
            schema_epoch: self.schema.epoch,
            touched_types: self.total_deltas.touched_types,
            touched_rel_kinds: self.total_deltas.touched_rel_kinds.into_iter().collect(),
            entity_deltas: self.total_deltas.entities.into_values().collect(),
            edge_deltas: self.total_deltas.edges.into_values().collect(),
        });
        Ok((receipt, durable, summary))
    }

    fn resolve_target(&self, target: &EntityTarget, slots: &[(EntityKey, String)]) -> Result<EntityKey> {
        match target {
            EntityTarget::BatchSlot(idx) => slots
                .get(*idx as usize)
                .map(|(k, _)| *k)
                .ok_or_else(|| ElmdbError::new(ErrorCode::InvalidArgument, format!("invalid BatchSlot({idx})"))),
            EntityTarget::ExternalId(ext) => {
                let bytes = self
                    .txn
                    .get(self.engine.dbs.ext_id, ext.as_bytes())?
                    .ok_or_else(|| ElmdbError::new(ErrorCode::EntityNotFound, format!("entity '{ext}' not found")))?;
                Ok(EntityKey(u64::from_le_bytes(
                    bytes
                        .as_ref()
                        .try_into()
                        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt ext_id entry"))?,
                )))
            }
        }
    }

    fn alloc_auto_ext_id(&mut self, tdef: &crate::catalog::TypeDef, key: EntityKey) -> Result<String> {
        let mut seq_key = [0u8; 3];
        seq_key[0] = SEQ_AUTO_ID_PREFIX;
        seq_key[1..3].copy_from_slice(&tdef.id.0.to_be_bytes());
        let prev_auto = match self.txn.get(self.engine.dbs.sequences, &seq_key)? {
            Some(bytes) => decode_u64_le(&bytes, "SEQ_AUTO_ID")?,
            None => 0,
        };
        let mut cand = prev_auto
            .checked_add(1)
            .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "auto external ID u64 space exhausted"))?
            .max(key.0);
        loop {
            let candidate = format!("{}-{cand}", tdef.name);
            validate_external_id(&candidate)?;
            if self.txn.get(self.engine.dbs.ext_id, candidate.as_bytes())?.is_none() {
                self.txn.put(self.engine.dbs.sequences, &seq_key, &cand.to_le_bytes())?;
                return Ok(candidate);
            }
            cand = cand
                .checked_add(1)
                .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "auto external ID u64 space exhausted"))?;
        }
    }

    fn alloc_entity_key(&mut self) -> Result<EntityKey> {
        let next = match self.txn.get(self.engine.dbs.sequences, SEQ_ENTITY_KEY)? {
            Some(bytes) => decode_u64_le(&bytes, "SEQ_ENTITY_KEY")?
                .checked_add(1)
                .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "EntityKey u64 exhausted"))?,
            None => 1,
        };
        self.txn.put(self.engine.dbs.sequences, SEQ_ENTITY_KEY, &next.to_le_bytes())?;
        Ok(EntityKey(next))
    }

    fn alloc_rel_key(&mut self) -> Result<RelKey> {
        let next = match self.txn.get(self.engine.dbs.sequences, SEQ_REL_KEY)? {
            Some(bytes) => decode_u64_le(&bytes, "SEQ_REL_KEY")?
                .checked_add(1)
                .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, "RelKey u64 exhausted"))?,
            None => 1,
        };
        self.txn.put(self.engine.dbs.sequences, SEQ_REL_KEY, &next.to_le_bytes())?;
        Ok(RelKey(next))
    }

    fn apply_create(
        &mut self,
        type_name: &str,
        external_id: Option<&str>,
        fields: &[(String, CanonicalValue)],
        slots: &mut Vec<(EntityKey, String)>,
        push_slot: bool,
    ) -> Result<()> {
        let schema = Arc::clone(&self.schema);
        let tdef = match schema.type_by_name_any(type_name) {
            Some(t) if t.archived => {
                return Err(ElmdbError::new(
                    ErrorCode::TypeArchived,
                    format!("type '{type_name}' is archived and read-only"),
                ));
            }
            Some(t) => t,
            None => {
                return Err(ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}'")));
            }
        };

        if let Some(id) = external_id {
            validate_external_id(id)?;
            if self.txn.get(self.engine.dbs.ext_id, id.as_bytes())?.is_some() {
                return Err(ElmdbError::new(ErrorCode::EntityAlreadyExists, format!("entity '{id}' already exists")));
            }
        }

        let mut declared = BTreeMap::new();
        let mut extra = BTreeMap::new();
        let mut changed_fields = FieldMask::empty();

        for (fname, raw_val) in fields {
            if fname == "__proto__" || fname.starts_with("__archived_") {
                return Err(ElmdbError::new(
                    ErrorCode::ValidationFailed,
                    format!("reserved field name '{fname}' is not permitted"),
                ));
            }
            raw_val.validate_canonical()?;
            if let Some(fdef) = tdef.field_by_name(fname) {
                let resolved = self.validate_and_resolve_field(fdef, raw_val, slots)?;
                changed_fields.insert(fdef.id);
                declared.insert(fdef.id, resolved);
            } else if tdef.additional_fields {
                if raw_val.contains_internal_ref() {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!("extra field '{fname}' cannot contain internal EntityRef/DanglingRef"),
                    ));
                }
                extra.insert(fname.clone(), raw_val.clone());
            } else {
                return Err(ElmdbError::new(
                    ErrorCode::UnknownField,
                    format!("unknown field '{fname}' on type '{}'", tdef.name),
                ));
            }
        }

        // Check all required declared fields are present before allocating keys or mutating KV state.
        for fdef in tdef.fields() {
            if !fdef.archived && !fdef.optional && !declared.contains_key(&fdef.id) {
                return Err(ElmdbError::new(
                    ErrorCode::ValidationFailed,
                    format!("missing required field '{}.{}'", tdef.name, fdef.name),
                ));
            }
        }

        let key = self.alloc_entity_key()?;
        let ext_id = match external_id {
            Some(id) => id.to_owned(),
            None => self.alloc_auto_ext_id(tdef, key)?,
        };

        if !self.txn.put_no_overwrite(self.engine.dbs.ext_id, ext_id.as_bytes(), &key.0.to_le_bytes())? {
            return Err(ElmdbError::new(ErrorCode::EntityAlreadyExists, format!("entity '{ext_id}' already exists")));
        }

        let mut row = PackedRow {
            header: RowHeader::new(
                tdef.id,
                declared.len() as u16,
                ext_id.clone(),
                self.commit_seq,
                self.now_ms,
                self.now_ms,
                0,
            ),
            fields: declared,
            extra,
        };

        apply_entity_trash_state(
            &mut self.txn,
            &self.engine.dbs,
            tdef.id,
            key,
            TrashTransition::Create { row: &mut row, trashed: false },
        )?;
        self.write_row_and_blobs(key, None, &row, &[])?;
        self.update_ref_in_for_row(key, None, Some(&row))?;

        self.record_pending_entity(key, tdef.id, None, Some(row), changed_fields, true);
        if push_slot {
            slots.push((key, ext_id));
        }
        Ok(())
    }

    fn apply_patch_key(
        &mut self,
        key: EntityKey,
        old_raw: Vec<u8>,
        fields: &[(String, CanonicalValue)],
        slots: &[(EntityKey, String)],
    ) -> Result<()> {
        let schema = Arc::clone(&self.schema);
        let row_ref = PackedRowRef::parse(&old_raw)?;
        let hdr = row_ref.header();
        let tdef = require_active_type(&schema, hdr.type_id)?;
        if hdr.is_trashed() {
            return Err(ElmdbError::new(ErrorCode::EntityTrashed, format!("entity '{}' is trashed", hdr.ext_id)));
        }
        let touched_names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
        let (old_row, preserved_blobs) = self.decode_row_for_partial_write(key, &old_raw, tdef, &touched_names)?;

        let mut next = old_row.clone();
        let mut changed_fields = FieldMask::empty();
        for (fname, raw_val) in fields {
            if fname == "__proto__" || fname.starts_with("__archived_") {
                return Err(ElmdbError::new(
                    ErrorCode::ValidationFailed,
                    format!("reserved field name '{fname}' is not permitted"),
                ));
            }
            raw_val.validate_canonical()?;
            if let Some(fdef) = tdef.field_by_name(fname) {
                let resolved = self.validate_and_resolve_field(fdef, raw_val, slots)?;
                // Scrub any stale extra entry shadowed by a schema-evolved/renamed declared field.
                next.extra.remove(fname);
                if !next.fields.get(&fdef.id).is_some_and(|cur| cur.identical_repr(&resolved)) {
                    changed_fields.insert(fdef.id);
                    next.fields.insert(fdef.id, resolved);
                }
            } else if tdef.additional_fields {
                if raw_val.contains_internal_ref() {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!("extra field '{fname}' cannot contain internal EntityRef/DanglingRef"),
                    ));
                }
                // Scrub any archived declared field with the same name so a later Unset cannot resurrect it.
                for f in tdef.fields() {
                    if f.name == *fname && next.fields.remove(&f.id).is_some() {
                        changed_fields.insert(f.id);
                    }
                }
                if !next.extra.get(fname).is_some_and(|cur| cur.identical_repr(raw_val)) {
                    changed_fields.insert(crate::row::EXTRA_BLOB_FIELD_ID);
                    next.extra.insert(fname.clone(), raw_val.clone());
                }
            } else {
                return Err(ElmdbError::new(
                    ErrorCode::UnknownField,
                    format!("unknown field '{fname}' on type '{}'", tdef.name),
                ));
            }
        }
        next.header.updated_seq = self.commit_seq;
        next.header.updated_at_ms = self.now_ms;
        next.header.field_count = (next.fields.len() + preserved_blobs.len()) as u16;

        self.write_row_and_blobs(key, Some((&old_raw, &old_row)), &next, &preserved_blobs)?;
        self.update_ref_in_for_row(key, Some(&old_row), Some(&next))?;
        self.record_pending_entity(key, tdef.id, Some(old_row), Some(next), changed_fields, false);
        Ok(())
    }

    fn apply_op(&mut self, op: &WireOp, slots: &mut Vec<(EntityKey, String)>) -> Result<()> {
        self.ensure_write_ready()?;
        match op {
            WireOp::Create { type_name, external_id, fields } => {
                self.apply_create(type_name, external_id.as_deref(), fields, slots, true)
            }
            WireOp::Upsert { type_name, external_id, fields } => {
                validate_external_id(external_id)?;
                let schema = Arc::clone(&self.schema);
                let tdef = match schema.type_by_name_any(type_name) {
                    Some(t) if t.archived => {
                        return Err(ElmdbError::new(
                            ErrorCode::TypeArchived,
                            format!("type '{type_name}' is archived and read-only"),
                        ));
                    }
                    Some(t) => t,
                    None => {
                        return Err(ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}'")));
                    }
                };
                if let Some(raw_key) = self.txn.get(self.engine.dbs.ext_id, external_id.as_bytes())?.map(|b| b.to_vec())
                {
                    if raw_key.len() != 8 {
                        return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt ext_id key bytes"));
                    }
                    let key = EntityKey(u64::from_le_bytes(raw_key.try_into().unwrap()));
                    // Single `dbs.entities` fetch: check header first so TypeMismatch / EntityTrashed
                    // fail without decompressing fields or loading blobs, then reuse `old_raw`.
                    let old_raw = self.load_raw_row(key)?;
                    let hdr = PackedRowRef::parse(&old_raw)?.header();
                    if hdr.type_id != tdef.id {
                        let existing_type =
                            schema.type_by_id(hdr.type_id).map(|t| t.name.as_str()).unwrap_or("<unknown>");
                        return Err(ElmdbError::new(
                            ErrorCode::TypeMismatch,
                            format!(
                                "entity '{external_id}' exists with type '{existing_type}', cannot upsert as '{type_name}'"
                            ),
                        ));
                    }
                    if hdr.is_trashed() {
                        return Err(ElmdbError::new(
                            ErrorCode::EntityTrashed,
                            format!("entity '{external_id}' is trashed"),
                        ));
                    }
                    self.apply_patch_key(key, old_raw, fields, slots)
                } else {
                    self.apply_create(type_name, Some(external_id.as_str()), fields, slots, false)
                }
            }
            WireOp::Patch { target, fields } => {
                let key = self.resolve_target(target, slots)?;
                let old_raw = self.load_raw_row(key)?;
                self.apply_patch_key(key, old_raw, fields, slots)
            }
            WireOp::Unset { target, fields } => {
                let key = self.resolve_target(target, slots)?;
                let old_raw = self.load_raw_row(key)?;
                let schema = Arc::clone(&self.schema);
                let hdr = PackedRowRef::parse(&old_raw)?.header();
                let tdef = require_active_type(&schema, hdr.type_id)?;
                if hdr.is_trashed() {
                    return Err(ElmdbError::new(
                        ErrorCode::EntityTrashed,
                        format!("entity '{}' is trashed", hdr.ext_id),
                    ));
                }
                let touched_names: Vec<&str> = fields.iter().map(String::as_str).collect();
                let (old_row, preserved_blobs) =
                    self.decode_row_for_partial_write(key, &old_raw, tdef, &touched_names)?;

                let mut next = old_row.clone();
                let mut changed_fields = FieldMask::empty();
                for fname in fields {
                    if let Some(fdef) = tdef.field_by_name(fname) {
                        if !fdef.optional {
                            return Err(ElmdbError::new(
                                ErrorCode::ValidationFailed,
                                format!("cannot unset required field '{}.{}'", tdef.name, fdef.name),
                            ));
                        }
                        // Scrub any stale extra entry shadowed by a schema-evolved/renamed declared field.
                        next.extra.remove(fname);
                        if next.fields.remove(&fdef.id).is_some() {
                            changed_fields.insert(fdef.id);
                        }
                    } else {
                        let mut matched_archived = false;
                        for f in tdef.fields() {
                            if f.name == *fname {
                                matched_archived = true;
                                if next.fields.remove(&f.id).is_some() {
                                    changed_fields.insert(f.id);
                                }
                            }
                        }
                        if matched_archived || tdef.additional_fields {
                            if next.extra.remove(fname).is_some() {
                                changed_fields.insert(crate::row::EXTRA_BLOB_FIELD_ID);
                            }
                        } else {
                            return Err(ElmdbError::new(
                                ErrorCode::UnknownField,
                                format!("unknown field '{fname}' on type '{}'", tdef.name),
                            ));
                        }
                    }
                }
                next.header.updated_seq = self.commit_seq;
                next.header.updated_at_ms = self.now_ms;
                next.header.field_count = (next.fields.len() + preserved_blobs.len()) as u16;

                self.write_row_and_blobs(key, Some((&old_raw, &old_row)), &next, &preserved_blobs)?;
                self.update_ref_in_for_row(key, Some(&old_row), Some(&next))?;
                self.record_pending_entity(key, tdef.id, Some(old_row), Some(next), changed_fields, false);
                Ok(())
            }
            WireOp::Trash { target } => {
                let key = self.resolve_target(target, slots)?;
                let (old_raw, old_row) = self.load_packed_row_with_raw(key)?;
                let type_id = require_active_type(&self.schema, old_row.header.type_id)?.id;
                if old_row.header.is_trashed() {
                    return Err(ElmdbError::new(
                        ErrorCode::EntityTrashed,
                        format!("entity '{}' is already trashed", old_row.header.ext_id),
                    ));
                }
                let mut next = old_row.clone();
                next.header.trashed_at_ms = self.now_ms;
                next.header.updated_seq = self.commit_seq;
                next.header.updated_at_ms = self.now_ms;

                apply_entity_trash_state(
                    &mut self.txn,
                    &self.engine.dbs,
                    type_id,
                    key,
                    TrashTransition::Trash { row: &mut next },
                )?;
                self.write_row_and_blobs(key, Some((&old_raw, &old_row)), &next, &[])?;
                self.record_pending_entity(key, type_id, Some(old_row), Some(next), FieldMask::empty(), true);
                Ok(())
            }
            WireOp::Restore { target } => {
                let key = self.resolve_target(target, slots)?;
                let (old_raw, old_row) = self.load_packed_row_with_raw(key)?;
                let type_id = require_active_type(&self.schema, old_row.header.type_id)?.id;
                if !old_row.header.is_trashed() {
                    return Err(ElmdbError::new(
                        ErrorCode::EntityNotTrashed,
                        format!("entity '{}' is not trashed", old_row.header.ext_id),
                    ));
                }
                let mut next = old_row.clone();
                next.header.trashed_at_ms = 0;
                next.header.updated_seq = self.commit_seq;
                next.header.updated_at_ms = self.now_ms;

                apply_entity_trash_state(
                    &mut self.txn,
                    &self.engine.dbs,
                    type_id,
                    key,
                    TrashTransition::Restore { row: &mut next },
                )?;
                self.write_row_and_blobs(key, Some((&old_raw, &old_row)), &next, &[])?;
                self.record_pending_entity(key, type_id, Some(old_row), Some(next), FieldMask::empty(), true);
                Ok(())
            }
            WireOp::Destroy { target } => {
                let key = self.resolve_target(target, slots)?;
                let (old_raw, old_row) = self.load_packed_row_with_raw(key)?;
                // Archived types remain purgeable via Destroy so uninstalled pack data can be cleaned up.
                let type_id = old_row.header.type_id;

                // 1. Enforce `ref_in` `onDelete` policies (read-only Restrict check first, then SetNull / AllowDangling).
                self.enforce_ref_in_on_destroy(key, &old_row.header.ext_id)?;

                // 2. Cascade-remove all incident edges (both outgoing and incoming).
                let incident_rel_keys = self.collect_incident_rel_keys(key)?;
                for rel_key in incident_rel_keys {
                    self.delete_edge_by_key(rel_key)?;
                }

                // 3. Remove referrer entries owned by this entity, blobs, ext_id, type_list, and row.
                self.update_ref_in_for_row(key, Some(&old_row), None)?;
                let old_blobs = blob_field_ids_of(&old_raw)?;
                for fid in old_blobs {
                    self.txn.del(self.engine.dbs.blobs, &blob_key(key, fid))?;
                }
                self.txn.del(self.engine.dbs.ext_id, old_row.header.ext_id.as_bytes())?;
                apply_entity_trash_state(
                    &mut self.txn,
                    &self.engine.dbs,
                    type_id,
                    key,
                    TrashTransition::Destroy { was_trashed: old_row.header.is_trashed() },
                )?;
                self.txn.del(self.engine.dbs.entities, &key.to_ne_bytes())?;

                self.record_pending_entity(key, type_id, Some(old_row), None, FieldMask::empty(), true);
                Ok(())
            }
            WireOp::Link { source, rel_kind, target, weight, info } => {
                let src = self.resolve_target(source, slots)?;
                let dst = self.resolve_target(target, slots)?;
                let rdef = self
                    .schema
                    .relation_by_name(rel_kind)
                    .ok_or_else(|| {
                        ElmdbError::new(ErrorCode::UnknownRelation, format!("unknown relation '{rel_kind}'"))
                    })?
                    .clone();

                let src_hdr = self.load_row_header(src)?;
                let dst_hdr = self.load_row_header(dst)?;
                let _ = require_active_type(&self.schema, src_hdr.type_id)?;
                let _ = require_active_type(&self.schema, dst_hdr.type_id)?;
                if src_hdr.is_trashed() || dst_hdr.is_trashed() {
                    return Err(ElmdbError::new(ErrorCode::EntityTrashed, "cannot link a trashed entity"));
                }

                if !rdef.endpoints.is_empty() && !rdef.endpoints.contains(&(src_hdr.type_id, dst_hdr.type_id)) {
                    return Err(ElmdbError::new(
                        ErrorCode::EndpointMismatch,
                        format!("relation '{}' does not allow these endpoint types", rdef.name),
                    ));
                }

                // Enforce cardinality and reject duplicate parallel edges on single-valued cardinalities.
                self.check_cardinality(&rdef, src, dst)?;

                // Enforce acyclicity via zero-String-allocation `FxHashSet<u64>` DFS.
                if rdef.acyclic && (src == dst || self.reachable_via(rdef.id, dst, src)?) {
                    return Err(ElmdbError::new(
                        ErrorCode::CycleDetected,
                        format!("linking '{}' would introduce a cycle", rdef.name),
                    ));
                }

                let w = match weight {
                    Some(bits) => {
                        let f = f64::from_bits(*bits);
                        if !f.is_finite() {
                            return Err(ElmdbError::new(ErrorCode::ValidationFailed, "relation weight must be finite"));
                        }
                        if !rdef.weighted && f != 1.0 {
                            return Err(ElmdbError::new(
                                ErrorCode::ValidationFailed,
                                format!("relation '{}' is unweighted", rdef.name),
                            ));
                        }
                        if f == 0.0 { 0.0 } else { f }
                    }
                    None => 1.0,
                };
                if let Some(info_val) = info {
                    info_val.validate_canonical()?;
                    if info_val.contains_internal_ref() {
                        return Err(ElmdbError::new(
                            ErrorCode::ValidationFailed,
                            "relation info cannot contain internal EntityRef/DanglingRef",
                        ));
                    }
                }

                let rel_key = self.alloc_rel_key()?;
                let edge = PackedEdge {
                    key: rel_key,
                    kind: rdef.id,
                    src,
                    dst,
                    weight: w,
                    created_at_ms: self.now_ms,
                    info: info.clone(),
                };
                self.txn.put(self.engine.dbs.relations, &rel_key.to_ne_bytes(), &edge.encode())?;
                self.write_adj_entries(&edge)?;
                self.record_pending_edge(
                    rel_key,
                    rdef.id,
                    None,
                    Some(edge),
                    (Some(src_hdr.type_id), Some(dst_hdr.type_id)),
                );
                Ok(())
            }
            WireOp::Unlink { source, rel_kind, target } => {
                // Validate in the exact same order as `WireOp::Link`: resolve targets and relation
                // name first, then load headers, check active types, and reject trashed entities.
                let src = self.resolve_target(source, slots)?;
                let dst_filter = match target {
                    Some(t) => Some(self.resolve_target(t, slots)?),
                    None => None,
                };
                let kind_filter = match rel_kind {
                    Some(name) => Some(
                        self.schema
                            .relation_by_name(name)
                            .ok_or_else(|| {
                                ElmdbError::new(ErrorCode::UnknownRelation, format!("unknown relation '{name}'"))
                            })?
                            .id,
                    ),
                    None => None,
                };
                let src_hdr = self.load_row_header(src)?;
                let dst_hdr = match dst_filter {
                    Some(d) => Some(self.load_row_header(d)?),
                    None => None,
                };
                let _ = require_active_type(&self.schema, src_hdr.type_id)?;
                if let Some(ref dh) = dst_hdr {
                    let _ = require_active_type(&self.schema, dh.type_id)?;
                }
                if src_hdr.is_trashed() || dst_hdr.as_ref().is_some_and(RowHeader::is_trashed) {
                    return Err(ElmdbError::new(ErrorCode::EntityTrashed, "cannot unlink a trashed entity"));
                }
                let to_delete = self.find_outgoing_edges(src, kind_filter, dst_filter)?;
                // Wildcard `Unlink` (`rel_kind: None` or `target: None`) must enforce the same
                // active-relation, active-target-type, and non-trashed-target invariants on every
                // matched edge atomically before deleting any edge.
                if kind_filter.is_none() || dst_filter.is_none() {
                    for &rel_key in &to_delete {
                        let Some(raw) = self.txn.get(self.engine.dbs.relations, &rel_key.to_ne_bytes())? else {
                            continue;
                        };
                        let edge = PackedEdge::decode(rel_key, &raw)?;
                        if kind_filter.is_none() && self.schema.relation_by_id(edge.kind).is_none_or(|r| r.archived) {
                            return Err(ElmdbError::new(
                                ErrorCode::UnknownRelation,
                                format!("cannot unlink archived relation kind {}", edge.kind.0),
                            ));
                        }
                        if dst_filter.is_none() {
                            let dh = self.load_row_header(edge.dst)?;
                            let _ = require_active_type(&self.schema, dh.type_id)?;
                            if dh.is_trashed() {
                                return Err(ElmdbError::new(
                                    ErrorCode::EntityTrashed,
                                    "cannot unlink a trashed entity",
                                ));
                            }
                        }
                    }
                }
                for rel_key in to_delete {
                    self.delete_edge_by_key(rel_key)?;
                }
                Ok(())
            }
        }
    }

    fn load_row_header(&self, key: EntityKey) -> Result<RowHeader> {
        let raw = self
            .txn
            .get(self.engine.dbs.entities, &key.to_ne_bytes())?
            .ok_or_else(|| ElmdbError::new(ErrorCode::EntityNotFound, format!("entity key {} not found", key.0)))?;
        Ok(decode_row_header(&raw)?.0)
    }

    fn load_raw_row(&self, key: EntityKey) -> Result<Vec<u8>> {
        self.txn
            .get(self.engine.dbs.entities, &key.to_ne_bytes())?
            .map(std::borrow::Cow::into_owned)
            .ok_or_else(|| ElmdbError::new(ErrorCode::EntityNotFound, format!("entity key {} not found", key.0)))
    }

    fn load_packed_row_with_raw(&self, key: EntityKey) -> Result<(Vec<u8>, PackedRow)> {
        let raw = self.load_raw_row(key)?;
        let row = decode_row(&raw, |fid| {
            Ok(self.txn.get(self.engine.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
        })?;
        Ok((raw, row))
    }

    /// Decodes a row for `Patch` / `Unset` while skipping `dbs.blobs` fetches for untouched,
    /// unindexed, non-`Ref` spilled blobs strictly exceeding `INLINE_BLOB_THRESHOLD` (4 KiB)
    /// whenever no Rust `beforeCommit` hook is registered and `key` has not already been mutated
    /// earlier in this transaction.
    fn decode_row_for_partial_write(
        &self,
        key: EntityKey,
        raw: &[u8],
        tdef: &TypeDef,
        touched_names: &[&str],
    ) -> Result<(PackedRow, Vec<(FieldId, usize)>)> {
        let hdr = PackedRowRef::parse(raw)?.header();
        let already_touched =
            self.pending_deltas.entities.contains_key(&key) || self.total_deltas.entities.contains_key(&key);
        if !hdr.has_blobs() || already_touched || self.engine.has_any_hooks() {
            let row = decode_row(raw, |fid| {
                Ok(self.txn.get(self.engine.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
            })?;
            return Ok((row, Vec::new()));
        }

        let mut unskippable = FieldMask::empty();
        for &fname in touched_names {
            for f in tdef.fields() {
                if f.name == fname {
                    unskippable.insert(f.id);
                }
            }
        }
        for idx in &self.schema.indexes {
            if idx.type_id != tdef.id {
                continue;
            }
            match &idx.kind {
                IndexKind::Value { fields, include, preview_field, .. } => {
                    for &fid in fields {
                        unskippable.insert(fid);
                    }
                    for &fid in include {
                        unskippable.insert(fid);
                    }
                    if let Some((fid, _)) = preview_field {
                        unskippable.insert(*fid);
                    }
                }
                IndexKind::Order { field, .. } => unskippable.insert(*field),
                IndexKind::Text { fields } => {
                    for &(fid, _) in fields {
                        unskippable.insert(fid);
                    }
                }
                IndexKind::Trigram { fields } | IndexKind::Vector { fields, .. } => {
                    for &fid in fields {
                        unskippable.insert(fid);
                    }
                }
                IndexKind::Rank { .. } => {}
            }
        }

        decode_row_skipping_blobs(
            raw,
            |fid, orig_len| {
                orig_len > INLINE_BLOB_THRESHOLD
                    && !unskippable.contains(fid)
                    && tdef.field_by_id(fid).is_some_and(|fd| !fd.kind.contains_ref())
            },
            |fid| Ok(self.txn.get(self.engine.dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned)),
        )
    }

    fn write_row_and_blobs(
        &mut self,
        key: EntityKey,
        old: Option<(&[u8], &PackedRow)>,
        next: &PackedRow,
        preserved_blobs: &[(FieldId, usize)],
    ) -> Result<()> {
        let prev_blobs: FxHashSet<FieldId> = match old {
            Some((old_raw, _)) => blob_field_ids_of(old_raw)?.into_iter().collect(),
            None => FxHashSet::default(),
        };
        let enc = encode_row_with_reuse_preserving_blobs(next, old, preserved_blobs)?;
        let new_blob_set: FxHashSet<FieldId> = enc.blob_field_ids.iter().copied().collect();

        // `encode_row_with_reuse_preserving_blobs` emits only newly spilled or changed blobs;
        // unchanged already-spilled blobs remain untouched in `dbs.blobs`.
        for (fid, blob_bytes) in enc.blobs {
            self.txn.put(self.engine.dbs.blobs, &blob_key(key, fid), &blob_bytes)?;
        }
        // Delete any previously spilled blobs that are no longer spilled or were unset.
        for old_fid in prev_blobs {
            if !new_blob_set.contains(&old_fid) {
                self.txn.del(self.engine.dbs.blobs, &blob_key(key, old_fid))?;
            }
        }
        self.txn.put(self.engine.dbs.entities, &key.to_ne_bytes(), &enc.row_bytes)?;
        Ok(())
    }

    fn validate_and_resolve_field(
        &self,
        fdef: &FieldDef,
        val: &CanonicalValue,
        slots: &[(EntityKey, String)],
    ) -> Result<CanonicalValue> {
        if matches!(val, CanonicalValue::Null) {
            if fdef.nullable {
                return Ok(CanonicalValue::Null);
            }
            return Err(ElmdbError::new(ErrorCode::ValidationFailed, format!("field '{}' is not nullable", fdef.name)));
        }
        self.validate_kind(&fdef.kind, val, &fdef.name, slots)
    }

    fn validate_kind(
        &self,
        kind: &FieldKind,
        val: &CanonicalValue,
        path: &str,
        slots: &[(EntityKey, String)],
    ) -> Result<CanonicalValue> {
        validate_field_kind_with_resolver(kind, val, path, false, &mut |to, ext_id| {
            let target_key = self.resolve_target(&EntityTarget::ExternalId(ext_id.to_owned()), slots)?;
            let hdr = self.load_row_header(target_key)?;
            if !to.contains(&hdr.type_id) {
                return Err(ElmdbError::new(
                    ErrorCode::ValidationFailed,
                    format!("field '{path}' cannot reference entity '{ext_id}' of disallowed type"),
                ));
            }
            Ok(target_key)
        })
    }

    fn update_ref_in_for_row(
        &mut self,
        referrer: EntityKey,
        before: Option<&PackedRow>,
        after: Option<&PackedRow>,
    ) -> Result<()> {
        let mut old_refs: FxHashSet<(EntityKey, FieldId)> = FxHashSet::default();
        if let Some(row) = before {
            for (&fid, val) in &row.fields {
                collect_entity_refs(val, fid, &mut old_refs);
            }
        }
        let mut new_refs: FxHashSet<(EntityKey, FieldId)> = FxHashSet::default();
        if let Some(row) = after {
            for (&fid, val) in &row.fields {
                collect_entity_refs(val, fid, &mut new_refs);
            }
        }
        for &(target, fid) in old_refs.difference(&new_refs) {
            self.txn.del(self.engine.dbs.adj, &ref_in_key(target, referrer, fid))?;
        }
        for &(target, fid) in new_refs.difference(&old_refs) {
            self.txn.put(self.engine.dbs.adj, &ref_in_key(target, referrer, fid), &[])?;
        }
        Ok(())
    }

    fn enforce_ref_in_on_destroy(&mut self, target: EntityKey, target_ext_id: &str) -> Result<()> {
        let mut prefix = [0u8; 9];
        prefix[0] = TAG_REF_IN;
        prefix[1..9].copy_from_slice(&target.to_be_bytes());

        // Collect referrers first before mutating LMDB.
        let mut refs: Vec<(EntityKey, FieldId)> = Vec::new();
        {
            let mut cur = self.txn.cursor(self.engine.dbs.adj)?;
            let mut entry = cur.seek_ge(&prefix)?;
            while let Some((k, _)) = entry {
                if k.len() != 19 || k[0..9] != prefix {
                    break;
                }
                let referrer = EntityKey::from_be_bytes(k[9..17].try_into().expect("8"));
                let fid = FieldId(u16::from_be_bytes([k[17], k[18]]));
                refs.push((referrer, fid));
                entry = cur.next()?;
            }
        }
        if refs.is_empty() {
            return Ok(());
        }

        // Group by referrer so each referrer row is checked & rewritten at most once.
        let mut by_referrer: BTreeMap<EntityKey, Vec<FieldId>> = BTreeMap::new();
        for (r, fid) in refs {
            if r != target {
                by_referrer.entry(r).or_default().push(fid);
            }
        }

        struct RefCleanupPlan {
            referrer_key: EntityKey,
            type_id: TypeId,
            old_raw: Vec<u8>,
            old_row: PackedRow,
            field_policies: Vec<(FieldId, OnDeletePolicy, bool)>,
        }

        // Pass 1 (read-only): reject immediately if ANY active Restrict referrer exists before mutating anything!
        let mut plans: Vec<RefCleanupPlan> = Vec::with_capacity(by_referrer.len());
        for (referrer_key, fids) in by_referrer {
            let (old_raw, old_row) = self.load_packed_row_with_raw(referrer_key)?;
            let tdef = self
                .schema
                .type_by_id(old_row.header.type_id)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "missing TypeDef for referrer"))?;

            let mut field_policies = Vec::with_capacity(fids.len());
            for fid in fids {
                let fdef = tdef
                    .field_by_id(fid)
                    .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "missing FieldDef for ref_in"))?;
                // Archived types/fields fall back to AllowDangling so archived data never permanently locks active rows.
                let policy = if tdef.archived || fdef.archived {
                    OnDeletePolicy::AllowDangling
                } else {
                    fdef.kind.ref_policy().map_or(OnDeletePolicy::Restrict, |(_, p)| p)
                };
                if policy == OnDeletePolicy::Restrict {
                    return Err(ElmdbError::new(
                        ErrorCode::Referenced,
                        format!(
                            "cannot destroy '{}': referenced by '{}' field '{}.{}'",
                            target_ext_id, old_row.header.ext_id, tdef.name, fdef.name
                        ),
                    ));
                }
                field_policies.push((fid, policy, fdef.nullable));
            }
            plans.push(RefCleanupPlan { referrer_key, type_id: tdef.id, old_raw, old_row, field_policies });
        }

        // Pass 2: apply SetNull (recursively through nested lists) and AllowDangling rewrites.
        for RefCleanupPlan { referrer_key, type_id, old_raw, old_row, field_policies } in plans {
            let mut next = old_row.clone();
            let mut changed_fields = FieldMask::empty();

            for (fid, policy, nullable) in field_policies {
                match policy {
                    OnDeletePolicy::Restrict => unreachable!("checked in pass 1"),
                    OnDeletePolicy::SetNull => match next.fields.get_mut(&fid) {
                        Some(CanonicalValue::EntityRef(k)) if *k == target.0 => {
                            if nullable {
                                next.fields.insert(fid, CanonicalValue::Null);
                            } else {
                                next.fields.remove(&fid);
                            }
                            changed_fields.insert(fid);
                        }
                        Some(val @ CanonicalValue::Array(_)) => {
                            if remove_ref_from_value(val, target.0) {
                                changed_fields.insert(fid);
                            }
                        }
                        _ => {}
                    },
                    OnDeletePolicy::AllowDangling => {
                        if let Some(val) = next.fields.get_mut(&fid)
                            && rewrite_ref_to_dangling(val, target.0, target_ext_id)
                        {
                            changed_fields.insert(fid);
                        }
                    }
                }
            }

            if !changed_fields.is_empty() {
                next.header.updated_seq = self.commit_seq;
                next.header.updated_at_ms = self.now_ms;
                next.header.field_count = next.fields.len() as u16;
                self.write_row_and_blobs(referrer_key, Some((&old_raw, &old_row)), &next, &[])?;
                self.update_ref_in_for_row(referrer_key, Some(&old_row), Some(&next))?;
                self.record_pending_entity(referrer_key, type_id, Some(old_row), Some(next), changed_fields, false);
            }
        }
        Ok(())
    }

    fn write_adj_entries(&mut self, edge: &PackedEdge) -> Result<()> {
        let mut val = [0u8; 16];
        val[0..8].copy_from_slice(&edge.dst.to_be_bytes());
        val[8..16].copy_from_slice(&edge.weight.to_bits().to_le_bytes());
        self.txn.put(self.engine.dbs.adj, &adj_key(TAG_ADJ_OUT, edge.src, edge.kind, edge.key), &val)?;

        val[0..8].copy_from_slice(&edge.src.to_be_bytes());
        self.txn.put(self.engine.dbs.adj, &adj_key(TAG_ADJ_IN, edge.dst, edge.kind, edge.key), &val)?;

        self.txn.put(self.engine.dbs.adj, &adj_by_kind_key(edge.kind, edge.key), &[])?;
        Ok(())
    }

    fn delete_edge_by_key(&mut self, rel_key: RelKey) -> Result<()> {
        let Some(raw) = self.txn.get(self.engine.dbs.relations, &rel_key.to_ne_bytes())? else {
            return Ok(());
        };
        let edge = PackedEdge::decode(rel_key, &raw)?;
        self.txn.del(self.engine.dbs.adj, &adj_key(TAG_ADJ_OUT, edge.src, edge.kind, rel_key))?;
        self.txn.del(self.engine.dbs.adj, &adj_key(TAG_ADJ_IN, edge.dst, edge.kind, rel_key))?;
        self.txn.del(self.engine.dbs.adj, &adj_by_kind_key(edge.kind, rel_key))?;
        self.txn.del(self.engine.dbs.relations, &rel_key.to_ne_bytes())?;

        // Track endpoint types so `beforeCommit` hooks watching those types see the unlink!
        let src_ty = self.load_row_header(edge.src).ok().map(|h| h.type_id);
        let dst_ty = self.load_row_header(edge.dst).ok().map(|h| h.type_id);
        self.record_pending_edge(rel_key, edge.kind, Some(edge), None, (src_ty, dst_ty));
        Ok(())
    }

    fn check_cardinality(&self, rdef: &crate::catalog::RelKindDef, src: EntityKey, dst: EntityKey) -> Result<()> {
        check_cardinality_in_txn(&self.txn, &self.engine.dbs, rdef, src, dst)
    }

    fn reachable_via(&self, kind: RelKindId, start: EntityKey, goal: EntityKey) -> Result<bool> {
        reachable_via_in_txn(&self.txn, &self.engine.dbs, kind, start, goal)
    }

    fn find_outgoing_edges(
        &self,
        src: EntityKey,
        kind_filter: Option<RelKindId>,
        dst_filter: Option<EntityKey>,
    ) -> Result<Vec<RelKey>> {
        let mut prefix = Vec::with_capacity(11);
        prefix.push(TAG_ADJ_OUT);
        prefix.extend_from_slice(&src.to_be_bytes());
        if let Some(k) = kind_filter {
            prefix.extend_from_slice(&k.0.to_be_bytes());
        }
        let mut out = Vec::new();
        let mut cur = self.txn.cursor(self.engine.dbs.adj)?;
        let mut entry = cur.seek_ge(&prefix)?;
        while let Some((k, v)) = entry {
            if !k.starts_with(&prefix) || k.len() != 19 {
                break;
            }
            let Some(far_bytes) = v.get(0..8) else {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated adj value"));
            };
            let far = EntityKey(decode_u64_be(far_bytes, "adj far")?);
            if dst_filter.is_none_or(|d| d == far) {
                out.push(RelKey(decode_u64_be(&k[11..19], "adj rel_key")?));
            }
            entry = cur.next()?;
        }
        Ok(out)
    }

    fn collect_incident_rel_keys(&self, node: EntityKey) -> Result<Vec<RelKey>> {
        let mut out = BTreeSet::new();
        for tag in [TAG_ADJ_OUT, TAG_ADJ_IN] {
            let mut prefix = [0u8; 9];
            prefix[0] = tag;
            prefix[1..9].copy_from_slice(&node.to_be_bytes());
            let mut cur = self.txn.cursor(self.engine.dbs.adj)?;
            let mut entry = cur.seek_ge(&prefix)?;
            while let Some((k, _)) = entry {
                if k.len() != 19 || k[0..9] != prefix {
                    break;
                }
                out.insert(RelKey::from_be_bytes(k[11..19].try_into().expect("8")));
                entry = cur.next()?;
            }
        }
        Ok(out.into_iter().collect())
    }
}

fn first_adj_far_in_txn<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    tag: u8,
    node: EntityKey,
    kind: RelKindId,
) -> Result<Option<EntityKey>> {
    let mut prefix = [0u8; 11];
    prefix[0] = tag;
    prefix[1..9].copy_from_slice(&node.to_be_bytes());
    prefix[9..11].copy_from_slice(&kind.0.to_be_bytes());

    let mut cur = txn.cursor(dbs.adj)?;
    if let Some((k, v)) = cur.seek_ge(&prefix)?
        && k.len() == 19
        && k[0..11] == prefix
    {
        let Some(far_bytes) = v.get(0..8) else {
            return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated adj value"));
        };
        return Ok(Some(EntityKey(decode_u64_be(far_bytes, "adj far")?)));
    }
    Ok(None)
}

fn check_cardinality_in_txn<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    rdef: &crate::catalog::RelKindDef,
    src: EntityKey,
    dst: EntityKey,
) -> Result<()> {
    match rdef.cardinality {
        Cardinality::ManyToMany => Ok(()),
        Cardinality::ManyToOne => {
            if let Some(existing) = first_adj_far_in_txn(txn, dbs, TAG_ADJ_OUT, src, rdef.id)? {
                if existing == dst {
                    return Err(ElmdbError::new(
                        ErrorCode::RelationAlreadyExists,
                        format!("relation '{}' already links these entities", rdef.name),
                    ));
                }
                return Err(ElmdbError::new(
                    ErrorCode::CardinalityViolation,
                    format!("relation '{}' is many-to-one (source already linked elsewhere)", rdef.name),
                ));
            }
            Ok(())
        }
        Cardinality::OneToMany => {
            if let Some(existing) = first_adj_far_in_txn(txn, dbs, TAG_ADJ_IN, dst, rdef.id)? {
                if existing == src {
                    return Err(ElmdbError::new(
                        ErrorCode::RelationAlreadyExists,
                        format!("relation '{}' already links these entities", rdef.name),
                    ));
                }
                return Err(ElmdbError::new(
                    ErrorCode::CardinalityViolation,
                    format!("relation '{}' is one-to-many (target already linked from elsewhere)", rdef.name),
                ));
            }
            Ok(())
        }
        Cardinality::OneToOne => {
            if let Some(existing) = first_adj_far_in_txn(txn, dbs, TAG_ADJ_OUT, src, rdef.id)? {
                if existing == dst {
                    return Err(ElmdbError::new(
                        ErrorCode::RelationAlreadyExists,
                        format!("relation '{}' already links these entities", rdef.name),
                    ));
                }
                return Err(ElmdbError::new(
                    ErrorCode::CardinalityViolation,
                    format!("relation '{}' is one-to-one", rdef.name),
                ));
            }
            if first_adj_far_in_txn(txn, dbs, TAG_ADJ_IN, dst, rdef.id)?.is_some() {
                return Err(ElmdbError::new(
                    ErrorCode::CardinalityViolation,
                    format!("relation '{}' is one-to-one", rdef.name),
                ));
            }
            Ok(())
        }
    }
}

fn reachable_via_in_txn<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    kind: RelKindId,
    start: EntityKey,
    goal: EntityKey,
) -> Result<bool> {
    let mut visited: FxHashSet<u64> = FxHashSet::default();
    let mut stack = vec![start];
    visited.insert(start.0);

    while let Some(node) = stack.pop() {
        let mut prefix = [0u8; 11];
        prefix[0] = TAG_ADJ_OUT;
        prefix[1..9].copy_from_slice(&node.to_be_bytes());
        prefix[9..11].copy_from_slice(&kind.0.to_be_bytes());

        let mut cur = txn.cursor(dbs.adj)?;
        let mut entry = cur.seek_ge(&prefix)?;
        while let Some((k, v)) = entry {
            if k.len() != 19 || k[0..11] != prefix {
                break;
            }
            let Some(far_bytes) = v.get(0..8) else {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "truncated adj value"));
            };
            let far = EntityKey(decode_u64_be(far_bytes, "adj far")?);
            if far == goal {
                return Ok(true);
            }
            if visited.insert(far.0) {
                stack.push(far);
            }
            entry = cur.next()?;
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Key builders & read helpers
// ---------------------------------------------------------------------------

fn validate_counter_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_COUNTER_NAME_BYTES {
        return Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            format!("counter name length {} out of 1..={MAX_COUNTER_NAME_BYTES}", name.len()),
        ));
    }
    if name.as_bytes().contains(&0) {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "counter name must not contain NUL bytes"));
    }
    Ok(())
}

fn counter_key(name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + name.len());
    key.push(SEQ_COUNTER_PREFIX);
    key.extend_from_slice(name.as_bytes());
    key
}

/// Atomically increments named transactional counter `name` inside `txn` and returns the new value (`1, 2, ...`).
pub fn next_counter_in_txn<W: KvMut>(txn: &mut W, dbs: &SystemDbs, name: &str) -> Result<u64> {
    next_counter_bounded_in_txn(txn, dbs, name, u64::MAX)
}

/// Atomically increments named transactional counter `name` inside `txn` iff the resulting value
/// is `<= max_value` (returning `ErrorCode::ResourceLimit` without mutating `sequences` otherwise).
pub fn next_counter_bounded_in_txn<W: KvMut>(txn: &mut W, dbs: &SystemDbs, name: &str, max_value: u64) -> Result<u64> {
    validate_counter_name(name)?;
    let key = counter_key(name);
    let next = match txn.get(dbs.sequences, &key)? {
        Some(bytes) => decode_u64_le(&bytes, "counter")?
            .checked_add(1)
            .ok_or_else(|| ElmdbError::new(ErrorCode::ResourceLimit, format!("counter '{name}' u64 exhausted")))?,
        None => 1,
    };
    if next > max_value {
        return Err(ElmdbError::new(
            ErrorCode::ResourceLimit,
            format!("counter '{name}' would exceed maximum safe value {max_value}"),
        ));
    }
    txn.put(dbs.sequences, &key, &next.to_le_bytes())?;
    Ok(next)
}

/// Reads the current value of named transactional counter `name` (`0` if unset).
pub fn get_counter_in_txn<R: KvRead>(txn: &R, dbs: &SystemDbs, name: &str) -> Result<u64> {
    validate_counter_name(name)?;
    let key = counter_key(name);
    match txn.get(dbs.sequences, &key)? {
        Some(bytes) => decode_u64_le(&bytes, "counter"),
        None => Ok(0),
    }
}

/// Sets named transactional counter `name` to `value` inside `txn`.
pub fn set_counter_in_txn<W: KvMut>(txn: &mut W, dbs: &SystemDbs, name: &str, value: u64) -> Result<()> {
    validate_counter_name(name)?;
    let key = counter_key(name);
    txn.put(dbs.sequences, &key, &value.to_le_bytes())?;
    Ok(())
}

/// Lists all persisted named transactional counters (used by lossless `dump()`).
pub fn list_counters_in_txn<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    let mut cur = txn.cursor(dbs.sequences)?;
    let prefix = [SEQ_COUNTER_PREFIX];
    let mut entry = cur.seek_ge(&prefix)?;
    while let Some((k, v)) = entry {
        if k.first() != Some(&SEQ_COUNTER_PREFIX) {
            break;
        }
        let name = std::str::from_utf8(&k[1..])
            .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "non-UTF-8 counter name in sequences"))?;
        let val = decode_u64_le(&v, "counter")?;
        out.insert(name.to_owned(), val);
        entry = cur.next()?;
    }
    Ok(out)
}

fn type_membership_key(type_id: TypeId, entity: EntityKey, trashed: bool) -> [u8; 11] {
    let mut k = [0u8; 11];
    k[0] = if trashed { TAG_TYPE_TRASHED } else { TAG_TYPE_LIVE };
    k[1..3].copy_from_slice(&type_id.0.to_be_bytes());
    k[3..11].copy_from_slice(&entity.to_be_bytes());
    k
}

/// Exhaustive entity trash-state transitions routed through [`apply_entity_trash_state`].
enum TrashTransition<'a> {
    Create { row: &'a mut PackedRow, trashed: bool },
    StampUnchanged { row: &'a mut PackedRow, trashed: bool },
    Trash { row: &'a mut PackedRow },
    Restore { row: &'a mut PackedRow },
    Destroy { was_trashed: bool },
}

/// Single authoritative choke point for entity trash state (`RowHeader.set_trashed` +
/// `TAG_TYPE_LIVE` / `TAG_TYPE_TRASHED` in `dbs.adj`).
///
/// Every transition (`Create`, `BulkLoad`, `Trash`, `Restore`, `Destroy`) routes through this
/// function so `RowHeader.is_trashed()` and `dbs.adj`'s live/trashed ranges can never diverge,
/// while preserving all non-trash storage flags (`FLAG_HAS_BLOBS`, `FLAG_HAS_EXTRA`, etc.).
fn apply_entity_trash_state<W: KvMut>(
    txn: &mut W,
    dbs: &SystemDbs,
    type_id: TypeId,
    key: EntityKey,
    transition: TrashTransition<'_>,
) -> Result<()> {
    match transition {
        TrashTransition::Create { row, trashed } => {
            row.header.set_trashed(trashed);
            txn.put(dbs.adj, &type_membership_key(type_id, key, trashed), &[])?;
        }
        TrashTransition::StampUnchanged { row, trashed } => {
            row.header.set_trashed(trashed);
        }
        TrashTransition::Trash { row } => {
            row.header.set_trashed(true);
            txn.del(dbs.adj, &type_membership_key(type_id, key, false))?;
            txn.put(dbs.adj, &type_membership_key(type_id, key, true), &[])?;
        }
        TrashTransition::Restore { row } => {
            row.header.set_trashed(false);
            txn.del(dbs.adj, &type_membership_key(type_id, key, true))?;
            txn.put(dbs.adj, &type_membership_key(type_id, key, false), &[])?;
        }
        TrashTransition::Destroy { was_trashed } => {
            txn.del(dbs.adj, &type_membership_key(type_id, key, was_trashed))?;
        }
    }
    Ok(())
}

fn ref_in_key(target: EntityKey, referrer: EntityKey, fid: FieldId) -> [u8; 19] {
    let mut k = [0u8; 19];
    k[0] = TAG_REF_IN;
    k[1..9].copy_from_slice(&target.to_be_bytes());
    k[9..17].copy_from_slice(&referrer.to_be_bytes());
    k[17..19].copy_from_slice(&fid.0.to_be_bytes());
    k
}

fn adj_key(tag: u8, node: EntityKey, kind: RelKindId, rel_key: RelKey) -> [u8; 19] {
    let mut k = [0u8; 19];
    k[0] = tag;
    k[1..9].copy_from_slice(&node.to_be_bytes());
    k[9..11].copy_from_slice(&kind.0.to_be_bytes());
    k[11..19].copy_from_slice(&rel_key.to_be_bytes());
    k
}

fn adj_by_kind_key(kind: RelKindId, rel_key: RelKey) -> [u8; 11] {
    let mut k = [0u8; 11];
    k[0] = TAG_ADJ_BY_KIND;
    k[1..3].copy_from_slice(&kind.0.to_be_bytes());
    k[3..11].copy_from_slice(&rel_key.to_be_bytes());
    k
}

fn collect_entity_refs(val: &CanonicalValue, fid: FieldId, out: &mut FxHashSet<(EntityKey, FieldId)>) {
    match val {
        CanonicalValue::EntityRef(k) => {
            out.insert((EntityKey(*k), fid));
        }
        CanonicalValue::Array(items) => {
            for item in items {
                collect_entity_refs(item, fid, out);
            }
        }
        _ => {}
    }
}

fn rewrite_ref_to_dangling(val: &mut CanonicalValue, target: u64, ext_id: &str) -> bool {
    match val {
        CanonicalValue::EntityRef(k) if *k == target => {
            *val = CanonicalValue::DanglingRef(ext_id.to_owned());
            true
        }
        CanonicalValue::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= rewrite_ref_to_dangling(item, target, ext_id);
            }
            changed
        }
        _ => false,
    }
}

fn remove_ref_from_value(val: &mut CanonicalValue, target: u64) -> bool {
    match val {
        CanonicalValue::Array(items) => {
            let before = items.len();
            items.retain(|item| !matches!(item, CanonicalValue::EntityRef(k) if *k == target));
            let mut changed = items.len() != before;
            for item in items.iter_mut() {
                changed |= remove_ref_from_value(item, target);
            }
            changed
        }
        _ => false,
    }
}

fn decode_u64_le(bytes: &[u8], label: &str) -> Result<u64> {
    let arr: [u8; 8] = bytes
        .as_ref()
        .try_into()
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, format!("corrupt u64 LE for {label}")))?;
    Ok(u64::from_le_bytes(arr))
}

fn decode_u64_be(bytes: &[u8], label: &str) -> Result<u64> {
    let arr: [u8; 8] = bytes
        .as_ref()
        .try_into()
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, format!("corrupt u64 BE for {label}")))?;
    Ok(u64::from_be_bytes(arr))
}

fn validate_meta_format<R: KvRead>(txn: &R, meta_db: SubDbHandle) -> Result<()> {
    let magic = txn
        .get(meta_db, META_FORMAT_MAGIC_KEY)?
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "database meta is missing elmdb format_magic"))?;
    if magic.as_ref() != DB_FORMAT_MAGIC {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("unrecognized elmdb format_magic ({} bytes)", magic.len()),
        ));
    }
    let ver_bytes = txn
        .get(meta_db, META_FORMAT_VERSION_KEY)?
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "database meta is missing elmdb format_version"))?;
    let ver_arr: [u8; 4] = ver_bytes
        .as_ref()
        .try_into()
        .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt elmdb format_version length"))?;
    let ver = u32::from_le_bytes(ver_arr);
    if ver != DB_FORMAT_VERSION {
        return Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("unsupported elmdb database format_version {ver} (expected {DB_FORMAT_VERSION})"),
        ));
    }
    Ok(())
}

const SYSTEM_SUBDB_SPECS: &[(&str, DbFlags)] = &[
    ("meta", DbFlags::DEFAULT),
    ("ext_id", DbFlags::DEFAULT),
    ("entities", DbFlags::INTEGER_KEY),
    ("blobs", DbFlags::DEFAULT),
    ("relations", DbFlags::INTEGER_KEY),
    ("embeddings", DbFlags::DEFAULT),
    ("sequences", DbFlags::DEFAULT),
    ("adj", DbFlags::DEFAULT),
];

/// Number of fixed system sub-DBs opened by `SystemDbs` (8).
pub const SYSTEM_DB_COUNT: usize = SYSTEM_SUBDB_SPECS.len();

fn open_subdb_ro_or_corrupt<R: KvRead>(ro: &R, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>> {
    match ro.open_subdb_ro(name, flags) {
        Ok(handle) => Ok(handle),
        Err(StorageError::InvalidState(msg)) => Err(ElmdbError::new(
            ErrorCode::Corrupted,
            format!("incompatible or non-elmdb system sub-DB '{name}': {msg}"),
        )),
        Err(err) => Err(err.into()),
    }
}

fn require_active_type(schema: &CompiledSchema, type_id: TypeId) -> Result<&crate::catalog::TypeDef> {
    let tdef = schema
        .type_by_id(type_id)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing TypeDef {type_id:?}")))?;
    if tdef.archived {
        return Err(ElmdbError::new(
            ErrorCode::TypeArchived,
            format!("type '{}' is archived and read-only", tdef.name),
        ));
    }
    Ok(tdef)
}

fn finish_open_under_write_lock<S: KvStore>(
    store: &S,
    writer_lock: &WriterLock<()>,
) -> Result<(SystemDbs, CompiledSchema, bool)> {
    let _guard = writer_lock.lock();
    let mut txn = store.begin_write()?;
    if txn.open_subdb_existing("meta", DbFlags::DEFAULT)?.is_some() {
        // Another opener committed between our RO check and `begin_write()`.
        // Drop the write txn untouched, then validate read-only.
        drop(txn);
        drop(_guard);
        return open_existing_db_ro(store)?.ok_or_else(|| {
            ElmdbError::new(ErrorCode::Corrupted, "concurrently initialized database is missing elmdb metadata")
        });
    }
    let dbs = SystemDbs::open_or_create(&mut txn)?;
    txn.put(dbs.meta, META_FORMAT_MAGIC_KEY, DB_FORMAT_MAGIC)?;
    txn.put(dbs.meta, META_FORMAT_VERSION_KEY, &DB_FORMAT_VERSION.to_le_bytes())?;
    let empty = CompiledSchema::empty();
    let encoded = serde_json::to_vec(&empty).map_err(|e| ElmdbError::new(ErrorCode::Internal, e.to_string()))?;
    txn.put(dbs.meta, META_SCHEMA_KEY, &encoded)?;
    txn.put(dbs.meta, META_SCHEMA_EPOCH_KEY, &empty.epoch.to_le_bytes())?;
    let init_commit_seq = txn.commit_seq_override().unwrap_or(0);
    txn.put(dbs.meta, META_COMMIT_SEQ_KEY, &init_commit_seq.to_le_bytes())?;
    txn.put(dbs.meta, META_MAINT_SEQ_KEY, &0u64.to_le_bytes())?;
    txn.commit()?;
    Ok((dbs, empty, false))
}

fn open_existing_db_ro<S: KvStore>(store: &S) -> Result<Option<(SystemDbs, CompiledSchema, bool)>> {
    store.with_read(|ro| {
        let meta_db_opt = open_subdb_ro_or_corrupt(ro, "meta", DbFlags::DEFAULT)?;
        if let Some(meta_db) = meta_db_opt {
            validate_meta_format(ro, meta_db)?;
            let dbs = try_open_system_dbs_ro(ro)?.ok_or_else(|| {
                ElmdbError::new(ErrorCode::Corrupted, "database is missing required elmdb system tables")
            })?;
            let schema = load_schema(ro, &dbs)?;
            let has_staging = !read_staging_trees(ro, &dbs)?.is_empty();
            Ok(Some((dbs, schema, has_staging)))
        } else if store.is_foreign_non_empty(ro) {
            Err(ElmdbError::new(
                ErrorCode::Corrupted,
                "directory contains a non-empty foreign database, not an elmdb database",
            ))
        } else {
            Ok(None)
        }
    })
}

fn try_open_system_dbs_ro<R: KvRead>(ro: &R) -> Result<Option<SystemDbs>> {
    let (
        Some(meta),
        Some(ext_id),
        Some(entities),
        Some(blobs),
        Some(relations),
        Some(embeddings),
        Some(sequences),
        Some(adj),
    ) = (
        open_subdb_ro_or_corrupt(ro, "meta", DbFlags::DEFAULT)?,
        open_subdb_ro_or_corrupt(ro, "ext_id", DbFlags::DEFAULT)?,
        open_subdb_ro_or_corrupt(ro, "entities", DbFlags::INTEGER_KEY)?,
        open_subdb_ro_or_corrupt(ro, "blobs", DbFlags::DEFAULT)?,
        open_subdb_ro_or_corrupt(ro, "relations", DbFlags::INTEGER_KEY)?,
        open_subdb_ro_or_corrupt(ro, "embeddings", DbFlags::DEFAULT)?,
        open_subdb_ro_or_corrupt(ro, "sequences", DbFlags::DEFAULT)?,
        open_subdb_ro_or_corrupt(ro, "adj", DbFlags::DEFAULT)?,
    )
    else {
        return Ok(None);
    };
    Ok(Some(SystemDbs { meta, ext_id, entities, blobs, relations, embeddings, sequences, adj }))
}

fn load_schema<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<CompiledSchema> {
    let bytes = txn
        .get(dbs.meta, META_SCHEMA_KEY)?
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "missing meta schema"))?;
    let schema: CompiledSchema = serde_json::from_slice(&bytes)
        .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, format!("corrupt meta schema: {e}")))?;
    Ok(schema)
}

fn read_staging_trees<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<Vec<String>> {
    match txn.get(dbs.meta, META_STAGING_TREES_KEY)? {
        Some(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| ElmdbError::new(ErrorCode::Corrupted, format!("corrupt meta staging_trees: {e}"))),
        None => Ok(Vec::new()),
    }
}

fn write_staging_trees<W: KvMut>(txn: &mut W, dbs: &SystemDbs, trees: &[String]) -> Result<()> {
    if trees.is_empty() {
        let _ = txn.del(dbs.meta, META_STAGING_TREES_KEY)?;
    } else {
        let bytes = serde_json::to_vec(trees).map_err(|e| ElmdbError::new(ErrorCode::Internal, e.to_string()))?;
        txn.put(dbs.meta, META_STAGING_TREES_KEY, &bytes)?;
    }
    Ok(())
}

fn reclaim_staging_trees<W: KvMut>(txn: &mut W, dbs: &SystemDbs, live_schema: &CompiledSchema) -> Result<()> {
    let trees = read_staging_trees(txn, dbs)?;
    if trees.is_empty() {
        return Ok(());
    }
    for tree in &trees {
        if !live_schema.indexes.iter().any(|i| i.tree_name() == *tree) {
            let _ = txn.drop_subdb(tree)?;
        }
    }
    let _ = txn.del(dbs.meta, META_STAGING_TREES_KEY)?;
    Ok(())
}

pub fn read_single_field<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    ext_id: &str,
    field_name: &str,
) -> Result<Option<CanonicalValue>> {
    let Some(key_bytes) = txn.get(dbs.ext_id, ext_id.as_bytes())? else {
        return Ok(None);
    };
    let key = EntityKey(decode_u64_le(&key_bytes, "ext_id")?);
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let row_ref = PackedRowRef::parse(&raw)?;
    let tdef = schema
        .type_by_id(row_ref.header().type_id)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "row references unknown TypeId"))?;
    let mut ref_cache = FxHashMap::default();
    // Delegate to the single canonical 3-tier resolution rule (`resolve_single_field`), keeping the
    // O(log F) single-field fast path with a single `PackedRowRef` parse and zero `ext_id` alloc.
    if let Some(fdef) = tdef.field_by_name(field_name) {
        let Some(field_ref) = row_ref.get_field_ref(fdef.id, |fid| Ok(txn.get(dbs.blobs, &blob_key(key, fid))?))?
        else {
            return Ok(None);
        };
        return Ok(Some(resolve_refs_to_strings(txn, dbs, field_ref.into_owned(), &mut ref_cache)?));
    }
    let packed =
        decode_row(&raw, |fid| Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned)))?;
    match crate::row::resolve_single_field(tdef, &packed, field_name) {
        Some(val) => Ok(Some(resolve_refs_to_strings(txn, dbs, val, &mut ref_cache)?)),
        None => Ok(None),
    }
}

/// Looks up an entity's internal `EntityKey` by external ID within an active transaction.
pub fn lookup_ext_id_in_txn<R: KvRead>(txn: &R, dbs: &SystemDbs, ext_id: &str) -> Result<Option<EntityKey>> {
    let Some(key_bytes) = txn.get(dbs.ext_id, ext_id.as_bytes())? else {
        return Ok(None);
    };
    Ok(Some(EntityKey(decode_u64_le(&key_bytes, "ext_id")?)))
}

/// Lists outgoing relations for `ext_id` within an active read/write transaction.
pub fn read_relations_out_in_txn<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    ext_id: &str,
    rel_kind: Option<&str>,
) -> Result<Vec<StoredEdge>> {
    read_relations_for_ext_id(txn, schema, dbs, TAG_ADJ_OUT, ext_id, rel_kind, None)
}

/// Lists outgoing relations for `ext_id` filtered in-scan by optional far endpoint `far_filter`.
pub fn read_relations_out_filtered_in_txn<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    ext_id: &str,
    rel_kind: Option<&str>,
    far_filter: Option<EntityKey>,
) -> Result<Vec<StoredEdge>> {
    read_relations_for_ext_id(txn, schema, dbs, TAG_ADJ_OUT, ext_id, rel_kind, far_filter)
}

/// Lists incoming relations for `ext_id` within an active read/write transaction.
pub fn read_relations_in_in_txn<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    ext_id: &str,
    rel_kind: Option<&str>,
) -> Result<Vec<StoredEdge>> {
    read_relations_for_ext_id(txn, schema, dbs, TAG_ADJ_IN, ext_id, rel_kind, None)
}

/// Lists incoming relations for `ext_id` filtered in-scan by optional far endpoint `far_filter`.
pub fn read_relations_in_filtered_in_txn<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    ext_id: &str,
    rel_kind: Option<&str>,
    far_filter: Option<EntityKey>,
) -> Result<Vec<StoredEdge>> {
    read_relations_for_ext_id(txn, schema, dbs, TAG_ADJ_IN, ext_id, rel_kind, far_filter)
}

fn read_relations_for_ext_id<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    tag: u8,
    ext_id: &str,
    rel_kind: Option<&str>,
    far_filter: Option<EntityKey>,
) -> Result<Vec<StoredEdge>> {
    let Some(key_bytes) = txn.get(dbs.ext_id, ext_id.as_bytes())? else {
        return Ok(Vec::new());
    };
    let node = EntityKey(decode_u64_le(&key_bytes, "ext_id")?);
    let kind_filter = match rel_kind {
        Some(name) => Some(
            schema
                .relation_by_name_any(name)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownRelation, format!("unknown relation '{name}'")))?
                .id,
        ),
        None => None,
    };
    read_adj_edges(txn, schema, dbs, tag, node, kind_filter, far_filter)
}

pub fn read_commit_seq<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<u64> {
    match txn.get(dbs.meta, META_COMMIT_SEQ_KEY)? {
        Some(bytes) => Ok(u64::from_le_bytes(
            bytes.as_ref().try_into().map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt commit_seq"))?,
        )),
        None => Ok(0),
    }
}

/// Reads the monotonic maintenance sequence bumped exclusively by `Engine::run_maintenance_write`.
pub fn read_maint_seq<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<u64> {
    match txn.get(dbs.meta, META_MAINT_SEQ_KEY)? {
        Some(bytes) => Ok(u64::from_le_bytes(
            bytes.as_ref().try_into().map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt maint_seq"))?,
        )),
        None => Ok(0),
    }
}

fn bump_maint_seq<W: KvMut>(txn: &mut W, dbs: &SystemDbs) -> Result<u64> {
    let next = read_maint_seq(txn, dbs)?.saturating_add(1);
    txn.put(dbs.meta, META_MAINT_SEQ_KEY, &next.to_le_bytes())?;
    Ok(next)
}

pub fn read_schema_epoch<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<u64> {
    match txn.get(dbs.meta, META_SCHEMA_EPOCH_KEY)? {
        Some(bytes) => Ok(u64::from_le_bytes(
            bytes.as_ref().try_into().map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "corrupt schema_epoch"))?,
        )),
        None => Ok(0),
    }
}

fn persist_schema<W: KvMut>(txn: &mut W, dbs: &SystemDbs, schema: &CompiledSchema, commit_seq: u64) -> Result<()> {
    let bytes = serde_json::to_vec(schema).map_err(|e| ElmdbError::new(ErrorCode::Internal, e.to_string()))?;
    txn.put(dbs.meta, META_SCHEMA_KEY, &bytes)?;
    txn.put(dbs.meta, META_SCHEMA_EPOCH_KEY, &schema.epoch.to_le_bytes())?;
    txn.put(dbs.meta, META_COMMIT_SEQ_KEY, &commit_seq.to_le_bytes())?;
    Ok(())
}

/// Counts entities of `type_id` in O(log N) via `KvRead::count_in` on `TAG_TYPE_LIVE` (and
/// `TAG_TYPE_TRASHED` when `include_trashed` is `true`). Returns `Ok(None)` on backends without
/// counted B-trees (LMDB / SimKvStore).
pub fn count_type_keys<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    type_id: TypeId,
    include_trashed: bool,
) -> Result<Option<u64>> {
    fn count_for_tag<R: KvRead>(txn: &R, dbs: &SystemDbs, tag: u8, type_id: TypeId) -> Result<Option<u64>> {
        let tid_be = type_id.0.to_be_bytes();
        let lo = [tag, tid_be[0], tid_be[1]];
        let hi_buf;
        let hi: &[u8] = match type_id.0.checked_add(1) {
            Some(next_tid) => {
                let nbe = next_tid.to_be_bytes();
                hi_buf = [tag, nbe[0], nbe[1]];
                &hi_buf
            }
            None => {
                hi_buf = [tag + 1, 0, 0];
                &hi_buf[..1]
            }
        };
        Ok(txn.count_in(dbs.adj, std::ops::Bound::Included(&lo), std::ops::Bound::Excluded(hi))?)
    }

    let Some(live) = count_for_tag(txn, dbs, TAG_TYPE_LIVE, type_id)? else {
        return Ok(None);
    };
    if !include_trashed {
        return Ok(Some(live));
    }
    let Some(trashed) = count_for_tag(txn, dbs, TAG_TYPE_TRASHED, type_id)? else {
        return Ok(None);
    };
    Ok(Some(live.saturating_add(trashed)))
}

fn scan_type_keys_for_tag<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    tag: u8,
    type_id: TypeId,
    after_exclusive: Option<EntityKey>,
    max_inclusive: Option<EntityKey>,
    limit: usize,
) -> Result<Vec<EntityKey>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut prefix = [0u8; 3];
    prefix[0] = tag;
    prefix[1..3].copy_from_slice(&type_id.0.to_be_bytes());
    let mut start = [0u8; 11];
    start[0..3].copy_from_slice(&prefix);
    if let Some(after) = after_exclusive {
        let Some(next_k) = after.0.checked_add(1) else {
            return Ok(Vec::new());
        };
        start[3..11].copy_from_slice(&next_k.to_be_bytes());
    }
    let mut cur = txn.cursor(dbs.adj)?;
    let mut keys = Vec::new();
    let mut entry = cur.seek_ge(&start)?;
    while let Some((k, _)) = entry {
        if k.len() != 11 || k[0..3] != prefix {
            break;
        }
        let ek = EntityKey::from_be_bytes(k[3..11].try_into().expect("8"));
        if let Some(max_k) = max_inclusive
            && ek > max_k
        {
            break;
        }
        keys.push(ek);
        if keys.len() >= limit {
            break;
        }
        entry = cur.next()?;
    }
    Ok(keys)
}

/// Scans ONLY live (non-trashed) `EntityKey`s of `type_id` strictly greater than `after_exclusive`
/// and `<= max_inclusive` in ascending order without touching `dbs.entities`.
pub fn scan_live_type_keys_in_range<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    type_id: TypeId,
    after_exclusive: Option<EntityKey>,
    max_inclusive: Option<EntityKey>,
    limit: usize,
) -> Result<Vec<EntityKey>> {
    scan_type_keys_for_tag(txn, dbs, TAG_TYPE_LIVE, type_id, after_exclusive, max_inclusive, limit)
}

/// Scans up to `limit` live (non-trashed) `EntityKey`s of `type_id` starting at 0-based `offset`
/// in ascending (`reverse = false`) or descending (`reverse = true`) order using O(log N)
/// `KvRead::rank` + `KvRead::select` on `TAG_TYPE_LIVE`.
///
/// Returns `Ok(None)` on backends that do not support counted B-trees (LMDB / SimKvStore).
pub fn scan_live_type_keys_by_offset<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    type_id: TypeId,
    reverse: bool,
    offset: u64,
    limit: usize,
) -> Result<Option<Vec<EntityKey>>> {
    let tid_be = type_id.0.to_be_bytes();
    let prefix = [TAG_TYPE_LIVE, tid_be[0], tid_be[1]];
    let hi_buf;
    let hi: &[u8] = match type_id.0.checked_add(1) {
        Some(next_tid) => {
            let nbe = next_tid.to_be_bytes();
            hi_buf = [TAG_TYPE_LIVE, nbe[0], nbe[1]];
            &hi_buf
        }
        None => {
            hi_buf = [TAG_TYPE_LIVE + 1, 0, 0];
            &hi_buf[..1]
        }
    };
    let (Some(base_rank), Some(end_rank)) = (txn.rank(dbs.adj, &prefix)?, txn.rank(dbs.adj, hi)?) else {
        return Ok(None);
    };
    if limit == 0 {
        return Ok(Some(Vec::new()));
    }
    let total = end_rank.saturating_sub(base_rank);
    if offset >= total {
        return Ok(Some(Vec::new()));
    }
    let target_rank = if !reverse { base_rank + offset } else { end_rank - 1 - offset };
    let Some(sel_opt) = txn.select(dbs.adj, target_rank)? else {
        return Ok(None);
    };
    let Some((sel_k, _)) = sel_opt else {
        return Ok(Some(Vec::new()));
    };
    if sel_k.len() != 11 || sel_k[0..3] != prefix {
        return Ok(Some(Vec::new()));
    }
    let mut cur = txn.cursor(dbs.adj)?;
    let mut step = cur.seek_ge(&sel_k)?;
    let mut keys = Vec::with_capacity(limit.min(4096));
    while let Some((k, _)) = step {
        if k.len() != 11 || k[0..3] != prefix {
            break;
        }
        keys.push(EntityKey::from_be_bytes(k[3..11].try_into().expect("8")));
        if keys.len() >= limit {
            break;
        }
        step = if reverse { cur.prev()? } else { cur.next()? };
    }
    Ok(Some(keys))
}

/// Scans all (live + trashed) `EntityKey`s of `type_id` in ascending order.
pub fn scan_type_keys<R: KvRead>(txn: &R, dbs: &SystemDbs, type_id: TypeId) -> Result<Vec<EntityKey>> {
    scan_type_keys_in_range(txn, dbs, type_id, None, None, usize::MAX)
}

/// Scans all (live + trashed) `EntityKey`s of `type_id` strictly greater than `after_exclusive`
/// and `<= max_inclusive`, returning at most `limit` keys in ascending order via two-way merge of
/// `TAG_TYPE_LIVE` and `TAG_TYPE_TRASHED`.
pub fn scan_type_keys_in_range<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    type_id: TypeId,
    after_exclusive: Option<EntityKey>,
    max_inclusive: Option<EntityKey>,
    limit: usize,
) -> Result<Vec<EntityKey>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let live = scan_type_keys_for_tag(txn, dbs, TAG_TYPE_LIVE, type_id, after_exclusive, max_inclusive, limit)?;
    let trashed = scan_type_keys_for_tag(txn, dbs, TAG_TYPE_TRASHED, type_id, after_exclusive, max_inclusive, limit)?;
    if trashed.is_empty() {
        return Ok(live);
    }
    if live.is_empty() {
        return Ok(trashed);
    }
    let out_cap = live.len().saturating_add(trashed.len()).min(limit);
    let mut merged = Vec::with_capacity(out_cap);
    let (mut i, mut j) = (0usize, 0usize);
    while merged.len() < limit {
        match (live.get(i), trashed.get(j)) {
            (Some(&a), Some(&b)) => {
                if a < b {
                    merged.push(a);
                    i += 1;
                } else if b < a {
                    merged.push(b);
                    j += 1;
                } else {
                    merged.push(a);
                    i += 1;
                    j += 1;
                }
            }
            (Some(&a), None) => {
                merged.push(a);
                i += 1;
            }
            (None, Some(&b)) => {
                merged.push(b);
                j += 1;
            }
            (None, None) => break,
        }
    }
    Ok(merged)
}

fn max_type_key_for_tag<R: KvRead>(txn: &R, dbs: &SystemDbs, tag: u8, type_id: TypeId) -> Result<Option<EntityKey>> {
    let mut prefix = [0u8; 3];
    prefix[0] = tag;
    prefix[1..3].copy_from_slice(&type_id.0.to_be_bytes());
    let mut upper = [0u8; 11];
    upper[0..3].copy_from_slice(&prefix);
    upper[3..11].copy_from_slice(&u64::MAX.to_be_bytes());
    let mut cur = txn.cursor(dbs.adj)?;
    let entry = match cur.seek_ge(&upper)? {
        Some((k, _)) if k.len() == 11 && k[0..3] == prefix => Some((k, ())),
        Some(_) => cur.prev()?.map(|(k, _)| (k, ())),
        None => cur.last()?.map(|(k, _)| (k, ())),
    };
    if let Some((k, ())) = entry
        && k.len() == 11
        && k[0..3] == prefix
    {
        return Ok(Some(EntityKey::from_be_bytes(k[3..11].try_into().expect("8"))));
    }
    Ok(None)
}

/// Returns the highest `EntityKey` currently present for `type_id` across live and trashed ranges, in O(log N).
pub fn max_type_key<R: KvRead>(txn: &R, dbs: &SystemDbs, type_id: TypeId) -> Result<Option<EntityKey>> {
    let max_live = max_type_key_for_tag(txn, dbs, TAG_TYPE_LIVE, type_id)?;
    let max_trashed = max_type_key_for_tag(txn, dbs, TAG_TYPE_TRASHED, type_id)?;
    Ok(match (max_live, max_trashed) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    })
}

/// Reads only the un-decompressed `RowHeader` (`type_id`, `ext_id`, `trashed` flags) directly
/// from `dbs.entities` without decompressing the row payload or decoding any fields.
pub fn read_row_header<R: KvRead>(txn: &R, dbs: &SystemDbs, key: EntityKey) -> Result<Option<RowHeader>> {
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let (hdr, _) = decode_row_header(&raw)?;
    Ok(Some(hdr))
}

/// Decodes a single declared `FieldId` from primary storage via O(log F) `FieldDir` binary search,
/// skipping sibling fields, `ExtraFields`, and unrelated spilled blobs.
/// Returns `Ok(None)` if the entity does not exist, `Ok(Some(None))` if the field is absent.
pub fn read_packed_field<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    key: EntityKey,
    field: FieldId,
) -> Result<Option<Option<CanonicalValue>>> {
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let val = decode_single_field(&raw, field, |fid| {
        Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
    })?;
    Ok(Some(val))
}

/// Decodes a `PackedRow` (resolving any spilled blobs) directly from primary storage.
pub fn read_packed_row<R: KvRead>(txn: &R, dbs: &SystemDbs, key: EntityKey) -> Result<Option<PackedRow>> {
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let packed =
        decode_row(&raw, |fid| Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned)))?;
    Ok(Some(packed))
}

/// Reads and decodes only the declared fields matching `include`, skipping unprojected fields,
/// blobs, and `ExtraFields`.
pub fn read_packed_row_projected<R: KvRead, P: Fn(FieldId) -> bool>(
    txn: &R,
    dbs: &SystemDbs,
    key: EntityKey,
    include: P,
) -> Result<Option<PackedRow>> {
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let packed = crate::row::decode_row_projected(&raw, include, |fid| {
        Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned))
    })?;
    Ok(Some(packed))
}

fn visit_adj_raw_with_cursor<'a, C: KvCursor<'a>, F>(
    cur: &mut C,
    tag: u8,
    node: EntityKey,
    kinds: &[RelKindId],
    mut f: F,
) -> Result<()>
where
    F: FnMut(EntityKey, f64, RelKindId) -> Result<()>,
{
    if kinds.is_empty() {
        let mut prefix = [0u8; 9];
        prefix[0] = tag;
        prefix[1..9].copy_from_slice(&node.to_be_bytes());
        let mut entry = cur.seek_ge(&prefix)?;
        while let Some((k, v)) = entry {
            if k.len() != 19 || k[0] != tag || EntityKey::from_be_bytes(k[1..9].try_into().expect("8")) != node {
                break;
            }
            if v.len() != 16 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt adj entry value length"));
            }
            let kind = RelKindId(u16::from_be_bytes(k[9..11].try_into().expect("2")));
            let peer = EntityKey::from_be_bytes(v[0..8].try_into().expect("8"));
            let weight = f64::from_bits(u64::from_le_bytes(v[8..16].try_into().expect("8")));
            f(peer, weight, kind)?;
            entry = cur.next()?;
        }
    } else {
        for (i, &kind) in kinds.iter().enumerate() {
            if kinds[..i].contains(&kind) {
                continue;
            }
            let mut prefix = [0u8; 11];
            prefix[0] = tag;
            prefix[1..9].copy_from_slice(&node.to_be_bytes());
            prefix[9..11].copy_from_slice(&kind.0.to_be_bytes());
            let mut entry = cur.seek_ge(&prefix)?;
            while let Some((k, v)) = entry {
                if k.len() != 19
                    || k[0] != tag
                    || EntityKey::from_be_bytes(k[1..9].try_into().expect("8")) != node
                    || u16::from_be_bytes(k[9..11].try_into().expect("2")) != kind.0
                {
                    break;
                }
                if v.len() != 16 {
                    return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt adj entry value length"));
                }
                let peer = EntityKey::from_be_bytes(v[0..8].try_into().expect("8"));
                let weight = f64::from_bits(u64::from_le_bytes(v[8..16].try_into().expect("8")));
                f(peer, weight, kind)?;
                entry = cur.next()?;
            }
        }
    }
    Ok(())
}

/// Visits outgoing edges `(target_entity, weight, kind)` from `src` using a caller-owned cursor on `dbs.adj`.
pub fn visit_adj_out_with_cursor<'a, C: KvCursor<'a>, F>(
    cur: &mut C,
    src: EntityKey,
    kinds: &[RelKindId],
    f: F,
) -> Result<()>
where
    F: FnMut(EntityKey, f64, RelKindId) -> Result<()>,
{
    visit_adj_raw_with_cursor(cur, TAG_ADJ_OUT, src, kinds, f)
}

/// Visits incoming edges `(source_entity, weight, kind)` into `dst` using a caller-owned cursor on `dbs.adj`.
pub fn visit_adj_in_with_cursor<'a, C: KvCursor<'a>, F>(
    cur: &mut C,
    dst: EntityKey,
    kinds: &[RelKindId],
    f: F,
) -> Result<()>
where
    F: FnMut(EntityKey, f64, RelKindId) -> Result<()>,
{
    visit_adj_raw_with_cursor(cur, TAG_ADJ_IN, dst, kinds, f)
}

/// Visits outgoing edges `(target_entity, weight, kind)` from `src` filtered to `kinds` (empty = all kinds)
/// directly from `adj_out` values with zero `relations` lookups and zero allocations.
fn visit_adj_out_raw<R: KvRead, F>(txn: &R, dbs: &SystemDbs, src: EntityKey, kinds: &[RelKindId], f: F) -> Result<()>
where
    F: FnMut(EntityKey, f64, RelKindId) -> Result<()>,
{
    let mut cur = txn.cursor(dbs.adj)?;
    visit_adj_out_with_cursor(&mut cur, src, kinds, f)
}

/// Visits incoming edges `(source_entity, weight, kind)` into `dst` filtered to `kinds` (empty = all kinds)
/// directly from `adj_in` values with zero `relations` lookups and zero allocations.
fn visit_adj_in_raw<R: KvRead, F>(txn: &R, dbs: &SystemDbs, dst: EntityKey, kinds: &[RelKindId], f: F) -> Result<()>
where
    F: FnMut(EntityKey, f64, RelKindId) -> Result<()>,
{
    let mut cur = txn.cursor(dbs.adj)?;
    visit_adj_in_with_cursor(&mut cur, dst, kinds, f)
}

/// Scans outgoing edges `(target_entity, weight, kind)` from `src` filtered to `kinds` (empty = all kinds)
/// directly over `adj_out` with zero `relations` lookups and zero string allocations!
pub fn scan_adj_out_raw<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    src: EntityKey,
    kinds: &[RelKindId],
) -> Result<Vec<(EntityKey, f64, RelKindId)>> {
    let mut out = Vec::new();
    visit_adj_out_raw(txn, dbs, src, kinds, |peer, weight, kind| {
        out.push((peer, weight, kind));
        Ok(())
    })?;
    Ok(out)
}

/// Scans incoming edges `(source_entity, weight, kind)` into `dst` filtered to `kinds` (empty = all kinds)
/// directly over `adj_in` with zero `relations` lookups and zero string allocations!
pub fn scan_adj_in_raw<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    dst: EntityKey,
    kinds: &[RelKindId],
) -> Result<Vec<(EntityKey, f64, RelKindId)>> {
    let mut out = Vec::new();
    visit_adj_in_raw(txn, dbs, dst, kinds, |peer, weight, kind| {
        out.push((peer, weight, kind));
        Ok(())
    })?;
    Ok(out)
}

/// Scans all `PackedEdge`s of a given `RelKindId` from `adj_by_kind` + `relations`.
pub fn scan_edges_by_kind<R: KvRead>(txn: &R, dbs: &SystemDbs, kind: RelKindId) -> Result<Vec<PackedEdge>> {
    let mut prefix = [0u8; 3];
    prefix[0] = TAG_ADJ_BY_KIND;
    prefix[1..3].copy_from_slice(&kind.0.to_be_bytes());
    let mut cur = txn.cursor(dbs.adj)?;
    let mut out = Vec::new();
    let mut entry = cur.seek_ge(&prefix)?;
    while let Some((k, _)) = entry {
        if k.len() != 11 || k[0..3] != prefix {
            break;
        }
        let rk = RelKey::from_be_bytes(k[3..11].try_into().expect("8"));
        if let Some(raw) = txn.get(dbs.relations, &rk.to_ne_bytes())? {
            out.push(PackedEdge::decode(rk, &raw)?);
        }
        entry = cur.next()?;
    }
    Ok(out)
}

fn kind_forbids_dangling_ref(kind: &FieldKind) -> bool {
    match kind {
        FieldKind::Ref { on_delete, .. } => matches!(on_delete, OnDeletePolicy::Restrict | OnDeletePolicy::SetNull),
        FieldKind::List(inner) => kind_forbids_dangling_ref(inner),
        _ => false,
    }
}

fn value_has_dangling_ref(val: &CanonicalValue) -> bool {
    match val {
        CanonicalValue::DanglingRef(_) => true,
        CanonicalValue::Array(items) => items.iter().any(value_has_dangling_ref),
        CanonicalValue::Object(entries) => entries.iter().any(|(_, v)| value_has_dangling_ref(v)),
        _ => false,
    }
}

fn cardinality_tightened(prev: Cardinality, next: Cardinality) -> bool {
    match (prev, next) {
        (a, b) if a == b => false,
        (_, Cardinality::ManyToMany) => false,
        _ => true,
    }
}

/// Validates tightened field and relation constraints against all existing primary rows and edges
/// before `Engine::set_schema` mutates or persists the new schema.
fn validate_schema_tightening<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    prev: &CompiledSchema,
    next: &CompiledSchema,
) -> Result<()> {
    // 1. Validate tightened entity field constraints (required, non-null, Ref on_delete).
    for nt in next.types.iter().filter(|t| !t.archived) {
        let Some(pt) = prev.types.iter().find(|t| t.id == nt.id) else {
            continue;
        };
        let mut checks: Vec<(&FieldDef, bool, bool, bool)> = Vec::new();
        for nf in nt.fields().iter().filter(|f| !f.archived) {
            let pf = pt.fields().iter().find(|f| f.id == nf.id);
            let need_present = !nf.optional && (pt.archived || pf.is_none_or(|p| p.archived || p.optional));
            let need_non_null = !nf.nullable && (pt.archived || pf.is_none_or(|p| p.archived || p.nullable));
            let forbid_dangling = kind_forbids_dangling_ref(&nf.kind)
                && (pt.archived || pf.is_none_or(|p| p.archived || !kind_forbids_dangling_ref(&p.kind)));
            if need_present || need_non_null || forbid_dangling {
                checks.push((nf, need_present, need_non_null, forbid_dangling));
            }
        }
        if checks.is_empty() {
            continue;
        }
        let keys = scan_type_keys(txn, dbs, nt.id)?;
        for key in keys {
            let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
                continue;
            };
            let row =
                decode_row(&raw, |fid| Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned)))?;
            for &(nf, need_present, need_non_null, forbid_dangling) in &checks {
                match row.fields.get(&nf.id) {
                    None => {
                        if need_present {
                            return Err(ElmdbError::new(
                                ErrorCode::ValidationFailed,
                                format!(
                                    "cannot tighten '{}.{}' to required: entity '{}' is missing the field",
                                    nt.name, nf.name, row.header.ext_id
                                ),
                            ));
                        }
                    }
                    Some(CanonicalValue::Null) => {
                        if need_non_null {
                            return Err(ElmdbError::new(
                                ErrorCode::ValidationFailed,
                                format!(
                                    "cannot tighten '{}.{}' to non-nullable: entity '{}' has null",
                                    nt.name, nf.name, row.header.ext_id
                                ),
                            ));
                        }
                    }
                    Some(val) => {
                        if forbid_dangling && value_has_dangling_ref(val) {
                            return Err(ElmdbError::new(
                                ErrorCode::ValidationFailed,
                                format!(
                                    "cannot tighten '{}.{}' onDelete: entity '{}' contains a dangling reference",
                                    nt.name, nf.name, row.header.ext_id
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }

    // 2. Validate tightened relation constraints (cardinality, acyclic, endpoints, weighted).
    for nr in next.relations.iter().filter(|r| !r.archived) {
        let Some(pr) = prev.relations.iter().find(|r| r.id == nr.id) else {
            continue;
        };
        let check_card = cardinality_tightened(pr.cardinality, nr.cardinality);
        let check_acyclic = nr.acyclic && !pr.acyclic;
        let check_weighted = !nr.weighted && pr.weighted;
        let check_endpoints = !nr.endpoints.is_empty()
            && (pr.endpoints.is_empty() || pr.endpoints.iter().any(|ep| !nr.endpoints.contains(ep)));
        if !check_card && !check_acyclic && !check_weighted && !check_endpoints {
            continue;
        }
        let edges = scan_edges_by_kind(txn, dbs, nr.id)?;
        if edges.is_empty() {
            continue;
        }
        if check_weighted {
            for e in &edges {
                if !e.weight.is_finite() || e.weight != 1.0 {
                    return Err(ElmdbError::new(
                        ErrorCode::ValidationFailed,
                        format!(
                            "cannot disable weights on relation '{}': existing edge has weight {}",
                            nr.name, e.weight
                        ),
                    ));
                }
            }
        }
        if check_endpoints {
            let mut type_cache: FxHashMap<EntityKey, TypeId> = FxHashMap::default();
            for e in &edges {
                let mut resolve_type = |k: EntityKey| -> Result<TypeId> {
                    if let Some(&tid) = type_cache.get(&k) {
                        return Ok(tid);
                    }
                    let raw = txn
                        .get(dbs.entities, &k.to_ne_bytes())?
                        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "edge references missing entity"))?;
                    let (hdr, _) = decode_row_header(&raw)?;
                    type_cache.insert(k, hdr.type_id);
                    Ok(hdr.type_id)
                };
                let src_ty = resolve_type(e.src)?;
                let dst_ty = resolve_type(e.dst)?;
                if !nr.endpoints.contains(&(src_ty, dst_ty)) {
                    return Err(ElmdbError::new(
                        ErrorCode::EndpointMismatch,
                        format!("cannot narrow endpoints of relation '{}': existing edge violates endpoints", nr.name),
                    ));
                }
            }
        }
        if check_card {
            let check_out = matches!(nr.cardinality, Cardinality::ManyToOne | Cardinality::OneToOne);
            let check_in = matches!(nr.cardinality, Cardinality::OneToMany | Cardinality::OneToOne);
            let mut seen_out: FxHashSet<EntityKey> = FxHashSet::default();
            let mut seen_in: FxHashSet<EntityKey> = FxHashSet::default();
            for e in &edges {
                if check_out && !seen_out.insert(e.src) {
                    return Err(ElmdbError::new(
                        ErrorCode::CardinalityViolation,
                        format!(
                            "cannot tighten relation '{}' cardinality: source has multiple outgoing edges",
                            nr.name
                        ),
                    ));
                }
                if check_in && !seen_in.insert(e.dst) {
                    return Err(ElmdbError::new(
                        ErrorCode::CardinalityViolation,
                        format!(
                            "cannot tighten relation '{}' cardinality: target has multiple incoming edges",
                            nr.name
                        ),
                    ));
                }
            }
        }
        if check_acyclic {
            let mut adj: FxHashMap<EntityKey, Vec<EntityKey>> = FxHashMap::default();
            let mut in_deg: FxHashMap<EntityKey, usize> = FxHashMap::default();
            for e in &edges {
                if e.src == e.dst {
                    return Err(ElmdbError::new(
                        ErrorCode::CycleDetected,
                        format!("cannot mark relation '{}' acyclic: existing self-loop found", nr.name),
                    ));
                }
                adj.entry(e.src).or_default().push(e.dst);
                in_deg.entry(e.src).or_insert(0);
                *in_deg.entry(e.dst).or_insert(0) += 1;
            }
            let mut queue: std::collections::VecDeque<EntityKey> =
                in_deg.iter().filter_map(|(&k, &deg)| (deg == 0).then_some(k)).collect();
            let mut visited = 0usize;
            while let Some(node) = queue.pop_front() {
                visited += 1;
                if let Some(nbrs) = adj.get(&node) {
                    for &nxt in nbrs {
                        if let Some(deg) = in_deg.get_mut(&nxt) {
                            *deg -= 1;
                            if *deg == 0 {
                                queue.push_back(nxt);
                            }
                        }
                    }
                }
            }
            if visited != in_deg.len() {
                return Err(ElmdbError::new(
                    ErrorCode::CycleDetected,
                    format!("cannot mark relation '{}' acyclic: existing cycle found", nr.name),
                ));
            }
        }
    }
    Ok(())
}

/// Merges packed declared fields and dynamic `extra` fields with canonical 3-tier precedence:
/// **Active Declared > Extra > Archived Declared**.
///
/// - Active declared fields exclusively own their names so stale `extra` entries from prior
///   schema states can never clobber or resurrect them.
/// - Live `extra` entries written after a declared field was archived override the stale archived
///   value, matching `read_single_field` / `get_field`.
fn merge_row_fields<F>(
    tdef: &crate::TypeDef,
    packed_fields: BTreeMap<FieldId, CanonicalValue>,
    packed_extra: BTreeMap<String, CanonicalValue>,
    mut transform_declared: F,
) -> Result<BTreeMap<String, CanonicalValue>>
where
    F: FnMut(CanonicalValue) -> Result<CanonicalValue>,
{
    let mut out = BTreeMap::new();
    crate::row::visit_resolved_row_fields_owned(tdef, packed_fields, packed_extra, |k, v| {
        out.insert(k, transform_declared(v)?);
        Ok::<(), ElmdbError>(())
    })?;
    Ok(out)
}

pub fn read_raw_stored_row<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    key: EntityKey,
) -> Result<Option<StoredRow>> {
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let packed =
        decode_row(&raw, |fid| Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned)))?;
    let tdef = schema
        .type_by_id(packed.header.type_id)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "row references unknown TypeId"))?;

    let fields = crate::row::resolve_row_fields(tdef, &packed);

    let trashed = packed.header.is_trashed();
    Ok(Some(StoredRow {
        key,
        id: packed.header.ext_id,
        type_name: tdef.name.clone(),
        type_id: tdef.id,
        trashed,
        created_at_ms: packed.header.created_at_ms,
        updated_at_ms: packed.header.updated_at_ms,
        trashed_at_ms: packed.header.trashed_at_ms,
        fields,
    }))
}

/// Reads an entity row for lossless `dump()`, strictly separating declared fields (`packed.fields`,
/// both active and archived) from schemaless `additionalFields` (`packed.extra`, excluding any
/// stale entry shadowed by an active declared field).
pub fn read_raw_dump_row<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    key: EntityKey,
) -> Result<Option<(StoredRow, BTreeMap<String, CanonicalValue>)>> {
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let packed =
        decode_row(&raw, |fid| Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned)))?;
    let tdef = schema
        .type_by_id(packed.header.type_id)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "row references unknown TypeId"))?;

    let fields = merge_row_fields(tdef, packed.fields, BTreeMap::new(), Ok)?;
    let extra: BTreeMap<String, CanonicalValue> =
        packed.extra.into_iter().filter(|(k, _)| tdef.field_by_name(k).is_none()).collect();

    let trashed = packed.header.is_trashed();
    let row = StoredRow {
        key,
        id: packed.header.ext_id,
        type_name: tdef.name.clone(),
        type_id: tdef.id,
        trashed,
        created_at_ms: packed.header.created_at_ms,
        updated_at_ms: packed.header.updated_at_ms,
        trashed_at_ms: packed.header.trashed_at_ms,
        fields,
    };
    Ok(Some((row, extra)))
}

pub fn read_stored_row<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    key: EntityKey,
) -> Result<Option<StoredRow>> {
    let Some(raw) = txn.get(dbs.entities, &key.to_ne_bytes())? else {
        return Ok(None);
    };
    let packed =
        decode_row(&raw, |fid| Ok(txn.get(dbs.blobs, &blob_key(key, fid))?.map(std::borrow::Cow::into_owned)))?;
    let tdef = schema
        .type_by_id(packed.header.type_id)
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, "row references unknown TypeId"))?;

    let mut ref_cache: FxHashMap<u64, String> = FxHashMap::default();
    let fields = merge_row_fields(tdef, packed.fields, packed.extra, |val| {
        resolve_refs_to_strings(txn, dbs, val, &mut ref_cache)
    })?;

    let trashed = packed.header.is_trashed();
    Ok(Some(StoredRow {
        key,
        id: packed.header.ext_id,
        type_name: tdef.name.clone(),
        type_id: tdef.id,
        trashed,
        created_at_ms: packed.header.created_at_ms,
        updated_at_ms: packed.header.updated_at_ms,
        trashed_at_ms: packed.header.trashed_at_ms,
        fields,
    }))
}

fn resolve_refs_to_strings<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    val: CanonicalValue,
    cache: &mut FxHashMap<u64, String>,
) -> Result<CanonicalValue> {
    match val {
        CanonicalValue::EntityRef(k) => {
            if let Some(ext) = cache.get(&k) {
                return Ok(CanonicalValue::String(ext.clone()));
            }
            let raw = txn
                .get(dbs.entities, &k.to_ne_bytes())?
                .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("unresolvable EntityRef({k})")))?;
            let ext = decode_row_header(&raw)?.0.ext_id;
            cache.insert(k, ext.clone());
            Ok(CanonicalValue::String(ext))
        }
        CanonicalValue::DanglingRef(ext) => Ok(CanonicalValue::String(ext)),
        CanonicalValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(resolve_refs_to_strings(txn, dbs, item, cache)?);
            }
            Ok(CanonicalValue::Array(out))
        }
        other => Ok(other),
    }
}

fn read_adj_edges<R: KvRead>(
    txn: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    tag: u8,
    node: EntityKey,
    kind_filter: Option<RelKindId>,
    far_filter: Option<EntityKey>,
) -> Result<Vec<StoredEdge>> {
    let mut prefix = Vec::with_capacity(11);
    prefix.push(tag);
    prefix.extend_from_slice(&node.to_be_bytes());
    if let Some(k) = kind_filter {
        prefix.extend_from_slice(&k.0.to_be_bytes());
    }
    let far_bytes = far_filter.map(|fk| fk.to_be_bytes());
    let mut cur = txn.cursor(dbs.adj)?;
    let mut out = Vec::new();
    let mut entry = cur.seek_ge(&prefix)?;
    while let Some((k, v)) = entry {
        if !k.starts_with(&prefix) || k.len() != 19 {
            break;
        }
        // Push `far_filter` directly onto the inline 8-byte far endpoint key in `dbs.adj`
        // (`dst` for TAG_ADJ_OUT, `src` for TAG_ADJ_IN) before touching `dbs.relations` or decoding.
        if let Some(ref fb) = far_bytes
            && (v.len() < 8 || &v[0..8] != fb.as_slice())
        {
            entry = cur.next()?;
            continue;
        }
        let rel_key = RelKey::from_be_bytes(k[11..19].try_into().expect("8"));
        if let Some(raw) = txn.get(dbs.relations, &rel_key.to_ne_bytes())? {
            let edge = PackedEdge::decode(rel_key, &raw)?;
            let kind_name =
                schema.relation_by_id(edge.kind).map_or_else(|| format!("rel#{}", edge.kind.0), |r| r.name.clone());
            out.push(StoredEdge {
                key: edge.key,
                kind_name,
                kind_id: edge.kind,
                src: edge.src,
                dst: edge.dst,
                weight: edge.weight,
                created_at_ms: edge.created_at_ms,
                info: edge.info,
            });
        }
        entry = cur.next()?;
    }
    Ok(out)
}

/// Streaming O(1)-working-memory integrity verifier across primary and system tables:
/// verifies bidirectional consistency of `ext_id <-> entities`, `entities <-> blobs`,
/// `entities <-> adj(TAG_TYPE_LIST, TAG_REF_IN)`, and `relations <-> adj(TAG_ADJ_OUT, TAG_ADJ_IN, TAG_ADJ_BY_KIND)`.
pub fn check_primary_integrity<R: KvRead>(
    ro: &R,
    schema: &CompiledSchema,
    dbs: &SystemDbs,
    max_mismatches: usize,
) -> Result<Vec<String>> {
    let mut mismatches = Vec::new();
    let push = |mismatches: &mut Vec<String>, msg: String| {
        if mismatches.len() < max_mismatches {
            mismatches.push(msg);
        }
    };

    // 1. `ext_id` -> `entities`
    {
        let mut cur = ro.cursor(dbs.ext_id)?;
        let mut step = cur.first()?;
        while let Some((k, v)) = step {
            if mismatches.len() >= max_mismatches {
                return Ok(mismatches);
            }
            let ext_id = match std::str::from_utf8(&k) {
                Ok(s) => s,
                Err(_) => {
                    push(&mut mismatches, "primary(ext_id): non-UTF8 key".into());
                    step = cur.next()?;
                    continue;
                }
            };
            if v.len() != 8 {
                push(&mut mismatches, format!("primary(ext_id): key '{ext_id}' has invalid value len {}", v.len()));
                step = cur.next()?;
                continue;
            }
            let ek = EntityKey(u64::from_le_bytes(v.as_ref().try_into().expect("8")));
            match ro.get(dbs.entities, &ek.to_ne_bytes())? {
                None => push(&mut mismatches, format!("primary(ext_id): '{ext_id}' points to missing entity {ek:?}")),
                Some(raw) => match decode_row_header(&raw) {
                    Err(e) => push(
                        &mut mismatches,
                        format!("primary(ext_id): '{ext_id}' points to corrupt entity {ek:?}: {}", e.message),
                    ),
                    Ok((hdr, _)) if hdr.ext_id != ext_id => push(
                        &mut mismatches,
                        format!("primary(ext_id): '{ext_id}' maps to {ek:?} whose header ext_id is '{}'", hdr.ext_id),
                    ),
                    Ok(_) => {}
                },
            }
            step = cur.next()?;
        }
    }

    // 2. `entities` -> `ext_id`, `type_list`, `blobs`, `ref_in` (+ target existence & max key tracking)
    let mut max_entity_key = 0u64;
    {
        let mut cur = ro.cursor(dbs.entities)?;
        let mut step = cur.first()?;
        while let Some((k, raw)) = step {
            if mismatches.len() >= max_mismatches {
                return Ok(mismatches);
            }
            let Ok(ek_bytes): std::result::Result<[u8; 8], _> = k.as_ref().try_into() else {
                push(&mut mismatches, format!("primary(entities): invalid key len {}", k.len()));
                step = cur.next()?;
                continue;
            };
            let ek = EntityKey::from_ne_bytes(ek_bytes);
            max_entity_key = max_entity_key.max(ek.0);
            let row = match decode_row(&raw, |fid| {
                Ok(ro.get(dbs.blobs, &blob_key(ek, fid))?.map(std::borrow::Cow::into_owned))
            }) {
                Ok(r) => r,
                Err(e) => {
                    push(&mut mismatches, format!("primary(entities): corrupt row {ek:?}: {}", e.message));
                    step = cur.next()?;
                    continue;
                }
            };
            if schema.type_by_id(row.header.type_id).is_none() {
                push(
                    &mut mismatches,
                    format!("primary(entities): entity {ek:?} has unknown type_id {}", row.header.type_id.0),
                );
            }
            match ro.get(dbs.ext_id, row.header.ext_id.as_bytes())? {
                Some(v) if v.len() == 8 && EntityKey(u64::from_le_bytes(v.as_ref().try_into().expect("8"))) == ek => {}
                _ => push(
                    &mut mismatches,
                    format!("primary(entities): entity {ek:?} ('{}') missing/mismatched in ext_id", row.header.ext_id),
                ),
            }
            let is_trashed = row.header.is_trashed();
            let expected_key = type_membership_key(row.header.type_id, ek, is_trashed);
            let forbidden_key = type_membership_key(row.header.type_id, ek, !is_trashed);
            if ro.get(dbs.adj, &expected_key)?.is_none() {
                push(
                    &mut mismatches,
                    format!(
                        "primary(entities): entity {ek:?} (trashed={is_trashed}) missing from type_list for type {}",
                        row.header.type_id.0
                    ),
                );
            }
            if ro.get(dbs.adj, &forbidden_key)?.is_some() {
                push(
                    &mut mismatches,
                    format!(
                        "primary(entities): entity {ek:?} (trashed={is_trashed}) also present in opposite type_list for type {}",
                        row.header.type_id.0
                    ),
                );
            }
            let mut refs: FxHashSet<(EntityKey, FieldId)> = FxHashSet::default();
            for (&fid, val) in &row.fields {
                collect_entity_refs(val, fid, &mut refs);
            }
            for (target, fid) in refs {
                if ro.get(dbs.entities, &target.to_ne_bytes())?.is_none() {
                    push(
                        &mut mismatches,
                        format!(
                            "primary(entities): entity {ek:?} field {} -> dangling EntityRef target {target:?}",
                            fid.0
                        ),
                    );
                }
                if ro.get(dbs.adj, &ref_in_key(target, ek, fid))?.is_none() {
                    push(
                        &mut mismatches,
                        format!("primary(entities): entity {ek:?} field {} -> {target:?} missing from ref_in", fid.0),
                    );
                }
            }
            step = cur.next()?;
        }
    }

    // 3. `blobs` -> `entities` (detect orphan blobs)
    {
        let mut cur = ro.cursor(dbs.blobs)?;
        let mut step = cur.first()?;
        while let Some((k, _)) = step {
            if mismatches.len() >= max_mismatches {
                return Ok(mismatches);
            }
            if k.len() != 10 {
                push(&mut mismatches, format!("primary(blobs): invalid key len {}", k.len()));
                step = cur.next()?;
                continue;
            }
            let ek = EntityKey::from_be_bytes(k[0..8].try_into().expect("8"));
            let fid = FieldId(u16::from_be_bytes(k[8..10].try_into().expect("2")));
            match ro.get(dbs.entities, &ek.to_ne_bytes())? {
                None => push(&mut mismatches, format!("primary(blobs): orphan blob ({ek:?}, field {})", fid.0)),
                Some(raw) => match blob_field_ids_of(&raw) {
                    Ok(fids) if fids.contains(&fid) => {}
                    Ok(_) => {
                        push(&mut mismatches, format!("primary(blobs): unreferenced blob ({ek:?}, field {})", fid.0))
                    }
                    Err(e) => {
                        push(&mut mismatches, format!("primary(blobs): owner entity {ek:?} corrupt: {}", e.message))
                    }
                },
            }
            step = cur.next()?;
        }
    }

    // 4. `relations` -> `entities` & `adj` (`TAG_ADJ_OUT`, `TAG_ADJ_IN`, `TAG_ADJ_BY_KIND`)
    let mut max_rel_key = 0u64;
    {
        let mut cur = ro.cursor(dbs.relations)?;
        let mut step = cur.first()?;
        while let Some((k, v)) = step {
            if mismatches.len() >= max_mismatches {
                return Ok(mismatches);
            }
            let Ok(rk_bytes): std::result::Result<[u8; 8], _> = k.as_ref().try_into() else {
                push(&mut mismatches, format!("primary(relations): invalid key len {}", k.len()));
                step = cur.next()?;
                continue;
            };
            let rk = RelKey::from_ne_bytes(rk_bytes);
            max_rel_key = max_rel_key.max(rk.0);
            let edge = match PackedEdge::decode(rk, &v) {
                Ok(e) => e,
                Err(e) => {
                    push(&mut mismatches, format!("primary(relations): corrupt edge {rk:?}: {}", e.message));
                    step = cur.next()?;
                    continue;
                }
            };
            if schema.relation_by_id(edge.kind).is_none() {
                push(&mut mismatches, format!("primary(relations): edge {rk:?} has unknown kind {}", edge.kind.0));
            }
            if ro.get(dbs.entities, &edge.src.to_ne_bytes())?.is_none() {
                push(&mut mismatches, format!("primary(relations): edge {rk:?} missing src {:?}", edge.src));
            }
            if ro.get(dbs.entities, &edge.dst.to_ne_bytes())?.is_none() {
                push(&mut mismatches, format!("primary(relations): edge {rk:?} missing dst {:?}", edge.dst));
            }
            let mut expected_out = [0u8; 16];
            expected_out[0..8].copy_from_slice(&edge.dst.to_be_bytes());
            expected_out[8..16].copy_from_slice(&edge.weight.to_bits().to_le_bytes());
            if ro.get(dbs.adj, &adj_key(TAG_ADJ_OUT, edge.src, edge.kind, rk))?.as_deref() != Some(&expected_out[..]) {
                push(&mut mismatches, format!("primary(relations): edge {rk:?} missing/mismatched in adj_out"));
            }
            let mut expected_in = [0u8; 16];
            expected_in[0..8].copy_from_slice(&edge.src.to_be_bytes());
            expected_in[8..16].copy_from_slice(&edge.weight.to_bits().to_le_bytes());
            if ro.get(dbs.adj, &adj_key(TAG_ADJ_IN, edge.dst, edge.kind, rk))?.as_deref() != Some(&expected_in[..]) {
                push(&mut mismatches, format!("primary(relations): edge {rk:?} missing/mismatched in adj_in"));
            }
            if ro.get(dbs.adj, &adj_by_kind_key(edge.kind, rk))?.is_none() {
                push(&mut mismatches, format!("primary(relations): edge {rk:?} missing in adj_by_kind"));
            }
            step = cur.next()?;
        }
    }

    // 5. `adj` reverse check (detect orphan `adj_out`, `adj_in`, `adj_by_kind`, `ref_in`, `type_list` entries)
    {
        let mut cur = ro.cursor(dbs.adj)?;
        let mut step = cur.first()?;
        while let Some((k, v)) = step {
            if mismatches.len() >= max_mismatches {
                return Ok(mismatches);
            }
            match k.first().copied() {
                Some(TAG_ADJ_OUT) | Some(TAG_ADJ_IN) => {
                    if k.len() != 19 || v.len() != 16 {
                        push(&mut mismatches, format!("primary(adj): corrupt adj_out/in entry len {}", k.len()));
                    } else {
                        let node = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
                        let kind = RelKindId(u16::from_be_bytes(k[9..11].try_into().expect("2")));
                        let rk = RelKey::from_be_bytes(k[11..19].try_into().expect("8"));
                        let peer = EntityKey::from_be_bytes(v[0..8].try_into().expect("8"));
                        let wbits = u64::from_le_bytes(v[8..16].try_into().expect("8"));
                        match ro.get(dbs.relations, &rk.to_ne_bytes())? {
                            None => push(&mut mismatches, format!("primary(adj): orphan adj entry for {rk:?}")),
                            Some(raw) => match PackedEdge::decode(rk, &raw) {
                                Err(e) => {
                                    push(&mut mismatches, format!("primary(adj): corrupt rel {rk:?}: {}", e.message))
                                }
                                Ok(edge) => {
                                    let expected_pair =
                                        if k[0] == TAG_ADJ_OUT { (edge.src, edge.dst) } else { (edge.dst, edge.src) };
                                    if edge.kind != kind
                                        || expected_pair != (node, peer)
                                        || edge.weight.to_bits() != wbits
                                    {
                                        push(&mut mismatches, format!("primary(adj): adj entry mismatches rel {rk:?}"));
                                    }
                                }
                            },
                        }
                    }
                }
                Some(TAG_ADJ_BY_KIND) => {
                    if k.len() != 11 {
                        push(&mut mismatches, format!("primary(adj): corrupt adj_by_kind key len {}", k.len()));
                    } else {
                        let kind = RelKindId(u16::from_be_bytes(k[1..3].try_into().expect("2")));
                        let rk = RelKey::from_be_bytes(k[3..11].try_into().expect("8"));
                        match ro.get(dbs.relations, &rk.to_ne_bytes())? {
                            None => push(&mut mismatches, format!("primary(adj): orphan adj_by_kind for {rk:?}")),
                            Some(raw) => match PackedEdge::decode(rk, &raw) {
                                Ok(edge) if edge.kind == kind => {}
                                _ => push(&mut mismatches, format!("primary(adj): adj_by_kind mismatch for {rk:?}")),
                            },
                        }
                    }
                }
                Some(TAG_REF_IN) => {
                    if k.len() != 19 {
                        push(&mut mismatches, format!("primary(adj): corrupt ref_in key len {}", k.len()));
                    } else {
                        let target = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
                        let referrer = EntityKey::from_be_bytes(k[9..17].try_into().expect("8"));
                        let fid = FieldId(u16::from_be_bytes(k[17..19].try_into().expect("2")));
                        match read_packed_field(ro, dbs, referrer, fid) {
                            Ok(Some(Some(val))) => {
                                let mut refs = FxHashSet::default();
                                collect_entity_refs(&val, fid, &mut refs);
                                if !refs.contains(&(target, fid)) {
                                    push(
                                        &mut mismatches,
                                        format!("primary(adj): stale ref_in ({referrer:?}.{} -> {target:?})", fid.0),
                                    );
                                }
                            }
                            Ok(_) => push(
                                &mut mismatches,
                                format!("primary(adj): orphan ref_in ({referrer:?}.{} -> {target:?})", fid.0),
                            ),
                            Err(e) => push(
                                &mut mismatches,
                                format!("primary(adj): corrupt referrer row {referrer:?} for ref_in: {}", e.message),
                            ),
                        }
                    }
                }
                Some(tag @ (TAG_TYPE_LIVE | TAG_TYPE_TRASHED)) => {
                    let expects_trashed = tag == TAG_TYPE_TRASHED;
                    if k.len() != 11 {
                        push(&mut mismatches, format!("primary(adj): corrupt type_list key len {}", k.len()));
                    } else {
                        let tid = TypeId(u16::from_be_bytes(k[1..3].try_into().expect("2")));
                        let ek = EntityKey::from_be_bytes(k[3..11].try_into().expect("8"));
                        match ro.get(dbs.entities, &ek.to_ne_bytes())? {
                            None => push(&mut mismatches, format!("primary(adj): orphan type_list entry {ek:?}")),
                            Some(raw) => match decode_row_header(&raw) {
                                Ok((hdr, _)) if hdr.type_id == tid && hdr.is_trashed() == expects_trashed => {}
                                Ok((hdr, _)) => push(
                                    &mut mismatches,
                                    format!(
                                        "primary(adj): type_list mismatch for {ek:?} (row type={:?} trashed={}, tag type={tid:?} trashed={expects_trashed})",
                                        hdr.type_id,
                                        hdr.is_trashed(),
                                    ),
                                ),
                                Err(e) => push(
                                    &mut mismatches,
                                    format!("primary(adj): corrupt row {ek:?} for type_list: {}", e.message),
                                ),
                            },
                        }
                    }
                }
                other => push(&mut mismatches, format!("primary(adj): unknown tag {other:?}")),
            }
            step = cur.next()?;
        }
    }

    // 6. `sequences` high-water marks must never regress below existing entity/relation keys.
    for (seq_key, label, max_key) in
        [(SEQ_ENTITY_KEY, "SEQ_ENTITY_KEY", max_entity_key), (SEQ_REL_KEY, "SEQ_REL_KEY", max_rel_key)]
    {
        match ro.get(dbs.sequences, seq_key)? {
            Some(bytes) => match <[u8; 8]>::try_from(bytes.as_ref()) {
                Ok(arr) => {
                    let hwm = u64::from_le_bytes(arr);
                    if hwm < max_key {
                        push(
                            &mut mismatches,
                            format!("primary(sequences): {label} ({hwm}) < max existing key ({max_key})"),
                        );
                    }
                }
                Err(_) => push(&mut mismatches, format!("primary(sequences): corrupt {label} len {}", bytes.len())),
            },
            None if max_key > 0 => {
                push(&mut mismatches, format!("primary(sequences): missing {label} while max key is {max_key}"));
            }
            None => {}
        }
    }

    Ok(mismatches)
}

#[cfg(test)]
mod projected_read_tests {
    use super::*;
    use crate::catalog::{RawField, RawFieldKind, RawSchema, RawType};
    use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};

    #[test]
    fn read_packed_row_projected_loads_selected_spilled_blob_and_returns_none_for_missing() {
        let engine = Engine::open(SimKvStore::new(SimKvConfig::default()), SimClock::new(1)).unwrap();

        let mut fields = BTreeMap::new();
        fields.insert("keep".into(), RawField { kind: RawFieldKind::Bytes, optional: false, nullable: false });
        fields.insert("skip".into(), RawField { kind: RawFieldKind::Bytes, optional: false, nullable: false });
        let mut types = BTreeMap::new();
        types.insert("BlobDoc".into(), RawType { fields, ..Default::default() });
        engine.set_schema(&RawSchema { types, relations: BTreeMap::new() }).unwrap();

        let big_keep = vec![0xABu8; 70 * 1024];
        let big_skip = vec![0xCDu8; 70 * 1024];
        engine
            .execute_batch(&[WireOp::Create {
                type_name: "BlobDoc".into(),
                external_id: Some("b1".into()),
                fields: vec![
                    ("keep".into(), CanonicalValue::Bytes(big_keep.clone())),
                    ("skip".into(), CanonicalValue::Bytes(big_skip)),
                ],
            }])
            .unwrap();

        let (ro, compiled) = engine.begin_read_pinned().unwrap();
        let dbs = engine.dbs();
        let td = compiled.type_by_name("BlobDoc").unwrap();
        let keep_id = td.field_by_name("keep").unwrap().id;
        let ek = lookup_ext_id_in_txn(&ro, &dbs, "b1").unwrap().unwrap();

        assert!(read_packed_row_projected(&ro, &dbs, EntityKey(999_999), |_| true).unwrap().is_none());
        let row = read_packed_row_projected(&ro, &dbs, ek, |fid| fid == keep_id).unwrap().unwrap();
        assert_eq!(row.fields.len(), 1);
        assert_eq!(row.fields.get(&keep_id), Some(&CanonicalValue::Bytes(big_keep)));
        assert!(row.extra.is_empty());
    }

    #[test]
    fn commit_internal_helpers_blob_unchanged_log_pruning_and_concurrent_open_write_lock() {
        // 1. `extra_maps_identical_repr` & `encode_row_with_reuse`: extra key-rename & identical_repr checks.
        let mk_row = |f1: CanonicalValue, ek: &str, ev: CanonicalValue| PackedRow {
            header: RowHeader::new(TypeId(1), 1, "r".into(), 1, 1, 1, 0),
            fields: BTreeMap::from([(FieldId(1), f1)]),
            extra: BTreeMap::from([(ek.into(), ev)]),
        };
        let r_int = mk_row(CanonicalValue::Int(5), "a", CanonicalValue::Int(5));
        let r_same = mk_row(CanonicalValue::Int(5), "a", CanonicalValue::Int(5));
        let r_flt = mk_row(CanonicalValue::Float(5.0), "a", CanonicalValue::Float(5.0));
        let r_key = mk_row(CanonicalValue::Int(5), "b", CanonicalValue::Int(5));
        assert!(extra_maps_identical_repr(&r_int.extra, &r_same.extra));
        assert!(!extra_maps_identical_repr(&r_int.extra, &r_flt.extra));
        assert!(!extra_maps_identical_repr(&r_int.extra, &r_key.extra));
        let enc_int = encode_row(&r_int).unwrap();
        let reuse_same = encode_row_with_reuse(&r_same, Some((&enc_int.row_bytes, &r_int))).unwrap();
        assert_eq!(reuse_same.row_bytes, enc_int.row_bytes);
        let reuse_flt = encode_row_with_reuse(&r_flt, Some((&enc_int.row_bytes, &r_int))).unwrap();
        assert_eq!(reuse_flt.row_bytes, encode_row(&r_flt).unwrap().row_bytes);
        assert_ne!(reuse_flt.row_bytes, enc_int.row_bytes);
        let reuse_key = encode_row_with_reuse(&r_key, Some((&enc_int.row_bytes, &r_int))).unwrap();
        assert_eq!(reuse_key.row_bytes, encode_row(&r_key).unwrap().row_bytes);
        assert_ne!(reuse_key.row_bytes, enc_int.row_bytes);

        // 2. `finish_open_under_write_lock` when `meta` already exists (concurrent opener already initialized):
        //    succeeds without committing a redundant write txn (`last_txnid` unchanged)!
        let store = SimKvStore::new(SimKvConfig::default());
        let writer_lock = WriterLock::new_in_scope(store.lock_scope_id(), ());
        let (_dbs, _, _) = finish_open_under_write_lock(&store, &writer_lock).unwrap();
        let txnid_before = store.last_txnid().unwrap();
        let (_dbs2, _schema2, _) = finish_open_under_write_lock(&store, &writer_lock).unwrap();
        assert_eq!(store.last_txnid().unwrap(), txnid_before, "concurrent open must not commit a redundant write txn");

        // 4. `validate_field_kind_with_resolver`: Timestamp-from-Int, Integer safe-range Int & Float guards, Enum membership!
        let mut no_ref = |_targets: &[TypeId], _ext: &str| -> Result<EntityKey> {
            Err(ElmdbError::new(ErrorCode::EntityNotFound, "unused"))
        };
        assert_eq!(
            validate_field_kind_with_resolver(
                &FieldKind::Timestamp,
                &CanonicalValue::Int(12_345),
                "ts",
                false,
                &mut no_ref
            )
            .unwrap(),
            CanonicalValue::Timestamp { ms: 12_345, ns: 0 }
        );
        assert_eq!(
            validate_field_kind_with_resolver(
                &FieldKind::Integer,
                &CanonicalValue::Int(9_007_199_254_740_992),
                "i",
                false,
                &mut no_ref
            )
            .unwrap_err()
            .code,
            ErrorCode::ValidationFailed
        );
        assert_eq!(
            validate_field_kind_with_resolver(
                &FieldKind::Integer,
                &CanonicalValue::Int(-9_007_199_254_740_992),
                "i",
                false,
                &mut no_ref
            )
            .unwrap_err()
            .code,
            ErrorCode::ValidationFailed
        );
        assert_eq!(
            validate_field_kind_with_resolver(
                &FieldKind::Integer,
                &CanonicalValue::Float(-42.0),
                "i",
                false,
                &mut no_ref
            )
            .unwrap(),
            CanonicalValue::Int(-42)
        );
        assert_eq!(
            validate_field_kind_with_resolver(
                &FieldKind::Integer,
                &CanonicalValue::Float(1.5),
                "i",
                false,
                &mut no_ref
            )
            .unwrap_err()
            .code,
            ErrorCode::ValidationFailed
        );
        assert_eq!(
            validate_field_kind_with_resolver(
                &FieldKind::Integer,
                &CanonicalValue::Float(9_007_199_254_740_992.0),
                "i",
                false,
                &mut no_ref
            )
            .unwrap_err()
            .code,
            ErrorCode::ValidationFailed
        );
        assert_eq!(
            validate_field_kind_with_resolver(
                &FieldKind::Integer,
                &CanonicalValue::Float(-9_007_199_254_740_992.0),
                "i",
                false,
                &mut no_ref
            )
            .unwrap_err()
            .code,
            ErrorCode::ValidationFailed
        );
        let en = FieldKind::Enum(vec!["open".into(), "closed".into()]);
        assert_eq!(
            validate_field_kind_with_resolver(&en, &CanonicalValue::String("open".into()), "st", false, &mut no_ref)
                .unwrap(),
            CanonicalValue::String("open".into())
        );
        assert_eq!(
            validate_field_kind_with_resolver(&en, &CanonicalValue::String("other".into()), "st", false, &mut no_ref)
                .unwrap_err()
                .code,
            ErrorCode::ValidationFailed
        );
    }

    #[test]
    fn open_existing_db_ro_maps_incompatible_subdb_flags_to_corrupted() {
        struct FlagMismatchRo<'a>(<SimKvStore as KvStore>::RoTxn<'a>);
        impl<'a> KvRead for FlagMismatchRo<'a> {
            type Cursor<'c>
                = <<SimKvStore as KvStore>::RoTxn<'a> as KvRead>::Cursor<'c>
            where
                Self: 'c;
            fn get(
                &self,
                db: SubDbHandle,
                key: &[u8],
            ) -> std::result::Result<Option<std::borrow::Cow<'_, [u8]>>, StorageError> {
                self.0.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.0.cursor(db)
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.0.entries(db)
            }
            fn txnid(&self) -> u64 {
                self.0.txnid()
            }
            fn open_subdb_existing(
                &self,
                _name: &str,
                _flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                Err(StorageError::InvalidState("flag mismatch".into()))
            }
        }
        struct FlagMismatchStore(SimKvStore);
        impl KvStore for FlagMismatchStore {
            type RoTxn<'a> = FlagMismatchRo<'a>;
            type DirectRoTxn<'a> = FlagMismatchRo<'a>;
            type RwTxn = <SimKvStore as KvStore>::RwTxn;
            fn begin_read(&self) -> std::result::Result<Self::RoTxn<'_>, StorageError> {
                Ok(FlagMismatchRo(self.0.begin_read()?))
            }
            fn with_read<R, E, F>(&self, f: F) -> std::result::Result<R, E>
            where
                E: From<StorageError>,
                F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> std::result::Result<R, E>,
            {
                let ro = self.begin_read()?;
                f(&ro)
            }
            fn begin_write(&self) -> std::result::Result<Self::RwTxn, StorageError> {
                self.0.begin_write()
            }
            fn open_subdb_ro(
                &self,
                txn: &Self::RoTxn<'_>,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                txn.open_subdb_existing(name, flags)
            }
            fn sync(&self) -> std::result::Result<(), StorageError> {
                self.0.sync()
            }
            fn lock_scope_id(&self) -> LockScopeId {
                self.0.lock_scope_id()
            }
            fn last_txnid(&self) -> std::result::Result<u64, StorageError> {
                self.0.last_txnid()
            }
            fn page_size(&self) -> usize {
                self.0.page_size()
            }
        }

        let seed_store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(seed_store.clone(), SimClock::new(1_000)).unwrap();
        drop(eng);

        let err = match Engine::open_with_options(
            FlagMismatchStore(seed_store),
            SimClock::new(1_000),
            Arc::new(NoopProjectionSink),
            true,
        ) {
            Ok(_) => panic!("expected Corrupted for mismatched system sub-DB flags"),
            Err(e) => e,
        };
        assert_eq!(err.code, ErrorCode::Corrupted);
    }

    #[test]
    fn check_primary_integrity_detects_all_table_corruptions() {
        use crate::catalog::{Cardinality, OnDeletePolicy, RawEndpoint, RawRelation};
        use elmdb_wire::{EntityTarget, WireOp};

        let make_clean_engine = || {
            let store = SimKvStore::new(SimKvConfig::default());
            let eng = Engine::open(store, SimClock::new(1_700_000_000_000)).unwrap();
            let mut fields = BTreeMap::new();
            fields.insert("big".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
            fields.insert(
                "parent".into(),
                RawField {
                    kind: RawFieldKind::Ref { to: vec!["Doc".into()], on_delete: OnDeletePolicy::AllowDangling },
                    optional: true,
                    nullable: true,
                },
            );
            let mut types = BTreeMap::new();
            types.insert("Doc".into(), RawType { fields, indexes: BTreeMap::new(), ..Default::default() });
            let mut relations = BTreeMap::new();
            relations.insert(
                "links".into(),
                RawRelation {
                    cardinality: Cardinality::ManyToMany,
                    acyclic: false,
                    weighted: true,
                    endpoints: vec![RawEndpoint { source: "Doc".into(), target: "Doc".into() }],
                    declared_by: None,
                },
            );
            eng.set_schema(&RawSchema { types, relations }).unwrap();
            eng.execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("a".into()),
                    fields: vec![("big".into(), CanonicalValue::String("Z".repeat(5000)))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("b".into()),
                    fields: vec![("parent".into(), CanonicalValue::String("a".into()))],
                },
                WireOp::Link {
                    source: EntityTarget::ExternalId("a".into()),
                    rel_kind: "links".into(),
                    target: EntityTarget::ExternalId("b".into()),
                    weight: Some(2.5f64.to_bits()),
                    info: None,
                },
            ])
            .unwrap();
            eng
        };

        type MutateFn<'a> = &'a dyn Fn(&mut <SimKvStore as KvStore>::RwTxn, &CompiledSchema, &SystemDbs);
        let check_with = |mutate: MutateFn<'_>, max_m: usize| -> Vec<String> {
            let eng = make_clean_engine();
            {
                let (ro, sc) = eng.begin_read_pinned().unwrap();
                assert!(check_primary_integrity(&ro, &sc, &eng.dbs(), 16).unwrap().is_empty());
            }
            eng.run_maintenance_write(|txn, sc, dbs| {
                mutate(txn, sc, dbs);
                Ok(())
            })
            .unwrap();
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            check_primary_integrity(&ro, &sc, &eng.dbs(), max_m).unwrap()
        };

        // Step 1: `ext_id` corruptions
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.ext_id, &[0xFF, 0xFE], &1u64.to_le_bytes()).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("non-UTF8"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.ext_id, b"badlen", &[1, 2, 3]).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("invalid value len"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.ext_id, b"ghost", &999u64.to_le_bytes()).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("missing entity"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.ext_id, b"alias_a", &1u64.to_le_bytes()).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("header ext_id"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.entities, &EntityKey(1).to_ne_bytes(), b"bad").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt entity"))
        );

        // Step 2: `entities` corruptions
        assert!(
            check_with(
                &|t, _, d| {
                    let mut row = read_packed_row(t, d, EntityKey(2)).unwrap().unwrap();
                    row.header.type_id = TypeId(99);
                    let enc = encode_row(&row).unwrap();
                    t.put(d.entities, &EntityKey(2).to_ne_bytes(), &enc.row_bytes).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("unknown type_id"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.del(d.ext_id, b"a").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("missing/mismatched in ext_id"))
        );
        // ext_id value with len == 8 pointing to a DIFFERENT EntityKey (kills `&& -> ||` and `-> true` at line 4750),
        // and ext_id value with len != 8 (verifies length check prevents panic).
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.ext_id, b"a", &2u64.to_le_bytes()).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("missing/mismatched in ext_id"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.ext_id, b"a", b"bad").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("missing/mismatched in ext_id"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.del(d.adj, &type_membership_key(TypeId(1), EntityKey(1), false)).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("missing from type_list"))
        );
        assert!(
            check_with(
                &|t, sc, d| {
                    let p_fid = sc.type_by_name("Doc").unwrap().field_by_name("parent").unwrap().id;
                    t.del(d.adj, &ref_in_key(EntityKey(1), EntityKey(2), p_fid)).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("missing from ref_in"))
        );

        // Step 3: `blobs` corruptions
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.blobs, &[1, 2], b"x").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("primary(blobs): invalid key len"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.blobs, &blob_key(EntityKey(99), FieldId(1)), b"x").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("orphan blob"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.blobs, &blob_key(EntityKey(2), FieldId(99)), b"x").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("unreferenced blob"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.entities, &EntityKey(1).to_ne_bytes(), b"bad").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("owner entity"))
        );

        // Step 4: `relations` corruptions
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.relations, &RelKey(1).to_ne_bytes(), b"bad").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt edge"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    let mut e =
                        PackedEdge::decode(RelKey(1), &t.get(d.relations, &RelKey(1).to_ne_bytes()).unwrap().unwrap())
                            .unwrap();
                    e.kind = RelKindId(99);
                    e.src = EntityKey(88);
                    e.dst = EntityKey(89);
                    t.put(d.relations, &RelKey(1).to_ne_bytes(), &e.encode()).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("unknown kind") || m.contains("missing src"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.del(d.adj, &adj_key(TAG_ADJ_OUT, EntityKey(1), RelKindId(1), RelKey(1))).unwrap();
                    t.del(d.adj, &adj_key(TAG_ADJ_IN, EntityKey(2), RelKindId(1), RelKey(1))).unwrap();
                    t.del(d.adj, &adj_by_kind_key(RelKindId(1), RelKey(1))).unwrap();
                },
                16
            )
            .len()
                >= 3
        );

        // Step 5: `adj` reverse orphan / corrupt / mismatch / unknown-tag checks
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &[TAG_ADJ_OUT, 1, 2], b"x").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt adj_out/in"))
        );
        // Valid 19-byte key with short value (kills `k.len() != 19 || v.len() != 16 -> &&` at line 4867).
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &adj_key(TAG_ADJ_IN, EntityKey(2), RelKindId(1), RelKey(1)), b"x").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt adj_out/in"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &adj_key(TAG_ADJ_OUT, EntityKey(1), RelKindId(1), RelKey(99)), &[0u8; 16]).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("orphan adj entry"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &adj_key(TAG_ADJ_IN, EntityKey(2), RelKindId(1), RelKey(1)), &[0xFFu8; 16]).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("adj entry mismatches rel"))
        );
        // Same kind and same `(node, peer)` pair, differing ONLY in weight (kills outer `|| -> &&`).
        assert!(
            check_with(
                &|t, _, d| {
                    let mut val = [0u8; 16];
                    val[0..8].copy_from_slice(&EntityKey(1).to_be_bytes());
                    val[8..16].copy_from_slice(&9.5f64.to_bits().to_le_bytes());
                    t.put(d.adj, &adj_key(TAG_ADJ_IN, EntityKey(2), RelKindId(1), RelKey(1)), &val).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("adj entry mismatches rel"))
        );
        // Same kind and same weight, differing ONLY in `peer` (kills `edge.kind != kind || expected_pair != ... -> &&` at 4885).
        assert!(
            check_with(
                &|t, _, d| {
                    let orig = t
                        .get(d.adj, &adj_key(TAG_ADJ_IN, EntityKey(2), RelKindId(1), RelKey(1)))
                        .unwrap()
                        .unwrap()
                        .to_vec();
                    let mut val = orig;
                    val[0..8].copy_from_slice(&EntityKey(99).to_be_bytes());
                    t.put(d.adj, &adj_key(TAG_ADJ_IN, EntityKey(2), RelKindId(1), RelKey(1)), &val).unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("adj entry mismatches rel"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &[TAG_ADJ_BY_KIND, 1], b"").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt adj_by_kind"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &adj_by_kind_key(RelKindId(1), RelKey(99)), b"").unwrap();
                    t.put(d.adj, &adj_by_kind_key(RelKindId(2), RelKey(1)), b"").unwrap();
                },
                16
            )
            .len()
                >= 2
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &[TAG_REF_IN, 1], b"").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt ref_in"))
        );
        assert!(
            check_with(
                &|t, sc, d| {
                    let p_fid = sc.type_by_name("Doc").unwrap().field_by_name("parent").unwrap().id;
                    t.put(d.adj, &ref_in_key(EntityKey(2), EntityKey(2), p_fid), b"").unwrap(); // stale
                    t.put(d.adj, &ref_in_key(EntityKey(1), EntityKey(99), p_fid), b"").unwrap(); // orphan
                },
                16
            )
            .len()
                >= 2
        );
        assert!(
            check_with(
                &|t, _, d| {
                    // Corrupt entity 2 so `TAG_REF_IN` referrer lookup fails with Err(Corrupted) and records mismatch!
                    t.put(d.entities, &EntityKey(2).to_ne_bytes(), b"bad").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt referrer row"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &[TAG_TYPE_LIVE, 1], b"").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("corrupt type_list"))
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &type_membership_key(TypeId(1), EntityKey(99), false), b"").unwrap();
                    t.put(d.adj, &type_membership_key(TypeId(2), EntityKey(1), false), b"").unwrap();
                },
                16
            )
            .len()
                >= 2
        );
        // Bijection: live entity also placed in `TAG_TYPE_TRASHED` must be flagged by both forward and reverse checks.
        let dup_mismatches = check_with(
            &|t, _, d| {
                t.put(d.adj, &type_membership_key(TypeId(1), EntityKey(1), true), b"").unwrap();
            },
            16,
        );
        assert!(
            dup_mismatches.iter().any(|m| m.contains("opposite type_list")),
            "expected forward opposite-type_list mismatch, got {dup_mismatches:?}"
        );
        assert!(
            dup_mismatches.iter().any(|m| m.contains("primary(adj): type_list mismatch")),
            "expected reverse type_list mismatch, got {dup_mismatches:?}"
        );
        assert!(
            check_with(
                &|t, _, d| {
                    t.put(d.adj, &[0xFE, 1, 2], b"").unwrap();
                },
                16
            )
            .iter()
            .any(|m| m.contains("unknown tag"))
        );

        // `max_mismatches` cap honored cleanly even when ONE entity triggers TWO `push` calls in the
        // same loop iteration before the loop's `>= max_mismatches` check (kills `< -> <=` at line 4681)!
        let capped = check_with(
            &|t, _, d| {
                t.del(d.ext_id, b"a").unwrap();
                t.del(d.adj, &type_membership_key(TypeId(1), EntityKey(1), false)).unwrap();
            },
            1,
        );
        assert_eq!(capped.len(), 1);
    }

    #[test]
    fn stack4_hook_type_mask_unions_and_tracks_unregistration() {
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open_with_options(store, SimClock::default(), Arc::new(NoopProjectionSink), false).unwrap();
        assert!(eng.hook_type_mask().is_empty());
        let mut m1 = TypeMask::empty();
        m1.insert(TypeId(1));
        let mut m2 = TypeMask::empty();
        m2.insert(TypeId(2));
        let h1 = eng.register_before_commit(BeforeCommitHook { wants: m1, callback: Arc::new(|_| Ok(())) });
        let h2 = eng.register_before_commit(BeforeCommitHook { wants: m2, callback: Arc::new(|_| Ok(())) });
        let combined = eng.hook_type_mask();
        assert!(combined.contains(TypeId(1)));
        assert!(combined.contains(TypeId(2)));
        assert!(!combined.contains(TypeId(3)));
        assert!(eng.unregister_before_commit(h1));
        let after = eng.hook_type_mask();
        assert!(!after.contains(TypeId(1)));
        assert!(after.contains(TypeId(2)));
        assert!(eng.unregister_before_commit(h2));
        assert!(eng.hook_type_mask().is_empty());
    }

    #[test]
    fn visit_adj_raw_reads_inline_payload_dedups_kinds_and_rejects_corrupt_value() {
        let store = SimKvStore::new(SimKvConfig::default());
        let mut txn = store.begin_write().unwrap();
        let dbs = SystemDbs::open_or_create(&mut txn).unwrap();
        let mut val = [0u8; 16];
        val[0..8].copy_from_slice(&EntityKey(20).to_be_bytes());
        val[8..16].copy_from_slice(&2.5f64.to_bits().to_le_bytes());
        txn.put(dbs.adj, &adj_key(TAG_ADJ_OUT, EntityKey(10), RelKindId(3), RelKey(1)), &val).unwrap();
        val[0..8].copy_from_slice(&EntityKey(10).to_be_bytes());
        txn.put(dbs.adj, &adj_key(TAG_ADJ_IN, EntityKey(20), RelKindId(3), RelKey(1)), &val).unwrap();
        txn.commit().unwrap();

        // Intentional behaviour change from the previous relations-lookup scan:
        // `scan_adj_*_raw` reads peer and weight directly from the 16-byte `adj` payload without
        // looking up `dbs.relations`, so an `adj` entry with no relation row is still yielded
        // (integrity `check()` forbids dangling `adj` entries in any valid database).
        let ro = store.begin_read().unwrap();
        assert_eq!(scan_adj_out_raw(&ro, &dbs, EntityKey(10), &[]).unwrap(), vec![(EntityKey(20), 2.5, RelKindId(3))]);
        assert_eq!(
            scan_adj_out_raw(&ro, &dbs, EntityKey(10), &[RelKindId(3), RelKindId(3)]).unwrap(),
            vec![(EntityKey(20), 2.5, RelKindId(3))]
        );
        assert_eq!(scan_adj_in_raw(&ro, &dbs, EntityKey(20), &[]).unwrap(), vec![(EntityKey(10), 2.5, RelKindId(3))]);
        assert_eq!(
            scan_adj_in_raw(&ro, &dbs, EntityKey(20), &[RelKindId(3), RelKindId(3)]).unwrap(),
            vec![(EntityKey(10), 2.5, RelKindId(3))]
        );
        drop(ro);

        // Corrupt adj value length -> fail closed with Corrupted on both empty-kinds and filtered scans.
        let mut txn = store.begin_write().unwrap();
        txn.put(dbs.adj, &adj_key(TAG_ADJ_OUT, EntityKey(10), RelKindId(3), RelKey(1)), &[1, 2, 3]).unwrap();
        txn.commit().unwrap();
        let ro = store.begin_read().unwrap();
        assert_eq!(scan_adj_out_raw(&ro, &dbs, EntityKey(10), &[]).unwrap_err().code, ErrorCode::Corrupted);
        assert_eq!(scan_adj_out_raw(&ro, &dbs, EntityKey(10), &[RelKindId(3)]).unwrap_err().code, ErrorCode::Corrupted);
    }

    #[test]
    fn restore_archived_type_fields_set_null_sibling_ref_and_multi_field_tightening() {
        use crate::catalog::{RawField, RawFieldKind, RawType};
        use elmdb_sim::SimClock;
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();

        let mk_str = |optional: bool| RawField { kind: RawFieldKind::String, optional, nullable: false };
        let mut s1 = RawSchema::default();
        s1.types.insert(
            "Target".into(),
            RawType { fields: BTreeMap::from([("name".into(), mk_str(false))]), ..Default::default() },
        );
        s1.types.insert(
            "Holder".into(),
            RawType {
                fields: BTreeMap::from([
                    (
                        "r1".into(),
                        RawField {
                            kind: RawFieldKind::Ref { to: vec!["Target".into()], on_delete: OnDeletePolicy::SetNull },
                            optional: true,
                            nullable: true,
                        },
                    ),
                    (
                        "r2".into(),
                        RawField {
                            kind: RawFieldKind::Ref { to: vec!["Target".into()], on_delete: OnDeletePolicy::SetNull },
                            optional: true,
                            nullable: true,
                        },
                    ),
                    ("opt_a".into(), mk_str(true)),
                    ("opt_b".into(), mk_str(true)),
                ]),
                ..Default::default()
            },
        );
        s1.types.insert(
            "ArchA".into(),
            RawType { fields: BTreeMap::from([("f".into(), mk_str(true))]), ..Default::default() },
        );
        s1.types.insert(
            "ArchB".into(),
            RawType { fields: BTreeMap::from([("f".into(), mk_str(true))]), ..Default::default() },
        );
        eng.set_schema(&s1).unwrap();

        // Create two Targets and a Holder referencing both (`r1 -> t1`, `r2 -> t2`).
        // Destroying `t1` with SetNull must clear ONLY `r1` and preserve `r2 -> t2`.
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "Target".into(),
                external_id: Some("t1".into()),
                fields: vec![("name".into(), CanonicalValue::String("one".into()))],
            },
            WireOp::Create {
                type_name: "Target".into(),
                external_id: Some("t2".into()),
                fields: vec![("name".into(), CanonicalValue::String("two".into()))],
            },
            WireOp::Create {
                type_name: "Holder".into(),
                external_id: Some("h1".into()),
                fields: vec![
                    ("r1".into(), CanonicalValue::String("t1".into())),
                    ("r2".into(), CanonicalValue::String("t2".into())),
                    ("opt_a".into(), CanonicalValue::String("present".into())),
                ],
            },
        ])
        .unwrap();
        // Insert a defensive stale `ref_in(t1, h1, r2)` entry so Pass 2 visits `r2` (which actually
        // references `t2`, not `t1`) and must preserve `r2` via the `*k == target.0` guard.
        {
            let t1_key = eng.get_row("t1").unwrap().unwrap().key;
            let h1_key = eng.get_row("h1").unwrap().unwrap().key;
            let r2_fid = eng.schema().type_by_name("Holder").unwrap().field_by_name("r2").unwrap().id;
            let mut w = eng.store.begin_write().unwrap();
            w.put(eng.dbs.adj, &ref_in_key(t1_key, h1_key, r2_fid), &[]).unwrap();
            w.commit().unwrap();
        }
        eng.execute_batch(&[WireOp::Destroy { target: EntityTarget::ExternalId("t1".into()) }]).unwrap();
        let h1 = eng.get_row("h1").unwrap().unwrap();
        assert_eq!(h1.fields.get("r1"), Some(&CanonicalValue::Null));
        assert_eq!(h1.fields.get("r2"), Some(&CanonicalValue::String("t2".into())), "sibling ref must stay intact");

        // Archive both ArchA and ArchB, then restore archived flag ONLY on ArchB.f (kills `== -> !=` on archived type name).
        let mut s2 = s1.clone();
        s2.types.remove("ArchA");
        s2.types.remove("ArchB");
        eng.set_schema(&s2).unwrap();
        eng.restore_loaded_retired_fields(&[], &[], &[("ArchB".into(), "f".into())]).unwrap();
        let sc = eng.schema();
        assert!(!sc.type_by_name_any("ArchA").unwrap().fields()[0].archived);
        assert!(sc.type_by_name_any("ArchB").unwrap().fields()[0].archived);

        // Tighten `opt_a` to required while leaving `opt_b` optional: `h1` has `opt_a` so tightening succeeds,
        // whereas tightening `opt_b` (missing on `h1`) fails validation (kills `f.id == nf.id` `== -> !=`).
        let mut s3 = s2.clone();
        s3.types.get_mut("Holder").unwrap().fields.get_mut("opt_a").unwrap().optional = false;
        eng.set_schema(&s3).unwrap();
        let mut s4 = s3.clone();
        s4.types.get_mut("Holder").unwrap().fields.get_mut("opt_b").unwrap().optional = false;
        assert_eq!(eng.set_schema(&s4).unwrap_err().code, ErrorCode::ValidationFailed);
    }

    #[test]
    fn visit_adj_raw_prefix_bounds() {
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_700_000_000_000)).unwrap();
        let dbs = eng.dbs();

        // `visit_adj_raw_with_cursor` boundaries across tags, nodes, and rel kinds (both empty and filtered).
        {
            let mut w = eng.store.begin_write().unwrap();
            let put_adj =
                |w: &mut <SimKvStore as KvStore>::RwTxn, tag: u8, node: u64, kind: u16, rel: u64, peer: u64| {
                    let mut k = [0u8; 19];
                    k[0] = tag;
                    k[1..9].copy_from_slice(&node.to_be_bytes());
                    k[9..11].copy_from_slice(&kind.to_be_bytes());
                    k[11..19].copy_from_slice(&rel.to_be_bytes());
                    let mut v = [0u8; 16];
                    v[0..8].copy_from_slice(&peer.to_be_bytes());
                    v[8..16].copy_from_slice(&1.5f64.to_le_bytes());
                    w.put(dbs.adj, &k, &v).unwrap();
                };
            put_adj(&mut w, TAG_ADJ_OUT, 1, 1, 10, 100);
            put_adj(&mut w, TAG_ADJ_OUT, 1, 2, 11, 101);
            put_adj(&mut w, TAG_ADJ_OUT, 2, 1, 12, 102);
            put_adj(&mut w, TAG_ADJ_OUT, 3, 1, 14, 104);
            put_adj(&mut w, TAG_ADJ_IN, 3, 1, 15, 105);
            put_adj(&mut w, TAG_ADJ_IN, 4, 1, 16, 106);
            // Short key immediately after (TAG_ADJ_OUT, 1, 2) with matching tag/node/kind so ONLY `k.len() != 19` triggers.
            let mut short_k = [0u8; 12];
            short_k[0] = TAG_ADJ_OUT;
            short_k[1..9].copy_from_slice(&1u64.to_be_bytes());
            short_k[9..11].copy_from_slice(&2u16.to_be_bytes());
            short_k[11] = 0xFF;
            w.put(dbs.adj, &short_k, &[0u8; 16]).unwrap();
            w.commit().unwrap();
        }
        let ro = eng.store.begin_read().unwrap();
        let all_n1 = scan_adj_out_raw(&ro, &dbs, EntityKey(1), &[]).unwrap();
        assert_eq!(all_n1.len(), 2);
        assert_eq!(all_n1[0].0, EntityKey(100));
        assert_eq!(all_n1[1].0, EntityKey(101));
        let k1_n1 = scan_adj_out_raw(&ro, &dbs, EntityKey(1), &[RelKindId(1)]).unwrap();
        assert_eq!(k1_n1.len(), 1);
        assert_eq!(k1_n1[0].0, EntityKey(100));
        let k2_n1 = scan_adj_out_raw(&ro, &dbs, EntityKey(1), &[RelKindId(2)]).unwrap();
        assert_eq!(k2_n1.len(), 1);
        assert_eq!(k2_n1[0].0, EntityKey(101));
        let in_n3 = scan_adj_in_raw(&ro, &dbs, EntityKey(3), &[RelKindId(1)]).unwrap();
        assert_eq!(in_n3.len(), 1);
        assert_eq!(in_n3[0].0, EntityKey(105));
        // Node 2 -> Node 3 (only `node !=` differs) and Node 3 -> TAG_ADJ_IN Node 3 (only `k[0] != tag` differs).
        let all_n2 = scan_adj_out_raw(&ro, &dbs, EntityKey(2), &[]).unwrap();
        assert_eq!(all_n2.len(), 1);
        assert_eq!(all_n2[0].0, EntityKey(102));
        let k1_n2 = scan_adj_out_raw(&ro, &dbs, EntityKey(2), &[RelKindId(1)]).unwrap();
        assert_eq!(k1_n2.len(), 1);
        assert_eq!(k1_n2[0].0, EntityKey(102));
        let all_n3 = scan_adj_out_raw(&ro, &dbs, EntityKey(3), &[]).unwrap();
        assert_eq!(all_n3.len(), 1);
        assert_eq!(all_n3[0].0, EntityKey(104));
        let k1_n3 = scan_adj_out_raw(&ro, &dbs, EntityKey(3), &[RelKindId(1)]).unwrap();
        assert_eq!(k1_n3.len(), 1);
        assert_eq!(k1_n3[0].0, EntityKey(104));
        drop(ro);

        // 3. `swap_index_tree_chunked` with `chunk_size == 0` must take the single-txn
        //    `swap_index_tree` path (1 commit, not multiple chunk commits).
        let raw_schema: RawSchema = serde_json::from_value(serde_json::json!({
            "types": {
                "Doc": {
                    "fields": { "t": { "type": "string" } },
                    "indexes": { "by_t": { "kind": "value", "fields": ["t"] } }
                }
            }
        }))
        .unwrap();
        let (compiled, _) = eng.set_schema(&raw_schema).unwrap();
        let ops: Vec<WireOp> = (0..5)
            .map(|i| WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("d{i}")),
                fields: vec![("t".into(), CanonicalValue::String(format!("v{i}")))],
            })
            .collect();
        eng.execute_batch(&ops).unwrap();
        let idx_id = compiled.indexes[0].id;
        let txnid_before = eng.store.last_txnid().unwrap();
        eng.swap_index_tree_chunked(
            idx_id,
            0,
            |_tx, _sc, _dbs, _def, _db| Ok(()),
            |_tx, _sc, _dbs, _def, _db, _keys| Ok(()),
            |_tx, _dbs, _id| Ok(()),
        )
        .unwrap();
        let txnid_after = eng.store.last_txnid().unwrap();
        assert_eq!(
            txnid_after - txnid_before,
            1,
            "chunk_size == 0 must execute swap_index_tree_chunked in a single transaction",
        );
    }

    #[test]
    fn scan_type_keys_in_range_merges_and_deduplicates_live_and_trashed() {
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
        let dbs = eng.dbs();
        let tid = TypeId(7);

        // Write interleaved live and trashed entries, including an overlapping key (`20`)
        // present in both partitions followed by higher keys so deduplication and both cursor
        // advances (`i += 1`, `j += 1`) are exercised directly.
        {
            let mut w = eng.store.begin_write().unwrap();
            for ek in [10u64, 20, 40] {
                w.put(dbs.adj, &type_membership_key(tid, EntityKey(ek), false), &[]).unwrap();
            }
            for ek in [5u64, 20, 30, 50] {
                w.put(dbs.adj, &type_membership_key(tid, EntityKey(ek), true), &[]).unwrap();
            }
            w.commit().unwrap();
        }

        let ro = eng.store.begin_read().unwrap();
        let merged = scan_type_keys_in_range(&ro, &dbs, tid, None, None, 10).unwrap();
        assert_eq!(
            merged,
            vec![EntityKey(5), EntityKey(10), EntityKey(20), EntityKey(30), EntityKey(40), EntityKey(50)]
        );

        // Also exercise bounded limit and `after_exclusive` / `max_inclusive`.
        let sliced = scan_type_keys_in_range(&ro, &dbs, tid, Some(EntityKey(10)), Some(EntityKey(40)), 3).unwrap();
        assert_eq!(sliced, vec![EntityKey(20), EntityKey(30), EntityKey(40)]);
    }

    #[test]
    fn count_type_keys_handles_boundary_type_ids_and_adjacent_tags() {
        /// Thin `KvRead` wrapper that implements `count_in` via exact range scan.
        struct CountedRead<R>(R);

        impl<R: KvRead> KvRead for CountedRead<R> {
            type Cursor<'c>
                = R::Cursor<'c>
            where
                Self: 'c;

            fn get(
                &self,
                db: SubDbHandle,
                key: &[u8],
            ) -> std::result::Result<Option<std::borrow::Cow<'_, [u8]>>, StorageError> {
                self.0.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.0.cursor(db)
            }
            fn txnid(&self) -> u64 {
                self.0.txnid()
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.0.entries(db)
            }
            fn open_subdb_existing(
                &self,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.0.open_subdb_existing(name, flags)
            }
            fn count_in(
                &self,
                db: SubDbHandle,
                lower: std::ops::Bound<&[u8]>,
                upper: std::ops::Bound<&[u8]>,
            ) -> std::result::Result<Option<u64>, StorageError> {
                let mut cur = self.0.cursor(db)?;
                let mut entry = match lower {
                    std::ops::Bound::Unbounded => cur.first()?,
                    std::ops::Bound::Included(k) => cur.seek_ge(k)?,
                    std::ops::Bound::Excluded(k) => {
                        let e = cur.seek_ge(k)?;
                        if e.as_ref().is_some_and(|(ek, _)| ek.as_ref() == k) { cur.next()? } else { e }
                    }
                };
                let mut n = 0u64;
                while let Some((k, _)) = entry {
                    let in_hi = match upper {
                        std::ops::Bound::Unbounded => true,
                        std::ops::Bound::Included(hi) => k.as_ref() <= hi,
                        std::ops::Bound::Excluded(hi) => k.as_ref() < hi,
                    };
                    if !in_hi {
                        break;
                    }
                    n += 1;
                    entry = cur.next()?;
                }
                Ok(Some(n))
            }
        }

        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
        let dbs = eng.dbs();
        let tid_min = TypeId(0);
        let tid_max = TypeId(u16::MAX);
        let tid_empty = TypeId(42);
        let tid_trashed_only = TypeId(99);

        {
            let mut w = eng.store.begin_write().unwrap();
            // TypeId(0): 2 live, 1 trashed.
            w.put(dbs.adj, &type_membership_key(tid_min, EntityKey(1), false), &[]).unwrap();
            w.put(dbs.adj, &type_membership_key(tid_min, EntityKey(2), false), &[]).unwrap();
            w.put(dbs.adj, &type_membership_key(tid_min, EntityKey(3), true), &[]).unwrap();
            // TypeId(u16::MAX): 3 live, 2 trashed (tests `checked_add(1) == None` upper bound `[tag + 1]`).
            for ek in [10u64, 11, 12] {
                w.put(dbs.adj, &type_membership_key(tid_max, EntityKey(ek), false), &[]).unwrap();
            }
            for ek in [20u64, 21] {
                w.put(dbs.adj, &type_membership_key(tid_max, EntityKey(ek), true), &[]).unwrap();
            }
            // Trashed-only type: 0 live, 2 trashed.
            w.put(dbs.adj, &type_membership_key(tid_trashed_only, EntityKey(30), true), &[]).unwrap();
            w.put(dbs.adj, &type_membership_key(tid_trashed_only, EntityKey(31), true), &[]).unwrap();
            // Sentinel key at tag `TAG_TYPE_TRASHED + 1` to ensure TypeId(u16::MAX) trashed bound stops cleanly.
            w.put(dbs.adj, &[TAG_TYPE_TRASHED + 1, 0, 0], &[]).unwrap();
            w.commit().unwrap();
        }

        let ro = CountedRead(eng.store.begin_read().unwrap());
        assert_eq!(count_type_keys(&ro, &dbs, tid_min, false).unwrap(), Some(2));
        assert_eq!(count_type_keys(&ro, &dbs, tid_min, true).unwrap(), Some(3));
        assert_eq!(count_type_keys(&ro, &dbs, tid_max, false).unwrap(), Some(3));
        assert_eq!(count_type_keys(&ro, &dbs, tid_max, true).unwrap(), Some(5));
        assert_eq!(count_type_keys(&ro, &dbs, tid_empty, false).unwrap(), Some(0));
        assert_eq!(count_type_keys(&ro, &dbs, tid_empty, true).unwrap(), Some(0));
        assert_eq!(count_type_keys(&ro, &dbs, tid_trashed_only, false).unwrap(), Some(0));
        assert_eq!(count_type_keys(&ro, &dbs, tid_trashed_only, true).unwrap(), Some(2));

        // Kill mutant `merged.len() < limit` -> `<=` in `scan_type_keys_in_range`.
        assert_eq!(
            scan_type_keys_in_range(&ro, &dbs, tid_min, None, None, 2).unwrap(),
            vec![EntityKey(1), EntityKey(2)]
        );
        assert_eq!(
            scan_type_keys_in_range(&ro, &dbs, tid_max, None, None, 4).unwrap(),
            vec![EntityKey(10), EntityKey(11), EntityKey(12), EntityKey(20)]
        );
        drop(ro);

        // Kill mutants on `was_trashed != is_trashed` (`true` and `false`) in `apply_entity_trash_state`.
        struct WriteCountTxn<'a, W> {
            inner: &'a mut W,
            puts: usize,
            dels: usize,
        }
        impl<W: KvRead> KvRead for WriteCountTxn<'_, W> {
            type Cursor<'a>
                = W::Cursor<'a>
            where
                Self: 'a;
            fn get(
                &self,
                db: SubDbHandle,
                key: &[u8],
            ) -> std::result::Result<Option<elmdb_storage::KvBytes<'_>>, StorageError> {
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
        impl<W: KvMut> KvMut for WriteCountTxn<'_, W> {
            fn open_subdb(&mut self, name: &str, flags: DbFlags) -> std::result::Result<SubDbHandle, StorageError> {
                self.inner.open_subdb(name, flags)
            }
            fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<(), StorageError> {
                self.puts += 1;
                self.inner.put(db, key, val)
            }
            fn put_no_overwrite(
                &mut self,
                db: SubDbHandle,
                key: &[u8],
                val: &[u8],
            ) -> std::result::Result<bool, StorageError> {
                self.puts += 1;
                self.inner.put_no_overwrite(db, key, val)
            }
            fn del(&mut self, db: SubDbHandle, key: &[u8]) -> std::result::Result<bool, StorageError> {
                self.dels += 1;
                self.inner.del(db, key)
            }
            fn truncate(&mut self, db: SubDbHandle) -> std::result::Result<(), StorageError> {
                self.inner.truncate(db)
            }
        }

        let mut w = eng.store.begin_write().unwrap();
        let mut cw = WriteCountTxn { inner: &mut w, puts: 0, dels: 0 };
        let mut row = PackedRow {
            header: RowHeader::new(TypeId(7), 0, "e100".into(), 1, 1, 1, 0),
            fields: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        apply_entity_trash_state(
            &mut cw,
            &dbs,
            TypeId(7),
            EntityKey(100),
            TrashTransition::Create { row: &mut row, trashed: false },
        )
        .unwrap();
        assert_eq!((cw.puts, cw.dels), (1, 0), "create live writes 1 key");
        assert!(!row.header.is_trashed());

        cw.puts = 0;
        cw.dels = 0;
        apply_entity_trash_state(
            &mut cw,
            &dbs,
            TypeId(7),
            EntityKey(100),
            TrashTransition::StampUnchanged { row: &mut row, trashed: false },
        )
        .unwrap();
        assert_eq!((cw.puts, cw.dels), (0, 0), "unchanged trash state must not rewrite membership key");

        cw.puts = 0;
        cw.dels = 0;
        apply_entity_trash_state(&mut cw, &dbs, TypeId(7), EntityKey(100), TrashTransition::Trash { row: &mut row })
            .unwrap();
        assert_eq!((cw.puts, cw.dels), (1, 1), "live -> trashed must delete old key and insert new key");
        assert!(row.header.is_trashed());
        assert!(cw.get(dbs.adj, &type_membership_key(TypeId(7), EntityKey(100), false)).unwrap().is_none());
        assert!(cw.get(dbs.adj, &type_membership_key(TypeId(7), EntityKey(100), true)).unwrap().is_some());

        cw.puts = 0;
        cw.dels = 0;
        apply_entity_trash_state(&mut cw, &dbs, TypeId(7), EntityKey(100), TrashTransition::Restore { row: &mut row })
            .unwrap();
        assert_eq!((cw.puts, cw.dels), (1, 1), "trashed -> live must delete old key and insert new key");
        assert!(!row.header.is_trashed());
        assert!(cw.get(dbs.adj, &type_membership_key(TypeId(7), EntityKey(100), false)).unwrap().is_some());
        assert!(cw.get(dbs.adj, &type_membership_key(TypeId(7), EntityKey(100), true)).unwrap().is_none());

        cw.puts = 0;
        cw.dels = 0;
        apply_entity_trash_state(
            &mut cw,
            &dbs,
            TypeId(7),
            EntityKey(100),
            TrashTransition::Destroy { was_trashed: false },
        )
        .unwrap();
        assert_eq!((cw.puts, cw.dels), (0, 1), "destroy live must delete membership key");
        w.commit().unwrap();
    }

    #[test]
    fn resolve_ext_id_returns_exact_id_and_none_when_missing() {
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
        let mut raw = RawSchema::default();
        raw.types.insert("Doc".into(), RawType::default());
        eng.set_schema(&raw).unwrap();
        let outcome = eng
            .execute_batch(&[WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("doc-exact-42".into()),
                fields: vec![],
            }])
            .unwrap();
        let ek = eng.get_row(&outcome.created_ids[0]).unwrap().expect("created row").key;
        assert_eq!(eng.resolve_ext_id(ek).unwrap().as_deref(), Some("doc-exact-42"));
        assert_eq!(eng.resolve_ext_id(EntityKey(u64::MAX - 1)).unwrap(), None);
    }

    #[test]
    fn with_read_pinned_caches_verified_seq_for_nonzero_txnid() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        /// `KvStore` wrapper over `SimKvStore` counting `get()` calls on a watched `SubDbHandle` (`dbs.meta`).
        #[derive(Clone)]
        struct MetaSpyStore {
            inner: SimKvStore,
            meta_gets: Arc<AtomicUsize>,
            watched_db: Arc<std::sync::Mutex<Option<SubDbHandle>>>,
        }

        struct SpyRoTxn<'a> {
            inner: <SimKvStore as KvStore>::RoTxn<'a>,
            meta_gets: Arc<AtomicUsize>,
            watched_db: Option<SubDbHandle>,
        }

        impl<'a> KvRead for SpyRoTxn<'a> {
            type Cursor<'c>
                = <<SimKvStore as KvStore>::RoTxn<'a> as KvRead>::Cursor<'c>
            where
                Self: 'c;
            fn get(
                &self,
                db: SubDbHandle,
                key: &[u8],
            ) -> std::result::Result<Option<std::borrow::Cow<'_, [u8]>>, StorageError> {
                if self.watched_db == Some(db) {
                    self.meta_gets.fetch_add(1, AtomicOrdering::Relaxed);
                }
                self.inner.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.inner.cursor(db)
            }
            fn txnid(&self) -> u64 {
                self.inner.txnid()
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.inner.entries(db)
            }
            fn open_subdb_existing(
                &self,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_existing(name, flags)
            }
        }

        impl KvStore for MetaSpyStore {
            type RoTxn<'a>
                = SpyRoTxn<'a>
            where
                Self: 'a;
            type DirectRoTxn<'a>
                = SpyRoTxn<'a>
            where
                Self: 'a;
            type RwTxn = <SimKvStore as KvStore>::RwTxn;

            fn begin_read(&self) -> std::result::Result<Self::RoTxn<'_>, StorageError> {
                let watched_db = *self.watched_db.lock().unwrap();
                Ok(SpyRoTxn { inner: self.inner.begin_read()?, meta_gets: Arc::clone(&self.meta_gets), watched_db })
            }
            fn with_read<R, E, F>(&self, f: F) -> std::result::Result<R, E>
            where
                E: From<StorageError>,
                F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> std::result::Result<R, E>,
            {
                let ro = self.begin_read()?;
                f(&ro)
            }
            fn begin_write(&self) -> std::result::Result<Self::RwTxn, StorageError> {
                self.inner.begin_write()
            }
            fn open_subdb_ro(
                &self,
                txn: &Self::RoTxn<'_>,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_ro(&txn.inner, name, flags)
            }
            fn sync(&self) -> std::result::Result<(), StorageError> {
                self.inner.sync()
            }
            fn lock_scope_id(&self) -> LockScopeId {
                self.inner.lock_scope_id()
            }
            fn last_txnid(&self) -> std::result::Result<u64, StorageError> {
                self.inner.last_txnid()
            }
            fn page_size(&self) -> usize {
                self.inner.page_size()
            }
        }

        let meta_gets = Arc::new(AtomicUsize::new(0));
        let watched_db = Arc::new(std::sync::Mutex::new(None));
        let store = MetaSpyStore {
            inner: SimKvStore::new(SimKvConfig::default()),
            meta_gets: Arc::clone(&meta_gets),
            watched_db: Arc::clone(&watched_db),
        };
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
        let mut raw = RawSchema::default();
        raw.types.insert("Doc".into(), RawType::default());
        eng.set_schema(&raw).unwrap();
        // Now txnid > 0; start watching `dbs.meta`.
        *watched_db.lock().unwrap() = Some(eng.dbs().meta);
        meta_gets.store(0, AtomicOrdering::Relaxed);

        // First read at this txnid verifies `schema_epoch` (1 meta get) and caches `verified_seq`.
        let txnid1 = eng.with_read_pinned(|ro, _| Ok(ro.txnid())).unwrap();
        assert!(txnid1 > 0);
        assert_eq!(meta_gets.load(AtomicOrdering::Relaxed), 1, "first read must verify schema_epoch once");

        // Second read at the SAME txnid must hit `verified_seq` fast path with ZERO meta gets!
        let txnid2 = eng.with_read_pinned(|ro, _| Ok(ro.txnid())).unwrap();
        assert_eq!(txnid2, txnid1);
        assert_eq!(
            meta_gets.load(AtomicOrdering::Relaxed),
            1,
            "second read at same txnid must hit verified_seq cache with 0 additional meta gets"
        );
    }

    #[test]
    fn engine_counters_and_relation_readers() {
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
        let mut raw = RawSchema::default();
        raw.types.insert("Node".into(), RawType::default());
        raw.relations.insert(
            "LINKS".into(),
            crate::catalog::RawRelation {
                endpoints: vec![crate::catalog::RawEndpoint { source: "Node".into(), target: "Node".into() }],
                ..Default::default()
            },
        );
        eng.set_schema(&raw).unwrap();

        assert_eq!(eng.next_counter("seq").unwrap(), 1);
        assert_eq!(eng.next_counter("seq").unwrap(), 2);
        assert_eq!(eng.get_counter("seq").unwrap(), 2);
        let listed = eng.list_counters().unwrap();
        assert_eq!(listed.get("seq"), Some(&2));

        eng.execute_batch(&[
            WireOp::Create { type_name: "Node".into(), external_id: Some("a".into()), fields: vec![] },
            WireOp::Create { type_name: "Node".into(), external_id: Some("b".into()), fields: vec![] },
            WireOp::Link {
                rel_kind: "LINKS".into(),
                source: EntityTarget::ExternalId("a".into()),
                target: EntityTarget::ExternalId("b".into()),
                weight: None,
                info: None,
            },
        ])
        .unwrap();
        let out = eng.relations_out("a", Some("LINKS")).unwrap();
        assert_eq!(out.len(), 1);
        let inc = eng.relations_in("b", Some("LINKS")).unwrap();
        assert_eq!(inc.len(), 1);
    }

    #[test]
    fn stage1c2_commit_log_prev_seq_chain_trash_flags_preservation_and_unlink_archived_rel() {
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store, SimClock::new(1_000)).unwrap();
        let mut raw = RawSchema::default();
        raw.types.insert(
            "Doc".into(),
            RawType {
                fields: BTreeMap::from([(
                    "blob".into(),
                    RawField { kind: RawFieldKind::Bytes, optional: true, nullable: false },
                )]),
                additional_fields: true,
                ..Default::default()
            },
        );
        raw.types.insert(
            "Other".into(),
            RawType {
                fields: BTreeMap::from([(
                    "name".into(),
                    RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                )]),
                ..Default::default()
            },
        );
        raw.relations.insert("REL".into(), crate::RawRelation::default());
        eng.set_schema(&raw).unwrap();

        // 1. P1.5: Trash & Restore preserve `FLAG_HAS_BLOBS` and `FLAG_HAS_EXTRA` in `EntityDelta.after`!
        let big = vec![0x42u8; 8 * 1024];
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some("d1".into()),
                fields: vec![
                    ("blob".into(), CanonicalValue::Bytes(big)),
                    ("extra_k".into(), CanonicalValue::String("extra_v".into())),
                ],
            },
            WireOp::Create { type_name: "Doc".into(), external_id: Some("d2".into()), fields: vec![] },
            WireOp::Create { type_name: "Other".into(), external_id: Some("o1".into()), fields: vec![] },
            WireOp::Link {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: "REL".into(),
                target: EntityTarget::ExternalId("d2".into()),
                weight: None,
                info: None,
            },
            WireOp::Link {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: "REL".into(),
                target: EntityTarget::ExternalId("o1".into()),
                weight: None,
                info: None,
            },
        ])
        .unwrap();

        let trash_out = eng.execute_batch(&[WireOp::Trash { target: EntityTarget::ExternalId("d1".into()) }]).unwrap();
        let after_trash = trash_out.summary.as_ref().unwrap().entity_deltas[0].after.as_ref().unwrap();
        assert!(after_trash.header.is_trashed());
        assert!(after_trash.header.has_blobs(), "Trash delta must preserve FLAG_HAS_BLOBS");
        assert!(after_trash.header.has_extra(), "Trash delta must preserve FLAG_HAS_EXTRA");

        // 2. H10: Unlink validates in the same order as Link: missing target returns `EntityNotFound`
        // even when `src` is trashed (matching `oracle_state_machine.rs`), and trashed src/dst return `EntityTrashed`.
        let unlink_missing_dst_err = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: Some("REL".into()),
                target: Some(EntityTarget::ExternalId("no-such-entity".into())),
            }])
            .unwrap_err();
        assert_eq!(unlink_missing_dst_err.code, ErrorCode::EntityNotFound);

        let unlink_src_err = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: Some("REL".into()),
                target: Some(EntityTarget::ExternalId("d2".into())),
            }])
            .unwrap_err();
        assert_eq!(unlink_src_err.code, ErrorCode::EntityTrashed);

        // Restore d1 (also verifying non-trash flags survive Restore), add a live edge d1 -> d3 to
        // verify wildcard Unlink atomicity & live-edge deletion, and trash d2 to test trashed target.
        let restore_out =
            eng.execute_batch(&[WireOp::Restore { target: EntityTarget::ExternalId("d1".into()) }]).unwrap();
        let after_restore = restore_out.summary.as_ref().unwrap().entity_deltas[0].after.as_ref().unwrap();
        assert!(!after_restore.header.is_trashed());
        assert!(after_restore.header.has_blobs(), "Restore delta must preserve FLAG_HAS_BLOBS");
        assert!(after_restore.header.has_extra(), "Restore delta must preserve FLAG_HAS_EXTRA");

        eng.execute_batch(&[
            WireOp::Create { type_name: "Doc".into(), external_id: Some("d3".into()), fields: vec![] },
            WireOp::Create { type_name: "Doc".into(), external_id: Some("d4".into()), fields: vec![] },
            WireOp::Link {
                source: EntityTarget::ExternalId("d3".into()),
                rel_kind: "REL".into(),
                target: EntityTarget::ExternalId("d4".into()),
                weight: None,
                info: None,
            },
            WireOp::Trash { target: EntityTarget::ExternalId("d2".into()) },
        ])
        .unwrap();
        // Wildcard Unlink on live edge d3 -> d4 succeeds.
        eng.execute_batch(&[WireOp::Unlink {
            source: EntityTarget::ExternalId("d3".into()),
            rel_kind: None,
            target: None,
        }])
        .unwrap();
        assert!(eng.relations_out("d3", None).unwrap().is_empty());

        let unlink_dst_err = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: Some("REL".into()),
                target: Some(EntityTarget::ExternalId("d2".into())),
            }])
            .unwrap_err();
        assert_eq!(unlink_dst_err.code, ErrorCode::EntityTrashed);
        // Wildcard Unlink (`target: None`) against trashed d2 must also reject atomically without deleting d1 -> o1.
        let unlink_wildcard_trashed = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: Some("REL".into()),
                target: None,
            }])
            .unwrap_err();
        assert_eq!(unlink_wildcard_trashed.code, ErrorCode::EntityTrashed);
        assert_eq!(eng.relations_out("d1", None).unwrap().len(), 2);

        // Restore d2 so d1's remaining invalid edge is archived `Other` (`o1`), testing wildcard TypeArchived too.
        eng.execute_batch(&[WireOp::Restore { target: EntityTarget::ExternalId("d2".into()) }]).unwrap();
        let mut raw_arch_other = raw.clone();
        raw_arch_other.types.remove("Other");
        eng.set_schema(&raw_arch_other).unwrap();
        let unlink_arch_dst = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: Some("REL".into()),
                target: Some(EntityTarget::ExternalId("o1".into())),
            }])
            .unwrap_err();
        assert_eq!(unlink_arch_dst.code, ErrorCode::TypeArchived);
        let unlink_wildcard_arch_dst = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: Some("REL".into()),
                target: None,
            }])
            .unwrap_err();
        assert_eq!(unlink_wildcard_arch_dst.code, ErrorCode::TypeArchived);
        assert_eq!(eng.relations_out("d1", None).unwrap().len(), 2);

        // Archive `REL`: `relations_out("d1", Some("REL"))` must agree with `relations_out("d1", None)`
        // and wildcard Unlink (`rel_kind: None`) must reject archived relations atomically!
        let mut raw_arch_rel = raw_arch_other.clone();
        raw_arch_rel.relations.remove("REL");
        eng.set_schema(&raw_arch_rel).unwrap();
        assert_eq!(eng.relations_out("d1", None).unwrap().len(), 2);
        assert_eq!(eng.relations_out("d1", Some("REL")).unwrap().len(), 2);
        let unlink_wildcard_arch_rel = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("d1".into()),
                rel_kind: None,
                target: None,
            }])
            .unwrap_err();
        assert_eq!(unlink_wildcard_arch_rel.code, ErrorCode::UnknownRelation);
        assert_eq!(eng.relations_out("d1", None).unwrap().len(), 2);

        // 3. Journal-derived `read_cross_proc_catchup_snapshot` & `read_commit_summaries_since`:
        //    - Schema change in window fails strictly safe (`None`)
        //    - `since_seq == tip` AND `since_seq > tip` both return `Some([])`
        //    - Pure data commits (create, patch, trash, restore, ref, link, counter skip, destroy)
        //      decode exact types/rel_kinds/entities; `cursor_env/` & `feed_deleted_through` allowed
        //    - `maintains`, `has_broad_change`, non-`commit_seq` entity write, `tip != pending.last()`,
        //      and patched-then-destroyed entity all fail strictly safe (`None`)
        //    - Exact `CROSS_PROC_ENTITY_CAP` boundary (64 -> Some, 65 -> None)
        //    - `resolve_schema_for_tracked_txn` returns exact `needs_publish` across epochs
        let (_, _, tip_after_schema, across_schema) = eng.read_cross_proc_catchup_snapshot(0).unwrap();
        assert!(across_schema.is_none(), "schema change in window must fail safe to None");
        let (_, _, tip_noop, empty_tail) = eng.read_cross_proc_catchup_snapshot(tip_after_schema).unwrap();
        assert_eq!(tip_noop, tip_after_schema);
        assert_eq!(empty_tail.unwrap().len(), 0);
        assert_eq!(eng.read_commit_summaries_since(tip_after_schema + 10).unwrap().unwrap().len(), 0);

        let store_j = SimKvStore::new(SimKvConfig::default());
        let eng_j = Engine::open(store_j.clone(), SimClock::new(1_500)).unwrap();
        let mut raw_ref = raw.clone();
        raw_ref.types.get_mut("Doc").unwrap().fields.insert(
            "parent".into(),
            RawField {
                kind: RawFieldKind::Ref { to: vec!["Doc".into()], on_delete: OnDeletePolicy::Restrict },
                optional: true,
                nullable: true,
            },
        );
        let sc_j = eng_j.set_schema(&raw_ref).unwrap().0;
        let doc_tid = sc_j.type_by_name("Doc").unwrap().id;
        let rel_kid = sc_j.relation_by_name("REL").unwrap().id;
        let base_seq = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();

        let c1 = eng_j
            .execute_batch(&[
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("j1".into()),
                    fields: vec![("title".into(), CanonicalValue::String("one".into()))],
                },
                WireOp::Create {
                    type_name: "Doc".into(),
                    external_id: Some("j2".into()),
                    fields: vec![
                        ("title".into(), CanonicalValue::String("two".into())),
                        ("parent".into(), CanonicalValue::String("j1".into())),
                    ],
                },
            ])
            .unwrap()
            .commit_seq;
        // Pure counter commit between data commits must be skipped cleanly without breaking chain!
        eng_j.next_counter("seq_counter").unwrap();
        let c2 = eng_j
            .execute_batch(&[WireOp::Patch {
                target: EntityTarget::ExternalId("j1".into()),
                fields: vec![("title".into(), CanonicalValue::String("one-v2".into()))],
            }])
            .unwrap()
            .commit_seq;
        let c3 = eng_j
            .execute_batch(&[WireOp::Link {
                source: EntityTarget::ExternalId("j1".into()),
                rel_kind: "REL".into(),
                target: EntityTarget::ExternalId("j2".into()),
                weight: Some(1.0f64.to_bits()),
                info: None,
            }])
            .unwrap()
            .commit_seq;
        let c_trash =
            eng_j.execute_batch(&[WireOp::Trash { target: EntityTarget::ExternalId("j2".into()) }]).unwrap().commit_seq;
        let c_restore = eng_j
            .execute_batch(&[WireOp::Restore { target: EntityTarget::ExternalId("j2".into()) }])
            .unwrap()
            .commit_seq;

        let (_, _, got_tip, summaries_opt) = eng_j.read_cross_proc_catchup_snapshot(base_seq).unwrap();
        assert_eq!(got_tip, c_restore);
        let summaries = summaries_opt.expect("journal-derived summaries must succeed");
        assert_eq!(summaries.len(), 5);
        assert_eq!(summaries[0].seq, c1);
        assert_eq!(summaries[0].prev_seq, base_seq);
        assert_eq!(summaries[0].touched_types, vec![doc_tid]);
        assert_eq!(summaries[0].touched_entities.as_ref().map(Vec::len), Some(2));
        assert_eq!(summaries[1].seq, c2);
        assert_eq!(summaries[1].prev_seq, c1);
        assert_eq!(summaries[1].touched_types, vec![doc_tid], "Patch must resolve TypeId via entity header");
        assert_eq!(summaries[1].touched_entities.as_ref().map(Vec::len), Some(1));
        assert_eq!(summaries[2].seq, c3);
        assert_eq!(summaries[2].prev_seq, c2);
        assert_eq!(summaries[2].touched_rel_kinds, vec![rel_kid]);
        assert_eq!(summaries[3].seq, c_trash);
        assert_eq!(summaries[3].touched_types, vec![doc_tid]);
        assert_eq!(summaries[4].seq, c_restore);
        assert_eq!(summaries[4].touched_types, vec![doc_tid]);
        // `read_commit_summaries_since` returns the exact same summaries.
        assert_eq!(eng_j.read_commit_summaries_since(base_seq).unwrap(), Some(summaries));

        // Cursor/feed housekeeping metadata keys (`cursor_env/` & `feed_deleted_through`) do NOT fail safe.
        let before_meta_hk = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        {
            let mut w = store_j.begin_write().unwrap();
            let next_s = w.commit_seq_override().unwrap();
            w.put(eng_j.dbs().meta, b"cursor_env/proj1", b"v").unwrap();
            w.put(eng_j.dbs().meta, META_COMMIT_SEQ_KEY, &next_s.to_le_bytes()).unwrap();
            w.commit().unwrap();
        }
        {
            let mut w = store_j.begin_write().unwrap();
            let next_s = w.commit_seq_override().unwrap();
            w.put(eng_j.dbs().meta, b"feed_deleted_through", &next_s.to_be_bytes()).unwrap();
            w.put(eng_j.dbs().meta, META_COMMIT_SEQ_KEY, &next_s.to_le_bytes()).unwrap();
            w.commit().unwrap();
        }
        assert_eq!(eng_j.read_commit_summaries_since(before_meta_hk).unwrap().unwrap().len(), 2);

        // Exact `CROSS_PROC_ENTITY_CAP` boundary: 64 entities -> `Some(64)`, 65 entities -> `None`.
        let before_64 = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        let ops_64: Vec<WireOp> = (0..CROSS_PROC_ENTITY_CAP)
            .map(|i| WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("cap64-{i}")),
                fields: vec![("title".into(), CanonicalValue::String("x".into()))],
            })
            .collect();
        eng_j.execute_batch(&ops_64).unwrap();
        let s64 = eng_j.read_commit_summaries_since(before_64).unwrap().unwrap();
        assert_eq!(s64[0].touched_entities.as_ref().map(Vec::len), Some(CROSS_PROC_ENTITY_CAP));

        let before_65 = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        let ops_65: Vec<WireOp> = (0..=CROSS_PROC_ENTITY_CAP)
            .map(|i| WireOp::Create {
                type_name: "Doc".into(),
                external_id: Some(format!("cap65-{i}")),
                fields: vec![("title".into(), CanonicalValue::String("x".into()))],
            })
            .collect();
        eng_j.execute_batch(&ops_65).unwrap();
        let s65 = eng_j.read_commit_summaries_since(before_65).unwrap().unwrap();
        assert!(s65[0].touched_entities.is_none());

        // Destroying `j1` AFTER `c2` patched it: catching up from `c1` cannot resolve `c2`'s
        // destroyed entity header -> MUST fail strictly safe (`None`)!
        eng_j
            .execute_batch(&[WireOp::Patch {
                target: EntityTarget::ExternalId("j2".into()),
                fields: vec![("parent".into(), CanonicalValue::Null)],
            }])
            .unwrap();
        let _c4 = eng_j
            .execute_batch(&[WireOp::Destroy { target: EntityTarget::ExternalId("j1".into()) }])
            .unwrap()
            .commit_seq;
        let (_, _, _, after_destroy) = eng_j.read_cross_proc_catchup_snapshot(c1).unwrap();
        assert!(after_destroy.is_none(), "patched-then-destroyed entity must fail safe to None");

        // Destroying `j2` directly (without an intervening Patch) learns `TypeId` from `adj[TAG_TYPE_LIVE]`!
        let before_d2 = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        let c5 = eng_j
            .execute_batch(&[WireOp::Destroy { target: EntityTarget::ExternalId("j2".into()) }])
            .unwrap()
            .commit_seq;
        let (_, _, _, d2_sums) = eng_j.read_cross_proc_catchup_snapshot(before_d2).unwrap();
        let d2_sums = d2_sums.expect("direct Destroy resolves TypeId from deleted adj key");
        assert_eq!(d2_sums.len(), 1);
        assert_eq!(d2_sums[0].seq, c5);
        assert_eq!(d2_sums[0].touched_types, vec![doc_tid]);

        // Pure `maintains` commit, pure `has_broad_change` commit, raw `entities` write without
        // `meta["commit_seq"]`, and `tip_seq != pending.last()` MUST each fail safe (`None`).
        let before_maint_only = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        {
            let mut w = store_j.begin_write().unwrap();
            let next_s = w.commit_seq_override().unwrap();
            w.mark_maintains().unwrap();
            w.put(eng_j.dbs().meta, META_COMMIT_SEQ_KEY, &next_s.to_le_bytes()).unwrap();
            w.commit().unwrap();
        }
        assert!(eng_j.read_commit_summaries_since(before_maint_only).unwrap().is_none());

        let before_broad_only = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        {
            let mut w = store_j.begin_write().unwrap();
            let next_s = w.commit_seq_override().unwrap();
            w.put(eng_j.dbs().embeddings, b"e1", b"v").unwrap();
            w.put(eng_j.dbs().meta, META_COMMIT_SEQ_KEY, &next_s.to_le_bytes()).unwrap();
            w.commit().unwrap();
        }
        assert!(eng_j.read_commit_summaries_since(before_broad_only).unwrap().is_none());

        let before_no_cseq = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        {
            let mut w = store_j.begin_write().unwrap();
            w.put(eng_j.dbs().adj, &type_membership_key(doc_tid, EntityKey(999), false), b"").unwrap();
            w.commit().unwrap();
        }
        {
            let mut w = store_j.begin_write().unwrap();
            let next_s = w.commit_seq_override().unwrap();
            w.put(eng_j.dbs().meta, META_COMMIT_SEQ_KEY, &next_s.to_le_bytes()).unwrap();
            w.commit().unwrap();
        }
        assert!(eng_j.read_commit_summaries_since(before_no_cseq).unwrap().is_none());

        let before_no_cseq_rel = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        {
            let mut w = store_j.begin_write().unwrap();
            w.put(eng_j.dbs().adj, &adj_by_kind_key(rel_kid, RelKey(999)), b"").unwrap();
            w.commit().unwrap();
        }
        {
            let mut w = store_j.begin_write().unwrap();
            let next_s = w.commit_seq_override().unwrap();
            w.put(eng_j.dbs().meta, META_COMMIT_SEQ_KEY, &next_s.to_le_bytes()).unwrap();
            w.commit().unwrap();
        }
        assert!(eng_j.read_commit_summaries_since(before_no_cseq_rel).unwrap().is_none());

        let before_bad_tip = eng_j.with_read_pinned(|ro, _| read_commit_seq(ro, &eng_j.dbs())).unwrap();
        {
            let mut w = store_j.begin_write().unwrap();
            w.put(eng_j.dbs().meta, META_COMMIT_SEQ_KEY, &(before_bad_tip + 999).to_le_bytes()).unwrap();
            w.commit().unwrap();
        }
        assert!(eng_j.read_commit_summaries_since(before_bad_tip).unwrap().is_none());

        // `resolve_schema_for_tracked_txn` across equal, newer (needs_publish = true), and older disk epochs!
        let ro_eq = store_j.begin_read().unwrap();
        let (sc_eq, pub_eq) = eng_j.resolve_schema_for_tracked_txn(&ro_eq).unwrap();
        assert_eq!(sc_eq.epoch, sc_j.epoch);
        assert!(!pub_eq);
        drop(ro_eq);

        let eng_j2 = Engine::open(store_j.clone(), SimClock::new(1_600)).unwrap();
        let sc_newer = eng_j2.rename_field("Doc", "parent", "owner").unwrap();
        let ro_newer = store_j.begin_read().unwrap();
        let (sc_seen_new, pub_new) = eng_j.resolve_schema_for_tracked_txn(&ro_newer).unwrap();
        assert_eq!(sc_seen_new.epoch, sc_newer.epoch);
        assert!(pub_new, "newer disk epoch must report needs_publish = true");
        eng_j.publish_schema_monotonic(sc_seen_new);
        drop(ro_newer);

        let ro_old_snap = store_j.begin_read().unwrap();
        let _sc_newest = eng_j.rename_field("Doc", "owner", "leader").unwrap();
        let (sc_seen_old, pub_old) = eng_j.resolve_schema_for_tracked_txn(&ro_old_snap).unwrap();
        assert_eq!(sc_seen_old.epoch, sc_newer.epoch);
        assert!(!pub_old, "historical disk epoch must report needs_publish = false");
        drop(ro_old_snap);

        // 4. Verify `restore_loaded_entities` (`TrashTransition::Create` / `StampUnchanged`) in `--lib` tests.
        let store2 = SimKvStore::new(SimKvConfig::default());
        let eng2 = Engine::open(store2, SimClock::new(2_000)).unwrap();
        eng2.set_schema(&raw).unwrap();
        eng2.restore_loaded_entities(
            &[
                LoadedEntitySpec {
                    key: EntityKey(1),
                    id: "live-1".into(),
                    type_name: "Doc".into(),
                    trashed: false,
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    trashed_at_ms: 0,
                    fields: vec![],
                    extra: BTreeMap::new(),
                },
                LoadedEntitySpec {
                    key: EntityKey(2),
                    id: "trashed-1".into(),
                    type_name: "Doc".into(),
                    trashed: true,
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    trashed_at_ms: 150,
                    fields: vec![],
                    extra: BTreeMap::new(),
                },
            ],
            2,
        )
        .unwrap();
        let live_row = eng2.get_row("live-1").unwrap().expect("live-1 must be restored");
        assert!(!live_row.trashed);
        let trashed_row = eng2.get_row("trashed-1").unwrap().expect("trashed-1 must be restored");
        assert!(trashed_row.trashed);
        let (ro2, sc2) = eng2.begin_read_pinned().unwrap();
        assert!(check_primary_integrity(&ro2, &sc2, &eng2.dbs(), 16).unwrap().is_empty());
    }

    #[test]
    fn stage1c2b_primary_integrity_bounds_and_restore_loaded_constraints() {
        let open_sim = |_path: &str| {
            let store = SimKvStore::new(SimKvConfig::default());
            Engine::open(store, SimClock::new(1_000)).unwrap()
        };

        // 1. H6: `check_primary_integrity` detects dangling `EntityRef`, bad key lens, and HWM regressions,
        //    and `reachable_via_in_txn` / `find_outgoing_edges` return `Corrupted` on truncated adj values.
        let eng = open_sim("/sim-stage1c2b-h6");
        let schema = RawSchema {
            types: BTreeMap::from([
                (
                    "Node".into(),
                    RawType {
                        fields: BTreeMap::from([
                            (
                                "ref_node".into(),
                                RawField {
                                    kind: RawFieldKind::Ref {
                                        to: vec!["Node".into()],
                                        on_delete: crate::catalog::OnDeletePolicy::AllowDangling,
                                    },
                                    optional: true,
                                    nullable: true,
                                },
                            ),
                            (
                                "req_str".into(),
                                RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                            ),
                        ]),
                        ..Default::default()
                    },
                ),
                (
                    "Tag".into(),
                    RawType {
                        fields: BTreeMap::from([(
                            "label".into(),
                            RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                        )]),
                        ..Default::default()
                    },
                ),
            ]),
            relations: BTreeMap::from([
                (
                    "DAG".into(),
                    crate::RawRelation {
                        cardinality: Cardinality::ManyToMany,
                        acyclic: true,
                        weighted: false,
                        endpoints: vec![crate::RawEndpoint { source: "Node".into(), target: "Node".into() }],
                        ..Default::default()
                    },
                ),
                (
                    "M2O".into(),
                    crate::RawRelation { cardinality: Cardinality::ManyToOne, weighted: true, ..Default::default() },
                ),
                ("O2M".into(), crate::RawRelation { cardinality: Cardinality::OneToMany, ..Default::default() }),
                ("O2O".into(), crate::RawRelation { cardinality: Cardinality::OneToOne, ..Default::default() }),
            ]),
        };
        eng.set_schema(&schema).unwrap();
        eng.execute_batch(&[
            WireOp::Create { type_name: "Node".into(), external_id: Some("n1".into()), fields: vec![] },
            WireOp::Create {
                type_name: "Node".into(),
                external_id: Some("n2".into()),
                fields: vec![("ref_node".into(), CanonicalValue::String("n1".into()))],
            },
            WireOp::Link {
                source: EntityTarget::ExternalId("n1".into()),
                rel_kind: "DAG".into(),
                target: EntityTarget::ExternalId("n2".into()),
                weight: None,
                info: None,
            },
        ])
        .unwrap();
        let n1_key = eng.get_row("n1").unwrap().unwrap().key;
        let n2_key = eng.get_row("n2").unwrap().unwrap().key;
        let dag_id = eng.schema().relation_by_name("DAG").unwrap().id;
        let ref_fid = eng.schema().type_by_name("Node").unwrap().field_by_name("ref_node").unwrap().id;

        // Baseline: exact HWM (`SEQ_ENTITY_KEY == max_entity_key`, `SEQ_REL_KEY == max_rel_key`) is clean.
        {
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            assert!(check_primary_integrity(&ro, &sc, &eng.dbs(), 32).unwrap().is_empty());
        }

        // Dangling `EntityRef` target (even when `ref_in` entry exists):
        eng.run_maintenance_write(|txn, _sc, dbs| {
            let mut row = read_packed_row(txn, dbs, n2_key)?.unwrap();
            row.fields.insert(ref_fid, CanonicalValue::EntityRef(999));
            let enc = encode_row(&row)?;
            txn.put(dbs.entities, &n2_key.to_ne_bytes(), &enc.row_bytes)?;
            txn.put(dbs.adj, &ref_in_key(EntityKey(999), n2_key, ref_fid), &[])?;
            Ok(())
        })
        .unwrap();
        {
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            let mm = check_primary_integrity(&ro, &sc, &eng.dbs(), 32).unwrap();
            assert!(mm.iter().any(|m| m.contains("dangling EntityRef target")), "got {mm:?}");
        }
        // Restore n2 ref back to n1 and remove fake ref_in.
        eng.run_maintenance_write(|txn, _sc, dbs| {
            let mut row = read_packed_row(txn, dbs, n2_key)?.unwrap();
            row.fields.insert(ref_fid, CanonicalValue::EntityRef(n1_key.0));
            let enc = encode_row(&row)?;
            txn.put(dbs.entities, &n2_key.to_ne_bytes(), &enc.row_bytes)?;
            txn.del(dbs.adj, &ref_in_key(EntityKey(999), n2_key, ref_fid))?;
            Ok(())
        })
        .unwrap();

        // Sequence HWM regressions (regressed, corrupt len, and missing):
        eng.run_maintenance_write(|txn, _sc, dbs| {
            txn.put(dbs.sequences, SEQ_ENTITY_KEY, &0u64.to_le_bytes())?;
            txn.put(dbs.sequences, SEQ_REL_KEY, &[1, 2, 3])?;
            Ok(())
        })
        .unwrap();
        {
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            let mm = check_primary_integrity(&ro, &sc, &eng.dbs(), 32).unwrap();
            assert!(mm.iter().any(|m| m.contains("SEQ_ENTITY_KEY (0) < max existing key")), "got {mm:?}");
            assert!(mm.iter().any(|m| m.contains("corrupt SEQ_REL_KEY len")), "got {mm:?}");
        }
        // Corrupt non-8-byte keys in `entities` / `relations` (reachable on corrupt byte-key trees) must
        // report mismatches cleanly instead of panicking on `.try_into().expect("INTEGER_KEY 8B")`:
        let (bad_ent_db, bad_rel_db) = eng
            .run_maintenance_write(|txn, _sc, _dbs| {
                let be = txn.open_subdb("stage1c2b_bad_ent", DbFlags::DEFAULT)?;
                let br = txn.open_subdb("stage1c2b_bad_rel", DbFlags::DEFAULT)?;
                txn.put(be, &[0xAA, 0xBB], b"bad")?;
                txn.put(br, &[0xCC, 0xDD], b"bad")?;
                Ok((be, br))
            })
            .unwrap()
            .0;
        {
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            let mut bad_dbs = eng.dbs();
            bad_dbs.entities = bad_ent_db;
            bad_dbs.relations = bad_rel_db;
            let mm = check_primary_integrity(&ro, &sc, &bad_dbs, 32).unwrap();
            assert!(mm.iter().any(|m| m.contains("primary(entities): invalid key len")), "got {mm:?}");
            assert!(mm.iter().any(|m| m.contains("primary(relations): invalid key len")), "got {mm:?}");
        }
        // Missing `SEQ_ENTITY_KEY` when max_entity_key > 0:
        eng.run_maintenance_write(|txn, _sc, dbs| {
            txn.del(dbs.sequences, SEQ_ENTITY_KEY)?;
            txn.put(dbs.sequences, SEQ_REL_KEY, &0u64.to_le_bytes())?;
            Ok(())
        })
        .unwrap();
        {
            let (ro, sc) = eng.begin_read_pinned().unwrap();
            let mm = check_primary_integrity(&ro, &sc, &eng.dbs(), 32).unwrap();
            assert!(mm.iter().any(|m| m.contains("missing SEQ_ENTITY_KEY")), "got {mm:?}");
            assert!(mm.iter().any(|m| m.contains("SEQ_REL_KEY (0) < max existing key")), "got {mm:?}");
        }

        // Truncated `TAG_ADJ_OUT` value returns `Corrupted` in both `reachable_via` (Link) and `find_outgoing_edges` (Unlink)!
        eng.run_maintenance_write(|txn, _sc, dbs| {
            txn.put(dbs.sequences, SEQ_ENTITY_KEY, &n2_key.0.to_le_bytes())?;
            txn.put(dbs.sequences, SEQ_REL_KEY, &10u64.to_le_bytes())?;
            let key = adj_key(TAG_ADJ_OUT, n1_key, dag_id, RelKey(1));
            txn.put(dbs.adj, &key, &[0x01, 0x02])?;
            Ok(())
        })
        .unwrap();
        let err_reach = eng
            .execute_batch(&[WireOp::Link {
                source: EntityTarget::ExternalId("n2".into()),
                rel_kind: "DAG".into(),
                target: EntityTarget::ExternalId("n1".into()),
                weight: None,
                info: None,
            }])
            .unwrap_err();
        assert_eq!(err_reach.code, ErrorCode::Corrupted);
        let err_unlink = eng
            .execute_batch(&[WireOp::Unlink {
                source: EntityTarget::ExternalId("n1".into()),
                rel_kind: Some("DAG".into()),
                target: None,
            }])
            .unwrap_err();
        assert_eq!(err_unlink.code, ErrorCode::Corrupted);

        // 2. H7: `restore_loaded_entities` & `restore_loaded_relations` constraints.
        let eng2 = open_sim("/sim-stage1c2b-h7");
        eng2.set_schema(&schema).unwrap();

        // Reject duplicate fields in `e.fields`:
        let dup_err = eng2
            .restore_loaded_entities(
                &[LoadedEntitySpec {
                    key: EntityKey(1),
                    id: "dup-1".into(),
                    type_name: "Node".into(),
                    trashed: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                    fields: vec![
                        ("req_str".into(), CanonicalValue::String("a".into())),
                        ("req_str".into(), CanonicalValue::String("b".into())),
                    ],
                    extra: BTreeMap::new(),
                }],
                1,
            )
            .unwrap_err();
        assert_eq!(dup_err.code, ErrorCode::ValidationFailed);

        // Reject `Null` on non-nullable field `req_str`:
        let null_err = eng2
            .restore_loaded_entities(
                &[LoadedEntitySpec {
                    key: EntityKey(1),
                    id: "null-1".into(),
                    type_name: "Node".into(),
                    trashed: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                    fields: vec![("req_str".into(), CanonicalValue::Null)],
                    extra: BTreeMap::new(),
                }],
                1,
            )
            .unwrap_err();
        assert_eq!(null_err.code, ErrorCode::ValidationFailed);

        // Restore valid entities (including `Null` on nullable `ref_node`):
        eng2.restore_loaded_entities(
            &[
                LoadedEntitySpec {
                    key: EntityKey(1),
                    id: "a".into(),
                    type_name: "Node".into(),
                    trashed: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                    fields: vec![("ref_node".into(), CanonicalValue::Null)],
                    extra: BTreeMap::new(),
                },
                LoadedEntitySpec {
                    key: EntityKey(2),
                    id: "b".into(),
                    type_name: "Node".into(),
                    trashed: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                    fields: vec![],
                    extra: BTreeMap::new(),
                },
                LoadedEntitySpec {
                    key: EntityKey(3),
                    id: "c".into(),
                    type_name: "Node".into(),
                    trashed: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                    fields: vec![],
                    extra: BTreeMap::new(),
                },
                LoadedEntitySpec {
                    key: EntityKey(4),
                    id: "t1".into(),
                    type_name: "Tag".into(),
                    trashed: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                    fields: vec![],
                    extra: BTreeMap::new(),
                },
            ],
            4,
        )
        .unwrap();

        let mk_rel = |key: u64, kind: &str, src: &str, dst: &str, weight: f64| LoadedRelationSpec {
            key: RelKey(key),
            rel_kind: kind.into(),
            source_id: src.into(),
            target_id: dst.into(),
            weight,
            created_at_ms: 1,
            info: None,
        };
        // Reject non-1.0 weight on unweighted `DAG`:
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "DAG", "a", "b", 2.0)], 1).unwrap_err().code,
            ErrorCode::ValidationFailed
        );
        // Reject endpoint mismatch (`Node -> Tag` on `DAG` which allows only `Node -> Node`):
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "DAG", "a", "t1", 1.0)], 1).unwrap_err().code,
            ErrorCode::EndpointMismatch
        );
        // Reject self-loop cycle and 2-hop cycle on `acyclic: true` `DAG`:
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "DAG", "a", "a", 1.0)], 1).unwrap_err().code,
            ErrorCode::CycleDetected
        );
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "DAG", "a", "b", 1.0), mk_rel(2, "DAG", "b", "a", 1.0)], 2)
                .unwrap_err()
                .code,
            ErrorCode::CycleDetected
        );
        // Reject cardinality violations (`ManyToOne`, `OneToMany`, `OneToOne`) & duplicate edge:
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "M2O", "a", "b", 0.5), mk_rel(2, "M2O", "a", "c", 0.5)], 2)
                .unwrap_err()
                .code,
            ErrorCode::CardinalityViolation
        );
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "O2M", "a", "b", 1.0), mk_rel(2, "O2M", "c", "b", 1.0)], 2)
                .unwrap_err()
                .code,
            ErrorCode::CardinalityViolation
        );
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "O2O", "a", "b", 1.0), mk_rel(2, "O2O", "a", "b", 1.0)], 2)
                .unwrap_err()
                .code,
            ErrorCode::RelationAlreadyExists
        );
        assert_eq!(
            eng2.restore_loaded_relations(&[mk_rel(1, "O2O", "a", "b", 1.0), mk_rel(2, "O2O", "c", "b", 1.0)], 2)
                .unwrap_err()
                .code,
            ErrorCode::CardinalityViolation
        );
        // Valid relations restore cleanly (including weighted `-0.0` normalization and `DAG` `a -> b`):
        eng2.restore_loaded_relations(&[mk_rel(1, "DAG", "a", "b", 1.0), mk_rel(2, "M2O", "a", "c", -0.0)], 2).unwrap();
        let m2o_edges = eng2.relations_out("a", Some("M2O")).unwrap();
        assert_eq!(m2o_edges.len(), 1);
        assert_eq!(m2o_edges[0].weight.to_bits(), 0.0f64.to_bits(), "-0.0 weight must normalize to +0.0");
        let (ro3, sc3) = eng2.begin_read_pinned().unwrap();
        assert!(check_primary_integrity(&ro3, &sc3, &eng2.dbs(), 32).unwrap().is_empty());
        drop(ro3);

        // Also test `WireOp::Link` cardinality violation (kills `TxnCtx::check_cardinality -> Ok(())`)
        // AND truncated `TAG_ADJ_OUT` value on `M2O` `Link` (covers `first_adj_far_in_txn` Corrupted path):
        assert_eq!(
            eng2.execute_batch(&[WireOp::Link {
                source: EntityTarget::ExternalId("a".into()),
                rel_kind: "M2O".into(),
                target: EntityTarget::ExternalId("b".into()),
                weight: Some(1.0f64.to_bits()),
                info: None,
            }])
            .unwrap_err()
            .code,
            ErrorCode::CardinalityViolation
        );
        let a_key = eng2.get_row("a").unwrap().unwrap().key;
        let m2o_id = eng2.schema().relation_by_name("M2O").unwrap().id;
        eng2.run_maintenance_write(|txn, _sc, dbs| {
            txn.put(dbs.adj, &adj_key(TAG_ADJ_OUT, a_key, m2o_id, RelKey(2)), &[0x01])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            eng2.execute_batch(&[WireOp::Link {
                source: EntityTarget::ExternalId("a".into()),
                rel_kind: "M2O".into(),
                target: EntityTarget::ExternalId("b".into()),
                weight: Some(1.0f64.to_bits()),
                info: None,
            }])
            .unwrap_err()
            .code,
            ErrorCode::Corrupted
        );

        // Also test `restore_loaded_entities` archived-field fallback (`or_else`) and `UnknownField`
        // (kills `.rev().find(|f| f.name == *fname)` `== -> !=`):
        let mut schema_arch_field = schema.clone();
        schema_arch_field.types.get_mut("Node").unwrap().fields.remove("req_str");
        eng2.set_schema(&schema_arch_field).unwrap();
        eng2.restore_loaded_entities(
            &[LoadedEntitySpec {
                key: EntityKey(10),
                id: "arch-f".into(),
                type_name: "Node".into(),
                trashed: false,
                created_at_ms: 1,
                updated_at_ms: 1,
                trashed_at_ms: 0,
                fields: vec![("req_str".into(), CanonicalValue::String("preserved".into()))],
                extra: BTreeMap::new(),
            }],
            10,
        )
        .unwrap();
        assert_eq!(
            eng2.get_row("arch-f").unwrap().unwrap().fields.get("req_str"),
            Some(&CanonicalValue::String("preserved".into()))
        );
        assert_eq!(
            eng2.restore_loaded_entities(
                &[LoadedEntitySpec {
                    key: EntityKey(11),
                    id: "bad-f".into(),
                    type_name: "Node".into(),
                    trashed: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    trashed_at_ms: 0,
                    fields: vec![("nonexistent".into(), CanonicalValue::String("x".into()))],
                    extra: BTreeMap::new(),
                }],
                11,
            )
            .unwrap_err()
            .code,
            ErrorCode::UnknownField
        );
    }

    #[test]
    fn stage2a_named_index_trees_and_orphaned_staging_tree_reclaim_on_reopen() {
        let store = SimKvStore::new(SimKvConfig::default());
        let eng = Engine::open(store.clone(), SimClock::new(1_000)).unwrap();

        let schema: RawSchema = serde_json::from_value(serde_json::json!({
            "types": {
                "Note": {
                    "fields": { "title": { "type": "string" } },
                    "indexes": { "by_title": { "kind": "value", "fields": ["title"] } }
                }
            }
        }))
        .unwrap();
        let (compiled, _) = eng.set_schema(&schema).unwrap();
        let idx = compiled.indexes[0].clone();
        assert_eq!(idx.tree_gen, 0);
        assert_eq!(idx.tree_name(), format!("idx/{}/0", idx.id.0));

        // 1. Seed active tree and swap_index_tree -> advances tree_gen to 1 and drops old `idx/<id>/0`.
        eng.run_maintenance_write(|txn, _, _| {
            let db = txn.open_subdb(&idx.tree_name(), DbFlags::DEFAULT)?;
            txn.put(db, b"old_k", b"old_v")?;
            Ok(())
        })
        .unwrap();
        eng.swap_index_tree(idx.id, |txn, _, _, _old_db, staging_db| {
            txn.put(staging_db, b"new_k", b"new_v")?;
            Ok(())
        })
        .unwrap();
        let swapped = eng.schema().index_by_id(idx.id).unwrap().clone();
        assert_eq!(swapped.tree_gen, 1);
        assert_eq!(swapped.tree_name(), format!("idx/{}/1", idx.id.0));
        {
            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert!(ro.open_subdb_existing(&idx.tree_name(), DbFlags::DEFAULT).unwrap().is_none());
            let live_db = ro.open_subdb_existing(&swapped.tree_name(), DbFlags::DEFAULT).unwrap().unwrap();
            assert_eq!(ro.get(live_db, b"new_k").unwrap().as_deref(), Some(b"new_v".as_slice()));
        }

        // 2. Simulate a crash mid-`swap_index_tree_chunked`: orphaned staging tree `idx/<id>/2`
        //    is populated and registered in `META_STAGING_TREES_KEY`, then the engine closes.
        let orphan_name = index_tree_name(idx.id, 2);
        {
            let mut txn = eng.store().begin_write().unwrap();
            let orphan_db = txn.open_subdb(&orphan_name, DbFlags::DEFAULT).unwrap();
            txn.put(orphan_db, b"partial", b"garbage").unwrap();
            write_staging_trees(&mut txn, &eng.dbs(), std::slice::from_ref(&orphan_name)).unwrap();
            txn.commit().unwrap();
        }
        drop(eng);

        // 3. Read-only reopen must succeed WITHOUT mutating or failing when orphaned staging trees exist.
        {
            let eng_ro =
                Engine::open_with_options(store.clone(), SimClock::new(2_000), Arc::new(NoopProjectionSink), true)
                    .unwrap();
            let (ro, _) = eng_ro.begin_read_pinned().unwrap();
            assert!(ro.open_subdb_existing(&orphan_name, DbFlags::DEFAULT).unwrap().is_some());
            assert_eq!(read_staging_trees(&ro, &eng_ro.dbs()).unwrap(), vec![orphan_name.clone()]);
        }

        // 4. Writable reopen MUST automatically drop the orphaned staging tree and clear `META_STAGING_TREES_KEY`,
        //    leaving the active generation (`idx/<id>/1`) intact!
        let eng_rw = Engine::open(store.clone(), SimClock::new(3_000)).unwrap();
        {
            let (ro, _) = eng_rw.begin_read_pinned().unwrap();
            assert!(
                ro.open_subdb_existing(&orphan_name, DbFlags::DEFAULT).unwrap().is_none(),
                "writable reopen must reclaim orphaned staging tree"
            );
            assert!(
                read_staging_trees(&ro, &eng_rw.dbs()).unwrap().is_empty(),
                "META_STAGING_TREES_KEY must be cleared after reclamation"
            );
            let live_db = ro.open_subdb_existing(&swapped.tree_name(), DbFlags::DEFAULT).unwrap().unwrap();
            assert_eq!(ro.get(live_db, b"new_k").unwrap().as_deref(), Some(b"new_v".as_slice()));
        }

        // 5. Removing the index via `set_schema` drops its active tree completely (`open_subdb_existing == None`).
        let empty_idx_schema: RawSchema = serde_json::from_value(serde_json::json!({
            "types": { "Note": { "fields": { "title": { "type": "string" } } } }
        }))
        .unwrap();
        eng_rw.set_schema(&empty_idx_schema).unwrap();
        {
            let (ro, _) = eng_rw.begin_read_pinned().unwrap();
            assert!(
                ro.open_subdb_existing(&swapped.tree_name(), DbFlags::DEFAULT).unwrap().is_none(),
                "set_schema removing an index must drop its tree"
            );
        }
    }

    #[test]
    fn stage2a_chunked_swap_cleanup_and_concurrent_reclaim_regression() {
        let store = SimKvStore::default();
        let eng = Engine::open(store.clone(), SimClock::new(1_000)).unwrap();
        let raw: RawSchema = serde_json::from_value(serde_json::json!({
            "types": {
                "Note": {
                    "fields": { "title": { "type": "string" } },
                    "indexes": { "note_title": { "kind": "value", "fields": ["title"] } }
                }
            }
        }))
        .unwrap();
        let (compiled, _) = eng.set_schema(&raw).unwrap();
        let idx_id = compiled.indexes[0].id;
        // Insert 3 entities so `chunk_size = 1` runs 3 separate chunk commits + final atomic swap.
        let ops: Vec<WireOp> = (1..=3)
            .map(|i| WireOp::Create {
                type_name: "Note".into(),
                external_id: Some(format!("n{i}")),
                fields: vec![("title".into(), CanonicalValue::String(format!("t{i}")))],
            })
            .collect();
        eng.execute_batch(&ops).unwrap();

        // (a) Multi-chunk success: injects an unrelated sibling `"idx/99/0"` into `META_STAGING_TREES_KEY`
        //     during chunk 1, then verifies final swap promotes `idx/<id>/1`, drops `idx/<id>/0`, removes ONLY
        //     `idx/<id>/1` from `META_STAGING_TREES_KEY`, and preserves `"idx/99/0"` (kills `!= -> ==` at final swap!).
        let mut chunk_idx = 0usize;
        let mr = eng
            .swap_index_tree_chunked(
                idx_id,
                1,
                |txn, _, _, _, staging_db| {
                    txn.put(staging_db, b"init", b"1")?;
                    Ok(())
                },
                |txn, _, dbs, _, staging_db, keys| {
                    chunk_idx += 1;
                    if chunk_idx == 1 {
                        let mut staged = read_staging_trees(txn, dbs)?;
                        staged.push("idx/99/0".to_string());
                        write_staging_trees(txn, dbs, &staged)?;
                    }
                    for k in keys {
                        txn.put(staging_db, &k.to_be_bytes(), b"ok")?;
                    }
                    Ok(())
                },
                |_txn, _dbs, _id| Ok(()),
            )
            .unwrap();
        assert!(mr.seq > 0);
        assert!(chunk_idx >= 3);
        let gen1 = eng.schema().index_by_id(idx_id).unwrap().tree_gen;
        assert_eq!(gen1, 1);
        {
            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert_eq!(read_staging_trees(&ro, &eng.dbs()).unwrap(), vec!["idx/99/0".to_string()]);
            assert!(ro.open_subdb_existing(&index_tree_name(idx_id, 0), DbFlags::DEFAULT).unwrap().is_none());
            let live = ro.open_subdb_existing(&index_tree_name(idx_id, 1), DbFlags::DEFAULT).unwrap().unwrap();
            assert_eq!(ro.get(live, b"init").unwrap().as_deref(), Some(b"1".as_slice()));
            assert_eq!(ro.entries(live).unwrap(), 4); // init + 3 keys
        }

        // (b) Chunk error with sibling: `cleanup_staging` drops our staging tree `idx/<id>/2` and preserves `"idx/88/0"`
        //     in `META_STAGING_TREES_KEY` (kills `!= -> ==` in `cleanup_staging`).
        let mut err_chunks = 0usize;
        let err = eng
            .swap_index_tree_chunked(
                idx_id,
                1,
                |txn, _, _, _, staging_db| {
                    txn.put(staging_db, b"staging_marker", b"x")?;
                    Ok(())
                },
                |txn, _, dbs, _, _staging_db, _keys| {
                    err_chunks += 1;
                    if err_chunks == 1 {
                        let mut staged = read_staging_trees(txn, dbs)?;
                        staged.push("idx/88/0".to_string());
                        write_staging_trees(txn, dbs, &staged)?;
                        Ok(())
                    } else {
                        Err(ElmdbError::new(ErrorCode::Internal, "injected chunk failure"))
                    }
                },
                |_txn, _dbs, _id| Ok(()),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Internal);
        {
            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert!(ro.open_subdb_existing(&index_tree_name(idx_id, 2), DbFlags::DEFAULT).unwrap().is_none());
            assert_eq!(read_staging_trees(&ro, &eng.dbs()).unwrap(), vec!["idx/88/0".to_string()]);
        }

        // (b2) Single-entry chunk error (NO sibling in `META_STAGING_TREES_KEY`): `cleanup_staging`
        //      MUST still recognize `is_tracked_staging == true`, drop `idx/<id>/2`, and clear
        //      `META_STAGING_TREES_KEY` (kills `== -> !=` on `is_tracked_staging`!).
        let err_single = eng
            .swap_index_tree_chunked(
                idx_id,
                1,
                |txn, _, _, _, staging_db| {
                    txn.put(staging_db, b"single_marker", b"y")?;
                    Ok(())
                },
                |_txn, _, _dbs, _, _staging_db, _keys| Err(ElmdbError::new(ErrorCode::Internal, "immediate failure")),
                |_txn, _dbs, _id| Ok(()),
            )
            .unwrap_err();
        assert_eq!(err_single.code, ErrorCode::Internal);
        {
            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert!(
                ro.open_subdb_existing(&index_tree_name(idx_id, 2), DbFlags::DEFAULT).unwrap().is_none(),
                "single-entry cleanup_staging must drop staging tree"
            );
            assert!(
                read_staging_trees(&ro, &eng.dbs()).unwrap().is_empty(),
                "single-entry cleanup_staging must clear META_STAGING_TREES_KEY"
            );
        }

        // (c) Critical #1 regression: a concurrent `swap_index_tree` promotes `idx/<id>/2` as live while
        //     chunked rebuild is between chunks (even if `idx/<id>/2` appears in `META_STAGING_TREES_KEY`);
        //     `cleanup_staging` AND `reclaim_staging_trees` MUST NOT drop live `idx/<id>/2`!
        let mut promoted_mid_chunk = false;
        let mut init_calls_c = 0usize;
        let mut saw_live_gen2_after_cleanup = false;
        let res_c = eng.swap_index_tree_chunked(
            idx_id,
            1,
            |txn, _, dbs, _, _staging_db| {
                init_calls_c += 1;
                if init_calls_c == 2 {
                    // Attempt 1's `cleanup_staging("idx/<id>/2")` has JUST run before Attempt 2 began!
                    // Directly verify it spared live `idx/<id>/2` (and its data) while clearing `staging_trees`.
                    let live2 = txn
                        .open_subdb_existing(&index_tree_name(idx_id, 2), DbFlags::DEFAULT)?
                        .expect("cleanup_staging must NOT drop concurrently promoted live tree idx/<id>/2");
                    assert_eq!(txn.get(live2, b"live_data")?.as_deref(), Some(b"precious".as_slice()));
                    assert!(read_staging_trees(txn, dbs)?.is_empty());
                    saw_live_gen2_after_cleanup = true;
                }
                Ok(())
            },
            |txn, _, dbs, _, staging_db, keys| {
                if !promoted_mid_chunk {
                    promoted_mid_chunk = true;
                    // Simulate another writer promoting `idx/<id>/2` to live AND leaving it in `staging_trees`.
                    let mut live_schema = load_schema(txn, dbs)?;
                    let pos = live_schema.indexes.iter().position(|i| i.id == idx_id).unwrap();
                    live_schema.indexes[pos].tree_gen = 2;
                    live_schema.epoch += 1;
                    let bytes = serde_json::to_vec(&live_schema).unwrap();
                    txn.put(dbs.meta, META_SCHEMA_KEY, &bytes)?;
                    txn.put(dbs.meta, META_SCHEMA_EPOCH_KEY, &live_schema.epoch.to_le_bytes())?;
                    txn.put(staging_db, b"live_data", b"precious")?;
                    for k in keys {
                        txn.put(staging_db, &k.to_be_bytes(), b"v")?;
                    }
                    Ok(())
                } else {
                    Ok(())
                }
            },
            |_txn, _dbs, _id| Ok(()),
        );
        assert!(res_c.is_ok(), "retry after concurrent promotion should succeed: {res_c:?}");
        assert!(saw_live_gen2_after_cleanup, "must have verified live gen 2 survived cleanup_staging");
        assert_eq!(eng.schema().index_by_id(idx_id).unwrap().tree_gen, 3);
        {
            // Directly test `reclaim_staging_trees` spares live gen 3 while dropping an orphan!
            let live_name = index_tree_name(idx_id, 3);
            let orphan_name = "idx/777/0".to_string();
            let mut txn = eng.store().begin_write().unwrap();
            let o = txn.open_subdb(&orphan_name, DbFlags::DEFAULT).unwrap();
            txn.put(o, b"o", b"1").unwrap();
            write_staging_trees(&mut txn, &eng.dbs(), &[live_name.clone(), orphan_name.clone()]).unwrap();
            let schema = load_schema(&txn, &eng.dbs()).unwrap();
            reclaim_staging_trees(&mut txn, &eng.dbs(), &schema).unwrap();
            txn.commit().unwrap();

            let (ro, _) = eng.begin_read_pinned().unwrap();
            assert!(
                ro.open_subdb_existing(&live_name, DbFlags::DEFAULT).unwrap().is_some(),
                "live tree must be spared"
            );
            assert!(
                ro.open_subdb_existing(&orphan_name, DbFlags::DEFAULT).unwrap().is_none(),
                "orphan must be dropped"
            );
            assert!(read_staging_trees(&ro, &eng.dbs()).unwrap().is_empty());
        }

        // (d) Critical #2 regression: mid-chunked rebuild, a concurrent opener reclaims `idx/<id>/4`
        //     via `commit_staging_chunk` (without bumping `commit_seq` or `schema_epoch`). Next chunk must
        //     detect missing staging entry / dropped tree and retry from scratch so ALL 3 entities end up in gen 4!
        let mut reclaimed_once = false;
        let mut attempt_chunks = 0usize;
        eng.swap_index_tree_chunked(
            idx_id,
            1,
            |txn, _, _, _, staging_db| {
                txn.put(staging_db, b"header", b"complete")?;
                Ok(())
            },
            |txn, _, dbs, _, staging_db, keys| {
                attempt_chunks += 1;
                for k in keys {
                    txn.put(staging_db, &k.to_be_bytes(), b"row")?;
                }
                if !reclaimed_once {
                    reclaimed_once = true;
                    // Simulate concurrent `reclaim_staging_trees` dropping `idx/<id>/4` and clearing
                    // `META_STAGING_TREES_KEY` without changing `commit_seq` or `schema_epoch`!
                    let staging_name = index_tree_name(idx_id, 4);
                    let _ = txn.drop_subdb(&staging_name)?;
                    let _ = txn.del(dbs.meta, META_STAGING_TREES_KEY)?;
                }
                Ok(())
            },
            |_txn, _dbs, _id| Ok(()),
        )
        .unwrap();
        assert!(attempt_chunks >= 4, "chunked rebuild must have retried from scratch after silent reclaim");
        let gen4 = eng.schema().index_by_id(idx_id).unwrap().tree_gen;
        assert_eq!(gen4, 4);
        {
            let (ro, _) = eng.begin_read_pinned().unwrap();
            let live = ro.open_subdb_existing(&index_tree_name(idx_id, 4), DbFlags::DEFAULT).unwrap().unwrap();
            assert_eq!(
                ro.get(live, b"header").unwrap().as_deref(),
                Some(b"complete".as_slice()),
                "retried rebuild must re-run init and populate all rows (never promote a truncated tree)"
            );
            assert_eq!(ro.entries(live).unwrap(), 4); // header + all 3 entities
        }
    }

    #[test]
    fn stage3a_partial_write_blob_skip_multi_op_deltas_hooks_and_index_guards() {
        use crate::catalog::{RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
        use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
        use elmdb_storage::{KvBytes, KvRead, KvStore, KvWrite, LockScopeId, StorageError, SubDbHandle};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicU64, Ordering};

        // Counting wrapper over `SimKvStore` that counts `dbs.blobs` point gets without `op-counts`.
        #[derive(Clone)]
        struct BlobCountingStore {
            inner: SimKvStore,
            blobs_db: Arc<Mutex<Option<SubDbHandle>>>,
            blob_gets: Arc<AtomicU64>,
        }
        struct BlobCountingRo<'a> {
            inner: <SimKvStore as KvStore>::RoTxn<'a>,
        }
        struct BlobCountingRw {
            inner: <SimKvStore as KvStore>::RwTxn,
            blobs_db: Arc<Mutex<Option<SubDbHandle>>>,
            blob_gets: Arc<AtomicU64>,
        }
        impl KvRead for BlobCountingRo<'_> {
            type Cursor<'b>
                = <<SimKvStore as KvStore>::RoTxn<'static> as KvRead>::Cursor<'b>
            where
                Self: 'b;
            fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
                self.inner.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.inner.cursor(db)
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.inner.entries(db)
            }
            fn open_subdb_existing(
                &self,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_existing(name, flags)
            }
            fn txnid(&self) -> u64 {
                self.inner.txnid()
            }
        }
        impl KvRead for BlobCountingRw {
            type Cursor<'b>
                = <<SimKvStore as KvStore>::RwTxn as KvRead>::Cursor<'b>
            where
                Self: 'b;
            fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
                if *self.blobs_db.lock().unwrap() == Some(db) {
                    self.blob_gets.fetch_add(1, Ordering::Relaxed);
                }
                self.inner.get(db, key)
            }
            fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
                self.inner.cursor(db)
            }
            fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
                self.inner.entries(db)
            }
            fn open_subdb_existing(
                &self,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_existing(name, flags)
            }
            fn txnid(&self) -> u64 {
                self.inner.txnid()
            }
        }
        impl KvMut for BlobCountingRw {
            fn open_subdb(&mut self, name: &str, flags: DbFlags) -> std::result::Result<SubDbHandle, StorageError> {
                let h = self.inner.open_subdb(name, flags)?;
                if name == "blobs" {
                    *self.blobs_db.lock().unwrap() = Some(h);
                }
                Ok(h)
            }
            fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<(), StorageError> {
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
        impl KvWrite for BlobCountingRw {
            fn begin_savepoint(&mut self) -> std::result::Result<u32, StorageError> {
                self.inner.begin_savepoint()
            }
            fn commit_savepoint(&mut self, depth: u32) -> std::result::Result<(), StorageError> {
                self.inner.commit_savepoint(depth)
            }
            fn abort_savepoint(&mut self, depth: u32) -> std::result::Result<(), StorageError> {
                self.inner.abort_savepoint(depth)
            }
            fn savepoint_depth(&self) -> u32 {
                self.inner.savepoint_depth()
            }
            fn commit(self) -> std::result::Result<CommitReceipt, StorageError> {
                self.inner.commit()
            }
            fn abort(self) {
                self.inner.abort()
            }
        }
        impl KvStore for BlobCountingStore {
            type RoTxn<'a> = BlobCountingRo<'a>;
            type DirectRoTxn<'a> = BlobCountingRo<'a>;
            type RwTxn = BlobCountingRw;
            fn begin_read(&self) -> std::result::Result<Self::RoTxn<'_>, StorageError> {
                Ok(BlobCountingRo { inner: self.inner.begin_read()? })
            }
            fn with_read<R, E, F>(&self, f: F) -> std::result::Result<R, E>
            where
                E: From<StorageError>,
                F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> std::result::Result<R, E>,
            {
                let ro = self.begin_read().map_err(E::from)?;
                f(&ro)
            }
            fn begin_write(&self) -> std::result::Result<Self::RwTxn, StorageError> {
                Ok(BlobCountingRw {
                    inner: self.inner.begin_write()?,
                    blobs_db: Arc::clone(&self.blobs_db),
                    blob_gets: Arc::clone(&self.blob_gets),
                })
            }
            fn open_subdb_ro(
                &self,
                txn: &Self::RoTxn<'_>,
                name: &str,
                flags: DbFlags,
            ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
                self.inner.open_subdb_ro(&txn.inner, name, flags)
            }
            fn sync(&self) -> std::result::Result<(), StorageError> {
                self.inner.sync()
            }
            fn lock_scope_id(&self) -> LockScopeId {
                self.inner.lock_scope_id()
            }
            fn last_txnid(&self) -> std::result::Result<u64, StorageError> {
                self.inner.last_txnid()
            }
            fn page_size(&self) -> usize {
                self.inner.page_size()
            }
        }

        let blobs_db = Arc::new(Mutex::new(None));
        let blob_gets = Arc::new(AtomicU64::new(0));
        let store = BlobCountingStore {
            inner: SimKvStore::new(SimKvConfig::default()),
            blobs_db: Arc::clone(&blobs_db),
            blob_gets: Arc::clone(&blob_gets),
        };
        let eng = Engine::open(store, SimClock::new(1000)).unwrap();

        let schema = RawSchema {
            types: BTreeMap::from([
                (
                    "Rec".into(),
                    RawType {
                        fields: BTreeMap::from([
                            (
                                "counter".into(),
                                RawField { kind: RawFieldKind::Integer, optional: false, nullable: false },
                            ),
                            ("opt".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false }),
                            ("blob".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false }),
                            (
                                "idx_val".into(),
                                RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                            ),
                            (
                                "idx_ord".into(),
                                RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                            ),
                            (
                                "idx_txt".into(),
                                RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                            ),
                            (
                                "idx_tri".into(),
                                RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                            ),
                            (
                                "idx_vec".into(),
                                RawField { kind: RawFieldKind::String, optional: true, nullable: false },
                            ),
                            ("p1".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false }),
                            ("p2".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false }),
                            ("p3".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false }),
                            ("p4".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false }),
                            (
                                "refs".into(),
                                RawField {
                                    kind: RawFieldKind::List {
                                        of: Box::new(RawFieldKind::Ref {
                                            to: vec!["Other".into()],
                                            on_delete: OnDeletePolicy::AllowDangling,
                                        }),
                                    },
                                    optional: true,
                                    nullable: false,
                                },
                            ),
                        ]),
                        indexes: BTreeMap::from([
                            (
                                "iv".into(),
                                RawIndex {
                                    kind: RawIndexKind::Value {
                                        fields: vec!["idx_val".into()],
                                        unique: false,
                                        store_ext_id: true,
                                        include: vec![],
                                        preview_field: None,
                                    },
                                },
                            ),
                            (
                                "io".into(),
                                RawIndex {
                                    kind: RawIndexKind::Order {
                                        field: "idx_ord".into(),
                                        locale: "en".into(),
                                        store_ext_id: true,
                                    },
                                },
                            ),
                            (
                                "it".into(),
                                RawIndex { kind: RawIndexKind::Text { fields: vec![("idx_txt".into(), 1)] } },
                            ),
                            ("ig".into(), RawIndex { kind: RawIndexKind::Trigram { fields: vec!["idx_tri".into()] } }),
                            (
                                "ie".into(),
                                RawIndex {
                                    kind: RawIndexKind::Vector {
                                        fields: vec!["idx_vec".into()],
                                        dims: 4,
                                        quantization: "sq8".into(),
                                    },
                                },
                            ),
                        ]),
                        ..Default::default()
                    },
                ),
                (
                    "Other".into(),
                    RawType {
                        fields: BTreeMap::from([
                            ("blob".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: false }),
                            ("n".into(), RawField { kind: RawFieldKind::Integer, optional: true, nullable: false }),
                        ]),
                        indexes: BTreeMap::from([
                            // Sibling type indexes `blob` (same field name/id risk if `idx.type_id != tdef.id` mutated!)
                            (
                                "other_val".into(),
                                RawIndex {
                                    kind: RawIndexKind::Value {
                                        fields: vec!["blob".into()],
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
            ]),
            relations: BTreeMap::new(),
        };
        eng.set_schema(&schema).unwrap();

        let big_a = "A".repeat(16 * 1024);
        let big_b = "B".repeat(16 * 1024);
        eng.execute_batch(&[
            WireOp::Create {
                type_name: "Rec".into(),
                external_id: Some("r1".into()),
                fields: vec![
                    ("counter".into(), CanonicalValue::Int(1)),
                    ("opt".into(), CanonicalValue::String("hi".into())),
                    ("blob".into(), CanonicalValue::String(big_a.clone())),
                ],
            },
            WireOp::Create {
                type_name: "Other".into(),
                external_id: Some("o1".into()),
                fields: vec![("n".into(), CanonicalValue::Int(1))],
            },
        ])
        .unwrap();

        let f_blob = eng.schema().type_by_name("Rec").unwrap().field_by_name("blob").unwrap().id;

        // 1. Scalar Patch & Unset on `r1` skip the untouched 16 KiB unindexed `blob` (0 blob_gets!)
        //    AND preserve exact `after.header.field_count` (kills `+ -> -` and `+ -> *` in Patch & Unset!).
        blob_gets.store(0, Ordering::Relaxed);
        let out_patch = eng
            .execute_batch(&[WireOp::Patch {
                target: EntityTarget::ExternalId("r1".into()),
                fields: vec![("counter".into(), CanonicalValue::Int(2))],
            }])
            .unwrap();
        assert_eq!(blob_gets.load(Ordering::Relaxed), 0, "untouched unindexed >4KiB blob must do 0 blob_gets");
        assert_eq!(out_patch.summary.as_ref().unwrap().entity_deltas[0].after.as_ref().unwrap().header.field_count, 3);

        blob_gets.store(0, Ordering::Relaxed);
        let out_unset = eng
            .execute_batch(&[WireOp::Unset {
                target: EntityTarget::ExternalId("r1".into()),
                fields: vec!["opt".into()],
            }])
            .unwrap();
        assert_eq!(blob_gets.load(Ordering::Relaxed), 0, "Unset of scalar must do 0 blob_gets");
        assert_eq!(out_unset.summary.as_ref().unwrap().entity_deltas[0].after.as_ref().unwrap().header.field_count, 2);

        // 2. H1 regression: multi-op batches `[Patch(counter), Patch(blob)]` and `[Patch(blob), Patch(counter)]`
        //    MUST preserve complete `EntityDelta.before` AND `EntityDelta.after`!
        let out_m1 = eng
            .execute_batch(&[
                WireOp::Patch {
                    target: EntityTarget::ExternalId("r1".into()),
                    fields: vec![("counter".into(), CanonicalValue::Int(3))],
                },
                WireOp::Patch {
                    target: EntityTarget::ExternalId("r1".into()),
                    fields: vec![("blob".into(), CanonicalValue::String(big_b.clone()))],
                },
            ])
            .unwrap();
        let d_m1 = &out_m1.summary.as_ref().unwrap().entity_deltas[0];
        assert_eq!(d_m1.before.as_ref().unwrap().fields.get(&f_blob), Some(&CanonicalValue::String(big_a.clone())));
        assert_eq!(d_m1.after.as_ref().unwrap().fields.get(&f_blob), Some(&CanonicalValue::String(big_b.clone())));

        let out_m2 = eng
            .execute_batch(&[
                WireOp::Patch {
                    target: EntityTarget::ExternalId("r1".into()),
                    fields: vec![("blob".into(), CanonicalValue::String(big_a.clone()))],
                },
                WireOp::Patch {
                    target: EntityTarget::ExternalId("r1".into()),
                    fields: vec![("counter".into(), CanonicalValue::Int(4))],
                },
            ])
            .unwrap();
        let d_m2 = &out_m2.summary.as_ref().unwrap().entity_deltas[0];
        assert_eq!(d_m2.before.as_ref().unwrap().fields.get(&f_blob), Some(&CanonicalValue::String(big_b)));
        assert_eq!(d_m2.after.as_ref().unwrap().fields.get(&f_blob), Some(&CanonicalValue::String(big_a.clone())));

        // 2b. Multi-op batch adding a previously-absent optional field `opt` in op 1 then patching `counter` in op 2:
        //     `d.before` MUST NOT gain `opt` (kills `&& -> ||` in `DeltaBatch::record_entity` backfill!).
        let f_opt = eng.schema().type_by_name("Rec").unwrap().field_by_name("opt").unwrap().id;
        let out_m3 = eng
            .execute_batch(&[
                WireOp::Patch {
                    target: EntityTarget::ExternalId("r1".into()),
                    fields: vec![("opt".into(), CanonicalValue::String("re-added".into()))],
                },
                WireOp::Patch {
                    target: EntityTarget::ExternalId("r1".into()),
                    fields: vec![("counter".into(), CanonicalValue::Int(6))],
                },
            ])
            .unwrap();
        let d_m3 = &out_m3.summary.as_ref().unwrap().entity_deltas[0];
        assert!(!d_m3.before.as_ref().unwrap().fields.contains_key(&f_opt), "absent field must not be backfilled");
        assert_eq!(d_m3.after.as_ref().unwrap().fields.get(&f_opt), Some(&CanonicalValue::String("re-added".into())));

        // 3. H2 regression: a `beforeCommit` hook registered ONLY on `Other` must still force full
        //    blob decoding for `Rec` in the same transaction so the hook sees complete `entity_deltas`!
        let other_tid = eng.schema().type_by_name("Other").unwrap().id;
        let mut other_mask = TypeMask::empty();
        other_mask.insert(other_tid);
        let saw_rec_blob = Arc::new(AtomicU64::new(0));
        let saw_clone = Arc::clone(&saw_rec_blob);
        let hook_id = eng.register_before_commit(BeforeCommitHook {
            wants: other_mask,
            callback: Arc::new(move |ctx| {
                for d in ctx.entity_deltas() {
                    if let Some(a) = &d.after
                        && a.header.ext_id == "r1"
                        && a.fields.contains_key(&f_blob)
                    {
                        saw_clone.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(())
            }),
        });
        blob_gets.store(0, Ordering::Relaxed);
        eng.execute_batch(&[
            WireOp::Patch {
                target: EntityTarget::ExternalId("r1".into()),
                fields: vec![("counter".into(), CanonicalValue::Int(5))],
            },
            WireOp::Patch {
                target: EntityTarget::ExternalId("o1".into()),
                fields: vec![("n".into(), CanonicalValue::Int(2))],
            },
        ])
        .unwrap();
        assert_eq!(saw_rec_blob.load(Ordering::Relaxed), 1, "cross-type hook must see full Rec blob");
        assert!(blob_gets.load(Ordering::Relaxed) >= 1, "active hook must disable blob skipping");
        assert!(eng.unregister_before_commit(hook_id));

        // 4. Every indexed field (`Value`, `Order`, `Text`, `Trigram`, `Vector`) and `List<Ref>`
        //    must NEVER be skipped (kills `delete match arm` and `!fd.kind.contains_ref()` mutants!).
        for (idx_field_name, id_suffix) in
            [("idx_val", "iv"), ("idx_ord", "io"), ("idx_txt", "it"), ("idx_tri", "ig"), ("idx_vec", "ie")]
        {
            let eid = format!("r-{id_suffix}");
            eng.execute_batch(&[WireOp::Create {
                type_name: "Rec".into(),
                external_id: Some(eid.clone()),
                fields: vec![
                    ("counter".into(), CanonicalValue::Int(1)),
                    (idx_field_name.into(), CanonicalValue::String("Z".repeat(8192))),
                ],
            }])
            .unwrap();
            blob_gets.store(0, Ordering::Relaxed);
            eng.execute_batch(&[WireOp::Patch {
                target: EntityTarget::ExternalId(eid),
                fields: vec![("counter".into(), CanonicalValue::Int(2))],
            }])
            .unwrap();
            assert!(
                blob_gets.load(Ordering::Relaxed) >= 1,
                "indexed blob field '{idx_field_name}' must NOT be skipped"
            );
        }

        // `List<Ref>` > 4 KiB blob must NOT be skipped!
        let many_refs: Vec<CanonicalValue> = (0..600).map(|_| CanonicalValue::String("o1".into())).collect();
        eng.execute_batch(&[WireOp::Create {
            type_name: "Rec".into(),
            external_id: Some("r-refs".into()),
            fields: vec![("counter".into(), CanonicalValue::Int(1)), ("refs".into(), CanonicalValue::Array(many_refs))],
        }])
        .unwrap();
        blob_gets.store(0, Ordering::Relaxed);
        eng.execute_batch(&[WireOp::Patch {
            target: EntityTarget::ExternalId("r-refs".into()),
            fields: vec![("counter".into(), CanonicalValue::Int(2))],
        }])
        .unwrap();
        assert!(blob_gets.load(Ordering::Relaxed) >= 1, "List<Ref> >4KiB blob must NOT be skipped");

        // Touching the blob field directly must load it (`!unskippable.contains(fid)` / `f.name == fname`).
        blob_gets.store(0, Ordering::Relaxed);
        eng.execute_batch(&[WireOp::Patch {
            target: EntityTarget::ExternalId("r1".into()),
            fields: vec![("blob".into(), CanonicalValue::String("small".into()))],
        }])
        .unwrap();
        assert!(blob_gets.load(Ordering::Relaxed) >= 1, "touched blob field must be loaded");

        // 5. Forced-spilled unindexed field at exact `orig_len == INLINE_BLOB_THRESHOLD` (4096 B = 5 B wire hdr + 4091 B string):
        //    must NOT be skipped (kills `orig_len > INLINE_BLOB_THRESHOLD` `> -> >=` in `decode_row_for_partial_write`!).
        eng.execute_batch(&[WireOp::Create {
            type_name: "Rec".into(),
            external_id: Some("r-exact-4096".into()),
            fields: vec![
                ("counter".into(), CanonicalValue::Int(1)),
                ("blob".into(), CanonicalValue::String("S".repeat(4091))),
                ("p1".into(), CanonicalValue::String("P".repeat(3800))),
                ("p2".into(), CanonicalValue::String("P".repeat(3800))),
                ("p3".into(), CanonicalValue::String("P".repeat(3800))),
                ("p4".into(), CanonicalValue::String("P".repeat(3800))),
            ],
        }])
        .unwrap();
        blob_gets.store(0, Ordering::Relaxed);
        eng.execute_batch(&[WireOp::Patch {
            target: EntityTarget::ExternalId("r-exact-4096".into()),
            fields: vec![("counter".into(), CanonicalValue::Int(2))],
        }])
        .unwrap();
        assert!(blob_gets.load(Ordering::Relaxed) >= 1, "exact 4096 B forced-spill blob must be loaded, not skipped");
    }
}
