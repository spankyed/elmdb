use std::borrow::Cow;
use std::ops::Bound;

use crate::error::StorageError;
use crate::locks::LockScopeId;

/// Flags controlling key ordering of a named sub-database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DbFlags {
    pub integer_key: bool,
}

impl DbFlags {
    pub const DEFAULT: Self = Self { integer_key: false };
    pub const INTEGER_KEY: Self = Self { integer_key: true };
}

/// Opaque handle to an open sub-database within a `KvStore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubDbHandle(u32);

impl SubDbHandle {
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Exact byte length of a 64-bit LMDB `MDB_meta` struct (excluding the 16-byte `MDB_page` header).
pub const SEALED_META_BYTES: usize = 136;

/// Complete LMDB meta-page payload sealed inside `synced.v2` so post-reboot recovery can
/// automatically rewrite both LMDB meta pages back to the exact last durable snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealedMeta {
    pub page_size: u32,
    pub raw_meta: [u8; SEALED_META_BYTES],
}

/// Metadata returned when a write transaction commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitReceipt {
    pub txnid: u64,
    pub roots_sha256: [u8; 32],
}

/// Borrowed (LMDB/Sim zero-copy) or owned (Hardwood) byte slice returned by KV reads.
pub type KvBytes<'a> = Cow<'a, [u8]>;

/// Ordered `(key, value)` pair returned by a cursor (`Cow::Borrowed` zero-copy on LMDB/Sim, `Cow::Owned` on Hardwood).
pub type KvEntry<'txn> = (KvBytes<'txn>, KvBytes<'txn>);

/// Owned `(key, value)` pair returned by single-call bounded range scans.
pub type OwnedKvEntry = (Vec<u8>, Vec<u8>);

