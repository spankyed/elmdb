use std::borrow::Cow;
use std::ffi::CString;
use std::marker::PhantomData;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use elmdb_storage::{
    CommitReceipt, DbFlags, KvBytes, KvCursor, KvRead, KvWrite, OrderedArcReadGuard, StorageError, SubDbHandle,
};
use lmdb_master_sys as ffi;

use crate::cursor::{LmdbCursor, mdb_val_to_slice};
use crate::env::{LmdbEnvInner, LmdbMapReadGuard, LmdbStore};
use crate::error::map_mdb_err;

const _: () = assert!(std::mem::size_of::<usize>() == 8, "MDB_INTEGERKEY requires 64-bit usize == 8 bytes");

/// Read-only MVCC LMDB transaction with zero-copy borrows.
///
/// Field drop order ensures `mdb_txn_abort` runs in `Drop::drop` BEFORE `_map_guard` releases L2 `MapGate`.
pub struct LmdbRoTxn<'env> {
    txn: NonNull<ffi::MDB_txn>,
    _map_guard: OrderedArcReadGuard<()>,
    inner: Arc<LmdbEnvInner>,
    _env: PhantomData<&'env LmdbStore>,
}

impl<'env> LmdbRoTxn<'env> {
    pub(crate) fn begin(store: &'env LmdbStore) -> Result<Self, StorageError> {
        let inner = Arc::clone(store.inner());
        let env_guard = inner.lock_env_read()?;
        let txn = inner.begin_raw_ro_txn_locked()?;
        let map_guard = env_guard.into_map_guard();
        Ok(Self { txn, _map_guard: map_guard, inner, _env: PhantomData })
    }

    #[cfg(any(windows, test))]
    #[inline]
    pub(crate) fn raw(&self) -> *mut ffi::MDB_txn {
        self.txn.as_ptr()
    }
}

impl Drop for LmdbRoTxn<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.txn` is owned exclusively by `LmdbRoTxn` and never invokes `mdb_dbi_open`,
        // so `mdb_txn_abort` cleanly releases only the reader slot.
        unsafe {
            ffi::mdb_txn_abort(self.txn.as_ptr());
        }
    }
}

impl KvRead for LmdbRoTxn<'_> {
    type Cursor<'a>
        = LmdbCursor<'a>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        raw_get(&self.inner, self.txn.as_ptr(), db, key).map(|opt| opt.map(Cow::Borrowed))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        raw_cursor(&self.inner, self.txn.as_ptr(), db)
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        raw_entries(&self.inner, self.txn.as_ptr(), db)
    }

    fn txnid(&self) -> u64 {
        // SAFETY: `self.txn` is a live `MDB_txn` owned exclusively by `self`.
        unsafe { ffi::mdb_txn_id(self.txn.as_ptr()) as u64 }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn freelist_pages(&self) -> Result<u64, StorageError> {
        count_freelist_pages_raw(self.txn.as_ptr(), self.inner.current_map_size(), self.inner.max_dbs)
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        open_subdb_existing_raw(&self.inner, self.txn.as_ptr(), &[], name, flags)
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        Ok(lookup_flags(&self.inner, db)?.integer_key)
    }
}

/// Scans LMDB's built-in `FREE_DBI` (DBI 0) inside a live `MDB_txn` and sums all freed page counts.
pub(crate) fn count_freelist_pages_raw(
    raw_txn: *mut ffi::MDB_txn,
    map_size: usize,
    max_dbs: u32,
) -> Result<u64, StorageError> {
    // LMDB `FREE_DBI` is always DBI 0 with `MDB_INTEGERKEY` txnid keys and `MDB_IDL` values
    // whose first native `usize` word is the count of freed page numbers for that transaction.
    // SAFETY: Caller passes a live `MDB_txn`, and DBI `0` (`FREE_DBI`) is always open in LMDB.
    let mut cur = unsafe { LmdbCursor::open(raw_txn, 0, DbFlags::INTEGER_KEY, map_size, max_dbs)? };
    let word = std::mem::size_of::<usize>();
    let mut pages = 0u64;
    let mut step = cur.first()?;
    while let Some((_, val)) = step {
        if let Some(head) = val.get(..word) {
            let mut arr = [0u8; std::mem::size_of::<usize>()];
            arr.copy_from_slice(head);
            pages = pages.saturating_add(usize::from_ne_bytes(arr) as u64);
        }
        step = cur.next()?;
    }
    Ok(pages)
}

/// Exclusive read-write LMDB transaction supporting native LIFO nested savepoints
/// without `transmute` to `'static`.
///
/// Field drop order ensures:
/// 1. `Drop::drop` aborts all `MDB_txn` handles and decrements `active_rw_txns`,
/// 2. `_macos_writer_lock` releases `writer.lock` `flock` strictly AFTER LMDB releases `me_wmutex`,
/// 3. `map_guard` releases L2 `MapGate`,
/// 4. `inner` drops the `Arc<LmdbEnvInner>` last (matching `LmdbRoTxn`).
pub struct LmdbRwTxn<'env> {
    /// Index 0 is the root `MDB_txn`; indices `1..` are active nested savepoint child txns.
    /// Every operation targets `*stack.last().unwrap()`.
    stack: Vec<NonNull<ffi::MDB_txn>>,
    /// Parallel stack tracking whether each transaction depth has dirtied LMDB pages.
    /// Used at `commit_raw` to distinguish dirty commits (txnid = `mdb_txn_id(root)`) from
    /// LMDB's empty-commit shortcut (txnid = `mdb_txn_id(root) - 1`) without calling
    /// `mdb_env_info` after `mdb_txn_commit` (which would race cross-process writers).
    dirty_stack: Vec<bool>,
    /// Newly created sub-DB handles staged until root `commit_raw` succeeds, preventing
    /// aborted transactions from polluting the shared environment DBI cache.
    pending_dbis: Vec<(String, ffi::MDB_dbi, DbFlags)>,
    /// Whether this transaction currently holds an `inner.active_rw_txns` count.
    counted_active_rw: bool,
    /// On macOS, holds kernel-released `flock(LOCK_EX)` on `writer.lock` for the full write txn
    /// so `SIGKILL` mid-write releases the lock and lets the next writer reset LMDB's POSIX semaphore.
    #[cfg(target_os = "macos")]
    macos_writer_lock: Option<std::fs::File>,
    /// L2 `MapGate` read guard proving the env mmap cannot be unmapped while this txn is live.
    map_guard: Option<LmdbMapReadGuard>,
    inner: Arc<LmdbEnvInner>,
    _env: PhantomData<&'env LmdbStore>,
}

impl<'env> LmdbRwTxn<'env> {
    pub(crate) fn begin(store: &'env LmdbStore, map_guard: LmdbMapReadGuard) -> Result<Self, StorageError> {
        Self::begin_from_inner(Arc::clone(store.inner()), map_guard)
    }

