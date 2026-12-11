use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::ops::Bound;
use std::sync::Arc;

use elmdb_storage::locks::sync::{AtomicU32, Ordering as AtomicOrdering, PlainMutex as Mutex};
use elmdb_storage::{
    CommitReceipt, DbFlags, KvBytes, KvCursor, KvEntry, KvRead, KvStore, KvWrite, LockScopeId, MapGate,
    OrderedArcReadGuard, OrderedWriteGuard, SEALED_META_BYTES, SealedMeta, StorageError, SubDbHandle, SyncSlot,
};
use sha2::{Digest, Sha256};

/// Maximum key size matching LMDB's 511-byte default key ceiling.
pub const MAX_KEY_BYTES: usize = 511;

const SIM_META_MAGIC: [u8; 8] = *b"SIMMETA2";

/// Configuration for `SimKvStore` limits.
#[derive(Debug, Clone, Copy)]
pub struct SimKvConfig {
    pub max_dbs: u32,
    pub map_size: usize,
    pub page_size: usize,
}

impl Default for SimKvConfig {
    fn default() -> Self {
        Self { max_dbs: 512, map_size: 64 * 1024 * 1024, page_size: 4096 }
    }
}

/// Write-reordering crash profile for `SimKvStore::crash_power_loss_reordered`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashReorderPlan {
    /// Drops all unflushed page-cache writes (both data and meta pages).
    DropAllUnsynced,
    /// Flushes dirty data pages from unsynced commits to disk while dropping their meta pages
    /// (models OS writeback flushing data before meta; exposes unpinned freelist reuse corruption).
    DataBeforeMeta,
    /// Flushes dirty meta pages to disk while dropping their dirty data pages
    /// (models meta-before-data write reordering; requires automatic rollback to sealed meta).
    MetaBeforeData,
    /// Flushes dirty meta pages, then tears the newer meta slot while leaving the older slot intact.
    TornNewerMeta,
    /// Flushes dirty meta pages and writes a torn (corrupted) data page for the active tip.
    TornUnsyncedDataPage,
}

/// Ordered key wrapper implementing exact LMDB byte vs. fixed 8-byte native `u64` integer comparison.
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
    /// Tracks whether this write snapshot contains any mutation since txn start (LMDB parity:
    /// committing a no-op write txn does not bump `txnid`).
    dirty: bool,
}

impl KvSnapshot {
    fn empty() -> Self {
        Self { txnid: 0, next_handle: 1, by_name: BTreeMap::new(), dbs: BTreeMap::new(), approx_bytes: 0, dirty: false }
    }

    fn roots_sha256(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(self.txnid.to_le_bytes());
        for (name, handle) in &self.by_name {
            hasher.update((name.len() as u32).to_le_bytes());
            hasher.update(name.as_bytes());
            if let Some(db) = self.dbs.get(handle) {
                hasher.update([u8::from(db.flags.integer_key)]);
                hasher.update((db.entries.len() as u64).to_le_bytes());
                for (k, v) in &db.entries {
                    let kb = k.as_bytes();
                    hasher.update((kb.len() as u32).to_le_bytes());
                    hasher.update(kb);
                    hasher.update((v.len() as u32).to_le_bytes());
                    hasher.update(v);
                }
            }
        }
        hasher.finalize().into()
    }
}

#[derive(Debug, Clone)]
enum SimPage {
    Valid(Arc<KvSnapshot>),
    Torn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SimMeta {
    txnid: u64,
    root_page: u64,
    roots_sha256: [u8; 32],
    torn: bool,
}

impl SimMeta {
    fn encode_sealed(&self, page_size: u32) -> SealedMeta {
        let mut raw_meta = [0u8; SEALED_META_BYTES];
        raw_meta[0..8].copy_from_slice(&SIM_META_MAGIC);
        raw_meta[8..16].copy_from_slice(&self.txnid.to_le_bytes());
        raw_meta[16..24].copy_from_slice(&self.root_page.to_le_bytes());
        raw_meta[24..56].copy_from_slice(&self.roots_sha256);
        SealedMeta { page_size, raw_meta }
    }

    fn decode_sealed(sealed: &SealedMeta) -> Option<Self> {
        let m = &sealed.raw_meta;
        if m[0..8] != SIM_META_MAGIC {
            return None;
        }
        let txnid = u64::from_le_bytes(m[8..16].try_into().ok()?);
        let root_page = u64::from_le_bytes(m[16..24].try_into().ok()?);
        let mut roots_sha256 = [0u8; 32];
        roots_sha256.copy_from_slice(&m[24..56]);
        Some(Self { txnid, root_page, roots_sha256, torn: false })
    }
}

#[derive(Debug, Clone, Copy)]
struct FreedPage {
    freed_at_txnid: u64,
    owner_txnid: u64,
    page_id: u64,
    bytes: u64,
}

struct StoreInner {
    config: SimKvConfig,
    lock_scope: LockScopeId,
    /// Pages persisted to stable storage.
    disk_pages: BTreeMap<u64, SimPage>,
    /// Dirty page-cache pages written since the last `sync()`.
    cache_pages: BTreeMap<u64, SimPage>,
    /// Two meta slots persisted on stable storage (matching LMDB's ping-pong meta pages 0 & 1).
    disk_metas: [SimMeta; 2],
    /// Two meta slots visible in the OS page cache.
    cache_metas: [SimMeta; 2],
    /// Next never-allocated logical page ID (`0` and `1` are meta pages; `2` is initial empty root).
    next_page_id: u64,
    /// LMDB-faithful freelist of replaced pages with their `freed_at_txnid` and `owner_txnid`.
    freelist: Vec<FreedPage>,
    writer_active: bool,
    /// Active `SimRoTxn` reader counts keyed by snapshot `txnid` (models LMDB `lock.mdb` reader slots).
    active_readers: BTreeMap<u64, usize>,
    /// Active `Grouped`-mode durable snapshot pin `txnid` (cleared on crash).
    pinned_txnid: Option<u64>,
    fail_next_commit_io: u32,
    fail_next_commit_corrupted: u32,
}

impl StoreInner {
    fn oldest_reader_or_pin(&self) -> Option<u64> {
        [self.active_readers.keys().next().copied(), self.pinned_txnid].into_iter().flatten().min()
    }