/// Ordered cursor over a sub-database within a transaction.
pub trait KvCursor<'txn> {
    fn first(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError>;
    fn last(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError>;
    fn seek_ge(&mut self, key: &[u8]) -> Result<Option<KvEntry<'txn>>, StorageError>;
    fn seek_exact(&mut self, key: &[u8]) -> Result<Option<KvBytes<'txn>>, StorageError>;
    fn next(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError>;
    fn prev(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError>;
}

/// Read interface shared by read-only and read-write transactions across LMDB, Sim, and Hardwood.
pub trait KvRead {
    type Cursor<'a>: KvCursor<'a>
    where
        Self: 'a;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError>;
    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError>;
    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError>;
    /// Optional O(log N) exact key count within `(start, end)` when natively supported by the backend
    /// (`Some(n)` on Hardwood via `Snap::count_in` / `Tx::count_in`; `None` on LMDB/Sim).
    fn count_in(
        &self,
        _db: SubDbHandle,
        _start: Bound<&[u8]>,
        _end: Bound<&[u8]>,
    ) -> Result<Option<u64>, StorageError> {
        Ok(None)
    }
    /// Optional O(log N) 0-based positional rank of `key` in `db` (number of keys strictly `< key`)
    /// when natively supported by order-statistic B-trees (`Some(rank)` on Hardwood; `None` on LMDB/Sim).
    fn rank(&self, _db: SubDbHandle, _key: &[u8]) -> Result<Option<u64>, StorageError> {
        Ok(None)
    }
    /// Optional O(log N) positional lookup returning the `n`-th (0-based) `(key, value)` entry in `db`
    /// when natively supported by order-statistic B-trees (`Some(opt_entry)` on Hardwood; `None` on LMDB/Sim).
    fn select(&self, _db: SubDbHandle, _n: u64) -> Result<Option<Option<KvEntry<'_>>>, StorageError> {
        Ok(None)
    }
    /// Optional single-call bounded range scan returning up to `limit` `(key, value)` entries inside
    /// `(start, end)` in ascending (`reverse = false`) or descending (`reverse = true`) order without
    /// geometric cursor prefetch ramp or overshoot past `end` (`Some(rows)` on Hardwood; `None` on LMDB/Sim).
    fn scan_range_bounded(
        &self,
        _db: SubDbHandle,
        _start: Bound<&[u8]>,
        _end: Bound<&[u8]>,
        _reverse: bool,
        _limit: usize,
    ) -> Result<Option<Vec<OwnedKvEntry>>, StorageError> {
        Ok(None)
    }
    /// Returns the MVCC snapshot transaction ID of this transaction (`mdb_txn_id` on LMDB, `seq` on Hardwood).
    fn txnid(&self) -> u64;
    /// Returns `true` iff this transaction is an immutable MVCC read-only snapshot (never a RW txn).
    fn is_read_only(&self) -> bool {
        false
    }
    /// Returns the count of un-reclaimed freelist pages visible to this snapshot (`0` for non-LMDB backends).
    fn freelist_pages(&self) -> Result<u64, StorageError> {
        Ok(0)
    }
    /// Opens an already-existing named sub-DB visible in this transaction (`Ok(None)` if absent).
    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError>;
    /// Returns `true` when `db` was opened with [`DbFlags::INTEGER_KEY`] (8-byte native-endian `u64`
    /// keys ordered numerically rather than lexicographically).
    fn is_integer_key(&self, _db: SubDbHandle) -> Result<bool, StorageError> {
        Ok(false)
    }
}

/// Narrow write-mutation capability shared across `GatedWriteTxn`, `HardwoodWriteTxn`, and
/// in-memory `check()` overlays without exposing raw commit/abort bypasses.
pub trait KvMut: KvRead {
    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError>;
    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError>;
    /// Inserts `(key, val)` only if `key` does not already exist. Returns `true` if inserted.
    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError>;
    /// Deletes `key`. Returns `true` if the key existed.
    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError>;
    /// Empties all entries from `db`.
    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError>;
    /// Drops a named sub-DB/tree if it exists, returning `true` if removed.
    fn drop_subdb(&mut self, name: &str) -> Result<bool, StorageError> {
        if let Some(db) = self.open_subdb_existing(name, DbFlags::DEFAULT)? {
            self.truncate(db)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    /// Deletes all keys in `(start, end)` and returns how many keys were removed.
    ///
    /// Respects [`DbFlags::INTEGER_KEY`] numeric ordering (8-byte native-endian `u64`) when
    /// `self.is_integer_key(db)?` is `true`. Backends with native range delete (such as Hardwood's
    /// `Tx::delete_range`) override this for fast bulk pruning.
    fn delete_range(&mut self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, StorageError> {
        let keys = collect_keys_in_range(self, db, start, end)?;
        let mut deleted = 0u64;
        for key in keys {
            if self.del(db, &key)? {
                deleted += 1;
            }
        }
        Ok(deleted)
    }
}

fn collect_keys_in_range<R: KvRead + ?Sized>(
    txn: &R,
    db: SubDbHandle,
    start: Bound<&[u8]>,
    end: Bound<&[u8]>,
) -> Result<Vec<Vec<u8>>, StorageError> {
    let integer_key = txn.is_integer_key(db)?;
    let end_u64 = if integer_key {
        match start {
            Bound::Included(lo) | Bound::Excluded(lo) if lo.len() != 8 => {
                return Err(StorageError::BadValSize { len: lo.len() });
            }
            _ => {}
        }
        match end {
            Bound::Unbounded => None,
            Bound::Included(hi) => {
                let arr: [u8; 8] = hi.try_into().map_err(|_| StorageError::BadValSize { len: hi.len() })?;
                Some((u64::from_ne_bytes(arr), true))
            }
            Bound::Excluded(hi) => {
                let arr: [u8; 8] = hi.try_into().map_err(|_| StorageError::BadValSize { len: hi.len() })?;
                Some((u64::from_ne_bytes(arr), false))
            }
        }
    } else {
        None
    };

    let mut keys: Vec<Vec<u8>> = Vec::new();
    let mut cur = txn.cursor(db)?;
    let mut entry = match start {
        Bound::Unbounded => cur.first()?,
        Bound::Included(k) => cur.seek_ge(k)?,
        Bound::Excluded(k) => match cur.seek_ge(k)? {
            Some((found, _)) if found.as_ref() == k => cur.next()?,
            other => other,
        },
    };
    while let Some((k, _)) = entry {
        let in_end = if integer_key {
            match end_u64 {
                None => true,
                Some((hi_val, inclusive)) => {
                    let arr: [u8; 8] = k.as_ref().try_into().map_err(|_| {
                        StorageError::Corrupted(format!("corrupt INTEGER_KEY length {} in delete_range", k.len()))
                    })?;
                    let kv = u64::from_ne_bytes(arr);
                    if inclusive { kv <= hi_val } else { kv < hi_val }
                }
            }
        } else {
            match end {
                Bound::Unbounded => true,
                Bound::Included(hi) => k.as_ref() <= hi,
                Bound::Excluded(hi) => k.as_ref() < hi,
            }
        };
        if !in_end {
            break;
        }
        keys.push(k.into_owned());
        entry = cur.next()?;
    }
    Ok(keys)
}

/// Write transaction interface with native LIFO nested savepoints and O(1) sub-DB truncate.
///
/// Higher layers should commit exclusively through `DurabilityGate::commit` rather than
/// invoking `commit_raw` directly.
pub trait KvWrite: KvRead + Sized {
    /// L2 `MapGate` read guard owned by this write transaction and returned back on commit.
    type MapReadGuard: 'static;

    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError>;
    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError>;
    /// Inserts `(key, val)` only if `key` does not already exist. Returns `true` if inserted.
    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError>;
    /// Deletes `key`. Returns `true` if the key existed.
    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError>;
    /// Empties all entries from `db`.
    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError>;

    /// Drops a named sub-DB/tree if it exists, returning `true` if removed.
    fn drop_subdb(&mut self, name: &str) -> Result<bool, StorageError> {
        if let Some(db) = self.open_subdb_existing(name, DbFlags::DEFAULT)? {
            self.truncate(db)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Deletes all entries in `db` whose keys fall within `(start, end)`, returning the count of
    /// removed entries. Backends with native range delete override this.
    fn delete_range(&mut self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, StorageError> {
        let keys = collect_keys_in_range(self, db, start, end)?;
        let mut deleted = 0u64;
        for key in keys {
            if self.del(db, &key)? {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Opens a native nested savepoint and returns its 1-based depth.
    fn begin_savepoint(&mut self) -> Result<u32, StorageError>;
    /// Commits (merges into parent) the top-most savepoint at `depth`.
    fn commit_savepoint(&mut self, depth: u32) -> Result<(), StorageError>;
    /// Aborts (rolls back) the top-most savepoint at `depth`.
    fn abort_savepoint(&mut self, depth: u32) -> Result<(), StorageError>;
    fn savepoint_depth(&self) -> u32;

    /// Returns the exact root snapshot sequence this write transaction reads from when provided
    /// natively by the backend (Hardwood `Tx::reads_from()`), avoiding `seq - 1` arithmetic.
    fn reads_from_seq(&self) -> Option<u64> {
        None
    }

    /// Returns the exact commit sequence this write transaction will receive on commit when
    /// assigned natively by the backend (Hardwood `tx.seq()`), or `None` if not yet upgraded.
    fn commit_seq_override(&self) -> Option<u64> {
        None
    }

    /// Upgrades a lazy read-to-write unit (`hardwood::Db::begin`) to holding the writer lock
    /// before its first mutation. No-op for eager write transactions.
    fn ensure_write_upgraded(&mut self) -> Result<(), StorageError> {
        Ok(())
    }

    /// Returns the sticky poison error if a lazy unit failed to upgrade (e.g. `DATA_REPLACED`
    /// or `WRITE_CONFLICT`), so normal-return commit/exit still surfaces the refusal.
    fn unit_poison_error(&self) -> Option<StorageError> {
        None
    }

    /// Marks this write transaction as a maintenance commit (ignored by external-change wake
    /// notifications on storage backends that support maintenance tagging).
    fn mark_maintains(&mut self) -> Result<(), StorageError> {
        Ok(())
    }

    /// Replaces the entire contents of `db` with a strictly ascending `(key, value)` stream.
    ///
    /// Backends with native streaming B-tree bulk loaders (such as `hardwood`'s `Tx::load()` +
    /// `Tx::plant()`) build pages directly onto disk in O(1) heap with zero per-key journal
    /// buffering; other backends fall back to `truncate` + `put`.
    fn replace_subdb_sorted(
        &mut self,
        db: SubDbHandle,
        entries: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>>,
    ) -> Result<(), StorageError> {
        self.truncate(db)?;
        for item in entries {
            let (k, v) = item?;
            self.put(db, &k, &v)?;
        }
        Ok(())
    }

    /// Commits the root transaction, returning the commit receipt and the held L2 `MapReadGuard`.
    /// Must fail if any nested savepoint is still open.
    fn commit_raw(self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError>;
    fn abort(self);
}

/// Storage kernel abstraction implemented by `elmdb-hardwood` (production) and `elmdb-sim` (DST).
pub trait KvStore: Send + Sync {
    type RoTxn<'a>: KvRead
    where
        Self: 'a;
    /// Direct read transaction passed to [`KvStore::with_read`].
    ///
    /// Equals `Self::RoTxn<'a>` on LMDB/Sim; on `HardwoodKvStore` this executes directly against
    /// a per-thread long-lived `hardwood::Db` snapshot with zero actor-thread channel hops.
    type DirectRoTxn<'a>: KvRead;
    type RwTxn<'a>: KvWrite<MapReadGuard = Self::MapReadGuard>
    where
        Self: 'a;
    type OwnedRwTxn: KvWrite<MapReadGuard = Self::MapReadGuard> + 'static;
    /// Guard token proving the caller holds L2 `MapGate::read()` for this environment.
    type MapReadGuard: 'static;
    /// Guard token proving the caller holds exclusive L2 `MapGate::write()` for this environment.
    type MapWriteGuard<'a>
    where
        Self: 'a;
    /// Opaque handle representing a staged durable-snapshot pin opened *before* reading the
    /// active meta receipt and syncing, then installed only after `synced.v2` is persisted.
    /// Lifetime-bound to `&'a self` and the caller's L2 map guard so safe Rust cannot drop
    /// the environment or release L2 while an uninstalled pin is live.
    type DurablePinToken<'a>: Send
    where
        Self: 'a;

    fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError>;

    /// Executes `f` inside a single read snapshot directly on the owner thread without per-call
    /// actor-thread channel hops (on `HardwoodKvStore`, uses an expirable `db.read()` slot so
    /// ordinary reads do not pin free space).
    fn with_read<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>;

    /// Executes `f` inside a kept read snapshot (`hardwood::Db::read_kept`) that cannot be
    /// expired by concurrent writers. Reserved for long-running maintenance scans (`dump`,
    /// `visit_primary`, `check`, `backup`) because a kept slot holds back free-space reclamation.
    fn with_read_kept<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>,
    {
        self.with_read(f)
    }

    /// Returns `true` when this backend provides native crash-safe journaled durability and
    /// recovery (Hardwood), bypassing `DurabilityGate`'s LMDB `synced.v2` sidecar and durable pin.
    fn has_native_durability(&self) -> bool {
        false
    }

    /// Backend-native unsynced-commits check used when `has_native_durability()` is `true`.
    fn has_unsynced_commits_native(&self) -> Result<bool, StorageError> {
        Ok(false)
    }
    fn begin_write(&self, map_guard: Self::MapReadGuard) -> Result<Self::RwTxn<'_>, StorageError>;
    fn begin_write_owned(&self, map_guard: Self::MapReadGuard) -> Result<Self::OwnedRwTxn, StorageError>;
    fn lock_map_read(&self) -> Self::MapReadGuard;
    fn lock_map_write(&self) -> Self::MapWriteGuard<'_>;
    fn open_subdb_ro(
        &self,
        txn: &Self::RoTxn<'_>,
        name: &str,
        flags: DbFlags,
    ) -> Result<Option<SubDbHandle>, StorageError>;
    /// Pre-opens any committed named sub-DBs into the environment handle cache in an isolated RO txn.
    /// Callers MUST pass an active `MapReadGuard` (L2) and hold `WriterLock` (L3).
    fn ensure_subdbs_open(
        &self,
        _map_guard: &Self::MapReadGuard,
        _names: &[(&str, DbFlags)],
    ) -> Result<(), StorageError> {
        Ok(())
    }
    /// Returns `Some(target_map_size)` when free headroom is below the proactive growth threshold.
    fn needs_map_growth(&self) -> Result<Option<usize>, StorageError> {
        Ok(None)
    }
    /// Grows the underlying mmap to at least `min_size` (or doubles current size) under L2 `MapGate::write()`.
    /// Caller MUST NOT hold any active transaction (`L2` or `L3`).
    fn grow_map(&self, min_size: Option<usize>) -> Result<usize, StorageError> {
        let map_guard = self.lock_map_write();
        self.grow_map_locked(&map_guard, min_size, false)
    }
    /// Grows the underlying mmap while the caller ALREADY holds exclusive L2 `MapWriteGuard`,
    /// releasing any active durable pin before `mdb_env_set_mapsize` and acquiring a fresh pin
    /// before returning whenever `pin_after == true`.
    fn grow_map_locked(
        &self,
        _map_guard: &Self::MapWriteGuard<'_>,
        _min_size: Option<usize>,
        _pin_after: bool,
    ) -> Result<usize, StorageError> {
        Ok(self.map_size())
    }
    /// Adopts an external cross-process map resize while the caller ALREADY holds exclusive L2
    /// `MapWriteGuard`, releasing any active durable pin before `mdb_env_set_mapsize(0)` and
    /// acquiring a fresh pin before returning whenever `pin_after == true`.
    fn adopt_resized_map_locked(
        &self,
        _map_guard: &Self::MapWriteGuard<'_>,
        _pin_after: bool,
    ) -> Result<usize, StorageError> {
        Ok(self.map_size())
    }
    fn sync(&self, map_guard: &Self::MapReadGuard) -> Result<(), StorageError>;
    /// Waits until the specific commit sequence `seq` is durable on stable storage.
    ///
    /// Backends with native sequence durability (Hardwood) verify `seq` directly instead of
    /// syncing whatever `committed()` currently happens to be, preventing false durability if
    /// crash recovery rolled back `seq` before sync ran.
    fn sync_seq(&self, map_guard: &Self::MapReadGuard, _seq: u64) -> Result<(), StorageError> {
        self.sync(map_guard)
    }
    /// Flushes the store to stable storage while the caller holds exclusive L2 `MapWriteGuard`.
    fn sync_under_write(&self, _map_guard: &Self::MapWriteGuard<'_>) -> Result<(), StorageError>;
    /// Opens a fresh read-only durable-snapshot pin at the current tip *before* syncing and
    /// *without* dropping any prior pin (zero unpinned window, and guarantees `pin_txnid <= receipt.txnid`
    /// even if a concurrent cross-process writer commits during `sync()`).
    fn prepare_durable_pin<'a>(
        &'a self,
        map_guard: &'a Self::MapReadGuard,
    ) -> Result<Self::DurablePinToken<'a>, StorageError>;
    /// Opens a fresh staged durable pin while holding exclusive L2 `MapWriteGuard`.
    fn prepare_durable_pin_under_write<'a>(
        &'a self,
        map_guard: &'a Self::MapWriteGuard<'_>,
    ) -> Result<Self::DurablePinToken<'a>, StorageError>;
    /// Returns the MVCC transaction ID pinned by `token`.
    fn pin_txnid(token: &Self::DurablePinToken<'_>) -> u64;
    /// Installs a previously prepared durable pin (dropping any prior pin after `synced.v2` is durable).
    fn install_durable_pin<'a>(&'a self, token: Self::DurablePinToken<'a>);
    /// Returns the debug lock-hierarchy scope ID for this store instance so higher layers
    /// (`DurabilityGate`, `Engine`) bind their L1–L5 locks to the same per-database scope.
    fn lock_scope_id(&self) -> LockScopeId;
    fn last_txnid(&self) -> Result<u64, StorageError>;
    fn roots_sha256(&self) -> Result<[u8; 32], StorageError>;
    /// Atomically reads `(txnid, roots_sha256)` from a single active meta-page snapshot (no TOCTOU).
    fn active_receipt(&self) -> Result<CommitReceipt, StorageError> {
        Ok(CommitReceipt { txnid: self.last_txnid()?, roots_sha256: self.roots_sha256()? })
    }
    /// Reads a torn-safe `(CommitReceipt, Option<SealedMeta>)` for sealing into `synced.v2`.
    fn active_receipt_with_meta(&self) -> Result<(CommitReceipt, Option<SealedMeta>), StorageError> {
        Ok((self.active_receipt()?, None))
    }
    /// Rolls back both on-disk LMDB meta pages (or simulated store meta pages) to `slot` under
    /// exclusive L2 `MapWriteGuard`, fsyncing `data.mdb` and reopening/refreshing the store view.
    fn rollback_to_sealed_meta(
        &self,
        _map_guard: &Self::MapWriteGuard<'_>,
        _slot: &crate::durability::SyncSlot,
    ) -> Result<(), StorageError> {
        Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "rollback_to_sealed_meta is not supported by this storage backend",
        )))
    }
    /// Returns `true` if the store already rolled back `data.mdb` meta pages to the durable seal
    /// prior to opening the environment (e.g., to repair a torn newer meta page or past-EOF root).
    fn was_pre_open_rolled_back(&self) -> bool {
        false
    }
    /// Returns `(retained_freelist_bytes, file_size_bytes)` for `Grouped`-mode freelist backpressure.
    fn freelist_bytes_for_backpressure(&self, _map_guard: &Self::MapReadGuard) -> Result<(u64, u64), StorageError> {
        Ok((0, 0))
    }
    fn map_size(&self) -> usize;
    fn page_size(&self) -> usize;
    /// Writes a consistent compacted copy of the store into `target_dir` and returns the copied file's receipt.
    fn copy_compacted(&self, _target_dir: &std::path::Path) -> Result<CommitReceipt, StorageError> {
        Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "copy_compacted is not supported by this storage backend",
        )))
    }
    /// Writes a consistent compacted copy into `target_dir` and returns both receipt and `SealedMeta`.
    fn copy_compacted_with_meta(
        &self,
        target_dir: &std::path::Path,
    ) -> Result<(CommitReceipt, Option<SealedMeta>), StorageError> {
        Ok((self.copy_compacted(target_dir)?, None))
    }
}

/// Executes `f` inside a native nested savepoint, committing on `Ok` and aborting on `Err`.
///
/// If `f` panics, the enclosing `RwTxn`'s `Drop` unwinds and aborts all open savepoints safely.
pub fn with_savepoint<W, T, E, F>(txn: &mut W, f: F) -> Result<T, E>
where
    W: KvWrite,
    E: From<StorageError>,
    F: FnOnce(&mut W) -> Result<T, E>,
{
    let depth = txn.begin_savepoint().map_err(E::from)?;
    struct Guard<'a, W: KvWrite> {
        txn: &'a mut W,
        depth: u32,
        armed: bool,
    }
    impl<W: KvWrite> Drop for Guard<'_, W> {
        fn drop(&mut self) {
            if self.armed {
                while self.txn.savepoint_depth() >= self.depth {
                    let d = self.txn.savepoint_depth();
                    if self.txn.abort_savepoint(d).is_err() {
                        break;
                    }
                }
            }
        }
    }
    let mut guard = Guard { txn, depth, armed: true };
    match f(guard.txn) {
        Ok(value) => {
            guard.txn.commit_savepoint(depth).map_err(E::from)?;
            guard.armed = false;
            Ok(value)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod kv_read_default_tests {
    use super::*;

    struct DummyCursor;
    impl<'a> KvCursor<'a> for DummyCursor {
        fn first(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn last(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn next(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn prev(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn seek_ge(&mut self, _key: &[u8]) -> Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn seek_exact(&mut self, _key: &[u8]) -> Result<Option<KvBytes<'a>>, StorageError> {
            Ok(None)
        }
    }

    struct DummyRw;
    impl KvRead for DummyRw {
        type Cursor<'a> = DummyCursor;
        fn get(&self, _db: SubDbHandle, _key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
            Ok(None)
        }
        fn cursor(&self, _db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
            Ok(DummyCursor)
        }
        fn entries(&self, _db: SubDbHandle) -> Result<u64, StorageError> {
            Ok(0)
        }
        fn txnid(&self) -> u64 {
            0
        }
        fn open_subdb_existing(&self, _name: &str, _flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
            Ok(None)
        }
    }

    #[test]
    fn default_kv_read_is_read_only_is_false() {
        assert!(!DummyRw.is_read_only());
        assert_eq!(DummyRw.freelist_pages().unwrap(), 0);
    }

    struct DummyStore;
    impl KvWrite for DummyRw {
        type MapReadGuard = ();
        fn open_subdb(&mut self, _name: &str, _flags: DbFlags) -> Result<SubDbHandle, StorageError> {
            Ok(SubDbHandle::from_raw(0))
        }
        fn put(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<(), StorageError> {
            Ok(())
        }
        fn put_no_overwrite(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<bool, StorageError> {
            Ok(true)
        }
        fn del(&mut self, _db: SubDbHandle, _key: &[u8]) -> Result<bool, StorageError> {
            Ok(false)
        }
        fn truncate(&mut self, _db: SubDbHandle) -> Result<(), StorageError> {
            Ok(())
        }
        fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
            Ok(0)
        }
        fn commit_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
            Ok(())
        }
        fn abort_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
            Ok(())
        }
        fn savepoint_depth(&self) -> u32 {
            0
        }
        fn commit_raw(self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError> {
            Ok((CommitReceipt { txnid: 0, roots_sha256: [0; 32] }, ()))
        }
        fn abort(self) {}
    }

    impl KvStore for DummyStore {
        type RoTxn<'a>
            = DummyRw
        where
            Self: 'a;
        type DirectRoTxn<'a> = DummyRw;
        type RwTxn<'a>
            = DummyRw
        where
            Self: 'a;
        type OwnedRwTxn = DummyRw;
        type MapReadGuard = ();
        type MapWriteGuard<'a>
            = ()
        where
            Self: 'a;
        type DurablePinToken<'a>
            = ()
        where
            Self: 'a;
        fn lock_map_read(&self) -> Self::MapReadGuard {}
        fn lock_map_write(&self) -> Self::MapWriteGuard<'_> {}
        fn prepare_durable_pin<'a>(
            &'a self,
            _map_guard: &'a Self::MapReadGuard,
        ) -> Result<Self::DurablePinToken<'a>, StorageError> {
            Ok(())
        }
        fn prepare_durable_pin_under_write<'a>(
            &'a self,
            _map_guard: &'a Self::MapWriteGuard<'_>,
        ) -> Result<Self::DurablePinToken<'a>, StorageError> {
            Ok(())
        }
        fn pin_txnid(_token: &Self::DurablePinToken<'_>) -> u64 {
            0
        }
        fn install_durable_pin<'a>(&'a self, _token: Self::DurablePinToken<'a>) {}
        fn lock_scope_id(&self) -> crate::locks::LockScopeId {
            crate::locks::LockScopeId::DEFAULT
        }
        fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError> {
            Ok(DummyRw)
        }
        fn with_read<R, E, F>(&self, f: F) -> Result<R, E>
        where
            E: From<StorageError>,
            F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>,
        {
            f(&DummyRw)
        }
        fn open_subdb_ro(
            &self,
            _txn: &Self::RoTxn<'_>,
            _name: &str,
            _flags: DbFlags,
        ) -> Result<Option<SubDbHandle>, StorageError> {
            Ok(None)
        }
        fn begin_write(&self, _map_guard: Self::MapReadGuard) -> Result<Self::RwTxn<'_>, StorageError> {
            Ok(DummyRw)
        }
        fn begin_write_owned(&self, _map_guard: Self::MapReadGuard) -> Result<Self::OwnedRwTxn, StorageError> {
            Ok(DummyRw)
        }
        fn sync(&self, _map_guard: &Self::MapReadGuard) -> Result<(), StorageError> {
            Ok(())
        }
        fn sync_under_write(&self, _map_guard: &Self::MapWriteGuard<'_>) -> Result<(), StorageError> {
            Ok(())
        }
        fn grow_map_locked(
            &self,
            _map_guard: &Self::MapWriteGuard<'_>,
            _new_size: Option<usize>,
            _pin_after: bool,
        ) -> Result<usize, StorageError> {
            Ok(4096)
        }
        fn adopt_resized_map_locked(
            &self,
            _map_guard: &Self::MapWriteGuard<'_>,
            _pin_after: bool,
        ) -> Result<usize, StorageError> {
            Ok(4096)
        }
        fn last_txnid(&self) -> Result<u64, StorageError> {
            Ok(0)
        }
        fn roots_sha256(&self) -> Result<[u8; 32], StorageError> {
            Ok([0; 32])
        }
        fn map_size(&self) -> usize {
            4096
        }
        fn page_size(&self) -> usize {
            4096
        }
    }

    #[test]
    fn default_kv_store_rollback_and_backpressure_methods() {
        let store = DummyStore;
        assert!(!store.has_native_durability());
        assert_eq!(DummyRw.reads_from_seq(), None);
        assert_eq!(DummyRw.commit_seq_override(), None);
        assert!(DummyRw.unit_poison_error().is_none());
        let slot = crate::durability::SyncSlot {
            seq: 0,
            txnid: 0,
            boot_id: crate::vfs::BootId([0; 16]),
            roots_sha256: [0; 32],
            sealed_meta: None,
        };
        assert!(matches!(
            store.rollback_to_sealed_meta(&(), &slot),
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::Unsupported
        ));
        assert_eq!(store.freelist_bytes_for_backpressure(&()).unwrap(), (0, 0));
    }

    #[test]
    fn native_durability_gate_commit_sync_copy_and_txn_forwarding() {
        use crate::durability::{DurabilityGate, DurabilityMode};
        use crate::locks::sync::{Arc, AtomicBool, AtomicUsize, Ordering};
        use crate::vfs::OsVfs;

        #[derive(Clone, Default)]
        struct NativeCounters {
            syncs: Arc<AtomicUsize>,
            synced_seq: Arc<std::sync::atomic::AtomicU64>,
            copies: Arc<AtomicUsize>,
            maintains: Arc<AtomicBool>,
            replaced: Arc<AtomicBool>,
            delete_ranges: Arc<AtomicUsize>,
        }

        struct NativeRw {
            counters: NativeCounters,
            poison: bool,
        }
        impl KvRead for NativeRw {
            type Cursor<'a> = DummyCursor;
            fn get(&self, _db: SubDbHandle, _key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
                Ok(None)
            }
            fn cursor(&self, _db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
                Ok(DummyCursor)
            }
            fn entries(&self, _db: SubDbHandle) -> Result<u64, StorageError> {
                Ok(0)
            }
            fn txnid(&self) -> u64 {
                7
            }
            fn open_subdb_existing(&self, _name: &str, _flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
                Ok(None)
            }
        }
        impl KvWrite for NativeRw {
            type MapReadGuard = ();
            fn open_subdb(&mut self, _name: &str, _flags: DbFlags) -> Result<SubDbHandle, StorageError> {
                Ok(SubDbHandle::from_raw(1))
            }
            fn put(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<(), StorageError> {
                Ok(())
            }
            fn put_no_overwrite(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<bool, StorageError> {
                Ok(true)
            }
            fn del(&mut self, _db: SubDbHandle, _key: &[u8]) -> Result<bool, StorageError> {
                Ok(false)
            }
            fn truncate(&mut self, _db: SubDbHandle) -> Result<(), StorageError> {
                Ok(())
            }
            fn delete_range(
                &mut self,
                _db: SubDbHandle,
                _start: Bound<&[u8]>,
                _end: Bound<&[u8]>,
            ) -> Result<u64, StorageError> {
                self.counters.delete_ranges.fetch_add(1, Ordering::SeqCst);
                Ok(3)
            }
            fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
                Ok(0)
            }
            fn commit_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                Ok(())
            }
            fn abort_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                Ok(())
            }
            fn savepoint_depth(&self) -> u32 {
                0
            }
            fn commit_seq_override(&self) -> Option<u64> {
                Some(42)
            }
            fn unit_poison_error(&self) -> Option<StorageError> {
                self.poison.then(|| StorageError::WriteConflict("poison".into()))
            }
            fn mark_maintains(&mut self) -> Result<(), StorageError> {
                self.counters.maintains.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn replace_subdb_sorted(
                &mut self,
                _db: SubDbHandle,
                entries: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>>,
            ) -> Result<(), StorageError> {
                for item in entries {
                    let _ = item?;
                }
                self.counters.replaced.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn commit_raw(self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError> {
                Ok((CommitReceipt { txnid: 42, roots_sha256: [0; 32] }, ()))
            }
            fn abort(self) {}
        }

        struct NativeStore {
            counters: NativeCounters,
            poison: bool,
        }
        impl KvStore for NativeStore {
            type RoTxn<'a> = NativeRw;
            type DirectRoTxn<'a> = NativeRw;
            type RwTxn<'a> = NativeRw;
            type OwnedRwTxn = NativeRw;
            type MapReadGuard = ();
            type MapWriteGuard<'a> = ();
            type DurablePinToken<'a> = ();
            fn has_native_durability(&self) -> bool {
                true
            }
            fn lock_map_read(&self) -> Self::MapReadGuard {}
            fn lock_map_write(&self) -> Self::MapWriteGuard<'_> {}
            fn prepare_durable_pin<'a>(
                &'a self,
                _map_guard: &'a Self::MapReadGuard,
            ) -> Result<Self::DurablePinToken<'a>, StorageError> {
                Ok(())
            }
            fn prepare_durable_pin_under_write<'a>(
                &'a self,
                _map_guard: &'a Self::MapWriteGuard<'_>,
            ) -> Result<Self::DurablePinToken<'a>, StorageError> {
                Ok(())
            }
            fn pin_txnid(_token: &Self::DurablePinToken<'_>) -> u64 {
                0
            }
            fn install_durable_pin<'a>(&'a self, _token: Self::DurablePinToken<'a>) {}
            fn lock_scope_id(&self) -> crate::locks::LockScopeId {
                crate::locks::LockScopeId::DEFAULT
            }
            fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError> {
                Ok(NativeRw { counters: self.counters.clone(), poison: self.poison })
            }
            fn with_read<R, E, F>(&self, f: F) -> Result<R, E>
            where
                E: From<StorageError>,
                F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> Result<R, E>,
            {
                let ro = self.begin_read()?;
                f(&ro)
            }
            fn open_subdb_ro(
                &self,
                _txn: &Self::RoTxn<'_>,
                _name: &str,
                _flags: DbFlags,
            ) -> Result<Option<SubDbHandle>, StorageError> {
                Ok(None)
            }
            fn begin_write(&self, _map_guard: Self::MapReadGuard) -> Result<Self::RwTxn<'_>, StorageError> {
                Ok(NativeRw { counters: self.counters.clone(), poison: self.poison })
            }
            fn begin_write_owned(&self, _map_guard: Self::MapReadGuard) -> Result<Self::OwnedRwTxn, StorageError> {
                Ok(NativeRw { counters: self.counters.clone(), poison: self.poison })
            }
            fn sync(&self, _map_guard: &Self::MapReadGuard) -> Result<(), StorageError> {
                self.counters.syncs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn sync_seq(&self, _map_guard: &Self::MapReadGuard, seq: u64) -> Result<(), StorageError> {
                self.counters.syncs.fetch_add(1, Ordering::SeqCst);
                self.counters.synced_seq.store(seq, Ordering::SeqCst);
                Ok(())
            }
            fn sync_under_write(&self, _map_guard: &Self::MapWriteGuard<'_>) -> Result<(), StorageError> {
                self.counters.syncs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn grow_map_locked(
                &self,
                _map_guard: &Self::MapWriteGuard<'_>,
                _new_size: Option<usize>,
                _pin_after: bool,
            ) -> Result<usize, StorageError> {
                Ok(4096)
            }
            fn adopt_resized_map_locked(
                &self,
                _map_guard: &Self::MapWriteGuard<'_>,
                _pin_after: bool,
            ) -> Result<usize, StorageError> {
                Ok(4096)
            }
            fn last_txnid(&self) -> Result<u64, StorageError> {
                Ok(7)
            }
            fn roots_sha256(&self) -> Result<[u8; 32], StorageError> {
                Ok([0; 32])
            }
            fn map_size(&self) -> usize {
                4096
            }
            fn page_size(&self) -> usize {
                4096
            }
            fn copy_compacted(&self, _target_dir: &std::path::Path) -> Result<CommitReceipt, StorageError> {
                self.counters.copies.fetch_add(1, Ordering::SeqCst);
                Ok(CommitReceipt { txnid: 7, roots_sha256: [0; 32] })
            }
        }

        let dir = std::env::temp_dir().join("elmdb_native_dummy_gate");
        let counters = NativeCounters::default();
        let (gate, _) = DurabilityGate::new_unrecovered_with_options(
            NativeStore { counters: counters.clone(), poison: true },
            OsVfs::new(),
            &dir,
            DurabilityMode::Grouped,
            false,
        )
        .recover()
        .unwrap();

        // Grouped + force_sync=false does NOT sync; Grouped + force_sync=true DOES sync.
        let mut w1 = gate.begin_write().unwrap();
        assert!(w1.rank(SubDbHandle::from_raw(1), b"a").unwrap().is_none());
        assert!(w1.select(SubDbHandle::from_raw(1), 0).unwrap().is_none());
        assert_eq!(w1.commit_seq_override(), Some(42));
        assert!(matches!(w1.unit_poison_error(), Some(StorageError::WriteConflict(_))));
        w1.mark_maintains().unwrap();
        let mut empty = std::iter::empty();
        w1.replace_subdb_sorted(SubDbHandle::from_raw(1), &mut empty).unwrap();
        let (_, durable1) = w1.commit_with_sync(false).unwrap();
        assert!(!durable1);
        assert_eq!(counters.syncs.load(Ordering::SeqCst), 0);
        assert!(counters.maintains.load(Ordering::SeqCst));
        assert!(counters.replaced.load(Ordering::SeqCst));

        let w2 = gate.begin_write().unwrap();
        let (_, durable2) = w2.commit_with_sync(true).unwrap();
        assert!(durable2);
        assert_eq!(counters.syncs.load(Ordering::SeqCst), 1);
        assert_eq!(counters.synced_seq.load(Ordering::SeqCst), 42);

        let mut w3 = gate.begin_write().unwrap();
        assert_eq!(
            KvMut::delete_range(&mut w3, SubDbHandle::from_raw(1), Bound::Unbounded, Bound::Unbounded).unwrap(),
            3
        );
        assert_eq!(counters.delete_ranges.load(Ordering::SeqCst), 1);
        w3.abort();

        // grow_map on native durability returns map_size without syncing.
        assert_eq!(gate.grow_map(None).unwrap(), 4096);
        assert_eq!(counters.syncs.load(Ordering::SeqCst), 1);

        gate.copy_compacted(&dir).unwrap();
        assert_eq!(counters.copies.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn with_savepoint_breaks_on_abort_savepoint_error() {
        struct FailingAbortRw {
            depth: u32,
            abort_calls: usize,
        }
        impl KvRead for FailingAbortRw {
            type Cursor<'a> = DummyCursor;
            fn get(&self, _db: SubDbHandle, _key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
                Ok(None)
            }
            fn cursor(&self, _db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
                Ok(DummyCursor)
            }
            fn entries(&self, _db: SubDbHandle) -> Result<u64, StorageError> {
                Ok(0)
            }
            fn txnid(&self) -> u64 {
                0
            }
            fn open_subdb_existing(&self, _name: &str, _flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
                Ok(None)
            }
        }
        impl KvWrite for FailingAbortRw {
            type MapReadGuard = ();
            fn open_subdb(&mut self, _name: &str, _flags: DbFlags) -> Result<SubDbHandle, StorageError> {
                Ok(SubDbHandle::from_raw(0))
            }
            fn put(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<(), StorageError> {
                Ok(())
            }
            fn put_no_overwrite(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<bool, StorageError> {
                Ok(true)
            }
            fn del(&mut self, _db: SubDbHandle, _key: &[u8]) -> Result<bool, StorageError> {
                Ok(false)
            }
            fn truncate(&mut self, _db: SubDbHandle) -> Result<(), StorageError> {
                Ok(())
            }
            fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
                self.depth += 1;
                Ok(self.depth)
            }
            fn commit_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                Err(StorageError::Closed)
            }
            fn abort_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                self.abort_calls += 1;
                Err(StorageError::Closed)
            }
            fn savepoint_depth(&self) -> u32 {
                self.depth
            }
            fn commit_raw(self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError> {
                Ok((CommitReceipt { txnid: 0, roots_sha256: [0; 32] }, ()))
            }
            fn abort(self) {}
        }

        let mut rw = FailingAbortRw { depth: 0, abort_calls: 0 };
        let res = crate::kv::with_savepoint(&mut rw, |_| Err::<(), StorageError>(StorageError::Closed));
        assert!(res.is_err());
        assert_eq!(rw.abort_calls, 1, "Guard::drop must break on abort_savepoint Err instead of spinning");

        // When `f` returns `Ok(())` and `commit_savepoint` fails, `with_savepoint` must unwind via `abort_savepoint`.
        let mut rw2 = FailingAbortRw { depth: 0, abort_calls: 0 };
        let res2 = crate::kv::with_savepoint(&mut rw2, |_| Ok::<(), StorageError>(()));
        assert!(res2.is_err());
        assert_eq!(rw2.abort_calls, 1, "Guard::drop must unwind savepoint when commit_savepoint fails");

        // Passing `with_savepoint` disarms Guard (zero aborts), and failing nested savepoint unwinds all depths >= depth.
        struct OkSavepointRw {
            depth: u32,
            abort_calls: usize,
        }
        impl KvRead for OkSavepointRw {
            type Cursor<'a> = DummyCursor;
            fn get(&self, _db: SubDbHandle, _key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
                Ok(None)
            }
            fn cursor(&self, _db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
                Ok(DummyCursor)
            }
            fn entries(&self, _db: SubDbHandle) -> Result<u64, StorageError> {
                Ok(0)
            }
            fn txnid(&self) -> u64 {
                0
            }
            fn open_subdb_existing(&self, _name: &str, _flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
                Ok(None)
            }
        }
        impl KvWrite for OkSavepointRw {
            type MapReadGuard = ();
            fn open_subdb(&mut self, _name: &str, _flags: DbFlags) -> Result<SubDbHandle, StorageError> {
                Ok(SubDbHandle::from_raw(0))
            }
            fn put(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<(), StorageError> {
                Ok(())
            }
            fn put_no_overwrite(&mut self, _db: SubDbHandle, _key: &[u8], _val: &[u8]) -> Result<bool, StorageError> {
                Ok(true)
            }
            fn del(&mut self, _db: SubDbHandle, _key: &[u8]) -> Result<bool, StorageError> {
                Ok(false)
            }
            fn truncate(&mut self, _db: SubDbHandle) -> Result<(), StorageError> {
                Ok(())
            }
            fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
                self.depth += 1;
                Ok(self.depth)
            }
            fn commit_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                self.depth -= 1;
                Ok(())
            }
            fn abort_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                self.abort_calls += 1;
                self.depth -= 1;
                Ok(())
            }
            fn savepoint_depth(&self) -> u32 {
                self.depth
            }
            fn commit_raw(self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError> {
                Ok((CommitReceipt { txnid: 0, roots_sha256: [0; 32] }, ()))
            }
            fn abort(self) {}
        }
        let mut rw_ok = OkSavepointRw { depth: 0, abort_calls: 0 };
        let val = crate::kv::with_savepoint(&mut rw_ok, |_| Ok::<u32, StorageError>(42)).unwrap();
        assert_eq!(val, 42);
        assert_eq!(rw_ok.depth, 0);
        assert_eq!(rw_ok.abort_calls, 0, "armed=false on Ok must not abort");

        let nested_res = crate::kv::with_savepoint(&mut rw_ok, |tx| {
            let _ = tx.begin_savepoint()?;
            Err::<(), StorageError>(StorageError::Closed)
        });
        assert!(nested_res.is_err());
        assert_eq!(rw_ok.depth, 0, "Guard::drop must unwind all nested depths >= depth");
        assert_eq!(rw_ok.abort_calls, 2);
    }

    #[test]
    fn stage1a_collect_keys_delete_range_sync_seq_and_native_durability_unit_tests() {
        use crate::durability::{DurabilityGate, DurabilityMode};
        use crate::vfs::OsVfs;
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

        struct MemCursor {
            entries: Vec<(Vec<u8>, Vec<u8>)>,
            pos: Option<usize>,
        }
        impl<'a> KvCursor<'a> for MemCursor {
            fn first(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
                if self.entries.is_empty() {
                    self.pos = None;
                    return Ok(None);
                }
                self.pos = Some(0);
                let (k, v) = &self.entries[0];
                Ok(Some((KvBytes::Owned(k.clone()), KvBytes::Owned(v.clone()))))
            }
            fn last(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
                if self.entries.is_empty() {
                    self.pos = None;
                    return Ok(None);
                }
                let last = self.entries.len() - 1;
                self.pos = Some(last);
                let (k, v) = &self.entries[last];
                Ok(Some((KvBytes::Owned(k.clone()), KvBytes::Owned(v.clone()))))
            }
            fn seek_ge(&mut self, key: &[u8]) -> Result<Option<KvEntry<'a>>, StorageError> {
                let idx = self.entries.partition_point(|(k, _)| k.as_slice() < key);
                if idx >= self.entries.len() {
                    self.pos = None;
                    return Ok(None);
                }
                self.pos = Some(idx);
                let (k, v) = &self.entries[idx];
                Ok(Some((KvBytes::Owned(k.clone()), KvBytes::Owned(v.clone()))))
            }
            fn seek_exact(&mut self, key: &[u8]) -> Result<Option<KvBytes<'a>>, StorageError> {
                let idx = self.entries.partition_point(|(k, _)| k.as_slice() < key);
                if idx >= self.entries.len() || self.entries[idx].0.as_slice() != key {
                    self.pos = None;
                    return Ok(None);
                }
                self.pos = Some(idx);
                Ok(Some(KvBytes::Owned(self.entries[idx].1.clone())))
            }
            fn next(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
                let Some(p) = self.pos else { return Ok(None) };
                let next = p + 1;
                if next >= self.entries.len() {
                    self.pos = None;
                    return Ok(None);
                }
                self.pos = Some(next);
                let (k, v) = &self.entries[next];
                Ok(Some((KvBytes::Owned(k.clone()), KvBytes::Owned(v.clone()))))
            }
            fn prev(&mut self) -> Result<Option<KvEntry<'a>>, StorageError> {
                let Some(p) = self.pos else { return Ok(None) };
                if p == 0 {
                    self.pos = None;
                    return Ok(None);
                }
                let prev = p - 1;
                self.pos = Some(prev);
                let (k, v) = &self.entries[prev];
                Ok(Some((KvBytes::Owned(k.clone()), KvBytes::Owned(v.clone()))))
            }
        }

        struct MemRw {
            map: BTreeMap<Vec<u8>, Vec<u8>>,
            int_key: bool,
            fail_commit_io: bool,
            fail_abort: bool,
            sp_depth: u32,
            abort_calls: Arc<AtomicUsize>,
        }
        impl KvRead for MemRw {
            type Cursor<'a> = MemCursor;
            fn get(&self, _db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
                Ok(self.map.get(key).map(|v| KvBytes::Borrowed(v)))
            }
            fn cursor(&self, _db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
                Ok(MemCursor { entries: self.map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(), pos: None })
            }
            fn entries(&self, _db: SubDbHandle) -> Result<u64, StorageError> {
                Ok(self.map.len() as u64)
            }
            fn txnid(&self) -> u64 {
                99
            }
            fn open_subdb_existing(&self, name: &str, _flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
                if name == "missing" { Ok(None) } else { Ok(Some(SubDbHandle::from_raw(1))) }
            }
            fn is_integer_key(&self, _db: SubDbHandle) -> Result<bool, StorageError> {
                Ok(self.int_key)
            }
        }
        impl KvWrite for MemRw {
            type MapReadGuard = ();
            fn open_subdb(&mut self, _name: &str, _flags: DbFlags) -> Result<SubDbHandle, StorageError> {
                Ok(SubDbHandle::from_raw(1))
            }
            fn put(&mut self, _db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
                self.map.insert(key.to_vec(), val.to_vec());
                Ok(())
            }
            fn put_no_overwrite(&mut self, _db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
                if self.map.contains_key(key) {
                    return Ok(false);
                }
                self.map.insert(key.to_vec(), val.to_vec());
                Ok(true)
            }
            fn del(&mut self, _db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
                Ok(self.map.remove(key).is_some())
            }
            fn truncate(&mut self, _db: SubDbHandle) -> Result<(), StorageError> {
                self.map.clear();
                Ok(())
            }
            fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
                self.sp_depth += 1;
                Ok(self.sp_depth)
            }
            fn commit_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                if self.fail_abort {
                    return Err(StorageError::Closed);
                }
                self.sp_depth -= 1;
                Ok(())
            }
            fn abort_savepoint(&mut self, _depth: u32) -> Result<(), StorageError> {
                self.abort_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_abort {
                    return Err(StorageError::Closed);
                }
                self.sp_depth -= 1;
                Ok(())
            }
            fn savepoint_depth(&self) -> u32 {
                self.sp_depth
            }
            fn commit_raw(self) -> Result<(CommitReceipt, Self::MapReadGuard), StorageError> {
                if self.fail_commit_io {
                    return Err(StorageError::Io(std::io::Error::other("simulated commit io")));
                }
                Ok((CommitReceipt { txnid: 99, roots_sha256: [0; 32] }, ()))
            }
            fn abort(self) {}
        }
        impl KvMut for MemRw {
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
        }

        // 1. Exercise `collect_keys_in_range` + default `KvWrite::delete_range` across bounds and integer-key validation.
        let sub = SubDbHandle::from_raw(1);
        let mut rw = MemRw {
            map: BTreeMap::from([
                (b"a".to_vec(), b"1".to_vec()),
                (b"b".to_vec(), b"2".to_vec()),
                (b"c".to_vec(), b"3".to_vec()),
                (b"d".to_vec(), b"4".to_vec()),
                (b"e".to_vec(), b"5".to_vec()),
            ]),
            int_key: false,
            fail_commit_io: false,
            fail_abort: false,
            sp_depth: 0,
            abort_calls: Arc::new(AtomicUsize::new(0)),
        };
        assert_eq!(
            collect_keys_in_range(&rw, sub, Bound::Excluded(&b"a"[..]), Bound::Included(&b"c"[..])).unwrap(),
            vec![b"b".to_vec(), b"c".to_vec()]
        );
        assert_eq!(
            collect_keys_in_range(&rw, sub, Bound::Included(&b"d"[..]), Bound::Excluded(&b"b"[..])).unwrap(),
            Vec::<Vec<u8>>::new()
        );
        assert_eq!(
            collect_keys_in_range(&rw, sub, Bound::Included(&b"b"[..]), Bound::Excluded(&b"b"[..])).unwrap(),
            Vec::<Vec<u8>>::new()
        );
        assert_eq!(
            collect_keys_in_range(&rw, sub, Bound::Excluded(&b"b"[..]), Bound::Included(&b"b"[..])).unwrap(),
            Vec::<Vec<u8>>::new()
        );
        assert_eq!(
            collect_keys_in_range(&rw, sub, Bound::Unbounded, Bound::Excluded(&b"b"[..])).unwrap(),
            vec![b"a".to_vec()]
        );
        // Default `KvWrite::delete_range` deletes `[b, d)` = 2 keys.
        assert_eq!(
            KvWrite::delete_range(&mut rw, sub, Bound::Included(&b"b"[..]), Bound::Excluded(&b"d"[..])).unwrap(),
            2
        );
        assert_eq!(rw.map.keys().cloned().collect::<Vec<_>>(), vec![b"a".to_vec(), b"d".to_vec(), b"e".to_vec()]);
        // Default `KvWrite::drop_subdb` & `KvMut::drop_subdb`: returns true and truncates when existing,
        // false when missing (kills default impl mutants).
        assert!(!KvWrite::drop_subdb(&mut rw, "missing").unwrap());
        assert!(!rw.map.is_empty());
        assert!(KvWrite::drop_subdb(&mut rw, "present").unwrap());
        assert!(rw.map.is_empty());
        rw.map.insert(b"k".to_vec(), b"v".to_vec());
        assert!(!KvMut::drop_subdb(&mut rw, "missing").unwrap());
        assert!(!rw.map.is_empty());
        assert!(KvMut::drop_subdb(&mut rw, "present").unwrap());
        assert!(rw.map.is_empty());
        // Integer-key validation rejects non-8-byte bounds and accepts valid 8-byte native-endian bounds.
        rw.int_key = true;
        rw.map = BTreeMap::from([
            (1u64.to_ne_bytes().to_vec(), b"1".to_vec()),
            (2u64.to_ne_bytes().to_vec(), b"2".to_vec()),
        ]);
        assert!(matches!(
            collect_keys_in_range(&rw, sub, Bound::Included(&b"short"[..]), Bound::Unbounded),
            Err(StorageError::BadValSize { len: 5 })
        ));
        assert!(matches!(
            collect_keys_in_range(&rw, sub, Bound::Excluded(&b"short"[..]), Bound::Unbounded),
            Err(StorageError::BadValSize { len: 5 })
        ));
        assert!(matches!(
            collect_keys_in_range(&rw, sub, Bound::Unbounded, Bound::Included(&b"short"[..])),
            Err(StorageError::BadValSize { len: 5 })
        ));
        assert!(matches!(
            collect_keys_in_range(&rw, sub, Bound::Unbounded, Bound::Excluded(&b"short"[..])),
            Err(StorageError::BadValSize { len: 5 })
        ));
        assert_eq!(
            collect_keys_in_range(
                &rw,
                sub,
                Bound::Included(&1u64.to_ne_bytes()[..]),
                Bound::Included(&2u64.to_ne_bytes()[..]),
            )
            .unwrap()
            .len(),
            2
        );
        assert_eq!(
            collect_keys_in_range(
                &rw,
                sub,
                Bound::Included(&1u64.to_ne_bytes()[..]),
                Bound::Excluded(&2u64.to_ne_bytes()[..]),
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(collect_keys_in_range(&rw, sub, Bound::Unbounded, Bound::Unbounded).unwrap().len(), 2);
        // Corrupt stored key length inside integer-key sub-DB returns Corrupted.
        rw.map.insert(b"bad".to_vec(), b"x".to_vec());
        assert!(matches!(
            collect_keys_in_range(&rw, sub, Bound::Unbounded, Bound::Included(&2u64.to_ne_bytes()[..])),
            Err(StorageError::Corrupted(_))
        ));

        // 2. Default `KvStore::sync_seq` delegates to `sync()`, and `DurabilityGate` `Strict` + native vs non-native poison/fsync-marker behavior.
        struct TestStore {
            native: bool,
            fail_commit_io: Arc<AtomicBool>,
            fail_abort: Arc<AtomicBool>,
            abort_calls: Arc<AtomicUsize>,
            sync_calls: Arc<AtomicUsize>,
            synced_seq: Arc<AtomicU64>,
        }
        impl KvStore for TestStore {
            type RoTxn<'a> = MemRw;
            type DirectRoTxn<'a> = MemRw;
            type RwTxn<'a> = MemRw;
            type OwnedRwTxn = MemRw;
            type MapReadGuard = ();
            type MapWriteGuard<'a> = ();
            type DurablePinToken<'a> = ();
            fn has_native_durability(&self) -> bool {
                self.native
            }
            fn lock_map_read(&self) -> Self::MapReadGuard {}
            fn lock_map_write(&self) -> Self::MapWriteGuard<'_> {}
            fn prepare_durable_pin<'a>(&'a self, _: &'a Self::MapReadGuard) -> Result<(), StorageError> {
                Ok(())
            }
            fn prepare_durable_pin_under_write<'a>(
                &'a self,
                _: &'a Self::MapWriteGuard<'_>,
            ) -> Result<(), StorageError> {
                Ok(())
            }
            fn pin_txnid(_: &()) -> u64 {
                0
            }
            fn install_durable_pin(&self, _: ()) {}
            fn lock_scope_id(&self) -> crate::locks::LockScopeId {
                crate::locks::LockScopeId::DEFAULT
            }
            fn begin_read(&self) -> Result<MemRw, StorageError> {
                Ok(MemRw {
                    map: BTreeMap::new(),
                    int_key: false,
                    fail_commit_io: false,
                    fail_abort: false,
                    sp_depth: 0,
                    abort_calls: Arc::clone(&self.abort_calls),
                })
            }
            fn with_read<R, E: From<StorageError>, F: FnOnce(&MemRw) -> Result<R, E>>(&self, f: F) -> Result<R, E> {
                let r = self.begin_read()?;
                f(&r)
            }
            fn open_subdb_ro(&self, _: &MemRw, _: &str, _: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
                Ok(Some(SubDbHandle::from_raw(1)))
            }
            fn begin_write(&self, _: ()) -> Result<MemRw, StorageError> {
                Ok(MemRw {
                    map: BTreeMap::from([(b"x".to_vec(), b"1".to_vec())]),
                    int_key: false,
                    fail_commit_io: self.fail_commit_io.load(Ordering::SeqCst),
                    fail_abort: self.fail_abort.load(Ordering::SeqCst),
                    sp_depth: 0,
                    abort_calls: Arc::clone(&self.abort_calls),
                })
            }
            fn begin_write_owned(&self, _: ()) -> Result<MemRw, StorageError> {
                self.begin_write(())
            }
            fn sync(&self, _: &()) -> Result<(), StorageError> {
                self.sync_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn sync_seq(&self, guard: &(), seq: u64) -> Result<(), StorageError> {
                self.synced_seq.store(seq, Ordering::SeqCst);
                if self.native {
                    self.sync_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                } else {
                    self.sync(guard)
                }
            }
            fn sync_under_write(&self, _: &()) -> Result<(), StorageError> {
                Ok(())
            }
            fn grow_map_locked(&self, _: &(), _: Option<usize>, _: bool) -> Result<usize, StorageError> {
                Ok(4096)
            }
            fn adopt_resized_map_locked(&self, _: &(), _: bool) -> Result<usize, StorageError> {
                Ok(4096)
            }
            fn last_txnid(&self) -> Result<u64, StorageError> {
                Ok(if self.native { 99 } else { 0 })
            }
            fn roots_sha256(&self) -> Result<[u8; 32], StorageError> {
                Ok([0; 32])
            }
            fn map_size(&self) -> usize {
                4096
            }
            fn page_size(&self) -> usize {
                4096
            }
        }

        // Default `KvStore::sync_seq` delegates to `sync()` (verified via counter on a store not overriding `sync_seq`).
        struct DefaultSyncSeqStore(AtomicUsize);
        impl KvStore for DefaultSyncSeqStore {
            type RoTxn<'a> = DummyRw;
            type DirectRoTxn<'a> = DummyRw;
            type RwTxn<'a> = DummyRw;
            type OwnedRwTxn = DummyRw;
            type MapReadGuard = ();
            type MapWriteGuard<'a> = ();
            type DurablePinToken<'a> = ();
            fn lock_map_read(&self) -> Self::MapReadGuard {}
            fn lock_map_write(&self) -> Self::MapWriteGuard<'_> {}
            fn prepare_durable_pin<'a>(&'a self, _: &'a ()) -> Result<(), StorageError> {
                Ok(())
            }
            fn prepare_durable_pin_under_write<'a>(&'a self, _: &'a ()) -> Result<(), StorageError> {
                Ok(())
            }
            fn pin_txnid(_: &()) -> u64 {
                0
            }
            fn install_durable_pin(&self, _: ()) {}
            fn lock_scope_id(&self) -> crate::locks::LockScopeId {
                crate::locks::LockScopeId::DEFAULT
            }
            fn begin_read(&self) -> Result<DummyRw, StorageError> {
                Ok(DummyRw)
            }
            fn with_read<R, E: From<StorageError>, F: FnOnce(&DummyRw) -> Result<R, E>>(&self, f: F) -> Result<R, E> {
                f(&DummyRw)
            }
            fn open_subdb_ro(&self, _: &DummyRw, _: &str, _: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
                Ok(None)
            }
            fn begin_write(&self, _: ()) -> Result<DummyRw, StorageError> {
                Ok(DummyRw)
            }
            fn begin_write_owned(&self, _: ()) -> Result<DummyRw, StorageError> {
                Ok(DummyRw)
            }
            fn sync(&self, _: &()) -> Result<(), StorageError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn sync_under_write(&self, _: &()) -> Result<(), StorageError> {
                Ok(())
            }
            fn grow_map_locked(&self, _: &(), _: Option<usize>, _: bool) -> Result<usize, StorageError> {
                Ok(4096)
            }
            fn adopt_resized_map_locked(&self, _: &(), _: bool) -> Result<usize, StorageError> {
                Ok(4096)
            }
            fn last_txnid(&self) -> Result<u64, StorageError> {
                Ok(0)
            }
            fn roots_sha256(&self) -> Result<[u8; 32], StorageError> {
                Ok([0; 32])
            }
            fn map_size(&self) -> usize {
                4096
            }
            fn page_size(&self) -> usize {
                4096
            }
        }
        let default_sync_store = DefaultSyncSeqStore(AtomicUsize::new(0));
        default_sync_store.sync_seq(&(), 123).unwrap();
        assert_eq!(default_sync_store.0.load(Ordering::SeqCst), 1, "default sync_seq must delegate to sync()");

        // Native durability + Strict mode: `commit_with_sync` calls `sync_seq(99)`, `Owned` `delete_range` works,
        // `GatedWriteTxn::with_savepoint` breaks on `abort_savepoint` Err, and commit Io error skips `.elmdb-fsync-failed`.
        let dir_native = tempfile::tempdir().unwrap();
        let fail_io = Arc::new(AtomicBool::new(false));
        let fail_abort = Arc::new(AtomicBool::new(false));
        let abort_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let synced_seq = Arc::new(AtomicU64::new(0));
        let (gate_native, _) = DurabilityGate::open(
            TestStore {
                native: true,
                fail_commit_io: Arc::clone(&fail_io),
                fail_abort: Arc::clone(&fail_abort),
                abort_calls: Arc::clone(&abort_calls),
                sync_calls: Arc::clone(&sync_calls),
                synced_seq: Arc::clone(&synced_seq),
            },
            OsVfs::new(),
            dir_native.path(),
            DurabilityMode::Strict,
        )
        .unwrap();
        let gate_native = Arc::new(gate_native);

        // Owned GatedWriteTxn delete_range + drop_subdb (Owned & Borrowed + KvMut + KvWrite default) + Strict commit calls sync_seq(99).
        let mut owned = gate_native.begin_write_owned().unwrap();
        assert_eq!(KvMut::delete_range(&mut owned, sub, Bound::Unbounded, Bound::Unbounded).unwrap(), 1);
        owned.put(sub, b"k_drop", b"v_drop").unwrap();
        assert!(owned.drop_subdb("idx/1/0").unwrap());
        assert_eq!(owned.entries(sub).unwrap(), 0, "default KvWrite::drop_subdb must truncate existing subdb");
        assert!(!owned.drop_subdb("missing").unwrap());
        owned.put(sub, b"k_drop2", b"v_drop2").unwrap();
        assert!(KvMut::drop_subdb(&mut owned, "idx/1/0").unwrap());
        assert_eq!(owned.entries(sub).unwrap(), 0);
        assert!(!KvMut::drop_subdb(&mut owned, "missing").unwrap());
        let (_, dur) = owned.commit_with_sync(false).unwrap();
        assert!(dur);
        assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
        assert_eq!(synced_seq.load(Ordering::SeqCst), 99);

        // Borrowed GatedWriteTxn drop_subdb (direct + KvMut) + MemRw default KvMut::drop_subdb.
        {
            let mut borrowed = gate_native.begin_write().unwrap();
            borrowed.put(sub, b"kb", b"vb").unwrap();
            assert!(borrowed.drop_subdb("idx/2/0").unwrap());
            assert_eq!(borrowed.entries(sub).unwrap(), 0);
            assert!(!borrowed.drop_subdb("missing").unwrap());
            borrowed.put(sub, b"kb2", b"vb2").unwrap();
            assert!(KvMut::drop_subdb(&mut borrowed, "idx/2/0").unwrap());
            assert_eq!(borrowed.entries(sub).unwrap(), 0);
            assert!(!KvMut::drop_subdb(&mut borrowed, "missing").unwrap());
            borrowed.abort();
        }
        {
            let mut raw_mem = MemRw {
                map: BTreeMap::from([(b"x".to_vec(), b"y".to_vec())]),
                int_key: false,
                fail_commit_io: false,
                fail_abort: false,
                sp_depth: 0,
                abort_calls: Arc::new(AtomicUsize::new(0)),
            };
            assert!(KvMut::drop_subdb(&mut raw_mem, "idx/3/0").unwrap());
            assert!(raw_mem.map.is_empty());
            assert!(!KvMut::drop_subdb(&mut raw_mem, "missing").unwrap());
        }

        // GatedWriteTxn::with_savepoint breaks on abort_savepoint Err.
        fail_abort.store(true, Ordering::SeqCst);
        let mut sp_tx = gate_native.begin_write().unwrap();
        let sp_res = sp_tx.with_savepoint(|_| Err::<(), StorageError>(StorageError::Closed));
        assert!(sp_res.is_err());
        assert_eq!(abort_calls.load(Ordering::SeqCst), 1);
        sp_tx.abort();
        fail_abort.store(false, Ordering::SeqCst);

        // Commit Io error on native durability MUST NOT write `.elmdb-fsync-failed` or poison gate.
        fail_io.store(true, Ordering::SeqCst);
        assert!(matches!(gate_native.begin_write().unwrap().commit_with_sync(false), Err(StorageError::Io(_))));
        assert!(matches!(gate_native.begin_write().unwrap().commit_staging_chunk(), Err(StorageError::Io(_))));
        assert!(!dir_native.path().join(".elmdb-fsync-failed").exists());
        fail_io.store(false, Ordering::SeqCst);
        assert!(gate_native.begin_write().unwrap().commit().is_ok());

        // Non-native durability commit Io error STILL writes `.elmdb-fsync-failed` and poisons gate.
        let dir_lmdb = tempfile::tempdir().unwrap();
        let fail_io_lmdb = Arc::new(AtomicBool::new(true));
        let (gate_lmdb, _) = DurabilityGate::open(
            TestStore {
                native: false,
                fail_commit_io: Arc::clone(&fail_io_lmdb),
                fail_abort: Arc::new(AtomicBool::new(false)),
                abort_calls: Arc::new(AtomicUsize::new(0)),
                sync_calls: Arc::new(AtomicUsize::new(0)),
                synced_seq: Arc::new(AtomicU64::new(0)),
            },
            OsVfs::new(),
            dir_lmdb.path(),
            DurabilityMode::Strict,
        )
        .unwrap();
        assert!(matches!(
            gate_lmdb.begin_write().unwrap().commit_staging_chunk(),
            Err(StorageError::DurabilityFailed(_))
        ));
        assert!(dir_lmdb.path().join(".elmdb-fsync-failed").exists());

        let dir_lmdb2 = tempfile::tempdir().unwrap();
        let (gate_lmdb2, _) = DurabilityGate::open(
            TestStore {
                native: false,
                fail_commit_io: Arc::new(AtomicBool::new(true)),
                fail_abort: Arc::new(AtomicBool::new(false)),
                abort_calls: Arc::new(AtomicUsize::new(0)),
                sync_calls: Arc::new(AtomicUsize::new(0)),
                synced_seq: Arc::new(AtomicU64::new(0)),
            },
            OsVfs::new(),
            dir_lmdb2.path(),
            DurabilityMode::Strict,
        )
        .unwrap();
        assert!(matches!(
            gate_lmdb2.begin_write().unwrap().commit_with_sync(false),
            Err(StorageError::DurabilityFailed(_))
        ));
        assert!(dir_lmdb2.path().join(".elmdb-fsync-failed").exists());
    }
}
