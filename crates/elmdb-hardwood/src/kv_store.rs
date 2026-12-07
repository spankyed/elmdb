//! `elmdb_storage::KvStore` (`Send + Sync`) adapter over [`HardwoodStore`].
//!
//! Bridges `hardwood` `82f2845`'s single-threaded closure door (`!Send` `Db`, `Db::read`, `Db::write`,
//! `Tx::unit`) into `elmdb`'s `Engine<S, OsVfs, SystemClock>` with `#![forbid(unsafe_code)]`, real
//! native `hardwood::Tx::unit` nested savepoints, real `hardwood::Seq` (`reads_from_seq` and
//! `commit_seq_override`), zero `synced.v2` sidecars (`has_native_durability() == true`), and direct
//! access to all v3 hardwood capabilities (durability worker, replacement/clear/reset/backup,
//! `TREE_FEED` + `changedSince`, native projection cursors, and cross-process wake).
//!
//! TODO(hardwood-stage-5): replace the dedicated single-owner actor thread with direct `Send + Sync`
//! `hardwood::Db` and owned `Db::begin` read-to-write upgrading units once `spankyed/hardwood#202`
//! lands.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elmdb_storage::locks::sync::{Arc, Condvar, Mutex};
use elmdb_storage::{
    CommitReceipt, DbFlags, KvBytes, KvMut, KvRead, KvStore, KvWrite, LockScopeId, StorageError, SubDbHandle,
};
use hardwood::{Durability, Ranges, Row, Seq, Snap, Tx};

use crate::cursors::{
    CursorAdvanceSpec, StoredCursorValue, advance_cursor_tx, prune_feed_to_active_cursors_tx, read_cursor_snap,
    read_cursor_tx, reset_cursor_tx,
};
use crate::durability::DurabilityCallback;
use crate::error::HardwoodError;
use crate::feed::{
    ChangedEntities, ChangedPosition, FeedDeltaEntry, changed_since_snap, changed_since_tx, write_feed_entries_tx,
};
use crate::kv::{HardwoodAccess, HardwoodCursor, HardwoodSnapTxn, HardwoodWriteTxn, SubDbRegistry};
use crate::layout::{PRIMARY_TREES, TREE_META, seq_to_js_safe, seq_to_u64};
use crate::replace::{BackupReceipt, ReplaceReceipt};
use crate::store::{HardwoodOpenReport, HardwoodStore, OpenMode, tx_commit_seq};
use crate::wake::{ExternalChangeListener, ExternalPollOutcome, WakeShared};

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

    fn send(&self, item: T) -> Result<(), StorageError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err(StorageError::Closed);
        }
        guard.items.push_back(item);
        self.cv.notify_one();
        Ok(())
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
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return false;
        }
        guard.items.push_back(item);
        guard.closed = true;
        self.cv.notify_all();
        true
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        self.cv.notify_all();
    }

    fn close_and_drain(&self) -> Vec<T> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        let drained: Vec<T> = guard.items.drain(..).collect();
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
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.value = Some(val);
        guard.closed = true;
        self.inner.cv.notify_one();
        self.sent = true;
    }
}

