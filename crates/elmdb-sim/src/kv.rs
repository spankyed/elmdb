use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use elmdb_storage::locks::sync::{AtomicU32, Ordering as AtomicOrdering, PlainMutex as Mutex};
use elmdb_storage::{
    CommitReceipt, DbFlags, KvBytes, KvCursor, KvEntry, KvMut, KvRead, KvStore, KvWrite, LockScopeId, StorageError,
    SubDbHandle,
};

/// Maximum key size matching the engine's 511-byte key ceiling.
pub const MAX_KEY_BYTES: usize = 511;

/// Configuration for `SimKvStore` limits.
#[derive(Debug, Clone, Copy)]
pub struct SimKvConfig {
    pub map_size: usize,
    pub page_size: usize,
}

impl Default for SimKvConfig {
    fn default() -> Self {
        Self { map_size: 64 * 1024 * 1024, page_size: 4096 }
    }
}

/// Ordered key wrapper implementing byte vs. fixed 8-byte native `u64` integer comparison.
#[derive(Debug, Clone)]
enum SimKey {
    Bytes(Vec<u8>),
    Int(u64, [u8; 8]),
}

impl SimKey {
    fn from_slice(flags: DbFlags, bytes: &[u8]) -> Result<Self, StorageError> {
        if flags.integer_key {
            if bytes.len() != 8 {
                return Err(StorageError::BadValSize { len: bytes.len() });
            }
            let arr: [u8; 8] = bytes.try_into().expect("8 bytes");
            Ok(Self::Int(u64::from_ne_bytes(arr), arr))
        } else {
            if bytes.is_empty() || bytes.len() > MAX_KEY_BYTES {
                return Err(StorageError::BadValSize { len: bytes.len() });
            }
            Ok(Self::Bytes(bytes.to_vec()))
        }
    }

    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(b) => b.as_slice(),
            Self::Int(_, arr) => arr.as_slice(),
        }
    }
}

impl PartialEq for SimKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for SimKey {}

impl Ord for SimKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Bytes(a), Self::Bytes(b)) => a.cmp(b),
            (Self::Int(a, _), Self::Int(b, _)) => a.cmp(b),
            (Self::Bytes(_), Self::Int(_, _)) => Ordering::Less,
            (Self::Int(_, _), Self::Bytes(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for SimKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone)]
struct SimSubDb {
    flags: DbFlags,
    entries: BTreeMap<SimKey, Vec<u8>>,
}

#[derive(Debug, Clone)]
struct KvSnapshot {
    txnid: u64,
    next_handle: u32,
    by_name: BTreeMap<String, SubDbHandle>,
    dbs: BTreeMap<SubDbHandle, SimSubDb>,
    approx_bytes: usize,
    /// Tracks whether this write snapshot contains any mutation since txn start
    /// (committing a no-op write txn does not bump `txnid`).
    dirty: bool,
}

impl KvSnapshot {
    fn empty() -> Self {
        Self { txnid: 0, next_handle: 1, by_name: BTreeMap::new(), dbs: BTreeMap::new(), approx_bytes: 0, dirty: false }
    }
}

struct StoreInner {
    config: SimKvConfig,
    lock_scope: LockScopeId,
    /// Latest committed snapshot in memory (may include unsynced commits).
    mem_snap: Arc<KvSnapshot>,
    /// Latest synced snapshot persisted to durable storage.
    disk_snap: Arc<KvSnapshot>,
    active_writer: bool,
}

/// Deterministic in-memory MVCC KV store with nested savepoints, `drop_subdb`, fault injection,
/// and crash/power-loss rollback to the last `sync()`ed snapshot.
#[derive(Clone)]
pub struct SimKvStore {
    inner: Arc<Mutex<StoreInner>>,
    inject_commit_io_fails: Arc<AtomicU32>,
    inject_commit_corrupt_fails: Arc<AtomicU32>,
    inject_sync_io_fails: Arc<AtomicU32>,
}