    pub(crate) fn begin_owned(
        store: &LmdbStore,
        map_guard: LmdbMapReadGuard,
    ) -> Result<LmdbRwTxn<'static>, StorageError> {
        LmdbRwTxn::<'static>::begin_from_inner(Arc::clone(store.inner()), map_guard)
    }

    fn begin_from_inner(inner: Arc<LmdbEnvInner>, map_guard: LmdbMapReadGuard) -> Result<Self, StorageError> {
        inner.assert_map_guard(&map_guard)?;
        inner.check_map_ok()?;
        if inner.config.read_only {
            return Err(StorageError::ReadOnly);
        }
        // Briefly acquire L4 `dbis.write()` (valid L2 -> L3 -> L4 order) to wait for any in-flight
        // `ensure_subdbs_open()` and mark `active_rw_txns` before releasing L4 so readers are never
        // blocked while waiting on LMDB's writer lock in `mdb_txn_begin(..., 0)`.
        {
            let _dbi_guard = inner.dbis.write();
            inner.active_rw_txns.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(target_os = "macos")]
        let macos_writer_lock = match crate::env::acquire_macos_writer_flock_and_recover(&inner) {
            Ok(lock) => Some(lock),
            Err(err) => {
                inner.active_rw_txns.fetch_sub(1, Ordering::Release);
                return Err(err);
            }
        };
        let mut raw: *mut ffi::MDB_txn = ptr::null_mut();
        // SAFETY: `inner.env_ptr()` is open and protected by L2 `map_guard`; `parent = null` opens a root RW txn.
        let rc = unsafe { ffi::mdb_txn_begin(inner.env_ptr(), ptr::null_mut(), 0, &mut raw) };
        if rc != ffi::MDB_SUCCESS {
            inner.active_rw_txns.fetch_sub(1, Ordering::Release);
            return Err(map_mdb_err(rc, inner.current_map_size(), inner.max_dbs));
        }
        let Some(txn) = NonNull::new(raw) else {
            inner.active_rw_txns.fetch_sub(1, Ordering::Release);
            return Err(StorageError::InvalidState("null write MDB_txn".into()));
        };
        Ok(Self {
            stack: vec![txn],
            dirty_stack: vec![false],
            pending_dbis: Vec::new(),
            counted_active_rw: true,
            #[cfg(target_os = "macos")]
            macos_writer_lock,
            map_guard: Some(map_guard),
            inner,
            _env: PhantomData,
        })
    }

    fn active_raw(&self) -> *mut ffi::MDB_txn {
        self.stack.last().expect("write txn active").as_ptr()
    }

    fn lookup_flags(&self, db: SubDbHandle) -> Result<DbFlags, StorageError> {
        if let Some((_, _, flags)) = self.pending_dbis.iter().find(|(_, dbi, _)| *dbi == db.raw()) {
            return Ok(*flags);
        }
        lookup_flags(&self.inner, db)
    }
}

impl Drop for LmdbRwTxn<'_> {
    fn drop(&mut self) {
        // Abort nested savepoints strictly LIFO before aborting the root transaction.
        for txn in self.stack.drain(..).rev() {
            // SAFETY: Each `MDB_txn` in `stack` is live and aborted in strict child-before-parent order.
            unsafe {
                ffi::mdb_txn_abort(txn.as_ptr());
            }
        }
        if self.counted_active_rw {
            self.inner.active_rw_txns.fetch_sub(1, Ordering::Release);
            self.counted_active_rw = false;
        }
    }
}

impl KvRead for LmdbRwTxn<'_> {
    type Cursor<'a>
        = LmdbCursor<'a>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        let flags = self.lookup_flags(db)?;
        raw_get_with_flags(&self.inner, self.active_raw(), db, flags, key).map(|opt| opt.map(Cow::Borrowed))
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        let flags = self.lookup_flags(db)?;
        // SAFETY: `&self` guarantees `active_raw()` stays valid and unmutated for cursor lifetime.
        unsafe {
            LmdbCursor::open(self.active_raw(), db.raw(), flags, self.inner.current_map_size(), self.inner.max_dbs)
        }
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        let _ = self.lookup_flags(db)?;
        raw_entries_unchecked(&self.inner, self.active_raw(), db)
    }

    fn txnid(&self) -> u64 {
        // SAFETY: `active_raw()` is a live write `MDB_txn`.
        unsafe { ffi::mdb_txn_id(self.active_raw()) as u64 }
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        open_subdb_existing_raw(&self.inner, self.active_raw(), &self.pending_dbis, name, flags)
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        Ok(self.lookup_flags(db)?.integer_key)
    }
}

pub(crate) fn open_subdb_existing_raw(
    inner: &LmdbEnvInner,
    raw_txn: *mut ffi::MDB_txn,
    pending_dbis: &[(String, ffi::MDB_dbi, DbFlags)],
    name: &str,
    flags: DbFlags,
) -> Result<Option<SubDbHandle>, StorageError> {
    validate_subdb_name(name)?;
    if let Some((_, dbi, pending_flags)) = pending_dbis.iter().find(|(n, _, _)| n == name) {
        if *pending_flags != flags {
            return Err(StorageError::InvalidState(format!("sub-DB '{name}' opened read-only with mismatched flags")));
        }
        return Ok(Some(SubDbHandle::from_raw(*dbi)));
    }

    // Check exact MVCC visibility in `raw_txn`'s snapshot via `MAIN_DBI` before touching DBI handles.
    let mut k = ffi::MDB_val { mv_size: name.len(), mv_data: name.as_ptr() as *mut libc::c_void };
    let mut v = ffi::MDB_val { mv_size: 0, mv_data: ptr::null_mut() };
    // SAFETY: `raw_txn` and `inner.main_dbi()` are live; `k` points to readable UTF-8 bytes.
    let rc = unsafe { ffi::mdb_get(raw_txn, inner.main_dbi(), &mut k, &mut v) };
    match rc {
        ffi::MDB_SUCCESS => {}
        ffi::MDB_NOTFOUND => return Ok(None),
        other => return Err(map_mdb_err(other, inner.current_map_size(), inner.max_dbs)),
    }

    let cache = inner.dbis.read();
    if let Some(&(dbi, cached_flags)) = cache.by_name.get(name) {
        if cached_flags != flags {
            return Err(StorageError::InvalidState(format!("sub-DB '{name}' opened read-only with mismatched flags")));
        }
        return Ok(Some(SubDbHandle::from_raw(dbi)));
    }

    // Never call `mdb_dbi_open` on a side RO txn here: (1) it races with an active write txn's
    // `mdb_dbi_open`, and (2) `raw_txn`'s `mt_numdbs` table would lack the new handle (`EINVAL`).
    // Callers discovering a cross-process sub-DB must call `DurabilityGate::ensure_subdbs_open`
    // BEFORE beginning `raw_txn`.
    Err(StorageError::InvalidState(format!(
        "sub-DB '{name}' exists on disk but is not pre-opened in this environment; call ensure_subdbs_open() before beginning a transaction"
    )))
}

