use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use elmdb_storage::{
    BootId, CommitReceipt, DbFlags, DbiPublishGate, DurabilityMode, FSYNC_FAILED_MARKER, KvStore, LockScopeId, MapGate,
    MetaLock, MetaRwLock, OrderedArcReadGuard, OrderedReadGuard, OrderedWriteGuard, OsVfs, SYNC_LOCK_NAME,
    SYNC_SIDECAR_NAME, SealedMeta, StorageError, SubDbHandle, SyncSlot, Vfs, read_best_sync_slot,
};
#[cfg(any(windows, test))]
use elmdb_storage::{DurabilityGate, KvCursor, KvRead};
use lmdb_master_sys as ffi;
#[cfg(any(target_os = "macos", windows))]
use sha2::{Digest, Sha256};

use crate::cursor::mdb_val_to_slice;
use crate::error::map_mdb_err;
use crate::meta::{
    read_active_meta_page, read_active_meta_page_stable, read_both_meta_pages, rewrite_meta_pages_to_seal,
    verify_data_file_headers,
};
use crate::txn::{LmdbRoTxn, LmdbRwTxn, count_freelist_pages_raw};

const OPEN_LOCK_NAME: &str = "elmdb.open.lock";

/// Process-wide single-open registry preventing two `MDB_env` handles from opening the same
/// LMDB directory in one process (which on POSIX breaks `fcntl` locks on `close(fd)`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum EnvIdentity {
    #[cfg(unix)]
    DevIno(u64, u64),
    #[cfg(not(unix))]
    CanonicalPath(String),
}

static OPEN_ENVS: LazyLock<Mutex<HashSet<EnvIdentity>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn env_identity(dir: &Path) -> Result<EnvIdentity, StorageError> {
    let canonical = fs::canonicalize(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(&canonical)?;
        Ok(EnvIdentity::DevIno(meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(EnvIdentity::CanonicalPath(canonical.to_string_lossy().to_ascii_lowercase()))
    }
}

/// Returns the kernel-stable 128-bit OS boot session identifier on Linux, macOS, and Windows.
///
/// - Linux: `/proc/sys/kernel/random/boot_id`
/// - macOS: `sysctlbyname("kern.bootsessionuuid")` (fallback `KERN_BOOTTIME`)
/// - Windows: `NtQuerySystemInformation(SystemTimeOfDayInformation).BootTime` hashed with domain separator
pub fn platform_boot_id() -> BootId {
    static CACHED: OnceLock<BootId> = OnceLock::new();
    *CACHED.get_or_init(|| {
        #[cfg(target_os = "linux")]
        if let Ok(text) = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            && let Some(id) = parse_uuid_boot_id(&text)
        {
            return id;
        }

        #[cfg(target_os = "macos")]
        if let Some(id) = macos_boot_id() {
            return id;
        }

        #[cfg(windows)]
        if let Some(id) = windows_boot_id() {
            return id;
        }

        elmdb_storage::Vfs::boot_id(&elmdb_storage::OsVfs::new())
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parse_uuid_boot_id(text: &str) -> Option<BootId> {
    let hex: String = text.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(BootId(out))
}

#[cfg(target_os = "macos")]
fn macos_boot_id() -> Option<BootId> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `kern.bootsessionuuid` is a valid NUL-terminated sysctl name and `buf` is writable for `len` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && len > 0 {
        let slice = &buf[..len.min(buf.len())];
        if let Ok(text) = std::str::from_utf8(slice)
            && let Some(id) = parse_uuid_boot_id(text.trim_end_matches('\0'))
        {
            return Some(id);
        }
    }
    // Fallback to `kern.boottime` (`struct timeval`) if `kern.bootsessionuuid` is unavailable.
    let mut tv = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut tv_len = std::mem::size_of::<libc::timeval>();
    // SAFETY: `kern.boottime` populates a `libc::timeval` of size `tv_len`.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut tv).cast::<libc::c_void>(),
            &mut tv_len,
            ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && tv_len == std::mem::size_of::<libc::timeval>() {
        let mut h = Sha256::new();
        h.update(b"elmdb-macos-boottime-v2");
        h.update(tv.tv_sec.to_le_bytes());
        h.update(tv.tv_usec.to_le_bytes());
        let digest = h.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&digest[..16]);
        return Some(BootId(out));
    }
    None
}

#[cfg(windows)]
fn is_valid_timeofday_query(status: i32, ret_len: u32, expected: usize) -> bool {
    status >= 0 && (ret_len as usize) >= expected
}

#[cfg(windows)]
fn windows_boot_id() -> Option<BootId> {
    #[repr(C)]
    #[allow(dead_code)]
    struct SystemTimeOfDayInformation {
        boot_time: i64,
        current_time: i64,
        time_zone_bias: i64,
        time_zone_id: u32,
        reserved: u32,
        boot_time_bias: u64,
        sleep_time_bias: u64,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut libc::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<SystemTimeOfDayInformation>::zeroed();
    let mut ret_len: u32 = 0;
    const SYSTEM_TIMEOFDAY_INFORMATION_CLASS: u32 = 3;
    // SAFETY: `info` is a valid 48-byte buffer matching `SYSTEM_TIMEOFDAY_INFORMATION`.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_TIMEOFDAY_INFORMATION_CLASS,
            info.as_mut_ptr().cast::<libc::c_void>(),
            std::mem::size_of::<SystemTimeOfDayInformation>() as u32,
            &mut ret_len,
        )
    };
    if is_valid_timeofday_query(status, ret_len, std::mem::size_of::<SystemTimeOfDayInformation>()) {
        // SAFETY: `NtQuerySystemInformation` succeeded (`NT_SUCCESS(status)`).
        let info = unsafe { info.assume_init() };
        let mut h = Sha256::new();
        h.update(b"elmdb-win-boottime-v2");
        // Subtracting `boot_time_bias` keeps the boot anchor invariant across sleep/resume & clock adjustments.
        let stable_boot = info.boot_time.wrapping_sub(info.boot_time_bias as i64);
        h.update(stable_boot.to_le_bytes());
        let digest = h.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&digest[..16]);
        return Some(BootId(out));
    }
    None
}

/// Default virtual address map reservation: 16 GiB sparse on 64-bit Unix, 64 MiB on Windows.
#[cfg(all(unix, target_pointer_width = "64"))]
pub const DEFAULT_MAP_SIZE: usize = 16 * 1024 * 1024 * 1024;
#[cfg(not(all(unix, target_pointer_width = "64")))]
pub const DEFAULT_MAP_SIZE: usize = 64 * 1024 * 1024;

pub const DEFAULT_MAX_DBS: u32 = 512;
pub const DEFAULT_MAX_READERS: u32 = 512;

/// Configuration for opening an `LmdbStore`.
#[derive(Debug, Clone)]
pub struct LmdbConfig {
    pub map_size: usize,
    pub max_dbs: u32,
    pub max_readers: u32,
    pub no_sync: bool,
    pub no_readahead: bool,
    pub read_only: bool,
}

impl Default for LmdbConfig {
    fn default() -> Self {
        Self {
            map_size: DEFAULT_MAP_SIZE,
            max_dbs: DEFAULT_MAX_DBS,
            max_readers: DEFAULT_MAX_READERS,
            no_sync: true,
            no_readahead: true,
            read_only: false,
        }
    }
}

/// Witness token proving the holder currently holds L2 `MapGate::read()` for a specific `LmdbStore`.
///
/// Field drop order ensures `_guard` releases L2 `MapGate::read_arc()` BEFORE `_env` drops its
/// `Arc<LmdbEnvInner>`, preventing `MDB_env` from being freed/reused while any guard is live.
pub struct LmdbMapReadGuard {
    _guard: OrderedArcReadGuard<()>,
    _env: Arc<LmdbEnvInner>,
    lock_scope: LockScopeId,
}

/// Witness token proving the holder currently holds exclusive L2 `MapGate::write()` for a specific `LmdbStore`.
pub struct LmdbMapWriteGuard<'a> {
    _guard: OrderedWriteGuard<'a, ()>,
    lock_scope: LockScopeId,
}

#[derive(Default)]
pub(crate) struct DbiCache {
    pub(crate) by_name: BTreeMap<String, (ffi::MDB_dbi, DbFlags)>,
    pub(crate) by_id: Vec<Option<DbFlags>>,
}

impl DbiCache {
    pub(crate) fn insert_id(&mut self, dbi: ffi::MDB_dbi, flags: DbFlags) {
        let idx = dbi as usize;
        if idx >= self.by_id.len() {
            self.by_id.resize(idx + 1, None);
        }
        self.by_id[idx] = Some(flags);
    }

    #[inline]
    pub(crate) fn get_flags(&self, dbi: ffi::MDB_dbi) -> Option<DbFlags> {
        self.by_id.get(dbi as usize).copied().flatten()
    }
}

/// Long-lived raw `MDB_RDONLY` transaction pinning the last durable snapshot `D` in `lock.mdb`
/// under `Grouped` (`MDB_NOSYNC`) mode so LMDB's freelist cannot recycle `D`'s pages across
/// subsequent unsynced commits `D+1..D+k`.
///
/// Legal across threads because `LmdbStore` opens with `MDB_NOTLS`. Does NOT hold L2 `MapGate::read()`
/// so `grow_map` / `adopt_resized_map` never deadlock; instead, both remap paths drop any active pin
/// and `assert!(slot.is_none())` under L2 `MapGate::write()` strictly before `mdb_env_set_mapsize`,
/// and immediately re-acquire a fresh pin before releasing `MapGate::write()`.
pub(crate) struct DurablePinTxn {
    raw: NonNull<ffi::MDB_txn>,
    txnid: u64,
}

// SAFETY: `LmdbStore` opens with `MDB_NOTLS`, so an `MDB_RDONLY` transaction's reader slot is
// tied to the `MDB_txn` struct rather than TLS and may be held and aborted from any synchronized thread.
unsafe impl Send for DurablePinTxn {}

impl Drop for DurablePinTxn {
    fn drop(&mut self) {
        // SAFETY: `self.raw` is a live `MDB_RDONLY` `MDB_txn` owned exclusively by this wrapper;
        // `LmdbEnvInner::drop` and both `mdb_env_set_mapsize` paths drop installed pins and forbid
        // active staged pins (`staged_pin_count == 0`) before unmapping/closing `MDB_env`.
        unsafe {
            ffi::mdb_txn_abort(self.raw.as_ptr());
        }
    }
}

/// Lifetime-bound staged `MDB_RDONLY` durable pin returned by `KvStore::prepare_durable_pin*`.
/// Borrows both `&'a LmdbEnvInner` and the caller's L2 map guard, and tracks `staged_pin_count`
/// so neither `mdb_env_close` nor `mdb_env_set_mapsize` can ever run while a staged pin is alive.
pub struct StagedDurablePin<'a> {
    inner: Option<DurablePinTxn>,
    env: &'a LmdbEnvInner,
}

impl Drop for StagedDurablePin<'_> {
    fn drop(&mut self) {
        if let Some(pin) = self.inner.take() {
            drop(pin);
            self.env.staged_pin_count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

pub(crate) struct LmdbEnvInner {
    pub(crate) env: AtomicPtr<ffi::MDB_env>,
    pub(crate) dir: PathBuf,
    pub(crate) data_mdb: PathBuf,
    pub(crate) config: LmdbConfig,
    pub(crate) map_size: AtomicUsize,
    #[cfg(windows)]
    pub(crate) read_only: bool,
    /// On Windows, LMDB maps `MDB_RDONLY` environments with `NtMapViewOfSection(msize = 0)` —
    /// strictly the file size at map time rather than `me_mapsize`. Track the pre-map file length
    /// (guaranteed lower bound on mapped bytes) so read entrypoints force a safe `MapResized`
    /// remap before dereferencing pages written past the stale view.
    #[cfg(windows)]
    pub(crate) ro_mapped_len: std::sync::atomic::AtomicU64,
    pub(crate) max_dbs: u32,
    pub(crate) page_size: usize,
    /// Per-environment debug lock-hierarchy scope ID shared with `DurabilityGate` and `Engine`.
    pub(crate) lock_scope: LockScopeId,
    /// Handle to LMDB's unnamed `MAIN_DBI` (committed during `LmdbStore::open`) used to check
    /// exact MVCC snapshot visibility of named sub-DBs without calling `mdb_dbi_open`.
    pub(crate) main_dbi: AtomicU32,
    /// L2 gate guarding dynamic LMDB `mdb_env_set_mapsize` growth, external resize adoption,
    /// and rollback reopen.
    pub(crate) map_gate: MapGate<()>,
    /// Set to `true` if `mdb_env_set_mapsize` unmaps `me_map` and fails to remap; all FFI
    /// entrypoints fail closed with `StorageError::Corrupted` instead of dereferencing dangling `me_metas`.
    pub(crate) map_broken: AtomicBool,
    /// Count of live `LmdbRwTxn` handles in this process (`0` or `1`); synchronized via L5 `dbis.write()`
    /// so `ensure_subdbs_open()` and `LmdbRwTxn` are 100% mutually exclusive even for direct callers.
    pub(crate) active_rw_txns: AtomicUsize,
    /// L4 dual-lane reader-writer barrier serializing rare LMDB `env->me_numdbs`/`env->me_dbflags` updates
    /// (`commit_raw` ONLY when `!pending_dbis.is_empty()` and `ensure_subdbs_open`) against
    /// `LmdbRoTxn::begin()` (`read_txn`) and `copy_compacted` (`read_copy`), kept separate from L5 `dbis`
    /// so long backups never block routine writes, hot-path `lookup_flags`, or concurrent `begin_read`!
    pub(crate) dbi_publish_gate: DbiPublishGate,
    /// L5 reader-writer lock guarding the Rust `DbiCache` (`by_name`/`by_id`) and `active_rw_txns`.
    pub(crate) dbis: MetaRwLock<DbiCache>,
    /// L5 mutex holding the active `Grouped`-mode durable snapshot pin (`MDB_RDONLY` txn in `lock.mdb`).
    pub(crate) durable_pin: MetaLock<Option<DurablePinTxn>>,
    /// Count of live uninstalled `StagedDurablePin` tokens; asserted `== 0` before any `mdb_env_set_mapsize`.
    pub(crate) staged_pin_count: AtomicUsize,
    /// Shared advisory lock on `elmdb.open.lock` held while this store is open so rollback can
    /// verify zero peer processes currently map `data.mdb`.
    open_lock: Mutex<Option<fs::File>>,
    /// True if `open_for_durability` already rolled back `data.mdb` meta pages prior to `mdb_env_open`.
    pre_open_rolled_back: bool,
    /// Held until strictly AFTER `mdb_env_close` completes so duplicate opens are blocked cleanly.
    env_identity: EnvIdentity,
    /// Cross-process writer lock path on macOS so `SIGKILL` mid-write releases kernel `flock`
    /// and lets the next writer recover LMDB's dead-owner POSIX write semaphore safely.
    #[cfg(target_os = "macos")]
    pub(crate) writer_lock_path: PathBuf,
    /// Cached handle to LMDB's named POSIX write semaphore (`/MDBw<pack85(mti_mutexid)>`) on macOS,
    /// paired with the kept-open `lock.mdb` descriptor so closing it never strips LMDB's `fcntl` lock.
    #[cfg(target_os = "macos")]
    pub(crate) wsem: std::sync::Mutex<MacosWriteSemState>,
}

/// Holds the macOS POSIX write semaphore handle together with the `lock.mdb` file descriptor used
/// to read `mtb_mutexid`. The `File` MUST remain open until strictly AFTER `mdb_env_close` because
/// POSIX `close(fd)` drops *all* `fcntl(F_SETLK)` record locks held by this process on that inode!
#[cfg(target_os = "macos")]
#[derive(Default)]
pub(crate) struct MacosWriteSemState {
    pub(crate) sem: Option<NonNull<libc::sem_t>>,
    pub(crate) lock_mdb_file: Option<fs::File>,
}

#[cfg(target_os = "macos")]
impl MacosWriteSemState {
    /// Closes the POSIX semaphore and drops the kept-open `lock.mdb` file descriptor.
    /// Caller MUST guarantee `mdb_env_close` has ALREADY completed so dropping `lock_mdb_file`
    /// cannot disturb a live LMDB `fcntl` lock on `lock.mdb`.
    pub(crate) fn close_after_env_closed(&mut self) {
        if let Some(sem) = self.sem.take() {
            // SAFETY: `sem` was opened via `sem_open` for this environment and is closed exactly once.
            unsafe {
                libc::sem_close(sem.as_ptr());
            }
        }
        drop(self.lock_mdb_file.take());
    }
}

/// Unified RAII guard holding L2 `map_gate.read_arc()` and L4 `dbi_publish_gate` in canonical
/// ascending lock order (`L2 -> L4`), releasing L4 before L2 on drop.
///
/// Every LMDB C call that opens or renews a read transaction (`mdb_txn_begin(..., MDB_RDONLY)`
/// via `lock_env_read`, or `mdb_env_copy2` via `lock_env_copy`) MUST acquire `EnvReadGuard` so
/// LMDB's non-atomic `env->me_numdbs` / `env->me_dbflags` loads never race `commit_raw` or
/// `ensure_subdbs_open`.
pub(crate) struct EnvReadGuard<'a> {
    _publish_guard: OrderedReadGuard<'a, ()>,
    map_guard: OrderedArcReadGuard<()>,
}

impl EnvReadGuard<'_> {
    /// Drops L4 `dbi_publish_gate` while retaining L2 `map_gate.read_arc()` for a live `LmdbRoTxn`.
    pub(crate) fn into_map_guard(self) -> OrderedArcReadGuard<()> {
        self.map_guard
    }
}

