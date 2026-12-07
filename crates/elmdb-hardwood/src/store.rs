//! Core `HardwoodStore` handle wrapping `hardwood::Db` (`82f2845`).
//!
//! Covers explicit open modes ([`OpenMode`]), 36-byte CRC32C header validation (`NotADatabase`,
//! `WrongFormat`, `Corrupted`, and crash-interrupted `NotYetMade`), open recovery reporting
//! (`Db::restored()`), durability & cross-process wake (`durable`, `wait_durable`, `committed`,
//! `wait_for_commit`), un-bypassable `replacement_epoch` write fencing (`DATA_REPLACED`), and
//! closure reads/writes.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use hardwood::{Commit, Db, Durability, Loading, Ranges, Seq, Snap, Staged, Tx};

use crate::durability::{DurabilityCallback, DurabilityWaitHandle, DurabilityWorker};
use crate::error::HardwoodError;
use crate::kv::SubDbRegistry;
use crate::layout::{
    HARDWOOD_JOURNAL_HEADER_BYTES, HARDWOOD_MIN_PAGE_SIZE, HeaderCheck, META_REPLACEMENT_EPOCH, TREE_META,
    decode_meta_u64, encode_meta_u64, seq_to_js_safe, validate_hardwood_data_header, validate_hardwood_journal_header,
};
use crate::wake::{
    ExternalChangeListener, ExternalChangePump, ExternalPollOutcome, LocalCommitGuard, changed_elsewhere_shared,
    poll_shared,
};

/// Intent-explicit database open mode (pit of success: read/restore paths cannot create a DB, and
/// backup paths cannot silently merge into an existing directory).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// Open an existing `hardwood` database or create a fresh one in a new/empty directory.
    /// Tolerates crash-interrupted creation (`NotYetMade` 0-byte or all-zero `data` file).
    OpenOrCreate,
    /// Open an already-initialized `hardwood` database only; refuses missing, empty, or
    /// uninitialized (`NotYetMade`) directories without creating any files.
    OpenExisting,
    /// Create a brand-new `hardwood` database in a non-existent or strictly empty directory;
    /// refuses any pre-existing files or subdirectories.
    CreateEmpty,
}

/// Recovery detail populated on [`HardwoodOpenReport`] when `hardwood` rolled back an unsynced/torn tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoredInfo {
    /// Exact `hardwood::Seq` recovered to (`Seq::NONE` if recovered to an empty database).
    pub seq: Seq,
    /// Monotonic `u64` representation `(epoch << 32) | place`, or `None` when recovered to empty
    /// (`Seq::NONE`, mapping to `null` per `api-decisions.md` §4).
    pub sequence: Option<u64>,
}

/// Report returned by [`HardwoodStore::open`] (`api-decisions.md` §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HardwoodOpenReport {
    /// Present iff open recovered a torn/unsynced tail; `None` after clean close or live join.
    pub restored: Option<RestoredInfo>,
}

/// Core v3 storage handle backed by `hardwood::Db` (`master` @ `82f2845`).
///
/// Note: `hardwood::Db` is currently single-threaded (`!Send`, `!Sync`) until stage 5's
/// multi-thread door work lands (`docs/v3/seam.md` §4.1 Ask 2).
pub struct HardwoodStore {
    /// Lazily spawned per-DB background durability worker; declared BEFORE `db` so drop order
    /// always joins the worker and drops its handle before the primary `Db` closes cleanly.
    durability_worker: RefCell<Option<DurabilityWorker>>,
    /// Lazily spawned cancellable cross-process wake pump; declared BEFORE `db` so drop order
    /// always stops and joins the wake thread before the primary `Db` closes cleanly.
    wake_pump: RefCell<ExternalChangePump>,
    db: Db,
    /// Canonicalized directory path captured at open (immune to CWD changes and symlinks).
    dir: PathBuf,
    open_report: HardwoodOpenReport,
    known_replacement_epoch: Cell<u64>,
    known_trimmed_through: Cell<Option<Seq>>,
    registry: RefCell<SubDbRegistry>,
    closed: Cell<bool>,
}

impl Drop for HardwoodStore {
    fn drop(&mut self) {
        self.shutdown_workers();
    }
}

impl std::fmt::Debug for HardwoodStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardwoodStore")
            .field("dir", &self.dir)
            .field("open_report", &self.open_report)
            .field("known_replacement_epoch", &self.known_replacement_epoch.get())
            .finish_non_exhaustive()
    }
}

elmdb_storage::locks::sync::thread_local! {
    /// Canonical database directories currently inside an active `HardwoodStore::write*` closure
    /// on this thread. Keyed by canonical path (not per-handle) because `hardwood::Db::open`
    /// shares a single `Rc<Inner>` (`RefCell<Hold>`) across all same-thread handles for a directory.
    static ACTIVE_WRITES: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
}

fn check_path_not_in_write(canonical_dir: &Path) -> Result<(), HardwoodError> {
    let active = ACTIVE_WRITES.with(|set| set.borrow().contains(canonical_dir));
    if active {
        return Err(HardwoodError::InvalidArgument(format!(
            "re-entrant operation on HardwoodStore '{}' inside an active write",
            canonical_dir.display()
        )));
    }
    Ok(())
}

/// RAII guard registering `canonical_dir` in `ACTIVE_WRITES` and removing it even on panic unwind.
struct WriteActiveGuard(PathBuf);