    fn pick_active_slot(metas: &[SimMeta; 2]) -> usize {
        usize::from(metas[1].txnid > metas[0].txnid)
    }

    fn pick_active_meta(metas: &[SimMeta; 2]) -> Result<SimMeta, StorageError> {
        match (!metas[0].torn, !metas[1].torn) {
            (true, true) => Ok(metas[Self::pick_active_slot(metas)]),
            (true, false) => Ok(metas[0]),
            (false, true) => Ok(metas[1]),
            (false, false) => Err(StorageError::Corrupted("both simulated LMDB meta pages are torn".into())),
        }
    }

    fn active_cache_meta(&self) -> Result<SimMeta, StorageError> {
        Self::pick_active_meta(&self.cache_metas)
    }

    fn active_disk_meta(&self) -> Result<SimMeta, StorageError> {
        Self::pick_active_meta(&self.disk_metas)
    }

    fn read_page_visible(&self, meta: SimMeta) -> Result<Arc<KvSnapshot>, StorageError> {
        let page = self.cache_pages.get(&meta.root_page).or_else(|| self.disk_pages.get(&meta.root_page));
        match page {
            Some(SimPage::Valid(snap)) => {
                if snap.txnid != meta.txnid {
                    return Err(StorageError::Corrupted(format!(
                        "page {} overwritten by freelist reuse: meta expects txnid {}, page holds txnid {}",
                        meta.root_page, meta.txnid, snap.txnid
                    )));
                }
                Ok(Arc::clone(snap))
            }
            Some(SimPage::Torn) => Err(StorageError::Corrupted(format!(
                "data page {} for txnid {} is torn on disk",
                meta.root_page, meta.txnid
            ))),
            None => Err(StorageError::Corrupted(format!(
                "meta page for txnid {} points to unflushed missing data page {}",
                meta.txnid, meta.root_page
            ))),
        }
    }

    /// Allocates a page for commit `new_txnid`, reusing a freed page when LMDB's 2-meta-page age
    /// and reader/pin rules permit (`freed_at + 2 <= new_txnid && oldest_reader_or_pin > owner_txnid`).
    fn alloc_page(&mut self, new_txnid: u64) -> u64 {
        let oldest = self.oldest_reader_or_pin();
        if let Some(pos) = self
            .freelist
            .iter()
            .position(|f| new_txnid >= f.freed_at_txnid.saturating_add(2) && oldest.is_none_or(|r| r > f.owner_txnid))
        {
            return self.freelist.swap_remove(pos).page_id;
        }
        let id = self.next_page_id;
        self.next_page_id = self.next_page_id.saturating_add(1);
        id
    }

    fn retained_freelist_bytes(&self) -> u64 {
        self.freelist.iter().fold(0u64, |acc, f| acc.saturating_add(f.bytes))
    }

    fn approx_file_bytes(&self) -> u64 {
        self.next_page_id.saturating_mul(self.config.page_size as u64)
    }
}

/// Pure-Rust page-level CoW KV store mirroring LMDB MVCC, nested savepoints, `MDB_INTEGERKEY`,
/// O(1) sub-DB truncation, L2 `MapGate` locking, freelist page reuse vs active reader/pin txnid,
/// and page-level write-reordering crash semantics (`MetaBeforeData`, `DataBeforeMeta`, torn pages).
#[derive(Clone)]
pub struct SimKvStore {
    inner: Arc<Mutex<StoreInner>>,
    map_gate: Arc<MapGate<()>>,
    fail_next_sync: Arc<AtomicU32>,
    fail_next_pin: Arc<AtomicU32>,
    fail_next_read_map_resized: Arc<AtomicU32>,
    fail_next_pin_map_resized: Arc<AtomicU32>,
    fail_next_grow_io: Arc<AtomicU32>,
    peer_commit_on_next_adopt: Arc<AtomicU32>,
    peer_commit_on_next_pin: Arc<AtomicU32>,
    peer_commit_on_next_receipt: Arc<AtomicU32>,
    sync_calls: Arc<AtomicU32>,
    sync_under_write_calls: Arc<AtomicU32>,
}

/// Lifetime-bound staged durable pin token for `SimKvStore`.
#[derive(Debug)]
pub struct SimStagedPin<'a> {
    txnid: u64,
    _marker: PhantomData<&'a ()>,
}

impl SimKvStore {
    pub fn new(config: SimKvConfig) -> Self {
        let empty = Arc::new(KvSnapshot::empty());
        let empty_meta = SimMeta { txnid: 0, root_page: 2, roots_sha256: empty.roots_sha256(), torn: false };
        let mut disk_pages = BTreeMap::new();
        disk_pages.insert(2, SimPage::Valid(empty));
        let lock_scope = LockScopeId::fresh();
        Self {
            inner: Arc::new(Mutex::new(StoreInner {
                config,
                lock_scope,
                disk_pages,
                cache_pages: BTreeMap::new(),
                disk_metas: [empty_meta, empty_meta],
                cache_metas: [empty_meta, empty_meta],
                next_page_id: 3,
                freelist: Vec::new(),
                writer_active: false,
                active_readers: BTreeMap::new(),
                pinned_txnid: None,
                fail_next_commit_io: 0,
                fail_next_commit_corrupted: 0,
            })),
            map_gate: Arc::new(MapGate::new_in_scope(lock_scope, ())),
            fail_next_sync: Arc::new(AtomicU32::new(0)),
            fail_next_pin: Arc::new(AtomicU32::new(0)),
            fail_next_read_map_resized: Arc::new(AtomicU32::new(0)),
            fail_next_pin_map_resized: Arc::new(AtomicU32::new(0)),
            fail_next_grow_io: Arc::new(AtomicU32::new(0)),
            peer_commit_on_next_adopt: Arc::new(AtomicU32::new(0)),
            peer_commit_on_next_pin: Arc::new(AtomicU32::new(0)),
            peer_commit_on_next_receipt: Arc::new(AtomicU32::new(0)),
            sync_calls: Arc::new(AtomicU32::new(0)),
            sync_under_write_calls: Arc::new(AtomicU32::new(0)),
        }
    }

