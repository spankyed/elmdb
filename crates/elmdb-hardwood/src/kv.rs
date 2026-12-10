//! `elmdb_storage::{KvRead, KvMut, KvCursor}` adapter over `hardwood::Snap` and `hardwood::Tx` (`82f2845`).
//!
//! Enables `elmdb-engine`, `elmdb-projections`, `elmdb-vec`, and `elmdb-query` to execute
//! directly against `HardwoodStore` with zero LMDB `DurabilityGate` / `MapGate` / `SubDbPool`,
//! transparent `DbFlags::INTEGER_KEY` numeric ordering (`ne <-> be`), O(log N) `Snap::count_in`,
//! native `Tx::delete_range`, RAII transactional `SubDbRegistry` rollback, and adaptive-prefetch
//! bidirectional cursors.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ops::Bound;

use elmdb_storage::locks::sync::RwLock;
use elmdb_storage::{DbFlags, KvBytes, KvCursor, KvEntry, KvMut, KvRead, StorageError, SubDbHandle};
use hardwood::{Commit, Row, Seq, Snap, Tx};

use crate::error::HardwoodError;
use crate::layout::{PRIMARY_TREES, seq_to_u64, validate_tree_name};
use crate::replace::register_dynamic_trees_tx;
use crate::store::HardwoodStore;

/// Initial prefetch on `seek_ge` / direction reversal (minimizes wasted rows on single-step seeks
/// such as `ValueIndexChunkCursor::advance_main_key` and `seek_ge` + `prev()`).
const CURSOR_INITIAL_PREFETCH: usize = 2;
/// Initial prefetch on explicit full-scan entrypoints (`first()` / `last()`).
const CURSOR_SCAN_START_PREFETCH: usize = 16;
/// Maximum prefetch chunk size reached via geometric ramp (`2 -> 8 -> 32 -> 64`) on sequential scans.
const CURSOR_MAX_PREFETCH: usize = 64;

#[derive(Debug, Clone)]
struct SubDbEntry {
    tree: Vec<u8>,
    flags: DbFlags,
}

/// Pure `(name <-> SubDbHandle, DbFlags)` table for a `HardwoodStore` handle.
///
/// Never acts as an existence cache (`open_subdb_existing` always verifies live existence in
/// `hardwood` via `made()` / `count()`), supports transactional checkpoint/rollback via
/// [`RegistryRollbackGuard`], and tombstones all prior-epoch handle slots on replacement so stale
/// `SubDbHandle`s fail closed with `StorageError::InvalidSubDb` instead of silently operating with
/// stale flags or resurrecting dropped trees.
#[derive(Debug, Default)]
pub struct SubDbRegistry {
    by_name: HashMap<String, SubDbHandle>,
    entries: Vec<Option<SubDbEntry>>,
}

