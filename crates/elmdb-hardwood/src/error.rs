//! Error taxonomy for `elmdb-hardwood` and conversion to `elmdb_storage::StorageError`.

use elmdb_storage::StorageError;
use hardwood::Seq;
use thiserror::Error;

/// Errors returned by `HardwoodStore` operations.
///
/// Upper v3 layers should match [`HardwoodError`] directly to preserve the full `UNREADABLE_CODES`
/// (`WrongFormat`, `NotADatabase`, `Corrupted`), `DataReplaced`, and `CursorMoved` distinctions;
/// `From<HardwoodError> for StorageError` is a transitional adapter for v2-era crates.
#[derive(Debug, Error)]
pub enum HardwoodError {
    /// Another handle or process replaced/cleared/reset the database (`api-decisions.md` §16).
    #[error("database was replaced elsewhere (known_epoch={known_epoch}, current_epoch={current_epoch})")]
    DataReplaced { known_epoch: u64, current_epoch: u64 },

    /// A feed consumer cursor moved concurrently or was rolled back by recovery (`api-decisions.md` §14).
    #[error("projection cursor moved concurrently")]
    CursorMoved,

    /// A cursor advance targeted a commit sequence not present in hardwood's history (`api-decisions.md` §14).
    #[error("commit {seq:?} is not in retained history")]
    NotInHistory { seq: Seq },

    /// Caller attempted to address a `0x00`-prefixed tree reserved by `hardwood`.
    #[error("tree name begins with reserved 0x00 byte")]
    ReservedTreeName,

    /// Directory contains a database in an incompatible format (such as legacy v2 LMDB `data.mdb`
    /// or an unsupported hardwood format version).
    #[error("incompatible database storage format: {0}")]
    WrongFormat(String),

    /// Target file or directory is not a valid `hardwood` database.
    #[error("not a hardwood database: {0}")]
    NotADatabase(String),

    /// Storage metadata, checksum, journal, or page integrity check failed (fatal).
    #[error("database corruption detected: {0}")]
    Corrupted(String),

    /// Session was poisoned by a failed sync or unrecoverable kernel error (fatal).
    #[error("hardwood session is poisoned: {0}")]
    Poisoned(String),

    /// Durability wait observed `Durability::Lost` for a committed sequence (fatal).
    #[error("commit {seq:?} durability was lost")]
    DurabilityLost { seq: Seq },

    /// Durability wait exhausted retries while commit was still `Durability::NotYet` (not confirmed lost).
    #[error("commit {seq:?} is not yet durable")]
    DurabilityNotYet { seq: Seq },

    /// Commit outcome is unknown after an I/O or sync failure (fatal).
    #[error("commit durability outcome is unknown: {0}")]
    DurabilityUnknown(String),

    /// Underlying filesystem reported no space left on device.
    #[error("storage full: {0}")]
    StorageFull(String),

    /// Key or value exceeded hardwood's maximum allowed size.
    #[error("value or operation exceeds hardwood size limit: {0}")]
    ValueTooLarge(String),

    /// Snapshot expired after another process recovered a session (retryable).
    #[error("hardwood snapshot expired: {0}")]
    SnapshotExpired(String),

    /// Staged value byte count disagreed with declared length.
    #[error("staged value length mismatch (staged={staged}, written={written})")]
    LengthMismatch { staged: u64, written: u64 },

    /// Caller passed an invalid argument (empty tree name, malformed subtable, re-entrant call, etc.).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Sequence epoch reached or exceeded `2^21` (`MAX_JS_SAFE_EPOCH + 1`), where packed
    /// `(epoch << 32) | place` would exceed JavaScript `Number.MAX_SAFE_INTEGER` (`2^53 - 1`).
    #[error("sequence epoch {epoch} exceeds JavaScript safe-integer bound (max epoch 2097151)")]
    SequenceRangeExceeded { epoch: u32 },

    /// Database handle was closed before the operation or durability wait completed.
    #[error("hardwood store handle is closed")]
    Closed,

    /// Underlying OS I/O error (preserves OS errno and message when originating from `std::fs`).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Non-corrupt operational `hardwood` door error not yet broken into stage-5 typed variants.
    #[error("hardwood door error: {0}")]
    Door(hardwood::Error),
}

impl HardwoodError {
    /// Returns `true` when this error indicates corruption, poisoned durability, or lost commits.
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::Corrupted(_) | Self::Poisoned(_) | Self::DurabilityLost { .. } | Self::DurabilityUnknown(_)
        )
    }
}