    pub fn inject_sync_failures(&self, count: u32) {
        self.fail_next_sync.store(count, AtomicOrdering::Release);
    }

    pub fn inject_pin_failures(&self, count: u32) {
        self.fail_next_pin.store(count, AtomicOrdering::Release);
    }

    pub fn inject_read_map_resized(&self, count: u32) {
        self.fail_next_read_map_resized.store(count, AtomicOrdering::Release);
    }

    pub fn inject_pin_map_resized(&self, count: u32) {
        self.fail_next_pin_map_resized.store(count, AtomicOrdering::Release);
    }

    pub fn inject_remap_failures(&self, count: u32) {
        self.fail_next_grow_io.store(count, AtomicOrdering::Release);
    }

    pub fn inject_peer_commit_on_adopt(&self, count: u32) {
        self.peer_commit_on_next_adopt.store(count, AtomicOrdering::Release);
    }

    pub fn inject_peer_commit_on_pin(&self, count: u32) {
        self.peer_commit_on_next_pin.store(count, AtomicOrdering::Release);
    }

    pub fn inject_peer_commit_on_receipt(&self, count: u32) {
        self.peer_commit_on_next_receipt.store(count, AtomicOrdering::Release);
    }

    pub fn inject_commit_io_failures(&self, count: u32) {
        self.inner.lock().fail_next_commit_io = count;
    }

    pub fn inject_commit_corruption_failures(&self, count: u32) {
        self.inner.lock().fail_next_commit_corrupted = count;
    }

    pub fn sync_count(&self) -> u32 {
        self.sync_calls.load(AtomicOrdering::Acquire)
    }

    pub fn sync_under_write_count(&self) -> u32 {
        self.sync_under_write_calls.load(AtomicOrdering::Acquire)
    }

    /// Simulates power loss under a specific page-level write-reordering plan.
    ///
    /// Unlike an idealized `committed = durable` rollback, this directly applies dirty page-cache
    /// entries (`cache_pages`, `cache_metas`) to `disk_pages` / `disk_metas` according to `plan`,
    /// then drops all remaining volatile cache state, readers, locks, and pins.
    pub fn crash_power_loss_reordered(&self, plan: CrashReorderPlan) {
        let mut inner = self.inner.lock();
        match plan {
            CrashReorderPlan::DropAllUnsynced => {
                // Realistic worst-case data-before-meta writeback on overwritten durable pages:
                // any dirty cache page whose `page_id` already existed on disk (freelist reuse!)
                // may have been flushed before power failed, while new pages and meta pages are lost.
                let overwritten_disk_pages: Vec<(u64, SimPage)> = inner
                    .cache_pages
                    .iter()
                    .filter(|(pg, _)| inner.disk_pages.contains_key(pg))
                    .map(|(pg, p)| (*pg, p.clone()))
                    .collect();
                for (pg, p) in overwritten_disk_pages {
                    inner.disk_pages.insert(pg, p);
                }
            }
            CrashReorderPlan::DataBeforeMeta => {
                let dirty_pages = std::mem::take(&mut inner.cache_pages);
                for (pg, p) in dirty_pages {
                    inner.disk_pages.insert(pg, p);
                }
            }
            CrashReorderPlan::MetaBeforeData => {
                inner.disk_metas = inner.cache_metas;
                // Dirty data pages are dropped — `disk_metas` now points to unflushed/missing pages!
            }
            CrashReorderPlan::TornNewerMeta => {
                inner.disk_metas = inner.cache_metas;
                let newer = StoreInner::pick_active_slot(&inner.disk_metas);
                inner.disk_metas[newer].torn = true;
            }
            CrashReorderPlan::TornUnsyncedDataPage => {
                inner.disk_metas = inner.cache_metas;
                if let Ok(active) = inner.active_disk_meta() {
                    inner.disk_pages.insert(active.root_page, SimPage::Torn);
                }
            }
        }
        inner.cache_pages.clear();
        inner.cache_metas = inner.disk_metas;
        inner.freelist.clear();
        inner.writer_active = false;
        inner.active_readers.clear();
        inner.pinned_txnid = None;
    }

    /// Simulates power loss (dropping unflushed meta pages while exposing any unpinned freelist
    /// overwrites of durable disk pages).
    pub fn crash_power_loss(&self) {
        self.crash_power_loss_reordered(CrashReorderPlan::DropAllUnsynced);
    }

    /// Simulates a process crash *without* an OS reboot: page cache survives, while all
    /// in-process locks, readers, and durable pins are lost.
    pub fn crash_process_same_boot(&self) {
        let mut inner = self.inner.lock();
        inner.writer_active = false;
        inner.active_readers.clear();
        inner.pinned_txnid = None;
    }

    pub fn pinned_txnid(&self) -> Option<u64> {
        self.inner.lock().pinned_txnid
    }

    pub fn clear_durable_pin_for_test(&self) {
        self.inner.lock().pinned_txnid = None;
    }

    /// Simulates silent storage rollback to an earlier durable snapshot (for corruption tests).
    pub fn simulate_corrupt_rollback(&self) {
        let mut inner = self.inner.lock();
        let empty = Arc::new(KvSnapshot::empty());
        let empty_meta = SimMeta { txnid: 0, root_page: 2, roots_sha256: empty.roots_sha256(), torn: false };
        inner.disk_pages.clear();
        inner.cache_pages.clear();
        inner.disk_pages.insert(2, SimPage::Valid(empty));
        inner.disk_metas = [empty_meta, empty_meta];
        inner.cache_metas = [empty_meta, empty_meta];
        inner.freelist.clear();
    }