impl<T> Drop for ReplyTx<T> {
    fn drop(&mut self) {
        if !self.sent {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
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
    EndRead,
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
}

struct WriteStartInfo {
    reads_from: u64,
    commit_seq: u64,
}

enum ActorCmd {
    BeginRead {
        ro_queue: Arc<Queue<RoCmd>>,
        reply: ReplyTx<Result<u64, StorageError>>,
    },
    BeginWrite {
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
    HasUnsynced {
        reply: ReplyTx<Result<bool, StorageError>>,
    },
    ReplaceWithDir {
        source_dir: PathBuf,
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
    registry: &RefCell<SubDbRegistry>,
    snap_seq: Seq,
    trimmed_through: Option<Seq>,
    queue: &Queue<RoCmd>,
) {
    while let Some(cmd) = queue.recv() {
        match cmd {
            RoCmd::Get { db, key, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                let res = txn.get(db, &key).map(|opt| opt.map(|v| v.into_owned()));
                reply.send(res);
            }
            RoCmd::HwGet { tree, key, reply } => {
                let res = snap.get(&tree, &key).map_err(|e| StorageError::from(HardwoodError::from(e)));
                reply.send(res);
            }
            RoCmd::HwScan { tree, range, reverse, limit, reply } => {
                let res =
                    snap.scan(&tree, &range, reverse, limit).map_err(|e| StorageError::from(HardwoodError::from(e)));
                reply.send(res);
            }
            RoCmd::ResolveSubDb { db, reply } => {
                reply.send(registry.borrow().resolve(db));
            }
            RoCmd::Entries { db, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.entries(db));
            }
            RoCmd::CountIn { db, start, end, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.count_in(db, ref_bound(&start), ref_bound(&end)));
            }
            RoCmd::OpenSubDbExisting { name, flags, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                reply.send(txn.open_subdb_existing(&name, flags));
            }
            RoCmd::OpenSubDbRo { name, flags, reply } => {
                let txn = HardwoodSnapTxn::new(snap, registry, snap_seq);
                let res = match txn.open_subdb_existing(&name, flags) {
                    Ok(Some(h)) => Ok(Some(h)),
                    Ok(None) if name.as_bytes() != TREE_META && PRIMARY_TREES.contains(&name.as_bytes()) => {
                        match snap.made(TREE_META) {
                            Ok(Some(_)) => registry.borrow_mut().register(&name, flags).map(Some),
                            Ok(None) => Ok(None),
                            Err(e) => Err(StorageError::from(HardwoodError::from(e))),
                        }
                    }
                    other => other,
                };
                reply.send(res);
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
            RoCmd::EndRead => break,
        }
    }
}

fn run_write_loop(
    tx: &mut Tx<'_>,
    registry: &RefCell<SubDbRegistry>,
    commit_seq: u64,
    trimmed_through: Option<Seq>,
    depth: u32,
    queue: &Queue<WriteCmd>,
) -> Result<WriteLoopExit, WriteLoopErr> {
    while let Some(cmd) = queue.recv() {
        match cmd {
            WriteCmd::Get { db, key, reply } => {
                let txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.get(db, &key).map(|opt| opt.map(|v| v.into_owned())));
            }
            WriteCmd::HwGet { tree, key, reply } => {
                let res = tx.get(&tree, &key).map_err(|e| StorageError::from(HardwoodError::from(e)));
                reply.send(res);
            }
            WriteCmd::HwScan { tree, range, reverse, limit, reply } => {
                let res =
                    tx.scan(&tree, &range, reverse, limit).map_err(|e| StorageError::from(HardwoodError::from(e)));
                reply.send(res);
            }
            WriteCmd::ResolveSubDb { db, reply } => {
                reply.send(registry.borrow().resolve(db));
            }
            WriteCmd::Entries { db, reply } => {
                let txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.entries(db));
            }
            WriteCmd::CountIn { db, start, end, reply } => {
                let txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.count_in(db, ref_bound(&start), ref_bound(&end)));
            }
            WriteCmd::OpenSubDbExisting { name, flags, reply } => {
                let txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.open_subdb_existing(&name, flags));
            }
            WriteCmd::OpenSubDb { name, flags, reply } => {
                let mut txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.open_subdb(&name, flags));
            }
            WriteCmd::IsIntegerKey { db, reply } => {
                let txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.is_integer_key(db));
            }
            WriteCmd::Put { db, key, val, reply } => {
                let mut txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.put(db, &key, &val));
            }
            WriteCmd::PutNoOverwrite { db, key, val, reply } => {
                let mut txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.put_no_overwrite(db, &key, &val));
            }
            WriteCmd::Del { db, key, reply } => {
                let mut txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.del(db, &key));
            }
            WriteCmd::Truncate { db, reply } => {
                let mut txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.truncate(db));
            }
            WriteCmd::DeleteRange { db, start, end, reply } => {
                let mut txn = HardwoodWriteTxn::with_txnid(tx, registry, commit_seq);
                reply.send(txn.delete_range(db, ref_bound(&start), ref_bound(&end)));
            }
            WriteCmd::BeginSavepoint { reply } => {
                let reg_mark = registry.borrow().checkpoint();
                let next_depth = depth + 1;
                match tx.unit(|inner_tx| {
                    reply.send(Ok(next_depth));
                    run_write_loop(inner_tx, registry, commit_seq, trimmed_through, next_depth, queue)
                }) {
                    Ok(WriteLoopExit::CommitSavepoint(sp_reply)) => {
                        sp_reply.send(Ok(()));
                    }
                    Ok(WriteLoopExit::CommitRoot(root_reply)) => {
                        root_reply.send(Err(StorageError::SavepointMismatch { expected: 0, actual: next_depth }));
                        return Err(WriteLoopErr::AbortRoot);
                    }
                    Err(WriteLoopErr::AbortSavepoint(sp_reply)) => {
                        registry.borrow_mut().rollback_to(reg_mark);
                        sp_reply.send(Ok(()));
                    }
                    Err(WriteLoopErr::AbortRoot) => {
                        registry.borrow_mut().rollback_to(reg_mark);
                        return Err(WriteLoopErr::AbortRoot);
                    }
                    Err(WriteLoopErr::Hardwood(err)) => {
                        registry.borrow_mut().rollback_to(reg_mark);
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
        }
    }
    Err(WriteLoopErr::AbortRoot)
}