impl SimKvStore {
    pub fn new(config: SimKvConfig) -> Self {
        let initial = Arc::new(KvSnapshot::empty());
        Self {
            inner: Arc::new(Mutex::new(StoreInner {
                config,
                lock_scope: LockScopeId::fresh(),
                mem_snap: Arc::clone(&initial),
                disk_snap: initial,
                active_writer: false,
            })),
            inject_commit_io_fails: Arc::new(AtomicU32::new(0)),
            inject_commit_corrupt_fails: Arc::new(AtomicU32::new(0)),
            inject_sync_io_fails: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Injects `count` simulated I/O failures on upcoming `KvWrite::commit` calls.
    pub fn inject_commit_io_failures(&self, count: u32) {
        self.inject_commit_io_fails.store(count, AtomicOrdering::SeqCst);
    }

    /// Injects `count` simulated corruption failures on upcoming `KvWrite::commit` calls.
    pub fn inject_commit_corruption_failures(&self, count: u32) {
        self.inject_commit_corrupt_fails.store(count, AtomicOrdering::SeqCst);
    }

    /// Injects `count` simulated I/O failures on upcoming `sync()` calls.
    pub fn inject_sync_io_failures(&self, count: u32) {
        self.inject_sync_io_fails.store(count, AtomicOrdering::SeqCst);
    }

    /// Simulates an abrupt power loss: discards all unsynced commits, rolling back memory state to
    /// the last `sync()`ed durable snapshot.
    pub fn crash_power_loss(&self) {
        let mut inner = self.inner.lock();
        inner.mem_snap = Arc::clone(&inner.disk_snap);
        inner.active_writer = false;
    }

    fn take_fault(counter: &AtomicU32) -> bool {
        let mut cur = counter.load(AtomicOrdering::SeqCst);
        while cur > 0 {
            match counter.compare_exchange_weak(cur, cur - 1, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
        false
    }
}

impl Default for SimKvStore {
    fn default() -> Self {
        Self::new(SimKvConfig::default())
    }
}

pub struct SimRoTxn {
    snapshot: Arc<KvSnapshot>,
}

pub struct SimRwTxn {
    inner: Arc<Mutex<StoreInner>>,
    inject_commit_io_fails: Arc<AtomicU32>,
    inject_commit_corrupt_fails: Arc<AtomicU32>,
    /// Stack of CoW working snapshots; index 0 is the root write txn, indices 1.. are nested savepoints.
    stack: Vec<KvSnapshot>,
    finished: bool,
}

#[derive(Debug, Clone, Copy)]
enum CursorPos<'txn> {
    Unpositioned,
    At(&'txn SimKey),
    Bof,
    Eof,
}

pub struct SimCursor<'txn> {
    db: &'txn SimSubDb,
    pos: CursorPos<'txn>,
}

impl<'txn> KvCursor<'txn> for SimCursor<'txn> {
    fn first(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self.db.entries.first_key_value() {
            Some((k, v)) => {
                self.pos = CursorPos::At(k);
                Ok(Some((Cow::Borrowed(k.as_bytes()), Cow::Borrowed(v.as_slice()))))
            }
            None => {
                self.pos = CursorPos::Eof;
                Ok(None)
            }
        }
    }

    fn last(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self.db.entries.last_key_value() {
            Some((k, v)) => {
                self.pos = CursorPos::At(k);
                Ok(Some((Cow::Borrowed(k.as_bytes()), Cow::Borrowed(v.as_slice()))))
            }
            None => {
                self.pos = CursorPos::Bof;
                Ok(None)
            }
        }
    }

    fn seek_ge(&mut self, key: &[u8]) -> Result<Option<KvEntry<'txn>>, StorageError> {
        let parsed = SimKey::from_slice(self.db.flags, key)?;
        match self.db.entries.range((Bound::Included(parsed), Bound::Unbounded)).next() {
            Some((k, v)) => {
                self.pos = CursorPos::At(k);
                Ok(Some((Cow::Borrowed(k.as_bytes()), Cow::Borrowed(v.as_slice()))))
            }
            None => {
                self.pos = CursorPos::Eof;
                Ok(None)
            }
        }
    }

    fn seek_exact(&mut self, key: &[u8]) -> Result<Option<KvBytes<'txn>>, StorageError> {
        let parsed = SimKey::from_slice(self.db.flags, key)?;
        match self.db.entries.get_key_value(&parsed) {
            Some((k, v)) => {
                self.pos = CursorPos::At(k);
                Ok(Some(Cow::Borrowed(v.as_slice())))
            }
            None => {
                self.pos = CursorPos::Unpositioned;
                Ok(None)
            }
        }
    }