    /// Corrupts an entry in-place without incrementing `txnid` (for same-txnid hash mismatch tests).
    pub fn simulate_silent_bitflip(&self, subdb_name: &str, key: &[u8]) {
        let mut inner = self.inner.lock();
        let Ok(meta) = inner.active_cache_meta() else {
            return;
        };
        let Ok(cur) = inner.read_page_visible(meta) else {
            return;
        };
        let mut snap = (*cur).clone();
        if let Some(&handle) = snap.by_name.get(subdb_name)
            && let Some(db) = snap.dbs.get_mut(&handle)
            && let Ok(parsed) = SimKey::from_slice(db.flags, key)
            && let Some(val) = db.entries.get_mut(&parsed)
        {
            if let Some(first) = val.first_mut() {
                *first ^= 0xFF;
            } else {
                val.push(0xFF);
            }
        }
        let new_hash = snap.roots_sha256();
        let slot = StoreInner::pick_active_slot(&inner.cache_metas);
        inner.cache_pages.insert(meta.root_page, SimPage::Valid(Arc::new(snap)));
        inner.cache_metas[slot].roots_sha256 = new_hash;
        if inner.disk_metas[slot].txnid == meta.txnid {
            inner.disk_metas[slot].roots_sha256 = new_hash;
        }
    }

    /// Returns the `txnid` currently persisted on the active durable disk meta page.
    pub fn durable_txnid(&self) -> u64 {
        self.inner.lock().active_disk_meta().map_or(0, |m| m.txnid)
    }

    fn apply_peer_commit_locked(inner: &mut StoreInner) {
        let Ok(active) = inner.active_cache_meta() else {
            return;
        };
        let Ok(cur) = inner.read_page_visible(active) else {
            return;
        };
        let mut next = (*cur).clone();
        next.txnid = next.txnid.saturating_add(1);
        next.dirty = false;
        let new_page = inner.alloc_page(next.txnid);
        if active.txnid > 0 {
            inner.freelist.push(FreedPage {
                freed_at_txnid: next.txnid,
                owner_txnid: active.txnid,
                page_id: active.root_page,
                bytes: (inner.config.page_size as u64).max(cur.approx_bytes as u64),
            });
        }
        let new_meta =
            SimMeta { txnid: next.txnid, root_page: new_page, roots_sha256: next.roots_sha256(), torn: false };
        inner.cache_pages.insert(new_page, SimPage::Valid(Arc::new(next)));
        inner.cache_metas[(new_meta.txnid & 1) as usize] = new_meta;
    }
}

impl Default for SimKvStore {
    fn default() -> Self {
        Self::new(SimKvConfig::default())
    }
}

pub struct SimRoTxn {
    inner: Arc<Mutex<StoreInner>>,
    snapshot: Result<Arc<KvSnapshot>, StorageError>,
    txnid: u64,
    // Field drop order: drop reader slot before releasing L2 `MapGate::read_arc()`.
    _map_guard: OrderedArcReadGuard<()>,
}

impl Drop for SimRoTxn {
    fn drop(&mut self) {
        let mut inner = self.inner.lock();
        if let Some(count) = inner.active_readers.get_mut(&self.txnid) {
            if *count <= 1 {
                inner.active_readers.remove(&self.txnid);
            } else {
                *count -= 1;
            }
        }
    }
}

pub struct SimRwTxn {
    inner: Arc<Mutex<StoreInner>>,
    /// Stack of CoW working snapshots; index 0 is the root write txn, indices 1.. are nested savepoints.
    stack: Vec<KvSnapshot>,
    finished: bool,
    map_guard: Option<OrderedArcReadGuard<()>>,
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

fn read_open_subdb_existing(
    snap: &KvSnapshot,
    name: &str,
    flags: DbFlags,
) -> Result<Option<SubDbHandle>, StorageError> {
    validate_subdb_name(name)?;
    let Some(&handle) = snap.by_name.get(name) else {
        return Ok(None);
    };
    let existing = snap.dbs.get(&handle).expect("valid handle");
    if existing.flags != flags {
        return Err(StorageError::InvalidState(format!("sub-DB '{name}' opened read-only with mismatched flags")));
    }
    Ok(Some(handle))
}

impl SimRoTxn {
    fn snap(&self) -> Result<&KvSnapshot, StorageError> {
        match &self.snapshot {
            Ok(s) => Ok(s),
            Err(StorageError::Corrupted(msg)) => Err(StorageError::Corrupted(msg.clone())),
            Err(err) => Err(StorageError::Corrupted(err.to_string())),
        }
    }
}

impl KvRead for SimRoTxn {
    type Cursor<'a>
        = SimCursor<'a>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        read_get(self.snap()?, db, key)
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        read_cursor(self.snap()?, db)
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        read_entries(self.snap()?, db)
    }