/// Pre-stage-5 classification bridge for `hardwood::Error::{Kernel, Tree}` until `hardwood` exposes
/// matchable `#[non_exhaustive]` door error variants (`docs/v3/seam.md` §4.1 Ask 6).
///
/// Fails closed: any unrecognized `Kernel` or `Tree` error maps to [`HardwoodError::Corrupted`]
/// rather than silently becoming a non-fatal `InvalidState`.
fn classify_kernel_or_tree_error(err: hardwood::Error) -> HardwoodError {
    let dbg = format!("{err:?}");
    let display = err.to_string();

    if dbg.contains("UnknownVersion(") {
        return HardwoodError::WrongFormat(display);
    }
    if dbg.contains("NotADataFile") {
        return HardwoodError::NotADatabase(display);
    }
    if dbg.contains("Store(Poisoned)") {
        return HardwoodError::Corrupted(display);
    }
    if dbg.contains("Poisoned") {
        return HardwoodError::Poisoned(display);
    }
    if dbg.contains("Unknown") && !dbg.contains("UnknownVersion") {
        return HardwoodError::DurabilityUnknown(display);
    }
    if dbg.contains("Full") {
        return HardwoodError::StorageFull(display);
    }
    if dbg.contains("TooLarge") {
        return HardwoodError::ValueTooLarge(display);
    }
    if dbg.contains("Expired") {
        return HardwoodError::SnapshotExpired(display);
    }
    if dbg.contains("OutOfOrder") {
        return HardwoodError::InvalidArgument(display);
    }
    if let Some(rest) = dbg.split("System(Io(").nth(1) {
        if let Some(code_str) = rest.split(')').next()
            && let Ok(code) = code_str.trim().parse::<i32>()
            && code > 0
        {
            return HardwoodError::Io(std::io::Error::from_raw_os_error(code));
        }
        return HardwoodError::Io(std::io::Error::other(display));
    }
    // Explicitly allowlisted non-corrupt operational door states.
    if dbg.contains("TreeThere")
        || dbg.contains("NoSuchTree")
        || dbg.contains("NoLease")
        || dbg.contains("NotLeased")
        || dbg.contains("TooDeep")
        || dbg.contains("ValueLacksField")
    {
        return HardwoodError::Door(err);
    }
    // Fail closed for all corruption / checksum / journal / page / unrecognized kernel/tree faults.
    HardwoodError::Corrupted(display)
}

impl From<hardwood::Error> for HardwoodError {
    fn from(err: hardwood::Error) -> Self {
        match err {
            hardwood::Error::Reserved => Self::ReservedTreeName,
            hardwood::Error::CursorMoved => Self::CursorMoved,
            hardwood::Error::NotInHistory { seq } => Self::NotInHistory { seq },
            hardwood::Error::Io(kind) => Self::Io(std::io::Error::from(kind)),
            hardwood::Error::Length { staged, written } => Self::LengthMismatch { staged, written },
            other @ (hardwood::Error::Kernel(_) | hardwood::Error::Tree(_)) => classify_kernel_or_tree_error(other),
        }
    }
}

impl From<HardwoodError> for StorageError {
    fn from(err: HardwoodError) -> Self {
        match err {
            HardwoodError::Corrupted(msg) => StorageError::Corrupted(msg),
            HardwoodError::WrongFormat(msg) => StorageError::WrongFormat(msg),
            HardwoodError::NotADatabase(msg) => StorageError::NotADatabase(msg),
            HardwoodError::Poisoned(msg) => StorageError::Poisoned(msg),
            HardwoodError::DurabilityLost { seq } => {
                StorageError::DurabilityFailed(format!("commit {seq:?} durability was lost"))
            }
            HardwoodError::DurabilityUnknown(msg) => StorageError::DurabilityFailed(msg),
            HardwoodError::DurabilityNotYet { seq } => {
                StorageError::DurabilityFailed(format!("commit {seq:?} is not yet durable"))
            }
            HardwoodError::StorageFull(msg) => {
                StorageError::Io(std::io::Error::new(std::io::ErrorKind::StorageFull, msg))
            }
            HardwoodError::ValueTooLarge(_) => StorageError::BadValSize { len: 0 },
            HardwoodError::SnapshotExpired(msg) => StorageError::InvalidState(format!("SNAPSHOT_EXPIRED: {msg}")),
            HardwoodError::Io(io_err) => StorageError::Io(io_err),
            HardwoodError::DataReplaced { known_epoch, current_epoch } => StorageError::DataReplaced(format!(
                "database was replaced elsewhere (known_epoch={known_epoch}, current_epoch={current_epoch})"
            )),
            HardwoodError::CursorMoved => StorageError::CursorMoved("projection cursor moved concurrently".to_owned()),
            HardwoodError::NotInHistory { seq } => {
                StorageError::CursorMoved(format!("commit {seq:?} is not in retained history"))
            }
            HardwoodError::ReservedTreeName => StorageError::InvalidState("reserved 0x00 tree name".to_owned()),
            HardwoodError::LengthMismatch { staged, written } => {
                StorageError::InvalidState(format!("staged value length mismatch (staged={staged}, written={written})"))
            }
            HardwoodError::InvalidArgument(msg) => StorageError::InvalidState(msg),
            HardwoodError::SequenceRangeExceeded { epoch } => StorageError::ResourceLimit(format!(
                "sequence epoch {epoch} exceeds JavaScript Number.MAX_SAFE_INTEGER bound"
            )),
            HardwoodError::Closed => StorageError::Closed,
            HardwoodError::Door(door_err) => StorageError::InvalidState(door_err.to_string()),
        }
    }
}