impl SubDbRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot mark for transactional rollback (`write_kv` / `with_unit`).
    pub(crate) fn checkpoint(&self) -> usize {
        self.entries.len()
    }

    /// Rolls back all handles allocated after `mark` (e.g., on aborted `write_kv`, rolled-back
    /// `with_unit` savepoint, or panic unwind).
    pub(crate) fn rollback_to(&mut self, mark: usize) {
        if mark >= self.entries.len() {
            return;
        }
        for entry in self.entries.drain(mark..).flatten() {
            if let Ok(name) = std::str::from_utf8(&entry.tree) {
                self.by_name.remove(name);
            }
        }
    }

    /// Tombstones all existing handle slots and clears name bindings after a replacement / clear /
    /// reset / adopt so trees in the new epoch must be reopened cleanly and any stale pre-reset
    /// `SubDbHandle` fails closed with `StorageError::InvalidSubDb`.
    pub(crate) fn reset_on_replacement(&mut self) {
        self.by_name.clear();
        self.entries.fill(None);
    }

    /// Validates `name` and checks flag consistency against any already-registered handle without
    /// mutating the registry.
    fn check_flags(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        validate_tree_name(name.as_bytes()).map_err(StorageError::from)?;
        let Some(&handle) = self.by_name.get(name) else {
            return Ok(None);
        };
        let Some(entry) = self.entries.get(handle.raw() as usize).and_then(Option::as_ref) else {
            return Ok(None);
        };
        if entry.flags != flags {
            return Err(StorageError::InvalidState(format!(
                "sub-DB '{name}' reopened with mismatched integer_key flag (existing={}, requested={})",
                entry.flags.integer_key, flags.integer_key
            )));
        }
        Ok(Some(handle))
    }

    /// Registers `name` with `flags` or returns its existing handle (failing on mismatched flags).
    pub fn register(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        if let Some(existing) = self.check_flags(name, flags)? {
            return Ok(existing);
        }
        let raw = u32::try_from(self.entries.len())
            .map_err(|_| StorageError::InvalidState("sub-DB registry exceeded u32::MAX entries".to_owned()))?;
        let handle = SubDbHandle::from_raw(raw);
        self.entries.push(Some(SubDbEntry { tree: name.as_bytes().to_vec(), flags }));
        self.by_name.insert(name.to_owned(), handle);
        Ok(handle)
    }

    /// Resolves `handle` to `(tree_name, flags)`, returning `InvalidSubDb` for unknown or
    /// post-replacement tombstoned handles.
    pub(crate) fn resolve(&self, handle: SubDbHandle) -> Result<(Vec<u8>, DbFlags), StorageError> {
        let entry = self
            .entries
            .get(handle.raw() as usize)
            .and_then(Option::as_ref)
            .ok_or(StorageError::InvalidSubDb { handle: handle.raw() })?;
        Ok((entry.tree.clone(), entry.flags))
    }

    /// Borrows `(&tree_name, flags)` without cloning the tree name bytes.
    pub(crate) fn resolve_ref(&self, handle: SubDbHandle) -> Result<(&[u8], DbFlags), StorageError> {
        let entry = self
            .entries
            .get(handle.raw() as usize)
            .and_then(Option::as_ref)
            .ok_or(StorageError::InvalidSubDb { handle: handle.raw() })?;
        Ok((entry.tree.as_slice(), entry.flags))
    }
}

/// RAII rollback guard ensuring uncommitted `SubDbRegistry` allocations are undone on `Err` or panic.
struct RegistryRollbackGuard<'a> {
    registry: &'a RwLock<SubDbRegistry>,
    mark: usize,
    committed: bool,
}

impl<'a> RegistryRollbackGuard<'a> {
    fn new(registry: &'a RwLock<SubDbRegistry>) -> Self {
        let mark = registry.read().unwrap_or_else(|e| e.into_inner()).checkpoint();
        Self { registry, mark, committed: false }
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for RegistryRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.registry.write().unwrap_or_else(|e| e.into_inner()).rollback_to(self.mark);
        }
    }
}

pub(crate) fn encode_key<'a>(flags: DbFlags, key: &'a [u8]) -> Result<Cow<'a, [u8]>, StorageError> {
    if !flags.integer_key {
        return Ok(Cow::Borrowed(key));
    }
    let arr: [u8; 8] = key.try_into().map_err(|_| StorageError::BadValSize { len: key.len() })?;
    let val = u64::from_ne_bytes(arr);
    Ok(Cow::Owned(val.to_be_bytes().to_vec()))
}

fn decode_key(flags: DbFlags, key: Vec<u8>) -> Result<Vec<u8>, StorageError> {
    if !flags.integer_key {
        return Ok(key);
    }
    let arr: [u8; 8] = key
        .as_slice()
        .try_into()
        .map_err(|_| StorageError::Corrupted(format!("corrupt INTEGER_KEY length {} in hardwood tree", key.len())))?;
    let val = u64::from_be_bytes(arr);
    Ok(val.to_ne_bytes().to_vec())
}

fn encode_bound(flags: DbFlags, bound: Bound<&[u8]>) -> Result<Bound<Vec<u8>>, StorageError> {
    Ok(match bound {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(k) => Bound::Included(encode_key(flags, k)?.into_owned()),
        Bound::Excluded(k) => Bound::Excluded(encode_key(flags, k)?.into_owned()),
    })
}

#[derive(Debug, Clone)]
enum CursorPos {
    Unpositioned,
    Positioned(Vec<u8>),
    Bof,
    Eof,
}

pub(crate) mod sealed {
    use std::ops::Bound;

    use elmdb_storage::StorageError;
    use hardwood::Row;

    pub trait HardwoodAccess {
        fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError>;
        fn hw_scan(
            &self,
            tree: &[u8],
            range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
            reverse: bool,
            limit: usize,
        ) -> Result<Vec<Row>, StorageError>;
    }
}

pub(crate) use sealed::HardwoodAccess;

