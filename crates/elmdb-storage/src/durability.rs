use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::error::StorageError;
use std::ops::Bound;

use crate::kv::{
    CommitReceipt, DbFlags, KvBytes, KvCursor, KvEntry, KvMut, KvRead, KvStore, KvWrite, SEALED_META_BYTES, SealedMeta,
    SubDbHandle,
};
use crate::locks::sync::{AtomicBool, AtomicU64, Ordering};
use crate::locks::{MetaLock, OrderedArcMutexGuard, OrderedMutexGuard, WriterLock};
use crate::vfs::{BootId, Vfs};

/// File name of the dual-slot 8 KiB durability sidecar inside the database directory.
pub const SYNC_SIDECAR_NAME: &str = "synced.v2";
/// Cross-process lock file serializing durability sidecar reads/writes and pre-open recovery.
pub const SYNC_LOCK_NAME: &str = "synced.v2.lock";
/// On-disk marker persisted when `fsync` / `mdb_env_sync` fails so a same-boot restart or peer
/// process rolls back to the last good seal instead of auto-sealing pages whose writeback failed.
pub const FSYNC_FAILED_MARKER: &str = ".elmdb-fsync-failed";
/// Each durability slot occupies one full 4 KiB page so a torn page write on one slot
/// cannot corrupt its sibling slot.
pub const SYNC_SLOT_BYTES: usize = 4096;
pub const SYNC_FILE_BYTES: usize = SYNC_SLOT_BYTES * 2;
/// Minimum retained freelist bytes ceiling in `Grouped` mode (`max(16 MiB, file_size / 4)`).
pub const DEFAULT_FREELIST_BACKPRESSURE_MIN_BYTES: u64 = 16 * 1024 * 1024;

const SLOT_MAGIC: [u8; 8] = *b"ELMDBV2S";
const SLOT_FORMAT_VERSION: u32 = 3;
const SLOT_HAS_META_OFF: usize = 76;
const SLOT_PAGE_SIZE_OFF: usize = 77;
const SLOT_RAW_META_OFF: usize = 81;
const SLOT_PAYLOAD_END: usize = SLOT_RAW_META_OFF + SEALED_META_BYTES; // 217
const SLOT_DIGEST_END: usize = SLOT_PAYLOAD_END + 32; // 249

/// Commit durability policy enforced by `DurabilityGate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurabilityMode {
    /// Commits return once in OS page cache; periodic group-commit timer, freelist backpressure,
    /// or explicit `sync()`/`flush()` flushes LMDB and writes the dual-slot verified sidecar.
    Grouped,
    /// Every commit synchronously flushes LMDB and writes + fsyncs the dual-slot sidecar.
    Strict,
    /// Ephemeral/test mode: skips sidecar and fsync.
    Unsafe,
}

/// One 4 KiB page-aligned durability record stored in `synced.v2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncSlot {
    pub seq: u64,
    pub txnid: u64,
    pub boot_id: BootId,
    pub roots_sha256: [u8; 32],
    pub sealed_meta: Option<SealedMeta>,
}

impl SyncSlot {
    pub fn encode(&self) -> [u8; SYNC_SLOT_BYTES] {
        let mut buf = [0u8; SYNC_SLOT_BYTES];
        buf[0..8].copy_from_slice(&SLOT_MAGIC);
        buf[8..12].copy_from_slice(&SLOT_FORMAT_VERSION.to_le_bytes());
        buf[12..20].copy_from_slice(&self.seq.to_le_bytes());
        buf[20..28].copy_from_slice(&self.txnid.to_le_bytes());
        buf[28..44].copy_from_slice(&self.boot_id.0);
        buf[44..76].copy_from_slice(&self.roots_sha256);
        if let Some(meta) = self.sealed_meta {
            buf[SLOT_HAS_META_OFF] = 1;
            buf[SLOT_PAGE_SIZE_OFF..SLOT_RAW_META_OFF].copy_from_slice(&meta.page_size.to_le_bytes());
            buf[SLOT_RAW_META_OFF..SLOT_PAYLOAD_END].copy_from_slice(&meta.raw_meta);
        }
        let digest = Sha256::digest(&buf[..SLOT_PAYLOAD_END]);
        buf[SLOT_PAYLOAD_END..SLOT_DIGEST_END].copy_from_slice(&digest);
        buf
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < SLOT_DIGEST_END {
            return None;
        }
        if buf[0..8] != SLOT_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        if version != SLOT_FORMAT_VERSION {
            return None;
        }
        let expected = Sha256::digest(&buf[..SLOT_PAYLOAD_END]);
        if buf[SLOT_PAYLOAD_END..SLOT_DIGEST_END] != expected[..] {
            return None;
        }
        let seq = u64::from_le_bytes(buf[12..20].try_into().ok()?);
        let txnid = u64::from_le_bytes(buf[20..28].try_into().ok()?);
        let mut boot = [0u8; 16];
        boot.copy_from_slice(&buf[28..44]);
        let mut roots = [0u8; 32];
        roots.copy_from_slice(&buf[44..76]);
        let sealed_meta = match buf[SLOT_HAS_META_OFF] {
            0 => None,
            1 => {
                let page_size = u32::from_le_bytes(buf[SLOT_PAGE_SIZE_OFF..SLOT_RAW_META_OFF].try_into().ok()?);
                let mut raw_meta = [0u8; SEALED_META_BYTES];
                raw_meta.copy_from_slice(&buf[SLOT_RAW_META_OFF..SLOT_PAYLOAD_END]);
                Some(SealedMeta { page_size, raw_meta })
            }
            _ => return None,
        };
        Some(Self { seq, txnid, boot_id: BootId(boot), roots_sha256: roots, sealed_meta })
    }
}

/// Parses an entire `synced.v2` byte buffer and returns `(valid_slots, highest_seq_slot, empty_file)`.
pub fn read_best_sync_slot(bytes: &[u8]) -> (u8, Option<SyncSlot>, bool) {
    if bytes.is_empty() {
        return (0, None, true);
    }
    let decode_at = |slot_idx: usize| -> Option<SyncSlot> {
        let start = slot_idx * SYNC_SLOT_BYTES;
        (bytes.len() >= start + SLOT_DIGEST_END)
            .then(|| SyncSlot::decode(&bytes[start..bytes.len().min(start + SYNC_SLOT_BYTES)]))
            .flatten()
            .filter(|slot| slot.seq % 2 == slot_idx as u64)
    };
    let s0 = decode_at(0);
    let s1 = decode_at(1);
    let valid_slots = u8::from(s0.is_some()) + u8::from(s1.is_some());
    let best = [s0, s1].into_iter().flatten().max_by_key(|s| s.seq);
    (valid_slots, best, false)
}

/// Outcome of validating the on-disk LMDB state against the dual-slot durability sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryStatus {
    /// Sidecar does not exist yet and LMDB has zero committed transactions.
    Fresh,
    /// LMDB tip matches the highest valid durable record cleanly in the same boot session.
    Clean,
    /// LMDB holds newer unsynced commits from the *same* OS boot session (grouped mode).
    SameBootUnsyncedTail,
    /// OS rebooted since the last durable record; LMDB matches the verified durable snapshot.
    RebootVerified,
    /// OS rebooted (or a prior `fsync` failure marker was present) with unsynced or torn commits
    /// ahead of the durable seal; LMDB meta pages were automatically rolled back to the verified
    /// sealed snapshot and fsynced cleanly.
    RebootRolledBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    pub status: RecoveryStatus,
    pub durable: Option<SyncSlot>,
    pub observed_txnid: u64,
    pub observed_roots_sha256: [u8; 32],
    pub valid_slots: u8,
}

#[derive(Debug, Default)]
struct WriterState {
    dir_synced: bool,
    next_seq: u64,
    last_durable: Option<SyncSlot>,
}

/// Typestate wrapper enforcing at compile time that `recover()` MUST succeed before any
/// `begin_read`, `begin_write`, `sync`, `copy_compacted`, `grow_map`, or `ensure_subdbs_open`
/// can be invoked on a `DurabilityGate`.
pub struct UnrecoveredDurabilityGate<S: KvStore, V: Vfs> {
    inner: DurabilityGate<S, V>,
}

impl<S: KvStore, V: Vfs> UnrecoveredDurabilityGate<S, V> {
    pub fn mode(&self) -> DurabilityMode {
        self.inner.mode
    }

    pub fn is_read_only(&self) -> bool {
        self.inner.read_only
    }

    /// Validates the dual-slot sidecar against the store, automatically rolling back LMDB meta
    /// pages to the last sealed durable snapshot after a reboot or `fsync` failure marker, and
    /// transitions into a usable `DurabilityGate`.
    pub fn recover(self) -> Result<(DurabilityGate<S, V>, RecoveryReport), StorageError> {
        if self.inner.store.has_native_durability() {
            let observed_txnid = self.inner.store.last_txnid()?;
            let report = RecoveryReport {
                status: RecoveryStatus::Clean,
                durable: None,
                observed_txnid,
                observed_roots_sha256: [0u8; 32],
                valid_slots: 0,
            };
            return Ok((self.inner, report));
        }
        let report = self.inner.recover_internal()?;
        Ok((self.inner, report))
    }
}