impl WriteActiveGuard {
    fn enter(canonical_dir: &Path) -> Result<Self, HardwoodError> {
        let dir = canonical_dir.to_path_buf();
        let inserted = ACTIVE_WRITES.with(|set| set.borrow_mut().insert(dir.clone()));
        if !inserted {
            return Err(HardwoodError::InvalidArgument(format!(
                "re-entrant write on HardwoodStore '{}' inside an active write",
                dir.display()
            )));
        }
        Ok(Self(dir))
    }
}

impl Drop for WriteActiveGuard {
    fn drop(&mut self) {
        ACTIVE_WRITES.with(|set| {
            set.borrow_mut().remove(&self.0);
        });
    }
}

/// Reads at most [`HARDWOOD_MIN_PAGE_SIZE`] (4 KiB, one OS page) from `path` — never loads the
/// full `data` file, while still inspecting the entire first page that `Store::create` requires
/// to be all-zero before classifying as `NotYetMade`.
fn read_header_prefix(path: &Path) -> Result<Vec<u8>, HardwoodError> {
    let mut file = File::open(path)?;
    let mut buf = [0u8; HARDWOOD_MIN_PAGE_SIZE as usize];
    let mut total = 0usize;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(HardwoodError::Io(err)),
        }
    }
    Ok(buf[..total].to_vec())
}

/// Validates every `journal-<16 hex>` segment header in `dir` before calling `hardwood::Db::open`
/// so corrupt segment headers or mismatched database IDs fail closed with `CORRUPTED` without
/// `hardwood` creating `own-*.new` session files on disk (`api-decisions.md` §4).
///
/// Mirrors `hardwood::Journal::listed`:
/// - Matches 16-char ASCII hex suffixes case-insensitively (`u64::from_str_radix(hex, 16)`).
/// - Ignores `NotFound` if a live peer trims an old segment concurrently.
/// - Maps broken symlinks on journal segments to `Corrupted` (not `NotADatabase`).
/// - Tolerates an unmade (0-byte or all-zero) highest segment when at least one earlier valid
///   segment exists (matching crash-interrupted or live concurrent `Journal::make`).
fn preflight_journal_segments(dir: &Path, expected_db_id: [u8; 16]) -> Result<(), HardwoodError> {
    let entries = std::fs::read_dir(dir)?;
    let mut segments: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(hex_part) = name_str.strip_prefix("journal-") else {
            continue;
        };
        if hex_part.len() != 16 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(expected_seg_num) = u64::from_str_radix(hex_part, 16) else {
            continue;
        };
        segments.push((expected_seg_num, name_str.to_owned(), entry.path()));
    }
    segments.sort_by_key(|(num, _, _)| *num);

    let highest_num = segments.last().map(|(num, _, _)| *num);
    let mut saw_valid_earlier = false;

    for (expected_seg_num, name_str, path) in segments {
        let meta = match inspect_entry(&path) {
            Ok(Some(meta)) => meta,
            Ok(None) => continue,
            Err(HardwoodError::NotADatabase(msg)) => {
                return Err(HardwoodError::Corrupted(format!("journal segment {msg}")));
            }
            Err(err) => return Err(err),
        };
        if !meta.is_file() {
            return Err(HardwoodError::Corrupted(format!(
                "journal segment '{}' is not a regular file",
                path.display()
            )));
        }
        let mut file = match File::open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(HardwoodError::Io(err)),
        };
        let mut buf = [0u8; HARDWOOD_JOURNAL_HEADER_BYTES];
        let mut total = 0usize;
        while total < buf.len() {
            match file.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(HardwoodError::Io(err)),
            }
        }
        let is_unmade = total == 0 || buf[..total].iter().all(|&b| b == 0);
        if is_unmade && Some(expected_seg_num) == highest_num && saw_valid_earlier {
            // Unmade highest segment (crash-interrupted or live `Journal::make`) with a valid
            // earlier segment present: let `hardwood`'s recovery/join handle it.
            continue;
        }
        validate_hardwood_journal_header(&buf[..total], expected_db_id, expected_seg_num, &name_str)?;
        saw_valid_earlier = true;
    }
    Ok(())
}