/// Adaptive-prefetch bidirectional `KvCursor` backed by `HardwoodSnapTxn` or `HardwoodWriteTxn`.
///
/// - Starts `seek_ge` with a 2-row prefetch and ramps geometrically (`2 -> 8 -> 32 -> 64`) on
///   consecutive same-direction steps, avoiding 64x–128x read amplification on single-step seeks
///   and `seek_ge` + `prev()` reverse probes while preserving full-scan throughput.
/// - Releases the internal `RefCell` borrow between every call so callers can hold multiple live
///   cursors and invoke `txn.get(...)` freely inside cursor loops.
pub struct HardwoodCursor<'a, A> {
    access: &'a A,
    tree: Vec<u8>,
    flags: DbFlags,
    pos: CursorPos,
    fwd_buf: VecDeque<Row>,
    rev_buf: VecDeque<Row>,
    fwd_prefetch: usize,
    rev_prefetch: usize,
}

#[allow(private_bounds)]
impl<'a, A: HardwoodAccess> HardwoodCursor<'a, A> {
    pub(crate) fn new(access: &'a A, tree: Vec<u8>, flags: DbFlags) -> Self {
        Self {
            access,
            tree,
            flags,
            pos: CursorPos::Unpositioned,
            fwd_buf: VecDeque::new(),
            rev_buf: VecDeque::new(),
            fwd_prefetch: CURSOR_INITIAL_PREFETCH,
            rev_prefetch: CURSOR_INITIAL_PREFETCH,
        }
    }

    fn clear_bufs(&mut self) {
        self.fwd_buf.clear();
        self.rev_buf.clear();
    }

    fn finish_row(&mut self, (raw_k, v): Row) -> Result<KvEntry<'a>, StorageError> {
        let user_k = decode_key(self.flags, raw_k.clone())?;
        self.pos = CursorPos::Positioned(raw_k);
        Ok((Cow::Owned(user_k), Cow::Owned(v)))
    }
}