/// Sole choke point allowed to commit write transactions and update durability state.
///
/// Enforces:
/// 1. Compile-time mandatory `recover()` via `UnrecoveredDurabilityGate` typestate.
/// 2. Serialization under `WriterLock` (L3).
/// 3. Dual-slot 4 KiB page-aligned durability records storing full sealed LMDB meta + SHA-256.
/// 4. Automatic post-reboot / post-fsync-failure meta-page rollback to the last verified seal.
/// 5. Fail-stop permanent poisoning (plus on-disk fsync-failure marker) if any durability sync fails.
pub struct DurabilityGate<S: KvStore, V: Vfs> {
    store: S,
    vfs: V,
    dir: PathBuf,
    sidecar_path: PathBuf,
    sidecar_lock_path: PathBuf,
    fsync_failed_path: PathBuf,
    mode: DurabilityMode,
    read_only: bool,
    writer: WriterLock<WriterState>,
    freelist_backpressure_min_bytes: AtomicU64,
    last_durable_txnid: AtomicU64,
    has_durable: AtomicBool,
    poisoned: AtomicBool,
    poison_reason: MetaLock<Option<String>>,
}

#[inline]
fn should_skip_fsync_failed_marker(native_durability: bool, read_only: bool, mode: DurabilityMode) -> bool {
    native_durability || read_only || mode == DurabilityMode::Unsafe
}

#[inline]
fn has_unsynced_tip(tip: u64, durable: u64, has_durable: bool) -> bool {
    tip > durable || (tip > 0 && !has_durable)
}

#[inline]
fn is_corrupt_sidecar_for_recover(
    mode: DurabilityMode,
    sidecar_exists: bool,
    empty_file: bool,
    valid_slots: u8,
) -> bool {
    mode != DurabilityMode::Unsafe && sidecar_exists && !empty_file && valid_slots == 0
}

#[inline]
fn evaluate_rollback_needed(
    observed_txnid: u64,
    observed_roots: [u8; 32],
    durable: &SyncSlot,
    current_boot: BootId,
    fsync_failed: bool,
) -> Result<bool, StorageError> {
    if observed_txnid < durable.txnid {
        return Err(StorageError::Corrupted(format!(
            "storage rollback detected: observed txnid {observed_txnid} < durable txnid {}",
            durable.txnid
        )));
    }
    let boot_changed = durable.boot_id != current_boot;
    let ahead_or_mismatched = observed_txnid > durable.txnid || observed_roots != durable.roots_sha256;
    Ok(fsync_failed || (boot_changed && ahead_or_mismatched))
}

#[inline]
fn receipt_matches_slot(receipt: &CommitReceipt, slot: &SyncSlot) -> bool {
    receipt.txnid == slot.txnid && receipt.roots_sha256 == slot.roots_sha256
}

#[inline]
fn next_alternating_slot_seq(best_seq: u64, next_seq: u64) -> u64 {
    let candidate = best_seq.saturating_add(1).max(next_seq);
    if candidate % 2 == best_seq % 2 { candidate.saturating_add(1) } else { candidate }
}

#[inline]
fn freelist_backpressure_ceiling(min_bytes: u64, file_size: u64) -> u64 {
    min_bytes.max(file_size / 4)
}

impl<S: KvStore, V: Vfs> DurabilityGate<S, V> {
    /// Constructs a writable `DurabilityGate` and immediately runs `recover()`.
    pub fn open(
        store: S,
        vfs: V,
        dir: impl AsRef<Path>,
        mode: DurabilityMode,
    ) -> Result<(Self, RecoveryReport), StorageError> {
        Self::open_with_options(store, vfs, dir, mode, false)
    }

    /// Constructs a `DurabilityGate` with explicit `read_only` enforcement and immediately runs `recover()`.
    pub fn open_with_options(
        store: S,
        vfs: V,
        dir: impl AsRef<Path>,
        mode: DurabilityMode,
        read_only: bool,
    ) -> Result<(Self, RecoveryReport), StorageError> {
        Self::new_unrecovered_with_options(store, vfs, dir, mode, read_only).recover()
    }

    /// Constructs an unrecovered writable typestate gate; callers MUST invoke `.recover()` to
    /// obtain a `DurabilityGate` capable of reads, writes, syncs, or backups.
    pub fn new_unrecovered(
        store: S,
        vfs: V,
        dir: impl AsRef<Path>,
        mode: DurabilityMode,
    ) -> UnrecoveredDurabilityGate<S, V> {
        Self::new_unrecovered_with_options(store, vfs, dir, mode, false)
    }

    /// Constructs an unrecovered typestate gate with explicit `read_only` enforcement.
    pub fn new_unrecovered_with_options(
        store: S,
        vfs: V,
        dir: impl AsRef<Path>,
        mode: DurabilityMode,
        read_only: bool,
    ) -> UnrecoveredDurabilityGate<S, V> {
        let dir = dir.as_ref().to_path_buf();
        let sidecar_path = dir.join(SYNC_SIDECAR_NAME);
        let sidecar_lock_path = dir.join(SYNC_LOCK_NAME);
        let fsync_failed_path = dir.join(FSYNC_FAILED_MARKER);
        let scope = store.lock_scope_id();
        UnrecoveredDurabilityGate {
            inner: Self {
                store,
                vfs,
                dir,
                sidecar_path,
                sidecar_lock_path,
                fsync_failed_path,
                mode,
                read_only,
                writer: WriterLock::new_in_scope(scope, WriterState::default()),
                freelist_backpressure_min_bytes: AtomicU64::new(DEFAULT_FREELIST_BACKPRESSURE_MIN_BYTES),
                last_durable_txnid: AtomicU64::new(0),
                has_durable: AtomicBool::new(false),
                poisoned: AtomicBool::new(false),
                poison_reason: MetaLock::new_in_scope(scope, None),
            },
        }
    }