impl LmdbEnvInner {
    #[inline]
    pub(crate) fn env_ptr(&self) -> *mut ffi::MDB_env {
        self.env.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn main_dbi(&self) -> ffi::MDB_dbi {
        self.main_dbi.load(Ordering::Acquire)
    }

    /// Acquires `EnvReadGuard` (`L2 map_gate.read_arc()` + `check_map_ok()` + L4 `read_txn`).
    pub(crate) fn lock_env_read(&self) -> Result<EnvReadGuard<'_>, StorageError> {
        let map_guard = self.map_gate.read_arc();
        self.check_map_ok()?;
        let publish_guard = self.dbi_publish_gate.read_txn();
        Ok(EnvReadGuard { _publish_guard: publish_guard, map_guard })
    }

    /// Acquires `EnvReadGuard` for streaming backups (`L2 map_gate.read_arc()` + `check_map_ok()` + L4 `read_copy`).
    pub(crate) fn lock_env_copy(&self) -> Result<EnvReadGuard<'_>, StorageError> {
        let map_guard = self.map_gate.read_arc();
        self.check_map_ok()?;
        let publish_guard = self.dbi_publish_gate.read_copy();
        Ok(EnvReadGuard { _publish_guard: publish_guard, map_guard })
    }

    #[inline]
    pub(crate) fn current_map_size(&self) -> usize {
        self.map_size.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn check_map_ok(&self) -> Result<(), StorageError> {
        if self.map_broken.load(Ordering::Acquire) {
            return Err(StorageError::Corrupted(
                "LMDB memory map failed to remap; environment is permanently unusable".into(),
            ));
        }
        Ok(())
    }

    /// Begins a raw `MDB_RDONLY` transaction while the caller holds L2 `MapGate` and L4
    /// `dbi_publish_gate.read_txn()`, reclaiming stale reader slots once on `MDB_READERS_FULL`.
    pub(crate) fn begin_raw_ro_txn_locked(&self) -> Result<NonNull<ffi::MDB_txn>, StorageError> {
        let mut raw: *mut ffi::MDB_txn = ptr::null_mut();
        // SAFETY: `self.env_ptr()` is open and protected by L2 `MapGate` + L4 `dbi_publish_gate.read_txn()`.
        let mut rc = unsafe { ffi::mdb_txn_begin(self.env_ptr(), ptr::null_mut(), ffi::MDB_RDONLY, &mut raw) };
        if rc == ffi::MDB_READERS_FULL {
            let mut dead: libc::c_int = 0;
            // SAFETY: Reclaim stale reader slots from crashed processes and retry once.
            let _ = unsafe { ffi::mdb_reader_check(self.env_ptr(), &mut dead) };
            // SAFETY: `self.env_ptr()` is open and L2+L4 are still held; retrying `MDB_RDONLY` txn.
            rc = unsafe { ffi::mdb_txn_begin(self.env_ptr(), ptr::null_mut(), ffi::MDB_RDONLY, &mut raw) };
        }
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.current_map_size(), self.max_dbs));
        }
        #[cfg(windows)]
        if let Err(err) = self.ensure_ro_view_fresh() {
            // SAFETY: `raw` is a valid live `MDB_RDONLY` txn opened above; abort before forcing remap.
            unsafe { ffi::mdb_txn_abort(raw) };
            return Err(err);
        }
        NonNull::new(raw).ok_or_else(|| StorageError::InvalidState("null read MDB_txn".into()))
    }

    /// On Windows, `MDB_RDONLY` maps only the file's current size (`NtMapViewOfSection(msize = 0)`).
    /// If a peer writer extends `data.mdb` without growing `me_mapsize`, force `MapResized` before
    /// reading pages beyond `ro_mapped_len` (which would otherwise fault with `STATUS_ACCESS_VIOLATION`).
    #[cfg(windows)]
    pub(crate) fn ensure_ro_view_fresh(&self) -> Result<(), StorageError> {
        if !self.read_only {
            return Ok(());
        }
        let mapped = self.ro_mapped_len.load(Ordering::Acquire);
        // SAFETY: `self.env_ptr()` is open and caller holds L2 `MapGate`.
        unsafe {
            check_ro_view_fresh_raw(
                self.env_ptr(),
                &self.data_mdb,
                self.page_size,
                mapped,
                self.current_map_size(),
                self.max_dbs,
            )
        }
    }

    /// Opens a fresh staged `MDB_RDONLY` durable-pin transaction while the caller holds L2 `MapGate`
    /// (read or write), serializing against DBI publication via L4 `dbi_publish_gate.read_txn()`.
    pub(crate) fn open_staged_durable_pin(&self) -> Result<StagedDurablePin<'_>, StorageError> {
        let pin = self.open_durable_pin_txn()?;
        self.staged_pin_count.fetch_add(1, Ordering::AcqRel);
        Ok(StagedDurablePin { inner: Some(pin), env: self })
    }

    /// Opens a fresh `MDB_RDONLY` durable-pin transaction while the caller holds L2 `MapGate`
    /// (read or write), serializing against DBI publication via L4 `dbi_publish_gate.read_txn()`.
    pub(crate) fn open_durable_pin_txn(&self) -> Result<DurablePinTxn, StorageError> {
        self.check_map_ok()?;
        let _publish = self.dbi_publish_gate.read_txn();
        let raw = self.begin_raw_ro_txn_locked()?;
        // SAFETY: `raw` is a live `MDB_RDONLY` transaction opened above while L2+L4 are held.
        let txnid = unsafe { ffi::mdb_txn_id(raw.as_ptr()) } as u64;
        Ok(DurablePinTxn { raw, txnid })
    }

    /// Installs a previously prepared durable pin (dropping any prior pin after `synced.v2` is durable).
    pub(crate) fn install_durable_pin_token(&self, mut staged: StagedDurablePin<'_>) {
        assert!(std::ptr::eq(staged.env, self), "StagedDurablePin must belong to the same LmdbStore");
        let new_pin = staged.inner.take().expect("staged pin present");
        let old_pin = {
            let mut slot = self.durable_pin.lock();
            let old = slot.replace(new_pin);
            self.staged_pin_count.fetch_sub(1, Ordering::AcqRel);
            old
        };
        drop(old_pin);
    }

    /// Opens a new durable pin at the current tip *before* aborting the previous pin (zero unpinned window).
    /// Caller MUST hold L2 `MapGate` (read or write).
    pub(crate) fn refresh_durable_pin_under_map_lock(&self) -> Result<(), StorageError> {
        let staged = self.open_staged_durable_pin()?;
        self.install_durable_pin_token(staged);
        Ok(())
    }

    /// Rejects `mdb_env_set_mapsize` if any caller still holds a live `StagedDurablePin` token.
    pub(crate) fn check_no_staged_pins(&self) -> Result<(), StorageError> {
        if self.staged_pin_count.load(Ordering::Acquire) != 0 {
            return Err(StorageError::InvalidState(
                "cannot remap LMDB environment while a staged durable pin is still alive".into(),
            ));
        }
        Ok(())
    }

    /// Drops any active durable pin and asserts the slot is empty before `mdb_env_set_mapsize`.
    /// Caller MUST hold exclusive L2 `MapGate::write()`.
    pub(crate) fn clear_durable_pin_before_remap(&self) {
        assert_eq!(
            self.staged_pin_count.load(Ordering::Acquire),
            0,
            "staged durable pins must be dropped before mdb_env_set_mapsize"
        );
        let old = {
            let mut slot = self.durable_pin.lock();
            let old = slot.take();
            assert!(slot.is_none(), "durable pin must be cleared before mdb_env_set_mapsize");
            old
        };
        drop(old);
    }

    /// Clears any active durable pin and adopts an external cross-process map resize via
    /// `mdb_env_set_mapsize(env, 0)`. Caller MUST hold exclusive L2 `MapGate::write()`.
    pub(crate) fn adopt_map_size_raw_under_write(&self) -> Result<usize, StorageError> {
        self.check_map_ok()?;
        let cur = self.current_map_size();
        self.clear_durable_pin_before_remap();
        #[cfg(windows)]
        let mapped_len_before =
            if self.read_only { fs::metadata(&self.data_mdb).map(|m| m.len()).unwrap_or(0) } else { 0 };
        // SAFETY: `size = 0` adopts the external cross-process map size cleanly;
        // exclusive L2 `MapGate::write()` and `durable_pin.is_none()` guarantee zero live transactions.
        let rc = unsafe { ffi::mdb_env_set_mapsize(self.env_ptr(), 0) };
        if rc != ffi::MDB_SUCCESS {
            self.map_broken.store(true, Ordering::SeqCst);
            return Err(StorageError::Corrupted(format!(
                "mdb_env_set_mapsize(0) failed (rc={rc}); environment is unusable"
            )));
        }
        #[cfg(windows)]
        if self.read_only {
            self.ro_mapped_len.store(mapped_len_before, Ordering::Release);
        }
        let mut info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
        // SAFETY: `self.env_ptr()` is open and remapped.
        let rc = unsafe { ffi::mdb_env_info(self.env_ptr(), info.as_mut_ptr()) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, cur, self.max_dbs));
        }
        // SAFETY: `mdb_env_info` succeeded.
        let actual = unsafe { info.assume_init() }.me_mapsize;
        self.map_size.store(actual, Ordering::Release);
        Ok(actual)
    }

    /// Acquires a durable pin under exclusive L2 `MapGate::write()`, retrying `mdb_env_set_mapsize(0)`
    /// inline if a concurrent cross-process writer resized the map again right after our remap.
    pub(crate) fn acquire_pin_retrying_resize_under_write(&self) -> Result<(), StorageError> {
        for _ in 0..32 {
            match self.refresh_durable_pin_under_map_lock() {
                Ok(()) => return Ok(()),
                Err(StorageError::MapResized) => {
                    let _ = self.adopt_map_size_raw_under_write()?;
                }
                Err(err) => return Err(err),
            }
        }
        Err(StorageError::MapResized)
    }

    #[inline]
    pub(crate) fn assert_map_guard(&self, guard: &LmdbMapReadGuard) -> Result<(), StorageError> {
        if guard.lock_scope != self.lock_scope {
            return Err(StorageError::InvalidState(
                "MapReadGuard does not belong to this LmdbStore environment".into(),
            ));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn assert_map_write_guard(&self, guard: &LmdbMapWriteGuard<'_>) -> Result<(), StorageError> {
        if guard.lock_scope != self.lock_scope {
            return Err(StorageError::InvalidState(
                "MapWriteGuard does not belong to this LmdbStore environment".into(),
            ));
        }
        Ok(())
    }
}

// SAFETY: `MDB_env` is thread-safe for concurrent read transactions and externally serialized
// write transactions when opened with `MDB_NOTLS`. All Rust-side metadata uses ordered locks.
unsafe impl Send for LmdbEnvInner {}
// SAFETY: Same as `Send`; `MDB_env` supports concurrent multi-thread access under `MDB_NOTLS`.
unsafe impl Sync for LmdbEnvInner {}

impl Drop for LmdbEnvInner {
    fn drop(&mut self) {
        // Abort any active Grouped durable pin strictly BEFORE `mdb_env_close`.
        drop(self.durable_pin.take_unlocked());
        // On Windows, if `mdb_env_set_mapsize` failed after `UnmapViewOfFile(env->me_map)`,
        // LMDB leaves `env->me_map` non-null; calling `mdb_env_close` would `UnmapViewOfFile`
        // that freed VA a second time (potentially unmapping a live unrelated view). Skip closing
        // the broken handle on fatal Windows remap failure rather than risking process-wide UAF.
        let close_env = || {
            let ptr = self.env.swap(ptr::null_mut(), Ordering::AcqRel);
            if !ptr.is_null() {
                // SAFETY: `LmdbEnvInner` is held inside `Arc`, so `Drop` only runs after every
                // `LmdbRoTxn`, `LmdbRwTxn`, `LmdbMapReadGuard`, and `LmdbStore` handle has been dropped.
                unsafe {
                    ffi::mdb_env_close(ptr);
                }
            }
        };
        #[cfg(windows)]
        if !self.map_broken.load(Ordering::Acquire) {
            close_env();
        }
        #[cfg(not(windows))]
        close_env();
        // Close the macOS write semaphore and `lock.mdb` descriptor strictly AFTER `mdb_env_close`
        // so `close(fd)` can never strip LMDB's live `fcntl(F_RDLCK)` on `lock.mdb`.
        #[cfg(target_os = "macos")]
        self.wsem.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner).close_after_env_closed();
        // Release the shared cross-process open lock strictly AFTER `mdb_env_close` completes.
        drop(self.open_lock.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner).take());
        // Release the process-wide single-open guard strictly AFTER `mdb_env_close` finishes!
        let mut open = OPEN_ENVS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        open.remove(&self.env_identity);
    }
}

struct OpenEnvRegistration(Option<EnvIdentity>);
impl Drop for OpenEnvRegistration {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            let mut open = OPEN_ENVS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            open.remove(&id);
        }
    }
}

/// Owned safe LMDB environment implementing `elmdb_storage::KvStore`.
#[derive(Clone)]
pub struct LmdbStore {
    inner: Arc<LmdbEnvInner>,
}

struct OpenedRawEnv {
    env: NonNull<ffi::MDB_env>,
    page_size: usize,
    actual_map_size: usize,
    main_dbi: ffi::MDB_dbi,
    cache: DbiCache,
    #[cfg(windows)]
    ro_mapped_len: u64,
}

#[inline]
fn is_ro_open_lock_ignorable(kind: std::io::ErrorKind, allow_not_found: bool) -> bool {
    matches!(kind, std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem)
        || (allow_not_found && kind == std::io::ErrorKind::NotFound)
}

fn map_ro_lock_io<T>(res: Result<T, std::io::Error>, allow_not_found: bool) -> Result<Option<T>, StorageError> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(e) if is_ro_open_lock_ignorable(e.kind(), allow_not_found) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn ignore_ro_lock_err<T>(
    res: Result<Option<T>, StorageError>,
    allow_not_found: bool,
) -> Result<Option<T>, StorageError> {
    match res {
        Ok(v) => Ok(v),
        Err(StorageError::Io(ref e)) if is_ro_open_lock_ignorable(e.kind(), allow_not_found) => Ok(None),
        Err(e) => Err(e),
    }
}

fn acquire_open_lock_shared(dir: &Path, read_only: bool) -> Result<Option<fs::File>, StorageError> {
    let lock_path = dir.join(OPEN_LOCK_NAME);
    if read_only {
        let Some(file) = map_ro_lock_io(fs::File::open(&lock_path), true)? else {
            return Ok(None);
        };
        Ok(map_ro_lock_io(file.lock_shared(), false)?.map(|()| file))
    } else {
        let file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)?;
        file.lock_shared()?;
        Ok(Some(file))
    }
}