struct ActorStartupInfo {
    canonical_dir: PathBuf,
    open_report: HardwoodOpenReport,
    was_fresh: bool,
    wake_shared: Arc<WakeShared>,
}

/// Ensures that any exit from `run_actor_thread` (normal shutdown OR panic unwind) marks
/// `cmd_queue` closed and explicitly settles every queued `WaitDurableAsync` callback with
/// `HardwoodError::Closed` so N-API `JsDeferred` promises never leak or hang forever.
struct ActorExitGuard {
    cmd_queue: Arc<Queue<ActorCmd>>,
}

impl Drop for ActorExitGuard {
    fn drop(&mut self) {
        let drained = self.cmd_queue.close_and_drain();
        for cmd in drained {
            if let ActorCmd::WaitDurableAsync { cb, .. } = cmd {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    cb(Err(HardwoodError::Closed));
                }));
            }
        }
    }
}

fn run_actor_thread(
    dir: PathBuf,
    read_only: bool,
    cmd_queue: Arc<Queue<ActorCmd>>,
    startup_reply: ReplyTx<Result<ActorStartupInfo, StorageError>>,
) {
    let _exit_guard = ActorExitGuard { cmd_queue: Arc::clone(&cmd_queue) };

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

    let mode = if read_only { OpenMode::OpenExisting } else { OpenMode::OpenOrCreate };
    let store = match HardwoodStore::open_with_mode(&dir, mode) {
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
    };
    startup_reply.send(Ok(info));

    while let Some(cmd) = cmd_queue.recv() {
        match cmd {
            ActorCmd::BeginRead { ro_queue, reply } => {
                let trimmed = store.known_trimmed_through();
                let registry = store.registry();
                // Read committed `Seq` BEFORE entering `store.read_kept` so we never borrow `Db`'s
                // `RefCell` hold recursively inside the closure (`hardwood#204` item 2).
                // Use `read_kept` so writers/checkpoints never reuse pages underneath an active
                // `RoTxn` (preventing silent `SnapshotExpired` torn reads).
                let snap_seq = store.committed().unwrap_or(Seq::NONE);
                let mut reply_slot = Some(reply);
                let res = store.read_kept(|snap| {
                    let txnid = seq_to_js_safe(snap_seq)?;
                    if let Some(r) = reply_slot.take() {
                        r.send(Ok(txnid));
                    }
                    run_ro_loop(snap, registry, snap_seq, trimmed, &ro_queue);
                    Ok::<(), HardwoodError>(())
                });
                if let Err(err) = res
                    && let Some(r) = reply_slot.take()
                {
                    r.send(Err(StorageError::from(err)));
                }
            }
            ActorCmd::BeginWrite { unit_queue, reply } => {
                if read_only {
                    reply.send(Err(StorageError::ReadOnly));
                    continue;
                }
                let trimmed = store.known_trimmed_through();
                let registry = store.registry();
                let reg_mark = registry.borrow().checkpoint();
                let mut start_reply = Some(reply);
                let mut commit_reply_slot: Option<ReplyTx<Result<CommitReceipt, StorageError>>> = None;

                let write_res = store.write(|tx| {
                    let base = tx.reads_from()?;
                    let reads_from = seq_to_js_safe(base)?;
                    let next = tx_commit_seq(tx)?;
                    let commit_seq = seq_to_js_safe(next)?;
                    if let Some(r) = start_reply.take() {
                        r.send(Ok(WriteStartInfo { reads_from, commit_seq }));
                    }
                    match run_write_loop(tx, registry, commit_seq, trimmed, 0, &unit_queue)? {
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
                        if let Some(cr) = commit_reply_slot.take() {
                            match seq_to_js_safe(commit.seq) {
                                Ok(txnid) => cr.send(Ok(CommitReceipt { txnid, roots_sha256: [0u8; 32] })),
                                Err(err) => cr.send(Err(StorageError::from(err))),
                            }
                        }
                    }
                    Err(WriteLoopErr::AbortRoot) => {
                        registry.borrow_mut().rollback_to(reg_mark);
                        if let Some(cr) = commit_reply_slot.take() {
                            cr.send(Err(StorageError::Closed));
                        }
                    }
                    Err(WriteLoopErr::AbortSavepoint(sp)) => {
                        registry.borrow_mut().rollback_to(reg_mark);
                        sp.send(Err(StorageError::SavepointMismatch { expected: 1, actual: 0 }));
                    }
                    Err(WriteLoopErr::Hardwood(err)) => {
                        registry.borrow_mut().rollback_to(reg_mark);
                        let se = StorageError::from(err);
                        if let Some(sr) = start_reply.take() {
                            sr.send(Err(se));
                        } else if let Some(cr) = commit_reply_slot.take() {
                            cr.send(Err(se));
                        }
                    }
                }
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
                let res = store.committed().and_then(|seq| store.wait_durable_strict(seq)).map_err(StorageError::from);
                reply.send(res);
            }
            ActorCmd::HasUnsynced { reply } => {
                let res = store
                    .committed()
                    .and_then(|seq| store.durable(seq))
                    .map(|d| d == Durability::NotYet)
                    .map_err(StorageError::from);
                reply.send(res);
            }
            ActorCmd::ReplaceWithDir { source_dir, reply } => {
                if read_only {
                    reply.send(Err(HardwoodError::InvalidArgument("database is opened read-only".to_owned())));
                    continue;
                }
                reply.send(store.replace_with_dir(&source_dir, &[]));
            }
            ActorCmd::ClearWithMeta { preserve_trees, preserve_meta_keys, reply } => {
                if read_only {
                    reply.send(Err(HardwoodError::InvalidArgument("database is opened read-only".to_owned())));
                    continue;
                }
                let pt_refs: Vec<&[u8]> = preserve_trees.iter().map(Vec::as_slice).collect();
                let pm_refs: Vec<&[u8]> = preserve_meta_keys.iter().map(Vec::as_slice).collect();
                reply.send(store.clear_with_meta(&pt_refs, &pm_refs, &[]));
            }
            ActorCmd::ResetAll { reply } => {
                if read_only {
                    reply.send(Err(HardwoodError::InvalidArgument("database is opened read-only".to_owned())));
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
                    reply.send(Err(HardwoodError::InvalidArgument("database is opened read-only".to_owned())));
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

struct HardwoodActorHandle {
    cmd_queue: Arc<Queue<ActorCmd>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    wake_shared: Arc<WakeShared>,
    canonical_dir: PathBuf,
    open_report: HardwoodOpenReport,
    was_fresh: bool,
    read_only: bool,
    lock_scope: LockScopeId,
}

impl HardwoodActorHandle {
    fn shutdown(&self, timeout: Option<Duration>) {
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(join) = handle {
            let (tx, rx) = oneshot();
            // Atomically enqueue `Shutdown` AND close `cmd_queue` under the same mutex so no
            // `WaitDurableAsync` can ever be queued behind `Shutdown`.
            if self.cmd_queue.send_and_close(ActorCmd::Shutdown { reply: tx }) {
                let completed = match timeout {
                    Some(budget) => rx.recv_timeout(budget).is_ok(),
                    None => {
                        let _ = rx.recv();
                        true
                    }
                };
                if completed {
                    let _ = join.join();
                }
            } else if timeout.is_none() {
                let _ = join.join();
            }
        } else {
            self.cmd_queue.close();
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
        let dir_path = dir.as_ref().to_path_buf();
        let cmd_queue = Queue::new();
        let worker_queue = Arc::clone(&cmd_queue);
        let (startup_tx, startup_rx) = oneshot();

        let join = std::thread::Builder::new()
            .name("elmdb-hw-owner".to_owned())
            .spawn(move || run_actor_thread(dir_path, read_only, worker_queue, startup_tx))
            .map_err(StorageError::Io)?;

        match startup_rx.recv()? {
            Ok(info) => Ok(Self {
                actor: Arc::new(HardwoodActorHandle {
                    cmd_queue,
                    thread: Mutex::new(Some(join)),
                    wake_shared: info.wake_shared,
                    canonical_dir: info.canonical_dir,
                    open_report: info.open_report,
                    was_fresh: info.was_fresh,
                    read_only,
                    lock_scope: LockScopeId::fresh(),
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

    /// Gracefully stops the owner thread (running the durability worker's final sync pass and
    /// closing `hardwood::Db` cleanly). Idempotent.
    pub fn close(&self) {
        self.actor.shutdown(None);
    }

    /// Bounded shutdown used by `close_at_exit` so process exit hooks never block past `budget`.
    pub fn close_with_timeout(&self, budget: Option<Duration>) {
        self.actor.shutdown(budget);
    }

    pub fn committed(&self) -> Result<Seq, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::Committed { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn durable(&self, seq: Seq) -> Result<Durability, HardwoodError> {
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
                self.actor.cmd_queue.cv.notify_one();
                return;
            }
        };
        if closed {
            cb(Err(HardwoodError::Closed));
        }
    }

    pub fn replace_with_dir(&self, source_dir: impl AsRef<Path>) -> Result<ReplaceReceipt, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ReplaceWithDir { source_dir: source_dir.as_ref().to_path_buf(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn clear_with_meta(
        &self,
        preserve_trees: &[&[u8]],
        preserve_meta_keys: &[&[u8]],
    ) -> Result<ReplaceReceipt, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ClearWithMeta {
                preserve_trees: preserve_trees.iter().map(|t| t.to_vec()).collect(),
                preserve_meta_keys: preserve_meta_keys.iter().map(|k| k.to_vec()).collect(),
                reply: tx,
            })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn reset(&self) -> Result<ReplaceReceipt, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::ResetAll { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn backup_to(&self, target_dir: impl AsRef<Path>) -> Result<BackupReceipt, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::BackupTo { target_dir: target_dir.as_ref().to_path_buf(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn replaced_elsewhere(&self) -> Result<Option<u64>, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::ReplacedElsewhere { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn adopt_replacement(&self, epoch: u64) -> Result<bool, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::AdoptReplacement { epoch, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn changed_since(
        &self,
        types: &[&str],
        position: &ChangedPosition,
        limit: usize,
    ) -> Result<ChangedEntities, HardwoodError> {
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
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ReadCursor { name: name.to_owned(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn reset_cursor_standalone(&self, name: &str) -> Result<bool, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::ResetCursorStandalone { name: name.to_owned(), reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn prune_unretained_feed_maint(&self, unpinned_max_rows: Option<u64>) -> Result<Option<Seq>, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor
            .cmd_queue
            .send(ActorCmd::PruneUnretainedFeedMaint { unpinned_max_rows, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn on_found_elsewhere(&self, listener: ExternalChangeListener) -> Result<u64, HardwoodError> {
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
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::ChangedElsewhere { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn poll_external_changes(&self) -> Result<ExternalPollOutcome, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::PollExternalChanges { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn changes(&self, after: Seq) -> Result<Option<Vec<(Seq, Ranges)>>, HardwoodError> {
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::Changes { after, reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }
}

/// Read-only transaction backed by an active `hardwood::Snap` on the owner thread.
pub struct HardwoodActorReadTxn {
    ro_queue: Arc<Queue<RoCmd>>,
    txnid: u64,
}

impl HardwoodActorReadTxn {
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
}

impl Drop for HardwoodActorReadTxn {
    fn drop(&mut self) {
        let _ = self.ro_queue.send(RoCmd::EndRead);
        self.ro_queue.close();
    }
}

impl HardwoodAccess for HardwoodActorReadTxn {
    fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::HwGet { tree: tree.to_vec(), key: key.to_vec(), reply: tx })?;
        rx.recv()?
    }

    fn hw_scan(
        &self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::HwScan { tree: tree.to_vec(), range: range.clone(), reverse, limit, reply: tx })?;
        rx.recv()?
    }
}

impl KvRead for HardwoodActorReadTxn {
    type Cursor<'a>
        = HardwoodCursor<'a, Self>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::Get { db, key: key.to_vec(), reply: tx })?;
        Ok(rx.recv()??.map(Cow::Owned))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::ResolveSubDb { db, reply: tx })?;
        let (tree, flags) = rx.recv()??;
        Ok(HardwoodCursor::new(self, tree, flags))
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::Entries { db, reply: tx })?;
        rx.recv()?
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::CountIn { db, start: own_bound(start), end: own_bound(end), reply: tx })?;
        rx.recv()?
    }

    fn txnid(&self) -> u64 {
        self.txnid
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::OpenSubDbExisting { name: name.to_owned(), flags, reply: tx })?;
        rx.recv()?
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        let (tx, rx) = oneshot();
        self.ro_queue.send(RoCmd::IsIntegerKey { db, reply: tx })?;
        rx.recv()?
    }
}

/// Read-write transaction backed by an active `hardwood::Tx` (and recursive `Tx::unit` savepoints)
/// on the owner thread. `'static` with zero `unsafe`.
pub struct HardwoodActorWriteTxn {
    unit_queue: Arc<Queue<WriteCmd>>,
    reads_from: u64,
    commit_seq: u64,
    savepoint_depth: u32,
    finished: bool,
}

impl HardwoodActorWriteTxn {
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
        let (tx, rx) = oneshot();
        self.unit_queue
            .send(WriteCmd::WriteFeedEntries { commit_seq, entries, reply: tx })
            .map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn prune_feed_to_active_cursors_in_tx(&mut self) -> Result<Option<Seq>, HardwoodError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::PruneFeedToActiveCursors { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }

    pub fn mark_maintains_in_tx(&mut self) -> Result<(), HardwoodError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::MarkMaintains { reply: tx }).map_err(|_| HardwoodError::Closed)?;
        rx.recv().map_err(|_| HardwoodError::Closed)?
    }
}

impl Drop for HardwoodActorWriteTxn {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.unit_queue.send(WriteCmd::AbortRoot);
            self.unit_queue.close();
        }
    }
}

impl HardwoodAccess for HardwoodActorWriteTxn {
    fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::HwGet { tree: tree.to_vec(), key: key.to_vec(), reply: tx })?;
        rx.recv()?
    }

    fn hw_scan(
        &self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::HwScan {
            tree: tree.to_vec(),
            range: range.clone(),
            reverse,
            limit,
            reply: tx,
        })?;
        rx.recv()?
    }
}

impl KvRead for HardwoodActorWriteTxn {
    type Cursor<'a>
        = HardwoodCursor<'a, Self>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::Get { db, key: key.to_vec(), reply: tx })?;
        Ok(rx.recv()??.map(Cow::Owned))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::ResolveSubDb { db, reply: tx })?;
        let (tree, flags) = rx.recv()??;
        Ok(HardwoodCursor::new(self, tree, flags))
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::Entries { db, reply: tx })?;
        rx.recv()?
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::CountIn { db, start: own_bound(start), end: own_bound(end), reply: tx })?;
        rx.recv()?
    }

    fn txnid(&self) -> u64 {
        self.commit_seq
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::OpenSubDbExisting { name: name.to_owned(), flags, reply: tx })?;
        rx.recv()?
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::IsIntegerKey { db, reply: tx })?;
        rx.recv()?
    }
}

impl KvMut for HardwoodActorWriteTxn {
    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        KvWrite::open_subdb(self, name, flags)
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        KvWrite::put(self, db, key, val)
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        KvWrite::put_no_overwrite(self, db, key, val)
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        KvWrite::del(self, db, key)
    }

    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        KvWrite::truncate(self, db)
    }

    fn delete_range(&mut self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::DeleteRange { db, start: own_bound(start), end: own_bound(end), reply: tx })?;
        rx.recv()?
    }
}

impl KvWrite for HardwoodActorWriteTxn {
    type MapReadGuard = ();

    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::OpenSubDb { name: name.to_owned(), flags, reply: tx })?;
        rx.recv()?
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::Put { db, key: key.to_vec(), val: val.to_vec(), reply: tx })?;
        rx.recv()?
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::PutNoOverwrite { db, key: key.to_vec(), val: val.to_vec(), reply: tx })?;
        rx.recv()?
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::Del { db, key: key.to_vec(), reply: tx })?;
        rx.recv()?
    }

    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::Truncate { db, reply: tx })?;
        rx.recv()?
    }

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
        Some(self.commit_seq)
    }

    fn commit_raw(mut self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError> {
        if self.savepoint_depth != 0 {
            return Err(StorageError::SavepointMismatch { expected: 0, actual: self.savepoint_depth });
        }
        let (tx, rx) = oneshot();
        self.unit_queue.send(WriteCmd::CommitRoot { reply: tx })?;
        let receipt = rx.recv()??;
        self.finished = true;
        self.unit_queue.close();
        Ok((receipt, ()))
    }

    fn abort(mut self) {
        let _ = self.unit_queue.send(WriteCmd::AbortRoot);
        self.finished = true;
        self.unit_queue.close();
    }
}