    fn txnid(&self) -> u64 {
        self.txnid
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        read_open_subdb_existing(self.snap()?, name, flags)
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        let sub = self.snap()?.dbs.get(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        Ok(sub.flags.integer_key)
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

impl KvRead for SimRwTxn {
    type Cursor<'a>
        = SimCursor<'a>
    where
        Self: 'a;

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
        self.top().txnid.saturating_add(1)
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        read_open_subdb_existing(self.top(), name, flags)
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        let sub = self.top().dbs.get(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        Ok(sub.flags.integer_key)
    }
}

impl KvWrite for SimRwTxn {
    type MapReadGuard = OrderedArcReadGuard<()>;

    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        validate_subdb_name(name)?;
        let depth = self.savepoint_depth();
        let snap = self.top_mut();
        if let Some(&handle) = snap.by_name.get(name) {
            let existing = snap.dbs.get(&handle).expect("by_name points to valid db");
            if existing.flags != flags {
                return Err(StorageError::InvalidState(format!("sub-DB '{name}' reopened with mismatched flags")));
            }
            return Ok(handle);
        }
        if depth != 0 {
            return Err(StorageError::InvalidState(
                "creating a new sub-DB inside a nested savepoint is forbidden; open at root write txn".into(),
            ));
        }
        let handle = SubDbHandle::from_raw(snap.next_handle);
        snap.next_handle += 1;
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
        let old_bytes = sub.entries.get(&parsed).map_or(0, |old| key.len() + old.len());
        let new_bytes = key.len() + val.len();
        let projected = snap.approx_bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
        if projected > map_size {
            return Err(StorageError::MapFull { map_size });
        }
        sub.entries.insert(parsed, val.to_vec());
        snap.approx_bytes = projected;
        snap.dirty = true;
        Ok(())
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        let map_size = self.inner.lock().config.map_size;
        let snap = self.top_mut();
        let sub = snap.dbs.get_mut(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        let parsed = SimKey::from_slice(sub.flags, key)?;
        if sub.entries.contains_key(&parsed) {
            return Ok(false);
        }
        let projected = snap.approx_bytes.saturating_add(key.len() + val.len());
        if projected > map_size {
            return Err(StorageError::MapFull { map_size });
        }
        sub.entries.insert(parsed, val.to_vec());
        snap.approx_bytes = projected;
        snap.dirty = true;
        Ok(true)
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        let snap = self.top_mut();
        let sub = snap.dbs.get_mut(&db).ok_or(StorageError::InvalidSubDb { handle: db.raw() })?;
        let parsed = SimKey::from_slice(sub.flags, key)?;
        match sub.entries.remove(&parsed) {
            Some(old) => {
                snap.approx_bytes = snap.approx_bytes.saturating_sub(key.len() + old.len());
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

    fn commit_raw(mut self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError> {
        let depth = self.savepoint_depth();
        if depth != 0 {
            return Err(StorageError::SavepointMismatch { expected: 0, actual: depth });
        }
        let mut final_snap = self.stack.pop().expect("root snapshot");
        let was_dirty = final_snap.dirty;
        if was_dirty {
            final_snap.txnid = final_snap.txnid.saturating_add(1);
            final_snap.dirty = false;
        }
        let receipt = CommitReceipt { txnid: final_snap.txnid, roots_sha256: final_snap.roots_sha256() };
        let mut inner = self.inner.lock();
        if inner.fail_next_commit_corrupted > 0 {
            inner.fail_next_commit_corrupted -= 1;
            inner.writer_active = false;
            self.finished = true;
            return Err(StorageError::Corrupted("injected commit corruption".into()));
        }
        if inner.fail_next_commit_io > 0 {
            inner.fail_next_commit_io -= 1;
            inner.writer_active = false;
            self.finished = true;
            return Err(StorageError::Io(std::io::Error::other("injected commit io failure")));
        }
        if was_dirty {
            let prev_meta = inner.active_cache_meta()?;
            let prev_bytes = inner
                .read_page_visible(prev_meta)
                .map_or(inner.config.page_size as u64, |s| (inner.config.page_size as u64).max(s.approx_bytes as u64));
            let new_page = inner.alloc_page(final_snap.txnid);
            if prev_meta.txnid > 0 {
                inner.freelist.push(FreedPage {
                    freed_at_txnid: final_snap.txnid,
                    owner_txnid: prev_meta.txnid,
                    page_id: prev_meta.root_page,
                    bytes: prev_bytes,
                });
            }
            let new_meta = SimMeta {
                txnid: final_snap.txnid,
                root_page: new_page,
                roots_sha256: receipt.roots_sha256,
                torn: false,
            };
            inner.cache_pages.insert(new_page, SimPage::Valid(Arc::new(final_snap)));
            inner.cache_metas[(new_meta.txnid & 1) as usize] = new_meta;
        }
        inner.writer_active = false;
        self.finished = true;
        let map_guard = self.map_guard.take().expect("map_guard live until commit or Drop");
        Ok((receipt, map_guard))
    }

    fn abort(mut self) {
        if !self.finished {
            self.inner.lock().writer_active = false;
            self.finished = true;
        }
    }
}

impl Drop for SimRwTxn {
    fn drop(&mut self) {
        if !self.finished {
            self.inner.lock().writer_active = false;
            self.finished = true;
        }
    }
}

impl KvStore for SimKvStore {
    type RoTxn<'a> = SimRoTxn;
    type DirectRoTxn<'a> = SimRoTxn;
    type RwTxn<'a> = SimRwTxn;
    type OwnedRwTxn = SimRwTxn;
    type MapReadGuard = OrderedArcReadGuard<()>;
    type MapWriteGuard<'a> = OrderedWriteGuard<'a, ()>;
    type DurablePinToken<'a> = SimStagedPin<'a>;

    fn lock_map_read(&self) -> Self::MapReadGuard {
        self.map_gate.read_arc()
    }

    fn lock_map_write(&self) -> Self::MapWriteGuard<'_> {
        self.map_gate.write()
    }

    /// Begins a read-only MVCC snapshot transaction while acquiring L2 `MapGate::read_arc()`
    /// (exact lock-hierarchy parity with `LmdbStore::begin_read()`).
    fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError> {
        let map_guard = self.map_gate.read_arc();
        if take_fault_u32(&self.fail_next_read_map_resized) {
            return Err(StorageError::MapResized);
        }
        let mut inner = self.inner.lock();
        let meta = inner.active_cache_meta()?;
        let snapshot = inner.read_page_visible(meta);
        *inner.active_readers.entry(meta.txnid).or_insert(0) += 1;
        Ok(SimRoTxn { inner: Arc::clone(&self.inner), snapshot, txnid: meta.txnid, _map_guard: map_guard })
    }

    fn with_read<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>,
    {
        let ro = self.begin_read()?;
        f(&ro)
    }

    fn begin_write(&self, map_guard: Self::MapReadGuard) -> Result<Self::RwTxn<'_>, StorageError> {
        self.begin_write_owned(map_guard)
    }

    fn begin_write_owned(&self, map_guard: Self::MapReadGuard) -> Result<Self::OwnedRwTxn, StorageError> {
        let mut inner = self.inner.lock();
        if inner.writer_active {
            return Err(StorageError::InvalidState("concurrent write transaction already active".into()));
        }
        let meta = inner.active_cache_meta()?;
        let cur = inner.read_page_visible(meta)?;
        inner.writer_active = true;
        let mut root = (*cur).clone();
        root.dirty = false;
        Ok(SimRwTxn { inner: Arc::clone(&self.inner), stack: vec![root], finished: false, map_guard: Some(map_guard) })
    }

    fn open_subdb_ro(
        &self,
        txn: &Self::RoTxn<'_>,
        name: &str,
        flags: DbFlags,
    ) -> Result<Option<SubDbHandle>, StorageError> {
        txn.open_subdb_existing(name, flags)
    }

    fn sync(&self, _map_guard: &Self::MapReadGuard) -> Result<(), StorageError> {
        self.sync_impl()
    }

    fn sync_under_write(&self, _map_guard: &Self::MapWriteGuard<'_>) -> Result<(), StorageError> {
        self.sync_under_write_calls.fetch_add(1, AtomicOrdering::AcqRel);
        self.sync_impl()
    }

    fn prepare_durable_pin<'a>(
        &'a self,
        _map_guard: &'a Self::MapReadGuard,
    ) -> Result<Self::DurablePinToken<'a>, StorageError> {
        self.prepare_durable_pin_impl()
    }

    fn prepare_durable_pin_under_write<'a>(
        &'a self,
        _map_guard: &'a Self::MapWriteGuard<'_>,
    ) -> Result<Self::DurablePinToken<'a>, StorageError> {
        self.prepare_durable_pin_impl()
    }

    fn pin_txnid(token: &Self::DurablePinToken<'_>) -> u64 {
        token.txnid
    }

    fn install_durable_pin<'a>(&'a self, token: Self::DurablePinToken<'a>) {
        self.inner.lock().pinned_txnid = Some(token.txnid);
    }