fn try_open_lock_exclusive(dir: &Path) -> Result<fs::File, StorageError> {
    let lock_path = dir.join(OPEN_LOCK_NAME);
    let file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(StorageError::DatabaseLocked(format!(
            "cannot roll back '{}' while another process holds the database open",
            dir.display()
        ))),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn evaluate_pre_open_meta_rollback(
    m0: Option<crate::meta::MetaPageInfo>,
    m1: Option<crate::meta::MetaPageInfo>,
    len: u64,
    durable: &elmdb_storage::SyncSlot,
    psize: u64,
    fsync_failed: bool,
) -> Result<bool, StorageError> {
    // Never mask total meta-page destruction (`(None, None)`) or genuine storage rollback
    // (`max(m0, m1) < durable.txnid` with both meta pages intact) by stamping `sealed_meta`
    // over a corrupted or stale-snapshot `data.mdb`!
    match (m0, m1) {
        (None, None) => {
            return Err(StorageError::Corrupted("neither LMDB meta page 0 nor page 1 is valid".into()));
        }
        (Some(a), Some(b)) if a.txnid.max(b.txnid) < durable.txnid => {
            return Err(StorageError::Corrupted(format!(
                "storage rollback detected: observed txnid {} < durable txnid {}",
                a.txnid.max(b.txnid),
                durable.txnid
            )));
        }
        _ => {}
    }
    let max_pgno = len.checked_div(psize).unwrap_or(0);
    let meta_bad_or_ahead = |m: Option<crate::meta::MetaPageInfo>| -> bool {
        match m {
            None => true,
            Some(info) => {
                info.txnid > durable.txnid
                    || (info.txnid == durable.txnid && info.roots_sha256 != durable.roots_sha256)
                    || (info.main_root != u64::MAX && info.main_root >= max_pgno)
                    || (info.free_root != u64::MAX && info.free_root >= max_pgno)
            }
        }
    };
    // Trigger rollback if fsync failed OR either meta page is torn/ahead/mismatched/past-EOF.
    // (When both meta pages exist and neither is bad/ahead, the earlier `max < durable.txnid` check
    // guarantees the higher-txnid slot equals `durable.txnid` with matching `roots_sha256`.)
    Ok(fsync_failed || meta_bad_or_ahead(m0) || meta_bad_or_ahead(m1))
}

/// Checks `synced.v2` and `.elmdb-fsync-failed` *before* `mdb_env_open` so that if a reboot or
/// prior `fsync` failure left `data.mdb` with an ahead, torn, or past-EOF newer meta page, both
/// meta pages are automatically rewritten back to the sealed durable snapshot before LMDB maps it.
fn maybe_pre_open_rollback(
    dir: &Path,
    boot_id: BootId,
    mode: DurabilityMode,
    read_only: bool,
) -> Result<bool, StorageError> {
    if mode == DurabilityMode::Unsafe {
        return Ok(false);
    }
    let data_mdb = dir.join("data.mdb");
    let Ok(meta) = fs::metadata(&data_mdb) else {
        return Ok(false);
    };
    if meta.len() == 0 {
        return Ok(false);
    }

    let vfs = OsVfs::with_boot_id(boot_id);
    let sidecar_lock_path = dir.join(SYNC_LOCK_NAME);
    let _sidecar_lock = if read_only {
        ignore_ro_lock_err(vfs.lock_file_shared_if_exists(&sidecar_lock_path), false)?
    } else {
        Some(vfs.lock_file(&sidecar_lock_path)?)
    };

    let sidecar_path = dir.join(SYNC_SIDECAR_NAME);
    if !sidecar_path.exists() {
        return Ok(false);
    }
    let sidecar_bytes = fs::read(&sidecar_path)?;
    let (valid_slots, best, empty_file) = read_best_sync_slot(&sidecar_bytes);
    if !empty_file && valid_slots == 0 {
        return Err(StorageError::Corrupted(
            "durability sidecar exists but neither 4 KiB slot has a valid checksum".into(),
        ));
    }
    let Some(durable) = best else {
        return Ok(false);
    };
    let Some(sealed_meta) = durable.sealed_meta else {
        return Ok(false);
    };

    let fsync_failed_path = dir.join(FSYNC_FAILED_MARKER);
    let fsync_failed = fsync_failed_path.exists();
    let boot_changed = durable.boot_id != boot_id;
    if !fsync_failed && !boot_changed {
        return Ok(false);
    }

    let (m0, m1, len) = read_both_meta_pages(&data_mdb)?;
    let psize = u64::from(sealed_meta.page_size);
    let need_rollback = evaluate_pre_open_meta_rollback(m0, m1, len, &durable, psize, fsync_failed)?;
    if !need_rollback {
        return Ok(false);
    }
    if read_only {
        return Err(StorageError::DurabilityFailed(
            "database requires writable rollback recovery after reboot or fsync failure before read-only open".into(),
        ));
    }

    // Confirm zero live peer processes map `data.mdb` before rewriting meta pages.
    let _excl_open_lock = try_open_lock_exclusive(dir)?;
    rewrite_meta_pages_to_seal(&data_mdb, &sealed_meta)?;
    let _ = fs::remove_file(dir.join("lock.mdb"));
    if fsync_failed {
        let _ = fs::remove_file(&fsync_failed_path);
    }
    let _ = vfs.sync_dir(dir);
    Ok(true)
}

fn open_raw_mdb_env(dir: &Path, config: &LmdbConfig) -> Result<OpenedRawEnv, StorageError> {
    let data_mdb = dir.join("data.mdb");
    let existing_meta = verify_data_file_headers(&data_mdb)?;
    // Never shrink an already-grown on-disk `mm_mapsize` when opening with a smaller default `map_size`.
    let effective_map_size = existing_meta
        .map_or(config.map_size, |m| config.map_size.max(usize::try_from(m.map_size).unwrap_or(config.map_size)));

    let path_cstr = path_to_cstring(dir)?;

    let mut raw_env: *mut ffi::MDB_env = ptr::null_mut();
    // SAFETY: `raw_env` is a valid out-pointer; `mdb_env_create` allocates an `MDB_env`.
    let rc = unsafe { ffi::mdb_env_create(&mut raw_env) };
    if rc != ffi::MDB_SUCCESS {
        return Err(map_mdb_err(rc, effective_map_size, config.max_dbs));
    }
    let env = NonNull::new(raw_env).ok_or_else(|| StorageError::InvalidState("null MDB_env".into()))?;

    #[cfg(windows)]
    let mut initial_ro_mapped_len: u64 = 0;
    #[cfg(windows)]
    let mut map_broken = false;
    let init_result = (|| -> Result<(usize, usize, ffi::MDB_dbi, DbiCache), StorageError> {
        // SAFETY: `env` is a newly created, unopened `MDB_env`.
        let rc = unsafe { ffi::mdb_env_set_mapsize(env.as_ptr(), effective_map_size) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, effective_map_size, config.max_dbs));
        }
        // SAFETY: `env` is unopened.
        let rc = unsafe { ffi::mdb_env_set_maxdbs(env.as_ptr(), config.max_dbs) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, config.map_size, config.max_dbs));
        }
        // SAFETY: `env` is unopened.
        let rc = unsafe { ffi::mdb_env_set_maxreaders(env.as_ptr(), config.max_readers) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, config.map_size, config.max_dbs));
        }

        let mut flags = ffi::MDB_NOTLS;
        if config.read_only {
            flags |= ffi::MDB_RDONLY;
        }
        if config.no_sync {
            flags |= ffi::MDB_NOSYNC;
        }
        if config.no_readahead {
            flags |= ffi::MDB_NORDAHEAD;
        }

        #[cfg(windows)]
        if config.read_only {
            initial_ro_mapped_len = fs::metadata(&data_mdb).map(|m| m.len()).unwrap_or(0);
        }

        // SAFETY: `path_cstr` is a valid NUL-terminated path; `env` is configured and unopened.
        let rc = unsafe { ffi::mdb_env_open(env.as_ptr(), path_cstr.as_ptr(), flags, 0o600) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, config.map_size, config.max_dbs));
        }

        let mut dead: libc::c_int = 0;
        // SAFETY: `env` is open and `dead` is a valid out-pointer.
        let _ = unsafe { ffi::mdb_reader_check(env.as_ptr(), &mut dead) };

        let mut stat = std::mem::MaybeUninit::<ffi::MDB_stat>::uninit();
        // SAFETY: `env` is open; `stat` is a valid out-pointer.
        let rc = unsafe { ffi::mdb_env_stat(env.as_ptr(), stat.as_mut_ptr()) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, config.map_size, config.max_dbs));
        }
        // SAFETY: `mdb_env_stat` succeeded and initialized `stat`.
        let page_size = unsafe { stat.assume_init() }.ms_psize as usize;

        let (main_dbi, cache) = preopen_existing_subdbs(
            env.as_ptr(),
            effective_map_size,
            config.max_dbs,
            #[cfg(windows)]
            (config.read_only, page_size, &data_mdb, &mut initial_ro_mapped_len, &mut map_broken),
        )?;

        let mut info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
        // SAFETY: `env` is open; `info` is a valid out-pointer.
        let rc = unsafe { ffi::mdb_env_info(env.as_ptr(), info.as_mut_ptr()) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, config.map_size, config.max_dbs));
        }
        // SAFETY: `mdb_env_info` succeeded and initialized `info`.
        let actual_map_size = unsafe { info.assume_init() }.me_mapsize;

        Ok((page_size, actual_map_size, main_dbi, cache))
    })();

    let (page_size, actual_map_size, main_dbi, cache) = match init_result {
        Ok(res) => res,
        Err(err) => {
            #[cfg(windows)]
            let close_env = !map_broken;
            #[cfg(not(windows))]
            let close_env = true;
            if close_env {
                // SAFETY: `env` was created by `mdb_env_create` and is not shared yet.
                unsafe { ffi::mdb_env_close(env.as_ptr()) };
            }
            return Err(err);
        }
    };

    Ok(OpenedRawEnv {
        env,
        page_size,
        actual_map_size,
        main_dbi,
        cache,
        #[cfg(windows)]
        ro_mapped_len: initial_ro_mapped_len,
    })
}

impl LmdbStore {
    /// Opens (or creates) an LMDB environment inside `dir`, verifying pre-map headers first
    /// and pre-opening all existing named sub-DBs in a single committed read transaction.
    pub fn open(dir: impl AsRef<Path>, config: LmdbConfig) -> Result<Self, StorageError> {
        Self::open_internal(dir.as_ref(), config, None)
    }

    /// Opens an LMDB environment with pre-open durability rollback inspection for `boot_id` and `mode`.
    ///
    /// If a reboot or prior `fsync` failure left `data.mdb` with an ahead, torn, or past-EOF newer
    /// meta page, both meta pages are rewritten back to the sealed snapshot *before* `mdb_env_open`
    /// maps `data.mdb`, so recovery succeeds cleanly without `MDB_CORRUPTED`.
    pub fn open_for_durability(
        dir: impl AsRef<Path>,
        config: LmdbConfig,
        boot_id: BootId,
        mode: DurabilityMode,
    ) -> Result<Self, StorageError> {
        Self::open_internal(dir.as_ref(), config, Some((boot_id, mode)))
    }

    fn open_internal(
        dir: &Path,
        config: LmdbConfig,
        durability_ctx: Option<(BootId, DurabilityMode)>,
    ) -> Result<Self, StorageError> {
        if !config.read_only {
            fs::create_dir_all(dir)?;
        }
        let identity = env_identity(dir)?;
        {
            let mut open = OPEN_ENVS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !open.insert(identity.clone()) {
                return Err(StorageError::DatabaseLocked(dir.display().to_string()));
            }
        }
        let mut reg_guard = OpenEnvRegistration(Some(identity));

        let pre_open_rolled_back = match durability_ctx {
            Some((boot_id, mode)) => maybe_pre_open_rollback(dir, boot_id, mode, config.read_only)?,
            None => false,
        };
        let open_lock = acquire_open_lock_shared(dir, config.read_only)?;
        let opened = open_raw_mdb_env(dir, &config)?;

        let data_mdb = dir.join("data.mdb");
        let env_identity = reg_guard.0.take().expect("registered");
        let lock_scope = LockScopeId::fresh();
        #[cfg(target_os = "macos")]
        let writer_lock_path = dir.join("writer.lock");
        #[cfg(target_os = "macos")]
        let wsem = if config.read_only {
            MacosWriteSemState::default()
        } else {
            let mut st = MacosWriteSemState::default();
            populate_macos_write_sem(&mut st, &dir.join("lock.mdb"));
            st
        };
        Ok(Self {
            inner: Arc::new(LmdbEnvInner {
                env: AtomicPtr::new(opened.env.as_ptr()),
                dir: dir.to_path_buf(),
                data_mdb,
                map_size: AtomicUsize::new(opened.actual_map_size),
                #[cfg(windows)]
                read_only: config.read_only,
                #[cfg(windows)]
                ro_mapped_len: std::sync::atomic::AtomicU64::new(opened.ro_mapped_len),
                max_dbs: config.max_dbs,
                page_size: opened.page_size,
                lock_scope,
                main_dbi: AtomicU32::new(opened.main_dbi),
                map_gate: MapGate::new_in_scope(lock_scope, ()),
                map_broken: AtomicBool::new(false),
                active_rw_txns: AtomicUsize::new(0),
                dbi_publish_gate: DbiPublishGate::new_in_scope(lock_scope),
                dbis: MetaRwLock::new_in_scope(lock_scope, opened.cache),
                durable_pin: MetaLock::new_in_scope(lock_scope, None),
                staged_pin_count: AtomicUsize::new(0),
                open_lock: Mutex::new(open_lock),
                pre_open_rolled_back,
                config,
                env_identity,
                #[cfg(target_os = "macos")]
                writer_lock_path,
                #[cfg(target_os = "macos")]
                wsem: std::sync::Mutex::new(wsem),
            }),
        })
    }

    /// Returns whether this environment currently holds a `Grouped`-mode durable snapshot pin.
    pub fn has_durable_pin(&self) -> bool {
        self.inner.durable_pin.lock().is_some()
    }