impl KvWrite for LmdbRwTxn<'_> {
    type MapReadGuard = LmdbMapReadGuard;

    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        validate_subdb_name(name)?;
        if let Some((_, dbi, pending_flags)) = self.pending_dbis.iter().find(|(n, _, _)| n == name) {
            if *pending_flags != flags {
                return Err(StorageError::InvalidState(format!("sub-DB '{name}' reopened with mismatched flags")));
            }
            return Ok(SubDbHandle::from_raw(*dbi));
        }
        if let Some(&(dbi, cached_flags)) = self.inner.dbis.read().by_name.get(name) {
            if cached_flags != flags {
                return Err(StorageError::InvalidState(format!("sub-DB '{name}' reopened with mismatched flags")));
            }
            return Ok(SubDbHandle::from_raw(dbi));
        }
        if self.savepoint_depth() != 0 {
            return Err(StorageError::InvalidState(
                "creating a new sub-DB inside a nested savepoint is forbidden; open at root write txn".into(),
            ));
        }

        let mut existed_k = ffi::MDB_val { mv_size: name.len(), mv_data: name.as_ptr() as *mut libc::c_void };
        let mut existed_v = ffi::MDB_val { mv_size: 0, mv_data: ptr::null_mut() };
        // SAFETY: `active_raw()` and `self.inner.main_dbi()` are live; `existed_k` points to readable UTF-8 bytes.
        let existed = unsafe { ffi::mdb_get(self.active_raw(), self.inner.main_dbi(), &mut existed_k, &mut existed_v) }
            == ffi::MDB_SUCCESS;

        let cname =
            CString::new(name).map_err(|_| StorageError::InvalidState("sub-DB name contains interior NUL".into()))?;
        let mut mdb_flags = ffi::MDB_CREATE;
        if flags.integer_key {
            mdb_flags |= ffi::MDB_INTEGERKEY;
        }
        let mut dbi: ffi::MDB_dbi = 0;
        // SAFETY: `active_raw()` is the serialized root write `MDB_txn`, `cname` is NUL-terminated.
        let rc = unsafe { ffi::mdb_dbi_open(self.active_raw(), cname.as_ptr(), mdb_flags, &mut dbi) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        if !existed {
            *self.dirty_stack.last_mut().expect("dirty stack") = true;
        }
        // Verify on-disk flags against caller's requested flags so reopening an existing
        // `MDB_INTEGERKEY` sub-DB with `DbFlags::DEFAULT` (or vice versa) never bypasses key validation.
        let mut actual_raw_flags: libc::c_uint = 0;
        // SAFETY: `active_raw()` and `dbi` are live.
        let rc = unsafe { ffi::mdb_dbi_flags(self.active_raw(), dbi, &mut actual_raw_flags) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        let actual_flags = DbFlags { integer_key: (actual_raw_flags & ffi::MDB_INTEGERKEY) != 0 };
        // Always stage the actual on-disk handle in `pending_dbis` so even if a direct caller
        // ignores the flag-mismatch error and commits, `inner.dbis` stays in sync with `env->me_dbs`.
        self.pending_dbis.push((name.to_owned(), dbi, actual_flags));
        if actual_flags != flags {
            return Err(StorageError::InvalidState(format!(
                "sub-DB '{name}' on-disk MDB_INTEGERKEY={} mismatches requested {}",
                actual_flags.integer_key, flags.integer_key
            )));
        }

        Ok(SubDbHandle::from_raw(dbi))
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        let flags = self.lookup_flags(db)?;
        let key = MdbKey::new(flags, key)?;
        let mut k = key.as_mdb_val();
        let mut v = to_mdb_val(val);
        // SAFETY: `active_raw()` is a live write `MDB_txn`; `key` outlives `k` and `v` has a valid non-null pointer.
        let rc = unsafe { ffi::mdb_put(self.active_raw(), db.raw(), &mut k, &mut v, 0) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        *self.dirty_stack.last_mut().expect("dirty stack") = true;
        Ok(())
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        let flags = self.lookup_flags(db)?;
        let key = MdbKey::new(flags, key)?;
        let mut k = key.as_mdb_val();
        let mut v = to_mdb_val(val);
        // SAFETY: `active_raw()` is a live write `MDB_txn`; `key` outlives `k`, `MDB_NOOVERWRITE` does not modify existing values.
        let rc = unsafe { ffi::mdb_put(self.active_raw(), db.raw(), &mut k, &mut v, ffi::MDB_NOOVERWRITE) };
        match rc {
            ffi::MDB_SUCCESS => {
                *self.dirty_stack.last_mut().expect("dirty stack") = true;
                Ok(true)
            }
            ffi::MDB_KEYEXIST => Ok(false),
            other => Err(map_mdb_err(other, self.inner.current_map_size(), self.inner.max_dbs)),
        }
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        let flags = self.lookup_flags(db)?;
        let key = MdbKey::new(flags, key)?;
        let mut k = key.as_mdb_val();
        // SAFETY: `active_raw()` is a live write `MDB_txn`; `key` outlives `k`, null data pointer deletes by key.
        let rc = unsafe { ffi::mdb_del(self.active_raw(), db.raw(), &mut k, ptr::null_mut()) };
        match rc {
            ffi::MDB_SUCCESS => {
                *self.dirty_stack.last_mut().expect("dirty stack") = true;
                Ok(true)
            }
            ffi::MDB_NOTFOUND => Ok(false),
            other => Err(map_mdb_err(other, self.inner.current_map_size(), self.inner.max_dbs)),
        }
    }

    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        let _ = self.lookup_flags(db)?;
        // SAFETY: `del = 0` empties the sub-DB without closing the `MDB_dbi` handle,
        // preserving MVCC safety for all concurrent read transactions.
        // Note: LMDB's `mdb_drop(..., 0)` unconditionally sets `MDB_TXN_DIRTY` even on empty DBs.
        let rc = unsafe { ffi::mdb_drop(self.active_raw(), db.raw(), 0) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        *self.dirty_stack.last_mut().expect("dirty stack") = true;
        Ok(())
    }

    fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
        let parent = self.active_raw();
        let mut child: *mut ffi::MDB_txn = ptr::null_mut();
        // SAFETY: `self.inner.env_ptr()` is open and `parent` is the currently active write `MDB_txn`.
        let rc = unsafe { ffi::mdb_txn_begin(self.inner.env_ptr(), parent, 0, &mut child) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        let child = NonNull::new(child).ok_or_else(|| StorageError::InvalidState("null child MDB_txn".into()))?;
        self.stack.push(child);
        self.dirty_stack.push(false);
        Ok(u32::try_from(self.stack.len() - 1).expect("savepoint depth fits u32"))
    }

    fn commit_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        let actual = self.savepoint_depth();
        if actual == 0 || depth != actual {
            return Err(StorageError::SavepointMismatch { expected: depth, actual });
        }
        let child = self.stack.pop().expect("child present");
        let child_dirty = self.dirty_stack.pop().expect("dirty stack");
        // SAFETY: `child` is the top-most live nested savepoint; `mdb_txn_commit` merges it into
        // its parent and frees `child` regardless of return code.
        let rc = unsafe { ffi::mdb_txn_commit(child.as_ptr()) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        if child_dirty {
            *self.dirty_stack.last_mut().expect("dirty stack") = true;
        }
        Ok(())
    }

    fn abort_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        let actual = self.savepoint_depth();
        if actual == 0 || depth != actual {
            return Err(StorageError::SavepointMismatch { expected: depth, actual });
        }
        let child = self.stack.pop().expect("child present");
        let _ = self.dirty_stack.pop();
        // SAFETY: `child` is the top-most live nested savepoint; `mdb_txn_abort` discards it.
        unsafe {
            ffi::mdb_txn_abort(child.as_ptr());
        }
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
        elmdb_storage::failure_point!(
            LMDB_TXN_COMMIT_MAP_FULL at self.inner.data_mdb.parent().unwrap_or(self.inner.data_mdb.as_path()),
            StorageError::MapFull { map_size: self.inner.current_map_size() }
        );
        elmdb_storage::failure_point!(
            LMDB_TXN_COMMIT at self.inner.data_mdb.parent().unwrap_or(self.inner.data_mdb.as_path()),
            StorageError::Io(std::io::Error::other("injected mdb_txn_commit failure"))
        );
        let root = self.stack.pop().expect("root txn present");
        let is_dirty = self.dirty_stack.pop().unwrap_or(true);
        // Capture `mdb_txn_id(root)` BEFORE `mdb_txn_commit` while this write transaction holds
        // LMDB's cross-process write mutex: `assigned_txnid` is guaranteed `prev_txnid + 1`, so
        // dirty commits land at `assigned_txnid` and LMDB's empty-commit shortcut stays at
        // `assigned_txnid - 1` — completely race-free under cross-process writers!
        // SAFETY: `root` is a live write `MDB_txn`.
        let assigned_txnid = unsafe { ffi::mdb_txn_id(root.as_ptr()) as u64 };
        let txnid = if is_dirty { assigned_txnid } else { assigned_txnid.saturating_sub(1) };

        if self.pending_dbis.is_empty() {
            // SAFETY: `root` is the sole remaining live `MDB_txn`; `mdb_txn_commit` consumes it.
            let rc = unsafe { ffi::mdb_txn_commit(root.as_ptr()) };
            if self.counted_active_rw {
                self.inner.active_rw_txns.fetch_sub(1, Ordering::Release);
                self.counted_active_rw = false;
            }
            if rc != ffi::MDB_SUCCESS {
                return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
            }
        } else {
            // Acquire L4 `dbi_publish_gate.write()` -> L5 `dbis.write()` *before* `mdb_txn_commit`
            // (strict L2 -> L3 -> L4 -> L5 order) so no concurrent `LmdbRoTxn::begin()` or `copy_compacted()`
            // can observe the newly committed `MAIN_DBI` snapshot with stale `env->me_numdbs`/`env->me_dbflags`
            // or miss the new handle in `dbis`!
            let _publish = self.inner.dbi_publish_gate.write();
            let mut cache = self.inner.dbis.write();
            // SAFETY: `root` is the sole remaining live `MDB_txn`; `mdb_txn_commit` consumes it.
            let rc = unsafe { ffi::mdb_txn_commit(root.as_ptr()) };
            if self.counted_active_rw {
                self.inner.active_rw_txns.fetch_sub(1, Ordering::Release);
                self.counted_active_rw = false;
            }
            if rc != ffi::MDB_SUCCESS {
                return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
            }
            for (name, dbi, flags) in self.pending_dbis.drain(..) {
                cache.by_name.insert(name, (dbi, flags));
                cache.insert_id(dbi, flags);
            }
        }
        #[cfg(target_os = "macos")]
        drop(self.macos_writer_lock.take());
        let map_guard = self.map_guard.take().expect("map_guard present until commit");
        Ok((CommitReceipt { txnid, roots_sha256: [0u8; 32] }, map_guard))
    }

    fn abort(self) {
        drop(self);
    }
}