    pub fn mode(&self) -> DurabilityMode {
        self.mode
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    pub fn has_durable_seal(&self) -> bool {
        self.has_durable.load(Ordering::Acquire)
    }

    /// Returns `true` when the store's tip `txnid` is ahead of the last sealed durable `txnid`
    /// (used by the periodic `Grouped` group-commit sync timer to avoid idle `fsync`s).
    pub fn has_unsynced_commits(&self) -> Result<bool, StorageError> {
        self.check_poisoned()?;
        if self.mode == DurabilityMode::Unsafe {
            return Ok(false);
        }
        if self.store.has_native_durability() {
            return self.store.has_unsynced_commits_native();
        }
        let tip = self.store.last_txnid()?;
        let durable = self.last_durable_txnid.load(Ordering::Acquire);
        Ok(has_unsynced_tip(tip, durable, self.has_durable.load(Ordering::Acquire)))
    }

    /// Configures the minimum retained freelist bytes ceiling in `Grouped` mode
    /// (`max(min_bytes, file_size / 4)`). Default is `16 MiB`.
    pub fn set_freelist_backpressure_min_bytes(&self, min_bytes: u64) {
        self.freelist_backpressure_min_bytes.store(min_bytes, Ordering::Release);
    }

    pub fn map_size(&self) -> usize {
        self.store.map_size()
    }

    pub fn page_size(&self) -> usize {
        self.store.page_size()
    }

    /// Creates a consistent compacted copy of the store in `target_dir` and writes + fsyncs
    /// a verified `synced.v2` sidecar (including full `SealedMeta`) matching the copied `data.mdb`.
    /// Automatically adopts cross-process `MDB_MAP_RESIZED` and retries if needed.
    pub fn copy_compacted(&self, target_dir: &Path) -> Result<(), StorageError> {
        if self.store.has_native_durability() {
            self.check_poisoned()?;
            let _ = self.store.copy_compacted(target_dir)?;
            return Ok(());
        }
        let mut copied = None;
        for _ in 0..8 {
            self.check_poisoned()?;
            match self.store.copy_compacted_with_meta(target_dir) {
                Ok(r) => {
                    copied = Some(r);
                    break;
                }
                Err(StorageError::MapResized) => {
                    let _ = self.vfs.remove_file(&target_dir.join("data.mdb"));
                    self.adopt_resized_map_checked()?;
                }
                Err(err) => return Err(err),
            }
        }
        let (receipt, sealed_meta) = copied.ok_or(StorageError::MapResized)?;
        let boot_id = self.vfs.boot_id();
        let slot0 = SyncSlot { seq: 0, txnid: receipt.txnid, boot_id, roots_sha256: receipt.roots_sha256, sealed_meta };
        let slot1 = SyncSlot { seq: 1, txnid: receipt.txnid, boot_id, roots_sha256: receipt.roots_sha256, sealed_meta };
        let mut sidecar = vec![0u8; SYNC_FILE_BYTES];
        sidecar[0..SYNC_SLOT_BYTES].copy_from_slice(&slot0.encode());
        sidecar[SYNC_SLOT_BYTES..SYNC_FILE_BYTES].copy_from_slice(&slot1.encode());
        let sidecar_path = target_dir.join(SYNC_SIDECAR_NAME);
        self.vfs.write_at(&sidecar_path, 0, &sidecar)?;
        self.vfs.sync_file(&sidecar_path)?;
        self.vfs.sync_dir(target_dir)?;
        Ok(())
    }

    pub fn last_txnid(&self) -> Result<u64, StorageError> {
        self.check_poisoned()?;
        self.store.last_txnid()
    }

    pub fn open_subdb_ro(
        &self,
        txn: &S::RoTxn<'_>,
        name: &str,
        flags: DbFlags,
    ) -> Result<Option<SubDbHandle>, StorageError> {
        self.check_poisoned()?;
        self.store.open_subdb_ro(txn, name, flags)
    }

    /// Pre-opens committed named sub-DBs into the environment handle cache while holding L2+L3
    /// so `mdb_dbi_open` never races with an active write transaction's `open_subdb`.
    pub fn ensure_subdbs_open(&self, names: &[(&str, DbFlags)]) -> Result<(), StorageError> {
        if names.is_empty() {
            return Ok(());
        }
        for _ in 0..8 {
            self.check_poisoned()?;
            let map_guard = self.store.lock_map_read();
            let writer_guard = self.writer.lock();
            self.check_poisoned()?;
            match self.store.ensure_subdbs_open(&map_guard, names) {
                Ok(()) => return Ok(()),
                Err(StorageError::MapResized) => {
                    drop(writer_guard);
                    drop(map_guard);
                    self.adopt_resized_map_checked()?;
                }
                Err(err) => return Err(err),
            }
        }
        Err(StorageError::MapResized)
    }

    /// Grows the underlying storage map (doubling or growing to `min_size`) under L2 `MapGate::write()`.
    /// Caller MUST NOT hold any open read or write transaction on the calling thread.
    ///
    /// In `Grouped` mode, performs a pre-seal under L2 `MapGate::read()` BEFORE taking `MapGate::write()`
    /// so bulk `data.mdb` + `synced.v2` `fsync`s do not stall concurrent readers.
    pub fn grow_map(&self, min_size: Option<usize>) -> Result<usize, StorageError> {
        self.check_poisoned()?;
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        if self.store.has_native_durability() {
            return Ok(self.store.map_size());
        }

        // Phase 1 (readers unblocked): in Grouped mode, flush dirty pages, seal `synced.v2`, and
        // install a durable pin at `P <= receipt.txnid` under L2 `MapGate::read()` -> L3 `WriterLock`.
        if self.mode == DurabilityMode::Grouped {
            let map_read = self.store.lock_map_read();
            let mut guard = self.writer.lock();
            self.check_poisoned()?;
            let _ = self.persist_durable_locked(&mut guard, MapWitness::Read(&map_read), None, true)?;
            drop(guard);
            drop(map_read);
        }

        // Phase 2: hold L2 `MapGate::write()` -> L3 `WriterLock` across unpin -> remap -> re-pin -> verify.
        let map_write = self.store.lock_map_write();
        let mut guard = self.writer.lock();
        self.check_poisoned()?;
        let pin_after = self.mode == DurabilityMode::Grouped;
        if pin_after {
            let current_boot = self.vfs.boot_id();
            let receipt = match self.store.active_receipt() {
                Ok(r) => r,
                Err(err) => return Err(self.poison(format!("reading active meta before Grouped grow failed: {err}"))),
            };
            let already_sealed = guard.last_durable.is_some_and(|s| {
                s.txnid == receipt.txnid && s.roots_sha256 == receipt.roots_sha256 && s.boot_id == current_boot
            });
            if !already_sealed {
                let _ = self.persist_durable_locked(&mut guard, MapWitness::Write(&map_write), None, false)?;
            }
        }
        let size = match self.store.grow_map_locked(&map_write, min_size, pin_after && !self.skip_grouped_pin()) {
            Ok(size) => size,
            Err(StorageError::Corrupted(msg)) => return Err(self.poison_corrupted(msg)),
            Err(err) if pin_after => return Err(self.poison(format!("Grouped map grow/re-pin failed: {err}"))),
            Err(err) => return Err(err),
        };
        if pin_after {
            self.verify_and_seal_after_remap_locked(&mut guard, &map_write)?;
        }
        drop(guard);
        drop(map_write);
        Ok(size)
    }

    fn adopt_resized_map_checked(&self) -> Result<usize, StorageError> {
        Ok(self.adopt_resized_map_internal()?.0)
    }

    fn adopt_and_pin_grouped(&self) -> Result<Option<SyncSlot>, StorageError> {
        Ok(self.adopt_resized_map_internal()?.1)
    }

    fn adopt_resized_map_internal(&self) -> Result<(usize, Option<SyncSlot>), StorageError> {
        // Hold L2 `MapGate::write()` -> L3 `WriterLock` across seal -> unpin -> adopt -> re-pin -> verify
        // so neither local writers nor cross-process commits can leave the pin ahead of `synced.v2`.
        let map_write = self.store.lock_map_write();
        let mut guard = self.writer.lock();
        self.check_poisoned()?;
        let pin_after = !self.read_only && self.mode == DurabilityMode::Grouped;
        if pin_after {
            let _ = self.persist_durable_locked(&mut guard, MapWitness::Write(&map_write), None, false)?;
        }
        let size = match self.store.adopt_resized_map_locked(&map_write, pin_after && !self.skip_grouped_pin()) {
            Ok(size) => size,
            Err(StorageError::Corrupted(msg)) => return Err(self.poison_corrupted(msg)),
            Err(err) if pin_after => return Err(self.poison(format!("Grouped adopt_resized_map/re-pin failed: {err}"))),
            Err(err) => return Err(err),
        };
        if pin_after {
            self.verify_and_seal_after_remap_locked(&mut guard, &map_write)?;
        }
        let sealed = guard.last_durable;
        drop(guard);
        drop(map_write);
        Ok((size, sealed))
    }

    fn verify_and_seal_after_remap_locked(
        &self,
        guard: &mut WriterState,
        map_write: &S::MapWriteGuard<'_>,
    ) -> Result<(), StorageError> {
        let receipt = match self.store.active_receipt() {
            Ok(r) => r,
            Err(err) => return Err(self.poison(format!("reading active meta after Grouped remap failed: {err}"))),
        };
        let sealed_txnid = guard.last_durable.map_or(0, |s| s.txnid);
        if receipt.txnid > sealed_txnid {
            let _ = self.persist_durable_locked(guard, MapWitness::Write(map_write), Some(receipt.txnid), false)?;
        }
        Ok(())
    }

    fn read_sidecar_best(&self) -> Result<(bool, u8, Option<SyncSlot>, bool), StorageError> {
        if !self.vfs.exists(&self.sidecar_path) {
            return Ok((false, 0, None, false));
        }
        let bytes = self.vfs.read_file(&self.sidecar_path)?;
        let (valid_slots, best, empty_file) = read_best_sync_slot(&bytes);
        Ok((true, valid_slots, best, empty_file))
    }

    fn acquire_sidecar_lock_for_recover(&self) -> Result<Option<crate::vfs::VfsLockGuard>, StorageError> {
        if self.mode == DurabilityMode::Unsafe {
            return Ok(None);
        }
        let lock_res = if self.read_only {
            self.vfs.lock_file_shared_if_exists(&self.sidecar_lock_path)
        } else {
            self.vfs.lock_file(&self.sidecar_lock_path).map(Some)
        };
        match lock_res {
            Ok(guard) => Ok(guard),
            Err(StorageError::Io(ref e))
                if self.read_only
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                    ) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn recover_internal(&self) -> Result<RecoveryReport, StorageError> {
        self.check_poisoned()?;
        let map_guard = self.store.lock_map_read();
        let mut state = self.writer.lock();
        self.check_poisoned()?;

        let sidecar_lock = self.acquire_sidecar_lock_for_recover()?;

        // Read the sidecar and fsync-failure marker strictly BEFORE `active_receipt()`.
        let (sidecar_exists, valid_slots, best, empty_file) = self.read_sidecar_best()?;
        if is_corrupt_sidecar_for_recover(self.mode, sidecar_exists, empty_file, valid_slots) {
            return Err(StorageError::Corrupted(
                "durability sidecar exists but neither 4 KiB slot has a valid checksum".into(),
            ));
        }
        let fsync_failed = self.mode != DurabilityMode::Unsafe && self.vfs.exists(&self.fsync_failed_path);

        let receipt = self.store.active_receipt()?;
        let observed_txnid = receipt.txnid;
        let observed_roots = receipt.roots_sha256;
        let current_boot = self.vfs.boot_id();

        if self.mode == DurabilityMode::Unsafe {
            if let Some(slot) = best {
                state.next_seq = slot.seq.saturating_add(1);
                state.last_durable = Some(slot);
                self.last_durable_txnid.store(slot.txnid, Ordering::Release);
                self.has_durable.store(true, Ordering::Release);
            }
            let status =
                if observed_txnid == 0 && best.is_none() { RecoveryStatus::Fresh } else { RecoveryStatus::Clean };
            return Ok(RecoveryReport {
                status,
                durable: best,
                observed_txnid,
                observed_roots_sha256: observed_roots,
                valid_slots,
            });
        }

        let Some(durable) = best else {
            if observed_txnid == 0 && !empty_file && !fsync_failed {
                drop(sidecar_lock);
                let mut need_adopt = false;
                if !self.read_only && self.mode == DurabilityMode::Grouped {
                    match self.store.prepare_durable_pin(&map_guard) {
                        Ok(tok) => {
                            if !self.skip_grouped_pin() {
                                self.store.install_durable_pin(tok);
                            }
                        }
                        Err(StorageError::MapResized) => need_adopt = true,
                        Err(err) => return Err(self.poison(format!("failed to acquire Grouped durable pin: {err}"))),
                    }
                }
                drop(state);
                drop(map_guard);
                if need_adopt {
                    self.adopt_and_pin_grouped()?;
                }
                return Ok(RecoveryReport {
                    status: RecoveryStatus::Fresh,
                    durable: None,
                    observed_txnid,
                    observed_roots_sha256: observed_roots,
                    valid_slots,
                });
            }
            return Err(StorageError::Corrupted(
                "non-empty database has no valid durability sidecar seal; cannot verify or roll back".into(),
            ));
        };

        let boot_changed = durable.boot_id != current_boot;
        let need_rollback =
            evaluate_rollback_needed(observed_txnid, observed_roots, &durable, current_boot, fsync_failed)?;

        if need_rollback {
            if self.read_only {
                return Err(StorageError::DurabilityFailed(
                    "database requires writable rollback recovery after reboot or fsync failure before read-only open"
                        .into(),
                ));
            }
            // Release L2 read + L3 + sidecar lock, then acquire exclusive L2 `MapGate::write()` -> L3
            // to roll back LMDB meta pages to the sealed durable snapshot cleanly.
            drop(sidecar_lock);
            drop(state);
            drop(map_guard);

            let map_write = self.store.lock_map_write();
            let mut state = self.writer.lock();
            self.check_poisoned()?;

            let rollback_sidecar_lock = self.vfs.lock_file(&self.sidecar_lock_path)?;
            // Re-verify sidecar, fsync-failure marker, and active meta under `rollback_sidecar_lock`
            // so a peer process that already completed rollback (and possibly committed a valid
            // same-boot txn) in the unlocked gap is NEVER overwritten!
            let (_, disk_valid_slots, disk_best, _) = self.read_sidecar_best()?;
            let still_fsync_failed = self.vfs.exists(&self.fsync_failed_path);
            let seal = disk_best.unwrap_or(durable);
            let cur_receipt = self.store.active_receipt()?;
            let still_need_rollback = evaluate_rollback_needed(
                cur_receipt.txnid,
                cur_receipt.roots_sha256,
                &seal,
                current_boot,
                still_fsync_failed,
            )?;
            if !still_need_rollback {
                // A peer process already rolled back and re-stamped `current_boot` in the gap;
                // release L2 write and finish normal recovery cleanly under the updated state.
                drop(rollback_sidecar_lock);
                drop(state);
                drop(map_write);
                return self.recover_internal();
            }

            state.next_seq = seal.seq.saturating_add(1);
            state.last_durable = Some(seal);

            self.store.rollback_to_sealed_meta(&map_write, &seal)?;
            let post_receipt = self.store.active_receipt()?;
            if !receipt_matches_slot(&post_receipt, &seal) {
                return Err(StorageError::Corrupted(format!(
                    "rollback verification failed: expected txnid {}, got {}",
                    seal.txnid, post_receipt.txnid
                )));
            }
            if self.vfs.exists(&self.fsync_failed_path) {
                let _ = self.vfs.remove_file(&self.fsync_failed_path);
                let _ = self.vfs.sync_dir(&self.dir);
            }
            drop(rollback_sidecar_lock);

            // Re-stamp `current_boot` into `synced.v2` and install the Grouped durable pin.
            let (_, rollback_need_adopt) = self.persist_durable_locked(
                &mut state,
                MapWitness::Write(&map_write),
                Some(seal.txnid),
                self.mode == DurabilityMode::Grouped,
            )?;
            drop(state);
            drop(map_write);
            if rollback_need_adopt {
                self.adopt_and_pin_grouped()?;
            }

            return Ok(RecoveryReport {
                status: RecoveryStatus::RebootRolledBack,
                durable: Some(seal),
                observed_txnid: post_receipt.txnid,
                observed_roots_sha256: post_receipt.roots_sha256,
                valid_slots: disk_valid_slots.max(valid_slots),
            });
        }

        // Not rolling back here: verify same-txnid root hash matches!
        if observed_txnid == durable.txnid && observed_roots != durable.roots_sha256 {
            return Err(StorageError::Corrupted(format!("root checksum mismatch at durable txnid {observed_txnid}")));
        }

        let status = if self.store.was_pre_open_rolled_back() {
            RecoveryStatus::RebootRolledBack
        } else if observed_txnid == durable.txnid {
            if boot_changed { RecoveryStatus::RebootVerified } else { RecoveryStatus::Clean }
        } else {
            RecoveryStatus::SameBootUnsyncedTail
        };

        state.next_seq = durable.seq.saturating_add(1);
        state.last_durable = Some(durable);
        self.last_durable_txnid.store(durable.txnid, Ordering::Release);
        self.has_durable.store(true, Ordering::Release);

        // Release `sidecar_lock` BEFORE `persist_durable_locked` (which re-acquires it).
        drop(sidecar_lock);

        let mut need_adopt = false;
        if !self.read_only {
            match status {
                RecoveryStatus::RebootVerified
                | RecoveryStatus::RebootRolledBack
                | RecoveryStatus::SameBootUnsyncedTail => {
                    let (_, adopt) = self.persist_durable_locked(
                        &mut state,
                        MapWitness::Read(&map_guard),
                        Some(observed_txnid),
                        self.mode == DurabilityMode::Grouped,
                    )?;
                    need_adopt = adopt;
                }
                RecoveryStatus::Clean | RecoveryStatus::Fresh if self.mode == DurabilityMode::Grouped => {
                    match self.store.prepare_durable_pin(&map_guard) {
                        Ok(tok) => {
                            let pin_txnid = S::pin_txnid(&tok);
                            if pin_txnid > observed_txnid {
                                let _ = self.persist_durable_locked(
                                    &mut state,
                                    MapWitness::Read(&map_guard),
                                    Some(pin_txnid),
                                    false,
                                )?;
                            }
                            if !self.skip_grouped_pin() {
                                self.store.install_durable_pin(tok);
                            }
                        }
                        Err(StorageError::MapResized) => need_adopt = true,
                        Err(err) => {
                            return Err(self.poison(format!("failed to acquire Grouped durable pin: {err}")));
                        }
                    }
                }
                RecoveryStatus::Clean | RecoveryStatus::Fresh => {}
            }
        }
        drop(state);
        drop(map_guard);
        if need_adopt {
            self.adopt_and_pin_grouped()?;
        }

        Ok(RecoveryReport {
            status,
            durable: Some(durable),
            observed_txnid,
            observed_roots_sha256: observed_roots,
            valid_slots,
        })
    }

    /// Opens a read-only MVCC transaction without acquiring `WriterLock`, automatically adopting
    /// external cross-process map resizes (`MDB_MAP_RESIZED`).
    /// Fails closed if the durability gate is poisoned.
    pub fn begin_read(&self) -> Result<S::RoTxn<'_>, StorageError> {
        for _ in 0..32 {
            self.check_poisoned()?;
            match self.store.begin_read() {
                Ok(ro) => return Ok(ro),
                Err(StorageError::MapResized) => {
                    self.adopt_resized_map_checked()?;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(StorageError::MapResized)
    }

    /// Executes `f` inside a single read snapshot via [`KvStore::with_read`], preserving
    /// poison checks and `MapResized` auto-adoption parity with [`Self::begin_read`].
    pub fn with_read<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&S::DirectRoTxn<'a>) -> Result<R, E>,
    {
        self.with_read_inner(false, f)
    }

    /// Executes `f` inside a kept read snapshot via [`KvStore::with_read_kept`] (reserved for
    /// long-running maintenance scans such as `dump`, `visit_primary`, `check`, and `backup`).
    pub fn with_read_kept<R, E, F>(&self, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&S::DirectRoTxn<'a>) -> Result<R, E>,
    {
        self.with_read_inner(true, f)
    }

    fn with_read_inner<R, E, F>(&self, kept: bool, f: F) -> Result<R, E>
    where
        E: From<StorageError>,
        F: for<'a> FnOnce(&S::DirectRoTxn<'a>) -> Result<R, E>,
    {
        let mut slot = Some(f);
        for _ in 0..32 {
            self.check_poisoned()?;
            let res = if kept {
                self.store.with_read_kept::<Result<R, E>, StorageError, _>(|ro| {
                    let func = slot.take().expect("with_read closure invoked at most once");
                    Ok(func(ro))
                })
            } else {
                self.store.with_read::<Result<R, E>, StorageError, _>(|ro| {
                    let func = slot.take().expect("with_read closure invoked at most once");
                    Ok(func(ro))
                })
            };
            match res {
                Ok(res) => return res,
                Err(StorageError::MapResized) => {
                    self.adopt_resized_map_checked()?;
                    continue;
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(StorageError::MapResized.into())
    }

    /// Begins a write transaction guarded by L2 `MapGate` (acquired before L3 `WriterLock`),
    /// proactive map growth, and fail-stop poison checks.
    pub fn begin_write(&self) -> Result<GatedWriteTxn<'_, S, V>, StorageError> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        for _ in 0..8 {
            self.check_poisoned()?;
            if let Some(target) = self.store.needs_map_growth()? {
                self.grow_map(Some(target))?;
            }
            let map_guard = self.store.lock_map_read();
            let guard = self.writer.lock();
            self.check_poisoned()?;
            match self.store.begin_write(map_guard) {
                Ok(txn) => {
                    return Ok(GatedWriteTxn {
                        txn: Some(RwTxnRef::Borrowed(txn)),
                        writer_guard: WriterGuardRef::Borrowed(guard),
                        gate: GateRef::Borrowed(self),
                    });
                }
                Err(StorageError::MapResized) => {
                    drop(guard);
                    self.adopt_resized_map_checked()?;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(StorageError::MapResized)
    }

    /// Begins an owned `'static` (but `!Send`) write transaction guarded by L2 `MapGate` + L3 `WriterLock`.
    pub fn begin_write_owned(self: &Arc<Self>) -> Result<GatedWriteTxn<'static, S, V>, StorageError>
    where
        S: 'static,
        V: 'static,
    {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        for _ in 0..8 {
            self.check_poisoned()?;
            if let Some(target) = self.store.needs_map_growth()? {
                self.grow_map(Some(target))?;
            }
            let map_guard = self.store.lock_map_read();
            let guard = self.writer.lock_arc();
            self.check_poisoned()?;
            match self.store.begin_write_owned(map_guard) {
                Ok(txn) => {
                    return Ok(GatedWriteTxn {
                        txn: Some(RwTxnRef::Owned(txn)),
                        writer_guard: WriterGuardRef::Owned(guard),
                        gate: GateRef::Owned(Arc::clone(self)),
                    });
                }
                Err(StorageError::MapResized) => {
                    drop(guard);
                    self.adopt_resized_map_checked()?;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(StorageError::MapResized)
    }

    /// Flushes LMDB to disk and writes + fsyncs the next alternating 4 KiB durability slot.
    /// Permanently poisons the gate (and writes the on-disk fsync-failure marker) on any failure.
    pub fn sync(&self) -> Result<Option<SyncSlot>, StorageError> {
        self.check_poisoned()?;
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        let map_guard = self.store.lock_map_read();
        let mut guard = self.writer.lock();
        self.check_poisoned()?;
        if self.mode == DurabilityMode::Unsafe {
            return Ok(None);
        }
        if self.store.has_native_durability() {
            self.store.sync(&map_guard)?;
            return Ok(None);
        }
        let (slot, need_adopt) = self.persist_durable_locked(&mut guard, MapWitness::Read(&map_guard), None, true)?;
        drop(guard);
        drop(map_guard);
        if need_adopt {
            return self.adopt_and_pin_grouped();
        }
        Ok(slot)
    }

    fn check_poisoned(&self) -> Result<(), StorageError> {
        if self.poisoned.load(Ordering::Acquire) {
            let reason = self.poison_reason.lock().clone().unwrap_or_else(|| "prior durability failure".to_owned());
            return Err(StorageError::Poisoned(reason));
        }
        Ok(())
    }

    fn persist_fsync_failed_marker(&self, reason: &str) {
        if should_skip_fsync_failed_marker(self.store.has_native_durability(), self.read_only, self.mode) {
            return;
        }
        let payload = format!("fsync-failed: {reason}\n");
        if self.vfs.write_all(&self.fsync_failed_path, payload.as_bytes()).is_ok() {
            let _ = self.vfs.sync_file(&self.fsync_failed_path);
            let _ = self.vfs.sync_dir(&self.dir);
        }
    }

    fn poison(&self, reason: String) -> StorageError {
        *self.poison_reason.lock() = Some(reason.clone());
        self.poisoned.store(true, Ordering::Release);
        StorageError::DurabilityFailed(reason)
    }

    fn poison_fsync_failed(&self, reason: String) -> StorageError {
        self.persist_fsync_failed_marker(&reason);
        self.poison(reason)
    }

    fn poison_corrupted(&self, reason: String) -> StorageError {
        *self.poison_reason.lock() = Some(reason.clone());
        self.poisoned.store(true, Ordering::Release);
        StorageError::Corrupted(reason)
    }

    fn persist_durable_locked<'a, 'b>(
        &self,
        state: &mut WriterState,
        map_witness: MapWitness<'a, 'b, S>,
        hint_txnid: Option<u64>,
        refresh_pin: bool,
    ) -> Result<(Option<SyncSlot>, bool), StorageError> {
        // 1. Acquire cross-process sidecar lock FIRST so no peer can interleave slot updates.
        let _sidecar_lock = match self.vfs.lock_file(&self.sidecar_lock_path) {
            Ok(guard) => guard,
            Err(err) => return Err(self.poison(format!("sidecar lock failed: {err}"))),
        };

        // 2. For Grouped mode, stage a fresh `MDB_RDONLY` durable pin BEFORE reading `active_receipt()`
        //    and syncing, while keeping any previous pin alive!
        let staged_pin = if refresh_pin && self.mode == DurabilityMode::Grouped && !self.read_only {
            match map_witness.prepare_durable_pin(&self.store) {
                Ok(tok) => Some(tok),
                Err(StorageError::MapResized) => return Ok((None, true)),
                Err(err) => return Err(self.poison(format!("preparing Grouped durable pin failed: {err}"))),
            }
        } else {
            None
        };

        // 3. Read torn-safe `(receipt, sealed_meta)` BEFORE `store.sync(...)` so every data page
        //    referenced by `receipt` is guaranteed durable on disk before `synced.v2` seals it.
        let (receipt, sealed_meta) = match self.store.active_receipt_with_meta() {
            Ok(r) => r,
            Err(err) => return Err(self.poison(format!("reading active meta page during sync failed: {err}"))),
        };
        if let Some(ref tok) = staged_pin
            && S::pin_txnid(tok) > receipt.txnid
        {
            return Err(self.poison_corrupted(format!(
                "durable pin txnid {} exceeded active meta txnid {}",
                S::pin_txnid(tok),
                receipt.txnid
            )));
        }
        if let Some(expected_min) = hint_txnid
            && receipt.txnid < expected_min
        {
            return Err(self.poison_corrupted(format!(
                "active meta txnid {} regressed below committed txnid {expected_min}",
                receipt.txnid
            )));
        }

        // 4. Flush `data.mdb` to stable storage while holding L2 `map_witness`.
        //    On failure, persist the on-disk fsync-failure marker so a same-boot reopen rolls back!
        if let Err(err) = map_witness.sync(&self.store) {
            return Err(self.poison_fsync_failed(format!("store sync failed: {err}")));
        }

        // 5. Inspect existing sidecar under `_sidecar_lock`: fail closed if corrupted or rolled back!
        let (sidecar_exists, valid_slots, disk_best, empty_file) = match self.read_sidecar_best() {
            Ok(res) => res,
            Err(err) => return Err(self.poison(format!("reading sidecar during sync failed: {err}"))),
        };
        if sidecar_exists && !empty_file && valid_slots == 0 {
            return Err(
                self.poison_corrupted("durability sidecar exists but neither 4 KiB slot has a valid checksum".into())
            );
        }
        if let Some(best) = disk_best {
            if best.txnid > receipt.txnid {
                return Err(self.poison_corrupted(format!(
                    "storage rollback detected during sync: active txnid {} < durable sidecar txnid {}",
                    receipt.txnid, best.txnid
                )));
            }
            if best.txnid == receipt.txnid && best.roots_sha256 != receipt.roots_sha256 {
                return Err(self.poison_corrupted(format!(
                    "root checksum mismatch during sync at durable txnid {}",
                    receipt.txnid
                )));
            }
        }

        let seq = match disk_best {
            Some(best) => next_alternating_slot_seq(best.seq, state.next_seq),
            None => state.next_seq,
        };
        let slot = SyncSlot {
            seq,
            txnid: receipt.txnid,
            boot_id: self.vfs.boot_id(),
            roots_sha256: receipt.roots_sha256,
            sealed_meta,
        };
        let encoded = slot.encode();

        if !sidecar_exists || empty_file {
            let tmp_path = self.dir.join(format!(".{SYNC_SIDECAR_NAME}.tmp.{}", std::process::id()));
            let mut full = vec![0u8; SYNC_FILE_BYTES];
            let start = ((seq % 2) as usize) * SYNC_SLOT_BYTES;
            full[start..start + SYNC_SLOT_BYTES].copy_from_slice(&encoded);
            crate::failure_point!(
                SIDECAR_WRITE at &self.dir,
                self.poison("injected initial sidecar write failure".into())
            );
            if let Err(err) = self.vfs.write_all(&tmp_path, &full) {
                return Err(self.poison(format!("initial sidecar write failed: {err}")));
            }
            crate::failure_point!(
                SIDECAR_FSYNC at &self.dir,
                {
                    let _ = self.vfs.remove_file(&tmp_path);
                    self.poison("injected initial sidecar sync failure".into())
                }
            );
            if let Err(err) = self.vfs.sync_file(&tmp_path) {
                let _ = self.vfs.remove_file(&tmp_path);
                return Err(self.poison(format!("initial sidecar sync failed: {err}")));
            }
            crate::failure_point!(
                SIDECAR_RENAME at &self.dir,
                {
                    let _ = self.vfs.remove_file(&tmp_path);
                    self.poison("injected initial sidecar rename failure".into())
                }
            );
            if let Err(err) = self.vfs.rename(&tmp_path, &self.sidecar_path) {
                let _ = self.vfs.remove_file(&tmp_path);
                return Err(self.poison(format!("initial sidecar rename failed: {err}")));
            }
            if let Err(err) = self.vfs.sync_dir(&self.dir) {
                return Err(self.poison(format!("directory sync failed: {err}")));
            }
            state.dir_synced = true;
        } else {
            let need_dir_sync = !state.dir_synced;
            let offset = (seq % 2) * (SYNC_SLOT_BYTES as u64);
            crate::failure_point!(
                SIDECAR_WRITE at &self.dir,
                self.poison("injected sidecar write failure".into())
            );
            if let Err(err) = self.vfs.write_at(&self.sidecar_path, offset, &encoded) {
                return Err(self.poison(format!("sidecar write failed: {err}")));
            }
            crate::failure_point!(
                SIDECAR_FSYNC at &self.dir,
                self.poison("injected sidecar sync failure".into())
            );
            if let Err(err) = self.vfs.sync_file(&self.sidecar_path) {
                return Err(self.poison(format!("sidecar sync failed: {err}")));
            }
            if need_dir_sync {
                if let Err(err) = self.vfs.sync_dir(&self.dir) {
                    return Err(self.poison(format!("directory sync failed: {err}")));
                }
                state.dir_synced = true;
            }
        }

        state.next_seq = seq.saturating_add(1);
        state.last_durable = Some(slot);
        self.last_durable_txnid.store(slot.txnid, Ordering::Release);
        self.has_durable.store(true, Ordering::Release);
        // 6. Install the staged durable pin (at `P <= receipt.txnid`) and drop any prior pin.
        if let Some(tok) = staged_pin
            && !self.skip_grouped_pin()
        {
            self.store.install_durable_pin(tok);
        }
        Ok((Some(slot), false))
    }

    #[inline(always)]
    fn skip_grouped_pin(&self) -> bool {
        #[cfg(feature = "failpoints")]
        {
            crate::failpoints::fails_at(crate::failpoints::points::SKIP_GROUPED_DURABLE_PIN, &self.dir)
        }
        #[cfg(not(feature = "failpoints"))]
        {
            false
        }
    }
}

enum MapWitness<'a, 'b, S: KvStore + 'b> {
    Read(&'a S::MapReadGuard),
    Write(&'a S::MapWriteGuard<'b>),
}

impl<'a, 'b, S: KvStore + 'b> MapWitness<'a, 'b, S> {
    fn sync(&self, store: &S) -> Result<(), StorageError> {
        match self {
            Self::Read(g) => store.sync(g),
            Self::Write(g) => store.sync_under_write(g),
        }
    }

    fn prepare_durable_pin<'c>(&'c self, store: &'c S) -> Result<S::DurablePinToken<'c>, StorageError>
    where
        'a: 'c,
    {
        match self {
            Self::Read(g) => store.prepare_durable_pin(g),
            Self::Write(g) => store.prepare_durable_pin_under_write(g),
        }
    }
}

enum GateRef<'a, S: KvStore, V: Vfs> {
    Borrowed(&'a DurabilityGate<S, V>),
    Owned(Arc<DurabilityGate<S, V>>),
}

impl<S: KvStore, V: Vfs> GateRef<'_, S, V> {
    fn as_gate(&self) -> &DurabilityGate<S, V> {
        match self {
            Self::Borrowed(g) => g,
            Self::Owned(g) => g,
        }
    }
}

enum WriterGuardRef<'a> {
    Borrowed(OrderedMutexGuard<'a, WriterState>),
    Owned(OrderedArcMutexGuard<WriterState>),
}

impl WriterGuardRef<'_> {
    fn state_mut(&mut self) -> &mut WriterState {
        match self {
            Self::Borrowed(g) => g,
            Self::Owned(g) => g,
        }
    }
}

enum RwTxnRef<'a, S: KvStore + 'a> {
    Borrowed(S::RwTxn<'a>),
    Owned(S::OwnedRwTxn),
}

pub enum GatedCursor<C1, C2> {
    Borrowed(C1),
    Owned(C2),
}

impl<'txn, C1: KvCursor<'txn>, C2: KvCursor<'txn>> KvCursor<'txn> for GatedCursor<C1, C2> {
    fn first(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Borrowed(c) => c.first(),
            Self::Owned(c) => c.first(),
        }
    }

    fn last(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Borrowed(c) => c.last(),
            Self::Owned(c) => c.last(),
        }
    }

    fn seek_ge(&mut self, key: &[u8]) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Borrowed(c) => c.seek_ge(key),
            Self::Owned(c) => c.seek_ge(key),
        }
    }

    fn seek_exact(&mut self, key: &[u8]) -> Result<Option<KvBytes<'txn>>, StorageError> {
        match self {
            Self::Borrowed(c) => c.seek_exact(key),
            Self::Owned(c) => c.seek_exact(key),
        }
    }

    fn next(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Borrowed(c) => c.next(),
            Self::Owned(c) => c.next(),
        }
    }

    fn prev(&mut self) -> Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Borrowed(c) => c.prev(),
            Self::Owned(c) => c.prev(),
        }
    }
}

/// Affine write transaction handle whose sole commit path is `DurabilityGate`.
pub struct GatedWriteTxn<'a, S: KvStore + 'a, V: Vfs> {
    txn: Option<RwTxnRef<'a, S>>,
    writer_guard: WriterGuardRef<'a>,
    gate: GateRef<'a, S, V>,
}

impl<'a, S: KvStore + 'a, V: Vfs> GatedWriteTxn<'a, S, V> {
    fn inner(&self) -> &RwTxnRef<'a, S> {
        self.txn.as_ref().expect("txn present until commit/abort")
    }

    fn inner_mut(&mut self) -> &mut RwTxnRef<'a, S> {
        self.txn.as_mut().expect("txn present until commit/abort")
    }

    pub fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.open_subdb(name, flags),
            RwTxnRef::Owned(t) => t.open_subdb(name, flags),
        }
    }

    pub fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.put(db, key, val),
            RwTxnRef::Owned(t) => t.put(db, key, val),
        }
    }

    pub fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.put_no_overwrite(db, key, val),
            RwTxnRef::Owned(t) => t.put_no_overwrite(db, key, val),
        }
    }

    pub fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.del(db, key),
            RwTxnRef::Owned(t) => t.del(db, key),
        }
    }

    pub fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.truncate(db),
            RwTxnRef::Owned(t) => t.truncate(db),
        }
    }

    pub fn drop_subdb(&mut self, name: &str) -> Result<bool, StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.drop_subdb(name),
            RwTxnRef::Owned(t) => t.drop_subdb(name),
        }
    }

    pub fn begin_savepoint(&mut self) -> Result<u32, StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.begin_savepoint(),
            RwTxnRef::Owned(t) => t.begin_savepoint(),
        }
    }

    pub fn commit_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.commit_savepoint(depth),
            RwTxnRef::Owned(t) => t.commit_savepoint(depth),
        }
    }

    pub fn abort_savepoint(&mut self, depth: u32) -> Result<(), StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.abort_savepoint(depth),
            RwTxnRef::Owned(t) => t.abort_savepoint(depth),
        }
    }

    pub fn savepoint_depth(&self) -> u32 {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.savepoint_depth(),
            RwTxnRef::Owned(t) => t.savepoint_depth(),
        }
    }

    pub fn reads_from_seq(&self) -> Option<u64> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.reads_from_seq(),
            RwTxnRef::Owned(t) => t.reads_from_seq(),
        }
    }

    pub fn commit_seq_override(&self) -> Option<u64> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.commit_seq_override(),
            RwTxnRef::Owned(t) => t.commit_seq_override(),
        }
    }

    pub fn ensure_write_upgraded(&mut self) -> Result<(), StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.ensure_write_upgraded(),
            RwTxnRef::Owned(t) => t.ensure_write_upgraded(),
        }
    }

    pub fn unit_poison_error(&self) -> Option<StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.unit_poison_error(),
            RwTxnRef::Owned(t) => t.unit_poison_error(),
        }
    }

    /// Marks this write transaction as a maintenance commit on backends that support it.
    pub fn mark_maintains(&mut self) -> Result<(), StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.mark_maintains(),
            RwTxnRef::Owned(t) => t.mark_maintains(),
        }
    }

    /// Deletes all entries in `db` whose keys fall within `(start, end)`, delegating to the
    /// underlying backend's native range delete when available (e.g., Hardwood `Tx::delete_range`).
    pub fn delete_range(
        &mut self,
        db: SubDbHandle,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<u64, StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.delete_range(db, start, end),
            RwTxnRef::Owned(t) => t.delete_range(db, start, end),
        }
    }

    /// Replaces the entire contents of `db` with a strictly ascending `(key, value)` stream using
    /// the backend's fastest streaming bulk loader when available.
    pub fn replace_subdb_sorted(
        &mut self,
        db: SubDbHandle,
        entries: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>>,
    ) -> Result<(), StorageError> {
        match self.inner_mut() {
            RwTxnRef::Borrowed(t) => t.replace_subdb_sorted(db, entries),
            RwTxnRef::Owned(t) => t.replace_subdb_sorted(db, entries),
        }
    }

    /// Commits an invisible staging chunk without issuing a per-chunk `fsync`, while preserving
    /// corruption/IO fail-stop poisoning semantics. Callers MUST still commit the final publish
    /// transaction via [`Self::commit`] so user-visible state is durably sealed.
    pub fn commit_staging_chunk(mut self) -> Result<CommitReceipt, StorageError> {
        let gate = self.gate.as_gate();
        gate.check_poisoned()?;
        let txn = self.txn.take().expect("txn present");
        let commit_res = match txn {
            RwTxnRef::Borrowed(t) => t.commit_raw(),
            RwTxnRef::Owned(t) => t.commit_raw(),
        };
        let (receipt, map_guard) = match commit_res {
            Ok(r) => r,
            Err(err) => {
                if gate.mode != DurabilityMode::Unsafe && !gate.store.has_native_durability() {
                    match err {
                        StorageError::Corrupted(msg) => {
                            return Err(gate.poison_corrupted(format!("commit failed with corruption: {msg}")));
                        }
                        StorageError::Io(_) => {
                            return Err(
                                gate.poison_fsync_failed(format!("commit failed with uncertain durability: {err}"))
                            );
                        }
                        _ => {}
                    }
                }
                return Err(err);
            }
        };
        drop(map_guard);
        Ok(receipt)
    }

    /// Returns a reference to the underlying `OwnedRwTxn` when this `GatedWriteTxn` owns one.
    pub fn as_owned_txn(&self) -> Option<&S::OwnedRwTxn> {
        match self.inner() {
            RwTxnRef::Owned(t) => Some(t),
            RwTxnRef::Borrowed(_) => None,
        }
    }

    /// Returns a mutable reference to the underlying `OwnedRwTxn` when this `GatedWriteTxn` owns one.
    pub fn as_owned_txn_mut(&mut self) -> Option<&mut S::OwnedRwTxn> {
        match self.inner_mut() {
            RwTxnRef::Owned(t) => Some(t),
            RwTxnRef::Borrowed(_) => None,
        }
    }

    pub fn with_savepoint<T, E, F>(&mut self, f: F) -> Result<T, E>
    where
        E: From<StorageError>,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let depth = self.begin_savepoint().map_err(E::from)?;
        struct Guard<'b, 'a, S: KvStore + 'a, V: Vfs> {
            txn: &'b mut GatedWriteTxn<'a, S, V>,
            depth: u32,
            armed: bool,
        }
        impl<S: KvStore, V: Vfs> Drop for Guard<'_, '_, S, V> {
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
        let mut guard = Guard { txn: self, depth, armed: true };
        match f(guard.txn) {
            Ok(value) => {
                guard.txn.commit_savepoint(depth).map_err(E::from)?;
                guard.armed = false;
                Ok(value)
            }
            Err(err) => Err(err),
        }
    }

    /// Consumes the write transaction and commits atomically through `DurabilityGate`.
    pub fn commit(self) -> Result<CommitReceipt, StorageError> {
        Ok(self.commit_with_sync(false)?.0)
    }

    /// Consumes the write transaction, commits atomically through `DurabilityGate`, and returns
    /// `(receipt, durable)` where `durable` is `true` iff this commit was synced and sealed on disk
    /// (`true` for `Strict`, `true` for `Grouped` when `force_sync` or freelist backpressure sealed
    /// it under the same `WriterLock`, and `false` for unsealed `Grouped` or `Unsafe` commits).
    pub fn commit_with_sync(mut self, force_sync: bool) -> Result<(CommitReceipt, bool), StorageError> {
        let gate = self.gate.as_gate();
        gate.check_poisoned()?;
        let txn = self.txn.take().expect("txn present");
        let commit_res = match txn {
            RwTxnRef::Borrowed(t) => t.commit_raw(),
            RwTxnRef::Owned(t) => t.commit_raw(),
        };
        let (receipt, map_guard) = match commit_res {
            Ok(r) => r,
            Err(err) => {
                if gate.mode != DurabilityMode::Unsafe && !gate.store.has_native_durability() {
                    match err {
                        StorageError::Corrupted(msg) => {
                            return Err(gate.poison_corrupted(format!("commit failed with corruption: {msg}")));
                        }
                        StorageError::Io(_) => {
                            return Err(
                                gate.poison_fsync_failed(format!("commit failed with uncertain durability: {err}"))
                            );
                        }
                        _ => {}
                    }
                }
                return Err(err);
            }
        };

        let mut need_grouped_adopt = false;
        if gate.store.has_native_durability() {
            let durable = match gate.mode {
                DurabilityMode::Strict => {
                    gate.store.sync_seq(&map_guard, receipt.txnid)?;
                    true
                }
                DurabilityMode::Grouped if force_sync => {
                    gate.store.sync_seq(&map_guard, receipt.txnid)?;
                    true
                }
                DurabilityMode::Grouped | DurabilityMode::Unsafe => false,
            };
            drop(map_guard);
            return Ok((receipt, durable));
        }
        let (out, durable) = if gate.mode == DurabilityMode::Strict {
            match gate.persist_durable_locked(
                self.writer_guard.state_mut(),
                MapWitness::Read(&map_guard),
                Some(receipt.txnid),
                false,
            ) {
                Ok((Some(slot), _)) => {
                    // Always return the committing transaction's OWN `txnid` (never a peer's newer txnid).
                    let roots_sha256 =
                        if slot.txnid == receipt.txnid { slot.roots_sha256 } else { receipt.roots_sha256 };
                    (CommitReceipt { txnid: receipt.txnid, roots_sha256 }, true)
                }
                Ok((None, _)) => unreachable!("refresh_pin=false never returns need_adopt"),
                Err(StorageError::Corrupted(msg)) => {
                    return Err(gate.poison_corrupted(format!(
                        "LMDB commit (txnid={}) may have landed before sidecar sync failed: {msg}",
                        receipt.txnid
                    )));
                }
                Err(err) => {
                    return Err(gate.poison(format!(
                        "LMDB commit (txnid={}) may have landed before sidecar sync failed: {err}",
                        receipt.txnid
                    )));
                }
            }
        } else if gate.mode == DurabilityMode::Grouped {
            // Seal immediately under WriterLock if caller requested `force_sync` OR freelist backpressure hit.
            let min_bytes = gate.freelist_backpressure_min_bytes.load(Ordering::Acquire);
            let backpressure_hit = min_bytes > 0
                && gate.store.freelist_bytes_for_backpressure(&map_guard).is_ok_and(|(retained_bytes, file_size)| {
                    retained_bytes >= freelist_backpressure_ceiling(min_bytes, file_size)
                });
            if force_sync || backpressure_hit {
                let (_, adopt) = gate.persist_durable_locked(
                    self.writer_guard.state_mut(),
                    MapWitness::Read(&map_guard),
                    Some(receipt.txnid),
                    true,
                )?;
                need_grouped_adopt = adopt;
                (receipt, true)
            } else {
                (receipt, false)
            }
        } else {
            // DurabilityMode::Unsafe never fsyncs or writes a durability seal.
            (receipt, false)
        };

        // Release L3 `writer_guard` (`self`) strictly BEFORE releasing L2 `map_guard`.
        let adopt_gate = if need_grouped_adopt {
            match &self.gate {
                GateRef::Borrowed(g) => Some(GateBorrow::Borrowed(*g)),
                GateRef::Owned(g) => Some(GateBorrow::Owned(Arc::clone(g))),
            }
        } else {
            None
        };
        drop(self);
        drop(map_guard);
        if let Some(g) = adopt_gate {
            g.as_gate().adopt_and_pin_grouped()?;
        }
        Ok((out, durable))
    }

    pub fn abort(mut self) {
        if let Some(txn) = self.txn.take() {
            match txn {
                RwTxnRef::Borrowed(t) => t.abort(),
                RwTxnRef::Owned(t) => t.abort(),
            }
        }
    }
}