    /// Reclaims stale reader slots left behind by crashed processes. Returns the number reclaimed.
    pub fn reader_check(&self) -> Result<i32, StorageError> {
        let _map_guard = self.inner.map_gate.read();
        self.inner.check_map_ok()?;
        let mut dead: libc::c_int = 0;
        // SAFETY: `self.inner.env_ptr()` is an open `MDB_env` and `dead` is a valid out-pointer.
        let rc = unsafe { ffi::mdb_reader_check(self.inner.env_ptr(), &mut dead) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        Ok(dead)
    }

    pub fn data_mdb_path(&self) -> &Path {
        &self.inner.data_mdb
    }

    /// Returns whether this LMDB environment was opened with `MDB_NOSYNC`.
    pub fn is_no_sync(&self) -> bool {
        let _map_guard = self.inner.map_gate.read();
        if self.inner.check_map_ok().is_err() {
            return false;
        }
        let mut flags: libc::c_uint = 0;
        // SAFETY: `check_map_ok()` verified `self.inner.env_ptr()` is a live open `MDB_env`
        // (protected by L2 `MapGate`) and `flags` is a valid out-pointer.
        let rc = unsafe { ffi::mdb_env_get_flags(self.inner.env_ptr(), &mut flags) };
        rc == ffi::MDB_SUCCESS && (flags & ffi::MDB_NOSYNC) != 0
    }

    /// Creates a consistent, live, compacted copy of the LMDB environment into `target_dir`
    /// using `mdb_env_copy2(..., MDB_CP_COMPACT)` without blocking concurrent readers, fsyncs
    /// the copied `data.mdb`, and returns its active meta page's `CommitReceipt` and `SealedMeta`.
    pub fn copy_compacted_with_meta(
        &self,
        target_dir: impl AsRef<Path>,
    ) -> Result<(CommitReceipt, Option<SealedMeta>), StorageError> {
        let target_dir = target_dir.as_ref();
        fs::create_dir_all(target_dir)?;
        #[cfg(windows)]
        if self.inner.read_only {
            let r = self.copy_logical_snapshot_ro(target_dir)?;
            let meta = read_active_meta_page(&target_dir.join("data.mdb"))?;
            return Ok((r, Some(meta.sealed_meta())));
        }
        let c_path = path_to_cstring(target_dir)?;
        let copied_data = target_dir.join("data.mdb");
        {
            let _copy_guard = self.inner.lock_env_copy()?;
            // SAFETY: `self.inner.env_ptr()` is an open `MDB_env` protected by L2 `map_gate.read()` + L4
            // `dbi_publish_gate.read_copy()`.
            let mut rc = unsafe { ffi::mdb_env_copy2(self.inner.env_ptr(), c_path.as_ptr(), ffi::MDB_CP_COMPACT) };
            if rc == ffi::MDB_READERS_FULL {
                let mut dead: libc::c_int = 0;
                // SAFETY: Reclaim stale reader slots and retry once after removing any partial `data.mdb`.
                let check_rc = unsafe { ffi::mdb_reader_check(self.inner.env_ptr(), &mut dead) };
                if should_retry_copy_after_reader_check(check_rc, dead) {
                    let _ = fs::remove_file(&copied_data);
                    rc = unsafe { ffi::mdb_env_copy2(self.inner.env_ptr(), c_path.as_ptr(), ffi::MDB_CP_COMPACT) };
                }
            }
            if rc != ffi::MDB_SUCCESS {
                return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
            }
        }
        {
            // Windows FlushFileBuffers (File::sync_all) requires GENERIC_WRITE access.
            let f = fs::OpenOptions::new().read(true).write(true).open(&copied_data)?;
            f.sync_all()?;
        }
        let meta = read_active_meta_page(&copied_data)?;
        Ok((CommitReceipt { txnid: meta.txnid, roots_sha256: meta.roots_sha256 }, Some(meta.sealed_meta())))
    }

    pub fn copy_compacted(&self, target_dir: impl AsRef<Path>) -> Result<CommitReceipt, StorageError> {
        Ok(self.copy_compacted_with_meta(target_dir)?.0)
    }

    /// Discovers any committed named sub-DBs in `MAIN_DBI` not yet cached in `self.inner.dbis`,
    /// returning how many sub-DBs were opened and which `MAIN_DBI` keys returned `MDB_INCOMPATIBLE`
    /// (genuine non-sub-DB entries rather than newly created sub-DBs).
    #[cfg(any(windows, test))]
    fn discover_subdbs_from_main(&self, names: &[String]) -> Result<DiscoverOutcome, StorageError> {
        let map_guard = self.lock_map_read();
        self.inner.assert_map_guard(&map_guard)?;
        self.inner.check_map_ok()?;
        let _publish = self.inner.dbi_publish_gate.write();
        let mut cache = self.inner.dbis.write();
        if self.inner.active_rw_txns.load(Ordering::Acquire) != 0 {
            return Err(StorageError::InvalidState(
                "cannot discover sub-DBs while a write transaction is active".into(),
            ));
        }
        let missing: Vec<&str> =
            names.iter().map(String::as_str).filter(|name| !cache.by_name.contains_key(*name)).collect();
        if missing.is_empty() {
            return Ok(DiscoverOutcome::default());
        }
        let map_size = self.inner.current_map_size();
        let open_txn = self.inner.begin_raw_ro_txn_locked()?.as_ptr();
        let mut opened: Vec<(String, ffi::MDB_dbi, DbFlags)> = Vec::with_capacity(missing.len());
        let mut non_subdb_keys: HashSet<String> = HashSet::new();
        let open_res = (|| -> Result<(), StorageError> {
            for name in missing {
                let Ok(c_name) = CString::new(name) else {
                    non_subdb_keys.insert(name.to_owned());
                    continue;
                };
                let mut dbi: ffi::MDB_dbi = 0;
                // SAFETY: `open_txn` is live; opening without `MDB_CREATE` only opens committed sub-DBs.
                let rc = unsafe { ffi::mdb_dbi_open(open_txn, c_name.as_ptr(), 0, &mut dbi) };
                match rc {
                    ffi::MDB_SUCCESS => {
                        let mut raw_flags: libc::c_uint = 0;
                        // SAFETY: `open_txn` and `dbi` are live.
                        let frc = unsafe { ffi::mdb_dbi_flags(open_txn, dbi, &mut raw_flags) };
                        if frc != ffi::MDB_SUCCESS {
                            return Err(map_mdb_err(frc, map_size, self.inner.max_dbs));
                        }
                        let actual_flags = DbFlags { integer_key: (raw_flags & ffi::MDB_INTEGERKEY) != 0 };
                        opened.push((name.to_owned(), dbi, actual_flags));
                    }
                    ffi::MDB_INCOMPATIBLE => {
                        non_subdb_keys.insert(name.to_owned());
                    }
                    ffi::MDB_NOTFOUND => {}
                    other => return Err(map_mdb_err(other, map_size, self.inner.max_dbs)),
                }
            }
            Ok(())
        })();
        if let Err(err) = open_res {
            // SAFETY: `open_txn` is live and aborted cleanly on error.
            unsafe { ffi::mdb_txn_abort(open_txn) };
            return Err(err);
        }
        // SAFETY: Committing the RO txn publishes newly opened DBIs under L4+L5 write locks.
        let rc = unsafe { ffi::mdb_txn_commit(open_txn) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, map_size, self.inner.max_dbs));
        }
        let opened_count = opened.len();
        for (name, dbi, flags) in opened {
            cache.by_name.insert(name, (dbi, flags));
            cache.insert_id(dbi, flags);
        }
        Ok(DiscoverOutcome { opened: opened_count, non_subdb_keys })
    }

    /// Default chunk limits for Windows RO logical snapshot streaming.
    #[cfg(any(windows, test))]
    const LOGICAL_COPY_MAX_CHUNK_KEYS: usize = 16_384;
    #[cfg(any(windows, test))]
    const LOGICAL_COPY_MAX_CHUNK_BYTES: usize = 33_554_432;

    /// Creates a consistent logical snapshot copy into `target_dir` by streaming every committed
    /// sub-DB through a view-checked `LmdbRoTxn` into a freshly created `LmdbStore` in bounded chunks.
    #[cfg(any(windows, test))]
    pub(crate) fn copy_logical_snapshot_ro(
        &self,
        target_dir: &Path,
    ) -> Result<elmdb_storage::CommitReceipt, StorageError> {
        self.copy_logical_snapshot_ro_with_limits(
            target_dir,
            Self::LOGICAL_COPY_MAX_CHUNK_KEYS,
            Self::LOGICAL_COPY_MAX_CHUNK_BYTES,
            self.inner.current_map_size().max(4_194_304),
        )
    }

    /// Streams every committed sub-DB through a single view-checked `LmdbRoTxn` into a freshly
    /// created `LmdbStore`, committing in chunks bounded by `max_chunk_keys` and `max_chunk_bytes`
    /// so large backups do not accumulate unbounded dirty pages or repeat full-copy `MapFull` retries.
    #[cfg(any(windows, test))]
    pub(crate) fn copy_logical_snapshot_ro_with_limits(
        &self,
        target_dir: &Path,
        max_chunk_keys: usize,
        max_chunk_bytes: usize,
        initial_map_size: usize,
    ) -> Result<elmdb_storage::CommitReceipt, StorageError> {
        let max_chunk_keys = max_chunk_keys.max(1);
        let max_chunk_bytes = max_chunk_bytes.max(1);
        let copied_data = target_dir.join("data.mdb");
        if copied_data.exists() {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("backup target already contains {}", copied_data.display()),
            )));
        }

        let (ro, subdbs) = self.acquire_ro_snapshot_with_all_subdbs()?;

        let dst_store = LmdbStore::open(
            target_dir,
            LmdbConfig {
                map_size: initial_map_size,
                max_dbs: self.inner.max_dbs,
                max_readers: 16,
                no_sync: true,
                no_readahead: false,
                read_only: false,
            },
        )?;
        let copy_res = (|| -> Result<(), StorageError> {
            let (dst_gate, _) = DurabilityGate::open(dst_store, OsVfs::new(), target_dir, DurabilityMode::Unsafe)?;
            let commit_chunk =
                |name: &str, flags: DbFlags, entries: &[(Vec<u8>, Vec<u8>)]| -> Result<(), StorageError> {
                    let mut last_map_full = None;
                    for _ in 0..16 {
                        let mut wtx = dst_gate.begin_write()?;
                        let write_res = (|| -> Result<(), StorageError> {
                            let dst_handle = wtx.open_subdb(name, flags)?;
                            for (k, v) in entries {
                                wtx.put(dst_handle, k, v)?;
                            }
                            Ok(())
                        })();
                        match write_res.and_then(|()| wtx.commit().map(|_| ())) {
                            Ok(()) => return Ok(()),
                            Err(err @ StorageError::MapFull { .. }) => {
                                last_map_full = Some(err);
                                dst_gate.grow_map(None)?;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    Err(last_map_full.unwrap_or(StorageError::MapFull { map_size: 0 }))
                };

            for (name, src_handle, flags) in &subdbs {
                let mut resume_after: Option<Vec<u8>> = None;
                let mut created_subdb = false;
                loop {
                    let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                    let mut batch_bytes = 0usize;
                    let mut has_more = false;
                    {
                        let mut cur = ro.cursor(*src_handle)?;
                        let first = match &resume_after {
                            None => cur.first()?,
                            Some(last_k) => {
                                // `ro` is an immutable MVCC snapshot, so `last_k` is guaranteed present.
                                let _ = cur.seek_ge(last_k)?;
                                cur.next()?
                            }
                        };
                        if let Some((k, v)) = first {
                            batch_bytes = batch_bytes.saturating_add(k.len()).saturating_add(v.len());
                            batch.push((k.to_vec(), v.to_vec()));
                            loop {
                                if batch.len() >= max_chunk_keys || batch_bytes >= max_chunk_bytes {
                                    has_more = true;
                                    break;
                                }
                                let Some((nk, nv)) = cur.next()? else {
                                    break;
                                };
                                batch_bytes = batch_bytes.saturating_add(nk.len()).saturating_add(nv.len());
                                batch.push((nk.to_vec(), nv.to_vec()));
                            }
                        }
                    }
                    if batch.is_empty() {
                        if !created_subdb {
                            commit_chunk(name, *flags, &[])?;
                        }
                        break;
                    }
                    created_subdb = true;
                    let next_resume = if has_more { batch.last().map(|(k, _)| k.clone()) } else { None };
                    commit_chunk(name, *flags, &batch)?;
                    match next_resume {
                        Some(last_k) => resume_after = Some(last_k),
                        None => break,
                    }
                }
            }
            drop(dst_gate);
            Ok(())
        })();
        drop(ro);
        let _ = fs::remove_file(target_dir.join("lock.mdb"));
        if let Err(err) = copy_res {
            let _ = fs::remove_file(&copied_data);
            return Err(err);
        }
        {
            let f = fs::OpenOptions::new().read(true).write(true).open(&copied_data)?;
            f.sync_all()?;
        }
        let meta = read_active_meta_page(&copied_data)?;
        Ok(elmdb_storage::CommitReceipt { txnid: meta.txnid, roots_sha256: meta.roots_sha256 })
    }

    /// Opens an `LmdbRoTxn` whose `MAIN_DBI` sub-DBs are 100% resolved in `self.inner.dbis`,
    /// boundedly discovering newly created sub-DBs (always dropping `ro` BEFORE acquiring
    /// `DbiPublishGate::write()` so lock order `L2 -> L4 -> L5` is preserved) and failing closed
    /// if unresolved sub-DBs persist past the retry budget.
    #[cfg(any(windows, test))]
    fn acquire_ro_snapshot_with_all_subdbs(&self) -> Result<(LmdbRoTxn<'_>, Vec<ResolvedSubDb>), StorageError> {
        const MAX_DISCOVER_ATTEMPTS: usize = 8;
        let mut known_non_subdbs: HashSet<String> = HashSet::new();
        for _ in 0..MAX_DISCOVER_ATTEMPTS {
            let ro = self.begin_read()?;
            let names = scan_main_dbi_names(
                ro.raw(),
                self.inner.main_dbi(),
                self.inner.current_map_size(),
                self.inner.max_dbs,
            )?;
            let (resolved, missing) = {
                let cache = self.inner.dbis.read();
                let mut resolved = Vec::with_capacity(names.len());
                let mut missing = Vec::new();
                for name in names {
                    if known_non_subdbs.contains(&name) {
                        continue;
                    }
                    if let Some(&(dbi, flags)) = cache.by_name.get(&name) {
                        resolved.push((name, SubDbHandle::from_raw(dbi), flags));
                    } else {
                        missing.push(name);
                    }
                }
                (resolved, missing)
            };
            if missing.is_empty() {
                return Ok((ro, resolved));
            }
            // Drop `ro` BEFORE calling `discover_subdbs_from_main` so we never hold L2 across
            // another L2 acquisition or `DbiPublishGate::write()`.
            drop(ro);
            let outcome = self.discover_subdbs_from_main(&missing)?;
            known_non_subdbs.extend(outcome.non_subdb_keys.iter().cloned());
            if outcome.opened == 0 && outcome.non_subdb_keys.is_empty() {
                return Err(StorageError::InvalidState(format!(
                    "could not resolve sub-DBs during RO logical snapshot backup: {missing:?}"
                )));
            }
        }
        Err(StorageError::InvalidState(
            "exceeded retry budget resolving newly created sub-DBs during RO logical snapshot backup".into(),
        ))
    }

    pub(crate) fn inner(&self) -> &Arc<LmdbEnvInner> {
        &self.inner
    }
}

/// Retries an unshared open-time LMDB operation if a concurrent process resized the map
/// (`MDB_MAP_RESIZED`), adopting the external map size between attempts.
fn retry_open_on_map_resized<T>(
    mut op: impl FnMut() -> Result<T, StorageError>,
    mut adopt: impl FnMut() -> Result<(), StorageError>,
) -> Result<T, StorageError> {
    for _ in 0..32 {
        match op() {
            Err(StorageError::MapResized) => adopt()?,
            other => return other,
        }
    }
    Err(StorageError::MapResized)
}

#[cfg(any(windows, test))]
type ResolvedSubDb = (String, SubDbHandle, DbFlags);

#[cfg(any(windows, test))]
#[derive(Debug, Default)]
struct DiscoverOutcome {
    opened: usize,
    non_subdb_keys: HashSet<String>,
}

/// Checks whether a Windows `MDB_RDONLY` view of length `ro_mapped_len` covers every mapped byte
/// of `data.mdb` needed for `last_pgno`.
///
/// Upstream LMDB explicitly allows `current_file_len < (last_pgno + 1) * page_size` when trailing
/// overflow / `P_LOOSE` pages were allocated and freed without writing past EOF; clamping against
/// `current_file_len` prevents an infinite `MapResized` loop on valid databases.
#[cfg(any(windows, test))]
pub(crate) fn is_ro_view_fresh(last_pgno: u64, page_size: usize, ro_mapped_len: u64, current_file_len: u64) -> bool {
    let needed = last_pgno.saturating_add(1).saturating_mul(page_size as u64);
    let effective_needed = needed.min(current_file_len);
    effective_needed <= ro_mapped_len
}

/// Checks whether a Windows `MDB_RDONLY` mapping covers `me_last_pgno`, returning `MapResized`
/// if a peer writer extended `data.mdb` beyond `ro_mapped_len`.
///
/// # Safety
/// `env` must be a valid, open `MDB_env` pointer and the caller must hold L2 `MapGate` (or have
/// exclusive unshared access during `open`).
#[cfg(windows)]
unsafe fn check_ro_view_fresh_raw(
    env: *mut ffi::MDB_env,
    data_mdb: &Path,
    page_size: usize,
    ro_mapped_len: u64,
    map_size: usize,
    max_dbs: u32,
) -> Result<(), StorageError> {
    let mut info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
    // SAFETY: Caller guarantees `env` is open and synchronized.
    let info_rc = unsafe { ffi::mdb_env_info(env, info.as_mut_ptr()) };
    if info_rc != ffi::MDB_SUCCESS {
        return Err(map_mdb_err(info_rc, map_size, max_dbs));
    }
    // SAFETY: `mdb_env_info` succeeded.
    let last_pgno = unsafe { info.assume_init() }.me_last_pgno as u64;
    let current_file_len = fs::metadata(data_mdb)?.len();
    if !is_ro_view_fresh(last_pgno, page_size, ro_mapped_len, current_file_len) {
        return Err(StorageError::MapResized);
    }
    Ok(())
}

/// Adopts an external cross-process map resize (`mdb_env_set_mapsize(env, 0)`) on an unshared
/// environment.
///
/// # Safety
/// - `env` must be a valid, open `MDB_env` pointer with exclusive (unshared) access.
/// - Zero read transactions may be live on `env` (LMDB checks `env->me_txn` for write txns,
///   but unmaps active pages under live RO txns).
unsafe fn adopt_unshared_map_size(env: *mut ffi::MDB_env, map_size: usize, max_dbs: u32) -> Result<(), StorageError> {
    // SAFETY: Enforced by caller per `# Safety` above; `size = 0` adopts the external map size cleanly.
    let rc = unsafe { ffi::mdb_env_set_mapsize(env, 0) };
    if rc != ffi::MDB_SUCCESS {
        return Err(map_mdb_err(rc, map_size, max_dbs));
    }
    Ok(())
}

/// Scans `MAIN_DBI` inside a live read transaction and returns all non-empty UTF-8 NUL-free keys.
fn scan_main_dbi_names(
    txn: *mut ffi::MDB_txn,
    main_dbi: ffi::MDB_dbi,
    map_size: usize,
    max_dbs: u32,
) -> Result<Vec<String>, StorageError> {
    let mut names = Vec::new();
    let mut cur: *mut ffi::MDB_cursor = ptr::null_mut();
    // SAFETY: `txn` and `main_dbi` are live.
    let rc = unsafe { ffi::mdb_cursor_open(txn, main_dbi, &mut cur) };
    if rc != ffi::MDB_SUCCESS {
        return Err(map_mdb_err(rc, map_size, max_dbs));
    }
    let scan_res = (|| -> Result<(), StorageError> {
        let mut k = ffi::MDB_val { mv_size: 0, mv_data: ptr::null_mut() };
        let mut v = ffi::MDB_val { mv_size: 0, mv_data: ptr::null_mut() };
        let mut op = ffi::MDB_FIRST;
        loop {
            // SAFETY: `cur` is valid inside `txn`.
            let rc = unsafe { ffi::mdb_cursor_get(cur, &mut k, &mut v, op) };
            match rc {
                ffi::MDB_SUCCESS => {
                    // SAFETY: `k` points into `txn`'s MVCC pages.
                    let bytes = unsafe { mdb_val_to_slice(&k) };
                    if let Ok(name) = std::str::from_utf8(bytes)
                        && !name.is_empty()
                        && !name.as_bytes().contains(&0)
                    {
                        names.push(name.to_owned());
                    }
                    op = ffi::MDB_NEXT;
                }
                ffi::MDB_NOTFOUND => break,
                other => return Err(map_mdb_err(other, map_size, max_dbs)),
            }
        }
        Ok(())
    })();
    // SAFETY: `cur` was opened in this function and is closed before returning.
    unsafe { ffi::mdb_cursor_close(cur) };
    scan_res?;
    Ok(names)
}

/// Discovers and opens all existing named sub-DBs from `MAIN_DBI` inside a single committed
/// read-only transaction, recording each sub-DB's real on-disk flags via `mdb_dbi_flags`.
fn preopen_existing_subdbs(
    env: *mut ffi::MDB_env,
    map_size: usize,
    max_dbs: u32,
    #[cfg(windows)] ro_guard: (bool, usize, &Path, &mut u64, &mut bool),
) -> Result<(ffi::MDB_dbi, DbiCache), StorageError> {
    #[cfg(windows)]
    let (read_only, page_size, data_mdb, ro_mapped_len, map_broken) = ro_guard;
    #[cfg(windows)]
    let mapped_len = std::cell::Cell::new(*ro_mapped_len);
    #[cfg(windows)]
    let map_broken_cell = std::cell::Cell::new(*map_broken);
    let txn_res = retry_open_on_map_resized(
        || {
            let mut txn: *mut ffi::MDB_txn = ptr::null_mut();
            // SAFETY: `env` is open and not yet shared across threads.
            let rc = unsafe { ffi::mdb_txn_begin(env, ptr::null_mut(), ffi::MDB_RDONLY, &mut txn) };
            if rc != ffi::MDB_SUCCESS {
                return Err(map_mdb_err(rc, map_size, max_dbs));
            }
            #[cfg(windows)]
            if read_only {
                // SAFETY: `env` is open and unshared; abort `txn` before forcing remap if stale.
                if let Err(err) =
                    unsafe { check_ro_view_fresh_raw(env, data_mdb, page_size, mapped_len.get(), map_size, max_dbs) }
                {
                    unsafe { ffi::mdb_txn_abort(txn) };
                    return Err(err);
                }
            }
            Ok(txn)
        },
        || {
            #[cfg(windows)]
            if read_only {
                mapped_len.set(fs::metadata(data_mdb).map(|m| m.len()).unwrap_or(0));
            }
            // SAFETY: `env` is unshared during open and any prior `txn` was aborted before returning `MapResized`.
            let res = unsafe { adopt_unshared_map_size(env, map_size, max_dbs) };
            #[cfg(windows)]
            if res.is_err() {
                map_broken_cell.set(true);
            }
            res
        },
    );
    #[cfg(windows)]
    {
        *ro_mapped_len = mapped_len.get();
        *map_broken = map_broken_cell.get();
    }
    let txn = txn_res?;

    let result = (|| -> Result<(ffi::MDB_dbi, DbiCache), StorageError> {
        let mut main_dbi: ffi::MDB_dbi = 0;
        // SAFETY: `txn` is live; `null` opens LMDB's unnamed `MAIN_DBI`.
        let rc = unsafe { ffi::mdb_dbi_open(txn, ptr::null(), 0, &mut main_dbi) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, map_size, max_dbs));
        }

        let names = scan_main_dbi_names(txn, main_dbi, map_size, max_dbs)?;

        let mut cache = DbiCache::default();
        for name in names {
            let Ok(cname) = CString::new(name.as_str()) else {
                continue;
            };
            let mut dbi: ffi::MDB_dbi = 0;
            // SAFETY: `txn` is live; opening without `MDB_CREATE` only succeeds for genuine sub-DBs.
            let rc = unsafe { ffi::mdb_dbi_open(txn, cname.as_ptr(), 0, &mut dbi) };
            if rc == ffi::MDB_INCOMPATIBLE {
                // Non-sub-DB entries in MAIN_DBI (if any) return MDB_INCOMPATIBLE; skip them safely.
                continue;
            }
            if rc != ffi::MDB_SUCCESS {
                return Err(map_mdb_err(rc, map_size, max_dbs));
            }
            let mut raw_flags: libc::c_uint = 0;
            // SAFETY: `txn` and `dbi` are live.
            let rc = unsafe { ffi::mdb_dbi_flags(txn, dbi, &mut raw_flags) };
            if rc != ffi::MDB_SUCCESS {
                return Err(map_mdb_err(rc, map_size, max_dbs));
            }
            let flags = DbFlags { integer_key: (raw_flags & ffi::MDB_INTEGERKEY) != 0 };
            cache.by_name.insert(name, (dbi, flags));
            cache.insert_id(dbi, flags);
        }

        Ok((main_dbi, cache))
    })();

    match result {
        Ok(res) => {
            // SAFETY: Committing (never aborting!) this RO txn makes every opened `MDB_dbi`
            // permanent in `MDB_env` per LMDB's `mdb_dbi_open` contract.
            let rc = unsafe { ffi::mdb_txn_commit(txn) };
            if rc != ffi::MDB_SUCCESS {
                return Err(map_mdb_err(rc, map_size, max_dbs));
            }
            Ok(res)
        }
        Err(err) => {
            // SAFETY: `txn` is live and aborted cleanly on error.
            unsafe { ffi::mdb_txn_abort(txn) };
            Err(err)
        }
    }
}