pub(crate) fn validate_subdb_name(name: &str) -> Result<(), StorageError> {
    if name.is_empty() || name.len() > 511 {
        return Err(StorageError::BadValSize { len: name.len() });
    }
    if name.as_bytes().contains(&0) {
        return Err(StorageError::InvalidState("sub-DB name contains interior NUL".into()));
    }
    Ok(())
}

/// Validated, alignment-safe LMDB key wrapper.
///
/// For `MDB_INTEGERKEY` sub-DBs, LMDB's `mdb_cmp_cint` casts `mv_data` to `unsigned short *`
/// (requiring >= 2-byte alignment). Copying the validated 8-byte key into a stack-aligned `u64`
/// guarantees 8-byte alignment for every LMDB call (`get`, `put`, `del`, `cursor.seek_*`)
/// regardless of caller slice alignment.
pub(crate) enum MdbKey<'a> {
    Bytes(&'a [u8]),
    Int(u64),
}

impl<'a> MdbKey<'a> {
    pub(crate) fn new(flags: DbFlags, key: &'a [u8]) -> Result<Self, StorageError> {
        if flags.integer_key {
            // Fixed 8-byte native `u64` only: prevents LMDB `mdb_cmp_cint` OOB & unaligned reads.
            let bytes: [u8; 8] = key.try_into().map_err(|_| StorageError::BadValSize { len: key.len() })?;
            Ok(Self::Int(u64::from_ne_bytes(bytes)))
        } else if key.is_empty() || key.len() > 511 {
            Err(StorageError::BadValSize { len: key.len() })
        } else {
            Ok(Self::Bytes(key))
        }
    }

    #[inline]
    pub(crate) fn as_mdb_val(&self) -> ffi::MDB_val {
        match self {
            Self::Bytes(bytes) => to_mdb_val(bytes),
            Self::Int(val) => ffi::MDB_val {
                mv_size: std::mem::size_of::<u64>(),
                mv_data: (&raw const *val).cast_mut().cast::<libc::c_void>(),
            },
        }
    }
}

fn lookup_flags(inner: &LmdbEnvInner, db: SubDbHandle) -> Result<DbFlags, StorageError> {
    inner.dbis.read().get_flags(db.raw()).ok_or(StorageError::InvalidSubDb { handle: db.raw() })
}

fn to_mdb_val(bytes: &[u8]) -> ffi::MDB_val {
    // Always pass a non-null pointer (Rust empty slices carry an aligned dangling pointer)
    // because LMDB invokes `memcpy(dst, mv_data, 0)` on empty values, where NULL is C UB.
    ffi::MDB_val { mv_size: bytes.len(), mv_data: bytes.as_ptr() as *mut libc::c_void }
}

fn raw_get<'a>(
    inner: &LmdbEnvInner,
    txn: *mut ffi::MDB_txn,
    db: SubDbHandle,
    key: &[u8],
) -> Result<Option<&'a [u8]>, StorageError> {
    let flags = lookup_flags(inner, db)?;
    raw_get_with_flags(inner, txn, db, flags, key)
}

fn raw_get_with_flags<'a>(
    inner: &LmdbEnvInner,
    txn: *mut ffi::MDB_txn,
    db: SubDbHandle,
    flags: DbFlags,
    key: &[u8],
) -> Result<Option<&'a [u8]>, StorageError> {
    let key = MdbKey::new(flags, key)?;
    let mut k = key.as_mdb_val();
    let mut v = ffi::MDB_val { mv_size: 0, mv_data: ptr::null_mut() };
    // SAFETY: `txn` is live for the caller's borrow `'a`, `key` outlives `k`, and
    // `v` receives a pointer into LMDB's MVCC pages valid until `txn` mutates or ends.
    let rc = unsafe { ffi::mdb_get(txn, db.raw(), &mut k, &mut v) };
    match rc {
        ffi::MDB_SUCCESS => {
            // SAFETY: `mdb_get` succeeded and `v` stays valid for `'a`.
            Ok(Some(unsafe { mdb_val_to_slice(&v) }))
        }
        ffi::MDB_NOTFOUND => Ok(None),
        other => Err(map_mdb_err(other, inner.current_map_size(), inner.max_dbs)),
    }
}

fn raw_cursor<'a>(
    inner: &LmdbEnvInner,
    txn: *mut ffi::MDB_txn,
    db: SubDbHandle,
) -> Result<LmdbCursor<'a>, StorageError> {
    let flags = lookup_flags(inner, db)?;
    // SAFETY: Caller's `&'a self` borrow guarantees `txn` stays valid and unmutated for `'a`.
    unsafe { LmdbCursor::open(txn, db.raw(), flags, inner.current_map_size(), inner.max_dbs) }
}

fn raw_entries(inner: &LmdbEnvInner, txn: *mut ffi::MDB_txn, db: SubDbHandle) -> Result<u64, StorageError> {
    let _ = lookup_flags(inner, db)?;
    raw_entries_unchecked(inner, txn, db)
}