    fn next(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self.pos {
            CursorPos::Unpositioned | CursorPos::Bof => self.first(),
            CursorPos::Eof => Ok(None),
            CursorPos::At(cur) => match self.db.entries.range((Bound::Excluded(cur), Bound::Unbounded)).next() {
                Some((k, v)) => {
                    self.pos = CursorPos::At(k);
                    Ok(Some((Cow::Borrowed(k.as_bytes()), Cow::Borrowed(v.as_slice()))))
                }
                None => {
                    self.pos = CursorPos::Eof;
                    Ok(None)
                }
            },
        }
    }

    fn prev(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self.pos {
            CursorPos::Unpositioned | CursorPos::Eof => self.last(),
            CursorPos::Bof => Ok(None),
            CursorPos::At(cur) => match self.db.entries.range((Bound::Unbounded, Bound::Excluded(cur))).next_back() {
                Some((k, v)) => {
                    self.pos = CursorPos::At(k);
                    Ok(Some((Cow::Borrowed(k.as_bytes()), Cow::Borrowed(v.as_slice()))))
                }
                None => {
                    self.pos = CursorPos::Bof;
                    Ok(None)
                }
            },
        }
    }
}

fn validate_subdb_name(name: &str) -> Result<(), StorageError> {
    if name.is_empty() || name.len() > MAX_KEY_BYTES {
        return Err(StorageError::BadValSize { len: name.len() });
    }
    if name.as_bytes().contains(&0) {
        return Err(StorageError::InvalidState("sub-DB name contains interior NUL".into()));
    }
    Ok(())
}

fn read_get<'a>(snap: &'a KvSnapshot, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'a>>, StorageError> {
    let sub = snap.dbs.get(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
    let parsed = SimKey::from_slice(sub.flags, key)?;
    Ok(sub.entries.get(&parsed).map(|v| Cow::Borrowed(v.as_slice())))
}

fn read_cursor<'a>(snap: &'a KvSnapshot, db: SubDbHandle) -> Result<SimCursor<'a>, StorageError> {
    let sub = snap.dbs.get(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
    Ok(SimCursor { db: sub, pos: CursorPos::Unpositioned })
}