impl KvStore for LmdbStore {
    type RoTxn<'a> = LmdbRoTxn<'a>;
    type DirectRoTxn<'a> = LmdbRoTxn<'a>;
    type RwTxn<'a> = LmdbRwTxn<'a>;
    type OwnedRwTxn = LmdbRwTxn<'static>;
    type MapReadGuard = LmdbMapReadGuard;
    type MapWriteGuard<'a> = LmdbMapWriteGuard<'a>;
    type DurablePinToken<'a> = StagedDurablePin<'a>;

    fn lock_map_read(&self) -> Self::MapReadGuard {
        LmdbMapReadGuard {
            _guard: self.inner.map_gate.read_arc(),
            _env: Arc::clone(&self.inner),
            lock_scope: self.inner.lock_scope,
        }
    }

    fn lock_map_write(&self) -> Self::MapWriteGuard<'_> {
        LmdbMapWriteGuard { _guard: self.inner.map_gate.write(), lock_scope: self.inner.lock_scope }
    }

    fn begin_read(&self) -> Result<Self::RoTxn<'_>, StorageError> {
        LmdbRoTxn::begin(self)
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
        LmdbRwTxn::begin(self, map_guard)
    }

    fn begin_write_owned(&self, map_guard: Self::MapReadGuard) -> Result<Self::OwnedRwTxn, StorageError> {
        LmdbRwTxn::begin_owned(self, map_guard)
    }

    fn open_subdb_ro(
        &self,
        txn: &Self::RoTxn<'_>,
        name: &str,
        flags: DbFlags,
    ) -> Result<Option<SubDbHandle>, StorageError> {
        elmdb_storage::KvRead::open_subdb_existing(txn, name, flags)
    }

    fn ensure_subdbs_open(
        &self,
        map_guard: &Self::MapReadGuard,
        names: &[(&str, DbFlags)],
    ) -> Result<(), StorageError> {
        self.inner.assert_map_guard(map_guard)?;
        self.inner.check_map_ok()?;
        {
            let cache = self.inner.dbis.read();
            if names.iter().all(|(name, _)| cache.by_name.contains_key(*name)) {
                return Ok(());
            }
        }

        // Hold L4 `dbi_publish_gate.write()` -> L5 `dbis.write()` across the entire
        // `mdb_txn_begin(RDONLY) -> mdb_dbi_open -> mdb_txn_commit` + cache insertion so no concurrent
        // `ensure_subdbs_open`, `LmdbRoTxn::begin()`, or `copy_compacted()` can race with LMDB's
        // non-atomic `env->me_numdbs` / `env->me_dbflags` updates!
        let _publish = self.inner.dbi_publish_gate.write();
        let mut cache = self.inner.dbis.write();
        if self.inner.active_rw_txns.load(Ordering::Acquire) != 0 {
            return Err(StorageError::InvalidState(
                "cannot call ensure_subdbs_open while a write transaction is active".into(),
            ));
        }
        let missing: Vec<(&str, DbFlags)> =
            names.iter().copied().filter(|(name, _)| !cache.by_name.contains_key(*name)).collect();
        if missing.is_empty() {
            return Ok(());
        }

        let map_size = self.inner.current_map_size();
        // L2 `map_guard` + L4 `dbi_publish_gate.write()` + `dbis.write()` are held; reuse the
        // central `begin_raw_ro_txn_locked` helper so stale-reader reclamation and Windows
        // `MDB_RDONLY` view-freshness checks apply identically here.
        let open_txn = self.inner.begin_raw_ro_txn_locked()?.as_ptr();

        let mut opened: Vec<(String, ffi::MDB_dbi, DbFlags)> = Vec::with_capacity(missing.len());
        let open_res = (|| -> Result<(), StorageError> {
            for (name, expected_flags) in missing {
                let c_name =
                    CString::new(name).map_err(|_| StorageError::InvalidState("sub-DB name contains NUL".into()))?;
                let mut dbi: ffi::MDB_dbi = 0;
                // SAFETY: `open_txn` is live; opening without `MDB_CREATE` only opens committed sub-DBs.
                let rc = unsafe { ffi::mdb_dbi_open(open_txn, c_name.as_ptr(), 0, &mut dbi) };
                match rc {
                    ffi::MDB_SUCCESS => {
                        let mut raw_flags: libc::c_uint = 0;
                        // SAFETY: `open_txn` and `dbi` are live.
                        let frc = unsafe { ffi::mdb_dbi_flags(open_txn, dbi, &mut raw_flags) };
                        if frc != ffi::MDB_SUCCESS {
                            return Err(map_mdb_err(frc, map_size, self.inner.max_dbs));
                        }
                        let actual_flags = DbFlags { integer_key: (raw_flags & ffi::MDB_INTEGERKEY) != 0 };
                        if actual_flags != expected_flags {
                            return Err(StorageError::InvalidState(format!(
                                "sub-DB '{name}' opened read-only with mismatched flags"
                            )));
                        }
                        opened.push((name.to_owned(), dbi, actual_flags));
                    }
                    ffi::MDB_NOTFOUND => {}
                    other => return Err(map_mdb_err(other, map_size, self.inner.max_dbs)),
                }
            }
            Ok(())
        })();

        if let Err(err) = open_res {
            // SAFETY: `open_txn` is live and aborted cleanly on error.
            unsafe { ffi::mdb_txn_abort(open_txn) };
            return Err(err);
        }

        // SAFETY: Committing an `MDB_RDONLY` txn permanently publishes opened DBIs into `MDB_env`
        // while `dbis.write()` prevents concurrent readers from observing torn `me_numdbs`/`me_dbflags`.
        let rc = unsafe { ffi::mdb_txn_commit(open_txn) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, map_size, self.inner.max_dbs));
        }

        for (name, dbi, flags) in opened {
            cache.by_name.insert(name, (dbi, flags));
            cache.insert_id(dbi, flags);
        }
        Ok(())
    }

    fn needs_map_growth(&self) -> Result<Option<usize>, StorageError> {
        let _gate = self.inner.map_gate.read();
        self.inner.check_map_ok()?;
        let mut info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
        // SAFETY: `self.inner.env_ptr()` is open and protected by L2 `map_gate.read()`.
        let rc = unsafe { ffi::mdb_env_info(self.inner.env_ptr(), info.as_mut_ptr()) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        // SAFETY: `mdb_env_info` succeeded.
        let info = unsafe { info.assume_init() };
        let cur_map = info.me_mapsize;
        let used_bytes = info.me_last_pgno.saturating_add(4).saturating_mul(self.inner.page_size);
        let min_headroom = (2 * 1024 * 1024).min(cur_map / 4);
        if used_bytes.saturating_mul(4) >= cur_map.saturating_mul(3)
            || cur_map.saturating_sub(used_bytes) < min_headroom
        {
            Ok(Some(cur_map.saturating_mul(2)))
        } else {
            Ok(None)
        }
    }

    fn grow_map_locked(
        &self,
        map_guard: &Self::MapWriteGuard<'_>,
        min_size: Option<usize>,
        pin_after: bool,
    ) -> Result<usize, StorageError> {
        self.inner.assert_map_write_guard(map_guard)?;
        self.inner.check_no_staged_pins()?;
        self.inner.check_map_ok()?;
        let mut info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
        // SAFETY: `self.inner.env_ptr()` is open and protected by exclusive L2 `map_guard`.
        let rc = unsafe { ffi::mdb_env_info(self.inner.env_ptr(), info.as_mut_ptr()) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        // SAFETY: `mdb_env_info` succeeded.
        let cur = unsafe { info.assume_init() }.me_mapsize;
        // Also read on-disk `mm_mapsize` so we NEVER shrink a map already grown by a peer process.
        let disk_map = read_active_meta_page(&self.inner.data_mdb)
            .ok()
            .and_then(|m| usize::try_from(m.map_size).ok())
            .unwrap_or(cur);
        let base = cur.max(disk_map);
        let doubled = base.saturating_mul(2).max(self.inner.page_size * 16);
        let requested = min_size.unwrap_or(doubled).max(disk_map);
        let page = self.inner.page_size.max(4096);
        let aligned = requested.saturating_add(page - 1) / page * page;
        if aligned <= cur && cur >= disk_map {
            self.inner.map_size.store(cur, Ordering::Release);
            if pin_after {
                self.inner.acquire_pin_retrying_resize_under_write()?;
            }
            return Ok(self.inner.current_map_size());
        }
        // Release any Grouped durable pin strictly BEFORE `mdb_env_set_mapsize` unmaps `me_map`
        // so its `MDB_txn` never holds dangling `me_metas` pointers.
        self.inner.clear_durable_pin_before_remap();
        elmdb_storage::failure_point!(
            LMDB_ENV_SET_MAPSIZE at self.inner.data_mdb.parent().unwrap_or(self.inner.data_mdb.as_path()),
            {
                self.inner.map_broken.store(true, Ordering::SeqCst);
                StorageError::Corrupted(format!(
                    "injected mdb_env_set_mapsize({aligned}) failure; environment is unusable"
                ))
            }
        );
        // SAFETY: Exclusive L2 `map_guard` guarantees zero active transactions (`env->me_txn == NULL`),
        // zero `me_metas` readers, and `durable_pin` has been cleared above.
        let rc = unsafe { ffi::mdb_env_set_mapsize(self.inner.env_ptr(), aligned) };
        if rc != ffi::MDB_SUCCESS {
            // Under `map_gate.write()`, `env->me_txn` is guaranteed NULL, so any failure (including
            // `mmap` returning `EINVAL` for an oversized mapping) occurs after unmapping `env->me_map`
            // and leaves `me_metas` dangling -> fail closed unconditionally!
            self.inner.map_broken.store(true, Ordering::SeqCst);
            return Err(StorageError::Corrupted(format!(
                "mdb_env_set_mapsize({aligned}) failed (rc={rc}); environment is unusable"
            )));
        }
        // Re-read `me_mapsize` in case LMDB clamped `aligned` upward to `minsize`.
        let mut after_info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
        // SAFETY: `self.inner.env_ptr()` is open and remapped.
        let info_rc = unsafe { ffi::mdb_env_info(self.inner.env_ptr(), after_info.as_mut_ptr()) };
        if info_rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(info_rc, aligned, self.inner.max_dbs));
        }
        // SAFETY: `mdb_env_info` succeeded.
        let actual = unsafe { after_info.assume_init() }.me_mapsize;
        self.inner.map_size.store(actual, Ordering::Release);
        if pin_after {
            self.inner.acquire_pin_retrying_resize_under_write()?;
        }
        Ok(self.inner.current_map_size().max(actual))
    }

    fn adopt_resized_map_locked(
        &self,
        map_guard: &Self::MapWriteGuard<'_>,
        pin_after: bool,
    ) -> Result<usize, StorageError> {
        self.inner.assert_map_write_guard(map_guard)?;
        self.inner.check_no_staged_pins()?;
        let actual = self.inner.adopt_map_size_raw_under_write()?;
        if pin_after {
            self.inner.acquire_pin_retrying_resize_under_write()?;
        }
        Ok(self.inner.current_map_size().max(actual))
    }

    fn sync(&self, map_guard: &Self::MapReadGuard) -> Result<(), StorageError> {
        self.inner.assert_map_guard(map_guard)?;
        self.inner.check_map_ok()?;
        elmdb_storage::failure_point!(
            LMDB_ENV_SYNC at self.inner.data_mdb.parent().unwrap_or(self.inner.data_mdb.as_path()),
            StorageError::Io(std::io::Error::other("injected mdb_env_sync failure"))
        );
        // SAFETY: `self.inner.env_ptr()` is open and protected by L2 `map_guard`; `force = 1` flushes even under `MDB_NOSYNC`.
        let rc = unsafe { ffi::mdb_env_sync(self.inner.env_ptr(), 1) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        Ok(())
    }

    fn sync_under_write(&self, map_guard: &Self::MapWriteGuard<'_>) -> Result<(), StorageError> {
        self.inner.assert_map_write_guard(map_guard)?;
        self.inner.check_map_ok()?;
        elmdb_storage::failure_point!(
            LMDB_ENV_SYNC at self.inner.data_mdb.parent().unwrap_or(self.inner.data_mdb.as_path()),
            StorageError::Io(std::io::Error::other("injected mdb_env_sync failure"))
        );
        // SAFETY: `self.inner.env_ptr()` is open and protected by exclusive L2 `map_guard`; `force = 1` flushes even under `MDB_NOSYNC`.
        let rc = unsafe { ffi::mdb_env_sync(self.inner.env_ptr(), 1) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        Ok(())
    }

    fn prepare_durable_pin<'a>(
        &'a self,
        map_guard: &'a Self::MapReadGuard,
    ) -> Result<Self::DurablePinToken<'a>, StorageError> {
        self.inner.assert_map_guard(map_guard)?;
        self.inner.open_staged_durable_pin()
    }

    fn prepare_durable_pin_under_write<'a>(
        &'a self,
        map_guard: &'a Self::MapWriteGuard<'_>,
    ) -> Result<Self::DurablePinToken<'a>, StorageError> {
        self.inner.assert_map_write_guard(map_guard)?;
        self.inner.open_staged_durable_pin()
    }

    fn pin_txnid(token: &Self::DurablePinToken<'_>) -> u64 {
        token.inner.as_ref().expect("staged pin present").txnid
    }

    fn install_durable_pin<'a>(&'a self, token: Self::DurablePinToken<'a>) {
        self.inner.install_durable_pin_token(token);
    }

    fn lock_scope_id(&self) -> LockScopeId {
        self.inner.lock_scope
    }

    fn last_txnid(&self) -> Result<u64, StorageError> {
        let _gate = self.inner.map_gate.read();
        self.inner.check_map_ok()?;
        let mut info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
        // SAFETY: `self.inner.env_ptr()` is open and protected by L2 `map_gate.read()`.
        let rc = unsafe { ffi::mdb_env_info(self.inner.env_ptr(), info.as_mut_ptr()) };
        if rc != ffi::MDB_SUCCESS {
            return Err(map_mdb_err(rc, self.inner.current_map_size(), self.inner.max_dbs));
        }
        // SAFETY: `mdb_env_info` succeeded and initialized `info`.
        Ok(unsafe { info.assume_init() }.me_last_txnid as u64)
    }

    fn roots_sha256(&self) -> Result<[u8; 32], StorageError> {
        Ok(read_active_meta_page_stable(&self.inner.data_mdb)?.roots_sha256)
    }

    fn active_receipt(&self) -> Result<CommitReceipt, StorageError> {
        let meta = read_active_meta_page_stable(&self.inner.data_mdb)?;
        Ok(CommitReceipt { txnid: meta.txnid, roots_sha256: meta.roots_sha256 })
    }

    fn active_receipt_with_meta(&self) -> Result<(CommitReceipt, Option<SealedMeta>), StorageError> {
        let meta = read_active_meta_page_stable(&self.inner.data_mdb)?;
        Ok((CommitReceipt { txnid: meta.txnid, roots_sha256: meta.roots_sha256 }, Some(meta.sealed_meta())))
    }

    fn rollback_to_sealed_meta(
        &self,
        map_guard: &Self::MapWriteGuard<'_>,
        slot: &SyncSlot,
    ) -> Result<(), StorageError> {
        self.inner.assert_map_write_guard(map_guard)?;
        self.inner.check_no_staged_pins()?;
        self.inner.check_map_ok()?;
        let Some(sealed_meta) = slot.sealed_meta else {
            return Err(StorageError::Corrupted(
                "cannot roll back LMDB environment: durability seal is missing sealed_meta".into(),
            ));
        };

        // Ensure zero other processes currently hold the database open before rewriting meta pages.
        let mut open_lock_slot = self.inner.open_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(open_lock_slot.take());
        let excl_open_lock = match try_open_lock_exclusive(&self.inner.dir) {
            Ok(f) => f,
            Err(err) => {
                *open_lock_slot = acquire_open_lock_shared(&self.inner.dir, self.inner.config.read_only).ok().flatten();
                return Err(err);
            }
        };

        // Release any active durable pin and close the old `MDB_env` cleanly under L2 write.
        self.inner.clear_durable_pin_before_remap();
        let old_env = self.inner.env.swap(ptr::null_mut(), Ordering::AcqRel);
        if !old_env.is_null() {
            // SAFETY: Exclusive L2 `MapGate::write()` guarantees zero live transactions or cursors.
            unsafe {
                ffi::mdb_env_close(old_env);
            }
        }
        // Close the old macOS `wsem` + `lock.mdb` fd strictly AFTER `mdb_env_close` and BEFORE
        // removing/recreating `lock.mdb`.
        #[cfg(target_os = "macos")]
        self.inner.wsem.lock().unwrap_or_else(std::sync::PoisonError::into_inner).close_after_env_closed();

        let reopen_res = (|| -> Result<OpenedRawEnv, StorageError> {
            rewrite_meta_pages_to_seal(&self.inner.data_mdb, &sealed_meta)?;
            let _ = fs::remove_file(self.inner.dir.join("lock.mdb"));
            let _ = OsVfs::new().sync_dir(&self.inner.dir);
            open_raw_mdb_env(&self.inner.dir, &self.inner.config)
        })();

        // Downgrade exclusive open lock back to shared without an unlocked gap (Unix) and
        // never silently discard a failed re-lock.
        let shared_lock_res: Result<Option<fs::File>, StorageError> = {
            #[cfg(unix)]
            {
                excl_open_lock.lock_shared().map(|()| Some(excl_open_lock)).map_err(StorageError::from)
            }
            #[cfg(not(unix))]
            {
                drop(excl_open_lock);
                acquire_open_lock_shared(&self.inner.dir, self.inner.config.read_only)
            }
        };

        let opened = match (reopen_res, shared_lock_res) {
            (Ok(o), Ok(shared)) => {
                *open_lock_slot = shared;
                drop(open_lock_slot);
                o
            }
            (Ok(o), Err(lock_err)) => {
                drop(open_lock_slot);
                // SAFETY: `o.env` was just opened above and not published yet; close it cleanly.
                unsafe {
                    ffi::mdb_env_close(o.env.as_ptr());
                }
                self.inner.map_broken.store(true, Ordering::SeqCst);
                return Err(lock_err);
            }
            (Err(err), Ok(shared)) => {
                *open_lock_slot = shared;
                drop(open_lock_slot);
                self.inner.map_broken.store(true, Ordering::SeqCst);
                return Err(err);
            }
            (Err(err), Err(_)) => {
                drop(open_lock_slot);
                self.inner.map_broken.store(true, Ordering::SeqCst);
                return Err(err);
            }
        };

        self.inner.env.store(opened.env.as_ptr(), Ordering::Release);
        self.inner.main_dbi.store(opened.main_dbi, Ordering::Release);
        self.inner.map_size.store(opened.actual_map_size, Ordering::Release);
        #[cfg(windows)]
        if self.inner.read_only {
            self.inner.ro_mapped_len.store(opened.ro_mapped_len, Ordering::Release);
        }
        {
            let _pub = self.inner.dbi_publish_gate.write();
            *self.inner.dbis.write() = opened.cache;
        }
        #[cfg(target_os = "macos")]
        if !self.inner.config.read_only {
            let mut st = self.inner.wsem.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            populate_macos_write_sem(&mut st, &self.inner.dir.join("lock.mdb"));
        }
        Ok(())
    }

    fn was_pre_open_rolled_back(&self) -> bool {
        self.inner.pre_open_rolled_back
    }

    fn freelist_bytes_for_backpressure(&self, map_guard: &Self::MapReadGuard) -> Result<(u64, u64), StorageError> {
        self.inner.assert_map_guard(map_guard)?;
        self.inner.check_map_ok()?;
        let file_size = fs::metadata(&self.inner.data_mdb).map(|m| m.len()).unwrap_or(0);
        let _publish = self.inner.dbi_publish_gate.read_txn();
        let raw = self.inner.begin_raw_ro_txn_locked()?;
        let pages_res = count_freelist_pages_raw(raw.as_ptr(), self.inner.current_map_size(), self.inner.max_dbs);
        // SAFETY: `raw` is a live `MDB_RDONLY` txn opened above; abort cleanly.
        unsafe {
            ffi::mdb_txn_abort(raw.as_ptr());
        }
        let pages = pages_res?;
        Ok((pages.saturating_mul(self.inner.page_size as u64), file_size))
    }

    fn map_size(&self) -> usize {
        self.inner.current_map_size()
    }

    fn page_size(&self) -> usize {
        self.inner.page_size
    }

    fn copy_compacted(&self, target_dir: &Path) -> Result<CommitReceipt, StorageError> {
        LmdbStore::copy_compacted(self, target_dir)
    }

    fn copy_compacted_with_meta(&self, target_dir: &Path) -> Result<(CommitReceipt, Option<SealedMeta>), StorageError> {
        LmdbStore::copy_compacted_with_meta(self, target_dir)
    }
}