fn raw_entries_unchecked(inner: &LmdbEnvInner, txn: *mut ffi::MDB_txn, db: SubDbHandle) -> Result<u64, StorageError> {
    let mut stat = std::mem::MaybeUninit::<ffi::MDB_stat>::uninit();
    // SAFETY: `txn` is live; `stat` is a valid out-pointer.
    let rc = unsafe { ffi::mdb_stat(txn, db.raw(), stat.as_mut_ptr()) };
    if rc != ffi::MDB_SUCCESS {
        return Err(map_mdb_err(rc, inner.current_map_size(), inner.max_dbs));
    }
    // SAFETY: `mdb_stat` succeeded and initialized `stat`.
    Ok(unsafe { stat.assume_init() }.ms_entries as u64)
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    use elmdb_storage::KvStore;
    use tempfile::TempDir;

    use super::*;
    use crate::LmdbConfig;
    use crate::meta::read_active_meta_page;

    #[test]
    fn meta_page_offsets_match_live_lmdb_env_info_and_survive_corrupted_page0() {
        let tmp = TempDir::new().unwrap();
        let store =
            LmdbStore::open(tmp.path(), LmdbConfig { map_size: 4 * 1024 * 1024, ..LmdbConfig::default() }).unwrap();

        let mut rw = store.begin_write(store.lock_map_read()).unwrap();
        let db = rw.open_subdb("meta", DbFlags::DEFAULT).unwrap();
        rw.put(db, b"hello", b"world").unwrap();
        let (receipt, map_guard) = rw.commit_raw().unwrap();
        drop(map_guard);

        let meta = read_active_meta_page(store.data_mdb_path()).unwrap();
        let active = store.active_receipt().unwrap();
        assert_eq!(meta.txnid, store.last_txnid().unwrap());
        assert_eq!(meta.txnid, receipt.txnid);
        assert_eq!(meta.txnid, active.txnid);
        assert_eq!(meta.page_size as usize, store.page_size());
        assert_eq!(meta.roots_sha256, active.roots_sha256);

        // Write a second commit so both meta pages 0 and 1 are populated, then corrupt page 0
        // and verify `read_active_meta_page` still locates page 1 even on 16 KiB Apple Silicon!
        let mut rw = store.begin_write(store.lock_map_read()).unwrap();
        rw.put(db, b"hello2", b"world2").unwrap();
        let (_, map_guard) = rw.commit_raw().unwrap();
        drop(map_guard);
        let data_path = store.data_mdb_path().to_path_buf();
        drop(store);

        let mut file = OpenOptions::new().write(true).open(&data_path).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&[0xFF; 64]).unwrap();
        drop(file);

        let recovered = read_active_meta_page(&data_path).unwrap();
        assert_eq!(recovered.slot, 1);
    }

    #[test]
    fn batch_a_integer_key_aligns_odd_slices_across_all_ops_and_rejects_bad_lengths() {
        use elmdb_storage::KvCursor;

        let tmp = TempDir::new().unwrap();
        let store =
            LmdbStore::open(tmp.path(), LmdbConfig { map_size: 4 * 1024 * 1024, ..LmdbConfig::default() }).unwrap();

        let mut buf = [0u8; 17];
        // Pick an odd-addressed 8-byte slice guaranteed not to be 2-byte aligned.
        let offset = if (buf.as_ptr() as usize).is_multiple_of(2) { 1 } else { 0 };
        let odd_slice_1 = &mut buf[offset..offset + 8];
        assert_eq!((odd_slice_1.as_ptr() as usize) & 1, 1);
        odd_slice_1.copy_from_slice(&42u64.to_ne_bytes());
        let odd_key_1 = &buf[offset..offset + 8];

        // Verify `MdbKey::new` produces an 8-byte aligned pointer for `MDB_INTEGERKEY`.
        let wrapped = MdbKey::new(DbFlags::INTEGER_KEY, odd_key_1).unwrap();
        let val = wrapped.as_mdb_val();
        assert_eq!(val.mv_size, 8);
        assert_eq!((val.mv_data as usize) % std::mem::align_of::<u64>(), 0);

        // Verify bad key lengths are rejected and boundary 511-byte key is accepted.
        assert!(matches!(MdbKey::new(DbFlags::INTEGER_KEY, &[0u8; 7]), Err(StorageError::BadValSize { len: 7 })));
        assert!(matches!(MdbKey::new(DbFlags::INTEGER_KEY, &[0u8; 9]), Err(StorageError::BadValSize { len: 9 })));
        assert!(matches!(MdbKey::new(DbFlags::DEFAULT, &[]), Err(StorageError::BadValSize { len: 0 })));
        assert!(MdbKey::new(DbFlags::DEFAULT, &[b'k'; 511]).is_ok());
        assert!(matches!(MdbKey::new(DbFlags::DEFAULT, &[0u8; 512]), Err(StorageError::BadValSize { len: 512 })));

        let mut rw = store.begin_write(store.lock_map_read()).unwrap();
        let db = rw.open_subdb("ints", DbFlags::INTEGER_KEY).unwrap();
        assert!(rw.put_no_overwrite(db, odd_key_1, b"v42").unwrap());
        assert!(!rw.put_no_overwrite(db, odd_key_1, b"v42-dup").unwrap());
        rw.put(db, odd_key_1, b"v42-upd").unwrap();
        assert_eq!(rw.get(db, odd_key_1).unwrap().as_deref(), Some(b"v42-upd".as_slice()));
        // Insert 400 odd-aligned integer keys to force LMDB B-tree branch splits (`mdb_cmp_long` 8-byte alignment).
        let mut bulk_buf = [0u8; 17];
        let bulk_off = if (bulk_buf.as_ptr() as usize).is_multiple_of(2) { 1 } else { 0 };
        for i in 100u64..500u64 {
            bulk_buf[bulk_off..bulk_off + 8].copy_from_slice(&i.to_ne_bytes());
            let k = &bulk_buf[bulk_off..bulk_off + 8];
            assert_eq!((k.as_ptr() as usize) & 1, 1);
            rw.put(db, k, b"payload-forcing-branch-page-split-1234567890").unwrap();
        }
        {
            let mut cur = rw.cursor(db).unwrap();
            let (k, v) = cur.seek_ge(odd_key_1).unwrap().unwrap();
            assert_eq!(k, odd_key_1);
            assert_eq!(v.as_ref(), b"v42-upd");
            assert_eq!(cur.seek_exact(odd_key_1).unwrap().as_deref(), Some(b"v42-upd".as_slice()));
            bulk_buf[bulk_off..bulk_off + 8].copy_from_slice(&350u64.to_ne_bytes());
            let k350 = &bulk_buf[bulk_off..bulk_off + 8];
            assert_eq!(
                cur.seek_exact(k350).unwrap().as_deref(),
                Some(b"payload-forcing-branch-page-split-1234567890".as_slice())
            );
        }
        let (_, mg) = rw.commit_raw().unwrap();
        drop(mg);

        let ro = store.begin_read().unwrap();
        assert_eq!(ro.get(db, odd_key_1).unwrap().as_deref(), Some(b"v42-upd".as_slice()));
        {
            let mut cur = ro.cursor(db).unwrap();
            assert_eq!(cur.seek_exact(odd_key_1).unwrap().as_deref(), Some(b"v42-upd".as_slice()));
        }
        drop(ro);

        let mut rw = store.begin_write(store.lock_map_read()).unwrap();
        assert!(rw.del(db, odd_key_1).unwrap());
        assert_eq!(rw.get(db, odd_key_1).unwrap(), None);
        let (_, mg) = rw.commit_raw().unwrap();
        drop(mg);
    }

    #[test]
    fn batch_a_preopen_existing_subdbs_skips_incompatible_and_propagates_dbs_full() {
        let tmp = TempDir::new().unwrap();
        {
            let store = LmdbStore::open(
                tmp.path(),
                LmdbConfig { map_size: 4 * 1024 * 1024, max_dbs: 32, ..LmdbConfig::default() },
            )
            .unwrap();
            let mut rw = store.begin_write(store.lock_map_read()).unwrap();
            for i in 0..8 {
                let db = rw.open_subdb(&format!("sub_{i}"), DbFlags::DEFAULT).unwrap();
                rw.put(db, b"k", b"v").unwrap();
            }
            // Also write a raw non-sub-DB entry into `MAIN_DBI` to exercise `MDB_INCOMPATIBLE` skipping!
            let mut raw_k = to_mdb_val(b"plain_main_entry");
            let mut raw_v = to_mdb_val(b"not_a_subdb");
            // SAFETY: `rw.active_raw()` is an active LMDB write transaction on this thread and
            // `raw_k`/`raw_v` point to valid local byte slices for the duration of `mdb_put`.
            let rc = unsafe { ffi::mdb_put(rw.active_raw(), store.inner().main_dbi(), &mut raw_k, &mut raw_v, 0) };
            assert_eq!(rc, ffi::MDB_SUCCESS);
            let (_, mg) = rw.commit_raw().unwrap();
            drop(mg);
        }

        // Reopening with ample `max_dbs` MUST skip `plain_main_entry` (`MDB_INCOMPATIBLE`) and open all 8 sub-DBs.
        {
            let store = LmdbStore::open(
                tmp.path(),
                LmdbConfig { map_size: 4 * 1024 * 1024, max_dbs: 32, ..LmdbConfig::default() },
            )
            .unwrap();
            let ro = store.begin_read().unwrap();
            let db0 = ro.open_subdb_existing("sub_0", DbFlags::DEFAULT).unwrap().expect("sub_0 present");
            assert_eq!(ro.get(db0, b"k").unwrap().as_deref(), Some(b"v".as_slice()));
        }

        // Reopening with `max_dbs` too small to fit all existing named sub-DBs MUST fail with `DbsFull`.
        let err =
            LmdbStore::open(tmp.path(), LmdbConfig { map_size: 4 * 1024 * 1024, max_dbs: 4, ..LmdbConfig::default() })
                .err()
                .expect("reopen with max_dbs=4 over 8 existing sub-DBs must fail");
        assert!(matches!(err, StorageError::DbsFull { max_dbs: 4 }), "expected DbsFull, got {err:?}");
    }

    #[test]
    fn batch_a_copy_compacted_is_race_free_and_never_blocks_routine_writes_or_reads() {
        let tmp = TempDir::new().unwrap();
        let db_dir = tmp.path().join("db");
        let store = Arc::new(
            LmdbStore::open(&db_dir, LmdbConfig { map_size: 8 * 1024 * 1024, max_dbs: 128, ..LmdbConfig::default() })
                .unwrap(),
        );
        // Seed a sub-DB for routine writes & reads.
        let seeded_db = {
            let mut rw = store.begin_write(store.lock_map_read()).unwrap();
            let db = rw.open_subdb("seeded", DbFlags::DEFAULT).unwrap();
            rw.put(db, b"k0", b"v0").unwrap();
            let (_, mg) = rw.commit_raw().unwrap();
            drop(mg);
            db
        };

        // 1. Hold `EnvCopyGuard` on Thread A (simulating an in-flight `copy_compacted` I/O stream) AND
        //    park a `dbi_publish_gate.write()` waiter on Thread B: routine writes AND `begin_read` on the
        //    main thread MUST complete immediately without blocking!
        {
            let copy_store = Arc::clone(&store);
            let (tx_copy_held, rx_copy_held) = std::sync::mpsc::channel();
            let (tx_copy_release, rx_copy_release) = std::sync::mpsc::channel();
            let copy_holder = std::thread::spawn(move || {
                let _copy_guard = copy_store.inner().lock_env_copy().unwrap();
                tx_copy_held.send(()).unwrap();
                rx_copy_release.recv().unwrap();
            });
            rx_copy_held.recv().unwrap();

            let parked_store = Arc::clone(&store);
            let (tx_ready, rx_ready) = std::sync::mpsc::channel();
            let parked_writer = std::thread::spawn(move || {
                tx_ready.send(()).unwrap();
                let _w = parked_store.inner().dbi_publish_gate.write();
            });
            rx_ready.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));

            // Routine write (no new sub-DB) MUST NOT block while `EnvCopyGuard` is held!
            let mut rw = store.begin_write(store.lock_map_read()).unwrap();
            rw.put(seeded_db, b"k1", b"v1").unwrap();
            let (_, mg) = rw.commit_raw().unwrap();
            drop(mg);

            // Reader `begin_read` + `get` MUST NOT block even with a parked `dbi_publish_gate` writer!
            let ro = store.begin_read().unwrap();
            assert_eq!(ro.get(seeded_db, b"k1").unwrap().as_deref(), Some(b"v1".as_slice()));
            drop(ro);

            tx_copy_release.send(()).unwrap();
            copy_holder.join().unwrap();
            parked_writer.join().unwrap();
        }

        // 2. Concurrent dynamic sub-DB commits vs `copy_compacted` + backup verification.
        let writer_store = Arc::clone(&store);
        let writer = std::thread::spawn(move || {
            for i in 0..32 {
                let mut rw = writer_store.begin_write(writer_store.lock_map_read()).unwrap();
                let db = rw.open_subdb(&format!("dyn_{i}"), DbFlags::DEFAULT).unwrap();
                rw.put(db, b"k", b"v").unwrap();
                let (_, mg) = rw.commit_raw().unwrap();
                drop(mg);
            }
        });

        let mut last_bak = None;
        for i in 0..8 {
            let bak_dir = tmp.path().join(format!("bak_{i}"));
            let receipt = store.copy_compacted(&bak_dir).unwrap();
            assert!(bak_dir.join("data.mdb").exists());
            assert!(receipt.txnid >= 1);
            let _ro = store.begin_read().unwrap();
            last_bak = Some(bak_dir);
        }
        writer.join().unwrap();

        // Open the compacted backup and verify committed data is intact.
        let bak = LmdbStore::open(
            last_bak.unwrap(),
            LmdbConfig { map_size: 8 * 1024 * 1024, max_dbs: 128, read_only: true, ..LmdbConfig::default() },
        )
        .unwrap();
        let ro = bak.begin_read().unwrap();
        let db = ro.open_subdb_existing("seeded", DbFlags::DEFAULT).unwrap().expect("seeded present in backup");
        assert_eq!(ro.get(db, b"k1").unwrap().as_deref(), Some(b"v1".as_slice()));
        drop(ro);
        drop(bak);

        // 3. `map_broken == true` fails closed in both `lock_env_read` (`begin_read`) and `lock_env_copy` (`copy_compacted`).
        store.inner().map_broken.store(true, Ordering::Release);
        assert!(matches!(store.begin_read(), Err(StorageError::Corrupted(_))));
        assert!(matches!(store.copy_compacted(tmp.path().join("bak_broken")), Err(StorageError::Corrupted(_))));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child process helper invoked by batch_a_begin_read_reclaims_stale_readers_and_rejects_live_full"]
    fn batch_a_stale_reader_child_helper() {
        let dir = std::env::var("ELMDB_STALE_READER_DIR").expect("ELMDB_STALE_READER_DIR set");
        let store =
            LmdbStore::open(&dir, LmdbConfig { map_size: 4 * 1024 * 1024, max_readers: 1, ..LmdbConfig::default() })
                .unwrap();
        let ro = store.begin_read().unwrap();
        // Deliberately exit without dropping `LmdbRoTxn` to leave a real stale PID reader slot in `lock.mdb`.
        std::mem::forget(ro);
        std::mem::forget(store);
        std::process::exit(0);
    }

    #[test]
    fn batch_a_begin_read_reclaims_stale_readers_and_rejects_live_full() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(
            LmdbStore::open(
                tmp.path(),
                LmdbConfig { map_size: 4 * 1024 * 1024, max_readers: 1, ..LmdbConfig::default() },
            )
            .unwrap(),
        );

        // 1. Live reader on another thread occupies the sole slot -> `begin_read` hits `MDB_READERS_FULL` -> Err(ReadersFull).
        {
            let reader_store = Arc::clone(&store);
            let (tx_held, rx_held) = std::sync::mpsc::channel();
            let (tx_drop, rx_drop) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let _live_ro = reader_store.begin_read().unwrap();
                tx_held.send(()).unwrap();
                rx_drop.recv().unwrap();
            });
            rx_held.recv().unwrap();
            assert!(matches!(store.begin_read(), Err(StorageError::ReadersFull)));
            tx_drop.send(()).unwrap();
            holder.join().unwrap();
        }

        // 2. Child process opens a reader slot and exits without aborting it -> parent hits `MDB_READERS_FULL`,
        //    `mdb_reader_check` reclaims the stale slot, and retry succeeds.
        //    Gated on Unix: upstream LMDB's Windows `mdb_reader_pid` opens the exited PID with
        //    `PROCESS_QUERY_LIMITED_INFORMATION` (without `SYNCHRONIZE`), so `WaitForSingleObject(h, 0)`
        //    returns `WAIT_FAILED` ("alive") while Windows kernel/runner teardown still holds any handle.
        #[cfg(unix)]
        {
            let exe = std::env::current_exe().unwrap();
            let status = std::process::Command::new(exe)
                .args(["--exact", "txn::tests::batch_a_stale_reader_child_helper", "--ignored", "--nocapture"])
                .env("ELMDB_STALE_READER_DIR", tmp.path())
                .status()
                .unwrap();
            assert!(status.success(), "stale reader child helper failed");

            let recovered_ro = store.begin_read().expect("stale reader slot must be reclaimed on MDB_READERS_FULL");
            drop(recovered_ro);

            // Also verify `LmdbStore::reader_check()` directly reclaims 1 stale slot (kills `Ok(0)`/`Ok(-1)` mutants).
            let status2 = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "txn::tests::batch_a_stale_reader_child_helper", "--ignored", "--nocapture"])
                .env("ELMDB_STALE_READER_DIR", tmp.path())
                .status()
                .unwrap();
            assert!(status2.success(), "second stale reader child helper failed");
            assert_eq!(store.reader_check().unwrap(), 1, "reader_check must report 1 reclaimed stale slot");
            assert_eq!(store.reader_check().unwrap(), 0, "second reader_check must report 0 stale slots");
        }
    }

    #[test]
    fn pr268_meta_allows_last_pg_beyond_eof_and_commit_raw_txnid_is_exact_for_dirty_and_clean() {
        use elmdb_storage::{DurabilityGate, DurabilityMode, OsVfs};

        let tmp = TempDir::new().unwrap();
        let store = LmdbStore::open(
            tmp.path(),
            LmdbConfig { map_size: 256 * 1024, max_dbs: 64, no_sync: false, ..LmdbConfig::default() },
        )
        .unwrap();
        let (gate, _) = DurabilityGate::open(store.clone(), OsVfs::new(), tmp.path(), DurabilityMode::Strict).unwrap();

        // 1. Item 1.7: Exact `CommitReceipt.txnid` for dirty vs empty commits, no-op ops, and aborted/committed savepoints.
        // Empty commit on fresh DB stays at txnid 0 without poisoning Strict `DurabilityGate`.
        let empty0 = gate.begin_write().unwrap().commit().unwrap();
        assert_eq!(empty0.txnid, 0);

        // New sub-DB creation dirties MAIN_DBI -> txnid 1.
        let mut tx = gate.begin_write().unwrap();
        let db = tx.open_subdb("items", DbFlags::DEFAULT).unwrap();
        let r1 = tx.commit().unwrap();
        assert_eq!(r1.txnid, 1);

        // Reopening existing sub-DB + no-op del -> clean commit stays at txnid 1!
        let mut tx = gate.begin_write().unwrap();
        let db2 = tx.open_subdb("items", DbFlags::DEFAULT).unwrap();
        assert_eq!(db, db2);
        assert!(!tx.del(db, b"absent").unwrap());
        let r_clean = tx.commit().unwrap();
        assert_eq!(r_clean.txnid, 1);

        // `truncate` on empty DB unconditionally sets `MDB_TXN_DIRTY` in LMDB -> txnid 2!
        let mut tx = gate.begin_write().unwrap();
        tx.truncate(db).unwrap();
        let r_empty_trunc = tx.commit().unwrap();
        assert_eq!(r_empty_trunc.txnid, 2);

        // Aborted savepoint leaves root clean -> stays at txnid 2!
        let mut tx = gate.begin_write().unwrap();
        let sp = tx.begin_savepoint().unwrap();
        tx.put(db, b"temp", b"val").unwrap();
        tx.abort_savepoint(sp).unwrap();
        let r_aborted_sp = tx.commit().unwrap();
        assert_eq!(r_aborted_sp.txnid, 2);

        // Committed savepoint with `put_no_overwrite` -> dirty -> txnid 3!
        let mut tx = gate.begin_write().unwrap();
        let sp = tx.begin_savepoint().unwrap();
        assert!(tx.put_no_overwrite(db, b"k1", b"v1").unwrap());
        tx.commit_savepoint(sp).unwrap();
        let r3 = tx.commit().unwrap();
        assert_eq!(r3.txnid, 3);

        // Duplicate `put_no_overwrite` returns false -> clean -> stays at txnid 3!
        let mut tx = gate.begin_write().unwrap();
        assert!(!tx.put_no_overwrite(db, b"k1", b"v2").unwrap());
        let r3_noop = tx.commit().unwrap();
        assert_eq!(r3_noop.txnid, 3);

        // Non-empty `truncate` -> dirty -> txnid 4!
        let mut tx = gate.begin_write().unwrap();
        tx.truncate(db).unwrap();
        let r4 = tx.commit().unwrap();
        assert_eq!(r4.txnid, 4);

        // Direct `commit_raw` check for `open_subdb` when sub-DB ALREADY exists on disk (`MAIN_DBI`)
        // vs brand-new sub-DB (bypassing `inner.dbis` cache to exercise `existed == true` vs `false`!).
        {
            store.inner().dbis.write().by_name.remove("items");
            let mut rw = store.begin_write(store.lock_map_read()).unwrap();
            let _ = rw.open_subdb("items", DbFlags::DEFAULT).unwrap();
            let (rec_existing, mg) = rw.commit_raw().unwrap();
            drop(mg);
            assert_eq!(rec_existing.txnid, 4, "reopening existing sub-DB must not bump commit_raw txnid");

            let mut rw2 = store.begin_write(store.lock_map_read()).unwrap();
            let _ = rw2.open_subdb("brand_new_subdb", DbFlags::DEFAULT).unwrap();
            let (rec_new, mg2) = rw2.commit_raw().unwrap();
            drop(mg2);
            assert_eq!(rec_new.txnid, 5, "creating a brand-new sub-DB MUST bump commit_raw txnid");
        }

        // Re-populate and drop so `data.mdb` has a valid `main_root`.
        let mut tx = gate.begin_write().unwrap();
        tx.put(db, b"k2", b"v2").unwrap();
        let r6 = tx.commit().unwrap();
        assert_eq!(r6.txnid, 6);
        drop(gate);
        drop(store);

        // 2. Item 1.2: `verify_data_file_headers` MUST allow `meta.last_pg >= max_pgno` when `main_root`
        //    and `free_root` lie strictly inside `data.mdb` EOF, while still rejecting out-of-bounds roots!
        let data_mdb = tmp.path().join("data.mdb");
        let meta = crate::meta::read_active_meta_page(&data_mdb).unwrap();
        let psize = meta.page_size as usize;
        let orig_bytes = std::fs::read(&data_mdb).unwrap();
        let max_pgno = (orig_bytes.len() / psize) as u64;
        let active_off = (meta.slot as usize) * psize;

        // Patch ONLY `mm_last_pg` (offset PAGE_HDR_SIZE(16) + 120 = 136) to `max_pgno + 5`.
        let mut patched = orig_bytes.clone();
        patched[active_off + 136..active_off + 144].copy_from_slice(&(max_pgno + 5).to_le_bytes());
        let ok_path = tmp.path().join("last_pg_beyond_eof.mdb");
        std::fs::write(&ok_path, &patched).unwrap();
        let verified = crate::meta::verify_data_file_headers(&ok_path)
            .expect("valid DB with trailing freed last_pg >= max_pgno must NOT be falsely rejected")
            .expect("meta present");
        assert_eq!(verified.last_pg, max_pgno + 5);

        // Patch `main_root` (offset 16 + 72 + 40 = 128) to `max_pgno` -> MUST fail closed with Corrupted!
        let mut bad_root = orig_bytes;
        bad_root[active_off + 128..active_off + 136].copy_from_slice(&max_pgno.to_le_bytes());
        let bad_path = tmp.path().join("bad_main_root.mdb");
        std::fs::write(&bad_path, &bad_root).unwrap();
        assert!(matches!(crate::meta::verify_data_file_headers(&bad_path), Err(StorageError::Corrupted(_))));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child process helper invoked by pr268_grouped_durable_pin_survives_grow_map_and_cross_proc_resize"]
    fn pr268_cross_proc_resize_child_helper() {
        use elmdb_storage::{DurabilityGate, DurabilityMode, OsVfs};
        let dir = std::env::var("ELMDB_RESIZE_DIR").expect("ELMDB_RESIZE_DIR set");
        let store = LmdbStore::open(
            &dir,
            LmdbConfig { map_size: 256 * 1024, max_dbs: 64, no_sync: true, ..LmdbConfig::default() },
        )
        .unwrap();
        let (gate, _) = DurabilityGate::open(store, OsVfs::new(), &dir, DurabilityMode::Grouped).unwrap();
        let grown = gate.grow_map(Some(2 * 1024 * 1024)).unwrap();
        assert!(grown >= 2 * 1024 * 1024);
        let mut tx = gate.begin_write().unwrap();
        let db = tx.open_subdb("items", DbFlags::DEFAULT).unwrap();
        // Write > 512 KiB of data so `mt_next_pgno` exceeds the parent's `me_maxpg` and forces
        // `MDB_MAP_RESIZED` -> `adopt_resized_map()` in the parent while its durable pin is active!
        let big = vec![0xABu8; 64 * 1024];
        for i in 0..12u32 {
            tx.put(db, format!("big_{i}").as_bytes(), &big).unwrap();
        }
        tx.put(db, b"from_child", b"resized_ok").unwrap();
        tx.commit().unwrap();
        gate.sync().unwrap();
    }

    #[test]
    fn pr268_grouped_durable_pin_survives_grow_map_and_cross_proc_resize() {
        use elmdb_storage::{DurabilityGate, DurabilityMode, OsVfs};

        let tmp = TempDir::new().unwrap();
        let store = LmdbStore::open(
            tmp.path(),
            LmdbConfig { map_size: 256 * 1024, max_dbs: 64, no_sync: true, ..LmdbConfig::default() },
        )
        .unwrap();
        let (gate, _) = DurabilityGate::open(store.clone(), OsVfs::new(), tmp.path(), DurabilityMode::Grouped).unwrap();
        assert!(store.has_durable_pin(), "Fresh Grouped open must acquire initial durable pin at txnid 0");

        let db = {
            let mut tx = gate.begin_write().unwrap();
            let db = tx.open_subdb("items", DbFlags::DEFAULT).unwrap();
            tx.put(db, b"k1", b"v1").unwrap();
            tx.commit().unwrap();
            db
        };
        // P0-1: Even on a Fresh Grouped DB (before any explicit `sync()`), `grow_map` MUST seal AND pin!
        // Test the idempotent no-op `grow_map(Some(1))` path first, then a real growth to 512 KiB.
        let _ = gate.grow_map(Some(1)).unwrap();
        assert!(store.has_durable_pin(), "idempotent grow_map on Fresh Grouped DB must acquire durable pin");

        // Local `grow_map` drops pin before `mdb_env_set_mapsize` and immediately re-pins without deadlocking!
        let new_size = gate.grow_map(Some(512 * 1024)).unwrap();
        assert!(new_size >= 512 * 1024);
        assert!(store.has_durable_pin(), "durable pin must be re-acquired after grow_map()");

        // Subsequent `sync()` overlaps new pin before dropping old pin cleanly.
        {
            let mut tx = gate.begin_write().unwrap();
            tx.put(db, b"k2", b"v2").unwrap();
            tx.commit().unwrap();
        }
        gate.sync().unwrap();
        assert!(store.has_durable_pin());

        // Cross-process resize forces `adopt_resized_map()` while durable pin is active!
        #[cfg(unix)]
        {
            let exe = std::env::current_exe().unwrap();
            let status = std::process::Command::new(exe)
                .args(["--exact", "txn::tests::pr268_cross_proc_resize_child_helper", "--ignored", "--nocapture"])
                .env("ELMDB_RESIZE_DIR", tmp.path())
                .status()
                .unwrap();
            assert!(status.success(), "cross-proc resize child helper failed");

            // Reading and syncing in parent triggers `MDB_MAP_RESIZED` -> `adopt_resized_map()` -> clean re-pin!
            let ro = gate.begin_read().unwrap();
            assert_eq!(ro.get(db, b"from_child").unwrap().as_deref(), Some(b"resized_ok".as_slice()));
            drop(ro);
            assert!(gate.map_size() >= 2 * 1024 * 1024);
            assert!(store.has_durable_pin(), "durable pin must remain active after adopt_resized_map()");
        }

        // Verify `DurablePinTxn::drop` releases reader slots cleanly (with `max_readers = 2`, 6 consecutive
        // `sync()` calls would hit `MDB_READERS_FULL` on the 3rd call if `Drop` leaked slots!), plus direct
        // `refresh_durable_pin`, `refresh_durable_pin_under_write`, `assert_map_write_guard`, and `sync_under_write`.
        let tmp_small = TempDir::new().unwrap();
        let small = LmdbStore::open(
            tmp_small.path(),
            LmdbConfig { map_size: 256 * 1024, max_dbs: 32, max_readers: 2, no_sync: true, ..LmdbConfig::default() },
        )
        .unwrap();
        // Commit 2 writes so `expected_txnid >= 2`, killing both `pin_txnid -> 0` and `-> 1` mutants.
        let (small_gate, _) =
            DurabilityGate::open(small.clone(), OsVfs::new(), tmp_small.path(), DurabilityMode::Grouped).unwrap();
        for k in [b"a", b"b"] {
            let mut tx = small_gate.begin_write().unwrap();
            let sdb = tx.open_subdb("s", DbFlags::DEFAULT).unwrap();
            tx.put(sdb, k, b"v").unwrap();
            tx.commit().unwrap();
        }
        // Direct `prepare_durable_pin` & `prepare_durable_pin_under_write` acquire & install the pin,
        // and remapping while an uninstalled `StagedDurablePin` is live is rejected cleanly.
        {
            let expected_txnid = small.last_txnid().unwrap();
            assert!(expected_txnid >= 2);
            let rg = small.lock_map_read();
            let tok = small.prepare_durable_pin(&rg).unwrap();
            assert_eq!(LmdbStore::pin_txnid(&tok), expected_txnid);
            small.install_durable_pin(tok);
            assert!(small.has_durable_pin());
            drop(rg);
            small.inner().clear_durable_pin_before_remap();
            assert!(!small.has_durable_pin());
            let wg = small.lock_map_write();
            let tok = small.prepare_durable_pin_under_write(&wg).unwrap();
            assert_eq!(LmdbStore::pin_txnid(&tok), expected_txnid);
            assert!(matches!(small.grow_map_locked(&wg, None, false), Err(StorageError::InvalidState(_))));
            assert!(matches!(small.adopt_resized_map_locked(&wg, false), Err(StorageError::InvalidState(_))));
            // Dropping an uninstalled staged pin decrements `staged_pin_count` so remap succeeds after drop.
            drop(tok);
            assert!(small.grow_map_locked(&wg, Some(512 * 1024), false).unwrap() >= 512 * 1024);
            let tok2 = small.prepare_durable_pin_under_write(&wg).unwrap();
            small.install_durable_pin(tok2);
            assert!(small.has_durable_pin());
            drop(wg);
        }
        // Foreign `MapWriteGuard` from `store` is rejected by `small`'s `assert_map_write_guard`.
        {
            let foreign_wg = store.lock_map_write();
            assert!(matches!(small.sync_under_write(&foreign_wg), Err(StorageError::InvalidState(_))));
            assert!(matches!(small.prepare_durable_pin_under_write(&foreign_wg), Err(StorageError::InvalidState(_))));
            assert!(matches!(small.grow_map_locked(&foreign_wg, None, false), Err(StorageError::InvalidState(_))));
        }
        // 6 consecutive `sync()` refreshes on `max_readers = 2` prove `DurablePinTxn::drop` frees old reader slots!
        for _ in 0..6 {
            small_gate.sync().unwrap();
        }
        let ro = small_gate.begin_read().unwrap();
        assert!(KvRead::is_read_only(&ro));
        drop(ro);
        let rw = small_gate.begin_write().unwrap();
        assert!(!KvRead::is_read_only(&rw));
        rw.abort();
        // Brand-new empty LMDB store has exact `freelist_pages() == 0`; overwrite churn makes it `> 0`.
        {
            let tmp_fl = tempfile::tempdir().unwrap();
            let fl_store = LmdbStore::open(tmp_fl.path(), LmdbConfig::default()).unwrap();
            let (fl_gate, _) =
                DurabilityGate::open(fl_store, OsVfs::new(), tmp_fl.path(), DurabilityMode::Unsafe).unwrap();
            assert_eq!(KvRead::freelist_pages(&fl_gate.begin_read().unwrap()).unwrap(), 0);
            for round in 0u32..4 {
                let mut tx = fl_gate.begin_write().unwrap();
                let sdb = tx.open_subdb("s", DbFlags::DEFAULT).unwrap();
                let val = vec![round as u8; 2048];
                for i in 0u32..16 {
                    tx.put(sdb, &i.to_be_bytes(), &val).unwrap();
                }
                tx.commit().unwrap();
            }
            assert!(KvRead::freelist_pages(&fl_gate.begin_read().unwrap()).unwrap() > 1);
        }
        // `sync_under_write` fails closed when `map_broken == true`.
        small.inner().map_broken.store(true, Ordering::Release);
        {
            let wg = small.lock_map_write();
            assert!(matches!(small.sync_under_write(&wg), Err(StorageError::Corrupted(_))));
        }
    }
}