enum GateBorrow<'a, S: KvStore, V: Vfs> {
    Borrowed(&'a DurabilityGate<S, V>),
    Owned(Arc<DurabilityGate<S, V>>),
}

impl<S: KvStore, V: Vfs> GateBorrow<'_, S, V> {
    fn as_gate(&self) -> &DurabilityGate<S, V> {
        match self {
            Self::Borrowed(g) => g,
            Self::Owned(g) => g,
        }
    }
}

impl<'a, S: KvStore + 'a, V: Vfs> KvRead for GatedWriteTxn<'a, S, V> {
    type Cursor<'b>
        = GatedCursor<<S::RwTxn<'a> as KvRead>::Cursor<'b>, <S::OwnedRwTxn as KvRead>::Cursor<'b>>
    where
        Self: 'b;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<KvBytes<'_>>, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.get(db, key),
            RwTxnRef::Owned(t) => t.get(db, key),
        }
    }

    fn cursor(&self, db: SubDbHandle) -> Result<Self::Cursor<'_>, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => Ok(GatedCursor::Borrowed(t.cursor(db)?)),
            RwTxnRef::Owned(t) => Ok(GatedCursor::Owned(t.cursor(db)?)),
        }
    }

    fn entries(&self, db: SubDbHandle) -> Result<u64, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.entries(db),
            RwTxnRef::Owned(t) => t.entries(db),
        }
    }

    fn count_in(&self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<u64>, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.count_in(db, start, end),
            RwTxnRef::Owned(t) => t.count_in(db, start, end),
        }
    }

    fn rank(&self, db: SubDbHandle, key: &[u8]) -> Result<Option<u64>, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.rank(db, key),
            RwTxnRef::Owned(t) => t.rank(db, key),
        }
    }

    fn select(&self, db: SubDbHandle, n: u64) -> Result<Option<Option<KvEntry<'_>>>, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.select(db, n),
            RwTxnRef::Owned(t) => t.select(db, n),
        }
    }

    fn scan_range_bounded(
        &self,
        db: SubDbHandle,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        reverse: bool,
        limit: usize,
    ) -> Result<Option<Vec<crate::kv::OwnedKvEntry>>, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.scan_range_bounded(db, start, end, reverse, limit),
            RwTxnRef::Owned(t) => t.scan_range_bounded(db, start, end, reverse, limit),
        }
    }

    fn txnid(&self) -> u64 {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.txnid(),
            RwTxnRef::Owned(t) => t.txnid(),
        }
    }

    fn open_subdb_existing(&self, name: &str, flags: DbFlags) -> Result<Option<SubDbHandle>, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.open_subdb_existing(name, flags),
            RwTxnRef::Owned(t) => t.open_subdb_existing(name, flags),
        }
    }

    fn is_integer_key(&self, db: SubDbHandle) -> Result<bool, StorageError> {
        match self.inner() {
            RwTxnRef::Borrowed(t) => t.is_integer_key(db),
            RwTxnRef::Owned(t) => t.is_integer_key(db),
        }
    }
}