#[allow(private_bounds)]
impl<'a, A: HardwoodAccess> KvCursor<'a> for HardwoodCursor<'a, A> {
    fn first(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
        self.clear_bufs();
        self.fwd_prefetch = CURSOR_MAX_PREFETCH;
        self.rev_prefetch = CURSOR_INITIAL_PREFETCH;
        let range = (Bound::Unbounded, Bound::Unbounded);
        let rows = self.access.hw_scan(&self.tree, &range, false, CURSOR_SCAN_START_PREFETCH)?;
        self.fwd_buf = rows.into();
        match self.fwd_buf.pop_front() {
            Some(row) => Ok(Some(self.finish_row(row)?)),
            None => {
                self.pos = CursorPos::Eof;
                Ok(None)
            }
        }
    }

    fn last(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
        self.clear_bufs();
        self.rev_prefetch = CURSOR_MAX_PREFETCH;
        self.fwd_prefetch = CURSOR_INITIAL_PREFETCH;
        let range = (Bound::Unbounded, Bound::Unbounded);
        let rows = self.access.hw_scan(&self.tree, &range, true, CURSOR_SCAN_START_PREFETCH)?;
        self.rev_buf = rows.into();
        match self.rev_buf.pop_front() {
            Some(row) => Ok(Some(self.finish_row(row)?)),
            None => {
                self.pos = CursorPos::Bof;
                Ok(None)
            }
        }
    }

    fn seek_ge(&mut self, key: &[u8]) -> Result<Option<KvEntry<'a>>, StorageError> {
        // Validate key length BEFORE mutating cursor buffers so invalid keys leave cursor untouched.
        let enc = encode_key(self.flags, key)?.into_owned();
        self.clear_bufs();
        self.fwd_prefetch = CURSOR_INITIAL_PREFETCH * 4;
        self.rev_prefetch = CURSOR_INITIAL_PREFETCH;
        let range = (Bound::Included(enc), Bound::Unbounded);
        let rows = self.access.hw_scan(&self.tree, &range, false, CURSOR_INITIAL_PREFETCH)?;
        self.fwd_buf = rows.into();
        match self.fwd_buf.pop_front() {
            Some(row) => Ok(Some(self.finish_row(row)?)),
            None => {
                self.pos = CursorPos::Eof;
                Ok(None)
            }
        }
    }

    fn seek_exact(&mut self, key: &[u8]) -> Result<Option<KvBytes<'a>>, StorageError> {
        // Validate key length BEFORE mutating cursor buffers so invalid keys leave cursor untouched.
        let enc = encode_key(self.flags, key)?.into_owned();
        self.clear_bufs();
        self.fwd_prefetch = CURSOR_INITIAL_PREFETCH;
        self.rev_prefetch = CURSOR_INITIAL_PREFETCH;
        match self.access.hw_get(&self.tree, &enc)? {
            Some(v) => {
                self.pos = CursorPos::Positioned(enc);
                Ok(Some(Cow::Owned(v)))
            }
            None => {
                self.pos = CursorPos::Unpositioned;
                Ok(None)
            }
        }
    }

    fn next(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
        self.rev_buf.clear();
        self.rev_prefetch = CURSOR_INITIAL_PREFETCH;
        match self.pos.clone() {
            CursorPos::Unpositioned | CursorPos::Bof => self.first(),
            CursorPos::Eof => Ok(None),
            CursorPos::Positioned(cur_k) => {
                if let Some(row) = self.fwd_buf.pop_front() {
                    return Ok(Some(self.finish_row(row)?));
                }
                let limit = self.fwd_prefetch;
                self.fwd_prefetch = (self.fwd_prefetch.saturating_mul(4)).min(CURSOR_MAX_PREFETCH);
                let range = (Bound::Excluded(cur_k), Bound::Unbounded);
                let rows = self.access.hw_scan(&self.tree, &range, false, limit)?;
                self.fwd_buf = rows.into();
                match self.fwd_buf.pop_front() {
                    Some(row) => Ok(Some(self.finish_row(row)?)),
                    None => {
                        self.pos = CursorPos::Eof;
                        Ok(None)
                    }
                }
            }
        }
    }

    fn prev(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
        self.fwd_buf.clear();
        self.fwd_prefetch = CURSOR_INITIAL_PREFETCH;
        match self.pos.clone() {
            CursorPos::Unpositioned | CursorPos::Eof => self.last(),
            CursorPos::Bof => Ok(None),
            CursorPos::Positioned(cur_k) => {
                if let Some(row) = self.rev_buf.pop_front() {
                    return Ok(Some(self.finish_row(row)?));
                }
                let limit = self.rev_prefetch;
                self.rev_prefetch = (self.rev_prefetch.saturating_mul(4)).min(CURSOR_MAX_PREFETCH);
                let range = (Bound::Unbounded, Bound::Excluded(cur_k));
                let rows = self.access.hw_scan(&self.tree, &range, true, limit)?;
                self.rev_buf = rows.into();
                match self.rev_buf.pop_front() {
                    Some(row) => Ok(Some(self.finish_row(row)?)),
                    None => {
                        self.pos = CursorPos::Bof;
                        Ok(None)
                    }
                }
            }
        }
    }
}

