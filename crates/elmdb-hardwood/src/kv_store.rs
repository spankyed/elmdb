//! `elmdb_storage::KvStore` (`Send + Sync`) adapter over [`HardwoodStore`].
//!
//! Bridges `hardwood`'s single-threaded door (`!Send` `Db`, `Db::read`, `Db::write`, `Db::begin`
//! lazy read-to-write `Unit`, `Tx::unit`) into `elmdb`'s `Engine<S, OsVfs, SystemClock>` with
//! `#![forbid(unsafe_code)]`, native nested savepoints, exact `hardwood::Seq` (`reads_from_seq`,
//! `Snap::seq`, `Tx::seq`), zero `synced.v2` sidecars (`has_native_durability() == true`), and
//! direct access to all v3 hardwood capabilities (durability worker, replacement/clear/reset/backup,
//! `TREE_FEED` + `changedSince`, native projection cursors, and cross-process wake).

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elmdb_storage::locks::sync::{Arc, AtomicBool, AtomicU64, Condvar, Mutex, Ordering, RwLock};
use elmdb_storage::{
    CommitReceipt, DbFlags, JournalCommitChanges, KvBytes, KvEntry, KvMut, KvRead, KvStore, KvWrite, LockScopeId,
    StorageError, SubDbHandle,
};
use hardwood::{Durability, Ranges, Row, Seq, Snap, Tx, Unit};

use crate::cursors::{
    CursorAdvanceSpec, DumpCursorEntry, StoredCursorValue, advance_cursor_tx, list_cursors_for_dump_snap,
    prune_feed_to_active_cursors_tx, read_cursor_snap, read_cursor_tx, reset_cursor_tx,
};
use crate::durability::DurabilityCallback;
use crate::error::HardwoodError;
use crate::feed::{
    ChangedEntities, ChangedPosition, FeedDeltaEntry, changed_since_snap, changed_since_tx, write_feed_entries_tx,
};
use crate::kv::{HardwoodAccess, HardwoodCursor, HardwoodSnapTxn, HardwoodWriteTxn, SubDbRegistry, WriteSubDbOverlay};
use crate::layout::{seq_to_js_safe, seq_to_u64};
use crate::replace::{BackupReceipt, ReplaceReceipt};
use crate::store::{HardwoodOpenReport, HardwoodStore, OpenMode, check_tx_seq_in_js_safe_range, tx_commit_seq};
use crate::wake::{ExternalChangeListener, ExternalPollOutcome, LocalCommitGuard, WakeShared};

// ---------------------------------------------------------------------------
// Lock-hierarchy-compliant Queue & Oneshot built on `elmdb_storage::locks::sync`
// ---------------------------------------------------------------------------

struct QueueInner<T> {
    items: VecDeque<T>,
    closed: bool,
}

struct Queue<T> {
    state: Mutex<QueueInner<T>>,
    cv: Condvar,
}

impl<T> Queue<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(QueueInner { items: VecDeque::new(), closed: false }), cv: Condvar::new() })
    }

    fn try_send(&self, item: T) -> Result<(), (T, StorageError)> {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err((item, StorageError::Closed));
            }
            guard.items.push_back(item);
        }
        crate::op_counts::record_actor_hop();
        self.cv.notify_one();
        Ok(())
    }

    fn send(&self, item: T) -> Result<(), StorageError> {
        self.try_send(item).map_err(|(_unsent, err)| err)
    }

    /// Locks the oneshot reply mutex BEFORE exposing `tx` to the actor thread so the caller
    /// deterministically enters `cv.wait` before the actor writes the reply, eliminating both
    /// reply-mutex contention and fast-path/slow-path scheduling jitter.
    fn call<R>(&self, build: impl FnOnce(ReplyTx<R>) -> T) -> Result<R, StorageError> {
        let (tx, rx) = oneshot();
        let mut rx_guard = rx.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Err((unsent, err)) = self.try_send(build(tx)) {
            drop(rx_guard);
            drop(unsent);
            return Err(err);
        }
        loop {
            if let Some(val) = rx_guard.value.take() {
                return Ok(val);
            }
            if rx_guard.closed {
                return Err(StorageError::Closed);
            }
            rx_guard = rx.inner.cv.wait(rx_guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn recv(&self) -> Option<T> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = guard.items.pop_front() {
                return Some(item);
            }
            if guard.closed {
                return None;
            }
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn send_and_close(&self, item: T) -> bool {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return false;
            }
            guard.items.push_back(item);
            guard.closed = true;
        }
        self.cv.notify_all();
        true
    }

    fn close(&self) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
        }
        self.cv.notify_all();
    }

    fn close_and_drain(&self) -> Vec<T> {
        let drained: Vec<T> = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.items.drain(..).collect()
        };
        self.cv.notify_all();
        drained
    }
}

struct OneshotState<T> {
    value: Option<T>,
    closed: bool,
}

struct Oneshot<T> {
    state: Mutex<OneshotState<T>>,
    cv: Condvar,
}

struct ReplyTx<T> {
    inner: Arc<Oneshot<T>>,
    sent: bool,
}

struct ReplyRx<T> {
    inner: Arc<Oneshot<T>>,
}

fn oneshot<T>() -> (ReplyTx<T>, ReplyRx<T>) {
    let inner =
        Arc::new(Oneshot { state: Mutex::new(OneshotState { value: None, closed: false }), cv: Condvar::new() });
    (ReplyTx { inner: Arc::clone(&inner), sent: false }, ReplyRx { inner })
}

impl<T> ReplyTx<T> {
    fn send(mut self, val: T) {
        {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.value = Some(val);
            guard.closed = true;
        }
        self.inner.cv.notify_one();
        self.sent = true;
    }
}

impl<T> Drop for ReplyTx<T> {
    fn drop(&mut self) {
        if !self.sent {
            {
                let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.closed = true;
            }
            self.inner.cv.notify_one();
        }
    }
}

impl<T> ReplyRx<T> {
    fn recv(self) -> Result<T, StorageError> {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(val) = guard.value.take() {
                return Ok(val);
            }
            if guard.closed {
                return Err(StorageError::Closed);
            }
            guard = self.inner.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn recv_timeout(self, timeout: Duration) -> Result<T, StorageError> {
        let deadline = Instant::now().checked_add(timeout);
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(val) = guard.value.take() {
                return Ok(val);
            }
            if guard.closed {
                return Err(StorageError::Closed);
            }
            let Some(dl) = deadline else {
                return Err(StorageError::Closed);
            };
            let now = Instant::now();
            if now >= dl {
                return Err(StorageError::Closed);
            }
            let (next_guard, _) =
                self.inner.cv.wait_timeout(guard, dl.saturating_duration_since(now)).unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }
}

// ---------------------------------------------------------------------------
// Actor protocol
// ---------------------------------------------------------------------------

type OwnedBound = (Bound<Vec<u8>>, Bound<Vec<u8>>);
type ChangesResult = Result<Option<Vec<(Seq, Ranges)>>, HardwoodError>;

fn own_bound(b: Bound<&[u8]>) -> Bound<Vec<u8>> {
    match b {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(k) => Bound::Included(k.to_vec()),
        Bound::Excluded(k) => Bound::Excluded(k.to_vec()),
    }
}

fn ref_bound(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(k) => Bound::Included(k.as_slice()),
        Bound::Excluded(k) => Bound::Excluded(k.as_slice()),
    }
}

type OwnedSelectResult = Result<Option<Option<(Vec<u8>, Vec<u8>)>>, StorageError>;
type OwnedScanRangeResult = Result<Option<Vec<elmdb_storage::OwnedKvEntry>>, StorageError>;

enum RoCmd {
    Get {
        db: SubDbHandle,
        key: Vec<u8>,
        reply: ReplyTx<Result<Option<Vec<u8>>, StorageError>>,
    },
    HwGet {
        tree: Vec<u8>,
        key: Vec<u8>,
        reply: ReplyTx<Result<Option<Vec<u8>>, StorageError>>,
    },
    HwScan {
        tree: Vec<u8>,
        range: OwnedBound,
        reverse: bool,
        limit: usize,
        reply: ReplyTx<Result<Vec<Row>, StorageError>>,
    },
    ResolveSubDb {
        db: SubDbHandle,
        reply: ReplyTx<Result<(Vec<u8>, DbFlags), StorageError>>,
    },
    Entries {
        db: SubDbHandle,
        reply: ReplyTx<Result<u64, StorageError>>,
    },
    CountIn {
        db: SubDbHandle,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        reply: ReplyTx<Result<Option<u64>, StorageError>>,
    },
    Rank {
        db: SubDbHandle,
        key: Vec<u8>,
        reply: ReplyTx<Result<Option<u64>, StorageError>>,
    },
    Select {
        db: SubDbHandle,
        n: u64,
        reply: ReplyTx<OwnedSelectResult>,
    },
    ScanRangeBounded {
        db: SubDbHandle,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        reverse: bool,
        limit: usize,
        reply: ReplyTx<OwnedScanRangeResult>,
    },
    OpenSubDbExisting {
        name: String,
        flags: DbFlags,
        reply: ReplyTx<Result<Option<SubDbHandle>, StorageError>>,
    },
    OpenSubDbRo {
        name: String,
        flags: DbFlags,
        reply: ReplyTx<Result<Option<SubDbHandle>, StorageError>>,
    },
    HasCatalog {
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    RangesChangedSince {
        ranges: Ranges,
        since: Seq,
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    IsIntegerKey {
        db: SubDbHandle,
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    ChangedSince {
        types: Vec<String>,
        position: ChangedPosition,
        upper_seq: Seq,
        limit: usize,
        reply: ReplyTx<Result<ChangedEntities, HardwoodError>>,
    },
    ReadCursor {
        name: String,
        reply: ReplyTx<Result<Option<StoredCursorValue>, HardwoodError>>,
    },
    ListCursorsForDump {
        reply: ReplyTx<Result<Vec<DumpCursorEntry>, HardwoodError>>,
    },
    EndRead {
        reply: Option<ReplyTx<Result<(), StorageError>>>,
    },
}

enum BulkLoadMsg {
    Chunk { rows: Vec<(Vec<u8>, Vec<u8>)>, ack: ReplyTx<Result<(), StorageError>> },
    Finish,
}

struct StreamCloseGuard<'a>(&'a Queue<BulkLoadMsg>);

impl Drop for StreamCloseGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.close_and_drain();
    }
}

fn bulk_load_sorted_tx(
    tx: &mut Tx<'_>,
    registry: &RwLock<SubDbRegistry>,
    overlay: &WriteSubDbOverlay,
    db: SubDbHandle,
    stream: &Queue<BulkLoadMsg>,
) -> Result<(), StorageError> {
    let _stream_guard = StreamCloseGuard(stream);
    let (tree, flags) = overlay.resolve_arc_with_registry(registry, db)?;
    let mut loader = tx.load();
    let mut finished = false;
    while let Some(msg) = stream.recv() {
        match msg {
            BulkLoadMsg::Chunk { rows, ack } => {
                let mut err_out = None;
                for (k, v) in rows {
                    match crate::kv::encode_key(flags, &k)
                        .and_then(|enc| loader.put(&enc, &v).map_err(|e| StorageError::from(HardwoodError::from(e))))
                    {
                        Ok(()) => {}
                        Err(err) => {
                            err_out = Some(err);
                            break;
                        }
                    }
                }
                if let Some(err) = err_out {
                    ack.send(Err(err));
                    return Ok(());
                }
                ack.send(Ok(()));
            }
            BulkLoadMsg::Finish => {
                finished = true;
                break;
            }
        }
    }
    if !finished {
        // Producer aborted mid-stream; drop `loader` cleanly without modifying `tree`.
        return Ok(());
    }
    let loaded = loader.seal().map_err(|e| StorageError::from(HardwoodError::from(e)))?;
    let _ = tx.drop_tree(&tree).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
    tx.plant(&tree, &loaded).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
    Ok(())
}

enum WriteCmd {
    Get {
        db: SubDbHandle,
        key: Vec<u8>,
        reply: ReplyTx<Result<Option<Vec<u8>>, StorageError>>,
    },
    HwGet {
        tree: Vec<u8>,
        key: Vec<u8>,
        reply: ReplyTx<Result<Option<Vec<u8>>, StorageError>>,
    },
    HwScan {
        tree: Vec<u8>,
        range: OwnedBound,
        reverse: bool,
        limit: usize,
        reply: ReplyTx<Result<Vec<Row>, StorageError>>,
    },
    ResolveSubDb {
        db: SubDbHandle,
        reply: ReplyTx<Result<(Vec<u8>, DbFlags), StorageError>>,
    },
    Entries {
        db: SubDbHandle,
        reply: ReplyTx<Result<u64, StorageError>>,
    },
    CountIn {
        db: SubDbHandle,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        reply: ReplyTx<Result<Option<u64>, StorageError>>,
    },
    Rank {
        db: SubDbHandle,
        key: Vec<u8>,
        reply: ReplyTx<Result<Option<u64>, StorageError>>,
    },
    Select {
        db: SubDbHandle,
        n: u64,
        reply: ReplyTx<OwnedSelectResult>,
    },
    ScanRangeBounded {
        db: SubDbHandle,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        reverse: bool,
        limit: usize,
        reply: ReplyTx<OwnedScanRangeResult>,
    },
    OpenSubDbExisting {
        name: String,
        flags: DbFlags,
        reply: ReplyTx<Result<Option<SubDbHandle>, StorageError>>,
    },
    OpenSubDb {
        name: String,
        flags: DbFlags,
        reply: ReplyTx<Result<SubDbHandle, StorageError>>,
    },
    IsIntegerKey {
        db: SubDbHandle,
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    Put {
        db: SubDbHandle,
        key: Vec<u8>,
        val: Vec<u8>,
        reply: ReplyTx<Result<(), StorageError>>,
    },
    PutNoOverwrite {
        db: SubDbHandle,
        key: Vec<u8>,
        val: Vec<u8>,
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    Del {
        db: SubDbHandle,
        key: Vec<u8>,
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    Truncate {
        db: SubDbHandle,
        reply: ReplyTx<Result<(), StorageError>>,
    },
    DropSubDb {
        name: String,
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    DeleteRange {
        db: SubDbHandle,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        reply: ReplyTx<Result<u64, StorageError>>,
    },
    BeginSavepoint {
        reply: ReplyTx<Result<u32, StorageError>>,
    },
    CommitSavepoint {
        reply: ReplyTx<Result<(), StorageError>>,
    },
    AbortSavepoint {
        reply: ReplyTx<Result<(), StorageError>>,
    },
    CommitRoot {
        reply: ReplyTx<Result<CommitReceipt, StorageError>>,
    },
    AbortRoot,
    // Hardwood v3 in-unit operations
    ChangedSince {
        types: Vec<String>,
        position: ChangedPosition,
        upper_seq: Seq,
        limit: usize,
        reply: ReplyTx<Result<ChangedEntities, HardwoodError>>,
    },
    ReadCursor {
        name: String,
        reply: ReplyTx<Result<Option<StoredCursorValue>, HardwoodError>>,
    },
    AdvanceCursor {
        name: String,
        expected: Option<StoredCursorValue>,
        spec: CursorAdvanceSpec,
        reply: ReplyTx<Result<StoredCursorValue, HardwoodError>>,
    },
    ResetCursor {
        name: String,
        reply: ReplyTx<Result<bool, HardwoodError>>,
    },
    WriteFeedEntries {
        commit_seq: Seq,
        entries: Vec<FeedDeltaEntry>,
        reply: ReplyTx<Result<usize, HardwoodError>>,
    },
    PruneFeedToActiveCursors {
        reply: ReplyTx<Result<Option<Seq>, HardwoodError>>,
    },
    MarkMaintains {
        reply: ReplyTx<Result<(), HardwoodError>>,
    },
    EnsureWriteUpgraded {
        reply: ReplyTx<Result<u64, HardwoodError>>,
    },
    CheckPoison {
        reply: ReplyTx<Option<StorageError>>,
    },
    ReplaceSubDbSorted {
        db: SubDbHandle,
        stream: Arc<Queue<BulkLoadMsg>>,
        reply: ReplyTx<Result<(), StorageError>>,
    },
    Holds {
        seq: Seq,
        reply: ReplyTx<Result<(bool, u64, u64), HardwoodError>>,
    },
}

struct WriteStartInfo {
    reads_from: u64,
    commit_seq: Option<u64>,
}

type ReplaceSourceValidator = Box<dyn FnOnce(&mut hardwood::Snap<'_>) -> Result<(), HardwoodError> + Send>;

enum ActorCmd {
    BeginRead {
        kept: bool,
        ro_queue: Arc<Queue<RoCmd>>,
        reply: ReplyTx<Result<u64, StorageError>>,
    },
    BeginWrite {
        unit_queue: Arc<Queue<WriteCmd>>,
        reply: ReplyTx<Result<WriteStartInfo, StorageError>>,
    },
    BeginLazyUnit {
        unit_queue: Arc<Queue<WriteCmd>>,
        reply: ReplyTx<Result<WriteStartInfo, StorageError>>,
    },
    Committed {
        reply: ReplyTx<Result<Seq, HardwoodError>>,
    },
    Durable {
        seq: Seq,
        reply: ReplyTx<Result<Durability, HardwoodError>>,
    },
    WaitDurableAsync {
        seq: Seq,
        cb: DurabilityCallback,
    },
    SyncCommitted {
        reply: ReplyTx<Result<(), StorageError>>,
    },
    SyncSeq {
        seq: Seq,
        reply: ReplyTx<Result<(), StorageError>>,
    },
    HasUnsynced {
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    ReplaceWithDir {
        source_dir: PathBuf,
        validate: Option<ReplaceSourceValidator>,
        reply: ReplyTx<Result<ReplaceReceipt, HardwoodError>>,
    },
    ClearWithMeta {
        preserve_trees: Vec<Vec<u8>>,
        preserve_meta_keys: Vec<Vec<u8>>,
        reply: ReplyTx<Result<ReplaceReceipt, HardwoodError>>,
    },
    ResetAll {
        reply: ReplyTx<Result<ReplaceReceipt, HardwoodError>>,
    },
    BackupTo {
        target_dir: PathBuf,
        reply: ReplyTx<Result<BackupReceipt, HardwoodError>>,
    },
    ReplacedElsewhere {
        reply: ReplyTx<Result<Option<u64>, HardwoodError>>,
    },
    AdoptReplacement {
        epoch: u64,
        reply: ReplyTx<Result<bool, HardwoodError>>,
    },
    ChangedSince {
        types: Vec<String>,
        position: ChangedPosition,
        limit: usize,
        reply: ReplyTx<Result<ChangedEntities, HardwoodError>>,
    },
    ReadCursor {
        name: String,
        reply: ReplyTx<Result<Option<StoredCursorValue>, HardwoodError>>,
    },
    ResetCursorStandalone {
        name: String,
        reply: ReplyTx<Result<bool, HardwoodError>>,
    },
    PruneUnretainedFeedMaint {
        unpinned_max_rows: Option<u64>,
        reply: ReplyTx<Result<Option<Seq>, HardwoodError>>,
    },
    OnFoundElsewhere {
        listener: ExternalChangeListener,
        reply: ReplyTx<Result<u64, HardwoodError>>,
    },
    ChangedElsewhere {
        reply: ReplyTx<Result<bool, HardwoodError>>,
    },
    PollExternalChanges {
        reply: ReplyTx<Result<ExternalPollOutcome, HardwoodError>>,
    },
    Changes {
        after: Seq,
        reply: ReplyTx<ChangesResult>,
    },
    RefreshReadOnly {
        reply: ReplyTx<Result<(), HardwoodError>>,
    },
    Shutdown {
        reply: ReplyTx<()>,
    },
}

enum WriteLoopExit {
    CommitSavepoint(ReplyTx<Result<(), StorageError>>),
    CommitRoot(ReplyTx<Result<CommitReceipt, StorageError>>),
}

enum WriteLoopErr {
    AbortSavepoint(ReplyTx<Result<(), StorageError>>),
    AbortRoot,
    Hardwood(HardwoodError),
}

impl From<HardwoodError> for WriteLoopErr {
    fn from(err: HardwoodError) -> Self {
        Self::Hardwood(err)
    }
}

impl From<hardwood::Error> for WriteLoopErr {
    fn from(err: hardwood::Error) -> Self {
        Self::Hardwood(HardwoodError::from(err))
    }
}

fn run_ro_loop(
    snap: &mut Snap<'_>,
    registry: &RwLock<SubDbRegistry>,
    snap_seq: Seq,
    trimmed_through: Option<Seq>,
    queue: &Queue<RoCmd>,
) -> Option<ReplyTx<Result<(), StorageError>>> {
    while let Some(cmd) = queue.recv() {
        match cmd {
            RoCmd::Get { db, key, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                let res = txn.get(db, &key).map(|opt| opt.map(|v| v.into_owned()));
                reply.send(res);
            }
            RoCmd::HwGet { tree, key, reply } => {
                crate::op_counts::record_hw_get(&tree);
                let res = snap.get(&tree, &key).map_err(|e| StorageError::from(HardwoodError::from(e)));
                reply.send(res);
            }
            RoCmd::HwScan { tree, range, reverse, limit, reply } => {
                let res =
                    snap.scan(&tree, &range, reverse, limit).map_err(|e| StorageError::from(HardwoodError::from(e)));
                if let Ok(ref rows) = res {
                    crate::op_counts::record_hw_scan(rows.len());
                }
                reply.send(res);
            }
            RoCmd::ResolveSubDb { db, reply } => {
                reply.send(registry.read().unwrap_or_else(|e| e.into_inner()).resolve(db));
            }
            RoCmd::Entries { db, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.entries(db));
            }
            RoCmd::CountIn { db, start, end, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.count_in(db, ref_bound(&start), ref_bound(&end)));
            }
            RoCmd::Rank { db, key, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.rank(db, &key));
            }
            RoCmd::Select { db, n, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                let res =
                    txn.select(db, n).map(|opt| opt.map(|inner| inner.map(|(k, v)| (k.into_owned(), v.into_owned()))));
                reply.send(res);
            }
            RoCmd::ScanRangeBounded { db, start, end, reverse, limit, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.scan_range_bounded(db, ref_bound(&start), ref_bound(&end), reverse, limit));
            }
            RoCmd::OpenSubDbExisting { name, flags, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.open_subdb_existing(&name, flags));
            }
            RoCmd::OpenSubDbRo { name, flags, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.open_subdb_ro(&name, flags));
            }
            RoCmd::HasCatalog { reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.has_catalog());
            }
            RoCmd::RangesChangedSince { ranges, since, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.ranges_changed_since(&ranges, since));
            }
            RoCmd::IsIntegerKey { db, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.is_integer_key(db));
            }
            RoCmd::ChangedSince { types, position, upper_seq, limit, reply } => {
                let refs: Vec<&str> = types.iter().map(String::as_str).collect();
                reply.send(changed_since_snap(snap, &refs, &position, upper_seq, limit, trimmed_through));
            }
            RoCmd::ReadCursor { name, reply } => {
                reply.send(read_cursor_snap(snap, &name));
            }
            RoCmd::ListCursorsForDump { reply } => {
                reply.send(list_cursors_for_dump_snap(snap));
            }
            RoCmd::EndRead { reply } => return reply,
        }
    }
    None
}