impl<'a, S: KvStore + 'a, V: Vfs> KvMut for GatedWriteTxn<'a, S, V> {
    fn open_subdb(&mut self, name: &str, flags: DbFlags) -> Result<SubDbHandle, StorageError> {
        GatedWriteTxn::open_subdb(self, name, flags)
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<(), StorageError> {
        GatedWriteTxn::put(self, db, key, val)
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> Result<bool, StorageError> {
        GatedWriteTxn::put_no_overwrite(self, db, key, val)
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> Result<bool, StorageError> {
        GatedWriteTxn::del(self, db, key)
    }

    fn truncate(&mut self, db: SubDbHandle) -> Result<(), StorageError> {
        GatedWriteTxn::truncate(self, db)
    }

    fn drop_subdb(&mut self, name: &str) -> Result<bool, StorageError> {
        GatedWriteTxn::drop_subdb(self, name)
    }

    fn delete_range(&mut self, db: SubDbHandle, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, StorageError> {
        GatedWriteTxn::delete_range(self, db, start, end)
    }
}

impl<'a, S: KvStore + 'a, V: Vfs> Drop for GatedWriteTxn<'a, S, V> {
    fn drop(&mut self) {
        if let Some(txn) = self.txn.take() {
            match txn {
                RwTxnRef::Borrowed(t) => t.abort(),
                RwTxnRef::Owned(t) => t.abort(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_slot_roundtrips_with_and_without_sealed_meta_and_detects_bitflip() {
        let slot_none =
            SyncSlot { seq: 42, txnid: 99, boot_id: BootId([0xAB; 16]), roots_sha256: [0xCD; 32], sealed_meta: None };
        let encoded_none = slot_none.encode();
        assert_eq!(SyncSlot::decode(&encoded_none), Some(slot_none));

        let mut raw_meta = [0u8; SEALED_META_BYTES];
        for (i, b) in raw_meta.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let slot = SyncSlot {
            seq: 43,
            txnid: 100,
            boot_id: BootId([0x11; 16]),
            roots_sha256: [0x22; 32],
            sealed_meta: Some(SealedMeta { page_size: 16384, raw_meta }),
        };
        let mut encoded = slot.encode();
        assert_eq!(SyncSlot::decode(&encoded), Some(slot));

        // Flip 1 bit in sealed_meta payload -> digest rejects it.
        encoded[SLOT_RAW_META_OFF + 17] ^= 0x01;
        assert_eq!(SyncSlot::decode(&encoded), None);

        // `DEFAULT_FREELIST_BACKPRESSURE_MIN_BYTES` exact value and ceiling boundary matrix.
        assert_eq!(DEFAULT_FREELIST_BACKPRESSURE_MIN_BYTES, 16 * 1024 * 1024);
        assert_eq!(freelist_backpressure_ceiling(4096, 4096), 4096);
        assert_eq!(freelist_backpressure_ceiling(4096, 40960), 10240);
        assert_eq!(freelist_backpressure_ceiling(4096, 16384), 4096);

        // `read_best_sync_slot`: parity enforcement, slot selection both ways, and exact `SLOT_DIGEST_END` boundary.
        let s_even = SyncSlot { seq: 6, txnid: 10, boot_id: BootId([1; 16]), roots_sha256: [1; 32], sealed_meta: None };
        let s_odd = SyncSlot { seq: 5, txnid: 20, boot_id: BootId([1; 16]), roots_sha256: [2; 32], sealed_meta: None };
        let mut two = vec![0u8; SYNC_FILE_BYTES];
        two[..SYNC_SLOT_BYTES].copy_from_slice(&s_even.encode());
        two[SYNC_SLOT_BYTES..].copy_from_slice(&s_odd.encode());
        let (valid, best, empty) = read_best_sync_slot(&two);
        assert_eq!((valid, empty), (2, false));
        assert_eq!(best.unwrap().seq, 6);
        // Flip so slot 1 has higher seq (7 > 6).
        let s_odd_hi = SyncSlot { seq: 7, ..s_odd };
        two[SYNC_SLOT_BYTES..].copy_from_slice(&s_odd_hi.encode());
        let (valid2, best2, empty2) = read_best_sync_slot(&two);
        assert_eq!((valid2, empty2), (2, false));
        assert_eq!(best2.unwrap().seq, 7);
        // Wrong parity in slot 0 is rejected.
        let mut bad_parity = vec![0u8; SYNC_SLOT_BYTES];
        bad_parity.copy_from_slice(&s_odd.encode());
        assert_eq!(read_best_sync_slot(&bad_parity), (0, None, false));
        // Exact `SLOT_DIGEST_END` parses v2 slot; `SLOT_DIGEST_END - 1` rejects.
        assert_eq!(read_best_sync_slot(&s_even.encode()[..SLOT_DIGEST_END]).0, 1);
        assert_eq!(read_best_sync_slot(&s_even.encode()[..SLOT_DIGEST_END - 1]).0, 0);

        // `has_unsynced_tip` covers all boundary combinations.
        assert!(!has_unsynced_tip(0, 0, false));
        assert!(!has_unsynced_tip(5, 5, true));
        assert!(has_unsynced_tip(6, 5, true));
        assert!(has_unsynced_tip(1, 1, false));
        assert!(!has_unsynced_tip(0, 0, true));

        // `is_corrupt_sidecar_for_recover` covers Unsafe, empty_file, sidecar_exists, valid_slots.
        assert!(!is_corrupt_sidecar_for_recover(DurabilityMode::Unsafe, true, false, 0));
        assert!(!is_corrupt_sidecar_for_recover(DurabilityMode::Grouped, true, true, 0));
        assert!(is_corrupt_sidecar_for_recover(DurabilityMode::Grouped, true, false, 0));
        assert!(!is_corrupt_sidecar_for_recover(DurabilityMode::Grouped, false, false, 0));
        assert!(!is_corrupt_sidecar_for_recover(DurabilityMode::Grouped, true, false, 1));

        // `evaluate_rollback_needed` covers rollback error, clean, same-roots ahead, diff-roots same-txnid, fsync_failed.
        let boot1 = BootId([0x11; 16]);
        let boot2 = BootId([0x22; 16]);
        let seal = SyncSlot { seq: 1, txnid: 5, boot_id: boot1, roots_sha256: [0xAA; 32], sealed_meta: None };
        assert!(matches!(
            evaluate_rollback_needed(4, [0xAA; 32], &seal, boot2, false),
            Err(StorageError::Corrupted(_))
        ));
        assert!(!evaluate_rollback_needed(5, [0xAA; 32], &seal, boot2, false).unwrap());
        assert!(!evaluate_rollback_needed(6, [0xBB; 32], &seal, boot1, false).unwrap());
        assert!(evaluate_rollback_needed(6, [0xAA; 32], &seal, boot2, false).unwrap());
        assert!(evaluate_rollback_needed(5, [0xBB; 32], &seal, boot2, false).unwrap());
        assert!(evaluate_rollback_needed(5, [0xAA; 32], &seal, boot1, true).unwrap());

        // `receipt_matches_slot` checks BOTH txnid and roots_sha256.
        assert!(receipt_matches_slot(&CommitReceipt { txnid: 5, roots_sha256: [0xAA; 32] }, &seal));
        assert!(!receipt_matches_slot(&CommitReceipt { txnid: 6, roots_sha256: [0xAA; 32] }, &seal));
        assert!(!receipt_matches_slot(&CommitReceipt { txnid: 5, roots_sha256: [0xBB; 32] }, &seal));

        // `next_alternating_slot_seq` always chooses opposite parity strictly above `best_seq`.
        assert_eq!(next_alternating_slot_seq(0, 1), 1);
        assert_eq!(next_alternating_slot_seq(0, 2), 3);
        assert_eq!(next_alternating_slot_seq(1, 3), 4);
        assert_eq!(next_alternating_slot_seq(2, 1), 3);
        assert_eq!(next_alternating_slot_seq(3, 5), 6);

        // `should_skip_fsync_failed_marker` skips native durability, read-only, OR Unsafe; writes for writable LMDB Strict/Grouped.
        assert!(should_skip_fsync_failed_marker(true, false, DurabilityMode::Strict));
        assert!(should_skip_fsync_failed_marker(false, true, DurabilityMode::Strict));
        assert!(should_skip_fsync_failed_marker(false, false, DurabilityMode::Unsafe));
        assert!(!should_skip_fsync_failed_marker(false, false, DurabilityMode::Strict));
        assert!(!should_skip_fsync_failed_marker(false, false, DurabilityMode::Grouped));

        // Frozen golden-byte layout verification for `SyncSlot` v3 (magic, version, fields, sealed_meta, digest).
        let golden_slot = SyncSlot {
            seq: 1,
            txnid: 2,
            boot_id: BootId([0x10; 16]),
            roots_sha256: [0x20; 32],
            sealed_meta: Some(SealedMeta { page_size: 4096, raw_meta: [0x30; SEALED_META_BYTES] }),
        };
        let golden_enc = golden_slot.encode();
        assert_eq!(&golden_enc[0..8], b"ELMDBV2S");
        assert_eq!(&golden_enc[8..12], &3u32.to_le_bytes());
        assert_eq!(&golden_enc[12..20], &1u64.to_le_bytes());
        assert_eq!(&golden_enc[20..28], &2u64.to_le_bytes());
        assert_eq!(&golden_enc[28..44], &[0x10; 16]);
        assert_eq!(&golden_enc[44..76], &[0x20; 32]);
        assert_eq!(&golden_enc[SLOT_PAGE_SIZE_OFF..SLOT_RAW_META_OFF], &4096u32.to_le_bytes());
        assert_eq!(&golden_enc[SLOT_RAW_META_OFF..SLOT_RAW_META_OFF + SEALED_META_BYTES], &[0x30; SEALED_META_BYTES]);
        assert_eq!(SyncSlot::decode(&golden_enc), Some(golden_slot));
    }
}