/// Internal object-safe bridge erasing `Snap`'s outer lifetime so `HardwoodSnapTxn<'s>` has a
/// single lifetime parameter (compatible with `KvStore::DirectRoTxn<'a>` HRTB with zero `unsafe`).
trait SnapBridge {
    fn get(&mut self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, hardwood::Error>;
    fn scan(
        &mut self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, hardwood::Error>;
    fn count(&mut self, tree: &[u8]) -> Result<u64, hardwood::Error>;
    fn count_in(&mut self, tree: &[u8], range: &(Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Result<u64, hardwood::Error>;
    fn rank(&mut self, tree: &[u8], key: &[u8]) -> Result<u64, hardwood::Error>;
    fn select(&mut self, tree: &[u8], n: u64) -> Result<Option<Row>, hardwood::Error>;
    fn made(&mut self, tree: &[u8]) -> Result<Option<Seq>, hardwood::Error>;
}

impl SnapBridge for Snap<'_> {
    fn get(&mut self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, hardwood::Error> {
        Snap::get(self, tree, key)
    }
    fn scan(
        &mut self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, hardwood::Error> {
        Snap::scan(self, tree, range, reverse, limit)
    }
    fn count(&mut self, tree: &[u8]) -> Result<u64, hardwood::Error> {
        Snap::count(self, tree)
    }
    fn count_in(&mut self, tree: &[u8], range: &(Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Result<u64, hardwood::Error> {
        Snap::count_in(self, tree, range)
    }
    fn rank(&mut self, tree: &[u8], key: &[u8]) -> Result<u64, hardwood::Error> {
        Snap::rank(self, tree, key)
    }
    fn select(&mut self, tree: &[u8], n: u64) -> Result<Option<Row>, hardwood::Error> {
        Snap::select(self, tree, n)
    }
    fn made(&mut self, tree: &[u8]) -> Result<Option<Seq>, hardwood::Error> {
        Snap::made(self, tree)
    }
}

/// Read-only `KvRead` view over an active `hardwood::Snap<'_>`.
pub struct HardwoodSnapTxn<'s> {
    snap: RefCell<&'s mut (dyn SnapBridge + 's)>,
    registry: &'s RwLock<SubDbRegistry>,
    /// `hardwood` snapshot `Seq` encoded as `u64` (pinned to the exact snapshot via `Snap::seq()`).
    txnid: u64,
}

impl<'s> HardwoodSnapTxn<'s> {
    pub fn new<'r: 's>(snap: &'s mut Snap<'r>, registry: &'s RwLock<SubDbRegistry>, seq: Seq) -> Self {
        Self { snap: RefCell::new(snap), registry, txnid: seq_to_u64(seq) }
    }
}

impl HardwoodAccess for HardwoodSnapTxn<'_> {
    fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        crate::op_counts::record_hw_get(tree);
        self.snap.borrow_mut().get(tree, key).map_err(|e| StorageError::from(HardwoodError::from(e)))
    }

    fn hw_scan(
        &self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, StorageError> {
        let rows = self
            .snap
            .borrow_mut()
            .scan(tree, range, reverse, limit)
            .map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        crate::op_counts::record_hw_scan(rows.len());
        Ok(rows)
    }
}

impl KvRead for HardwoodSnapTxn<'_> {
    type Cursor<'a>
        = HardwoodCursor<'a, Self>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let enc = encode_key(flags, key)?;
        Ok(self.hw_get(tree, &enc)?.map(Cow::Owned))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let (tree, flags) = self.registry.read().unwrap_or_else(|e| e.into_inner()).resolve(db)?;
        Ok(HardwoodCursor::new(self, tree, flags))
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, _) = reg.resolve_ref(db)?;
        crate::op_counts::record_hw_count();
        self.snap.borrow_mut().count(tree).map_err(|e| StorageError::from(HardwoodError::from(e)))
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let range = (encode_bound(flags, start)?, encode_bound(flags, end)?);
        crate::op_counts::record_hw_count();
        let n =
            self.snap.borrow_mut().count_in(tree, &range).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        Ok(Some(n))
    }

    fn rank(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<u64>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let enc = encode_key(flags, key)?;
        crate::op_counts::record_hw_count();
        let r = self.snap.borrow_mut().rank(tree, &enc).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        Ok(Some(r))
    }

    fn select(&self, db: SubDbHandle, n: u64) -> Result<Option<Option<KvEntry<'_>>>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        crate::op_counts::record_hw_count();
        let row = self.snap.borrow_mut().select(tree, n).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        match row {
            Some((k, v)) => {
                let user_k = decode_key(flags, k)?;
                Ok(Some(Some((Cow::Owned(user_k), Cow::Owned(v)))))
            }
            None => Ok(Some(None)),
        }
    }

    fn txnid(&self) -> u64 {
        self.txnid
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        Ok(self.registry.read().unwrap_or_else(|e| e.into_inner()).resolve_ref(db)?.1.integer_key)
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        validate_tree_name(name.as_bytes()).map_err(StorageError::from)?;
        // Always check live existence in `hardwood` first — SubDbRegistry never fabricates existence.
        let exists = {
            let mut snap = self.snap.borrow_mut();
            let made = snap.made(name.as_bytes()).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
            if made.is_some() {
                true
            } else {
                snap.count(name.as_bytes()).map_err(|e| StorageError::from(HardwoodError::from(e)))? > 0
            }
        };
        if !exists {
            return Ok(None);
        }
        Ok(Some(self.registry.write().unwrap_or_else(|e| e.into_inner()).register(name, flags)?))
    }
}

/// Read-write `KvRead + KvMut` view over an active `hardwood::Tx<'_>`.
pub struct HardwoodWriteTxn<'t, 'w> {
    tx: RefCell<&'t mut Tx<'w>>,
    registry: &'t RwLock<SubDbRegistry>,
    txnid: u64,
}

impl<'t, 'w> HardwoodWriteTxn<'t, 'w> {
    pub fn new(tx: &'t mut Tx<'w>, registry: &'t RwLock<SubDbRegistry>) -> Result<Self, HardwoodError> {
        let next = crate::store::tx_commit_seq(tx)?;
        Ok(Self { tx: RefCell::new(tx), registry, txnid: seq_to_u64(next) })
    }

