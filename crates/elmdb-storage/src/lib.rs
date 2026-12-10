#![forbid(unsafe_code)]

//! Core storage abstractions, durability choke point, bounded DBI slot pool,
//! and strict 5-domain lock hierarchy for elmdb v2.
//!
//! This crate has zero LMDB dependency so production code and deterministic
//! simulation (`elmdb-sim`) compile against the exact same traits.

pub mod clock;
pub mod durability;
pub mod error;
pub mod failpoints;
pub mod kv;
pub mod locks;
pub mod slot;
pub mod vfs;

pub use clock::{Clock, SystemClock};
pub use durability::{
    DEFAULT_FREELIST_BACKPRESSURE_MIN_BYTES, DurabilityGate, DurabilityMode, FSYNC_FAILED_MARKER, GatedWriteTxn,
    RecoveryReport, RecoveryStatus, SYNC_FILE_BYTES, SYNC_LOCK_NAME, SYNC_SIDECAR_NAME, SYNC_SLOT_BYTES, SyncSlot,
    UnrecoveredDurabilityGate, read_best_sync_slot,
};
pub use error::StorageError;
pub use kv::{
    CommitReceipt, DbFlags, KvBytes, KvCursor, KvEntry, KvMut, KvRead, KvStore, KvWrite, OwnedKvEntry,
    SEALED_META_BYTES, SealedMeta, SubDbHandle, with_savepoint,
};
pub use locks::{
    DbiPublishGate, LockDomain, LockScopeId, MapGate, MetaLock, MetaRwLock, OrderedArcReadGuard, OrderedReadGuard,
    OrderedWriteGuard, SchemaEpochLock, WriterLock,
};
pub use slot::{MAX_POOLED_SLOTS, SubDbPool, SubDbSlot};
pub use vfs::{BootId, OsVfs, Vfs, VfsLockGuard};