/// Uses `symlink_metadata` / `metadata` so `EACCES` and broken symlinks are never swallowed by `Path::exists()`.
fn inspect_entry(path: &Path) -> Result<Option<std::fs::Metadata>, HardwoodError> {
    match std::fs::symlink_metadata(path) {
        Ok(sym_meta) => {
            if sym_meta.file_type().is_symlink() {
                match std::fs::metadata(path) {
                    Ok(target_meta) => Ok(Some(target_meta)),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        Err(HardwoodError::NotADatabase(format!("'{}' is a broken symlink", path.display())))
                    }
                    Err(err) => Err(HardwoodError::Io(err)),
                }
            } else {
                Ok(Some(sym_meta))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(HardwoodError::Io(err)),
    }
}

/// Checks directory contents before calling `hardwood::Db::open` according to `mode`.
///
/// Returns `Ok(true)` when `OpenMode::CreateEmpty` atomically created `dir` itself (so callers can
/// remove the newly created directory if `Db::open` fails), and `Ok(false)` otherwise.
///
/// - Never reads more than 4 KiB (one OS page) from `data`.
/// - Propagates `EACCES` and broken symlinks cleanly.
/// - Only inspects `data.mdb` when `data` is absent, uninitialized, or non-hardwood so a broken or
///   unreadable `data.mdb` beside a valid hardwood `data` file never breaks opens.
/// - Distinguishes legacy v2 LMDB (`data.mdb` -> `WrongFormat`), unsupported hardwood version
///   (`WrongFormat`), corrupt/truncated/bad-page-size `data` header (`Corrupted`), foreign file
///   (`NotADatabase`), and crash-interrupted `Store::create` (`NotYetMade`, allowed in `OpenOrCreate`).
fn preflight_open_dir(dir: &Path, mode: OpenMode) -> Result<bool, HardwoodError> {
    let Some(dir_meta) = inspect_entry(dir)? else {
        return match mode {
            OpenMode::OpenOrCreate => Ok(false),
            OpenMode::CreateEmpty => {
                if let Some(parent) = dir.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                match std::fs::create_dir(dir) {
                    Ok(()) => Ok(true),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(HardwoodError::InvalidArgument(
                        format!("target directory '{}' already exists", dir.display()),
                    )),
                    Err(err) => Err(HardwoodError::Io(err)),
                }
            }
            OpenMode::OpenExisting => {
                Err(HardwoodError::NotADatabase(format!("database directory '{}' does not exist", dir.display())))
            }
        };
    };

    if !dir_meta.is_dir() {
        return Err(HardwoodError::NotADatabase(format!("path '{}' is not a directory", dir.display())));
    }

    if mode == OpenMode::CreateEmpty {
        let mut entries = std::fs::read_dir(dir)?;
        if entries.next().transpose()?.is_some() {
            return Err(HardwoodError::InvalidArgument(format!("target directory '{}' is not empty", dir.display())));
        }
        return Ok(false);
    }

    let data_path = dir.join("data");
    let lmdb_path = dir.join("data.mdb");
    let data_meta = inspect_entry(&data_path)?;

    match data_meta {
        None => {
            if inspect_entry(&lmdb_path)?.is_some() {
                return Err(HardwoodError::WrongFormat(format!(
                    "directory '{}' contains a legacy v2 LMDB data.mdb file; v3 requires hardwood storage",
                    dir.display()
                )));
            }
            match mode {
                OpenMode::OpenOrCreate => Ok(false),
                OpenMode::OpenExisting => Err(HardwoodError::NotADatabase(format!(
                    "directory '{}' does not contain a hardwood database",
                    dir.display()
                ))),
                OpenMode::CreateEmpty => unreachable!(),
            }
        }
        Some(meta) => {
            if !meta.is_file() {
                return Err(HardwoodError::NotADatabase(format!(
                    "'{}' exists and is not a regular file",
                    data_path.display()
                )));
            }
            let prefix = read_header_prefix(&data_path)?;
            match validate_hardwood_data_header(&prefix) {
                HeaderCheck::Valid(db_id) => {
                    preflight_journal_segments(dir, db_id)?;
                    Ok(false)
                }
                HeaderCheck::NotYetMade => {
                    if inspect_entry(&lmdb_path)?.is_some() {
                        return Err(HardwoodError::WrongFormat(format!(
                            "directory '{}' contains a legacy v2 LMDB data.mdb file alongside an uninitialized 'data' file",
                            dir.display()
                        )));
                    }
                    match mode {
                        // Crash-interrupted `Store::create` or concurrent fresh `open_or_create`:
                        // let `hardwood`'s `Lock::Recovery` handle `NotYetMade` safely.
                        OpenMode::OpenOrCreate => Ok(false),
                        OpenMode::OpenExisting => Err(HardwoodError::NotADatabase(format!(
                            "'{}' is uninitialized (not yet made)",
                            data_path.display()
                        ))),
                        OpenMode::CreateEmpty => unreachable!(),
                    }
                }
                HeaderCheck::NotADatabase => {
                    if inspect_entry(&lmdb_path)?.is_some() {
                        Err(HardwoodError::WrongFormat(format!(
                            "directory '{}' contains a legacy v2 LMDB data.mdb file alongside a non-hardwood 'data' file",
                            dir.display()
                        )))
                    } else {
                        Err(HardwoodError::NotADatabase(format!(
                            "'{}' does not start with hardwood magic header",
                            data_path.display()
                        )))
                    }
                }
                HeaderCheck::WrongFormat(version) => Err(HardwoodError::WrongFormat(format!(
                    "'{}' has unsupported hardwood format version {version}",
                    data_path.display()
                ))),
                HeaderCheck::Corrupted(reason) => {
                    Err(HardwoodError::Corrupted(format!("'{}': {reason}", data_path.display())))
                }
            }
        }
    }
}

impl HardwoodStore {
    /// Opens or creates a `hardwood` database in `dir`, recording [`HardwoodOpenReport`] from
    /// `Db::restored()` and caching `meta["replacement_epoch"]` for write fencing.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, HardwoodError> {
        Self::open_with_mode(dir, OpenMode::OpenOrCreate)
    }

    /// Opens an existing `hardwood` database in `dir`; refuses missing, empty, or uninitialized
    /// directories without creating any files.
    pub fn open_existing(dir: impl AsRef<Path>) -> Result<Self, HardwoodError> {
        Self::open_with_mode(dir, OpenMode::OpenExisting)
    }

    /// Creates a brand-new `hardwood` database in a non-existent or strictly empty directory `dir`.
    pub fn create_empty(dir: impl AsRef<Path>) -> Result<Self, HardwoodError> {
        Self::open_with_mode(dir, OpenMode::CreateEmpty)
    }

    /// Opens a `hardwood` database in `dir` under an explicit [`OpenMode`].
    pub fn open_with_mode(dir: impl AsRef<Path>, mode: OpenMode) -> Result<Self, HardwoodError> {
        let dir_path = dir.as_ref();
        if let Ok(canon) = std::fs::canonicalize(dir_path) {
            check_path_not_in_write(&canon)?;
        }
        let created_dir = preflight_open_dir(dir_path, mode)?;

        let db = match Db::open(dir_path) {
            Ok(db) => db,
            Err(err) => {
                if created_dir {
                    let _ = std::fs::remove_dir_all(dir_path);
                }
                return Err(HardwoodError::from(err));
            }
        };
        let canonical_dir = std::fs::canonicalize(dir_path)?;
        // Refuse immediately on open if the database has already reached epoch >= 2^21
        // (where packed `(epoch << 32) | place` would exceed JS `Number.MAX_SAFE_INTEGER`).
        let _ = seq_to_js_safe(db.committed())?;
        let restored = match db.restored() {
            Some(commit) => {
                let sequence = if commit.seq == Seq::NONE { None } else { Some(seq_to_js_safe(commit.seq)?) };
                Some(RestoredInfo { seq: commit.seq, sequence })
            }
            None => None,
        };
        let open_report = HardwoodOpenReport { restored };

        let (epoch, _) = db.read(read_replacement_epoch_snap)?;
        let initial_head = db.committed();

        Ok(Self {
            durability_worker: RefCell::new(None),
            wake_pump: RefCell::new(ExternalChangePump::new(initial_head)),
            db,
            dir: canonical_dir,
            open_report,
            known_replacement_epoch: Cell::new(epoch),
            known_trimmed_through: Cell::new(None),
            registry: RefCell::new(SubDbRegistry::new()),
            closed: Cell::new(false),
        })
    }

    /// Sub-DB registry mapping `SubDbHandle` IDs to `hardwood` tree names and `DbFlags`.
    pub(crate) fn registry(&self) -> &RefCell<SubDbRegistry> {
        &self.registry
    }

    /// Canonicalized directory path of this database.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Open recovery report captured when this handle opened (`api-decisions.md` §4).
    #[must_use]
    pub fn open_report(&self) -> HardwoodOpenReport {
        self.open_report
    }

    /// Crate-private access to the underlying `hardwood::Db` (kept non-public so callers cannot
    /// bypass `HardwoodStore`'s `replacement_epoch` write fence).
    #[allow(dead_code)]
    #[must_use]
    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    /// Replacement epoch this handle currently trusts (`api-decisions.md` §16).
    #[must_use]
    pub fn known_replacement_epoch(&self) -> u64 {
        self.known_replacement_epoch.get()
    }

    /// Checks that no handle on this thread for the same database directory is currently inside a
    /// write closure (prevents `RefCell<Hold>` panics across same-handle and second-handle calls).
    pub(crate) fn check_not_reentrant(&self) -> Result<(), HardwoodError> {
        check_path_not_in_write(&self.dir)
    }

    /// Returns `Ok(Some(current_epoch))` if another handle/process replaced, cleared, or reset the
    /// database since this handle opened or last adopted; `Ok(None)` when current (`api-decisions.md` §16).
    pub fn replaced_elsewhere(&self) -> Result<Option<u64>, HardwoodError> {
        self.check_not_reentrant()?;
        let (current, _) = self.db.read(read_replacement_epoch_snap)?;
        let known = self.known_replacement_epoch.get();
        if current != known { Ok(Some(current)) } else { Ok(None) }
    }

    /// Adopts replacement `epoch` if it still matches head `meta["replacement_epoch"]`.
    ///
    /// Returns `Ok(true)` if adopted (clearing this handle's `DATA_REPLACED` write fence) or
    /// `Ok(false)` if a newer replacement landed concurrently (`api-decisions.md` §16).
    pub fn adopt_replacement(&self, epoch: u64) -> Result<bool, HardwoodError> {
        self.check_not_reentrant()?;
        let (current, _) = self.db.read(read_replacement_epoch_snap)?;
        if current != epoch {
            return Ok(false);
        }
        self.known_replacement_epoch.set(epoch);
        self.registry.borrow_mut().reset_on_replacement();
        Ok(true)
    }

    /// Runs a read closure against a consistent snapshot, returning `(value, snapshot_seq)`.
    pub fn read<T, E>(&self, f: impl FnOnce(&mut Snap<'_>) -> Result<T, E>) -> Result<(T, Seq), E>
    where
        E: From<HardwoodError>,
    {
        self.check_not_reentrant().map_err(E::from)?;
        let (val, seq) = self.db.read(|snap| f(snap).map_err(DoorErrAdapter)).map_err(|e| e.0)?;
        let _ = seq_to_js_safe(seq).map_err(E::from)?;
        Ok((val, seq))
    }

    /// Runs a read closure against a non-expiring (`read_kept`) snapshot suitable for online backup.
    pub fn read_kept<T, E>(&self, f: impl FnOnce(&mut Snap<'_>) -> Result<T, E>) -> Result<(T, Seq), E>
    where
        E: From<HardwoodError>,
    {
        self.check_not_reentrant().map_err(E::from)?;
        let (val, seq) = self.db.read_kept(|snap| f(snap).map_err(DoorErrAdapter)).map_err(|e| e.0)?;
        let _ = seq_to_js_safe(seq).map_err(E::from)?;
        Ok((val, seq))
    }

    /// Runs a tracked read closure against a snapshot, returning `(value, snapshot_seq, Ranges)`.
    pub fn read_tracked<T, E>(&self, f: impl FnOnce(&mut Snap<'_>) -> Result<T, E>) -> Result<(T, Seq, Ranges), E>
    where
        E: From<HardwoodError>,
    {
        self.check_not_reentrant().map_err(E::from)?;
        let (val, seq, ranges) = self.db.read_tracked(|snap| f(snap).map_err(DoorErrAdapter)).map_err(|e| e.0)?;
        let _ = seq_to_js_safe(seq).map_err(E::from)?;
        Ok((val, seq, ranges))
    }

    /// Runs a write transaction while universally enforcing the `replacement_epoch` write fence
    /// (`api-decisions.md` §16) and the JS-safe sequence epoch bound (`epoch < 2^21`) under the
    /// writer lock before invoking `f`.
    pub fn write<T, E>(&self, f: impl FnOnce(&mut Tx<'_>) -> Result<T, E>) -> Result<(T, Commit), E>
    where
        E: From<HardwoodError>,
    {
        let _guard = WriteActiveGuard::enter(&self.dir).map_err(E::from)?;
        let known = self.known_replacement_epoch.get();
        let local_guard = LocalCommitGuard::new(self.wake_pump.borrow().shared_handle());
        let mut reads_from = Seq::NONE;
        let (val, commit) = self
            .db
            .write(|tx| {
                let (base, next_seq) = check_tx_seq_in_js_safe_range(tx).map_err(|e| DoorErrAdapter(E::from(e)))?;
                let current = read_replacement_epoch_tx(tx).map_err(|e| DoorErrAdapter(E::from(e)))?;
                if current != known {
                    return Err(DoorErrAdapter(E::from(HardwoodError::DataReplaced {
                        known_epoch: known,
                        current_epoch: current,
                    })));
                }
                reads_from = base;
                local_guard.mark_in_flight(next_seq);
                match f(tx) {
                    Ok(out) => Ok(out),
                    Err(err) => {
                        // Clear `in_flight_local` BEFORE releasing hardwood's writer lock so a
                        // concurrent external writer claiming `next_seq` is never swallowed.
                        local_guard.clear_in_flight();
                        Err(DoorErrAdapter(err))
                    }
                }
            })
            .map_err(|e| e.0)?;
        local_guard.commit(reads_from, commit.seq);
        Ok((val, commit))
    }

    /// Runs an atomic replacement write (`replaceWith` / `clear` / `reset`) that:
    /// 1. Enforces the `replacement_epoch` fence (`current == known`) and JS-safe epoch bound
    ///    (`epoch < 2^21`) under the writer lock (so a stale/fenced handle can NEVER bypass
    ///    `DATA_REPLACED` and a commit crossing `2^21` is refused before writing),
    /// 2. Computes `new_epoch = current + 1` and passes it to `f`,
    /// 3. Ensures `meta["replacement_epoch"] = new_epoch` is written in the same commit, and
    /// 4. Advances this handle's `known_replacement_epoch` to `new_epoch` ONLY after commit succeeds.
    pub fn write_replacement<T, E>(
        &self,
        f: impl FnOnce(&mut Tx<'_>, u64) -> Result<T, E>,
    ) -> Result<(T, Commit, u64), E>
    where
        E: From<HardwoodError>,
    {
        let _guard = WriteActiveGuard::enter(&self.dir).map_err(E::from)?;
        let known = self.known_replacement_epoch.get();
        let local_guard = LocalCommitGuard::new(self.wake_pump.borrow().shared_handle());
        let mut committed_epoch = known;
        let mut reads_from = Seq::NONE;
        let (val, commit) = self
            .db
            .write(|tx| {
                let (base, next_seq) = check_tx_seq_in_js_safe_range(tx).map_err(|e| DoorErrAdapter(E::from(e)))?;
                let current = read_replacement_epoch_tx(tx).map_err(|e| DoorErrAdapter(E::from(e)))?;
                if current != known {
                    return Err(DoorErrAdapter(E::from(HardwoodError::DataReplaced {
                        known_epoch: known,
                        current_epoch: current,
                    })));
                }
                let new_epoch = current.checked_add(1).ok_or_else(|| {
                    DoorErrAdapter(E::from(HardwoodError::Corrupted("replacement_epoch u64 overflow".to_owned())))
                })?;
                reads_from = base;
                local_guard.mark_in_flight(next_seq);
                let out = match f(tx, new_epoch) {
                    Ok(out) => out,
                    Err(err) => {
                        local_guard.clear_in_flight();
                        return Err(DoorErrAdapter(err));
                    }
                };
                // Always enforce `meta["replacement_epoch"] = new_epoch` in the committed tree
                // (idempotent if `f` already planted `TREE_META` with `new_epoch`).
                let written = match read_replacement_epoch_tx(tx) {
                    Ok(w) => w,
                    Err(err) => {
                        local_guard.clear_in_flight();
                        return Err(DoorErrAdapter(E::from(err)));
                    }
                };
                if written != new_epoch
                    && let Err(err) = tx.put(TREE_META, META_REPLACEMENT_EPOCH, &encode_meta_u64(new_epoch))
                {
                    local_guard.clear_in_flight();
                    return Err(DoorErrAdapter(E::from(HardwoodError::from(err))));
                }
                committed_epoch = new_epoch;
                Ok(out)
            })
            .map_err(|e| e.0)?;
        local_guard.commit(reads_from, commit.seq);
        self.known_replacement_epoch.set(committed_epoch);
        self.registry.borrow_mut().reset_on_replacement();
        Ok((val, commit, committed_epoch))
    }

    /// Returns durability state of `seq` (`Durability::{Durable, NotYet, Lost}`) without
    /// recovering a poisoned session (`apack-state#187` §4 Requirement 3).
    ///
    /// - Short-circuits `Seq::NONE` (empty initial database) to `Durability::Durable`.
    /// - On `Poisoned`: returns `Ok(Durability::NotYet)` immediately — NEVER runs `Hold::recover()`
    ///   (which replays and syncs) on the caller/JS thread; recovery is driven by `wait_durable` /
    ///   the background durability worker.
    /// - On `SnapshotExpired`: re-attaches via an `O(1)` no-op `db.read` (up to 3 retries) until
    ///   `hardwood`'s `Db::durable` implements native non-recovering `Expired` re-attach. (Note: on
    ///   pinned `hardwood` `82f2845`, if another process poisons the session in the narrow TOCTOU
    ///   window between `Db::durable` returning `Expired` and `Db::read` attaching, `Hold::open`
    ///   may still recover; see `docs/v3/seam.md` §4.2 item 4.)
    pub fn durable(&self, seq: Seq) -> Result<Durability, HardwoodError> {
        self.check_not_reentrant()?;
        if seq == Seq::NONE {
            return Ok(Durability::Durable);
        }
        const MAX_MEND_RETRIES: usize = 3;
        for attempt in 0..=MAX_MEND_RETRIES {
            match self.db.durable(seq).map_err(HardwoodError::from) {
                Ok(d) => return Ok(d),
                Err(HardwoodError::Poisoned(_)) => return Ok(Durability::NotYet),
                Err(HardwoodError::SnapshotExpired(_)) if attempt < MAX_MEND_RETRIES => {
                    match self.db.read(|_| Ok::<_, hardwood::Error>(())).map_err(HardwoodError::from) {
                        Ok(_) | Err(HardwoodError::SnapshotExpired(_)) => {}
                        Err(HardwoodError::Poisoned(_)) => return Ok(Durability::NotYet),
                        Err(err) => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!()
    }

    /// Enqueues an off-thread durability wait on this store's lazy coalescing durability worker
    /// (`apack-state#187` §4), invoking `on_settled` once `seq` settles to `Durable`, `Lost`, or
    /// an error (`Closed` / `Poisoned` / `DurabilityUnknown` — never reporting refusal as `Lost`).
    ///
    /// Never blocks the calling thread on a sync and never holds internal `RefCell` borrows while
    /// invoking `on_settled`. If `seq` is already `Durable` or `Lost`, invokes `on_settled`
    /// synchronously without spawning the worker thread.
    pub fn wait_durable_async(&self, seq: Seq, on_settled: DurabilityCallback) {
        if self.closed.get() {
            on_settled(Err(HardwoodError::Closed));
            return;
        }
        if seq == Seq::NONE {
            on_settled(Ok(Durability::Durable));
            return;
        }
        if self.check_not_reentrant().is_ok() {
            match self.durable(seq) {
                Ok(d @ (Durability::Durable | Durability::Lost)) => {
                    on_settled(Ok(d));
                    return;
                }
                Ok(Durability::NotYet) => {}
                Err(err) => {
                    on_settled(Err(err));
                    return;
                }
            }
        }
        let rejected = {
            let mut slot = self.durability_worker.borrow_mut();
            if slot.is_none() {
                match DurabilityWorker::spawn(self.dir.clone()) {
                    Ok(worker) => *slot = Some(worker),
                    Err(err) => {
                        drop(slot);
                        on_settled(Err(err));
                        return;
                    }
                }
            }
            slot.as_ref().expect("worker initialized").try_enqueue(seq, on_settled).err()
        };
        // Invoke synchronous rejection strictly AFTER `slot` borrow is dropped.
        if let Some((cb, err)) = rejected {
            cb(Err(err));
        }
    }

    /// Convenience Rust wrapper over [`HardwoodStore::wait_durable_async`] returning a handle whose
    /// `.wait()` blocks until the coalescing durability worker settles `seq`.
    pub fn enqueue_wait_durable(&self, seq: Seq) -> DurabilityWaitHandle {
        if self.closed.get() {
            return DurabilityWaitHandle::ready(Err(HardwoodError::Closed));
        }
        let (handle, cb) = DurabilityWaitHandle::pair();
        self.wait_durable_async(seq, cb);
        handle
    }

    /// Returns the total number of sync rounds issued by this store's lazy durability worker
    /// (`0` if the worker has never been spawned).
    #[must_use]
    pub fn durability_worker_sync_count(&self) -> u64 {
        self.durability_worker.borrow().as_ref().map_or(0, DurabilityWorker::sync_count)
    }

    /// Shuts down the lazy durability worker (running one final sync covering queued waiters,
    /// rejecting any leftovers with [`HardwoodError::Closed`], and joining the worker thread).
    ///
    /// Idempotent; safe to call before closing or dropping the store.
    pub fn shutdown_durability_worker(&self) {
        self.closed.set(true);
        if let Some(mut worker) = self.durability_worker.borrow_mut().take() {
            worker.shutdown();
        }
    }

    /// Shuts down all background workers (durability worker + cross-process wake pump).
    ///
    /// Idempotent; safe to call before closing or dropping the store.
    pub fn shutdown_workers(&self) {
        self.shutdown_durability_worker();
        self.wake_pump.borrow_mut().shutdown();
    }

    /// Gracefully closes this store: runs the durability worker's final sync pass (settling
    /// covered waiters and rejecting leftovers with `Closed`), stops the cross-process wake pump,
    /// joins both worker threads, and drops the underlying `hardwood::Db` cleanly.
    pub fn close(self) {
        self.shutdown_workers();
        drop(self);
    }

    /// Cached highest sequence known to have fallen behind `hardwood`'s retained journal.
    #[must_use]
    pub fn known_trimmed_through(&self) -> Option<Seq> {
        self.known_trimmed_through.get()
    }

    pub(crate) fn record_trimmed_through(&self, seq: Seq) {
        let next = match self.known_trimmed_through.get() {
            Some(cur) => cur.max(seq),
            None => seq,
        };
        self.known_trimmed_through.set(Some(next));
    }

    /// Subscribes a listener invoked whenever an external (non-local, non-maintenance) commit is
    /// discovered (`api-decisions.md` §15 `admin.onFoundElsewhere`). Lazily spawns the cancellable
    /// wake thread if not yet started.
    pub fn on_found_elsewhere(&self, listener: ExternalChangeListener) -> Result<u64, HardwoodError> {
        if self.closed.get() {
            return Err(HardwoodError::Closed);
        }
        self.wake_pump.borrow_mut().subscribe(self.dir.clone(), listener)
    }

    /// Unsubscribes a listener previously registered via [`Self::on_found_elsewhere`].
    pub fn off_found_elsewhere(&self, id: u64) -> bool {
        self.wake_pump.borrow().unsubscribe(id)
    }

    /// Synchronously polls for external commits since the last observation, firing registered
    /// `on_found_elsewhere` listeners outside locks and without holding any `RefCell` borrow.
    pub fn poll_external_changes(&self) -> Result<ExternalPollOutcome, HardwoodError> {
        self.check_not_reentrant()?;
        let shared = self.wake_pump.borrow().shared_handle();
        poll_shared(&shared, self)
    }

    /// Polls and returns `true` iff any external (non-local, non-maintenance) commit landed since
    /// the previous `changed_elsewhere()` call (`api-decisions.md` §15 `admin.changedElsewhere`).
    pub fn changed_elsewhere(&self) -> Result<bool, HardwoodError> {
        self.check_not_reentrant()?;
        let shared = self.wake_pump.borrow().shared_handle();
        changed_elsewhere_shared(&shared, self)
    }

    pub(crate) fn wake_shared_handle(&self) -> elmdb_storage::locks::sync::Arc<crate::wake::WakeShared> {
        self.wake_pump.borrow().shared_handle()
    }

    /// Blocking Rust durability wait: waits until `seq` is `Durable` or `Lost` and returns the
    /// observed state. (Kept in Rust for CLI/tests/internal callers; JS callers use the async
    /// durability worker via `wait_durable_async` / `admin.waitDurable`.)
    pub fn wait_durable(&self, seq: Seq) -> Result<Durability, HardwoodError> {
        self.check_not_reentrant()?;
        if seq == Seq::NONE {
            return Ok(Durability::Durable);
        }
        // Snapshot `committed()` BEFORE calling `wait_durable` so a concurrent same-epoch commit
        // landing after a no-op sync can never be mistaken for an already-committed `pending_epoch`
        // sequence.
        let pre_head = self.db.committed();
        let res = self.db.wait_durable(seq)?;
        if res == Durability::NotYet && seq.epoch() == pre_head.epoch() && seq.place() <= pre_head.place() {
            // TODO(hardwood-82f2845): After reopen (`Hold::recovered`), `pending_epoch` is not
            // flushed until the first write of the new epoch, while `Hold::durable` requires
            // `held.epoch() >= self.epoch` or a committed `\0epochs` row for the new epoch.
            // Run one confirming `wait_durable(seq)` so an `Expired` on iteration 3 of the first
            // call could not have skipped `Hold::sync()`, and require `committed() == pre_head`
            // (proving no concurrent commit or epoch transition raced in).
            let res2 = self.db.wait_durable(seq)?;
            if res2 != Durability::NotYet {
                return Ok(res2);
            }
            if self.db.committed() == pre_head {
                return Ok(Durability::Durable);
            }
        }
        Ok(res)
    }

    /// Waits until `seq` is durable, failing with [`HardwoodError::DurabilityLost`] if lost or
    /// [`HardwoodError::DurabilityNotYet`] if durability wait returned `NotYet`.
    pub fn wait_durable_strict(&self, seq: Seq) -> Result<(), HardwoodError> {
        match self.wait_durable(seq)? {
            Durability::Durable => Ok(()),
            Durability::Lost => Err(HardwoodError::DurabilityLost { seq }),
            Durability::NotYet => Err(HardwoodError::DurabilityNotYet { seq }),
        }
    }

    /// Newest committed `Seq` published to the database (`O(1)`).
    ///
    /// Guarded against re-entrancy inside an active write closure on the same directory.
    pub fn committed(&self) -> Result<Seq, HardwoodError> {
        self.check_not_reentrant()?;
        Ok(self.db.committed())
    }

    /// Returns every `(Seq, Ranges)` published after `after`, or `None` if `after` predates the journal.
    pub fn changes(&self, after: Seq) -> Result<Option<Vec<(Seq, Ranges)>>, HardwoodError> {
        self.check_not_reentrant()?;
        Ok(self.db.changes(after)?)
    }

    /// Blocks until `committed() != after` (published by any process) and returns the current head `Seq`.
    ///
    /// Note: if crash recovery rolled back `after`, the returned `Seq` may be `< after`; callers
    /// must update their cursor to the returned `Seq` rather than looping with the rolled-back `after`.
    pub fn wait_for_commit(&self, after: Seq) -> Result<Seq, HardwoodError> {
        self.check_not_reentrant()?;
        Ok(self.db.wait_for_commit(after)?)
    }

    /// Returns the last background checkpoint failure, if any (`None` once a subsequent checkpoint succeeds).
    #[must_use]
    pub fn checkpoint_failed(&self) -> Option<HardwoodError> {
        self.db.checkpoint_failed().map(HardwoodError::from)
    }

    /// Begins staging a large value outside the writer lock for later atomic linking via `Tx::link`.
    pub fn stage(&self, len: u64) -> Result<Staged, HardwoodError> {
        self.check_not_reentrant()?;
        Ok(self.db.stage(len)?)
    }

    /// Begins bulk-loading a tree outside the writer lock for later atomic planting via `Tx::plant`.
    pub fn load(&self) -> Result<Loading, HardwoodError> {
        self.check_not_reentrant()?;
        Ok(self.db.load())
    }
}

/// Helper to bridge `E: From<HardwoodError>` into `hardwood`'s `E: From<hardwood::Error>` bound.
struct DoorErrAdapter<E>(E);

impl<E: From<HardwoodError>> From<hardwood::Error> for DoorErrAdapter<E> {
    fn from(err: hardwood::Error) -> Self {
        Self(E::from(HardwoodError::from(err)))
    }
}

/// Returns the exact `Seq` that the currently open write transaction `tx` will receive on commit.
///
/// Handles both same-epoch commits (`reads_from.next()`) and epoch transitions (fresh DB -> epoch
/// 1, or first commit after reopen/recovery -> `Seq::new(E, 1)`) cleanly on `hardwood` `82f2845`.
///
/// TODO(hardwood-stage-5): replace with native `tx.seq()` once `spankyed/hardwood#202` lands.
pub fn tx_commit_seq(tx: &mut Tx<'_>) -> Result<Seq, HardwoodError> {
    let base = tx.reads_from()?;
    // Fast path (steady-state same-epoch commit): `cand == write.seq` iff `holds(cand)` is true
    // and `holds(cand.next())` is false.
    if base != Seq::NONE
        && let Some(cand) = base.next()
        && tx.holds(cand)?
    {
        let exact = match cand.next() {
            Some(after) => !tx.holds(after)?,
            None => true,
        };
        if exact {
            return Ok(cand);
        }
    }
    // New-epoch fast path: verify both `holds(Seq(e, 1))` and `!holds(Seq(e, 2))` so we never
    // return `(e, 1)` if the epoch's first user write starts at `place > 1`.
    for delta in 1..=64u32 {
        let Some(epoch) = base.epoch().checked_add(delta) else {
            break;
        };
        let cand = Seq::new(epoch, 1);
        if tx.holds(cand)? {
            if !tx.holds(Seq::new(epoch, 2))? {
                return Ok(cand);
            }
            break;
        }
    }
    // General O(1) fallback for arbitrarily many empty sessions (>64) or `place > 1`: probe
    // `tx.made()` inside a rolled-back `Tx::unit` savepoint without mutating committed state.
    const PROBE_TREE: &[u8] = b"\x7f__elmdb_tx_seq_probe__";
    enum ProbeResult {
        Found(Seq),
        Err(HardwoodError),
    }
    impl From<hardwood::Error> for ProbeResult {
        fn from(e: hardwood::Error) -> Self {
            Self::Err(HardwoodError::from(e))
        }
    }
    match tx.unit(|probe| {
        let _ = probe.drop_tree(PROBE_TREE)?;
        probe.put(PROBE_TREE, b"", b"")?;
        match probe.made(PROBE_TREE)? {
            Some(seq) => Err::<(), ProbeResult>(ProbeResult::Found(seq)),
            None => Err(ProbeResult::Err(HardwoodError::Corrupted(
                "failed to determine open write transaction commit sequence".to_owned(),
            ))),
        }
    }) {
        Err(ProbeResult::Found(seq)) => Ok(seq),
        Err(ProbeResult::Err(err)) => Err(err),
        Ok(()) => unreachable!("probe closure always returns Err to roll back savepoint"),
    }
}

/// Verifies that the active write transaction's `reads_from()` and commit sequence stay within
/// the JavaScript safe-integer epoch bound (`epoch < 2^21`) before any mutation is written.
fn check_tx_seq_in_js_safe_range(tx: &mut Tx<'_>) -> Result<(Seq, Seq), HardwoodError> {
    let base = tx.reads_from()?;
    let _ = seq_to_js_safe(base)?;
    let next = tx_commit_seq(tx)?;
    let _ = seq_to_js_safe(next)?;
    Ok((base, next))
}

/// Reads `meta["replacement_epoch"]` from a `Snap` (`0` when absent).
pub(crate) fn read_replacement_epoch_snap(snap: &mut Snap<'_>) -> Result<u64, HardwoodError> {
    match snap.get(TREE_META, META_REPLACEMENT_EPOCH)? {
        Some(bytes) => decode_meta_u64(&bytes, "replacement_epoch"),
        None => Ok(0),
    }
}

/// Reads `meta["replacement_epoch"]` from an open `Tx` (`0` when absent).
pub(crate) fn read_replacement_epoch_tx(tx: &mut Tx<'_>) -> Result<u64, HardwoodError> {
    match tx.get(TREE_META, META_REPLACEMENT_EPOCH)? {
        Some(bytes) => decode_meta_u64(&bytes, "replacement_epoch"),
        None => Ok(0),
    }
}