fn run_write_loop(
    tx: &mut Tx<'_>,
    registry: &RwLock<SubDbRegistry>,
    overlay: &mut WriteSubDbOverlay,
    commit_seq: u64,
    trimmed_through: Option<Seq>,
    depth: u32,
    queue: &Queue<WriteCmd>,
) -> Result<WriteLoopExit, WriteLoopErr> {
    while let Some(cmd) = queue.recv() {
        match cmd {
            WriteCmd::Get { db, key, reply } => {
                let ov = std::mem::take(overlay);
                let txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.get(db, &key).map(|opt| opt.map(|v| v.into_owned()));
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::HwGet { tree, key, reply } => {
                crate::op_counts::record_hw_get(&tree);
                let res = tx.get(&tree, &key).map_err(|e| StorageError::from(HardwoodError::from(e)));
                reply.send(res);
            }
            WriteCmd::HwScan { tree, range, reverse, limit, reply } => {
                let res =
                    tx.scan(&tree, &range, reverse, limit).map_err(|e| StorageError::from(HardwoodError::from(e)));
                if let Ok(ref rows) = res {
                    crate::op_counts::record_hw_scan(rows.len());
                }
                reply.send(res);
            }
            WriteCmd::ResolveSubDb { db, reply } => {
                reply.send(overlay.resolve_arc_with_registry(registry, db).map(|(t, f)| (t.to_vec(), f)));
            }
            WriteCmd::Entries { db, reply } => {
                let ov = std::mem::take(overlay);
                let txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.entries(db);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::CountIn { db, start, end, reply } => {
                let ov = std::mem::take(overlay);
                let txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.count_in(db, ref_bound(&start), ref_bound(&end));
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::Rank { db, key, reply } => {
                let ov = std::mem::take(overlay);
                let txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.rank(db, &key);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::Select { db, n, reply } => {
                let ov = std::mem::take(overlay);
                let txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res =
                    txn.select(db, n).map(|opt| opt.map(|inner| inner.map(|(k, v)| (k.into_owned(), v.into_owned()))));
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::ScanRangeBounded { db, start, end, reverse, limit, reply } => {
                let ov = std::mem::take(overlay);
                let txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.scan_range_bounded(db, ref_bound(&start), ref_bound(&end), reverse, limit);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::OpenSubDbExisting { name, flags, reply } => {
                let ov = std::mem::take(overlay);
                let txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.open_subdb_existing(&name, flags);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::OpenSubDb { name, flags, reply } => {
                let ov = std::mem::take(overlay);
                let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.open_subdb(&name, flags);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::IsIntegerKey { db, reply } => {
                reply.send(overlay.resolve_arc_with_registry(registry, db).map(|(_, f)| f.integer_key));
            }
            WriteCmd::Put { db, key, val, reply } => {
                let ov = std::mem::take(overlay);
                let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.put(db, &key, &val);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::PutNoOverwrite { db, key, val, reply } => {
                let ov = std::mem::take(overlay);
                let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.put_no_overwrite(db, &key, &val);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::Del { db, key, reply } => {
                let ov = std::mem::take(overlay);
                let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.del(db, &key);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::Truncate { db, reply } => {
                let ov = std::mem::take(overlay);
                let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.truncate(db);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::DropSubDb { name, reply } => {
                let ov = std::mem::take(overlay);
                let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.drop_subdb(&name);
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::DeleteRange { db, start, end, reply } => {
                let ov = std::mem::take(overlay);
                let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, ov, commit_seq);
                let res = txn.delete_range(db, ref_bound(&start), ref_bound(&end));
                *overlay = txn.into_overlay();
                reply.send(res);
            }
            WriteCmd::BeginSavepoint { reply } => {
                let ov_mark = overlay.checkpoint();
                let next_depth = depth + 1;
                match tx.unit(|inner_tx| {
                    reply.send(Ok(next_depth));
                    run_write_loop(inner_tx, registry, overlay, commit_seq, trimmed_through, next_depth, queue)
                }) {
                    Ok(WriteLoopExit::CommitSavepoint(sp_reply)) => {
                        sp_reply.send(Ok(()));
                    }
                    Ok(WriteLoopExit::CommitRoot(root_reply)) => {
                        overlay.rollback_to(ov_mark);
                        root_reply.send(Err(StorageError::SavepointMismatch { expected: 0, actual: next_depth }));
                        return Err(WriteLoopErr::AbortRoot);
                    }
                    Err(WriteLoopErr::AbortSavepoint(sp_reply)) => {
                        overlay.rollback_to(ov_mark);
                        sp_reply.send(Ok(()));
                    }
                    Err(WriteLoopErr::AbortRoot) => {
                        overlay.rollback_to(ov_mark);
                        return Err(WriteLoopErr::AbortRoot);
                    }
                    Err(WriteLoopErr::Hardwood(err)) => {
                        overlay.rollback_to(ov_mark);
                        return Err(WriteLoopErr::Hardwood(err));
                    }
                }
            }
            WriteCmd::CommitSavepoint { reply } => {
                if depth == 0 {
                    reply.send(Err(StorageError::SavepointMismatch { expected: 1, actual: 0 }));
                    continue;
                }
                return Ok(WriteLoopExit::CommitSavepoint(reply));
            }
            WriteCmd::AbortSavepoint { reply } => {
                if depth == 0 {
                    reply.send(Err(StorageError::SavepointMismatch { expected: 1, actual: 0 }));
                    continue;
                }
                return Err(WriteLoopErr::AbortSavepoint(reply));
            }
            WriteCmd::CommitRoot { reply } => {
                if depth != 0 {
                    reply.send(Err(StorageError::SavepointMismatch { expected: 0, actual: depth }));
                    continue;
                }
                return Ok(WriteLoopExit::CommitRoot(reply));
            }
            WriteCmd::AbortRoot => {
                return Err(WriteLoopErr::AbortRoot);
            }
            WriteCmd::ChangedSince { types, position, upper_seq, limit, reply } => {
                let refs: Vec<&str> = types.iter().map(String::as_str).collect();
                reply.send(changed_since_tx(tx, &refs, &position, upper_seq, limit, trimmed_through));
            }
            WriteCmd::ReadCursor { name, reply } => {
                reply.send(read_cursor_tx(tx, &name));
            }
            WriteCmd::AdvanceCursor { name, expected, spec, reply } => {
                reply.send(advance_cursor_tx(tx, &name, expected.as_ref(), &spec));
            }
            WriteCmd::ResetCursor { name, reply } => {
                reply.send(reset_cursor_tx(tx, &name));
            }
            WriteCmd::WriteFeedEntries { commit_seq, entries, reply } => {
                reply.send(write_feed_entries_tx(tx, commit_seq, &entries));
            }
            WriteCmd::PruneFeedToActiveCursors { reply } => {
                reply.send(prune_feed_to_active_cursors_tx(tx));
            }
            WriteCmd::MarkMaintains { reply } => {
                reply.send(tx.maintains().map_err(HardwoodError::from));
            }
            WriteCmd::EnsureWriteUpgraded { reply } => {
                reply.send(Ok(commit_seq));
            }
            WriteCmd::CheckPoison { reply } => {
                reply.send(None);
            }
            WriteCmd::ReplaceSubDbSorted { db, stream, reply } => {
                reply.send(bulk_load_sorted_tx(tx, registry, overlay, db, &stream));
            }
            WriteCmd::Holds { seq, reply } => {
                let res = (|| -> Result<(bool, u64, u64), HardwoodError> {
                    let rf = seq_to_js_safe(tx.reads_from()?)?;
                    let tx_seq = tx.seq()?;
                    let cseq = seq_to_js_safe(tx_seq)?;
                    let held = seq != tx_seq && tx.holds(seq)?;
                    Ok((held, rf, cseq))
                })();
                reply.send(res);
            }
        }
    }
    Err(WriteLoopErr::AbortRoot)
}

#[derive(Clone)]
enum UnitPoison {
    DataReplaced { known_epoch: u64, current_epoch: u64 },
    WriteConflict(String),
    SnapshotExpired(String),
    Other(String),
}

impl UnitPoison {
    fn to_hardwood_error(&self) -> HardwoodError {
        match self {
            Self::DataReplaced { known_epoch, current_epoch } => {
                HardwoodError::DataReplaced { known_epoch: *known_epoch, current_epoch: *current_epoch }
            }
            Self::WriteConflict(msg) => HardwoodError::WriteConflict(msg.clone()),
            Self::SnapshotExpired(msg) => HardwoodError::SnapshotExpired(msg.clone()),
            Self::Other(msg) => HardwoodError::Poisoned(msg.clone()),
        }
    }

    fn to_storage_error(&self) -> StorageError {
        StorageError::from(self.to_hardwood_error())
    }
}

enum LazyDoorErr<E> {
    Hardwood(hardwood::Error),
    Inner(E),
}

impl<E> From<hardwood::Error> for LazyDoorErr<E> {
    fn from(err: hardwood::Error) -> Self {
        Self::Hardwood(err)
    }
}

fn classify_unit_refusal(store: &HardwoodStore, err: hardwood::Error) -> UnitPoison {
    if matches!(err, hardwood::Error::Changed | hardwood::Error::Expired)
        && let Ok(Some(current_epoch)) = store.replaced_elsewhere()
    {
        return UnitPoison::DataReplaced { known_epoch: store.known_replacement_epoch(), current_epoch };
    }
    match err {
        hardwood::Error::Changed => UnitPoison::WriteConflict(err.to_string()),
        hardwood::Error::Expired => UnitPoison::SnapshotExpired(err.to_string()),
        other => UnitPoison::Other(other.to_string()),
    }
}

struct LazyUnitState<'a> {
    store: &'a HardwoodStore,
    overlay: WriteSubDbOverlay,
    unit: Option<Unit<'a>>,
    snap_seq: Seq,
    upgraded_commit_seq: Option<u64>,
    reads_from_upgrade: Seq,
    local_guard: Option<LocalCommitGuard>,
    sp_marks: Vec<(usize, usize)>,
    poison: Option<UnitPoison>,
}

impl<'a> LazyUnitState<'a> {
    fn abort_inner(&mut self) {
        if let Some(lg) = self.local_guard.take() {
            lg.clear_in_flight();
        }
        if let Some(u) = self.unit.take() {
            let _ = u.abort();
        }
        self.overlay = WriteSubDbOverlay::new();
    }

    fn poison_with(&mut self, poison: UnitPoison) -> StorageError {
        let err = poison.to_storage_error();
        self.abort_inner();
        self.poison = Some(poison);
        err
    }

    fn ensure_upgraded(&mut self) -> Result<u64, StorageError> {
        self.ensure_upgraded_hw().map_err(StorageError::from)
    }

    fn ensure_upgraded_hw(&mut self) -> Result<u64, HardwoodError> {
        if let Some(ref p) = self.poison {
            return Err(p.to_hardwood_error());
        }
        if let Some(cseq) = self.upgraded_commit_seq {
            return Ok(cseq);
        }
        let Some(u) = self.unit.as_mut() else {
            return Err(HardwoodError::Closed);
        };
        let store = self.store;
        match u.write(|tx| {
            let (base, next) = check_tx_seq_in_js_safe_range(tx).map_err(LazyDoorErr::Inner)?;
            store.check_replacement_fence_tx(tx).map_err(LazyDoorErr::Inner)?;
            Ok::<_, LazyDoorErr<HardwoodError>>((base, next))
        }) {
            Ok((base, next)) => {
                let cseq = match seq_to_js_safe(next) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = self.poison_with(UnitPoison::Other(err.to_string()));
                        return Err(err);
                    }
                };
                let lg = store.begin_local_commit_guard();
                lg.mark_in_flight(next);
                self.local_guard = Some(lg);
                self.reads_from_upgrade = base;
                self.upgraded_commit_seq = Some(cseq);
                Ok(cseq)
            }
            Err(LazyDoorErr::Hardwood(hw_err)) => {
                // `Unit::writing` already transitioned `unit` to `Is::Ended` on `Changed` / `Expired`.
                let _ = self.unit.take().map(Unit::abort);
                let poison = classify_unit_refusal(store, hw_err);
                let err = poison.to_hardwood_error();
                let _ = self.poison_with(poison);
                Err(err)
            }
            Err(LazyDoorErr::Inner(HardwoodError::DataReplaced { known_epoch, current_epoch })) => {
                let poison = UnitPoison::DataReplaced { known_epoch, current_epoch };
                let err = poison.to_hardwood_error();
                let _ = self.poison_with(poison);
                Err(err)
            }
            Err(LazyDoorErr::Inner(err)) => {
                let msg = err.to_string();
                self.abort_inner();
                self.poison = Some(UnitPoison::Other(msg));
                Err(err)
            }
        }
    }

    fn run_read<T, E>(&mut self, f: impl FnOnce(&mut Snap<'_>, &WriteSubDbOverlay) -> Result<T, E>) -> Result<T, E>
    where
        E: From<StorageError>,
    {
        if let Some(ref p) = self.poison {
            return Err(E::from(p.to_storage_error()));
        }
        let Some(u) = self.unit.as_mut() else {
            return Err(E::from(StorageError::Closed));
        };
        let overlay = &self.overlay;
        match u.read(|snap| {
            let out = f(snap, overlay).map_err(LazyDoorErr::Inner);
            crate::op_counts::record_pages_read_with(|| snap.pages_read());
            out
        }) {
            Ok(v) => Ok(v),
            Err(LazyDoorErr::Hardwood(hw_err)) => {
                if matches!(hw_err, hardwood::Error::Expired | hardwood::Error::Changed) {
                    let _ = self.unit.take().map(Unit::abort);
                    let poison = classify_unit_refusal(self.store, hw_err);
                    Err(E::from(self.poison_with(poison)))
                } else {
                    Err(E::from(StorageError::from(HardwoodError::from(hw_err))))
                }
            }
            Err(LazyDoorErr::Inner(err)) => Err(err),
        }
    }

    fn run_write_storage<T>(
        &mut self,
        f: impl FnOnce(&mut Tx<'_>, &mut WriteSubDbOverlay, u64) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let cseq = self.ensure_upgraded()?;
        let Some(u) = self.unit.as_mut() else {
            return Err(StorageError::Closed);
        };
        let overlay = &mut self.overlay;
        match u.write(|tx| f(tx, overlay, cseq).map_err(LazyDoorErr::Inner)) {
            Ok(v) => Ok(v),
            Err(LazyDoorErr::Hardwood(hw_err)) => Err(StorageError::from(HardwoodError::from(hw_err))),
            Err(LazyDoorErr::Inner(err)) => Err(err),
        }
    }

    fn run_write_hw<T>(&mut self, f: impl FnOnce(&mut Tx<'_>) -> Result<T, HardwoodError>) -> Result<T, HardwoodError> {
        if let Some(ref p) = self.poison {
            return Err(p.to_hardwood_error());
        }
        if self.upgraded_commit_seq.is_none() {
            let _ = self.ensure_upgraded_hw()?;
        }
        let Some(u) = self.unit.as_mut() else {
            return Err(HardwoodError::Closed);
        };
        match u.write(|tx| f(tx).map_err(LazyDoorErr::Inner)) {
            Ok(v) => Ok(v),
            Err(LazyDoorErr::Hardwood(hw_err)) => Err(HardwoodError::from(hw_err)),
            Err(LazyDoorErr::Inner(err)) => Err(err),
        }
    }
}

fn run_lazy_unit_loop(
    store: &HardwoodStore,
    trimmed_through: Option<Seq>,
    queue: &Queue<WriteCmd>,
    start_reply: ReplyTx<Result<WriteStartInfo, StorageError>>,
) {
    let mut unit = match store.begin_unit() {
        Ok(u) => u,
        Err(err) => {
            start_reply.send(Err(StorageError::from(err)));
            return;
        }
    };
    crate::op_counts::record_snapshot();
    let snap_seq = match unit.read(|snap| Ok::<_, HardwoodError>(snap.seq()?)) {
        Ok(s) => s,
        Err(err) => {
            let _ = unit.abort();
            start_reply.send(Err(StorageError::from(err)));
            return;
        }
    };
    let reads_from = match seq_to_js_safe(snap_seq) {
        Ok(v) => v,
        Err(err) => {
            let _ = unit.abort();
            start_reply.send(Err(StorageError::from(err)));
            return;
        }
    };
    start_reply.send(Ok(WriteStartInfo { reads_from, commit_seq: None }));

    let registry = store.registry();
    let mut state = LazyUnitState {
        store,
        overlay: WriteSubDbOverlay::new(),
        unit: Some(unit),
        snap_seq,
        upgraded_commit_seq: None,
        reads_from_upgrade: Seq::NONE,
        local_guard: None,
        sp_marks: Vec::new(),
        poison: None,
    };

    while let Some(cmd) = queue.recv() {
        match cmd {
            WriteCmd::Get { db, key, reply } => {
                let seq = state.snap_seq;
                let res = state.run_read(|snap, ov| {
                    let txn = HardwoodSnapTxn::new_with_overlay(snap, registry, ov, seq);
                    txn.get(db, &key).map(|opt| opt.map(|v| v.into_owned()))
                });
                reply.send(res);
            }
            WriteCmd::HwGet { tree, key, reply } => {
                let res = state.run_read(|snap, _ov| {
                    crate::op_counts::record_hw_get(&tree);
                    snap.get(&tree, &key).map_err(|e| StorageError::from(HardwoodError::from(e)))
                });
                reply.send(res);
            }
            WriteCmd::HwScan { tree, range, reverse, limit, reply } => {
                let res = state.run_read(|snap, _ov| {
                    let rows = snap
                        .scan(&tree, &range, reverse, limit)
                        .map_err(|e| StorageError::from(HardwoodError::from(e)))?;
                    crate::op_counts::record_hw_scan(rows.len());
                    Ok(rows)
                });
                reply.send(res);
            }
            WriteCmd::ResolveSubDb { db, reply } => {
                if let Some(ref p) = state.poison {
                    reply.send(Err(p.to_storage_error()));
                } else {
                    reply.send(state.overlay.resolve_arc_with_registry(registry, db).map(|(t, f)| (t.to_vec(), f)));
                }
            }
            WriteCmd::Entries { db, reply } => {
                let seq = state.snap_seq;
                let res = state.run_read(|snap, ov| {
                    let txn = HardwoodSnapTxn::new_with_overlay(snap, registry, ov, seq);
                    txn.entries(db)
                });
                reply.send(res);
            }
            WriteCmd::CountIn { db, start, end, reply } => {
                let seq = state.snap_seq;
                let res = state.run_read(|snap, ov| {
                    let txn = HardwoodSnapTxn::new_with_overlay(snap, registry, ov, seq);
                    txn.count_in(db, ref_bound(&start), ref_bound(&end))
                });
                reply.send(res);
            }
            WriteCmd::Rank { db, key, reply } => {
                let seq = state.snap_seq;
                let res = state.run_read(|snap, ov| {
                    let txn = HardwoodSnapTxn::new_with_overlay(snap, registry, ov, seq);
                    txn.rank(db, &key)
                });
                reply.send(res);
            }
            WriteCmd::Select { db, n, reply } => {
                let seq = state.snap_seq;
                let res = state.run_read(|snap, ov| {
                    let txn = HardwoodSnapTxn::new_with_overlay(snap, registry, ov, seq);
                    txn.select(db, n).map(|opt| opt.map(|inner| inner.map(|(k, v)| (k.into_owned(), v.into_owned()))))
                });
                reply.send(res);
            }
            WriteCmd::ScanRangeBounded { db, start, end, reverse, limit, reply } => {
                let seq = state.snap_seq;
                let res = state.run_read(|snap, ov| {
                    let txn = HardwoodSnapTxn::new_with_overlay(snap, registry, ov, seq);
                    txn.scan_range_bounded(db, ref_bound(&start), ref_bound(&end), reverse, limit)
                });
                reply.send(res);
            }
            WriteCmd::OpenSubDbExisting { name, flags, reply } => {
                let exists = state.run_read(|snap, _ov| {
                    crate::layout::validate_tree_name(name.as_bytes()).map_err(StorageError::from)?;
                    Ok(snap.made(name.as_bytes()).map_err(|e| StorageError::from(HardwoodError::from(e)))?.is_some())
                });
                let res = match exists {
                    Ok(true) => state.overlay.insert_or_get(registry, &name, flags).map(Some),
                    Ok(false) => Ok(None),
                    Err(e) => Err(e),
                };
                reply.send(res);
            }
            WriteCmd::IsIntegerKey { db, reply } => {
                if let Some(ref p) = state.poison {
                    reply.send(Err(p.to_storage_error()));
                } else {
                    reply.send(state.overlay.resolve_arc_with_registry(registry, db).map(|(_, f)| f.integer_key));
                }
            }
            WriteCmd::ChangedSince { types, position, upper_seq, limit, reply } => {
                let refs: Vec<&str> = types.iter().map(String::as_str).collect();
                if let Some(ref p) = state.poison {
                    reply.send(Err(p.to_hardwood_error()));
                    continue;
                }
                let Some(u) = state.unit.as_mut() else {
                    reply.send(Err(HardwoodError::Closed));
                    continue;
                };
                let res = match u.read(|snap| {
                    changed_since_snap(snap, &refs, &position, upper_seq, limit, trimmed_through)
                        .map_err(LazyDoorErr::Inner)
                }) {
                    Ok(page) => Ok(page),
                    Err(LazyDoorErr::Hardwood(hw_err)) => {
                        if matches!(hw_err, hardwood::Error::Expired | hardwood::Error::Changed) {
                            let _ = state.unit.take().map(Unit::abort);
                            let poison = classify_unit_refusal(store, hw_err);
                            let hw = poison.to_hardwood_error();
                            let _ = state.poison_with(poison);
                            Err(hw)
                        } else {
                            Err(HardwoodError::from(hw_err))
                        }
                    }
                    Err(LazyDoorErr::Inner(err)) => Err(err),
                };
                reply.send(res);
            }
            WriteCmd::ReadCursor { name, reply } => {
                if let Some(ref p) = state.poison {
                    reply.send(Err(p.to_hardwood_error()));
                    continue;
                }
                let Some(u) = state.unit.as_mut() else {
                    reply.send(Err(HardwoodError::Closed));
                    continue;
                };
                let res = match u.read(|snap| read_cursor_snap(snap, &name).map_err(LazyDoorErr::Inner)) {
                    Ok(v) => Ok(v),
                    Err(LazyDoorErr::Hardwood(hw_err)) => {
                        if matches!(hw_err, hardwood::Error::Expired | hardwood::Error::Changed) {
                            let _ = state.unit.take().map(Unit::abort);
                            let poison = classify_unit_refusal(store, hw_err);
                            let hw = poison.to_hardwood_error();
                            let _ = state.poison_with(poison);
                            Err(hw)
                        } else {
                            Err(HardwoodError::from(hw_err))
                        }
                    }
                    Err(LazyDoorErr::Inner(err)) => Err(err),
                };
                reply.send(res);
            }
            WriteCmd::EnsureWriteUpgraded { reply } => {
                reply.send(state.ensure_upgraded_hw());
            }
            WriteCmd::CheckPoison { reply } => {
                reply.send(state.poison.as_ref().map(UnitPoison::to_storage_error));
            }
            WriteCmd::ReplaceSubDbSorted { db, stream, reply } => {
                let _stream_guard = StreamCloseGuard(&stream);
                let res = state.run_write_storage(|tx, ov, _cseq| bulk_load_sorted_tx(tx, registry, ov, db, &stream));
                reply.send(res);
            }
            WriteCmd::OpenSubDb { name, flags, reply } => {
                let res = state.run_write_storage(|tx, ov, cseq| {
                    let owned_ov = std::mem::take(ov);
                    let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, owned_ov, cseq);
                    let out = txn.open_subdb(&name, flags);
                    *ov = txn.into_overlay();
                    out
                });
                reply.send(res);
            }
            WriteCmd::Put { db, key, val, reply } => {
                let res = state.run_write_storage(|tx, ov, cseq| {
                    let owned_ov = std::mem::take(ov);
                    let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, owned_ov, cseq);
                    let out = txn.put(db, &key, &val);
                    *ov = txn.into_overlay();
                    out
                });
                reply.send(res);
            }
            WriteCmd::PutNoOverwrite { db, key, val, reply } => {
                let res = state.run_write_storage(|tx, ov, cseq| {
                    let owned_ov = std::mem::take(ov);
                    let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, owned_ov, cseq);
                    let out = txn.put_no_overwrite(db, &key, &val);
                    *ov = txn.into_overlay();
                    out
                });
                reply.send(res);
            }
            WriteCmd::Del { db, key, reply } => {
                let res = state.run_write_storage(|tx, ov, cseq| {
                    let owned_ov = std::mem::take(ov);
                    let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, owned_ov, cseq);
                    let out = txn.del(db, &key);
                    *ov = txn.into_overlay();
                    out
                });
                reply.send(res);
            }
            WriteCmd::Truncate { db, reply } => {
                let res = state.run_write_storage(|tx, ov, cseq| {
                    let owned_ov = std::mem::take(ov);
                    let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, owned_ov, cseq);
                    let out = txn.truncate(db);
                    *ov = txn.into_overlay();
                    out
                });
                reply.send(res);
            }
            WriteCmd::DropSubDb { name, reply } => {
                let res = state.run_write_storage(|tx, ov, cseq| {
                    let owned_ov = std::mem::take(ov);
                    let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, owned_ov, cseq);
                    let out = txn.drop_subdb(&name);
                    *ov = txn.into_overlay();
                    out
                });
                reply.send(res);
            }
            WriteCmd::DeleteRange { db, start, end, reply } => {
                let res = state.run_write_storage(|tx, ov, cseq| {
                    let owned_ov = std::mem::take(ov);
                    let mut txn = HardwoodWriteTxn::with_txnid_and_overlay(tx, registry, owned_ov, cseq);
                    let out = txn.delete_range(db, ref_bound(&start), ref_bound(&end));
                    *ov = txn.into_overlay();
                    out
                });
                reply.send(res);
            }
            WriteCmd::AdvanceCursor { name, expected, spec, reply } => {
                let res = state.run_write_hw(|tx| advance_cursor_tx(tx, &name, expected.as_ref(), &spec));
                reply.send(res);
            }
            WriteCmd::ResetCursor { name, reply } => {
                let res = state.run_write_hw(|tx| reset_cursor_tx(tx, &name));
                reply.send(res);
            }
            WriteCmd::WriteFeedEntries { commit_seq, entries, reply } => {
                let res = state.run_write_hw(|tx| write_feed_entries_tx(tx, commit_seq, &entries));
                reply.send(res);
            }
            WriteCmd::PruneFeedToActiveCursors { reply } => {
                let res = state.run_write_hw(prune_feed_to_active_cursors_tx);
                reply.send(res);
            }
            WriteCmd::MarkMaintains { reply } => {
                let res = state.run_write_hw(|tx| tx.maintains().map_err(HardwoodError::from));
                reply.send(res);
            }
            WriteCmd::BeginSavepoint { reply } => {
                if let Some(ref p) = state.poison {
                    reply.send(Err(p.to_storage_error()));
                    continue;
                }
                let ov_mark = state.overlay.checkpoint();
                let Some(u) = state.unit.as_mut() else {
                    reply.send(Err(StorageError::Closed));
                    continue;
                };
                match u.savepoint() {
                    Ok(hw_mark) => {
                        state.sp_marks.push((hw_mark, ov_mark));
                        reply.send(Ok(state.sp_marks.len() as u32));
                    }
                    Err(err) => {
                        reply.send(Err(StorageError::from(HardwoodError::from(err))));
                    }
                }
            }
            WriteCmd::CommitSavepoint { reply } => {
                let Some(&(hw_mark, ov_mark)) = state.sp_marks.last() else {
                    reply.send(Err(StorageError::SavepointMismatch { expected: 1, actual: 0 }));
                    continue;
                };
                if let Some(ref p) = state.poison {
                    state.overlay.rollback_to(ov_mark);
                    reply.send(Err(p.to_storage_error()));
                    continue;
                }
                let Some(u) = state.unit.as_mut() else {
                    state.overlay.rollback_to(ov_mark);
                    reply.send(Err(StorageError::Closed));
                    continue;
                };
                match u.release(hw_mark) {
                    Ok(()) => {
                        let _ = state.sp_marks.pop();
                        reply.send(Ok(()));
                    }
                    Err(err) => {
                        state.overlay.rollback_to(ov_mark);
                        reply.send(Err(StorageError::from(HardwoodError::from(err))));
                    }
                }
            }
            WriteCmd::AbortSavepoint { reply } => {
                let Some(&(hw_mark, ov_mark)) = state.sp_marks.last() else {
                    reply.send(Err(StorageError::SavepointMismatch { expected: 1, actual: 0 }));
                    continue;
                };
                state.overlay.rollback_to(ov_mark);
                if state.poison.is_some() {
                    // Unit is already ended/aborted; unwind nested savepoint cleanly while keeping poison sticky.
                    let _ = state.sp_marks.pop();
                    reply.send(Ok(()));
                    continue;
                }
                let Some(u) = state.unit.as_mut() else {
                    let _ = state.sp_marks.pop();
                    reply.send(Ok(()));
                    continue;
                };
                match u.rollback(hw_mark) {
                    Ok(()) => {
                        let _ = state.sp_marks.pop();
                        reply.send(Ok(()));
                    }
                    Err(err) => reply.send(Err(StorageError::from(HardwoodError::from(err)))),
                }
            }
            WriteCmd::CommitRoot { reply } => {
                if !state.sp_marks.is_empty() {
                    reply.send(Err(StorageError::SavepointMismatch {
                        expected: 0,
                        actual: state.sp_marks.len() as u32,
                    }));
                    continue;
                }
                if let Some(ref p) = state.poison {
                    let err = p.to_storage_error();
                    state.abort_inner();
                    reply.send(Err(err));
                    return;
                }
                let Some(u) = state.unit.take() else {
                    state.abort_inner();
                    reply.send(Err(StorageError::Closed));
                    return;
                };
                match u.commit() {
                    Ok(commit) => {
                        let committed_overlay = std::mem::take(&mut state.overlay);
                        if !committed_overlay.is_empty() {
                            registry.write().unwrap_or_else(|e| e.into_inner()).commit_overlay(committed_overlay);
                        }
                        if let Some(lg) = state.local_guard.take() {
                            lg.commit(state.reads_from_upgrade, commit.seq);
                        }
                        match seq_to_js_safe(commit.seq) {
                            Ok(txnid) => reply.send(Ok(CommitReceipt { txnid })),
                            Err(err) => reply.send(Err(StorageError::from(err))),
                        }
                    }
                    Err(err) => {
                        state.abort_inner();
                        reply.send(Err(StorageError::from(HardwoodError::from(err))));
                    }
                }
                return;
            }
            WriteCmd::AbortRoot => {
                state.abort_inner();
                return;
            }
            WriteCmd::Holds { seq, reply } => {
                let res = (|| -> Result<(bool, u64, u64), HardwoodError> {
                    let (held, rf_seq) = state.run_write_hw(|tx| {
                        let rf = tx.reads_from()?;
                        let tx_seq = tx.seq()?;
                        let held = seq != tx_seq && tx.holds(seq)?;
                        Ok((held, rf))
                    })?;
                    let cseq = state.upgraded_commit_seq.unwrap_or(0);
                    Ok((held, seq_to_js_safe(rf_seq)?, cseq))
                })();
                reply.send(res);
            }
        }
    }
    state.abort_inner();
}

struct ActorStartupInfo {
    canonical_dir: PathBuf,
    open_report: HardwoodOpenReport,
    was_fresh: bool,
    wake_shared: Arc<WakeShared>,
    registry: Arc<RwLock<SubDbRegistry>>,
    known_trimmed_through: Arc<Mutex<Option<Seq>>>,
    durability_sync_count: Arc<AtomicU64>,
}

/// Ensures that any exit from `run_actor_thread` (normal shutdown OR panic unwind) marks
/// `closed = true` and `cmd_queue` closed and explicitly settles every queued `WaitDurableAsync`
/// callback with `HardwoodError::Closed` so N-API `JsDeferred` promises never leak or hang forever.
struct ActorExitGuard {
    cmd_queue: Arc<Queue<ActorCmd>>,
    closed: Arc<AtomicBool>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for ActorExitGuard {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let drained = self.cmd_queue.close_and_drain();
        for cmd in drained {
            if let ActorCmd::WaitDurableAsync { cb, .. } = cmd {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    cb(Err(HardwoodError::Closed));
                }));
            }
        }
        let (mu, cv) = &*self.shutdown_done;
        let mut done = mu.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cv.notify_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_actor_thread(
    dir: PathBuf,
    read_only: bool,
    feed_cap_segments: Option<u64>,
    test_no_sync: bool,
    cmd_queue: Arc<Queue<ActorCmd>>,
    closed: Arc<AtomicBool>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
    epoch_gen: Arc<AtomicU64>,
    startup_reply: ReplyTx<Result<ActorStartupInfo, StorageError>>,
) {
    let _exit_guard = ActorExitGuard { cmd_queue: Arc::clone(&cmd_queue), closed, shutdown_done };

    // Check `read_only` empty/missing directory (following directory symlinks) before opening so
    // `NO_DATABASE` is returned without creating any files (`api-decisions.md` §4 & `apack-contract.spec.ts`).
    let data_existed = dir.join("data").exists();
    if read_only {
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                startup_reply.send(Err(StorageError::NoDatabase(format!(
                    "database directory '{}' does not exist",
                    dir.display()
                ))));
                return;
            }
            Ok(_) => {
                if let Ok(meta) = std::fs::metadata(&dir)
                    && meta.is_dir()
                {
                    let has_data = std::fs::symlink_metadata(dir.join("data")).is_ok();
                    let has_lmdb = std::fs::symlink_metadata(dir.join("data.mdb")).is_ok();
                    if !has_data && !has_lmdb {
                        startup_reply.send(Err(StorageError::NoDatabase(format!(
                            "directory '{}' does not contain a database",
                            dir.display()
                        ))));
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    let store = if read_only {
        HardwoodStore::open_read_only(&dir)
    } else {
        let mut hw_options = hardwood::Options::default();
        if let Some(cap) = feed_cap_segments {
            hw_options = hw_options.feed_cap_segments(cap);
        }
        if test_no_sync {
            hw_options = hw_options.test_no_sync();
        }
        HardwoodStore::open_with_mode_options_and_no_sync(&dir, OpenMode::OpenOrCreate, hw_options, test_no_sync)
    };
    let store = match store {
        Ok(s) => s,
        Err(err) => {
            startup_reply.send(Err(StorageError::from(err)));
            return;
        }
    };
    let info = ActorStartupInfo {
        canonical_dir: store.dir().to_path_buf(),
        open_report: store.open_report(),
        was_fresh: !data_existed,
        wake_shared: store.wake_shared_handle(),
        registry: Arc::clone(store.registry()),
        known_trimmed_through: store.known_trimmed_through_handle(),
        durability_sync_count: store.durability_sync_count_handle(),
    };
    startup_reply.send(Ok(info));

    while let Some(cmd) = cmd_queue.recv() {
        match cmd {
            ActorCmd::BeginRead { kept, ro_queue, reply } => {
                let trimmed = store.known_trimmed_through();
                let registry = store.registry();
                let mut reply_slot = Some(reply);
                let mut end_reply_slot: Option<ReplyTx<Result<(), StorageError>>> = None;
                crate::op_counts::record_snapshot();
                let run_body = |snap: &mut Snap<'_>| -> Result<(), HardwoodError> {
                    let snap_seq = snap.seq()?;
                    let txnid = seq_to_js_safe(snap_seq)?;
                    if let Some(r) = reply_slot.take() {
                        r.send(Ok(txnid));
                    }
                    end_reply_slot = run_ro_loop(snap, registry, snap_seq, trimmed, &ro_queue);
                    crate::op_counts::record_pages_read_with(|| snap.pages_read());
                    Ok(())
                };
                let res = if kept { store.read_kept(run_body) } else { store.read(run_body) };
                match res {
                    Ok(((), _seq)) => {
                        if let Some(er) = end_reply_slot.take() {
                            er.send(Ok(()));
                        }
                    }
                    Err(err) => {
                        if matches!(err, HardwoodError::SnapshotExpired(_)) {
                            epoch_gen.fetch_add(1, Ordering::Release);
                        }
                        let se = StorageError::from(err);
                        if let Some(r) = reply_slot.take() {
                            r.send(Err(se));
                        } else if let Some(er) = end_reply_slot.take() {
                            er.send(Err(se));
                        }
                    }
                }
            }
            ActorCmd::BeginWrite { unit_queue, reply } => {
                if read_only {
                    reply.send(Err(StorageError::ReadOnly));
                    continue;
                }
                let trimmed = store.known_trimmed_through();
                let registry = store.registry();
                let mut overlay = WriteSubDbOverlay::new();
                let mut start_reply = Some(reply);
                let mut commit_reply_slot: Option<ReplyTx<Result<CommitReceipt, StorageError>>> = None;

                let write_res = store.write(|tx| {
                    let base = tx.reads_from()?;
                    let reads_from = seq_to_js_safe(base)?;
                    let next = tx_commit_seq(tx)?;
                    let commit_seq = seq_to_js_safe(next)?;
                    if let Some(r) = start_reply.take() {
                        r.send(Ok(WriteStartInfo { reads_from, commit_seq: Some(commit_seq) }));
                    }
                    match run_write_loop(tx, registry, &mut overlay, commit_seq, trimmed, 0, &unit_queue)? {
                        WriteLoopExit::CommitRoot(cr) => {
                            commit_reply_slot = Some(cr);
                            Ok(())
                        }
                        WriteLoopExit::CommitSavepoint(sp) => {
                            sp.send(Err(StorageError::SavepointMismatch { expected: 1, actual: 0 }));
                            Err(WriteLoopErr::AbortRoot)
                        }
                    }
                });

                match write_res {
                    Ok(((), commit)) => {
                        if !overlay.is_empty() {
                            registry.write().unwrap_or_else(|e| e.into_inner()).commit_overlay(overlay);
                        }
                        if let Some(cr) = commit_reply_slot.take() {
                            match seq_to_js_safe(commit.seq) {
                                Ok(txnid) => cr.send(Ok(CommitReceipt { txnid })),
                                Err(err) => cr.send(Err(StorageError::from(err))),
                            }
                        }
                    }
                    Err(WriteLoopErr::AbortRoot) => {
                        if let Some(cr) = commit_reply_slot.take() {
                            cr.send(Err(StorageError::Closed));
                        }
                    }
                    Err(WriteLoopErr::AbortSavepoint(sp)) => {
                        sp.send(Err(StorageError::SavepointMismatch { expected: 1, actual: 0 }));
                    }
                    Err(WriteLoopErr::Hardwood(err)) => {
                        let se = StorageError::from(err);
                        if let Some(sr) = start_reply.take() {
                            sr.send(Err(se));
                        } else if let Some(cr) = commit_reply_slot.take() {
                            cr.send(Err(se));
                        }
                    }
                }
            }
            ActorCmd::BeginLazyUnit { unit_queue, reply } => {
                if read_only {
                    reply.send(Err(StorageError::ReadOnly));
                    continue;
                }
                let trimmed = store.known_trimmed_through();
                run_lazy_unit_loop(&store, trimmed, &unit_queue, reply);
            }
            ActorCmd::Committed { reply } => {
                reply.send(store.committed());
            }
            ActorCmd::Durable { seq, reply } => {
                reply.send(store.durable(seq));
            }
            ActorCmd::WaitDurableAsync { seq, cb } => {
                store.wait_durable_async(seq, cb);
            }
            ActorCmd::SyncCommitted { reply } => {
                if read_only {
                    reply.send(Err(StorageError::ReadOnly));
                    continue;
                }
                let res = store.committed().and_then(|seq| store.wait_durable_strict(seq)).map_err(StorageError::from);
                reply.send(res);
            }
            ActorCmd::SyncSeq { seq, reply } => {
                if read_only {
                    reply.send(Err(StorageError::ReadOnly));
                    continue;
                }
                let res = store.wait_durable_strict(seq).map_err(StorageError::from);
                reply.send(res);
            }
            ActorCmd::HasUnsynced { reply } => {
                if read_only {
                    reply.send(Ok(false));
                    continue;
                }
                let res = store
                    .committed()
                    .and_then(|seq| store.durable(seq))
                    .map(|d| d == Durability::NotYet)
                    .map_err(StorageError::from);
                reply.send(res);
            }
            ActorCmd::ReplaceWithDir { source_dir, validate, reply } => {
                if read_only {
                    reply.send(Err(HardwoodError::ReadOnly));
                    continue;
                }
                let res = match validate {
                    Some(v) => store.replace_with_dir_validated(&source_dir, &[], v),
                    None => store.replace_with_dir(&source_dir, &[]),
                };
                reply.send(res);
            }
            ActorCmd::ClearWithMeta { preserve_trees, preserve_meta_keys, reply } => {
                if read_only {
                    reply.send(Err(HardwoodError::ReadOnly));
                    continue;
                }
                let pt_refs: Vec<&[u8]> = preserve_trees.iter().map(Vec::as_slice).collect();
                let pm_refs: Vec<&[u8]> = preserve_meta_keys.iter().map(Vec::as_slice).collect();
                reply.send(store.clear_with_meta(&pt_refs, &pm_refs, &[]));
            }
            ActorCmd::ResetAll { reply } => {
                if read_only {
                    reply.send(Err(HardwoodError::ReadOnly));
                    continue;
                }
                reply.send(store.reset(&[]));
            }
            ActorCmd::BackupTo { target_dir, reply } => {
                reply.send(store.backup_to(&target_dir, &[]));
            }
            ActorCmd::ReplacedElsewhere { reply } => {
                reply.send(store.replaced_elsewhere());
            }
            ActorCmd::AdoptReplacement { epoch, reply } => {
                reply.send(store.adopt_replacement(epoch));
            }
            ActorCmd::ChangedSince { types, position, limit, reply } => {
                let refs: Vec<&str> = types.iter().map(String::as_str).collect();
                reply.send(store.changed_since(&refs, &position, limit));
            }
            ActorCmd::ReadCursor { name, reply } => {
                let res = store.read(|snap| read_cursor_snap(snap, &name)).map(|(val, _)| val);
                reply.send(res);
            }
            ActorCmd::ResetCursorStandalone { name, reply } => {
                if read_only {
                    reply.send(Err(HardwoodError::ReadOnly));
                    continue;
                }
                let res = store.write(|tx| reset_cursor_tx(tx, &name)).map(|(val, _)| val);
                reply.send(res);
            }
            ActorCmd::PruneUnretainedFeedMaint { unpinned_max_rows, reply } => {
                if read_only {
                    reply.send(Ok(None));
                    continue;
                }
                reply.send(store.prune_unretained_feed_maint(unpinned_max_rows));
            }
            ActorCmd::OnFoundElsewhere { listener, reply } => {
                reply.send(store.on_found_elsewhere(listener));
            }
            ActorCmd::ChangedElsewhere { reply } => {
                reply.send(store.changed_elsewhere());
            }
            ActorCmd::PollExternalChanges { reply } => {
                reply.send(store.poll_external_changes());
            }
            ActorCmd::Changes { after, reply } => {
                reply.send(store.changes(after));
            }
            ActorCmd::RefreshReadOnly { reply } => {
                let res = store.refresh_read_only();
                if res.is_ok() {
                    epoch_gen.fetch_add(1, Ordering::Release);
                }
                reply.send(res);
            }
            ActorCmd::Shutdown { reply } => {
                store.close();
                reply.send(());
                return;
            }
        }
    }
    store.close();
}

// ---------------------------------------------------------------------------
// Public `HardwoodKvStore` + Actor Read/Write Transactions
// ---------------------------------------------------------------------------

enum ThreadReaderHandle {
    ReadWrite(hardwood::Db),
    ReadOnly(Box<hardwood::ReadOnly>),
}

struct ThreadReader {
    handle: ThreadReaderHandle,
    closed: Arc<AtomicBool>,
    epoch_gen: u64,
}

struct ActiveActorRead {
    ro_queue: Arc<Queue<RoCmd>>,
    txnid: u64,
    kept: bool,
    depth: usize,
}

elmdb_storage::locks::sync::thread_local! {
    /// Owner-thread long-lived `hardwood::Db` readers keyed by `HardwoodActorHandle::lock_scope`.
    ///
    /// Two-case reader policy: ONLY the owner thread (`owner_thread == current_thread`) caches a
    /// direct `hardwood::Db` here (0 actor hops); every other thread routes through the actor thread
    /// so foreign worker threads never leak open `hardwood::Db` handles, mmaps, or `own-*` files.
    static THREAD_READERS: std::cell::RefCell<HashMap<LockScopeId, ThreadReader>> =
        std::cell::RefCell::new(HashMap::new());
    /// Active foreign-thread actor-backed read scopes on the current thread, keyed by
    /// `HardwoodActorHandle::lock_scope`.
    ///
    /// While an entry is present, the DB's actor thread is blocked inside `run_ro_loop` serving
    /// `ro_queue`. Nested reads on the same thread reuse `ro_queue` (zero deadlock, shared
    /// snapshot), and any synchronous `ActorCmd` fails fast instead of self-deadlocking on
    /// `cmd_queue`.
    static ACTIVE_ACTOR_READS: std::cell::RefCell<HashMap<LockScopeId, ActiveActorRead>> =
        std::cell::RefCell::new(HashMap::new());
    /// Active actor-backed write transactions on the current thread, keyed by
    /// `HardwoodActorHandle::lock_scope`.
    ///
    /// While an entry is present, the DB's actor thread is blocked inside `run_write_loop` or
    /// `run_lazy_unit_loop` serving `unit_queue`, so any synchronous `ActorCmd` or owner-thread
    /// `with_read()` fails fast with `InvalidArgument` instead of deadlocking or reading stale state.
    static ACTIVE_ACTOR_WRITES: std::cell::RefCell<HashMap<LockScopeId, Vec<Arc<Queue<WriteCmd>>>>> =
        std::cell::RefCell::new(HashMap::new());
}

#[cfg(not(any(loom, shuttle)))]
fn try_with_actor_writes<R>(
    f: impl FnOnce(&std::cell::RefCell<HashMap<LockScopeId, Vec<Arc<Queue<WriteCmd>>>>>) -> R,
) -> Option<R> {
    ACTIVE_ACTOR_WRITES.try_with(f).ok()
}

#[cfg(any(loom, shuttle))]
fn try_with_actor_writes<R>(
    f: impl FnOnce(&std::cell::RefCell<HashMap<LockScopeId, Vec<Arc<Queue<WriteCmd>>>>>) -> R,
) -> Option<R> {
    Some(ACTIVE_ACTOR_WRITES.with(f))
}

fn register_active_actor_write(scope: LockScopeId, unit_queue: &Arc<Queue<WriteCmd>>) {
    let _ = try_with_actor_writes(|map| {
        if let Ok(mut map) = map.try_borrow_mut() {
            map.entry(scope).or_default().push(Arc::clone(unit_queue));
        }
    });
}

fn release_active_actor_write(scope: LockScopeId, unit_queue: &Arc<Queue<WriteCmd>>) {
    let _ = try_with_actor_writes(|map| {
        if let Ok(mut map) = map.try_borrow_mut()
            && let Some(queues) = map.get_mut(&scope)
        {
            if let Some(pos) = queues.iter().rposition(|q| Arc::ptr_eq(q, unit_queue)) {
                queues.remove(pos);
            }
            if queues.is_empty() {
                map.remove(&scope);
            }
        }
    });
}

fn end_active_actor_write_for_shutdown(scope: LockScopeId) {
    let _ = try_with_actor_writes(|map| {
        if let Ok(mut map) = map.try_borrow_mut()
            && let Some(queues) = map.remove(&scope)
        {
            for q in queues {
                let _ = q.send(WriteCmd::AbortRoot);
                q.close();
            }
        }
    });
}

#[cfg(not(any(loom, shuttle)))]
fn try_with_thread_readers<R>(
    f: impl FnOnce(&std::cell::RefCell<HashMap<LockScopeId, ThreadReader>>) -> R,
) -> Option<R> {
    THREAD_READERS.try_with(f).ok()
}

#[cfg(any(loom, shuttle))]
fn try_with_thread_readers<R>(
    f: impl FnOnce(&std::cell::RefCell<HashMap<LockScopeId, ThreadReader>>) -> R,
) -> Option<R> {
    Some(THREAD_READERS.with(f))
}

#[cfg(not(any(loom, shuttle)))]
fn try_with_actor_reads<R>(
    f: impl FnOnce(&std::cell::RefCell<HashMap<LockScopeId, ActiveActorRead>>) -> R,
) -> Option<R> {
    ACTIVE_ACTOR_READS.try_with(f).ok()
}

#[cfg(any(loom, shuttle))]
fn try_with_actor_reads<R>(
    f: impl FnOnce(&std::cell::RefCell<HashMap<LockScopeId, ActiveActorRead>>) -> R,
) -> Option<R> {
    Some(ACTIVE_ACTOR_READS.with(f))
}

fn release_active_actor_read(scope: LockScopeId) -> Option<bool> {
    try_with_actor_reads(|map| {
        let Ok(mut map) = map.try_borrow_mut() else {
            return None;
        };
        let entry = map.get_mut(&scope)?;
        entry.depth = entry.depth.saturating_sub(1);
        if entry.depth == 0 {
            map.remove(&scope);
            Some(true)
        } else {
            Some(false)
        }
    })
    .flatten()
}

fn end_active_actor_read_for_shutdown(scope: LockScopeId) {
    let _ = try_with_actor_reads(|map| {
        if let Ok(mut map) = map.try_borrow_mut()
            && let Some(entry) = map.remove(&scope)
        {
            let _ = entry.ro_queue.send(RoCmd::EndRead { reply: None });
            entry.ro_queue.close();
        }
    });
}

fn evict_thread_reader(scope: LockScopeId) {
    let _ = try_with_thread_readers(|map| {
        if let Ok(mut map) = map.try_borrow_mut() {
            map.remove(&scope);
            map.retain(|_, entry| !entry.closed.load(Ordering::Acquire));
        }
    });
}

struct ThreadReaderGuard {
    scope: LockScopeId,
    closed: Arc<AtomicBool>,
    epoch_gen: Arc<AtomicU64>,
    reader: Option<ThreadReader>,
}

impl Drop for ThreadReaderGuard {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take()
            && !self.closed.load(Ordering::Acquire)
            && reader.epoch_gen == self.epoch_gen.load(Ordering::Acquire)
        {
            let _ = try_with_thread_readers(|map| {
                if let Ok(mut map) = map.try_borrow_mut() {
                    map.entry(self.scope).or_insert(reader);
                }
            });
        }
        // Otherwise `reader` drops here immediately, closing its `hardwood::Db` / `ReadOnly`.
    }
}

struct HardwoodActorHandle {
    cmd_queue: Arc<Queue<ActorCmd>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
    wake_shared: Arc<WakeShared>,
    registry: Arc<RwLock<SubDbRegistry>>,
    known_trimmed_through: Arc<Mutex<Option<Seq>>>,
    durability_sync_count: Arc<AtomicU64>,
    canonical_dir: PathBuf,
    open_report: HardwoodOpenReport,
    was_fresh: bool,
    read_only: bool,
    feed_cap_segments: Option<u64>,
    test_no_sync: bool,
    owner_thread: std::thread::ThreadId,
    lock_scope: LockScopeId,
    closed: Arc<AtomicBool>,
    epoch_gen: Arc<AtomicU64>,
}

impl HardwoodActorHandle {
    fn is_actor_alive(&self) -> bool {
        self.thread.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|h| !h.is_finished())
    }

    fn shutdown(&self, timeout: Option<Duration>) {
        self.closed.store(true, Ordering::Release);
        evict_thread_reader(self.lock_scope);
        end_active_actor_read_for_shutdown(self.lock_scope);
        end_active_actor_write_for_shutdown(self.lock_scope);
        let (tx, _rx) = oneshot();
        // Atomically enqueue `Shutdown` AND close `cmd_queue` under the same mutex so no
        // `WaitDurableAsync` can ever be queued behind `Shutdown`.
        let _ = self.cmd_queue.send_and_close(ActorCmd::Shutdown { reply: tx });

        // Wait on `shutdown_done` (signaled by `ActorExitGuard::drop` strictly AFTER `HardwoodStore`
        // has dropped on the actor thread, even across panics or a prior timed-out close).
        let (mu, cv) = &*self.shutdown_done;
        let mut done = mu.lock().unwrap_or_else(|e| e.into_inner());
        let finished = match timeout {
            None => {
                while !*done {
                    done = cv.wait(done).unwrap_or_else(|e| e.into_inner());
                }
                true
            }
            Some(budget) => {
                let deadline = std::time::Instant::now() + budget;
                while !*done {
                    let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                        break;
                    };
                    if rem.is_zero() {
                        break;
                    }
                    let (next, res) = cv.wait_timeout(done, rem).unwrap_or_else(|e| e.into_inner());
                    done = next;
                    if res.timed_out() {
                        break;
                    }
                }
                *done
            }
        };
        drop(done);
        if finished && let Some(join) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = join.join();
        }
    }
}

impl Drop for HardwoodActorHandle {
    fn drop(&mut self) {
        self.shutdown(None);
    }
}

/// `Send + Sync` [`KvStore`] implementation backed by [`HardwoodStore`] on a dedicated owner thread.
///
/// Directly powers `elmdb_engine::Engine<HardwoodKvStore, OsVfs, SystemClock>` while exposing all
/// native v3 `hardwood` operations without `synced.v2` sidecars or `unsafe` code.
#[derive(Clone)]
pub struct HardwoodKvStore {
    actor: Arc<HardwoodActorHandle>,
}

impl std::fmt::Debug for HardwoodKvStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardwoodKvStore")
            .field("dir", &self.actor.canonical_dir)
            .field("read_only", &self.actor.read_only)
            .field("open_report", &self.actor.open_report)
            .finish()
    }
}

impl HardwoodKvStore {
    /// Opens (or creates, when `!read_only`) a `hardwood` database at `dir`.
    pub fn open(dir: impl AsRef<Path>, read_only: bool) -> Result<Self, StorageError> {
        Self::open_with_feed_cap(dir, read_only, None)
    }

    /// Opens (or creates, when `!read_only`) a `hardwood` database at `dir` with an optional
    /// test-only journal segment retention cap (`hardwood::Options::feed_cap_segments`).
    pub fn open_with_feed_cap(
        dir: impl AsRef<Path>,
        read_only: bool,
        feed_cap_segments: Option<u64>,
    ) -> Result<Self, StorageError> {
        Self::open_with_owner_thread(dir, read_only, feed_cap_segments, None)
    }

    /// Opens a `hardwood` database at `dir`, optionally pinning `owner_thread` to an explicit
    /// thread ID (e.g. the JS event-loop thread when opening asynchronously on a libuv worker
    /// pool thread via `Database.openAsync`).
    pub fn open_with_owner_thread(
        dir: impl AsRef<Path>,
        read_only: bool,
        feed_cap_segments: Option<u64>,
        owner_thread: Option<std::thread::ThreadId>,
    ) -> Result<Self, StorageError> {
        Self::open_with_options(dir, read_only, feed_cap_segments, false, owner_thread)
    }

    /// Opens a `hardwood` database at `dir` with full test/runtime open options.
    pub fn open_with_options(
        dir: impl AsRef<Path>,
        read_only: bool,
        feed_cap_segments: Option<u64>,
        test_no_sync: bool,
        owner_thread: Option<std::thread::ThreadId>,
    ) -> Result<Self, StorageError> {
        if read_only && test_no_sync {
            return Err(StorageError::InvalidArgument(
                "unsafeTestNoSync cannot be combined with readOnly: true".to_owned(),
            ));
        }
        let dir_path = dir.as_ref().to_path_buf();
        let cmd_queue = Queue::new();
        let worker_queue = Arc::clone(&cmd_queue);
        let closed = Arc::new(AtomicBool::new(false));
        let worker_closed = Arc::clone(&closed);
        let shutdown_done = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_shutdown_done = Arc::clone(&shutdown_done);
        let epoch_gen = Arc::new(AtomicU64::new(0));
        let worker_epoch_gen = Arc::clone(&epoch_gen);
        let owner_thread = owner_thread.unwrap_or_else(|| std::thread::current().id());
        let (startup_tx, startup_rx) = oneshot();

        let join = std::thread::Builder::new()
            .name("elmdb-hw-owner".to_owned())
            .spawn(move || {
                run_actor_thread(
                    dir_path,
                    read_only,
                    feed_cap_segments,
                    test_no_sync,
                    worker_queue,
                    worker_closed,
                    worker_shutdown_done,
                    worker_epoch_gen,
                    startup_tx,
                )
            })
            .map_err(StorageError::Io)?;

        match startup_rx.recv()? {
            Ok(info) => Ok(Self {
                actor: Arc::new(HardwoodActorHandle {
                    cmd_queue,
                    thread: Mutex::new(Some(join)),
                    shutdown_done,
                    wake_shared: info.wake_shared,
                    registry: info.registry,
                    known_trimmed_through: info.known_trimmed_through,
                    durability_sync_count: info.durability_sync_count,
                    canonical_dir: info.canonical_dir,
                    open_report: info.open_report,
                    was_fresh: info.was_fresh,
                    read_only,
                    feed_cap_segments,
                    test_no_sync,
                    owner_thread,
                    lock_scope: LockScopeId::fresh(),
                    closed,
                    epoch_gen,
                }),
            }),
            Err(err) => {
                cmd_queue.close();
                let _ = join.join();
                Err(err)
            }
        }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.actor.canonical_dir
    }

    #[must_use]
    pub fn open_report(&self) -> HardwoodOpenReport {
        self.actor.open_report
    }

    #[must_use]
    pub fn was_fresh(&self) -> bool {
        self.actor.was_fresh
    }

    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.actor.read_only
    }

    /// Total number of sync rounds issued by this database's lazy durability worker (lock-free,
    /// zero actor hops).
    #[must_use]
    pub fn durability_worker_sync_count(&self) -> u64 {
        self.actor.durability_sync_count.load(Ordering::Acquire)
    }

    /// Gracefully stops the owner thread (running the durability worker's final sync pass and
    /// closing `hardwood::Db` cleanly). Idempotent.
    pub fn close(&self) {
        self.actor.shutdown(None);
    }

    /// Bounded shutdown used by `close_at_exit` so process exit hooks never block past `budget`.
    pub fn close_with_timeout(&self, budget: Option<Duration>) {
        self.actor.shutdown(budget);
    }

    /// Bounded durability sync safe during process exit (`atexit` / Windows `DLL_PROCESS_DETACH`).
    ///
    /// Uses the live owner actor thread when available; if the OS already terminated background
    /// threads (e.g. Windows `ExitProcess` before running DLL `atexit` handlers), opens a direct
    /// threadless `HardwoodStore` handle on the exiting thread and syncs the committed tip without
    /// spawning any threads or waiting on dead threads.
    fn is_in_actor_read(&self) -> bool {
        try_with_actor_reads(|map| map.try_borrow().ok().is_some_and(|m| m.contains_key(&self.actor.lock_scope)))
            .unwrap_or(false)
    }

    fn is_in_actor_write(&self) -> bool {
        try_with_actor_writes(|map| map.try_borrow().ok().is_some_and(|m| m.contains_key(&self.actor.lock_scope)))
            .unwrap_or(false)
    }

    fn ensure_not_in_actor_read(&self) -> Result<(), HardwoodError> {
        if self.is_in_actor_read() {
            return Err(HardwoodError::InvalidArgument(
                "cannot issue actor command on a thread holding an active read snapshot on the same database"
                    .to_owned(),
            ));
        }
        if self.is_in_actor_write() {
            return Err(HardwoodError::InvalidArgument(
                "cannot issue actor command on a thread holding an active write transaction on the same database"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    pub fn sync_at_exit(&self, budget: Duration) -> Result<(), StorageError> {
        if self.actor.read_only {
            return Ok(());
        }
        if !self.is_in_actor_read() && !self.is_in_actor_write() && self.actor.is_actor_alive() {
            let (tx, rx) = oneshot();
            if self.actor.cmd_queue.send(ActorCmd::SyncCommitted { reply: tx }).is_ok()
                && let Ok(res) = rx.recv_timeout(budget)
            {
                return res;
            }
        }
        let store = HardwoodStore::open_existing_with_test_no_sync(&self.actor.canonical_dir, self.actor.test_no_sync)
            .map_err(StorageError::from)?;
        let res = store.committed().and_then(|seq| store.wait_durable_strict(seq)).map_err(StorageError::from);
        store.close();
        res
    }

    fn ensure_not_in_actor_write(&self) -> Result<(), HardwoodError> {
        if self.is_in_actor_write() {
            return Err(HardwoodError::InvalidArgument(
                "cannot invoke store command on a thread holding an active write transaction on the same database"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    pub fn committed(&self) -> Result<Seq, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        self.ensure_not_in_actor_write()?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::Committed { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn durable(&self, seq: Seq) -> Result<Durability, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::Durable { seq, reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn wait_durable_async(&self, seq: Seq, cb: DurabilityCallback) {
        // Check closed state cleanly before moving `cb` so closed handles ALWAYS invoke `cb(Err(Closed))`.
        let closed = {
            let mut guard = self.actor.cmd_queue.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                true
            } else {
                guard.items.push_back(ActorCmd::WaitDurableAsync { seq, cb });
                crate::op_counts::record_actor_hop();
                self.actor.cmd_queue.cv.notify_one();
                return;
            }
        };
        if closed {
            cb(Err(HardwoodError::Closed));
        }
    }

    fn invalidate_thread_readers(&self) {
        self.actor.epoch_gen.fetch_add(1, Ordering::AcqRel);
        evict_thread_reader(self.actor.lock_scope);
    }

    pub fn replace_with_dir(&self, source_dir: impl AsRef<Path>) -> Result<ReplaceReceipt, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        self.invalidate_thread_readers();
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ReplaceWithDir { source_dir: source_dir.as_ref().to_path_buf(), validate: None, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        let res = rx.recv().map_err(|_| HardwoodError::Closed)?;
        self.invalidate_thread_readers();
        res
    }

    pub fn replace_with_dir_validated<F>(
        &self,
        source_dir: impl AsRef<Path>,
        validate: F,
    ) -> Result<ReplaceReceipt, HardwoodError>
    where
        F: FnOnce(&mut hardwood::Snap<'_>) -> Result<(), HardwoodError> + Send + 'static,
    {
        self.ensure_not_in_actor_read()?;
        self.invalidate_thread_readers();
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ReplaceWithDir {
                source_dir: source_dir.as_ref().to_path_buf(),
                validate: Some(Box::new(validate)),
                reply: tx,
            })
            .map_err(|_| HardwoodError::Closed)?;
        let res = rx.recv().map_err(|_| HardwoodError::Closed)?;
        self.invalidate_thread_readers();
        res
    }

    pub fn clear_with_meta(
        &self,
        preserve_trees: &[&[u8]],
        preserve_meta_keys: &[&[u8]],
    ) -> Result<ReplaceReceipt, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        self.invalidate_thread_readers();
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ClearWithMeta {
                preserve_trees: preserve_trees.iter().map(|t| t.to_vec()).collect(),
                preserve_meta_keys: preserve_meta_keys.iter().map(|k| k.to_vec()).collect(),
                reply: tx,
            })
            .map_err(|_| HardwoodError::Closed)?;
        let res = rx.recv().map_err(|_| HardwoodError::Closed)?;
        self.invalidate_thread_readers();
        res
    }

    pub fn reset(&self) -> Result<ReplaceReceipt, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        self.invalidate_thread_readers();
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::ResetAll { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        let res = rx.recv().map_err(|_| HardwoodError::Closed)?;
        self.invalidate_thread_readers();
        res
    }

    pub fn backup_to(&self, target_dir: impl AsRef<Path>) -> Result<BackupReceipt, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::BackupTo { target_dir: target_dir.as_ref().to_path_buf(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn replaced_elsewhere(&self) -> Result<Option<u64>, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::ReplacedElsewhere { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn adopt_replacement(&self, epoch: u64) -> Result<bool, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        self.invalidate_thread_readers();
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::AdoptReplacement { epoch, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        let res = rx.recv().map_err(|_| HardwoodError::Closed)?;
        self.invalidate_thread_readers();
        res
    }

    pub fn changed_since(
        &self,
        types: &[&str],
        position: &ChangedPosition,
        limit: usize,
    ) -> Result<ChangedEntities, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ChangedSince {
                types: types.iter().map(|s| (*s).to_owned()).collect(),
                position: position.clone(),
                limit,
                reply: tx,
            })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn read_cursor(&self, name: &str) -> Result<Option<StoredCursorValue>, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ReadCursor { name: name.to_owned(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn reset_cursor_standalone(&self, name: &str) -> Result<bool, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ResetCursorStandalone { name: name.to_owned(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn prune_unretained_feed_maint(&self, unpinned_max_rows: Option<u64>) -> Result<Option<Seq>, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::PruneUnretainedFeedMaint { unpinned_max_rows, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn on_found_elsewhere(&self, listener: ExternalChangeListener) -> Result<u64, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::OnFoundElsewhere { listener, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    /// Unsubscribes a listener directly on the shared wake state (lock-free of the actor thread so
    /// unsubscribe inside a transaction or during timed-out close can never deadlock).
    pub fn off_found_elsewhere(&self, id: u64) -> bool {
        self.actor.wake_shared.unsubscribe(id)
    }

    pub fn changed_elsewhere(&self) -> Result<bool, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::ChangedElsewhere { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn poll_external_changes(&self) -> Result<ExternalPollOutcome, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::PollExternalChanges { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn changes(&self, after: Seq) -> Result<Option<Vec<(Seq, Ranges)>>, HardwoodError> {
        self.ensure_not_in_actor_read()?;
        self.ensure_not_in_actor_write()?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::Changes { after, reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    fn begin_read_with_kept(&self, kept: bool) -> Result<HardwoodActorReadTxn, StorageError> {
        if self.is_in_actor_write() {
            return Err(StorageError::InvalidArgument(
                "cannot begin read transaction on a thread holding an active write transaction on the same database"
                    .to_owned(),
            ));
        }
        type ReusedActorRead = Option<(Arc<Queue<RoCmd>>, u64)>;
        let scope = self.actor.lock_scope;
        let reused = try_with_actor_reads(|map| -> Result<ReusedActorRead, StorageError> {
            let mut map = map.try_borrow_mut().map_err(|_| {
                StorageError::InvalidState("re-entrant foreign-thread actor read registration".to_owned())
            })?;
            if let Some(entry) = map.get_mut(&scope) {
                if kept && !entry.kept {
                    return Err(StorageError::InvalidArgument(
                        "cannot open a kept read snapshot inside an unkept foreign-thread read scope".to_owned(),
                    ));
                }
                entry.depth += 1;
                return Ok(Some((Arc::clone(&entry.ro_queue), entry.txnid)));
            }
            Ok(None)
        })
        .transpose()?
        .flatten();
        if let Some((ro_queue, txnid)) = reused {
            return Ok(HardwoodActorReadTxn {
                ro_queue,
                txnid,
                scope,
                is_nested: true,
                finished: false,
                _not_send: std::marker::PhantomData,
            });
        }

        let ro_queue = Queue::new();
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::BeginRead { kept, ro_queue: Arc::clone(&ro_queue), reply: tx })?;
        let txnid = rx.recv()??;
        let _ = try_with_actor_reads(|map| {
            if let Ok(mut map) = map.try_borrow_mut() {
                map.insert(scope, ActiveActorRead { ro_queue: Arc::clone(&ro_queue), txnid, kept, depth: 1 });
            }
        });
        Ok(HardwoodActorReadTxn {
            ro_queue,
            txnid,
            scope,
            is_nested: false,
            finished: false,
            _not_send: std::marker::PhantomData,
        })
    }

    /// Acquires the owner thread's cached `ThreadReaderGuard` after enforcing closed, active-write
    /// re-entrancy, and on-disk database existence invariants.
    fn acquire_owner_reader(&self) -> Result<ThreadReaderGuard, StorageError> {
        if self.actor.closed.load(Ordering::Acquire) {
            return Err(StorageError::Closed);
        }
        if self.is_in_actor_write() {
            return Err(StorageError::InvalidArgument(
                "cannot begin read snapshot on a thread holding an active write transaction on the same database"
                    .to_owned(),
            ));
        }
        // H1: respect same-thread active write re-entrancy guard before touching `hardwood::Db`.
        crate::store::check_path_not_in_write(&self.actor.canonical_dir).map_err(StorageError::from)?;

        let scope = self.actor.lock_scope;
        let cur_epoch = self.actor.epoch_gen.load(Ordering::Acquire);
        let cached = try_with_thread_readers(|map| {
            let mut map = map.try_borrow_mut().ok()?;
            map.retain(|_, entry| !entry.closed.load(Ordering::Acquire));
            match map.remove(&scope) {
                Some(entry) if entry.epoch_gen == cur_epoch => Some(entry),
                _ => None,
            }
        })
        .flatten();
        let reader = match cached {
            Some(entry) => entry,
            None => {
                // H1: never let `hardwood::Db::open_with` recreate a deleted database directory on
                // read (especially on `read_only: true` handles).
                let data_path = self.actor.canonical_dir.join("data");
                match std::fs::metadata(&data_path) {
                    Ok(meta) if meta.is_file() => {}
                    Ok(_) => {
                        return Err(StorageError::NotADatabase(format!(
                            "'{}' exists and is not a regular file",
                            data_path.display()
                        )));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Err(StorageError::NoDatabase(format!(
                            "database file '{}' does not exist",
                            data_path.display()
                        )));
                    }
                    Err(err) => return Err(StorageError::Io(err)),
                }
                let handle = if self.actor.read_only {
                    let ro = hardwood::ReadOnly::open(&self.actor.canonical_dir)
                        .map_err(|e| StorageError::from(HardwoodError::from(e)))?;
                    ThreadReaderHandle::ReadOnly(Box::new(ro))
                } else {
                    let mut hw_options = hardwood::Options::default();
                    if let Some(cap) = self.actor.feed_cap_segments {
                        hw_options = hw_options.feed_cap_segments(cap);
                    }
                    if self.actor.test_no_sync {
                        hw_options = hw_options.test_no_sync();
                    }
                    let db = hardwood::Db::open_with(&self.actor.canonical_dir, hw_options)
                        .map_err(|e| StorageError::from(HardwoodError::from(e)))?;
                    ThreadReaderHandle::ReadWrite(db)
                };
                if self.actor.closed.load(Ordering::Acquire) {
                    drop(handle);
                    return Err(StorageError::Closed);
                }
                ThreadReader { handle, closed: Arc::clone(&self.actor.closed), epoch_gen: cur_epoch }
            }
        };
        Ok(ThreadReaderGuard {
            scope,
            closed: Arc::clone(&self.actor.closed),
            epoch_gen: Arc::clone(&self.actor.epoch_gen),
            reader: Some(reader),
        })
    }

    fn with_read_inner<R, E, F>(&self, kept: bool, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&HardwoodDirectReadTxn<'a>) -> Result<R, E>,
    {
        // Two-case reader policy (C2): ONLY the owner thread caches a direct `hardwood::Db`
        // handle in TLS (0 actor hops); every other thread routes through the actor thread so
        // foreign worker threads never leak `hardwood::Db` handles, mmaps, or `own-*` files.
        if std::thread::current().id() != self.actor.owner_thread {
            if self.actor.closed.load(Ordering::Acquire) {
                return Err(E::from(StorageError::Closed));
            }
            let ro = self.begin_read_with_kept(kept).map_err(E::from)?;
            let txn = HardwoodDirectReadTxn::Actor(ro);
            let res = f(&txn);
            let finish_res = match txn {
                HardwoodDirectReadTxn::Actor(ro) => ro.finish(),
                HardwoodDirectReadTxn::Snap(_, _) => unreachable!(),
            };
            // Post-closure `Reader::check()` errors (especially `SnapshotExpired` on torn reads or
            // recycled pages) MUST override both `Ok` and inner `Err` so callers retry cleanly.
            if let Err(err) = finish_res {
                return Err(E::from(err));
            }
            return res;
        }

        let mut guard = self.acquire_owner_reader().map_err(E::from)?;
        let registry = &self.actor.registry;
        let trimmed = *self.actor.known_trimmed_through.lock().unwrap_or_else(|e| e.into_inner());
        let run_body = |snap: &mut Snap<'_>| -> Result<R, DirectReadErrAdapter<E>> {
            crate::op_counts::record_snapshot();
            let snap_seq = snap.seq().map_err(DirectReadErrAdapter::from)?;
            let _ =
                seq_to_js_safe(snap_seq).map_err(|e| DirectReadErrAdapter::Inner(E::from(StorageError::from(e))))?;
            let out = {
                let txn = HardwoodDirectReadTxn::Snap(HardwoodSnapTxn::new(snap, registry, snap_seq), trimmed);
                f(&txn).map_err(DirectReadErrAdapter::Inner)
            };
            crate::op_counts::record_pages_read_with(|| snap.pages_read());
            out
        };
        let res = match &guard.reader.as_ref().expect("reader present").handle {
            ThreadReaderHandle::ReadWrite(db) => {
                if kept {
                    db.read_kept(run_body)
                } else {
                    db.read(run_body)
                }
            }
            ThreadReaderHandle::ReadOnly(ro) => ro.read(run_body),
        };
        match res {
            Ok((out, _seq)) => Ok(out),
            Err(DirectReadErrAdapter::Expired) => {
                // Evict the expired `ReadOnly` TLS handle and refresh the actor's `ReadOnly`
                // handle too so `committed()` / foreign-thread reads stay coherent on retry.
                if self.actor.read_only {
                    guard.reader = None;
                    if self.ensure_not_in_actor_read().is_ok() {
                        let _ = self.actor.cmd_queue.call(|reply| ActorCmd::RefreshReadOnly { reply });
                    }
                }
                Err(E::from(StorageError::SnapshotExpired("hardwood snapshot expired".to_owned())))
            }
            Err(DirectReadErrAdapter::Inner(e)) => Err(e),
        }
    }

    /// Executes `f` inside ONE zero-hop tracked snapshot (`hardwood::Db::read_tracked`) on the
    /// owner thread, returning `(value, snap_seq, Some(ranges))`. On foreign threads or `ReadOnly`
    /// handles (where `Db::read_tracked` is unavailable), executes inside `with_read` and returns
    /// `(value, snap_seq, None)`.
    pub fn with_read_tracked<R, E, F>(&self, f: F) -> Result<(R, Seq, Option<Ranges>), E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&HardwoodDirectReadTxn<'a>) -> Result<R, E>,
    {
        if self.actor.read_only || std::thread::current().id() != self.actor.owner_thread {
            return self.with_read(|ro| {
                let seq = crate::layout::u64_to_seq(ro.txnid());
                let out = f(ro)?;
                Ok((out, seq, None))
            });
        }
        let guard = self.acquire_owner_reader().map_err(E::from)?;
        let registry = &self.actor.registry;
        let trimmed = *self.actor.known_trimmed_through.lock().unwrap_or_else(|e| e.into_inner());
        let run_body = |snap: &mut Snap<'_>| -> Result<R, DirectReadErrAdapter<E>> {
            crate::op_counts::record_snapshot();
            let snap_seq = snap.seq().map_err(DirectReadErrAdapter::from)?;
            let _ =
                seq_to_js_safe(snap_seq).map_err(|e| DirectReadErrAdapter::Inner(E::from(StorageError::from(e))))?;
            let out = {
                let txn = HardwoodDirectReadTxn::Snap(HardwoodSnapTxn::new(snap, registry, snap_seq), trimmed);
                f(&txn).map_err(DirectReadErrAdapter::Inner)
            };
            crate::op_counts::record_pages_read_with(|| snap.pages_read());
            out
        };
        let ThreadReaderHandle::ReadWrite(db) = &guard.reader.as_ref().expect("reader present").handle else {
            unreachable!("read_only checked above");
        };
        match db.read_tracked(run_body) {
            Ok((out, seq, ranges)) => Ok((out, seq, Some(ranges))),
            Err(DirectReadErrAdapter::Expired) => {
                Err(E::from(StorageError::SnapshotExpired("hardwood snapshot expired".to_owned())))
            }
            Err(DirectReadErrAdapter::Inner(e)) => Err(e),
        }
    }

    /// Checks whether any key or catalog range in `ranges` may have changed since `since`,
    /// returning `(changed, checked_through)`.
    ///
    /// - On `read_only` handles (`hardwood::ReadOnly` has no commit journal and pins `seq()` until
    ///   refreshed), fails strictly safe with `(true, since)`.
    /// - Fast path (1 actor hop, 0 disk reads): queries hardwood's in-memory `Db::changes(since)`
    ///   journal; when unchanged, `checked_through` is the newest commit verified clean.
    /// - Fallback when `since` fell behind the journal: checks B-tree node stamps via `with_read`.
    pub fn ranges_changed_since(&self, ranges: &Ranges, since: Seq) -> Result<(bool, Seq), StorageError> {
        if self.actor.read_only {
            return Ok((true, since));
        }
        if let Some(commits) = self.changes(since).map_err(StorageError::from)? {
            if commits.iter().any(|(_, delta)| delta.meets(ranges)) {
                return Ok((true, since));
            }
            let through = commits.last().map_or(since, |(s, _)| *s);
            return Ok((false, through));
        }
        self.with_read(|ro| Ok((ro.ranges_changed_since(ranges, since)?, crate::layout::u64_to_seq(ro.txnid()))))
    }
}

enum DirectReadErrAdapter<E> {
    Inner(E),
    Expired,
}

impl<E: From<StorageError>> From<hardwood::Error> for DirectReadErrAdapter<E> {
    fn from(err: hardwood::Error) -> Self {
        if matches!(err, hardwood::Error::Expired) {
            Self::Expired
        } else {
            Self::Inner(E::from(StorageError::from(HardwoodError::from(err))))
        }
    }
}

/// Read-only transaction passed to [`KvStore::with_read`] and [`KvStore::with_read_kept`].
///
/// Uses a zero-hop thread-local `hardwood::Snap` on the owner thread (`Snap`) and routes every
/// other thread through the actor (`Actor`) so foreign threads never leak cached `hardwood::Db`
/// handles, memory maps, or `own-*` session files.
pub enum HardwoodDirectReadTxn<'a> {
    Snap(HardwoodSnapTxn<'a>, Option<Seq>),
    Actor(HardwoodActorReadTxn),
}

impl HardwoodDirectReadTxn<'_> {
    pub fn changed_since(
        &self,
        types: &[&str],
        position: &ChangedPosition,
        upper_seq: Seq,
        limit: usize,
    ) -> Result<ChangedEntities, HardwoodError> {
        match self {
            Self::Snap(s, trimmed) => s.changed_since(types, position, upper_seq, limit, *trimmed),
            Self::Actor(a) => a.changed_since(types, position, upper_seq, limit),
        }
    }

    pub fn read_cursor(&self, name: &str) -> Result<Option<StoredCursorValue>, HardwoodError> {
        match self {
            Self::Snap(s, _) => s.read_cursor(name),
            Self::Actor(a) => a.read_cursor(name),
        }
    }

    pub fn list_cursors_for_dump(&self) -> Result<Vec<DumpCursorEntry>, HardwoodError> {
        match self {
            Self::Snap(s, _) => s.list_cursors_for_dump(),
            Self::Actor(a) => a.list_cursors_for_dump(),
        }
    }
}

impl HardwoodAccess for HardwoodDirectReadTxn<'_> {
    fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        match self {
            Self::Snap(s, _) => s.hw_get(tree, key),
            Self::Actor(a) => a.hw_get(tree, key),
        }
    }

    fn hw_scan(
        &self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, StorageError> {
        match self {
            Self::Snap(s, _) => s.hw_scan(tree, range, reverse, limit),
            Self::Actor(a) => a.hw_scan(tree, range, reverse, limit),
        }
    }
}

impl KvRead for HardwoodDirectReadTxn<'_> {
    type Cursor<'b>
        = HardwoodCursor<'b, Self>
    where
        Self: 'b;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        match self {
            Self::Snap(s, _) => s.get(db, key),
            Self::Actor(a) => a.get(db, key),
        }
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let (tree, flags) = match self {
            Self::Snap(s, _) => s.resolve_arc(db)?,
            Self::Actor(a) => {
                let (t, f) = a.ro_queue.call(|reply| RoCmd::ResolveSubDb { db, reply })??;
                (Arc::new(t), f)
            }
        };
        Ok(HardwoodCursor::new(self, tree, flags))
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        match self {
            Self::Snap(s, _) => s.entries(db),
            Self::Actor(a) => a.entries(db),
        }
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        match self {
            Self::Snap(s, _) => s.count_in(db, start, end),
            Self::Actor(a) => a.count_in(db, start, end),
        }
    }

    fn rank(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<u64>, StorageError> {
        match self {
            Self::Snap(s, _) => s.rank(db, key),
            Self::Actor(a) => a.rank(db, key),
        }
    }

    fn select(&self, db: SubDbHandle, n: u64) -> Result<Option<Option<KvEntry<'_>>>, StorageError> {
        match self {
            Self::Snap(s, _) => s.select(db, n),
            Self::Actor(a) => a.select(db, n),
        }
    }

    fn scan_range_bounded(
        &self,
        db: SubDbHandle,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        reverse: bool,
        limit: usize,
    ) -> Result<Option<Vec<elmdb_storage::OwnedKvEntry>>, StorageError> {
        match self {
            Self::Snap(s, _) => s.scan_range_bounded(db, start, end, reverse, limit),
            Self::Actor(a) => a.scan_range_bounded(db, start, end, reverse, limit),
        }
    }

    fn txnid(&self) -> u64 {
        match self {
            Self::Snap(s, _) => s.txnid(),
            Self::Actor(a) => a.txnid(),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        match self {
            Self::Snap(s, _) => s.open_subdb_existing(name, flags),
            Self::Actor(a) => a.open_subdb_existing(name, flags),
        }
    }

    fn open_subdb_ro(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        match self {
            Self::Snap(s, _) => s.open_subdb_ro(name, flags),
            Self::Actor(a) => a.open_subdb_ro(name, flags),
        }
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        match self {
            Self::Snap(s, _) => s.is_integer_key(db),
            Self::Actor(a) => a.is_integer_key(db),
        }
    }
}

impl HardwoodDirectReadTxn<'_> {
    pub(crate) fn has_catalog(&self) -> Result<bool, StorageError> {
        match self {
            Self::Snap(s, _) => s.has_catalog(),
            Self::Actor(a) => a.has_catalog(),
        }
    }

    pub(crate) fn ranges_changed_since(&self, ranges: &Ranges, since: Seq) -> Result<bool, StorageError> {
        match self {
            Self::Snap(s, _) => s.ranges_changed_since(ranges, since),
            Self::Actor(a) => a.ranges_changed_since(ranges, since),
        }
    }
}

/// Read-only transaction backed by an active `hardwood::Snap` on the owner thread.
///
/// Intentionally `!Send` (matching `LmdbRoTxn`): `ACTIVE_ACTOR_READS` tracks live read handles in
/// thread-local storage, so handles must be finished/dropped on the thread that opened them.
pub struct HardwoodActorReadTxn {
    ro_queue: Arc<Queue<RoCmd>>,
    txnid: u64,
    scope: LockScopeId,
    is_nested: bool,
    finished: bool,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl HardwoodActorReadTxn {
    pub(crate) fn has_catalog(&self) -> Result<bool, StorageError> {
        self.ro_queue.call(|reply| RoCmd::HasCatalog { reply })?
    }
    pub(crate) fn ranges_changed_since(&self, ranges: &Ranges, since: Seq) -> Result<bool, StorageError> {
        self.ro_queue.call(|reply| RoCmd::RangesChangedSince { ranges: ranges.clone(), since, reply })?
    }
    pub fn changed_since(
        &self,
        types: &[&str],
        position: &ChangedPosition,
        upper_seq: Seq,
        limit: usize,
    ) -> Result<ChangedEntities, HardwoodError> {
        let (tx, rx) = oneshot();
        self.ro_queue
            .send(RoCmd::ChangedSince {
                types: types.iter().map(|s| (*s).to_owned()).collect(),
                position: position.clone(),
                upper_seq,
                limit,
                reply: tx,
            })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn read_cursor(&self, name: &str) -> Result<Option<StoredCursorValue>, HardwoodError> {
        let (tx, rx) = oneshot();
        self.ro_queue
            .send(RoCmd::ReadCursor { name: name.to_owned(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn list_cursors_for_dump(&self) -> Result<Vec<DumpCursorEntry>, HardwoodError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::ListCursorsForDump { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    /// Ends the actor-backed read transaction synchronously, waiting for `hardwood::Reader::check()`
    /// so post-closure `SnapshotExpired` errors are never silently dropped.
    pub fn finish(mut self) -> Result<(), StorageError> {
        self.finished = true;
        let should_end = release_active_actor_read(self.scope).unwrap_or(!self.is_nested);
        if !should_end {
            return Ok(());
        }
        let (tx, rx) = oneshot();
        let send_res = self.ro_queue.send(RoCmd::EndRead { reply: Some(tx) });
        self.ro_queue.close();
        send_res?;
        rx.recv()?
    }
}

impl Drop for HardwoodActorReadTxn {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let should_end = release_active_actor_read(self.scope).unwrap_or(!self.is_nested);
        if should_end {
            let _ = self.ro_queue.send(RoCmd::EndRead { reply: None });
            self.ro_queue.close();
        }
    }
}

impl HardwoodAccess for HardwoodActorReadTxn {
    fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.ro_queue.call(|reply| RoCmd::HwGet { tree: tree.to_vec(), key: key.to_vec(), reply })?
    }

    fn hw_scan(
        &self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, StorageError> {
        self.ro_queue.call(|reply| RoCmd::HwScan {
            tree: tree.to_vec(),
            range: range.clone(),
            reverse,
            limit,
            reply,
        })?
    }
}

impl KvRead for HardwoodActorReadTxn {
    type Cursor<'a>
        = HardwoodCursor<'a, Self>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        Ok(self.ro_queue.call(|reply| RoCmd::Get { db, key: key.to_vec(), reply })??.map(Cow::Owned))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let (tree, flags) = self.ro_queue.call(|reply| RoCmd::ResolveSubDb { db, reply })??;
        Ok(HardwoodCursor::new(self, Arc::new(tree), flags))
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        self.ro_queue.call(|reply| RoCmd::Entries { db, reply })?
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        self.ro_queue.call(|reply| RoCmd::CountIn { db, start: own_bound(start), end: own_bound(end), reply })?
    }

    fn rank(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<u64>, StorageError> {
        self.ro_queue.call(|reply| RoCmd::Rank { db, key: key.to_vec(), reply })?
    }

    fn select(&self, db: SubDbHandle, n: u64) -> Result<Option<Option<KvEntry<'_>>>, StorageError> {
        let row = self.ro_queue.call(|reply| RoCmd::Select { db, n, reply })??;
        Ok(row.map(|inner| inner.map(|(k, v)| (Cow::Owned(k), Cow::Owned(v)))))
    }

    fn scan_range_bounded(
        &self,
        db: SubDbHandle,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        reverse: bool,
        limit: usize,
    ) -> Result<Option<Vec<elmdb_storage::OwnedKvEntry>>, StorageError> {
        self.ro_queue.call(|reply| RoCmd::ScanRangeBounded {
            db,
            start: own_bound(start),
            end: own_bound(end),
            reverse,
            limit,
            reply,
        })?
    }

    fn txnid(&self) -> u64 {
        self.txnid
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        self.ro_queue.call(|reply| RoCmd::OpenSubDbExisting { name: name.to_owned(), flags, reply })?
    }

    fn open_subdb_ro(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        self.ro_queue.call(|reply| RoCmd::OpenSubDbRo { name: name.to_owned(), flags, reply })?
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        self.ro_queue.call(|reply| RoCmd::IsIntegerKey { db, reply })?
    }
}

/// Read-write transaction backed by either an eager `hardwood::Tx` or a lazy read-to-write
/// `hardwood::Unit` on the owner thread. `'static` with zero `unsafe`.
pub struct HardwoodActorWriteTxn {
    unit_queue: Arc<Queue<WriteCmd>>,
    lock_scope: LockScopeId,
    reads_from: u64,
    commit_seq: Option<u64>,
    savepoint_depth: u32,
    finished: bool,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl HardwoodActorWriteTxn {
    fn ensure_write_upgraded_hw(&mut self) -> Result<(), HardwoodError> {
        if self.commit_seq.is_some() {
            return Ok(());
        }
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::EnsureWriteUpgraded { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        let cseq = rx.recv().map_err(|_| HardwoodError::Closed)??;
        self.commit_seq = Some(cseq);
        Ok(())
    }

    pub fn changed_since_in_tx(
        &self,
        types: &[&str],
        position: &ChangedPosition,
        upper_seq: Seq,
        limit: usize,
    ) -> Result<ChangedEntities, HardwoodError> {
        let (tx, rx) = oneshot();
        self.unit_queue
            .send(WriteCmd::ChangedSince {
                types: types.iter().map(|s| (*s).to_owned()).collect(),
                position: position.clone(),
                upper_seq,
                limit,
                reply: tx,
            })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn read_cursor_in_tx(&self, name: &str) -> Result<Option<StoredCursorValue>, HardwoodError> {
        let (tx, rx) = oneshot();
        self.unit_queue
            .send(WriteCmd::ReadCursor { name: name.to_owned(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn advance_cursor_in_tx(
        &mut self,
        name: &str,
        expected: Option<&StoredCursorValue>,
        spec: &CursorAdvanceSpec,
    ) -> Result<StoredCursorValue, HardwoodError> {
        self.ensure_write_upgraded_hw()?;
        let (tx, rx) = oneshot();
        self.unit_queue
            .send(WriteCmd::AdvanceCursor {
                name: name.to_owned(),
                expected: expected.cloned(),
                spec: spec.clone(),
                reply: tx,
            })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn reset_cursor_in_tx(&mut self, name: &str) -> Result<bool, HardwoodError> {
        self.ensure_write_upgraded_hw()?;
        let (tx, rx) = oneshot();
        self.unit_queue
            .send(WriteCmd::ResetCursor { name: name.to_owned(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn write_feed_entries_in_tx(
        &mut self,
        commit_seq: Seq,
        entries: Vec<FeedDeltaEntry>,
    ) -> Result<usize, HardwoodError> {
        self.ensure_write_upgraded_hw()?;
        let (tx, rx) = oneshot();
        self.unit_queue
            .send(WriteCmd::WriteFeedEntries { commit_seq, entries, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn prune_feed_to_active_cursors_in_tx(&mut self) -> Result<Option<Seq>, HardwoodError> {
        self.ensure_write_upgraded_hw()?;
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::PruneFeedToActiveCursors { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn mark_maintains_in_tx(&mut self) -> Result<(), HardwoodError> {
        self.ensure_write_upgraded_hw()?;
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::MarkMaintains { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    /// Atomically verifies under the writer lock that the history this transaction builds on
    /// holds `seq` (`hardwood::Tx::holds`).
    ///
    /// Returns `Ok(true)` immediately for `Seq::NONE` without upgrading a lazy unit. For any
    /// non-zero sequence, upgrades a lazy unit to a writer and updates `reads_from` and
    /// `commit_seq` from the active writer state.
    pub fn holds_in_tx(&mut self, seq: Seq) -> Result<bool, HardwoodError> {
        if seq == Seq::NONE {
            return Ok(true);
        }
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::Holds { seq, reply: tx }).map_err(|_| HardwoodError::Closed)?;
        let (held, rf, cseq) = rx.recv().map_err(|_| HardwoodError::Closed)??;
        self.reads_from = rf;
        if cseq != 0 {
            self.commit_seq = Some(cseq);
        }
        Ok(held)
    }
}

impl Drop for HardwoodActorWriteTxn {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.unit_queue.send(WriteCmd::AbortRoot);
            self.unit_queue.close();
            self.finished = true;
        }
        release_active_actor_write(self.lock_scope, &self.unit_queue);
    }
}

impl HardwoodAccess for HardwoodActorWriteTxn {
    fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::HwGet { tree: tree.to_vec(), key: key.to_vec(), reply })?
    }

    fn hw_scan(
        &self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::HwScan {
            tree: tree.to_vec(),
            range: range.clone(),
            reverse,
            limit,
            reply,
        })?
    }
}

impl KvRead for HardwoodActorWriteTxn {
    type Cursor<'a>
        = HardwoodCursor<'a, Self>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        Ok(self.unit_queue.call(|reply| WriteCmd::Get { db, key: key.to_vec(), reply })??.map(Cow::Owned))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let (tree, flags) = self.unit_queue.call(|reply| WriteCmd::ResolveSubDb { db, reply })??;
        Ok(HardwoodCursor::new(self, Arc::new(tree), flags))
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::Entries { db, reply })?
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::CountIn { db, start: own_bound(start), end: own_bound(end), reply })?
    }

    fn rank(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<u64>, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::Rank { db, key: key.to_vec(), reply })?
    }

    fn select(&self, db: SubDbHandle, n: u64) -> Result<Option<Option<KvEntry<'_>>>, StorageError> {
        let row = self.unit_queue.call(|reply| WriteCmd::Select { db, n, reply })??;
        Ok(row.map(|inner| inner.map(|(k, v)| (Cow::Owned(k), Cow::Owned(v)))))
    }

    fn scan_range_bounded(
        &self,
        db: SubDbHandle,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        reverse: bool,
        limit: usize,
    ) -> Result<Option<Vec<elmdb_storage::OwnedKvEntry>>, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::ScanRangeBounded {
            db,
            start: own_bound(start),
            end: own_bound(end),
            reverse,
            limit,
            reply,
        })?
    }

    fn txnid(&self) -> u64 {
        self.commit_seq.unwrap_or(self.reads_from)
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::OpenSubDbExisting { name: name.to_owned(), flags, reply })?
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        self.unit_queue.call(|reply| WriteCmd::IsIntegerKey { db, reply })?
    }
}

impl KvMut for HardwoodActorWriteTxn {
    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        self.ensure_write_upgraded()?;
        self.unit_queue.call(|reply| WriteCmd::OpenSubDb { name: name.to_owned(), flags, reply })?
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        self.ensure_write_upgraded()?;
        self.unit_queue.call(|reply| WriteCmd::Put { db, key: key.to_vec(), val: val.to_vec(), reply })?
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        self.ensure_write_upgraded()?;
        self.unit_queue.call(|reply| WriteCmd::PutNoOverwrite { db, key: key.to_vec(), val: val.to_vec(), reply })?
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        self.ensure_write_upgraded()?;
        self.unit_queue.call(|reply| WriteCmd::Del { db, key: key.to_vec(), reply })?
    }

    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        self.ensure_write_upgraded()?;
        self.unit_queue.call(|reply| WriteCmd::Truncate { db, reply })?
    }

    fn drop_subdb(&mut self, name: &str) -> Result<bool, StorageError> {
        self.ensure_write_upgraded()?;
        self.unit_queue.call(|reply| WriteCmd::DropSubDb { name: name.to_owned(), reply })?
    }

    fn delete_range(&mut self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, StorageError> {
        self.ensure_write_upgraded()?;
        self.unit_queue.call(|reply| WriteCmd::DeleteRange {
            db,
            start: own_bound(start),
            end: own_bound(end),
            reply,
        })?
    }
}

impl KvWrite for HardwoodActorWriteTxn {
    fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::BeginSavepoint { reply: tx })?;
        let d = rx.recv()??;
        self.savepoint_depth = d;
        Ok(d)
    }

    fn commit_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        if depth == 0 || depth != self.savepoint_depth {
            return Err(StorageError::SavepointMismatch { expected: self.savepoint_depth, actual: depth });
        }
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::CommitSavepoint { reply: tx })?;
        rx.recv()??;
        self.savepoint_depth -= 1;
        Ok(())
    }

    fn abort_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        if depth == 0 || depth != self.savepoint_depth {
            return Err(StorageError::SavepointMismatch { expected: self.savepoint_depth, actual: depth });
        }
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::AbortSavepoint { reply: tx })?;
        rx.recv()??;
        self.savepoint_depth -= 1;
        Ok(())
    }

    fn savepoint_depth(&self) -> u32 {
        self.savepoint_depth
    }

    fn reads_from_seq(&self) -> Option<u64> {
        Some(self.reads_from)
    }

    fn commit_seq_override(&self) -> Option<u64> {
        self.commit_seq
    }

    fn ensure_write_upgraded(&mut self) -> Result<(), StorageError> {
        self.ensure_write_upgraded_hw().map_err(StorageError::from)
    }

    fn unit_poison_error(&self) -> Option<StorageError> {
        if self.finished {
            return None;
        }
        let (tx, rx) = oneshot();
        if self.unit_queue.send(WriteCmd::CheckPoison { reply: tx }).is_err() {
            return None;
        }
        rx.recv().ok().flatten()
    }

    fn mark_maintains(&mut self) -> Result<(), StorageError> {
        self.mark_maintains_in_tx().map_err(StorageError::from)
    }

    fn replace_subdb_sorted(
        &mut self,
        db: SubDbHandle,
        entries: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>>,
    ) -> Result<(), StorageError> {
        struct StreamDropGuard<'a>(&'a Queue<BulkLoadMsg>);
        impl Drop for StreamDropGuard<'_> {
            fn drop(&mut self) {
                self.0.close();
            }
        }
        fn send_chunk(
            stream: &Queue<BulkLoadMsg>,
            done_rx: &mut Option<ReplyRx<Result<(), StorageError>>>,
            rows: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), StorageError> {
            let (ack_tx, ack_rx) = oneshot();
            if stream.send(BulkLoadMsg::Chunk { rows, ack: ack_tx }).is_err() {
                let err = done_rx.take().and_then(|rx| rx.recv().ok()).and_then(Result::err);
                return Err(err.unwrap_or(StorageError::Closed));
            }
            match ack_rx.recv() {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => {
                    stream.close();
                    if let Some(rx) = done_rx.take() {
                        let _ = rx.recv();
                    }
                    Err(err)
                }
                Err(_) => {
                    let err = done_rx.take().and_then(|rx| rx.recv().ok()).and_then(Result::err);
                    Err(err.unwrap_or(StorageError::Closed))
                }
            }
        }

        self.ensure_write_upgraded()?;
        let stream = Queue::new();
        let _close_guard = StreamDropGuard(&stream);
        let (done_tx, done_rx) = oneshot();
        let mut done_rx = Some(done_rx);
        self.unit_queue.send(WriteCmd::ReplaceSubDbSorted { db, stream: Arc::clone(&stream), reply: done_tx })?;
        const CHUNK_ROWS: usize = 256;
        let mut buf: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(CHUNK_ROWS);
        for item in entries {
            let pair = match item {
                Ok(p) => p,
                Err(err) => {
                    stream.close();
                    if let Some(rx) = done_rx.take() {
                        let _ = rx.recv();
                    }
                    return Err(err);
                }
            };
            buf.push(pair);
            if buf.len() >= CHUNK_ROWS {
                let batch = std::mem::replace(&mut buf, Vec::with_capacity(CHUNK_ROWS));
                send_chunk(&stream, &mut done_rx, batch)?;
            }
        }
        if !buf.is_empty() {
            send_chunk(&stream, &mut done_rx, buf)?;
        }
        let _ = stream.send_and_close(BulkLoadMsg::Finish);
        done_rx.take().map_or(Err(StorageError::Closed), |rx| rx.recv()?)
    }

    fn commit(mut self) -> Result<CommitReceipt, StorageError> {
        if self.savepoint_depth != 0 {
            return Err(StorageError::SavepointMismatch { expected: 0, actual: self.savepoint_depth });
        }
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::CommitRoot { reply: tx })?;
        let receipt = rx.recv()??;
        self.finished = true;
        self.unit_queue.close();
        Ok(receipt)
    }

    fn abort(mut self) {
        let _ = self.unit_queue.send(WriteCmd::AbortRoot);
        self.finished = true;
        self.unit_queue.close();
    }
}

impl HardwoodKvStore {
    /// Returns `true` if the database currently has committed writes not yet proven durable on disk.
    pub fn has_unsynced_commits(&self) -> Result<bool, StorageError> {
        self.ensure_not_in_actor_read().map_err(StorageError::from)?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::HasUnsynced { reply: tx })?;
        rx.recv()?
    }
}

impl KvStore for HardwoodKvStore {
    type RoTxn<'a> = HardwoodActorReadTxn;
    type DirectRoTxn<'a> = HardwoodDirectReadTxn<'a>;
    type RwTxn = HardwoodActorWriteTxn;

    fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError> {
        self.begin_read_with_kept(false)
    }

    fn with_read<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>,
    {
        self.with_read_inner(false, f)
    }

    fn with_read_kept<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>,
    {
        self.with_read_inner(true, f)
    }

    fn begin_write(&self) -> Result<Self::RwTxn, StorageError> {
        if self.actor.read_only {
            return Err(StorageError::ReadOnly);
        }
        self.ensure_not_in_actor_read().map_err(StorageError::from)?;
        let unit_queue = Queue::new();
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::BeginWrite { unit_queue: Arc::clone(&unit_queue), reply: tx })?;
        let info = rx.recv()??;
        register_active_actor_write(self.actor.lock_scope, &unit_queue);
        Ok(HardwoodActorWriteTxn {
            unit_queue,
            lock_scope: self.actor.lock_scope,
            reads_from: info.reads_from,
            commit_seq: info.commit_seq,
            savepoint_depth: 0,
            finished: false,
            _not_send: std::marker::PhantomData,
        })
    }

    fn begin_lazy_write(&self) -> Result<Self::RwTxn, StorageError> {
        if self.actor.read_only {
            return Err(StorageError::ReadOnly);
        }
        self.ensure_not_in_actor_read().map_err(StorageError::from)?;
        let unit_queue = Queue::new();
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::BeginLazyUnit { unit_queue: Arc::clone(&unit_queue), reply: tx })?;
        let info = rx.recv()??;
        register_active_actor_write(self.actor.lock_scope, &unit_queue);
        Ok(HardwoodActorWriteTxn {
            unit_queue,
            lock_scope: self.actor.lock_scope,
            reads_from: info.reads_from,
            commit_seq: info.commit_seq,
            savepoint_depth: 0,
            finished: false,
            _not_send: std::marker::PhantomData,
        })
    }

    fn open_subdb_ro(
        &self,
        txn: &Self::RoTxn<'_>,
        name: &str,
        flags: DbFlags,
    ) -> Result<Option<SubDbHandle>, StorageError> {
        let (tx, rx) = oneshot();
        txn.ro_queue.send(RoCmd::OpenSubDbRo { name: name.to_owned(), flags, reply: tx })?;
        rx.recv()?
    }

    fn sync(&self) -> Result<(), StorageError> {
        self.ensure_not_in_actor_read().map_err(StorageError::from)?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::SyncCommitted { reply: tx })?;
        rx.recv()?
    }

    fn sync_seq(&self, seq: u64) -> Result<(), StorageError> {
        self.ensure_not_in_actor_read().map_err(StorageError::from)?;
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::SyncSeq { seq: crate::layout::u64_to_seq(seq), reply: tx })?;
        rx.recv()?
    }

    fn lock_scope_id(&self) -> LockScopeId {
        self.actor.lock_scope
    }

    fn last_txnid(&self) -> Result<u64, StorageError> {
        let seq = self.committed().map_err(StorageError::from)?;
        Ok(seq_to_u64(seq))
    }

    fn map_size(&self) -> usize {
        std::fs::metadata(self.dir().join("data")).map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX))
    }

    fn page_size(&self) -> usize {
        4096
    }

    fn is_foreign_non_empty(&self, ro: &Self::DirectRoTxn<'_>) -> bool {
        ro.has_catalog().unwrap_or(true)
    }

    fn journal_changes_since(&self, after_txnid: u64) -> Result<Option<Vec<JournalCommitChanges>>, StorageError> {
        if self.actor.read_only {
            return Ok(None);
        }
        let Some(commits) = self.changes(crate::layout::u64_to_seq(after_txnid)).map_err(StorageError::from)? else {
            return Ok(None);
        };
        const POINT_KEY_CAP: usize = 256;
        let mut out = Vec::with_capacity(commits.len());
        for (seq, ranges) in commits {
            let mut has_broad_change = false;
            let mut point_keys = Vec::new();
            for (tree, tree_ranges) in ranges.of_trees() {
                // Skip hardwood internal metadata trees (`\0epochs`, `\0cursors`, etc.).
                if tree.first() == Some(&0) {
                    continue;
                }
                let Ok(tree_str) = std::str::from_utf8(tree) else {
                    has_broad_change = true;
                    point_keys.clear();
                    break;
                };
                if tree_str == "embeddings" {
                    has_broad_change = true;
                    point_keys.clear();
                    break;
                }
                let track_points = matches!(tree_str, "meta" | "entities" | "adj");
                for (lo, hi) in tree_ranges {
                    match (lo, hi) {
                        (Bound::Included(a), Bound::Included(b)) if a == b => {
                            if track_points {
                                if point_keys.len() == POINT_KEY_CAP {
                                    has_broad_change = true;
                                    point_keys.clear();
                                    break;
                                }
                                point_keys.push((tree_str.to_owned(), a.clone()));
                            }
                        }
                        // Any non-point range (`Drop`, `Plant`, `Rename`, `Swap`, `DeleteRange`)
                        // on ANY user/system tree fails safe as a broad change.
                        _ => {
                            has_broad_change = true;
                            point_keys.clear();
                            break;
                        }
                    }
                }
                if has_broad_change {
                    break;
                }
            }
            // Skip pure internal hardwood bookkeeping commits (`\0epochs` only) and non-data
            // counter writes that touched none of `meta`/`entities`/`adj`/`embeddings`.
            if !has_broad_change && point_keys.is_empty() && !ranges.maintains() {
                continue;
            }
            out.push(JournalCommitChanges {
                txnid: seq_to_u64(seq),
                maintains: ranges.maintains(),
                has_broad_change,
                point_keys,
            });
        }
        Ok(Some(out))
    }

    fn copy_compacted(&self, target_dir: &Path) -> Result<CommitReceipt, StorageError> {
        let rc = self.backup_to(target_dir).map_err(StorageError::from)?;
        Ok(CommitReceipt { txnid: seq_to_u64(rc.source_seq) })
    }
}

#[cfg(all(test, not(loom)))]
mod queue_unit_tests {
    use super::*;

    #[test]
    fn queue_call_handles_reply_dropped_sender_and_closed_queue_without_deadlock() {
        let q: Arc<Queue<ReplyTx<u32>>> = Queue::new();
        let q_worker = Arc::clone(&q);
        let worker = std::thread::spawn(move || {
            let first = q_worker.recv().expect("first");
            first.send(42);
            let second = q_worker.recv().expect("second");
            drop(second);
        });
        assert_eq!(q.call(|tx| tx).unwrap(), 42);
        assert!(matches!(q.call(|tx| tx), Err(StorageError::Closed)));
        worker.join().unwrap();

        q.close();
        assert!(matches!(q.call(|tx| tx), Err(StorageError::Closed)));
    }

    #[test]
    fn actor_read_txn_finish_propagates_end_read_snapshot_expired_and_nested_skips_end_read() {
        let ro_queue: Arc<Queue<RoCmd>> = Queue::new();
        let q_actor = Arc::clone(&ro_queue);
        let actor = std::thread::spawn(move || {
            let cmd = q_actor.recv().expect("expected EndRead");
            match cmd {
                RoCmd::EndRead { reply } => {
                    reply
                        .expect("finish() must pass reply channel")
                        .send(Err(StorageError::SnapshotExpired("post-closure check failed".into())));
                }
                _ => panic!("unexpected RoCmd"),
            }
        });

        let scope = LockScopeId::fresh();
        let _ = try_with_actor_reads(|map| {
            map.borrow_mut()
                .insert(scope, ActiveActorRead { ro_queue: Arc::clone(&ro_queue), txnid: 7, kept: false, depth: 2 });
        });

        // Nested txn MUST NOT send EndRead or clear the outer entry.
        let nested = HardwoodActorReadTxn {
            ro_queue: Arc::clone(&ro_queue),
            txnid: 7,
            scope,
            is_nested: true,
            finished: false,
            _not_send: std::marker::PhantomData,
        };
        assert!(nested.finish().is_ok());
        assert!(
            try_with_actor_reads(|map| map.borrow().get(&scope).map(|e| e.depth)) == Some(Some(1)),
            "nested finish must decrement depth to 1 without removing outer entry"
        );

        // Outer txn MUST send EndRead with reply and surface SnapshotExpired!
        let outer = HardwoodActorReadTxn {
            ro_queue,
            txnid: 7,
            scope,
            is_nested: false,
            finished: false,
            _not_send: std::marker::PhantomData,
        };
        let err = outer.finish().expect_err("outer finish must propagate SnapshotExpired from actor");
        assert!(matches!(err, StorageError::SnapshotExpired(_)), "expected SnapshotExpired, got {err:?}");
        assert!(
            try_with_actor_reads(|map| map.borrow().contains_key(&scope)) == Some(false),
            "outer finish must remove ACTIVE_ACTOR_READS entry"
        );
        actor.join().unwrap();
    }

    #[test]
    fn hardwood_kv_select_rank_integer_key_epoch_invalidation_and_sync_at_exit() {
        let dir = tempfile::tempdir().unwrap();
        let store = HardwoodKvStore::open(dir.path(), false).unwrap();

        // 1. `HardwoodActorWriteTxn::select`, `HardwoodDirectReadTxn::is_integer_key`,
        // `HardwoodActorReadTxn::rank`, and `WriteCmd::OpenSubDbExisting`.
        let (str_db, int_db) = {
            let mut w = store.begin_write().unwrap();
            let sdb = w.open_subdb("str_t", DbFlags::DEFAULT).unwrap();
            let idb = w.open_subdb("int_t", DbFlags::INTEGER_KEY).unwrap();
            w.put(sdb, b"a", b"1").unwrap();
            w.put(sdb, b"b", b"2").unwrap();
            w.put(sdb, b"c", b"3").unwrap();
            w.put(idb, &10u64.to_ne_bytes(), b"ten").unwrap();
            let sel = w.select(sdb, 1).unwrap().expect("select supported").expect("row 1 exists");
            assert_eq!(sel.0.as_ref(), b"b");
            assert_eq!(sel.1.as_ref(), b"2");
            assert!(w.select(sdb, 9).unwrap().expect("select supported").is_none());
            assert!(w.open_subdb_existing("missing_tree", DbFlags::DEFAULT).unwrap().is_none());
            w.commit().unwrap();
            (sdb, idb)
        };
        let store = &store;

        store
            .with_read(|ro| -> Result<(), StorageError> {
                assert!(!ro.is_integer_key(str_db)?);
                assert!(ro.is_integer_key(int_db)?);
                let sel = ro.select(str_db, 1)?.expect("select supported").expect("row 1");
                assert_eq!(sel.0.as_ref(), b"b");
                assert_eq!(sel.1.as_ref(), b"2");
                Ok(())
            })
            .unwrap();

        {
            let ro = store.begin_read().unwrap();
            assert_eq!(ro.rank(str_db, b"c").unwrap(), Some(2));
            // 2. `sync_at_exit` while inside an actor read must NOT enqueue `SyncCommitted`
            // onto the blocked actor's `cmd_queue` (kills `delete !` at `is_in_actor_read`).
            assert!(store.actor.cmd_queue.state.lock().unwrap().items.is_empty());
            store.sync_at_exit(Duration::from_millis(20)).unwrap();
            assert!(
                store.actor.cmd_queue.state.lock().unwrap().items.is_empty(),
                "sync_at_exit inside actor read must bypass actor cmd_queue"
            );
            ro.finish().unwrap();
        }

        // 3. `invalidate_thread_readers` bumps `epoch_gen` and evicts TLS reader;
        // `with_read_inner` rejects a cached reader whose `epoch_gen != cur_epoch`.
        let scope = store.actor.lock_scope;
        assert_eq!(store.actor.epoch_gen.load(Ordering::Acquire), 0);
        store.invalidate_thread_readers();
        assert_eq!(store.actor.epoch_gen.load(Ordering::Acquire), 1);
        assert_eq!(
            try_with_thread_readers(|m| m.borrow().contains_key(&scope)),
            Some(false),
            "invalidate_thread_readers must evict cached TLS reader"
        );

        // Populate TLS reader at epoch 1, bump epoch_gen to 2 without evicting, then read again.
        store.with_read(|_| Ok::<_, StorageError>(())).unwrap();
        assert_eq!(try_with_thread_readers(|m| m.borrow().get(&scope).map(|e| e.epoch_gen)), Some(Some(1)));
        store.actor.epoch_gen.fetch_add(1, Ordering::AcqRel);
        store.with_read(|_| Ok::<_, StorageError>(())).unwrap();
        assert_eq!(
            try_with_thread_readers(|m| m.borrow().get(&scope).map(|e| e.epoch_gen)),
            Some(Some(2)),
            "stale TLS reader with mismatched epoch_gen must be replaced"
        );
        store.close();

        // 4. `HardwoodWriteTxn::{select, del}` directly via `HardwoodStore`.
        let dir2 = tempfile::tempdir().unwrap();
        let hw = crate::HardwoodStore::open(dir2.path()).unwrap();
        let reg = Arc::new(RwLock::new(crate::kv::SubDbRegistry::new()));
        hw.write(|tx| -> Result<(), StorageError> {
            let mut w = crate::kv::HardwoodWriteTxn::new(tx, &reg).map_err(StorageError::from)?;
            let db = w.open_subdb("direct_t", DbFlags::DEFAULT)?;
            w.put(db, b"k1", b"v1")?;
            w.put(db, b"k2", b"v2")?;
            let row = w.select(db, 1)?.expect("select supported").expect("row 1");
            assert_eq!(row.0.as_ref(), b"k2");
            assert_eq!(row.1.as_ref(), b"v2");
            assert!(w.select(db, 5)?.expect("select supported").is_none());
            assert!(w.del(db, b"k1")?);
            assert!(!w.del(db, b"missing")?);
            Ok(())
        })
        .unwrap();
        hw.close();

        // 5. `with_read_inner` maps missing `data` file (`ErrorKind::NotFound`) to `StorageError::NoDatabase`.
        let dir3 = tempfile::tempdir().unwrap();
        let store3 = HardwoodKvStore::open(dir3.path(), false).unwrap();
        store3.invalidate_thread_readers();
        std::fs::remove_file(dir3.path().join("data")).unwrap();
        let err = store3.with_read(|_| Ok::<_, StorageError>(())).unwrap_err();
        assert!(matches!(err, StorageError::NoDatabase(_)), "expected NoDatabase, got {err:?}");
        drop(store3);
    }

    #[test]
    fn scan_range_bounded_validates_handle_on_zero_limit_across_ro_and_rw() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = HardwoodKvStore::open(dir.path(), false).expect("open");
        let bad = SubDbHandle::from_raw(999_999);
        let ro_err = store
            .with_read(|ro| ro.scan_range_bounded(bad, Bound::Unbounded, Bound::Unbounded, false, 0))
            .expect_err("zero-limit RO scan must reject invalid handle");
        assert!(matches!(ro_err, StorageError::InvalidSubDb { .. }), "expected InvalidSubDb, got {ro_err:?}");

        let rw = store.begin_write().expect("begin_write");
        let rw_err = rw
            .scan_range_bounded(bad, Bound::Unbounded, Bound::Unbounded, false, 0)
            .expect_err("zero-limit RW scan must reject invalid handle");
        assert!(matches!(rw_err, StorageError::InvalidSubDb { .. }), "expected InvalidSubDb, got {rw_err:?}");
        drop(rw);
        store.close();
    }

    #[test]
    fn read_only_kv_store_zero_write_sync_unsynced_and_adapter() {
        assert!(matches!(
            DirectReadErrAdapter::<StorageError>::from(hardwood::Error::Expired),
            DirectReadErrAdapter::Expired
        ));
        assert!(matches!(
            DirectReadErrAdapter::<StorageError>::from(hardwood::Error::Poisoned),
            DirectReadErrAdapter::Inner(StorageError::Poisoned(_))
        ));

        // 0-commit DB: `ro.sync()` must still reject with `ReadOnly` (not fall through to Seq::NONE).
        let empty_dir = tempfile::tempdir().expect("empty tempdir");
        HardwoodStore::open(empty_dir.path()).expect("init empty").close();
        let ro_empty = HardwoodKvStore::open(empty_dir.path(), true).expect("open empty ro");
        assert!(matches!(ro_empty.sync(), Err(StorageError::ReadOnly)));
        assert!(!ro_empty.has_unsynced_commits().expect("has_unsynced empty ro"));
        ro_empty.close();

        let dir = tempfile::tempdir().expect("tempdir");
        {
            let rw = HardwoodStore::open(dir.path()).expect("open rw");
            let ((), c) = rw
                .write(|tx| {
                    tx.put(crate::layout::TREE_META, b"k", b"v")?;
                    Ok::<_, HardwoodError>(())
                })
                .expect("write");
            rw.wait_durable_strict(c.seq).expect("sync");
            rw.close();
        }

        let ro = HardwoodKvStore::open(dir.path(), true).expect("open ro");
        assert!(ro.is_read_only());
        assert!(!ro.has_unsynced_commits().expect("has_unsynced on ro"));
        assert!(matches!(ro.sync(), Err(StorageError::ReadOnly)));
        assert!(matches!(ro.sync_seq(0), Err(StorageError::ReadOnly)));
        assert!(matches!(ro.replace_with_dir(empty_dir.path()), Err(HardwoodError::ReadOnly)));
        assert!(matches!(ro.clear_with_meta(&[], &[]), Err(HardwoodError::ReadOnly)));
        assert!(matches!(ro.reset(), Err(HardwoodError::ReadOnly)));
        assert!(matches!(ro.reset_cursor_standalone("c1"), Err(HardwoodError::ReadOnly)));
        let v1 = ro
            .with_read(|txn| {
                let meta = txn.open_subdb_existing("meta", DbFlags::DEFAULT)?.expect("meta exists");
                Ok::<_, StorageError>(txn.get(meta, b"k")?.map(|b| b.into_owned()))
            })
            .expect("with_read ro");
        assert_eq!(v1.as_deref(), Some(&b"v"[..]));
        let v2 = ro
            .with_read_kept(|txn| {
                let meta = txn.open_subdb_existing("meta", DbFlags::DEFAULT)?.expect("meta exists");
                Ok::<_, StorageError>(txn.get(meta, b"k")?.map(|b| b.into_owned()))
            })
            .expect("with_read_kept ro");
        assert_eq!(v2.as_deref(), Some(&b"v"[..]));

        // High #2 & Medium #3: expire owner-thread `ThreadReader(ReadOnly)` via 2 clean-close
        // checkpoints, verify owner-thread eviction + actor RefreshReadOnly keep `committed()` coherent.
        let initial_seq = ro.committed().expect("initial committed");
        let mut latest_seq = initial_seq;
        for step in 0u8..2 {
            let rw = HardwoodStore::open(dir.path()).expect("open checkpoint writer");
            let key = format!("cp-{step}");
            let ((), c) = rw
                .write(|tx| {
                    tx.put(crate::layout::TREE_META, key.as_bytes(), b"ok")?;
                    Ok::<_, HardwoodError>(())
                })
                .expect("write checkpoint row");
            latest_seq = c.seq;
            rw.close();
        }
        let exp_err = ro
            .with_read(|txn| {
                let meta = txn.open_subdb_existing("meta", DbFlags::DEFAULT)?.expect("meta");
                Ok::<_, StorageError>(txn.get(meta, b"k")?.map(|b| b.into_owned()))
            })
            .expect_err("owner-thread ReadOnly must observe SnapshotExpired after 2 checkpoints");
        assert!(matches!(exp_err, StorageError::SnapshotExpired(_)), "expected SnapshotExpired, got {exp_err:?}");
        let retry_val = ro
            .with_read(|txn| {
                let meta = txn.open_subdb_existing("meta", DbFlags::DEFAULT)?.expect("meta");
                Ok::<_, StorageError>(txn.get(meta, b"cp-1")?.map(|b| b.into_owned()))
            })
            .expect("retry after expire must succeed");
        assert_eq!(retry_val.as_deref(), Some(&b"ok"[..]));
        let after_seq = ro.committed().expect("committed after expire");
        assert!(after_seq >= latest_seq, "actor committed() must advance after owner-thread ReadOnly refresh");

        // Round-2 High #1: owner-thread `with_read()` expiring while holding an active `begin_read()`
        // must NOT self-deadlock on `ActorCmd::RefreshReadOnly`.
        let held_ro = ro.begin_read().expect("begin_read on ro");
        for step in 2u8..4 {
            let rw = HardwoodStore::open(dir.path()).expect("open checkpoint writer");
            let key = format!("cp-{step}");
            let ((), _) = rw
                .write(|tx| {
                    tx.put(crate::layout::TREE_META, key.as_bytes(), b"ok2")?;
                    Ok::<_, HardwoodError>(())
                })
                .expect("write checkpoint row");
            rw.close();
        }
        let nested_exp = ro
            .with_read(|txn| {
                let meta = txn.open_subdb_existing("meta", DbFlags::DEFAULT)?.expect("meta");
                Ok::<_, StorageError>(txn.get(meta, b"k")?.map(|b| b.into_owned()))
            })
            .expect_err("expired with_read while holding begin_read must return SnapshotExpired, not deadlock");
        assert!(matches!(nested_exp, StorageError::SnapshotExpired(_)), "got {nested_exp:?}");
        drop(held_ro);
        ro.close();
    }

    #[test]
    fn stage1a_p0_and_high_unit_tests() {
        use crate::{CursorPassTarget, CursorPositionTarget};
        use std::ops::Bound;

        let dir = tempfile::tempdir().expect("tempdir");
        let main_tid = std::thread::current().id();
        let path = dir.path().to_path_buf();
        // P0.1: `open_with_owner_thread(Some(main_tid))` from background thread enables zero-hop reads on main thread.
        let store = std::thread::spawn(move || {
            HardwoodKvStore::open_with_owner_thread(&path, false, None, Some(main_tid)).expect("open")
        })
        .join()
        .unwrap();
        assert_eq!(store.actor.owner_thread, main_tid);

        // Seed meta + entities + test H1 `HardwoodActorWriteTxn::delete_range` on eager & lazy txns.
        let (meta, entities) = {
            let mut tx = store.begin_write().expect("begin_write");
            let meta = KvMut::open_subdb(&mut tx, "meta", DbFlags::DEFAULT).expect("meta");
            let entities = KvMut::open_subdb(&mut tx, "entities", DbFlags::DEFAULT).expect("entities");
            KvMut::put(&mut tx, meta, b"seed", b"1").expect("put seed");
            for k in [b"a", b"b", b"c", b"d"] {
                KvMut::put(&mut tx, entities, k, k).expect("put ent");
            }
            assert_eq!(
                KvMut::delete_range(&mut tx, entities, Bound::Included(&b"b"[..]), Bound::Excluded(&b"d"[..])).unwrap(),
                2
            );
            let receipt = tx.commit().expect("commit");
            // P0.2: `sync_seq` accepts exact committed seq and rejects fabricated other-epoch seq.
            store.sync_seq(receipt.txnid).expect("sync_seq ok");
            let bogus = crate::layout::seq_to_u64(Seq::new(77, 1));
            assert!(store.sync_seq(bogus).is_err(), "sync_seq must reject wrong-epoch seq");
            (meta, entities)
        };

        // P0.4: `replace_subdb_sorted` on invalid handle returns InvalidSubDb without deadlocking;
        // iterator Err propagates that exact Err; valid sorted stream replaces entries cleanly.
        {
            let mut tx = store.begin_write().expect("begin_write p04");
            let rows = vec![Ok((b"k1".to_vec(), b"v1".to_vec()))];
            let mut iter = rows.into_iter();
            let err = tx.replace_subdb_sorted(SubDbHandle::from_raw(999_999), &mut iter).unwrap_err();
            assert!(matches!(err, StorageError::InvalidSubDb { .. }), "got {err:?}");

            type SortedRow = Result<(Vec<u8>, Vec<u8>), StorageError>;
            let err_rows: Vec<SortedRow> =
                vec![Ok((b"k1".to_vec(), b"v1".to_vec())), Err(StorageError::InvalidArgument("iter-boom".into()))];
            let mut err_iter = err_rows.into_iter();
            let err2 = tx.replace_subdb_sorted(entities, &mut err_iter).unwrap_err();
            assert!(matches!(err2, StorageError::InvalidArgument(ref m) if m == "iter-boom"), "got {err2:?}");

            // Valid sorted replacement including multi-chunk (>256 rows) exercises chunk ack loop.
            let big: Vec<SortedRow> = (0u16..300).map(|i| Ok((i.to_be_bytes().to_vec(), b"v".to_vec()))).collect();
            let mut big_iter = big.into_iter();
            tx.replace_subdb_sorted(entities, &mut big_iter).expect("valid replace_subdb_sorted");
            let _ = tx.commit().expect("commit p04");
        }

        // H5: all 5 mutating `*_in_tx` methods on a lazy unit upgrade and populate `commit_seq_override()`.
        {
            let spec = CursorAdvanceSpec {
                position: CursorPositionTarget::ThisCommit,
                pass: CursorPassTarget::None,
                version: 1,
            };
            let mut u1 = store.begin_lazy_write().expect("u1");
            let rf = u1.reads_from_seq().unwrap();
            assert_eq!(u1.commit_seq_override(), None);
            u1.advance_cursor_in_tx("p1", None, &spec).expect("advance_cursor_in_tx");
            assert!(u1.commit_seq_override().unwrap() > rf);
            let _ = u1.commit().expect("commit u1");

            let mut u2 = store.begin_lazy_write().expect("u2");
            let _ = u2.reset_cursor_in_tx("p1").expect("reset_cursor_in_tx");
            assert!(u2.commit_seq_override().is_some());
            u2.abort();

            let mut u3 = store.begin_lazy_write().expect("u3");
            let _ = u3.write_feed_entries_in_tx(Seq::new(0, 1), Vec::new()).expect("write_feed_entries_in_tx");
            assert!(u3.commit_seq_override().is_some());
            u3.abort();

            let mut u4 = store.begin_lazy_write().expect("u4");
            let _ = u4.prune_feed_to_active_cursors_in_tx().expect("prune_feed_to_active_cursors_in_tx");
            assert!(u4.commit_seq_override().is_some());
            u4.abort();

            let mut u5 = store.begin_lazy_write().expect("u5");
            u5.mark_maintains_in_tx().expect("mark_maintains_in_tx");
            assert!(u5.commit_seq_override().is_some());
            u5.abort();

            // Lazy unit delete_range + replace_subdb_sorted on invalid handle.
            let mut u6 = store.begin_lazy_write().expect("u6");
            assert!(KvMut::delete_range(&mut u6, entities, Bound::Unbounded, Bound::Unbounded).unwrap() >= 300);
            let mut bad_iter = std::iter::once(Ok((b"a".to_vec(), b"b".to_vec())));
            assert!(matches!(
                u6.replace_subdb_sorted(SubDbHandle::from_raw(999_998), &mut bad_iter),
                Err(StorageError::InvalidSubDb { .. })
            ));
            u6.abort();
        }

        // P0.3: poisoned lazy unit `CommitSavepoint` & `AbortSavepoint` unwind without spinning.
        {
            let mut unit = store.begin_lazy_write().expect("lazy p03");
            let _ = unit.get(meta, b"seed").expect("tracked read");
            let peer_dir = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let peer = HardwoodStore::open(&peer_dir).expect("peer");
                peer.write(|tx| {
                    tx.put(crate::layout::TREE_META, b"seed", b"conflict")?;
                    Ok::<_, HardwoodError>(())
                })
                .expect("peer write");
                peer.close();
            })
            .join()
            .unwrap();
            let sp = unit.begin_savepoint().expect("sp");
            let _ = KvMut::put(&mut unit, meta, b"seed", b"mine"); // triggers WriteConflict & poisons unit
            assert!(unit.commit_savepoint(sp).is_err(), "CommitSavepoint on poisoned unit must return Err");
            assert_eq!(unit.savepoint_depth(), sp, "depth preserved after failed CommitSavepoint");
            unit.abort_savepoint(sp).expect("AbortSavepoint unwinds poisoned unit cleanly");
            assert_eq!(unit.savepoint_depth(), 0);
            unit.abort();
        }

        // P0.5: `ACTIVE_ACTOR_WRITES` rejects same-thread `begin_read`, `with_read`, `committed`,
        // `durable`, `sync`, `sync_seq`, `begin_write`; and `sync_at_exit` skips blocked actor cleanly.
        {
            let tx = store.begin_write().expect("active write p05");
            assert!(matches!(store.begin_read(), Err(StorageError::InvalidArgument(_))));
            assert!(matches!(store.with_read(|_| Ok::<_, StorageError>(())), Err(StorageError::InvalidArgument(_))));
            assert!(matches!(store.committed(), Err(HardwoodError::InvalidArgument(_))));
            assert!(matches!(store.durable(Seq::NONE), Err(HardwoodError::InvalidArgument(_))));
            assert!(matches!(store.sync(), Err(StorageError::InvalidArgument(_))));
            assert!(matches!(store.sync_seq(0), Err(StorageError::InvalidArgument(_))));
            assert!(matches!(store.begin_write(), Err(StorageError::InvalidArgument(_))));
            assert!(store.actor.cmd_queue.state.lock().unwrap().items.is_empty());
            store.sync_at_exit(Duration::from_millis(20)).expect("sync_at_exit falls back without deadlocking");
            assert!(
                store.actor.cmd_queue.state.lock().unwrap().items.is_empty(),
                "sync_at_exit while holding write must skip actor cmd_queue"
            );
            // Calling `close_with_timeout(Some(2s))` solo while holding an active write txn on the SAME thread
            // aborts the write, completes shutdown cleanly within budget, and marks `shutdown_done = true`.
            store.close_with_timeout(Some(Duration::from_secs(2)));
            assert!(*store.actor.shutdown_done.0.lock().unwrap(), "shutdown_done must be true after timed close");
            assert!(!store.actor.is_actor_alive(), "actor thread must have exited");
            drop(tx);
        }

        // Concurrent `close()` callers wait on `shutdown_done` latch cleanly.
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let store2 = HardwoodKvStore::open(dir2.path(), false).expect("open2");
        let s2_clone = store2.clone();
        let h2 = std::thread::spawn(move || s2_clone.close());
        store2.close();
        h2.join().unwrap();
        assert!(*store2.actor.shutdown_done.0.lock().unwrap());
    }

    #[test]
    fn stage1b_holds_in_tx_eager_lazy_poison_and_recovery() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().expect("tempdir");
        let store = HardwoodKvStore::open(dir.path(), false).expect("open");

        // Commit S1 and sync durably.
        let s1 = {
            let mut tx = store.begin_write().expect("w1");
            let meta = KvMut::open_subdb(&mut tx, "meta", DbFlags::DEFAULT).expect("meta");
            KvMut::put(&mut tx, meta, b"k", b"v1").expect("put");
            let r = tx.commit().expect("c1");
            store.sync_seq(r.txnid).expect("sync s1");
            crate::layout::u64_to_seq(r.txnid)
        };

        // Snapshot directory state while S1 is durable in journal (before S2).
        let crash_dir = tempfile::tempdir().expect("crash_dir");
        for entry in std::fs::read_dir(dir.path()).expect("read_dir") {
            let entry = entry.expect("entry");
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == "data" || name_str.starts_with("journal-") {
                std::fs::copy(entry.path(), crash_dir.path().join(&name)).expect("copy");
            }
        }

        // Eager write txn `holds_in_tx`: NONE -> true, s1 -> true, next/future -> false, wrong epoch -> false.
        {
            let mut tx = store.begin_write().expect("eager");
            assert!(tx.holds_in_tx(Seq::NONE).unwrap());
            assert!(tx.holds_in_tx(s1).unwrap());
            let future = Seq::new(s1.epoch(), s1.place() + 1);
            assert!(!tx.holds_in_tx(future).unwrap(), "uncommitted future seq must not hold");
            assert!(!tx.holds_in_tx(Seq::new(s1.epoch() + 9, 1)).unwrap());
            tx.abort();
        }

        // Commit S2 on live store (will be absent/lost in crash_dir).
        let s2 = {
            let mut tx = store.begin_write().expect("w2");
            let meta = KvMut::open_subdb(&mut tx, "meta", DbFlags::DEFAULT).expect("meta");
            KvMut::put(&mut tx, meta, b"k", b"v2").expect("put2");
            let r = tx.commit().expect("c2");
            crate::layout::u64_to_seq(r.txnid)
        };

        // Lazy unit `holds_in_tx`: NONE stays lazy, s2 upgrades and updates commit_seq/reads_from, future is false.
        {
            let mut u = store.begin_lazy_write().expect("lazy");
            assert!(u.holds_in_tx(Seq::NONE).unwrap());
            assert_eq!(u.commit_seq_override(), None, "Seq::NONE must not upgrade lazy unit");
            assert!(u.holds_in_tx(s2).unwrap());
            assert!(u.commit_seq_override().is_some());
            assert_eq!(u.reads_from_seq(), Some(crate::layout::seq_to_u64(s2)));
            assert!(!u.holds_in_tx(Seq::new(s2.epoch(), s2.place() + 1)).unwrap());
            u.abort();
        }

        // Lazy unit `holds_in_tx`: when a peer commits S3 AFTER `begin_lazy_write` (opened at S2)
        // and BEFORE `holds_in_tx(s3)`, `holds_in_tx` must update `reads_from_seq()` to S3.
        {
            let mut u = store.begin_lazy_write().expect("lazy concurrent advance");
            assert_eq!(u.reads_from_seq(), Some(crate::layout::seq_to_u64(s2)));
            let peer_dir = dir.path().to_path_buf();
            let s3 = std::thread::spawn(move || {
                let peer = HardwoodStore::open(&peer_dir).unwrap();
                let ((), c) = peer
                    .write(|tx| {
                        tx.put(crate::layout::TREE_ENTITIES, b"peer-key", b"v3")?;
                        Ok::<_, HardwoodError>(())
                    })
                    .unwrap();
                peer.close();
                c.seq
            })
            .join()
            .unwrap();
            assert!(u.holds_in_tx(s3).unwrap(), "concurrently committed s3 must hold after upgrade");
            assert_eq!(
                u.reads_from_seq(),
                Some(crate::layout::seq_to_u64(s3)),
                "holds_in_tx must advance reads_from_seq to post-upgrade writer head"
            );
            u.abort();
        }

        // Poisoned lazy unit propagates poison from `holds_in_tx`.
        {
            let mut u = store.begin_lazy_write().expect("lazy poison");
            let meta = u.open_subdb_existing("meta", DbFlags::DEFAULT).unwrap().unwrap();
            let _ = u.get(meta, b"k").unwrap();
            let peer_dir = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let peer = HardwoodStore::open(&peer_dir).unwrap();
                peer.write(|tx| {
                    tx.put(crate::layout::TREE_META, b"k", b"peer")?;
                    Ok::<_, HardwoodError>(())
                })
                .unwrap();
                peer.close();
            })
            .join()
            .unwrap();
            let _ = KvMut::put(&mut u, meta, b"k", b"mine"); // poisons unit
            assert!(matches!(u.holds_in_tx(s2), Err(HardwoodError::WriteConflict(_))));
            u.abort();
        }
        store.close();

        // Inject torn journal tail in `crash_dir` past S1 so reopening triggers real hardwood recovery
        // (new epoch, S1 kept in `ends`, S2 lost!).
        let seg = std::fs::read_dir(crash_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("journal-")))
            .expect("journal segment");
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&seg).unwrap();
            f.seek(SeekFrom::Start(4 * 4096)).unwrap();
            f.write_all(&[0xAA; 2 * 4096]).unwrap();
            f.sync_all().unwrap();
        }
        let rec = HardwoodKvStore::open(crash_dir.path(), false).expect("recover crash_dir");
        assert!(rec.open_report().restored.is_some(), "torn tail must trigger real recovery");
        let mut u_rec = rec.begin_lazy_write().expect("lazy on recovered");
        assert!(u_rec.holds_in_tx(s1).unwrap(), "kept commit S1 must hold across recovery epoch bump");
        assert!(!u_rec.holds_in_tx(s2).unwrap(), "lost commit S2 must NOT hold after recovery");
        u_rec.abort();
        rec.close();
    }

    #[test]
    fn stage1c2b_list_cursors_for_dump_tracks_caught_up_behind_pass_reset_and_foreign_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(HardwoodKvStore::open(dir.path(), false).unwrap());

        // 1. Write a feed entry and advance 4 cursors:
        //    - `behind`: at commit 1 (before commit 2's feed entry)
        //    - `reset_me`: created then reset (soft tombstone — must be omitted)
        //    - `mid_pass`: active `pass: ThisCommit` (must report `caught_up == false`)
        //    - `caught`: advanced at commit 2 after the final feed entry (must report `caught_up == true`)
        {
            let mut hw = store.begin_lazy_write().unwrap();
            let c_behind = hw
                .advance_cursor_in_tx(
                    "behind",
                    None,
                    &CursorAdvanceSpec {
                        position: crate::CursorPositionTarget::ThisCommit,
                        pass: crate::CursorPassTarget::None,
                        version: 1,
                    },
                )
                .unwrap();
            hw.write_feed_entries_in_tx(
                c_behind.position.sequence,
                vec![crate::feed::FeedDeltaEntry { entity_id: "e1".into(), type_name: "Doc".into(), destroyed: false }],
            )
            .unwrap();
            hw.advance_cursor_in_tx(
                "reset_me",
                None,
                &CursorAdvanceSpec {
                    position: crate::CursorPositionTarget::ThisCommit,
                    pass: crate::CursorPassTarget::None,
                    version: 2,
                },
            )
            .unwrap();
            hw.commit().unwrap();
        }
        {
            let mut hw = store.begin_lazy_write().unwrap();
            let c_caught = hw
                .advance_cursor_in_tx(
                    "caught",
                    None,
                    &CursorAdvanceSpec {
                        position: crate::CursorPositionTarget::ThisCommit,
                        pass: crate::CursorPassTarget::None,
                        version: 3,
                    },
                )
                .unwrap();
            hw.write_feed_entries_in_tx(
                c_caught.position.sequence,
                vec![crate::feed::FeedDeltaEntry { entity_id: "e2".into(), type_name: "Doc".into(), destroyed: false }],
            )
            .unwrap();
            hw.advance_cursor_in_tx(
                "mid_pass",
                None,
                &CursorAdvanceSpec {
                    position: crate::CursorPositionTarget::ThisCommit,
                    pass: crate::CursorPassTarget::ThisCommit,
                    version: 4,
                },
            )
            .unwrap();
            hw.advance_cursor_in_tx(
                "mid_key",
                None,
                &CursorAdvanceSpec {
                    position: crate::CursorPositionTarget::Concrete(crate::ChangedPosition {
                        sequence: c_caught.position.sequence,
                        key: Some("e2".into()),
                    }),
                    pass: crate::CursorPassTarget::None,
                    version: 5,
                },
            )
            .unwrap();
            assert!(hw.reset_cursor_in_tx("reset_me").unwrap());
            hw.commit().unwrap();
        }

        let check_list = |got: Vec<DumpCursorEntry>| {
            let map: std::collections::BTreeMap<String, (u32, bool)> =
                got.into_iter().map(|c| (c.name, (c.value.version, c.caught_up))).collect();
            assert_eq!(map.len(), 4, "reset tombstone must be omitted, got {map:?}");
            assert_eq!(map.get("behind"), Some(&(1, false)));
            assert_eq!(map.get("caught"), Some(&(3, true)));
            assert_eq!(map.get("mid_pass"), Some(&(4, false)));
            assert_eq!(map.get("mid_key"), Some(&(5, false)));
        };

        // Owner-thread `Snap` path:
        let direct = store.with_read(|ro| Ok::<_, StorageError>(ro.list_cursors_for_dump().unwrap())).unwrap();
        check_list(direct);

        // Foreign-thread `Actor` path (`RoCmd::ListCursorsForDump`):
        let store_bg = std::sync::Arc::clone(&store);
        let foreign = std::thread::spawn(move || {
            store_bg.with_read(|ro| Ok::<_, StorageError>(ro.list_cursors_for_dump().unwrap())).unwrap()
        })
        .join()
        .unwrap();
        check_list(foreign);

        store.close();

        // Direct `has_feed_entries_after_snap` boundary (`deleted_through > after` vs `==`)
        // AND `list_cursors_for_dump_snap` desync detection (`native != Some(expected_pin)`):
        let dir2 = tempfile::tempdir().unwrap();
        let raw_hw = HardwoodStore::open(dir2.path()).unwrap();
        let (seq_k, _) = raw_hw
            .write(|tx| {
                let s = crate::store::tx_commit_seq(tx)?;
                tx.put(
                    crate::layout::TREE_META,
                    crate::layout::META_FEED_DELETED_THROUGH,
                    &crate::layout::seq_to_be_bytes(s),
                )?;
                Ok::<_, HardwoodError>(s)
            })
            .unwrap();
        let seq_before = crate::layout::u64_to_seq(crate::layout::seq_to_u64(seq_k) - 1);
        raw_hw
            .read(|snap| {
                assert!(
                    crate::feed::has_feed_entries_after_snap(snap, seq_before)?,
                    "deleted_through > after must report true"
                );
                assert!(
                    !crate::feed::has_feed_entries_after_snap(snap, seq_k)?,
                    "deleted_through == after with no feed entries after k must report false"
                );
                Ok::<_, HardwoodError>(())
            })
            .unwrap();
        // Advance a cursor natively, then advance native `\0cursors` past the envelope pin to trigger desync!
        let (c_seq, _) = raw_hw
            .write(|tx| {
                let c = crate::cursors::advance_cursor_tx(
                    tx,
                    "desync_c",
                    None,
                    &CursorAdvanceSpec {
                        position: crate::CursorPositionTarget::ThisCommit,
                        pass: crate::CursorPassTarget::None,
                        version: 1,
                    },
                )?;
                Ok::<_, HardwoodError>(c.native_pin)
            })
            .unwrap();
        raw_hw
            .write(|tx| {
                let s2 = crate::store::tx_commit_seq(tx)?;
                tx.advance(b"desync_c", Some(c_seq), s2)?;
                Ok::<_, HardwoodError>(())
            })
            .unwrap();
        let desync_err = raw_hw.read(crate::cursors::list_cursors_for_dump_snap).unwrap_err();
        assert!(matches!(desync_err, HardwoodError::Corrupted(_)), "expected Corrupted, got {desync_err:?}");
        raw_hw.close();
    }

    #[test]
    fn stage2a_drop_subdb_drops_tree_and_unregisters_dynamic_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let store = HardwoodKvStore::open(dir.path(), false).unwrap();

        // 1. Create dynamic index tree via `open_subdb` and populate it.
        {
            let mut u = store.begin_lazy_write().unwrap();
            let h = u.open_subdb("idx/42/0", DbFlags::DEFAULT).unwrap();
            u.put(h, b"k", b"v").unwrap();
            u.commit().unwrap();
        }
        // Verify tree exists and is listed in META_TREE_MANIFEST.
        {
            let ro = store.begin_read().unwrap();
            let h = ro.open_subdb_existing("idx/42/0", DbFlags::DEFAULT).unwrap().expect("tree exists");
            assert_eq!(ro.get(h, b"k").unwrap().as_deref(), Some(b"v".as_slice()));
            let meta = ro.open_subdb_existing("meta", DbFlags::DEFAULT).unwrap().unwrap();
            let manifest = crate::layout::decode_tree_manifest(
                ro.get(meta, crate::layout::META_TREE_MANIFEST).unwrap().unwrap().as_ref(),
            )
            .unwrap();
            assert!(manifest.contains(&b"idx/42/0".to_vec()));
        }

        // 2. Drop the dynamic tree via `begin_lazy_write` (`run_lazy_unit_loop`) AND `begin_write` (`run_write_loop`).
        {
            let mut u = store.begin_lazy_write().unwrap();
            assert!(u.drop_subdb("idx/42/0").unwrap());
            assert!(!u.drop_subdb("idx/42/0").unwrap());
            assert!(!u.drop_subdb("idx/999/0").unwrap());
            u.commit().unwrap();
        }
        // Verify tree is gone AND removed from META_TREE_MANIFEST.
        {
            let ro = store.begin_read().unwrap();
            assert!(ro.open_subdb_existing("idx/42/0", DbFlags::DEFAULT).unwrap().is_none());
            let meta = ro.open_subdb_existing("meta", DbFlags::DEFAULT).unwrap().unwrap();
            assert!(ro.get(meta, crate::layout::META_TREE_MANIFEST).unwrap().is_none());
        }

        {
            let mut w = store.begin_write().unwrap();
            let h = w.open_subdb("idx/55/0", DbFlags::DEFAULT).unwrap();
            w.put(h, b"k55", b"v55").unwrap();
            w.commit().unwrap();
        }
        {
            let mut w = store.begin_write().unwrap();
            assert!(w.drop_subdb("idx/55/0").unwrap());
            assert!(!w.drop_subdb("idx/55/0").unwrap());
            w.commit().unwrap();
        }

        // 3. Dropping a primary tree does not corrupt META_TREE_MANIFEST (covers `!PRIMARY_TREES.contains`).
        {
            let mut u = store.begin_lazy_write().unwrap();
            let h = u.open_subdb("idx/77/0", DbFlags::DEFAULT).unwrap();
            u.put(h, b"a", b"b").unwrap();
            let _ = u.open_subdb("adj", DbFlags::DEFAULT).unwrap();
            assert!(u.drop_subdb("adj").unwrap());
            u.commit().unwrap();
        }
        {
            let ro = store.begin_read().unwrap();
            let meta = ro.open_subdb_existing("meta", DbFlags::DEFAULT).unwrap().unwrap();
            let manifest = crate::layout::decode_tree_manifest(
                ro.get(meta, crate::layout::META_TREE_MANIFEST).unwrap().unwrap().as_ref(),
            )
            .unwrap();
            assert_eq!(manifest, vec![b"idx/77/0".to_vec()]);
        }

        store.close();
    }

    #[test]
    fn stage2b_open_subdb_ro_and_is_foreign_non_empty_regression() {
        use elmdb_storage::{DbFlags, KvMut, KvRead, KvStore, KvWrite};

        // 1. Existing 0-commit directory (simulating crash before first elmdb meta commit) must
        //    NOT be treated as a foreign non-empty DB, and `open_subdb_ro` returns None when `meta`
        //    is absent across both direct (`with_read`) and actor (`begin_read`) transactions.
        let dir = tempfile::tempdir().unwrap();
        HardwoodStore::open(dir.path()).unwrap().close();

        let store = HardwoodKvStore::open(dir.path(), false).unwrap();
        assert!(!store.was_fresh());
        store
            .with_read(|ro| -> Result<(), StorageError> {
                assert!(!store.is_foreign_non_empty(ro), "0-commit existing dir must not brick reopen");
                assert!(ro.open_subdb_ro("meta", DbFlags::DEFAULT)?.is_none());
                assert!(ro.open_subdb_ro("entities", DbFlags::INTEGER_KEY)?.is_none());
                Ok(())
            })
            .unwrap();
        let store_off = store.clone();
        std::thread::spawn(move || {
            store_off
                .with_read(|ro| -> Result<(), StorageError> {
                    assert!(!store_off.is_foreign_non_empty(ro), "off-thread 0-commit dir must return false");
                    Ok(())
                })
                .unwrap();
        })
        .join()
        .unwrap();
        {
            let ro = store.begin_read().unwrap();
            assert!(ro.open_subdb_ro("meta", DbFlags::DEFAULT).unwrap().is_none());
            assert!(ro.open_subdb_ro("entities", DbFlags::INTEGER_KEY).unwrap().is_none());
        }

        // 2. Once `meta` exists (even if empty primary trees like `entities` are absent after `clear`),
        //    `open_subdb_ro` returns `Some` for primary trees and `None` for non-primary trees on
        //    both direct and actor read paths.
        {
            let mut w = store.begin_write().unwrap();
            let meta = w.open_subdb("meta", DbFlags::DEFAULT).unwrap();
            w.put(meta, b"v", b"1").unwrap();
            w.commit().unwrap();
        }
        store
            .with_read(|ro| -> Result<(), StorageError> {
                assert!(ro.open_subdb_ro("meta", DbFlags::DEFAULT)?.is_some());
                assert!(ro.open_subdb_ro("entities", DbFlags::INTEGER_KEY)?.is_some());
                assert!(ro.open_subdb_ro("idx/nonexistent/0", DbFlags::DEFAULT)?.is_none());
                Ok(())
            })
            .unwrap();
        {
            let ro = store.begin_read().unwrap();
            assert!(ro.open_subdb_ro("meta", DbFlags::DEFAULT).unwrap().is_some());
            assert!(ro.open_subdb_ro("entities", DbFlags::INTEGER_KEY).unwrap().is_some());
            assert!(ro.open_subdb_ro("idx/nonexistent/0", DbFlags::DEFAULT).unwrap().is_none());
        }
        store.close();

        // 3. A non-empty foreign hardwood directory (committed non-elmdb tree, no `meta`) MUST
        //    report `is_foreign_non_empty == true`.
        let foreign_dir = tempfile::tempdir().unwrap();
        {
            let raw = HardwoodStore::open(foreign_dir.path()).unwrap();
            let (_, commit) = raw.write(|tx| tx.put(b"foreign_tree", b"k", b"v").map_err(HardwoodError::from)).unwrap();
            raw.wait_durable(commit.seq).unwrap();
            raw.close();
        }
        let foreign_kv = HardwoodKvStore::open(foreign_dir.path(), false).unwrap();
        foreign_kv
            .with_read(|ro| -> Result<(), StorageError> {
                assert!(ro.open_subdb_ro("meta", DbFlags::DEFAULT)?.is_none());
                assert!(foreign_kv.is_foreign_non_empty(ro));
                Ok(())
            })
            .unwrap();
        // Exercise the off-thread `Actor` branch of `HardwoodDirectReadTxn::has_catalog` as well.
        let foreign_off = foreign_kv.clone();
        std::thread::spawn(move || {
            foreign_off
                .with_read(|ro| -> Result<(), StorageError> {
                    assert!(foreign_off.is_foreign_non_empty(ro));
                    Ok(())
                })
                .unwrap();
        })
        .join()
        .unwrap();
        foreign_kv.close();
    }

    #[test]
    fn stage2d_read_tracked_ranges_changed_since_and_journal_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(HardwoodKvStore::open(dir.path(), false).unwrap());
        let (h_meta, h_ent, h_adj, h_emb) = {
            let mut w = store.begin_write().unwrap();
            let h_meta = w.open_subdb("meta", DbFlags::DEFAULT).unwrap();
            let h_ent = w.open_subdb("entities", DbFlags::INTEGER_KEY).unwrap();
            let h_adj = w.open_subdb("adj", DbFlags::DEFAULT).unwrap();
            let h_emb = w.open_subdb("embeddings", DbFlags::DEFAULT).unwrap();
            w.put(h_ent, &1u64.to_ne_bytes(), b"e1").unwrap();
            w.put(h_ent, &2u64.to_ne_bytes(), b"e2").unwrap();
            w.put(h_adj, b"\x05\x00\x01", b"").unwrap();
            w.put(h_meta, b"commit_seq", &1u64.to_be_bytes()).unwrap();
            w.commit().unwrap();
            (h_meta, h_ent, h_adj, h_emb)
        };

        // 1. Owner-thread `with_read_tracked` captures exact ranges; unrelated write leaves them clean!
        let (v1, seq1, ranges_opt) = store
            .with_read_tracked(|ro| -> Result<Option<Vec<u8>>, StorageError> {
                Ok(ro.get(h_ent, &1u64.to_ne_bytes())?.map(|b| b.into_owned()))
            })
            .unwrap();
        assert_eq!(v1.as_deref(), Some(b"e1".as_slice()));
        let ranges = ranges_opt.expect("owner thread RW handle returns Some(Ranges)");
        assert_eq!(store.ranges_changed_since(&ranges, seq1).unwrap(), (false, seq1));

        // Write to an unrelated tree (`adj`): journal fast-path AND both `Snap`/`Actor` fallbacks return false!
        let seq_u64_1 = crate::layout::seq_to_u64(seq1);
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_adj, b"\x05\x00\x09", b"").unwrap();
            w.commit().unwrap();
        }
        let (changed_adj, through_adj) = store.ranges_changed_since(&ranges, seq1).unwrap();
        assert!(!changed_adj);
        assert!(through_adj > seq1, "unchanged check must advance checked_through past seq1");
        // Exercise direct `Snap` fallback AND off-thread `Actor` fallback (`RoCmd::RangesChangedSince`)!
        assert!(!store.with_read(|ro| ro.ranges_changed_since(&ranges, seq1)).unwrap());
        let store_bg = std::sync::Arc::clone(&store);
        let ranges_bg = ranges.clone();
        assert!(
            !std::thread::spawn(move || store_bg.with_read(|ro| ro.ranges_changed_since(&ranges_bg, seq1)).unwrap())
                .join()
                .unwrap()
        );

        // Write to entity 2 on the same leaf page in `entities`: journal fast-path is exact key-level (`false`),
        // while `journal_changes_since` decodes entity 2's point key in BE without broad flag!
        let before_e2 = store.last_txnid().unwrap();
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_ent, &2u64.to_ne_bytes(), b"e2-updated").unwrap();
            w.commit().unwrap();
        }
        assert!(!store.ranges_changed_since(&ranges, seq1).unwrap().0);
        let jc = store.journal_changes_since(before_e2).unwrap().expect("journal available");
        assert_eq!(jc.len(), 1);
        assert!(!jc[0].has_broad_change);
        assert!(jc[0].point_keys.iter().any(|(t, k)| t == "entities" && k.as_slice() == 2u64.to_be_bytes()));
        let jc_all = store.journal_changes_since(seq_u64_1).unwrap().expect("journal available");
        assert_eq!(jc_all.len(), 2);

        // Write to entity 1 (tracked): both journal fast path AND direct snap fallback report true!
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_ent, &1u64.to_ne_bytes(), b"e1-updated").unwrap();
            w.commit().unwrap();
        }
        assert!(store.ranges_changed_since(&ranges, seq1).unwrap().0);
        assert!(store.with_read(|ro| ro.ranges_changed_since(&ranges, seq1)).unwrap());

        // Absent-key read tracked -> inserting that key triggers true!
        let (absent, seq_abs, abs_ranges_opt) = store
            .with_read_tracked(|ro| -> Result<Option<Vec<u8>>, StorageError> {
                Ok(ro.get(h_ent, &99u64.to_ne_bytes())?.map(|b| b.into_owned()))
            })
            .unwrap();
        assert!(absent.is_none());
        let abs_ranges = abs_ranges_opt.unwrap();
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_ent, &99u64.to_ne_bytes(), b"created").unwrap();
            w.commit().unwrap();
        }
        assert!(store.ranges_changed_since(&abs_ranges, seq_abs).unwrap().0);

        // Embeddings write sets `has_broad_change = true` AND clears buffered point keys in `journal_changes_since`.
        let before_emb = store.last_txnid().unwrap();
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_adj, b"\x05\x00\x02", b"").unwrap();
            w.put(h_meta, b"commit_seq", &5u64.to_be_bytes()).unwrap();
            w.put(h_emb, b"vec1", b"bytes").unwrap();
            w.commit().unwrap();
        }
        let jc_emb = store.journal_changes_since(before_emb).unwrap().unwrap();
        assert_eq!(jc_emb.len(), 1);
        assert!(jc_emb[0].has_broad_change);
        assert!(jc_emb[0].point_keys.is_empty());

        // `meta` point key is recorded; pure `"blobs"` write without `maintains` is skipped;
        // pure `"blobs"` write WITH `maintains` is NOT skipped; `drop_subdb` on an index tree
        // (non-point range outside `meta|entities|adj`) sets `has_broad_change = true`!
        let before_meta = store.last_txnid().unwrap();
        let h_blobs = {
            let mut w = store.begin_write().unwrap();
            let hb = w.open_subdb("blobs", DbFlags::DEFAULT).unwrap();
            w.put(h_meta, b"commit_seq", &6u64.to_be_bytes()).unwrap();
            w.commit().unwrap();
            hb
        };
        let jc_meta = store.journal_changes_since(before_meta).unwrap().unwrap();
        assert_eq!(jc_meta.len(), 1);
        assert!(!jc_meta[0].has_broad_change);
        assert!(jc_meta[0].point_keys.iter().any(|(t, k)| t == "meta" && k.as_slice() == b"commit_seq"));

        let before_blob = store.last_txnid().unwrap();
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_blobs, b"b1", b"v1").unwrap();
            w.commit().unwrap();
        }
        assert!(store.journal_changes_since(before_blob).unwrap().unwrap().is_empty());

        let before_maint = store.last_txnid().unwrap();
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_blobs, b"b2", b"v2").unwrap();
            w.mark_maintains().unwrap();
            w.commit().unwrap();
        }
        let jc_maint = store.journal_changes_since(before_maint).unwrap().unwrap();
        assert_eq!(jc_maint.len(), 1);
        assert!(jc_maint[0].maintains);
        assert!(!jc_maint[0].has_broad_change);

        {
            let mut w = store.begin_write().unwrap();
            let h_idx = w.open_subdb("idx/9/0", DbFlags::DEFAULT).unwrap();
            w.put(h_idx, b"k", b"v").unwrap();
            w.commit().unwrap();
        }
        let before_drop = store.last_txnid().unwrap();
        {
            let mut w = store.begin_write().unwrap();
            w.put(h_meta, b"commit_seq", &9u64.to_be_bytes()).unwrap();
            assert!(w.drop_subdb("idx/9/0").unwrap());
            w.commit().unwrap();
        }
        let jc_drop = store.journal_changes_since(before_drop).unwrap().unwrap();
        assert_eq!(jc_drop.len(), 1);
        assert!(jc_drop[0].has_broad_change);
        assert!(jc_drop[0].point_keys.is_empty());

        // Exact `POINT_KEY_CAP = 256` boundary in `journal_changes_since`: 256 stays non-broad, 257 trips broad.
        let before_256 = store.last_txnid().unwrap();
        {
            let mut w = store.begin_write().unwrap();
            for i in 0..256u32 {
                w.put(h_adj, &i.to_be_bytes(), b"").unwrap();
            }
            w.commit().unwrap();
        }
        let jc_256 = store.journal_changes_since(before_256).unwrap().unwrap();
        assert_eq!(jc_256.len(), 1);
        assert!(!jc_256[0].has_broad_change);
        assert_eq!(jc_256[0].point_keys.len(), 256);

        let before_257 = store.last_txnid().unwrap();
        {
            let mut w = store.begin_write().unwrap();
            for i in 0..257u32 {
                w.put(h_adj, &i.to_be_bytes(), b"").unwrap();
            }
            w.commit().unwrap();
        }
        let jc_257 = store.journal_changes_since(before_257).unwrap().unwrap();
        assert_eq!(jc_257.len(), 1);
        assert!(jc_257[0].has_broad_change);
        assert!(jc_257[0].point_keys.is_empty());

        // Absent-tree catalog check (`of_catalog()` without `of_trees()`): probing non-existent `"idx/future/0"`
        // via `open_subdb_ro` tracks its catalog entry; creating it flips `ro.ranges_changed_since` to `true`!
        let (absent_tree, seq_absent_tree, absent_tree_ranges) =
            store.with_read_tracked(|ro| ro.open_subdb_ro("idx/future/0", DbFlags::DEFAULT)).unwrap();
        assert!(absent_tree.is_none());
        let absent_tree_ranges = absent_tree_ranges.unwrap();
        // Before creating `"idx/future/0"`, `!checked_trees.contains` is true while `changed_since_range`
        // is false -> kills `&& -> ||` in `HardwoodSnapTxn::ranges_changed_since`!
        assert!(!store.with_read(|ro| ro.ranges_changed_since(&absent_tree_ranges, seq_absent_tree)).unwrap());
        {
            let mut w = store.begin_write().unwrap();
            let hf = w.open_subdb("idx/future/0", DbFlags::DEFAULT).unwrap();
            w.put(hf, b"k", b"v").unwrap();
            w.commit().unwrap();
        }
        assert!(store.with_read(|ro| ro.ranges_changed_since(&absent_tree_ranges, seq_absent_tree)).unwrap());

        // Active-write re-entrancy guards (Critical #1): `committed()`, `changes()`, and `with_read_tracked`
        // must fail immediately with `InvalidArgument` (zero self-deadlock) while holding a write txn!
        {
            let w = store.begin_write().unwrap();
            assert!(matches!(store.committed(), Err(HardwoodError::InvalidArgument(_))));
            assert!(matches!(store.changes(seq1), Err(HardwoodError::InvalidArgument(_))));
            assert!(matches!(
                store.with_read_tracked(|_| Ok::<_, StorageError>(())),
                Err(StorageError::InvalidArgument(_))
            ));
            w.abort();
        }

        // Off-thread `with_read_tracked` degrades gracefully to `None`.
        let store_bg2 = std::sync::Arc::clone(&store);
        let (_, _, bg_ranges) = std::thread::spawn(move || {
            store_bg2
                .with_read_tracked(|ro| -> Result<Option<Vec<u8>>, StorageError> {
                    Ok(ro.get(h_ent, &1u64.to_ne_bytes())?.map(|b| b.into_owned()))
                })
                .unwrap()
        })
        .join()
        .unwrap();
        assert!(bg_ranges.is_none());

        // ReadOnly handle: `with_read_tracked` -> None, `journal_changes_since` -> None,
        // `ranges_changed_since` ALWAYS fails safe (`true`) because `ReadOnly::seq()` stays pinned!
        store.sync().unwrap();
        let ro_store = HardwoodKvStore::open(dir.path(), true).unwrap();
        let (_, ro_seq, ro_ranges) = ro_store
            .with_read_tracked(|ro| -> Result<Option<Vec<u8>>, StorageError> {
                let ro_ent = ro.open_subdb_ro("entities", DbFlags::INTEGER_KEY)?.unwrap();
                Ok(ro.get(ro_ent, &1u64.to_ne_bytes())?.map(|b| b.into_owned()))
            })
            .unwrap();
        assert!(ro_ranges.is_none());
        assert!(ro_store.journal_changes_since(0).unwrap().is_none());
        assert!(ro_store.ranges_changed_since(&ranges, ro_seq).unwrap().0);
        assert!(ro_store.ranges_changed_since(&ranges, seq1).unwrap().0);
        ro_store.close();
        store.close();
        // Closed store refuses `with_read_tracked` with `StorageError::Closed`.
        assert!(matches!(store.with_read_tracked(|_| Ok::<_, StorageError>(())), Err(StorageError::Closed)));
    }

    #[test]
    fn test_no_sync_open_reopen_mismatch_and_not_in_history_error() {
        // 1. read_only + test_no_sync is rejected immediately with InvalidArgument.
        let dir_ro = tempfile::tempdir().unwrap();
        let err = HardwoodKvStore::open_with_options(dir_ro.path(), true, None, true, None).unwrap_err();
        assert!(matches!(err, StorageError::InvalidArgument(_)), "expected InvalidArgument, got {err:?}");

        // 2. test_no_sync DB opens, persists across reopen with test_no_sync=true, and rejects normal open!
        let dir_nosync = tempfile::tempdir().unwrap();
        {
            let store = HardwoodKvStore::open_with_options(dir_nosync.path(), false, None, true, None).unwrap();
            let mut w = store.begin_write().unwrap();
            let h = w.open_subdb("meta", DbFlags::DEFAULT).unwrap();
            w.put(h, b"k", b"v").unwrap();
            w.commit().unwrap();
            store.close();
        }
        // Data header must have the `hardtest` magic (refused by normal `test_no_sync = false`).
        let header = std::fs::read(dir_nosync.path().join("data")).unwrap();
        assert!(header.starts_with(crate::layout::HARDWOOD_TEST_NO_SYNC_MAGIC));
        let mismatch = HardwoodKvStore::open_with_options(dir_nosync.path(), false, None, false, None).unwrap_err();
        assert!(matches!(mismatch, StorageError::WrongFormat(_)), "expected WrongFormat, got {mismatch:?}");
        // Read-only open on a `hardtest` DB MUST ALSO fail with WrongFormat (C2).
        let ro_mismatch = HardwoodKvStore::open_with_options(dir_nosync.path(), true, None, false, None).unwrap_err();
        assert!(matches!(ro_mismatch, StorageError::WrongFormat(_)), "expected WrongFormat on RO, got {ro_mismatch:?}");
        {
            let store = HardwoodKvStore::open_with_options(dir_nosync.path(), false, None, true, None).unwrap();
            let val = store
                .with_read(|ro| -> Result<Option<Vec<u8>>, StorageError> {
                    let h = ro.open_subdb_ro("meta", DbFlags::DEFAULT)?.unwrap();
                    Ok(ro.get(h, b"k")?.map(|b| b.into_owned()))
                })
                .unwrap();
            assert_eq!(val.as_deref(), Some(b"v".as_slice()));
            // Secondary opens (`wait_durable_async`, `on_found_elsewhere`, `sync_at_exit`) MUST work on test_no_sync (C1)!
            let mut w = store.begin_write().unwrap();
            let h = w.open_subdb("meta", DbFlags::DEFAULT).unwrap();
            w.put(h, b"k2", b"v2").unwrap();
            let receipt = w.commit().unwrap();
            let (tx, rx) = oneshot();
            store
                .wait_durable_async(Seq::from_be_bytes(receipt.txnid.to_be_bytes()), Box::new(move |res| tx.send(res)));
            let outcome = rx.recv().unwrap();
            assert!(
                matches!(outcome, Ok(crate::WaitDurableOutcome::Durable { .. })),
                "wait_durable_async failed: {outcome:?}"
            );
            let wake_id = store.on_found_elsewhere(Arc::new(|_| {})).unwrap();
            assert!(store.off_found_elsewhere(wake_id));
            // Exercise BOTH actor fast path AND `open_existing_with_test_no_sync` fallback (under active read) in `sync_at_exit`.
            store.sync_at_exit(Duration::from_secs(2)).unwrap();
            let active_ro = store.begin_read().unwrap();
            store.sync_at_exit(Duration::from_secs(2)).unwrap();
            drop(active_ro);
            store.close();
        }

        // 3. Normal DB refuses test_no_sync=true reopen with WrongFormat.
        let dir_normal = tempfile::tempdir().unwrap();
        {
            let store = HardwoodKvStore::open_with_options(dir_normal.path(), false, None, false, None).unwrap();
            let mut w = store.begin_write().unwrap();
            let h = w.open_subdb("meta", DbFlags::DEFAULT).unwrap();
            w.put(h, b"k", b"v").unwrap();
            w.commit().unwrap();
            store.close();
        }
        let mismatch2 = HardwoodKvStore::open_with_options(dir_normal.path(), false, None, true, None).unwrap_err();
        assert!(matches!(mismatch2, StorageError::WrongFormat(_)), "expected WrongFormat, got {mismatch2:?}");

        // 4. HardwoodError::NotInHistory maps cleanly to StorageError::NotInHistory.
        let mapped = StorageError::from(HardwoodError::NotInHistory { seq: Seq::from_be_bytes(1u64.to_be_bytes()) });
        assert!(matches!(mapped, StorageError::NotInHistory(_)), "expected NotInHistory, got {mapped:?}");
    }
}