fn read_entries(snap: &KvSnapshot, db: SubDbHandle) -> Result<u64, StorageError> {
    let sub = snap.dbs.get(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
    Ok(sub.entries.len() as u64)
}

fn read_open_existing(snap: &KvSnapshot, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
    validate_subdb_name(name)?;
    let Some(&handle) = snap.by_name.get(name) else {
        return Ok(None);
    };
    let sub = snap.dbs.get(&handle).ok_or(StorageError::InvalidSubDb { handle: handle.raw() })?;
    if sub.flags != flags {
        return Err(StorageError::InvalidState(format!(
            "sub-DB '{name}' opened with conflicting flags ({flags:?} vs {:?})",
            sub.flags
        )));
    }
    Ok(Some(handle))
}

fn read_is_integer_key(snap: &KvSnapshot, db: SubDbHandle) -> Result<bool, StorageError> {
    let sub = snap.dbs.get(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
    Ok(sub.flags.integer_key)
}

impl KvRead for SimRoTxn {
    type Cursor<'a> = SimCursor<'a>;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        read_get(&self.snapshot, db, key)
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        read_cursor(&self.snapshot, db)
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        read_entries(&self.snapshot, db)
    }

    fn txnid(&self) -> u64 {
        self.snapshot.txnid
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        read_open_existing(&self.snapshot, name, flags)
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        read_is_integer_key(&self.snapshot, db)
    }
}

impl SimRwTxn {
    fn top(&self) -> &KvSnapshot {
        self.stack.last().expect("write txn always has root snapshot")
    }

    fn top_mut(&mut self) -> &mut KvSnapshot {
        self.stack.last_mut().expect("write txn always has root snapshot")
    }
}

impl Drop for SimRwTxn {
    fn drop(&mut self) {
        if !self.finished {
            let mut inner = self.inner.lock();
            inner.active_writer = false;
        }
    }
}

impl KvRead for SimRwTxn {
    type Cursor<'a> = SimCursor<'a>;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        read_get(self.top(), db, key)
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        read_cursor(self.top(), db)
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        read_entries(self.top(), db)
    }

    fn txnid(&self) -> u64 {
        self.top().txnid
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        read_open_existing(self.top(), name, flags)
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        read_is_integer_key(self.top(), db)
    }
}