#[inline]
fn should_retry_copy_after_reader_check(check_rc: libc::c_int, dead: libc::c_int) -> bool {
    check_rc == ffi::MDB_SUCCESS && dead > 0
}

fn path_to_cstring(path: &Path) -> Result<CString, StorageError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| StorageError::InvalidState("database path contains interior NUL".into()))
    }
    #[cfg(not(unix))]
    {
        let s = path.to_str().ok_or_else(|| StorageError::InvalidState("database path is not valid UTF-8".into()))?;
        CString::new(s).map_err(|_| StorageError::InvalidState("database path contains interior NUL".into()))
    }
}

/// On macOS, LMDB with `MDB_USE_POSIX_SEM` uses a named POSIX write semaphore `/MDBw<pack85(mti_mutexid)>`
/// derived from `MDB_txbody::mtb_mutexid` at byte offset 24 of `lock.mdb`.
///
/// Opens `lock.mdb` at most once and keeps the descriptor alive in `state.lock_mdb_file` until
/// `mdb_env_close` finishes, because POSIX `close(fd)` on *any* descriptor for `lock.mdb` would
/// release LMDB's `fcntl(F_RDLCK)` lock on that inode!
#[cfg(target_os = "macos")]
pub(crate) fn populate_macos_write_sem(state: &mut MacosWriteSemState, lock_mdb: &Path) {
    use std::os::unix::fs::FileExt;
    const MDB_MAGIC: u32 = 0xBEEF_C0DE;
    const MDB_A85: &[u8; 85] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

    if state.sem.is_some() {
        return;
    }
    if state.lock_mdb_file.is_none() {
        match fs::File::open(lock_mdb) {
            Ok(file) => state.lock_mdb_file = Some(file),
            Err(_) => return,
        }
    }
    let Some(file) = state.lock_mdb_file.as_ref() else {
        return;
    };
    let mut header = [0u8; 32];
    if file.read_exact_at(&mut header, 0).is_err() {
        return;
    }
    let magic = u32::from_ne_bytes([header[0], header[1], header[2], header[3]]);
    if magic != MDB_MAGIC {
        return;
    }
    let mut mutexid = u64::from_ne_bytes([
        header[24], header[25], header[26], header[27], header[28], header[29], header[30], header[31],
    ]);
    let mut name = Vec::with_capacity(20);
    name.extend_from_slice(b"/MDBw");
    for _ in 0..10 {
        if mutexid == 0 {
            break;
        }
        name.push(MDB_A85[(mutexid % 85) as usize]);
        mutexid /= 85;
    }
    let Ok(cname) = CString::new(name) else {
        return;
    };
    // SAFETY: `cname` is a NUL-terminated POSIX semaphore name; `oflag = 0` opens the existing semaphore.
    let sem = unsafe { libc::sem_open(cname.as_ptr(), 0) };
    if sem == libc::SEM_FAILED || sem.is_null() {
        return;
    }
    state.sem = NonNull::new(sem);
}