    pub(crate) fn with_txnid(tx: &'t mut Tx<'w>, registry: &'t RwLock<SubDbRegistry>, txnid: u64) -> Self {
        Self { tx: RefCell::new(tx), registry, txnid }
    }

    /// Executes `f` inside a native `hardwood::Tx::unit` savepoint, rolling back both `hardwood`
    /// mutations and any `SubDbRegistry` allocations on `Err` or panic.
    pub fn with_unit<T, E>(&mut self, f: impl FnOnce(&mut HardwoodWriteTxn<'_, '_>) -> Result<T, E>) -> Result<T, E>
    where
        E: From<HardwoodError>,
    {
        let registry = self.registry;
        let txnid = self.txnid;
        let guard = RegistryRollbackGuard::new(registry);
        let inner_tx = self.tx.get_mut();
        let res = inner_tx
            .unit(|sub_tx| {
                let mut child = HardwoodWriteTxn { tx: RefCell::new(sub_tx), registry, txnid };
                f(&mut child).map_err(UnitErrAdapter)
            })
            .map_err(|e| e.0);
        if res.is_ok() {
            guard.commit();
        }
        res
    }

    /// Marks this write transaction as a maintenance commit (`Tx::maintains()`).
    pub fn mark_maintains(&mut self) -> Result<(), HardwoodError> {
        self.tx.get_mut().maintains()?;
        Ok(())
    }
}

struct UnitErrAdapter<E>(E);

impl<E: From<HardwoodError>> From<hardwood::Error> for UnitErrAdapter<E> {
    fn from(err: hardwood::Error) -> Self {
        Self(E::from(HardwoodError::from(err)))
    }
}

impl HardwoodAccess for HardwoodWriteTxn<'_, '_> {
    fn hw_get(&self, tree: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        crate::op_counts::record_hw_get(tree);
        self.tx.borrow_mut().get(tree, key).map_err(|e| StorageError::from(HardwoodError::from(e)))
    }

    fn hw_scan(
        &self,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        limit: usize,
    ) -> Result<Vec<Row>, StorageError> {
        let rows = self
            .tx
            .borrow_mut()
            .scan(tree, range, reverse, limit)
            .map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        crate::op_counts::record_hw_scan(rows.len());
        Ok(rows)
    }
}

impl KvRead for HardwoodWriteTxn<'_, '_> {
    type Cursor<'a>
        = HardwoodCursor<'a, Self>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let enc = encode_key(flags, key)?;
        Ok(self.hw_get(tree, &enc)?.map(Cow::Owned))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let (tree, flags) = self.registry.read().unwrap_or_else(|e| e.into_inner()).resolve(db)?;
        Ok(HardwoodCursor::new(self, tree, flags))
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, _) = reg.resolve_ref(db)?;
        crate::op_counts::record_hw_count();
        self.tx.borrow_mut().count(tree).map_err(|e| StorageError::from(HardwoodError::from(e)))
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let range = (encode_bound(flags, start)?, encode_bound(flags, end)?);
        crate::op_counts::record_hw_count();
        let n = self.tx.borrow_mut().count_in(tree, &range).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        Ok(Some(n))
    }

    fn rank(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<u64>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let enc = encode_key(flags, key)?;
        crate::op_counts::record_hw_count();
        let r = self.tx.borrow_mut().rank(tree, &enc).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        Ok(Some(r))
    }

    fn select(&self, db: SubDbHandle, n: u64) -> Result<Option<Option<KvEntry<'_>>>, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        crate::op_counts::record_hw_count();
        let row = self.tx.borrow_mut().select(tree, n).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        match row {
            Some((k, v)) => {
                let user_k = decode_key(flags, k)?;
                Ok(Some(Some((Cow::Owned(user_k), Cow::Owned(v)))))
            }
            None => Ok(Some(None)),
        }
    }

    fn txnid(&self) -> u64 {
        self.txnid
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        Ok(self.registry.read().unwrap_or_else(|e| e.into_inner()).resolve_ref(db)?.1.integer_key)
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        validate_tree_name(name.as_bytes()).map_err(StorageError::from)?;
        // Always check live existence in `hardwood` first — never return a dropped or rolled-back tree.
        let exists = {
            let mut tx = self.tx.borrow_mut();
            let made = tx.made(name.as_bytes()).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
            if made.is_some() {
                true
            } else {
                tx.count(name.as_bytes()).map_err(|e| StorageError::from(HardwoodError::from(e)))? > 0
            }
        };
        if !exists {
            return Ok(None);
        }
        Ok(Some(self.registry.write().unwrap_or_else(|e| e.into_inner()).register(name, flags)?))
    }
}