    fn lock_scope_id(&self) -> LockScopeId {
        self.inner.lock().lock_scope
    }

    fn last_txnid(&self) -> Result<u64, StorageError> {
        Ok(self.inner.lock().active_cache_meta()?.txnid)
    }

    fn roots_sha256(&self) -> Result<[u8; 32], StorageError> {
        Ok(self.inner.lock().active_cache_meta()?.roots_sha256)
    }

    fn active_receipt(&self) -> Result<CommitReceipt, StorageError> {
        Ok(self.active_receipt_with_meta()?.0)
    }

    fn active_receipt_with_meta(&self) -> Result<(CommitReceipt, Option<SealedMeta>), StorageError> {
        let mut inner = self.inner.lock();
        if take_fault_u32(&self.peer_commit_on_next_receipt) {
            Self::apply_peer_commit_locked(&mut inner);
        }
        let meta = inner.active_cache_meta()?;
        let page_size = inner.config.page_size as u32;
        Ok((CommitReceipt { txnid: meta.txnid, roots_sha256: meta.roots_sha256 }, Some(meta.encode_sealed(page_size))))
    }

    fn rollback_to_sealed_meta(
        &self,
        _map_guard: &Self::MapWriteGuard<'_>,
        slot: &SyncSlot,
    ) -> Result<(), StorageError> {
        let Some(ref sealed) = slot.sealed_meta else {
            return Err(StorageError::Corrupted("SimKvStore rollback missing sealed_meta".into()));
        };
        let Some(meta) = SimMeta::decode_sealed(sealed) else {
            return Err(StorageError::Corrupted("SimKvStore rollback malformed sealed_meta".into()));
        };
        let mut inner = self.inner.lock();
        // Verify the sealed root page is intact on disk (not overwritten by unpinned freelist reuse).
        match inner.disk_pages.get(&meta.root_page) {
            Some(SimPage::Valid(snap)) if snap.txnid == meta.txnid && snap.roots_sha256() == meta.roots_sha256 => {}
            Some(SimPage::Valid(snap)) => {
                return Err(StorageError::Corrupted(format!(
                    "sealed root page {} was overwritten on disk (expected txnid {}, found {})",
                    meta.root_page, meta.txnid, snap.txnid
                )));
            }
            Some(SimPage::Torn) => {
                return Err(StorageError::Corrupted(format!("sealed root page {} is torn on disk", meta.root_page)));
            }
            None => {
                return Err(StorageError::Corrupted(format!("sealed root page {} is missing on disk", meta.root_page)));
            }
        }
        inner.disk_metas = [meta, meta];
        inner.cache_metas = [meta, meta];
        inner.cache_pages.clear();
        inner.freelist.clear();
        Ok(())
    }

    fn freelist_bytes_for_backpressure(&self, _map_guard: &Self::MapReadGuard) -> Result<(u64, u64), StorageError> {
        let inner = self.inner.lock();
        Ok((inner.retained_freelist_bytes(), inner.approx_file_bytes()))
    }

    fn map_size(&self) -> usize {
        self.inner.lock().config.map_size
    }

    fn grow_map_locked(
        &self,
        map_guard: &Self::MapWriteGuard<'_>,
        min_size: Option<usize>,
        pin_after: bool,
    ) -> Result<usize, StorageError> {
        if take_fault_u32(&self.fail_next_grow_io) {
            return Err(StorageError::ReadersFull);
        }
        let new_size = {
            let mut inner = self.inner.lock();
            inner.pinned_txnid = None;
            let target = min_size.unwrap_or_else(|| inner.config.map_size.saturating_mul(2));
            inner.config.map_size = inner.config.map_size.max(target);
            inner.config.map_size
        };
        if pin_after {
            let tok = self.prepare_durable_pin_under_write(map_guard)?;
            self.install_durable_pin(tok);
        }
        Ok(new_size)
    }

    fn adopt_resized_map_locked(
        &self,
        map_guard: &Self::MapWriteGuard<'_>,
        pin_after: bool,
    ) -> Result<usize, StorageError> {
        if take_fault_u32(&self.fail_next_grow_io) {
            return Err(StorageError::ReadersFull);
        }
        let size = {
            let mut inner = self.inner.lock();
            inner.pinned_txnid = None;
            if take_fault_u32(&self.peer_commit_on_next_adopt) {
                Self::apply_peer_commit_locked(&mut inner);
            }
            inner.config.map_size
        };
        if pin_after {
            let tok = self.prepare_durable_pin_under_write(map_guard)?;
            self.install_durable_pin(tok);
        }
        Ok(size)
    }

    fn page_size(&self) -> usize {
        self.inner.lock().config.page_size
    }
}