impl KvStore for HardwoodKvStore {
    type RoTxn<'a> = HardwoodActorReadTxn;
    type RwTxn<'a> = HardwoodActorWriteTxn;
    type OwnedRwTxn = HardwoodActorWriteTxn;
    type MapReadGuard = ();
    type MapWriteGuard<'a> = ();
    type DurablePinToken<'a> = u64;

    fn has_native_durability(&self) -> bool {
        true
    }

    fn has_unsynced_commits_native(&self) -> Result<bool, StorageError> {
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::HasUnsynced { reply: tx })?;
        rx.recv()?
    }

    fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError> {
        let ro_queue = Queue::new();
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::BeginRead { ro_queue: Arc::clone(&ro_queue), reply: tx })?;
        let txnid = rx.recv()??;
        Ok(HardwoodActorReadTxn { ro_queue, txnid })
    }

    fn begin_write(&self, _map_guard: Self::MapReadGuard) -> Result<Self::RwTxn<'_>, StorageError> {
        self.begin_write_owned(())
    }

    fn begin_write_owned(&self, _map_guard: Self::MapReadGuard) -> Result<Self::OwnedRwTxn, StorageError> {
        if self.actor.read_only {
            return Err(StorageError::ReadOnly);
        }
        let unit_queue = Queue::new();
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::BeginWrite { unit_queue: Arc::clone(&unit_queue), reply: tx })?;
        let info = rx.recv()??;
        Ok(HardwoodActorWriteTxn {
            unit_queue,
            reads_from: info.reads_from,
            commit_seq: info.commit_seq,
            savepoint_depth: 0,
            finished: false,
        })
    }

    fn lock_map_read(&self) -> Self::MapReadGuard {}

    fn lock_map_write(&self) -> Self::MapWriteGuard<'_> {}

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

    fn sync(&self, _map_guard: &Self::MapReadGuard) -> Result<(), StorageError> {
        let (tx, rx) = oneshot();
        self.actor.cmd_queue.send(ActorCmd::SyncCommitted { reply: tx })?;
        rx.recv()?
    }

    fn sync_under_write(&self, _map_guard: &Self::MapWriteGuard<'_>) -> Result<(), StorageError> {
        self.sync(&())
    }

    fn prepare_durable_pin<'a>(
        &'a self,
        _map_guard: &'a Self::MapReadGuard,
    ) -> Result<Self::DurablePinToken<'a>, StorageError> {
        self.last_txnid()
    }

    fn prepare_durable_pin_under_write<'a>(
        &'a self,
        _map_guard: &'a Self::MapWriteGuard<'_>,
    ) -> Result<Self::DurablePinToken<'a>, StorageError> {
        self.last_txnid()
    }

    fn pin_txnid(token: &Self::DurablePinToken<'_>) -> u64 {
        *token
    }

    fn install_durable_pin<'a>(&'a self, _token: Self::DurablePinToken<'a>) {}

    fn lock_scope_id(&self) -> LockScopeId {
        self.actor.lock_scope
    }

    fn last_txnid(&self) -> Result<u64, StorageError> {
        let seq = self.committed().map_err(StorageError::from)?;
        Ok(seq_to_u64(seq))
    }

    fn roots_sha256(&self) -> Result<[u8; 32], StorageError> {
        Ok([0u8; 32])
    }

    fn map_size(&self) -> usize {
        std::fs::metadata(self.dir().join("data")).map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX))
    }

    fn page_size(&self) -> usize {
        4096
    }

    fn copy_compacted(&self, target_dir: &Path) -> Result<CommitReceipt, StorageError> {
        let rc = self.backup_to(target_dir).map_err(StorageError::from)?;
        Ok(CommitReceipt { txnid: seq_to_u64(rc.source_seq), roots_sha256: [0u8; 32] })
    }
}