impl KvMut for HardwoodWriteTxn<'_, '_> {
    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        // Validate name and flag compatibility BEFORE mutating hardwood or registry.
        let _ = self.registry.read().unwrap_or_else(|e| e.into_inner()).check_flags(name, flags)?;

        let tx = self.tx.get_mut();
        // Wrap empty-tree materialization + dynamic manifest registration in an atomic unit so a
        // mid-way failure never leaves an untracked materialized tree if the caller catches Err.
        tx.unit(|sub_tx| -> Result<(), UnitErrAdapter<HardwoodError>> {
            if sub_tx.made(name.as_bytes())?.is_none() {
                let empty = sub_tx.load().seal()?;
                sub_tx.plant(name.as_bytes(), &empty)?;
            }
            if !PRIMARY_TREES.contains(&name.as_bytes()) {
                register_dynamic_trees_tx(sub_tx, &[name.as_bytes()]).map_err(UnitErrAdapter)?;
            }
            Ok(())
        })
        .map_err(|e| StorageError::from(e.0))?;
        self.registry.write().unwrap_or_else(|e| e.into_inner()).register(name, flags)
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let enc = encode_key(flags, key)?;
        self.tx.get_mut().put(tree, &enc, val).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        Ok(())
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let enc = encode_key(flags, key)?;
        let tx = self.tx.get_mut();
        if tx.get(tree, &enc).map_err(|e| StorageError::from(HardwoodError::from(e)))?.is_some() {
            return Ok(false);
        }
        tx.put(tree, &enc, val).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        Ok(true)
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let enc = encode_key(flags, key)?;
        self.tx.get_mut().delete(tree, &enc).map_err(|e| StorageError::from(HardwoodError::from(e)))
    }

    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, _) = reg.resolve_ref(db)?;
        // O(1) zero-page-read range clear in hardwood that preserves the tree's `made()` catalog entry
        // (matching LMDB `mdb_drop(..., 0)` semantics).
        let all = (Bound::Unbounded, Bound::Unbounded);
        let _ = self.tx.get_mut().delete_range(tree, &all).map_err(|e| StorageError::from(HardwoodError::from(e)))?;
        Ok(())
    }

    fn delete_range(&mut self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, StorageError> {
        let reg = self.registry.read().unwrap_or_else(|e| e.into_inner());
        let (tree, flags) = reg.resolve_ref(db)?;
        let range = (encode_bound(flags, start)?, encode_bound(flags, end)?);
        self.tx.get_mut().delete_range(tree, &range).map_err(|e| StorageError::from(HardwoodError::from(e)))
    }
}

impl HardwoodStore {
    /// Runs a `KvRead` closure directly over a `hardwood` snapshot using this store's sub-DB registry.
    pub fn read_kv<T, E>(&self, f: impl FnOnce(&HardwoodSnapTxn<'_>) -> Result<T, E>) -> Result<(T, Seq), E>
    where
        E: From<HardwoodError>,
    {
        self.read(|snap| {
            let snap_seq = snap.seq().map_err(|e| E::from(HardwoodError::from(e)))?;
            let txn = HardwoodSnapTxn::new(snap, self.registry(), snap_seq);
            f(&txn)
        })
    }

    /// Runs a `KvRead + KvMut` closure directly inside a `replacement_epoch`-fenced `hardwood` write.
    ///
    /// Any sub-DB registrations made inside `f` are automatically rolled back if the write fails or
    /// aborts.
    pub fn write_kv<T, E>(
        &self,
        f: impl FnOnce(&mut HardwoodWriteTxn<'_, '_>) -> Result<T, E>,
    ) -> Result<(T, Commit), E>
    where
        E: From<HardwoodError>,
    {
        let guard = RegistryRollbackGuard::new(self.registry());
        let res = self.write(|tx| {
            let mut txn = HardwoodWriteTxn::new(tx, self.registry()).map_err(E::from)?;
            f(&mut txn)
        });
        if res.is_ok() {
            guard.commit();
        }
        res
    }
}