fn take_fault_u32(counter: &AtomicU32) -> bool {
    #[cfg(not(any(loom, shuttle)))]
    return counter.try_update(AtomicOrdering::AcqRel, AtomicOrdering::Acquire, |n| n.checked_sub(1)).is_ok();
    #[cfg(any(loom, shuttle))]
    counter.fetch_update(AtomicOrdering::AcqRel, AtomicOrdering::Acquire, |n| n.checked_sub(1)).is_ok()
}

impl SimKvStore {
    fn sync_impl(&self) -> Result<(), StorageError> {
        if take_fault_u32(&self.fail_next_sync) {
            return Err(StorageError::DurabilityFailed("injected sim store sync failure".into()));
        }
        let mut inner = self.inner.lock();
        let dirty_pages = std::mem::take(&mut inner.cache_pages);
        for (pg, p) in dirty_pages {
            inner.disk_pages.insert(pg, p);
        }
        inner.disk_metas = inner.cache_metas;
        self.sync_calls.fetch_add(1, AtomicOrdering::AcqRel);
        Ok(())
    }

    fn prepare_durable_pin_impl(&self) -> Result<SimStagedPin<'_>, StorageError> {
        if take_fault_u32(&self.fail_next_pin_map_resized) {
            return Err(StorageError::MapResized);
        }
        if take_fault_u32(&self.fail_next_pin) {
            return Err(StorageError::ReadersFull);
        }
        let mut inner = self.inner.lock();
        if take_fault_u32(&self.peer_commit_on_next_pin) {
            Self::apply_peer_commit_locked(&mut inner);
        }
        let txnid = inner.active_cache_meta()?.txnid;
        Ok(SimStagedPin { txnid, _marker: PhantomData })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use elmdb_storage::{BootId, DbFlags, DurabilityGate, DurabilityMode, StorageError};

    use super::{SimKvConfig, SimKvStore};
    use crate::SimVfs;

    #[test]
    fn commit_fault_injections_decrement_and_recover_cleanly() {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([1; 16]));
        let (gate, _) =
            DurabilityGate::open(store.clone(), vfs, Path::new("/sim-kv-faults"), DurabilityMode::Unsafe).unwrap();

        let mut w = gate.begin_write().unwrap();
        let db = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
        w.commit().unwrap();

        store.inject_commit_io_failures(1);
        let mut w2 = gate.begin_write().unwrap();
        w2.put(db, b"a", b"1").unwrap();
        assert!(matches!(w2.commit(), Err(StorageError::Io(_))));

        store.inject_commit_corruption_failures(1);
        let mut w3 = gate.begin_write().unwrap();
        w3.put(db, b"a", b"2").unwrap();
        assert!(matches!(w3.commit(), Err(StorageError::Corrupted(_))));

        let mut w4 = gate.begin_write().unwrap();
        w4.put(db, b"b", b"2").unwrap();
        assert!(w4.commit().is_ok());