/// Acquires an exclusive kernel-released per-OFD `flock(LOCK_EX)` on `writer.lock` and, while
/// holding it (guaranteeing no live elmdb writer holds LMDB's write semaphore), probes LMDB's
/// POSIX write semaphore and posts it if a `SIGKILL`ed previous writer left it at 0.
#[cfg(target_os = "macos")]
pub(crate) fn acquire_macos_writer_flock_and_recover(inner: &LmdbEnvInner) -> Result<fs::File, StorageError> {
    use std::os::fd::AsRawFd;

    let file =
        fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&inner.writer_lock_path)?;
    let fd = file.as_raw_fd();
    loop {
        // SAFETY: `fd` is an open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(StorageError::Io(err));
    }

    // Lazily populate `wsem` using the kept-open `lock.mdb` descriptor (never closing `lock.mdb`).
    let mut sem_slot = inner.wsem.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if sem_slot.sem.is_none()
        && let Some(dir) = inner.data_mdb.parent()
    {
        populate_macos_write_sem(&mut sem_slot, &dir.join("lock.mdb"));
    }
    if let Some(sem) = sem_slot.sem {
        // We hold exclusive `flock(LOCK_EX)` on `writer.lock`, so zero live elmdb writers hold `me_wmutex`.
        // - If `sem_trywait` succeeds (count 1 -> 0), immediately `sem_post` (0 -> 1).
        // - If `sem_trywait` returns `EAGAIN` (count == 0), the previous writer was killed mid-write:
        //   call `sem_post` (0 -> 1) to recover the dead-owner semaphore before `mdb_txn_begin`.
        loop {
            // SAFETY: `sem` is an open `sem_t*` kept alive while `sem_slot` is locked.
            let rc = unsafe { libc::sem_trywait(sem.as_ptr()) };
            if rc == 0 {
                // SAFETY: We just decremented `sem` from 1 -> 0; restore it to 1.
                unsafe {
                    libc::sem_post(sem.as_ptr());
                }
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::EAGAIN) {
                // SAFETY: No live writer holds `writer.lock`, so count == 0 proves dead-owner abandonment;
                // posting restores the semaphore count from 0 -> 1.
                unsafe {
                    libc::sem_post(sem.as_ptr());
                }
                break;
            }
            break;
        }
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use elmdb_storage::{KvStore, StorageError};

    use super::{LmdbConfig, LmdbStore, adopt_unshared_map_size, retry_open_on_map_resized};

    #[test]
    fn retry_open_on_map_resized_adopts_and_propagates_errors() {
        let mut adopts = 0usize;
        let mut attempts = 0usize;
        let ok = retry_open_on_map_resized(
            || {
                attempts += 1;
                if attempts <= 2 { Err(StorageError::MapResized) } else { Ok(99usize) }
            },
            || {
                adopts += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!((ok, attempts, adopts), (99, 3, 2));

        let mut adopts = 0usize;
        let err = retry_open_on_map_resized::<usize>(
            || Err(StorageError::InvalidState("boom".into())),
            || {
                adopts += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(err, StorageError::InvalidState(_)));
        assert_eq!(adopts, 0);

        let err = retry_open_on_map_resized::<usize>(
            || Err(StorageError::MapResized),
            || Err(StorageError::Corrupted("adopt failed".into())),
        )
        .unwrap_err();
        assert!(matches!(err, StorageError::Corrupted(_)));

        let mut adopts = 0usize;
        let err = retry_open_on_map_resized::<usize>(
            || Err(StorageError::MapResized),
            || {
                adopts += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(err, StorageError::MapResized));
        assert_eq!(adopts, 32);
    }

    #[test]
    fn adopt_unshared_map_size_succeeds_idle_and_fails_with_live_txn() {
        let dir = tempfile::tempdir().unwrap();
        let store = LmdbStore::open(dir.path(), LmdbConfig::default()).unwrap();
        // SAFETY: Test holds exclusive ownership of `store` with zero live transactions.
        unsafe { adopt_unshared_map_size(store.inner.env_ptr(), store.map_size(), store.inner.max_dbs) }.unwrap();

        let _rw = store.begin_write(store.lock_map_read()).unwrap();
        // SAFETY: Test holds exclusive ownership with zero live RO txns; LMDB checks `me_txn != NULL`
        // for active write txns and returns `EINVAL` without unmapping.
        let err = unsafe { adopt_unshared_map_size(store.inner.env_ptr(), store.map_size(), store.inner.max_dbs) }
            .unwrap_err();
        assert!(matches!(err, StorageError::InvalidState(_) | StorageError::Io(_)));
    }

    #[cfg(windows)]
    #[test]
    fn windows_boot_id_and_timeofday_check_work() {
        use super::{is_valid_timeofday_query, windows_boot_id};

        assert!(is_valid_timeofday_query(0, 48, 48));
        assert!(is_valid_timeofday_query(1, 56, 48));
        assert!(!is_valid_timeofday_query(-1, 48, 48));
        assert!(!is_valid_timeofday_query(0, 47, 48));
        assert!(!is_valid_timeofday_query(-1, 0, 48));

        let first = windows_boot_id().expect("NtQuerySystemInformation must succeed on Windows");
        let second = windows_boot_id().expect("second boot_id call must succeed");
        assert_ne!(first, elmdb_storage::BootId([0u8; 16]), "Windows boot_id must be non-zero");
        assert_eq!(first, second, "Windows boot_id must be stable within a boot");
    }

    #[cfg(windows)]
    #[test]
    fn windows_ro_view_fresh_and_preopen_refresh_stale_len() {
        use std::sync::atomic::Ordering;

        use elmdb_storage::{DbFlags, DurabilityGate, DurabilityMode, OsVfs};

        use super::{check_ro_view_fresh_raw, ffi, preopen_existing_subdbs};

        let dir = tempfile::tempdir().unwrap();
        {
            let rw = LmdbStore::open(dir.path(), LmdbConfig::default()).unwrap();
            assert!(rw.inner.ensure_ro_view_fresh().is_ok(), "writable env skips RO view freshness check");
            let (gate, _) = DurabilityGate::open(rw, OsVfs::new(), dir.path(), DurabilityMode::Unsafe).unwrap();
            let mut w = gate.begin_write().unwrap();
            let db = w.open_subdb("items", DbFlags::DEFAULT).unwrap();
            w.put(db, b"k", b"v").unwrap();
            w.commit().unwrap();
        }
        let ro = LmdbStore::open(dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        let env = ro.inner.env_ptr();
        let page_size = ro.inner.page_size;
        let map_size = ro.map_size();
        let max_dbs = ro.inner.max_dbs;
        let mut info = std::mem::MaybeUninit::<ffi::MDB_envinfo>::uninit();
        assert_eq!(unsafe { ffi::mdb_env_info(env, info.as_mut_ptr()) }, ffi::MDB_SUCCESS);
        let exact_needed = (unsafe { info.assume_init() }.me_last_pgno as u64 + 1) * (page_size as u64);
        assert!(exact_needed > 0);

        // Exact boundary: `needed == ro_mapped_len` is fresh (`Ok`), `needed > ro_mapped_len` is stale (`MapResized`).
        assert!(
            unsafe { check_ro_view_fresh_raw(env, &ro.inner.data_mdb, page_size, exact_needed, map_size, max_dbs) }
                .is_ok()
        );
        assert!(matches!(
            unsafe { check_ro_view_fresh_raw(env, &ro.inner.data_mdb, page_size, exact_needed - 1, map_size, max_dbs) },
            Err(StorageError::MapResized)
        ));

        // Directly exercise `LmdbEnvInner::ensure_ro_view_fresh` on fresh vs stale `ro_mapped_len`.
        assert!(ro.inner.ensure_ro_view_fresh().is_ok());
        let saved_len = ro.inner.ro_mapped_len.swap(0, Ordering::AcqRel);
        assert!(matches!(ro.inner.ensure_ro_view_fresh(), Err(StorageError::MapResized)));
        ro.inner.ro_mapped_len.store(saved_len, Ordering::Release);
        // Stale `ro_mapped_len = 0` must trigger `MapResized`, refresh `ro_mapped_len` from `data.mdb`,
        // remap the unshared env, and discover the `"items"` sub-DB.
        let mut stale_len = 0u64;
        let mut map_broken = false;
        let (_main, cache) = preopen_existing_subdbs(
            env,
            map_size,
            max_dbs,
            (true, page_size, &ro.inner.data_mdb, &mut stale_len, &mut map_broken),
        )
        .expect("preopen must recover from stale RO mapped length");
        assert!(!map_broken);
        assert!(stale_len >= exact_needed, "preopen must refresh ro_mapped_len from data.mdb");
        assert!(cache.by_name.contains_key("items"));
    }

    #[test]
    fn copy_logical_snapshot_ro_preserves_subdbs_flags_and_data() {
        use elmdb_storage::{DbFlags, DurabilityGate, DurabilityMode, KvRead, OsVfs};

        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        {
            let rw = LmdbStore::open(src_dir.path(), LmdbConfig::default()).unwrap();
            let (gate, _) = DurabilityGate::open(rw, OsVfs::new(), src_dir.path(), DurabilityMode::Strict).unwrap();
            let mut w = gate.begin_write().unwrap();
            let kv = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
            let ints = w.open_subdb("ints", DbFlags::INTEGER_KEY).unwrap();
            w.put(kv, b"alpha", b"one").unwrap();
            w.put(ints, &42u64.to_ne_bytes(), b"answer").unwrap();
            w.commit().unwrap();
        }
        let ro_store =
            LmdbStore::open(src_dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        let receipt = ro_store.copy_logical_snapshot_ro(dst_dir.path()).unwrap();
        assert!(receipt.txnid >= 1);
        assert!(!dst_dir.path().join("lock.mdb").exists(), "logical backup must not leave stray lock.mdb");

        let verify = LmdbStore::open(dst_dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        let ro = verify.begin_read().unwrap();
        let kv = verify.open_subdb_ro(&ro, "kv", DbFlags::DEFAULT).unwrap().expect("kv subdb");
        let ints = verify.open_subdb_ro(&ro, "ints", DbFlags::INTEGER_KEY).unwrap().expect("ints subdb");
        assert_eq!(ro.get(kv, b"alpha").unwrap().as_deref(), Some(b"one".as_slice()));
        assert_eq!(ro.get(ints, &42u64.to_ne_bytes()).unwrap().as_deref(), Some(b"answer".as_slice()));
    }

    #[test]
    fn copy_logical_snapshot_ro_chunks_standard_integer_and_empty_subdbs() {
        use elmdb_storage::{DbFlags, DurabilityGate, DurabilityMode, KvCursor, KvRead, OsVfs};

        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        {
            let rw = LmdbStore::open(src_dir.path(), LmdbConfig::default()).unwrap();
            let (gate, _) = DurabilityGate::open(rw, OsVfs::new(), src_dir.path(), DurabilityMode::Strict).unwrap();
            let mut w = gate.begin_write().unwrap();
            let kv = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
            let ints = w.open_subdb("ints", DbFlags::INTEGER_KEY).unwrap();
            let _empty = w.open_subdb("empty", DbFlags::DEFAULT).unwrap();
            for i in 0u32..25 {
                let k = format!("key-{i:03}");
                let v = format!("payload-{i:03}-{}", "x".repeat(48));
                w.put(kv, k.as_bytes(), v.as_bytes()).unwrap();
            }
            for i in [0u64, 1, 7, 42, 100, 1000, u64::MAX - 1] {
                w.put(ints, &i.to_ne_bytes(), format!("int-{i}").as_bytes()).unwrap();
            }
            w.commit().unwrap();
        }
        let ro_store =
            LmdbStore::open(src_dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        // 1. Key-count chunking alone (max 3 keys, unlimited bytes) + tiny initial map (64 KiB) to exercise MapFull grow.
        let receipt = ro_store.copy_logical_snapshot_ro_with_limits(dst_dir.path(), 3, usize::MAX, 64 * 1024).unwrap();
        // 25 kv keys -> 9 chunks + 7 int keys -> 3 chunks + 1 empty sub-DB = 13 commits!
        assert_eq!(receipt.txnid, 13, "expected exact key-chunked commits, got txnid {}", receipt.txnid);
        assert!(!dst_dir.path().join("lock.mdb").exists());

        // 2. Byte-size chunking alone (unlimited keys, max 120 bytes) must also split into many commits.
        let dst_bytes_dir = tempfile::tempdir().unwrap();
        let receipt_bytes = ro_store
            .copy_logical_snapshot_ro_with_limits(dst_bytes_dir.path(), usize::MAX, 120, 4 * 1024 * 1024)
            .unwrap();
        assert!(receipt_bytes.txnid >= 12, "expected byte-chunked commits, got txnid {}", receipt_bytes.txnid);

        let verify = LmdbStore::open(dst_dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        let ro = verify.begin_read().unwrap();
        let kv = verify.open_subdb_ro(&ro, "kv", DbFlags::DEFAULT).unwrap().expect("kv subdb");
        let ints = verify.open_subdb_ro(&ro, "ints", DbFlags::INTEGER_KEY).unwrap().expect("ints subdb");
        let empty = verify.open_subdb_ro(&ro, "empty", DbFlags::DEFAULT).unwrap().expect("empty subdb");
        assert!(ro.cursor(empty).unwrap().first().unwrap().is_none(), "empty subdb must remain empty");
        for i in 0u32..25 {
            let k = format!("key-{i:03}");
            let expected = format!("payload-{i:03}-{}", "x".repeat(48));
            assert_eq!(ro.get(kv, k.as_bytes()).unwrap().as_deref(), Some(expected.as_bytes()));
        }
        for i in [0u64, 1, 7, 42, 100, 1000, u64::MAX - 1] {
            let expected = format!("int-{i}");
            assert_eq!(ro.get(ints, &i.to_ne_bytes()).unwrap().as_deref(), Some(expected.as_bytes()));
        }
    }

    #[test]
    fn open_failure_after_env_open_closes_env_and_releases_files() {
        use elmdb_storage::{DbFlags, DurabilityGate, DurabilityMode, OsVfs};

        let dir = tempfile::tempdir().unwrap();
        {
            let rw = LmdbStore::open(dir.path(), LmdbConfig { max_dbs: 8, ..LmdbConfig::default() }).unwrap();
            let (gate, _) = DurabilityGate::open(rw, OsVfs::new(), dir.path(), DurabilityMode::Unsafe).unwrap();
            let mut w = gate.begin_write().unwrap();
            for name in ["sub_a", "sub_b", "sub_c"] {
                let db = w.open_subdb(name, DbFlags::DEFAULT).unwrap();
                w.put(db, b"k", b"v").unwrap();
            }
            w.commit().unwrap();
        }

        // `mdb_env_open` succeeds and maps `data.mdb`, then `preopen_existing_subdbs` fails with `DbsFull`.
        // Cleanup must still call `mdb_env_close` when `map_broken` is false so file handles and mappings
        // are released (which Windows enforces on `remove_file`).
        let err = LmdbStore::open(dir.path(), LmdbConfig { max_dbs: 1, ..LmdbConfig::default() })
            .err()
            .expect("expected DbsFull error");
        assert!(matches!(err, StorageError::DbsFull { max_dbs: 1 }), "expected DbsFull, got {err:?}");

        std::fs::remove_file(dir.path().join("data.mdb"))
            .expect("failed open must close env and release data.mdb mapping");
        let lock_path = dir.path().join("lock.mdb");
        if lock_path.exists() {
            std::fs::remove_file(lock_path).expect("failed open must close env and release lock.mdb handle");
        }
    }

    #[test]
    fn map_read_guard_retains_env_and_rejects_cross_store_reuse_after_drop_reopen() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();

        let store_a = LmdbStore::open(dir_a.path(), LmdbConfig::default()).unwrap();
        let guard_a = store_a.lock_map_read();
        // Drop `store_a` while `guard_a` is still live: `LmdbMapReadGuard` MUST retain
        // `Arc<LmdbEnvInner>` so `MDB_env` cannot be freed/reused and `dir_a` stays locked.
        drop(store_a);
        assert!(
            matches!(LmdbStore::open(dir_a.path(), LmdbConfig::default()), Err(StorageError::DatabaseLocked(_))),
            "LmdbMapReadGuard must retain LmdbEnvInner so MDB_env cannot be freed while guard is live"
        );

        let store_b = LmdbStore::open(dir_b.path(), LmdbConfig::default()).unwrap();
        assert!(
            matches!(store_b.sync(&guard_a), Err(StorageError::InvalidState(_))),
            "store_b must reject guard_a via LockScopeId mismatch"
        );
        assert!(
            matches!(store_b.begin_write(guard_a), Err(StorageError::InvalidState(_))),
            "store_b.begin_write must reject guard_a from another store"
        );
        // Once `guard_a` has been dropped (consumed above), `dir_a` can be reopened cleanly.
        let reopened_a = LmdbStore::open(dir_a.path(), LmdbConfig::default()).unwrap();
        let guard_reopened = reopened_a.lock_map_read();
        assert!(matches!(store_b.sync(&guard_reopened), Err(StorageError::InvalidState(_))));
    }

    #[test]
    fn ro_view_freshness_clamps_to_file_len_for_freed_trailing_overflow_pages() {
        use elmdb_storage::{DbFlags, DurabilityGate, DurabilityMode, KvRead, OsVfs};

        // Direct boundary check: valid LMDB file where `file_len < (last_pgno + 1) * page_size`.
        let page_size = 4096usize;
        let last_pgno = 100u64;
        let file_len = 60 * page_size as u64;
        // Mapped the entire file -> MUST be fresh (not infinite MapResized!).
        assert!(super::is_ro_view_fresh(last_pgno, page_size, file_len, file_len));
        // Mapped less than current file length -> MUST be stale.
        assert!(!super::is_ro_view_fresh(last_pgno, page_size, file_len - 1, file_len));
        // Normal case where file grew beyond last_pgno: only need `(last_pgno + 1) * page_size`.
        let needed = (last_pgno + 1) * page_size as u64;
        assert!(super::is_ro_view_fresh(last_pgno, page_size, needed, needed + 65536));
        assert!(!super::is_ro_view_fresh(last_pgno, page_size, needed - 1, needed + 65536));

        // Cross-platform integration check: create an LMDB file with trailing freed overflow pages
        // (or standard multi-page overflow) and verify MDB_RDONLY opens and reads cleanly.
        let dir = tempfile::tempdir().unwrap();
        {
            let rw = LmdbStore::open(dir.path(), LmdbConfig::default()).unwrap();
            let (gate, _) = DurabilityGate::open(rw, OsVfs::new(), dir.path(), DurabilityMode::Strict).unwrap();
            let mut w = gate.begin_write().unwrap();
            let db = w.open_subdb("items", DbFlags::DEFAULT).unwrap();
            w.put(db, b"keep", b"alive").unwrap();
            w.put(db, b"big", &vec![0xABu8; 64 * 1024]).unwrap();
            w.del(db, b"big").unwrap();
            w.commit().unwrap();
        }
        let ro = LmdbStore::open(dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        let tx = ro.begin_read().unwrap();
        let db = ro.open_subdb_ro(&tx, "items", DbFlags::DEFAULT).unwrap().unwrap();
        assert_eq!(tx.get(db, b"keep").unwrap().as_deref(), Some(b"alive".as_slice()));
    }

    #[test]
    fn copy_logical_snapshot_ro_discovers_new_subdbs_and_skips_non_subdb_main_keys() {
        use elmdb_storage::{DbFlags, DurabilityGate, DurabilityMode, KvRead, OsVfs};
        use lmdb_master_sys as ffi;

        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        {
            let rw = LmdbStore::open(src_dir.path(), LmdbConfig::default()).unwrap();
            let (gate, _) = DurabilityGate::open(rw, OsVfs::new(), src_dir.path(), DurabilityMode::Strict).unwrap();
            let mut w = gate.begin_write().unwrap();
            let s1 = w.open_subdb("s1", DbFlags::DEFAULT).unwrap();
            w.put(s1, b"k1", b"v1").unwrap();
            w.commit().unwrap();
            // Insert a plain non-subdb key directly into MAIN_DBI to exercise non-subdb skipping in discovery!
            let _mg = gate.store().lock_map_read();
            let mut raw_txn: *mut ffi::MDB_txn = std::ptr::null_mut();
            let mut k = ffi::MDB_val { mv_size: 14, mv_data: b"plain_main_key".as_ptr().cast_mut().cast() };
            let mut v = ffi::MDB_val { mv_size: 11, mv_data: b"not-a-subdb".as_ptr().cast_mut().cast() };
            // SAFETY: live env pointer guarded by `_mg`, single-threaded test.
            unsafe {
                assert_eq!(ffi::mdb_txn_begin(gate.store().inner.env_ptr(), std::ptr::null_mut(), 0, &mut raw_txn), 0);
                assert_eq!(ffi::mdb_put(raw_txn, gate.store().inner.main_dbi(), &mut k, &mut v, 0), 0);
                assert_eq!(ffi::mdb_txn_commit(raw_txn), 0);
            }
            drop(_mg);
            gate.sync().unwrap();
        }
        let ro_store =
            LmdbStore::open(src_dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        // Case A: `s1` already cached, ONLY a plain non-subdb key is missing -> `opened == 0, non_subdb_keys.len() == 1`.
        let dst_dir_a = tempfile::tempdir().unwrap();
        assert!(ro_store.copy_logical_snapshot_ro(dst_dir_a.path()).unwrap().txnid >= 1);

        // Case B: clear `s1` from cache in a DB WITHOUT non-subdb keys -> `opened == 1, non_subdb_keys.is_empty()`.
        let src_dir_b = tempfile::tempdir().unwrap();
        {
            let rw = LmdbStore::open(src_dir_b.path(), LmdbConfig::default()).unwrap();
            let (gate, _) = DurabilityGate::open(rw, OsVfs::new(), src_dir_b.path(), DurabilityMode::Strict).unwrap();
            let mut w = gate.begin_write().unwrap();
            let s1 = w.open_subdb("s1", DbFlags::DEFAULT).unwrap();
            w.put(s1, b"k1", b"v1").unwrap();
            w.commit().unwrap();
        }
        let ro_store_b =
            LmdbStore::open(src_dir_b.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        {
            let mut cache = ro_store_b.inner.dbis.write();
            cache.by_name.remove("s1");
        }
        let receipt = ro_store_b.copy_logical_snapshot_ro(dst_dir.path()).unwrap();
        assert!(receipt.txnid >= 1);

        let verify = LmdbStore::open(dst_dir.path(), LmdbConfig { read_only: true, ..LmdbConfig::default() }).unwrap();
        let tx = verify.begin_read().unwrap();
        let s1 = verify.open_subdb_ro(&tx, "s1", DbFlags::DEFAULT).unwrap().expect("s1 discovered and copied");
        assert_eq!(tx.get(s1, b"k1").unwrap().as_deref(), Some(b"v1".as_slice()));
    }

    #[test]
    fn stack1_lmdb_mutant_kill_open_lock_pre_open_rollback_reader_check_and_roots() {
        use std::io::ErrorKind;

        use elmdb_storage::{BootId, DbFlags, DurabilityMode, KvRead, KvStore, SEALED_META_BYTES, SyncSlot};
        use lmdb_master_sys as ffi;

        // 1. `is_ro_open_lock_ignorable`, `map_ro_lock_io`, `ignore_ro_lock_err`, & `should_retry_copy_after_reader_check`.
        assert!(super::is_ro_open_lock_ignorable(ErrorKind::PermissionDenied, false));
        assert!(super::is_ro_open_lock_ignorable(ErrorKind::ReadOnlyFilesystem, false));
        assert!(!super::is_ro_open_lock_ignorable(ErrorKind::NotFound, false));
        assert!(super::is_ro_open_lock_ignorable(ErrorKind::NotFound, true));
        assert!(!super::is_ro_open_lock_ignorable(ErrorKind::BrokenPipe, true));

        assert_eq!(super::map_ro_lock_io(Ok(7u32), false).unwrap(), Some(7));
        assert_eq!(
            super::map_ro_lock_io::<u32>(Err(std::io::Error::from(ErrorKind::PermissionDenied)), false).unwrap(),
            None
        );
        assert_eq!(super::map_ro_lock_io::<u32>(Err(std::io::Error::from(ErrorKind::NotFound)), true).unwrap(), None);
        assert!(super::map_ro_lock_io::<u32>(Err(std::io::Error::from(ErrorKind::NotFound)), false).is_err());
        assert!(super::map_ro_lock_io::<u32>(Err(std::io::Error::from(ErrorKind::BrokenPipe)), true).is_err());

        assert_eq!(super::ignore_ro_lock_err(Ok(Some(9u32)), false).unwrap(), Some(9));
        assert_eq!(
            super::ignore_ro_lock_err::<u32>(
                Err(StorageError::Io(std::io::Error::from(ErrorKind::PermissionDenied))),
                false
            )
            .unwrap(),
            None
        );
        assert!(
            super::ignore_ro_lock_err::<u32>(Err(StorageError::Io(std::io::Error::from(ErrorKind::BrokenPipe))), false)
                .is_err()
        );
        assert!(super::ignore_ro_lock_err::<u32>(Err(StorageError::Corrupted("x".into())), false).is_err());

        assert!(super::should_retry_copy_after_reader_check(ffi::MDB_SUCCESS, 1));
        assert!(!super::should_retry_copy_after_reader_check(ffi::MDB_SUCCESS, 0));
        assert!(!super::should_retry_copy_after_reader_check(ffi::MDB_SUCCESS, -1));
        assert!(!super::should_retry_copy_after_reader_check(ffi::MDB_INVALID, 1));

        // 2. `evaluate_pre_open_meta_rollback` boundary matrix.
        let mk = |slot: u8, txnid: u64, roots: [u8; 32], main_root: u64, free_root: u64| crate::meta::MetaPageInfo {
            slot,
            page_size: 4096,
            map_size: 16384,
            free_root,
            main_root,
            last_pg: 3,
            txnid,
            roots_sha256: roots,
            raw_meta: [0u8; SEALED_META_BYTES],
        };
        let seal =
            SyncSlot { seq: 1, txnid: 5, boot_id: BootId([0x11; 16]), roots_sha256: [0xAA; 32], sealed_meta: None };
        assert!(matches!(
            super::evaluate_pre_open_meta_rollback(None, None, 16384, &seal, 4096, false),
            Err(StorageError::Corrupted(_))
        ));
        let m_old0 = mk(0, 3, [0x01; 32], 2, u64::MAX);
        let m_old1 = mk(1, 4, [0x02; 32], 2, u64::MAX);
        assert!(matches!(
            super::evaluate_pre_open_meta_rollback(Some(m_old0), Some(m_old1), 16384, &seal, 4096, false),
            Err(StorageError::Corrupted(_))
        ));
        let m_match0 = mk(0, 4, [0x02; 32], 2, u64::MAX);
        let m_match1 = mk(1, 5, [0xAA; 32], 2, u64::MAX);
        assert!(
            !super::evaluate_pre_open_meta_rollback(Some(m_match0), Some(m_match1), 16384, &seal, 4096, false).unwrap()
        );
        assert!(
            super::evaluate_pre_open_meta_rollback(Some(m_match0), Some(m_match1), 16384, &seal, 4096, true).unwrap()
        );
        // Ahead txnid with same roots -> needs rollback!
        let m_ahead = mk(0, 6, [0xAA; 32], 2, u64::MAX);
        assert!(
            super::evaluate_pre_open_meta_rollback(Some(m_ahead), Some(m_match1), 16384, &seal, 4096, false).unwrap()
        );
        // Same txnid with mismatched roots -> needs rollback!
        let m_bad_roots = mk(1, 5, [0xBB; 32], 2, u64::MAX);
        assert!(
            super::evaluate_pre_open_meta_rollback(Some(m_match0), Some(m_bad_roots), 16384, &seal, 4096, false)
                .unwrap()
        );
        // Past-EOF main_root (4 >= max_pgno=4) and past-EOF free_root (4 >= max_pgno=4) -> needs rollback!
        let m_eof_main = mk(0, 4, [0x02; 32], 4, u64::MAX);
        assert!(
            super::evaluate_pre_open_meta_rollback(Some(m_eof_main), Some(m_match1), 16384, &seal, 4096, false)
                .unwrap()
        );
        let m_eof_free = mk(0, 4, [0x02; 32], 2, 4);
        assert!(
            super::evaluate_pre_open_meta_rollback(Some(m_eof_free), Some(m_match1), 16384, &seal, 4096, false)
                .unwrap()
        );
        // Torn slot 0 (`(None, Some(m_match1))`) -> needs rollback!
        assert!(super::evaluate_pre_open_meta_rollback(None, Some(m_match1), 16384, &seal, 4096, false).unwrap());
        // Active slot is 0 (`m0.txnid > m1.txnid`) matching seal -> clean!
        let m_a0 = mk(0, 5, [0xAA; 32], 2, u64::MAX);
        let m_a1 = mk(1, 4, [0x02; 32], 2, u64::MAX);
        assert!(!super::evaluate_pre_open_meta_rollback(Some(m_a0), Some(m_a1), 16384, &seal, 4096, false).unwrap());

        // 3. `open_lock` held shared while open (`try_open_lock_exclusive` -> `DatabaseLocked`), released on drop,
        //    `roots_sha256` matches active receipt, `reader_check()` returns 0 when clean, `rollback_to_sealed_meta` works,
        //    and `maybe_pre_open_rollback` returns false on empty file & Err(Corrupted) on corrupt sidecar!
        let dir = tempfile::tempdir().unwrap();
        // Empty `data.mdb` (exists with 0 bytes) -> `maybe_pre_open_rollback` returns Ok(false).
        std::fs::write(dir.path().join("data.mdb"), b"").unwrap();
        assert!(!super::maybe_pre_open_rollback(dir.path(), BootId([1; 16]), DurabilityMode::Grouped, false).unwrap());
        std::fs::remove_file(dir.path().join("data.mdb")).unwrap();

        let store = LmdbStore::open(dir.path(), LmdbConfig::default()).unwrap();
        let (gate, _) =
            elmdb_storage::DurabilityGate::open(store, elmdb_storage::OsVfs::new(), dir.path(), DurabilityMode::Unsafe)
                .unwrap();
        let store = gate.store();
        assert!(
            matches!(super::try_open_lock_exclusive(dir.path()), Err(StorageError::DatabaseLocked(_))),
            "live LmdbStore must hold elmdb.open.lock shared"
        );
        let db = {
            let mut rw = gate.begin_write().unwrap();
            let db = rw.open_subdb("kv", DbFlags::DEFAULT).unwrap();
            rw.put(db, b"k", b"v1").unwrap();
            rw.commit().unwrap();
            db
        };
        let (r1, meta1) = store.active_receipt_with_meta().unwrap();
        assert_eq!(store.roots_sha256().unwrap(), r1.roots_sha256);
        assert_ne!(r1.roots_sha256, [0u8; 32]);
        assert_ne!(r1.roots_sha256, [1u8; 32]);
        assert_eq!(store.reader_check().unwrap(), 0);

        {
            let mut rw2 = gate.begin_write().unwrap();
            rw2.put(db, b"k", b"v2").unwrap();
            rw2.commit().unwrap();
        }
        let slot1 = SyncSlot {
            seq: 1,
            txnid: r1.txnid,
            boot_id: BootId([1; 16]),
            roots_sha256: r1.roots_sha256,
            sealed_meta: meta1,
        };
        // Hardlink `lock.mdb` before rollback so we can verify `mdb_env_close(old_env)` released its fcntl lock!
        #[cfg(unix)]
        let old_lock_link = dir.path().join("old_lock_check.mdb");
        #[cfg(unix)]
        std::fs::hard_link(dir.path().join("lock.mdb"), &old_lock_link).unwrap();
        {
            let wg = store.lock_map_write();
            store.rollback_to_sealed_meta(&wg, &slot1).unwrap();
        }
        #[cfg(unix)]
        {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "env::tests::child_verify_lock_mdb_unlocked_helper", "--ignored", "--nocapture"])
                .env("ELMDB_LOCK_CHECK_PATH", &old_lock_link)
                .status()
                .unwrap();
            assert!(status.success(), "rollback_to_sealed_meta must close old MDB_env and release its lock.mdb");
            let _ = std::fs::remove_file(&old_lock_link);
        }
        let ro = store.begin_read().unwrap();
        let db_ro = store.open_subdb_ro(&ro, "kv", DbFlags::DEFAULT).unwrap().unwrap();
        assert_eq!(ro.get(db_ro, b"k").unwrap().as_deref(), Some(b"v1".as_slice()));
        drop(ro);
        drop(gate);

        // Once dropped, `elmdb.open.lock` AND LMDB's `fcntl` lock on `lock.mdb` are released cleanly!
        let _excl = super::try_open_lock_exclusive(dir.path()).expect("open_lock released on drop");
        drop(_excl);
        #[cfg(unix)]
        {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "env::tests::child_verify_lock_mdb_unlocked_helper", "--ignored", "--nocapture"])
                .env("ELMDB_LOCK_CHECK_PATH", dir.path().join("lock.mdb"))
                .status()
                .unwrap();
            assert!(status.success(), "mdb_env_close must release LMDB's fcntl lock on lock.mdb during Drop");
        }

        // Corrupt non-empty sidecar -> `maybe_pre_open_rollback` fails closed with Corrupted.
        std::fs::write(dir.path().join(elmdb_storage::SYNC_SIDECAR_NAME), vec![0xFFu8; 8192]).unwrap();
        assert!(matches!(
            super::maybe_pre_open_rollback(dir.path(), BootId([2; 16]), DurabilityMode::Grouped, false),
            Err(StorageError::Corrupted(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child process helper invoked by stack1_lmdb_mutant_kill_open_lock_pre_open_rollback_reader_check_and_roots"]
    fn child_verify_lock_mdb_unlocked_helper() {
        use std::os::fd::AsRawFd;
        let path = std::env::var("ELMDB_LOCK_CHECK_PATH").expect("ELMDB_LOCK_CHECK_PATH");
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).expect("open lock.mdb");
        let fl =
            libc::flock { l_start: 0, l_len: 0, l_pid: 0, l_type: libc::F_WRLCK as _, l_whence: libc::SEEK_SET as _ };
        // SAFETY: `file` is open and `fl` is a valid initialized `libc::flock`.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl) };
        assert_eq!(rc, 0, "expected exclusive fcntl lock on lock.mdb to succeed after parent dropped LmdbStore");
    }

    #[test]
    fn is_no_sync_returns_false_when_map_broken() {
        let dir = tempfile::tempdir().unwrap();
        let store = LmdbStore::open(dir.path(), LmdbConfig { no_sync: true, ..Default::default() }).unwrap();
        assert!(store.is_no_sync());
        store.inner.map_broken.store(true, super::Ordering::Release);
        assert!(!store.is_no_sync(), "is_no_sync must not read flags from a broken map");
    }
}