impl KvMut for SimRwTxn {
    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        validate_subdb_name(name)?;
        let snap = self.top_mut();
        if let Some(&handle) = snap.by_name.get(name) {
            let sub = snap.dbs.get(&handle).ok_or(StorageError::InvalidSubDb { handle: handle.raw() })?;
            if sub.flags != flags {
                return Err(StorageError::InvalidState(format!(
                    "sub-DB '{name}' opened with conflicting flags ({flags:?} vs {:?})",
                    sub.flags
                )));
            }
            return Ok(handle);
        }
        let handle = SubDbHandle::from_raw(snap.next_handle);
        snap.next_handle = snap
            .next_handle
            .checked_add(1)
            .ok_or_else(|| StorageError::ResourceLimit("simulated sub-DB handle space exhausted".to_owned()))?;
        snap.by_name.insert(name.to_owned(), handle);
        snap.dbs.insert(handle, SimSubDb { flags, entries: BTreeMap::new() });
        snap.dirty = true;
        Ok(handle)
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        let map_size = self.inner.lock().config.map_size;
        let snap = self.top_mut();
        let sub = snap.dbs.get_mut(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        let parsed = SimKey::from_slice(sub.flags, key)?;
        let prev_len = sub.entries.get(&parsed).map(|v| parsed.as_bytes().len() + v.len()).unwrap_or(0);
        let new_len = parsed.as_bytes().len() + val.len();
        let next_bytes = snap.approx_bytes.saturating_sub(prev_len).saturating_add(new_len);
        if next_bytes > map_size {
            return Err(StorageError::StorageFull(format!(
                "simulated store capacity exceeded ({next_bytes} > {map_size})"
            )));
        }
        sub.entries.insert(parsed, val.to_vec());
        snap.approx_bytes = next_bytes;
        snap.dirty = true;
        Ok(())
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        let snap = self.top();
        let sub = snap.dbs.get(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        let parsed = SimKey::from_slice(sub.flags, key)?;
        if sub.entries.contains_key(&parsed) {
            return Ok(false);
        }
        self.put(db, key, val)?;
        Ok(true)
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        let snap = self.top_mut();
        let sub = snap.dbs.get_mut(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        let parsed = SimKey::from_slice(sub.flags, key)?;
        match sub.entries.remove(&parsed) {
            Some(old) => {
                let freed = parsed.as_bytes().len() + old.len();
                snap.approx_bytes = snap.approx_bytes.saturating_sub(freed);
                snap.dirty = true;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        let snap = self.top_mut();
        let sub = snap.dbs.get_mut(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        if !sub.entries.is_empty() {
            let freed: usize = sub.entries.iter().map(|(k, v)| k.as_bytes().len() + v.len()).sum();
            sub.entries.clear();
            snap.approx_bytes = snap.approx_bytes.saturating_sub(freed);
        }
        snap.dirty = true;
        Ok(())
    }

    fn drop_subdb(&mut self, name: &str) -> Result<bool, StorageError> {
        validate_subdb_name(name)?;
        let snap = self.top_mut();
        let Some(handle) = snap.by_name.remove(name) else {
            return Ok(false);
        };
        if let Some(sub) = snap.dbs.remove(&handle) {
            let freed: usize = sub.entries.iter().map(|(k, v)| k.as_bytes().len() + v.len()).sum();
            snap.approx_bytes = snap.approx_bytes.saturating_sub(freed);
        }
        snap.dirty = true;
        Ok(true)
    }
}

impl KvWrite for SimRwTxn {
    fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
        let cloned = self.top().clone();
        self.stack.push(cloned);
        Ok(u32::try_from(self.stack.len() - 1).expect("savepoint depth fits u32"))
    }

    fn commit_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        let actual = self.savepoint_depth();
        if actual == 0 || depth != actual {
            return Err(StorageError::SavepointMismatch { expected: depth, actual });
        }
        let child = self.stack.pop().expect("child present");
        *self.top_mut() = child;
        Ok(())
    }

    fn abort_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        let actual = self.savepoint_depth();
        if actual == 0 || depth != actual {
            return Err(StorageError::SavepointMismatch { expected: depth, actual });
        }
        self.stack.pop();
        Ok(())
    }

    fn savepoint_depth(&self) -> u32 {
        u32::try_from(self.stack.len().saturating_sub(1)).expect("depth fits u32")
    }

    fn commit(mut self) -> Result<CommitReceipt, StorageError> {
        let depth = self.savepoint_depth();
        if depth != 0 {
            return Err(StorageError::SavepointMismatch { expected: 0, actual: depth });
        }
        if SimKvStore::take_fault(&self.inject_commit_io_fails) {
            return Err(StorageError::Io(std::io::Error::other("injected simulated commit I/O error")));
        }
        if SimKvStore::take_fault(&self.inject_commit_corrupt_fails) {
            return Err(StorageError::Corrupted("injected simulated commit corruption".to_owned()));
        }
        let mut final_snap = self.stack.pop().expect("root snapshot");
        let was_dirty = final_snap.dirty;
        final_snap.dirty = false;

        let mut inner = self.inner.lock();
        if was_dirty {
            final_snap.txnid = inner.mem_snap.txnid.saturating_add(1);
            let arc = Arc::new(final_snap);
            inner.mem_snap = Arc::clone(&arc);
            inner.active_writer = false;
            self.finished = true;
            Ok(CommitReceipt { txnid: arc.txnid })
        } else {
            let txnid = inner.mem_snap.txnid;
            inner.active_writer = false;
            self.finished = true;
            Ok(CommitReceipt { txnid })
        }
    }

    fn abort(self) {}
}

impl KvStore for SimKvStore {
    type RoTxn<'a> = SimRoTxn;
    type DirectRoTxn<'a> = SimRoTxn;
    type RwTxn = SimRwTxn;

    fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError> {
        let inner = self.inner.lock();
        Ok(SimRoTxn { snapshot: Arc::clone(&inner.mem_snap) })
    }

    fn with_read<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>,
    {
        let ro = self.begin_read().map_err(E::from)?;
        f(&ro)
    }

    fn begin_write(&self) -> Result<Self::RwTxn, StorageError> {
        let mut inner = self.inner.lock();
        if inner.active_writer {
            return Err(StorageError::InvalidState("concurrent write transaction already active".into()));
        }
        inner.active_writer = true;
        let mut snap = (*inner.mem_snap).clone();
        snap.dirty = false;
        drop(inner);
        Ok(SimRwTxn {
            inner: Arc::clone(&self.inner),
            inject_commit_io_fails: Arc::clone(&self.inject_commit_io_fails),
            inject_commit_corrupt_fails: Arc::clone(&self.inject_commit_corrupt_fails),
            stack: vec![snap],
            finished: false,
        })
    }

    fn open_subdb_ro(
        &self,
        txn: &Self::RoTxn<'_>,
        name: &str,
        flags: DbFlags,
    ) -> Result<Option<SubDbHandle>, StorageError> {
        txn.open_subdb_existing(name, flags)
    }

    fn sync(&self) -> Result<(), StorageError> {
        if Self::take_fault(&self.inject_sync_io_fails) {
            return Err(StorageError::Io(std::io::Error::other("injected simulated sync I/O error")));
        }
        let mut inner = self.inner.lock();
        inner.disk_snap = Arc::clone(&inner.mem_snap);
        Ok(())
    }

    fn lock_scope_id(&self) -> LockScopeId {
        self.inner.lock().lock_scope
    }

    fn last_txnid(&self) -> Result<u64, StorageError> {
        Ok(self.inner.lock().mem_snap.txnid)
    }

    fn map_size(&self) -> usize {
        self.inner.lock().config.map_size
    }

    fn page_size(&self) -> usize {
        self.inner.lock().config.page_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_fault_injections_and_power_loss_rollback() {
        let store = SimKvStore::default();

        // Synced commit survives power loss; unsynced commit is rolled back.
        let h = {
            let mut rw = store.begin_write().unwrap();
            let h = rw.open_subdb("kv", DbFlags::DEFAULT).unwrap();
            rw.put(h, b"k", b"v1").unwrap();
            let r = rw.commit().unwrap();
            assert_eq!(r.txnid, 1);
            store.sync().unwrap();
            h
        };
        {
            let mut rw = store.begin_write().unwrap();
            rw.put(h, b"k", b"v2").unwrap();
            let r = rw.commit().unwrap();
            assert_eq!(r.txnid, 2);
        }
        store.crash_power_loss();
        {
            let ro = store.begin_read().unwrap();
            assert_eq!(ro.txnid(), 1);
            assert_eq!(ro.get(h, b"k").unwrap().as_deref(), Some(b"v1".as_slice()));
        }

        // Fault injections decrement once per failing attempt and recover cleanly.
        store.inject_commit_io_failures(1);
        let mut rw = store.begin_write().unwrap();
        rw.put(h, b"k", b"v3").unwrap();
        assert!(matches!(rw.commit(), Err(StorageError::Io(_))));

        store.inject_commit_corruption_failures(1);
        let mut rw2 = store.begin_write().unwrap();
        rw2.put(h, b"k", b"v4").unwrap();
        assert!(matches!(rw2.commit(), Err(StorageError::Corrupted(_))));

        store.inject_sync_io_failures(1);
        assert!(matches!(store.sync(), Err(StorageError::Io(_))));
        store.sync().unwrap();
    }

    #[test]
    fn stage2a_drop_subdb_reclaims_approx_bytes_and_validates_name() {
        let store = SimKvStore::new(SimKvConfig { map_size: 100, ..SimKvConfig::default() });
        {
            let mut rw = store.begin_write().unwrap();
            assert!(matches!(rw.drop_subdb(""), Err(StorageError::BadValSize { len: 0 })));
            assert!(matches!(rw.drop_subdb("bad\0name"), Err(StorageError::InvalidState(_))));
            assert!(!rw.drop_subdb("idx/1/0").unwrap());

            let h1 = rw.open_subdb("idx/1/0", DbFlags::DEFAULT).unwrap();
            rw.put(h1, &[b'k'; 10], &[b'v'; 50]).unwrap();
            assert!(matches!(rw.put(h1, &[b'm'; 10], &[b'w'; 50]), Err(StorageError::StorageFull(_))));
            assert!(rw.drop_subdb("idx/1/0").unwrap());
            assert!(!rw.drop_subdb("idx/1/0").unwrap());

            let h2 = rw.open_subdb("idx/1/1", DbFlags::DEFAULT).unwrap();
            rw.put(h2, &[b'a'; 10], &[b'b'; 80]).unwrap();
            assert!(matches!(rw.put(h2, &[b'c'; 5], &[b'd'; 10]), Err(StorageError::StorageFull(_))));
            assert!(rw.drop_subdb("idx/1/1").unwrap());

            let h3 = rw.open_subdb("idx/1/2", DbFlags::DEFAULT).unwrap();
            rw.put(h3, &[b'e'; 40], &[b'f'; 40]).unwrap();
            let h4 = rw.open_subdb("idx/2/0", DbFlags::DEFAULT).unwrap();
            rw.put(h4, &[b'g'; 5], &[b'h'; 5]).unwrap();
            assert!(rw.drop_subdb("idx/2/0").unwrap()); // reclaims 5+5=10 (NOT 5*5=25!)
            assert!(matches!(rw.put(h3, &[b'x'; 1], &[b'y'; 20]), Err(StorageError::StorageFull(_))));
            rw.put(h3, &[b'x'; 1], &[b'y'; 19]).unwrap();
            rw.commit().unwrap();
        }
        let ro = store.begin_read().unwrap();
        assert!(ro.open_subdb_existing("idx/1/0", DbFlags::DEFAULT).unwrap().is_none());
        assert!(ro.open_subdb_existing("idx/1/1", DbFlags::DEFAULT).unwrap().is_none());
        assert!(ro.open_subdb_existing("idx/2/0", DbFlags::DEFAULT).unwrap().is_none());
        assert!(ro.open_subdb_existing("idx/1/2", DbFlags::DEFAULT).unwrap().is_some());
    }

    #[test]
    fn sim_kv_flags_byte_accounting_no_overwrite_del_and_read_helpers() {
        let store = SimKvStore::new(SimKvConfig { map_size: 80, ..SimKvConfig::default() });
        assert_eq!(store.last_txnid().unwrap(), 0);

        // Non-dirty commit leaves txnid unchanged (kills `!was_dirty` branch mutations).
        {
            let rw = store.begin_write().unwrap();
            assert_eq!(rw.commit().unwrap().txnid, 0);
        }
        assert_eq!(store.last_txnid().unwrap(), 0);
        store
            .with_read(|ro| -> Result<(), StorageError> {
                assert_eq!(ro.txnid(), 0);
                Ok(())
            })
            .unwrap();

        // Subdb flags (`DEFAULT` vs `INTEGER_KEY`), flag mismatch refusal, `put_no_overwrite`,
        // overwrite byte accounting, and `del` byte reclamation.
        let (h_def, h_int) = {
            let mut rw = store.begin_write().unwrap();
            let h_def = rw.open_subdb("def", DbFlags::DEFAULT).unwrap();
            let h_int = rw.open_subdb("int", DbFlags::INTEGER_KEY).unwrap();
            assert!(!rw.is_integer_key(h_def).unwrap());
            assert!(rw.is_integer_key(h_int).unwrap());
            assert_eq!(rw.open_subdb("def", DbFlags::DEFAULT).unwrap(), h_def);
            assert!(matches!(rw.open_subdb("def", DbFlags::INTEGER_KEY), Err(StorageError::InvalidState(_))));

            // `put_no_overwrite`: true on new key, false on existing key (20 B sibling kept alive).
            assert!(rw.put_no_overwrite(h_def, b"0123456789", &[b'x'; 10]).unwrap());
            assert!(!rw.put_no_overwrite(h_def, b"0123456789", &[b'y'; 10]).unwrap());
            assert_eq!(rw.get(h_def, b"0123456789").unwrap().as_deref(), Some(&[b'x'; 10][..]));

            // Overwrite byte accounting (`prev_len = key + val`, killing `+` -> `*` and `+` -> `-`):
            // sibling (20 B) + target (5 + 5 = 10 B) = 30 B. Overwrite target to 5 + 1 = 6 B -> 26 B
            // (under `*`: prev_len = 25 -> 11 B; under `-`: prev_len = 0 -> 36 B).
            rw.put(h_def, b"12345", b"abcde").unwrap();
            rw.put(h_def, b"12345", b"z").unwrap();
            // 26 + 55 = 81 > 80 fails (under `*`: 11 + 55 = 66 <= 80 would pass!).
            assert!(matches!(rw.put(h_def, b"over55", &[b'o'; 49]), Err(StorageError::StorageFull(_))));
            // 26 + 54 = 80 <= 80 succeeds (under `-`: 36 + 54 = 90 > 80 would fail!).
            rw.put(h_def, b"fill54", &[b'f'; 48]).unwrap();

            // `del` byte reclamation (`freed = key + val`, killing `+` -> `*` and `+` -> `-`):
            // Deleting `fill54` (6 + 48 = 54 B) brings total back to 26 B (under `*`: 80 - 288 -> 0 B).
            assert!(rw.del(h_def, b"fill54").unwrap());
            assert!(!rw.del(h_def, b"fill54").unwrap());
            // Insert 49 B -> total = 75 B (under `*`: 49 B).
            rw.put(h_def, b"mnopqrstuv", &[b'w'; 39]).unwrap();
            // 75 + 6 = 81 > 80 fails (under `*`: 49 + 6 = 55 <= 80 would pass!).
            assert!(matches!(rw.put(h_def, b"k", &[b'o'; 5]), Err(StorageError::StorageFull(_))));
            // 75 + 5 = 80 <= 80 succeeds!
            rw.put(h_def, b"k", &[b'o'; 4]).unwrap();

            let rec = rw.commit().unwrap();
            assert_eq!(rec.txnid, 1);
            (h_def, h_int)
        };

        assert_eq!(store.last_txnid().unwrap(), 1);
        store
            .with_read(|ro| -> Result<(), StorageError> {
                assert_eq!(ro.txnid(), 1);
                assert!(ro.is_read_only());
                assert!(!ro.is_integer_key(h_def)?);
                assert!(ro.is_integer_key(h_int)?);
                assert_eq!(ro.open_subdb_existing("def", DbFlags::DEFAULT)?, Some(h_def));
                assert_eq!(ro.open_subdb_existing("missing", DbFlags::DEFAULT)?, None);
                assert_eq!(ro.entries(h_def)?, 4);
                assert_eq!(ro.entries(h_int)?, 0);
                assert_eq!(ro.get(h_def, b"0123456789")?.as_deref(), Some(&[b'x'; 10][..]));
                let mut cur = ro.cursor(h_def)?;
                assert!(cur.first()?.is_some());
                Ok(())
            })
            .unwrap();

        // Advance to txnid=2 and assert both `SimRwTxn` and `SimRoTxn` read-helpers (`txnid`,
        // `entries`, `is_read_only`, `open_subdb_existing`, `cursor`) return exact values.
        {
            let mut rw = store.begin_write().unwrap();
            assert_eq!(rw.txnid(), 1);
            assert!(!rw.is_read_only());
            assert_eq!(rw.open_subdb_existing("def", DbFlags::DEFAULT).unwrap(), Some(h_def));
            assert_eq!(rw.open_subdb_existing("missing", DbFlags::DEFAULT).unwrap(), None);
            assert_eq!(rw.entries(h_def).unwrap(), 4);
            assert!(rw.cursor(h_def).unwrap().first().unwrap().is_some());
            rw.del(h_def, b"k").unwrap();
            assert_eq!(rw.entries(h_def).unwrap(), 3);
            assert_eq!(rw.commit().unwrap().txnid, 2);
        }
        {
            let rw = store.begin_write().unwrap();
            assert_eq!(rw.txnid(), 2);
            assert_eq!(rw.entries(h_def).unwrap(), 3);
            rw.abort();
        }
        store
            .with_read(|ro| -> Result<(), StorageError> {
                assert_eq!(ro.txnid(), 2);
                assert_eq!(ro.entries(h_def)?, 3);
                Ok(())
            })
            .unwrap();
    }
}