        let ro = gate.begin_read().unwrap();
        assert!(elmdb_storage::KvRead::is_read_only(&ro));
    }

    #[test]
    fn sim_kv_pick_active_meta_tiebreak_and_peer_commit_freelist_and_bitflip_boundaries() {
        use elmdb_storage::KvStore;

        use super::{SimMeta, StoreInner};
        let m0 = SimMeta { txnid: 5, root_page: 2, roots_sha256: [0x11; 32], torn: false };
        let m1 = SimMeta { txnid: 5, root_page: 3, roots_sha256: [0x22; 32], torn: false };
        let m2 = SimMeta { txnid: 6, root_page: 4, roots_sha256: [0x33; 32], torn: false };
        assert_eq!(StoreInner::pick_active_slot(&[m0, m1]), 0);
        assert_eq!(StoreInner::pick_active_slot(&[m0, m2]), 1);
        assert_eq!(StoreInner::pick_active_slot(&[m2, m0]), 0);
        let picked = StoreInner::pick_active_meta(&[m0, m1]).unwrap();
        assert_eq!(picked.root_page, 2, "equal txnid tie-break must pick slot 0 (strict >)");

        // Peer commit on txnid == 0 must NOT enqueue txnid 0 into freelist, whereas peer commit on txnid > 0 MUST.
        let store = SimKvStore::default();
        {
            let mut inner = store.inner.lock();
            SimKvStore::apply_peer_commit_locked(&mut inner);
            assert!(inner.freelist.is_empty(), "peer commit from txnid 0 must not push txnid 0 into freelist");
            SimKvStore::apply_peer_commit_locked(&mut inner);
            assert_eq!(
                inner.freelist.len(),
                1,
                "peer commit from txnid > 0 must push previous root page into freelist"
            );
        }

        // `simulate_silent_bitflip` on an unsynced commit must NOT corrupt synced `disk_metas`!
        let s2 = SimKvStore::default();
        let (g2, _) = DurabilityGate::open(
            s2.clone(),
            SimVfs::new(BootId([2; 16])),
            Path::new("/sim-kv-bitflip"),
            DurabilityMode::Grouped,
        )
        .unwrap();
        let db = {
            let mut rw = g2.begin_write().unwrap();
            let db = rw.open_subdb("kv", DbFlags::DEFAULT).unwrap();
            rw.put(db, b"k", b"v1").unwrap();
            rw.commit().unwrap();
            g2.sync().unwrap();
            db
        };
        let disk_hash_before = s2.active_receipt().unwrap().roots_sha256;
        {
            let mut rw2 = g2.begin_write().unwrap();
            rw2.put(db, b"k", b"v2").unwrap();
            rw2.commit().unwrap();
            let mut rw3 = g2.begin_write().unwrap();
            rw3.put(db, b"k", b"v3").unwrap();
            rw3.commit().unwrap();
        }
        s2.simulate_silent_bitflip("kv", b"k");
        s2.crash_power_loss();
        assert_eq!(s2.active_receipt().unwrap().roots_sha256, disk_hash_before);

        // `approx_file_bytes` reports >= 2 * page_size (kills replace with 0/1).
        let mg = s2.lock_map_read();
        let (_, file_bytes) = s2.freelist_bytes_for_backpressure(&mg).unwrap();
        assert!(file_bytes >= 8192, "expected approx_file_bytes >= 8192, got {file_bytes}");
        drop(mg);

        // `rollback_to_sealed_meta` verifies BOTH `snap.txnid == meta.txnid` AND `snap.roots_sha256() == meta.roots_sha256`
        // when `meta.root_page` exists as `SimPage::Valid(snap)` in `disk_pages`!
        let synced_meta = s2.inner.lock().active_disk_meta().unwrap();
        let bad_roots_meta = SimMeta { roots_sha256: [0xEE; 32], ..synced_meta };
        let bad_txnid_meta = SimMeta { txnid: synced_meta.txnid + 7, ..synced_meta };
        let wg = s2.lock_map_write();
        let mk_slot = |meta: SimMeta| elmdb_storage::SyncSlot {
            seq: 9,
            txnid: meta.txnid,
            boot_id: BootId([2; 16]),
            roots_sha256: meta.roots_sha256,
            sealed_meta: Some(meta.encode_sealed(4096)),
        };
        assert!(
            matches!(s2.rollback_to_sealed_meta(&wg, &mk_slot(bad_roots_meta)), Err(StorageError::Corrupted(_))),
            "same txnid with mismatched roots_sha256 must be rejected"
        );
        assert!(
            matches!(s2.rollback_to_sealed_meta(&wg, &mk_slot(bad_txnid_meta)), Err(StorageError::Corrupted(_))),
            "same roots_sha256 with mismatched txnid must be rejected"
        );
        drop(wg);
    }

    #[test]
    fn stage2a_drop_subdb_reclaims_approx_bytes_and_validates_name() {
        use elmdb_storage::KvRead;

        // Exact `map_size = 100` bytes: putting a 10-byte key + 50-byte value consumes 60 bytes;
        // dropping that sub-DB must reclaim exactly `10 + 50 = 60` bytes (killing `+ -> -` and `+ -> *`)
        // so a second 60-byte entry fits without hitting `MapFull`, while a 101-byte entry still fails.
        let store = SimKvStore::new(SimKvConfig { map_size: 100, ..SimKvConfig::default() });
        let (gate, _) = DurabilityGate::open(
            store,
            SimVfs::new(BootId([3; 16])),
            Path::new("/sim-drop-subdb"),
            DurabilityMode::Unsafe,
        )
        .unwrap();
        {
            let mut rw = gate.begin_write().unwrap();
            // Invalid sub-DB names must be rejected by `validate_subdb_name`.
            assert!(matches!(rw.drop_subdb(""), Err(StorageError::BadValSize { len: 0 })));
            assert!(matches!(rw.drop_subdb("bad\0name"), Err(StorageError::InvalidState(_))));
            // Missing sub-DB returns `Ok(false)`.
            assert!(!rw.drop_subdb("idx/1/0").unwrap());

            let h1 = rw.open_subdb("idx/1/0", DbFlags::DEFAULT).unwrap();
            rw.put(h1, &[b'k'; 10], &[b'v'; 50]).unwrap();
            // Without dropping, a second 60-byte entry exceeds `map_size = 100` (`60 + 60 > 100`).
            assert!(matches!(rw.put(h1, &[b'm'; 10], &[b'w'; 50]), Err(StorageError::MapFull { .. })));
            // Dropping `idx/1/0` returns `Ok(true)` and reclaims exactly 60 bytes (leaving 0 used).
            assert!(rw.drop_subdb("idx/1/0").unwrap());
            assert!(!rw.drop_subdb("idx/1/0").unwrap());

            // Now a 90-byte entry fits (0 + 90 <= 100), proving at least 50 bytes were reclaimed,
            // AND a 15-byte entry on top exceeds 100 (90 + 15 = 105 > 100), proving exact arithmetic.
            let h2 = rw.open_subdb("idx/1/1", DbFlags::DEFAULT).unwrap();
            rw.put(h2, &[b'a'; 10], &[b'b'; 80]).unwrap();
            assert!(matches!(rw.put(h2, &[b'c'; 5], &[b'd'; 10]), Err(StorageError::MapFull { .. })));
            // Dropping `idx/1/1` with 10+80=90 bytes leaves 0 bytes; then 40+40=80 bytes fits,
            // whereas `+ -> -` (reclaiming 0 via saturating_sub) would fail to fit 80 bytes!
            assert!(rw.drop_subdb("idx/1/1").unwrap());
            let h3 = rw.open_subdb("idx/1/2", DbFlags::DEFAULT).unwrap();
            rw.put(h3, &[b'e'; 40], &[b'f'; 40]).unwrap();
            // Putting 21 more bytes fails (`80 + 21 > 100`), killing `+ -> *` (which would saturate to 0
            // after an earlier partial drop of a 2-key DB). Let's explicitly test a 2-key partial drop too:
            let h4 = rw.open_subdb("idx/2/0", DbFlags::DEFAULT).unwrap();
            rw.put(h4, &[b'g'; 5], &[b'h'; 5]).unwrap(); // total = 90
            assert!(rw.drop_subdb("idx/2/0").unwrap()); // reclaims 5 + 5 = 10 (NOT 5 * 5 = 25!), so total = 80
            // 20 more bytes fits (80 + 20 = 100), 21 more bytes fails (80 + 21 = 101 > 100)!
            // With `+ -> *`, dropping `idx/2/0` would have reclaimed 25 bytes (leaving 65), so 21 would succeed!
            assert!(matches!(rw.put(h3, &[b'x'; 1], &[b'y'; 20]), Err(StorageError::MapFull { .. })));
            rw.put(h3, &[b'x'; 1], &[b'y'; 19]).unwrap();
            rw.commit().unwrap();
        }
        let ro = gate.begin_read().unwrap();
        assert!(ro.open_subdb_existing("idx/1/0", DbFlags::DEFAULT).unwrap().is_none());
        assert!(ro.open_subdb_existing("idx/1/1", DbFlags::DEFAULT).unwrap().is_none());
        assert!(ro.open_subdb_existing("idx/2/0", DbFlags::DEFAULT).unwrap().is_none());
        assert!(ro.open_subdb_existing("idx/1/2", DbFlags::DEFAULT).unwrap().is_some());
    }
}
