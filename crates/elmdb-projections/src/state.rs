//! Watermark-bounded `BuildState`, `IndexStatus`, `CheckReport`, `ProjectionStats`,
//! and an in-memory single-sub-DB `KvRead`/`KvWrite` scratchpad used by `check()` to prove
//! exact `derived == rebuild(primary)` equivalence via the single authoritative projection code.

use std::borrow::Cow;
use std::collections::BTreeMap;

use elmdb_engine::{EntityKey, IndexId, SystemDbs};
pub use elmdb_storage::KvMut;
use elmdb_storage::{DbFlags, KvBytes, KvCursor, KvEntry, KvRead, StorageError, SubDbHandle};
use elmdb_wire::{ElmdbError, ErrorCode, Result};
use serde::{Deserialize, Serialize};

const IDX_STATE_PREFIX: &[u8] = b"idx_state:";

/// Default chunk size for watermark-bounded background index builds.
pub const DEFAULT_BUILD_CHUNK: usize = 1000;

/// Watermark-bounded lifecycle state of a single projection, persisted in `meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildState {
    /// Background build is walking `(built_up_to, high_water]` in chunks.
    /// Foreground writes apply ONLY for `key <= built_up_to || key > high_water` (zero double-work!).
    Building { built_up_to: EntityKey, high_water: EntityKey },
    /// Index requires a clean ping-pong rebuild (e.g., ICU collator/CLDR version stamp change).
    /// Queries fall back to primary scan and foreground writes skip this index until rebuild swaps it in.
    Rebuilding { built_up_to: EntityKey, high_water: EntityKey },
    /// Projection is fully caught up and maintained synchronously on every commit.
    Ready,
    /// Build encountered repeated non-deterministic failures and was paused to avoid wedging maintenance.
    Degraded { code: ErrorCode, message: String },
    /// Build encountered a fatal constraint violation (e.g., `UniqueViolation` on existing data).
    Failed { code: ErrorCode, message: String },
}

impl BuildState {
    /// Returns `true` iff a foreground write to `key` must be applied immediately to this index.
    #[inline]
    pub fn should_apply_foreground(&self, key: EntityKey) -> bool {
        match *self {
            Self::Ready => true,
            Self::Building { built_up_to, high_water } => key <= built_up_to || key > high_water,
            Self::Rebuilding { .. } | Self::Degraded { .. } | Self::Failed { .. } => false,
        }
    }

    #[inline]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Public status snapshot of one index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStatus {
    pub index_id: IndexId,
    pub name: String,
    pub slot: u16,
    pub state: BuildState,
}

/// Storage statistics for one projection sub-DB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionStats {
    pub index_id: IndexId,
    pub name: String,
    pub slot: u16,
    pub entry_count: u64,
    pub key_bytes: u64,
    pub value_bytes: u64,
}

/// A single discrepancy detected by `ProjectionRegistry::check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMismatch {
    pub index_id: IndexId,
    pub index_name: String,
    pub detail: String,
}

/// Result of verifying `derived == rebuild(primary)` across one or all indexes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub checked_indexes: usize,
    pub mismatches: Vec<IndexMismatch>,
}

impl CheckReport {
    pub fn is_ok(&self) -> bool {
        self.mismatches.is_empty()
    }
}

pub fn idx_state_key(id: IndexId) -> [u8; 14] {
    let mut k = [0u8; 14];
    k[0..10].copy_from_slice(IDX_STATE_PREFIX);
    k[10..14].copy_from_slice(&id.0.to_be_bytes());
    k
}

pub fn read_build_state<R: KvRead>(txn: &R, dbs: &SystemDbs, id: IndexId) -> Result<Option<BuildState>> {
    let Some(raw) = txn.get(dbs.meta, &idx_state_key(id))? else {
        return Ok(None);
    };
    let state: BuildState =
        serde_json::from_slice(&raw).map_err(|e| ElmdbError::new(ErrorCode::Corrupted, e.to_string()))?;
    Ok(Some(state))
}

pub fn write_build_state<W: KvMut>(txn: &mut W, dbs: &SystemDbs, id: IndexId, state: &BuildState) -> Result<()> {
    let encoded = serde_json::to_vec(state).map_err(|e| ElmdbError::new(ErrorCode::Internal, e.to_string()))?;
    txn.put(dbs.meta, &idx_state_key(id), &encoded)?;
    Ok(())
}

pub fn delete_build_state<W: KvMut>(txn: &mut W, dbs: &SystemDbs, id: IndexId) -> Result<()> {
    let _ = txn.del(dbs.meta, &idx_state_key(id))?;
    Ok(())
}

pub fn list_persisted_state_ids<R: KvRead>(txn: &R, dbs: &SystemDbs) -> Result<Vec<IndexId>> {
    let mut cur = txn.cursor(dbs.meta)?;
    let mut out = Vec::new();
    let mut step = cur.seek_ge(IDX_STATE_PREFIX)?;
    while let Some((k, _)) = step {
        if !k.starts_with(IDX_STATE_PREFIX) || k.len() != 14 {
            break;
        }
        let id = u32::from_be_bytes(k[10..14].try_into().expect("4"));
        out.push(IndexId(id));
        step = cur.next()?;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// In-memory single-sub-DB overlay (`MemCheckTxn`) for exact `check()` diffing
// ---------------------------------------------------------------------------

/// Read-write overlay redirecting writes for `target_db` into an in-memory `BTreeMap` while
/// forwarding reads for all other sub-DBs (e.g., `entities`, `blobs`) to the live RO snapshot.
/// Allows `check()` to execute the EXACT same projection `apply_delta` logic without mutating disk!
pub(crate) struct MemCheckTxn<'a, R: KvRead> {
    backing: &'a R,
    target_db: SubDbHandle,
    map: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl<'a, R: KvRead> MemCheckTxn<'a, R> {
    pub fn new(backing: &'a R, target_db: SubDbHandle) -> Self {
        Self { backing, target_db, map: BTreeMap::new() }
    }

    pub fn into_map(self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.map
    }
}

pub(crate) struct MemCheckCursor<'txn> {
    entries: Vec<(&'txn [u8], &'txn [u8])>,
    pos: Option<usize>,
}

impl<'txn> KvCursor<'txn> for MemCheckCursor<'txn> {
    fn first(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        if self.entries.is_empty() {
            self.pos = None;
            Ok(None)
        } else {
            self.pos = Some(0);
            let (k, v) = self.entries[0];
            Ok(Some((Cow::Borrowed(k), Cow::Borrowed(v))))
        }
    }

    fn last(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        if self.entries.is_empty() {
            self.pos = None;
            Ok(None)
        } else {
            let last = self.entries.len() - 1;
            self.pos = Some(last);
            let (k, v) = self.entries[last];
            Ok(Some((Cow::Borrowed(k), Cow::Borrowed(v))))
        }
    }

    fn seek_ge(&mut self, key: &[u8]) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        let idx = self.entries.partition_point(|(k, _)| *k < key);
        if idx < self.entries.len() {
            self.pos = Some(idx);
            let (k, v) = self.entries[idx];
            Ok(Some((Cow::Borrowed(k), Cow::Borrowed(v))))
        } else {
            self.pos = None;
            Ok(None)
        }
    }

    fn seek_exact(&mut self, key: &[u8]) -> std::result::Result<Option<KvBytes<'txn>>, StorageError> {
        match self.entries.binary_search_by_key(&key, |(k, _)| *k) {
            Ok(idx) => {
                self.pos = Some(idx);
                Ok(Some(Cow::Borrowed(self.entries[idx].1)))
            }
            Err(_) => {
                self.pos = None;
                Ok(None)
            }
        }
    }

    fn next(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        let Some(p) = self.pos else { return Ok(None) };
        let next = p + 1;
        if next < self.entries.len() {
            self.pos = Some(next);
            let (k, v) = self.entries[next];
            Ok(Some((Cow::Borrowed(k), Cow::Borrowed(v))))
        } else {
            self.pos = None;
            Ok(None)
        }
    }

    fn prev(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        let Some(p) = self.pos else { return Ok(None) };
        if p > 0 {
            let prev = p - 1;
            self.pos = Some(prev);
            let (k, v) = self.entries[prev];
            Ok(Some((Cow::Borrowed(k), Cow::Borrowed(v))))
        } else {
            self.pos = None;
            Ok(None)
        }
    }
}

pub(crate) enum OverlayCursor<'txn, C> {
    Mem(MemCheckCursor<'txn>),
    Backing(C),
}

impl<'txn, C: KvCursor<'txn>> KvCursor<'txn> for OverlayCursor<'txn, C> {
    fn first(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Mem(c) => c.first(),
            Self::Backing(c) => c.first(),
        }
    }

    fn last(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Mem(c) => c.last(),
            Self::Backing(c) => c.last(),
        }
    }

    fn seek_ge(&mut self, key: &[u8]) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Mem(c) => c.seek_ge(key),
            Self::Backing(c) => c.seek_ge(key),
        }
    }

    fn seek_exact(&mut self, key: &[u8]) -> std::result::Result<Option<KvBytes<'txn>>, StorageError> {
        match self {
            Self::Mem(c) => c.seek_exact(key),
            Self::Backing(c) => c.seek_exact(key),
        }
    }

    fn next(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Mem(c) => c.next(),
            Self::Backing(c) => c.next(),
        }
    }

    fn prev(&mut self) -> std::result::Result<Option<KvEntry<'txn>>, StorageError> {
        match self {
            Self::Mem(c) => c.prev(),
            Self::Backing(c) => c.prev(),
        }
    }
}

impl<'a, R: KvRead> KvRead for MemCheckTxn<'a, R> {
    type Cursor<'txn>
        = OverlayCursor<'txn, R::Cursor<'txn>>
    where
        Self: 'txn;

    fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
        if db == self.target_db {
            Ok(self.map.get(key).map(|v| Cow::Borrowed(v.as_slice())))
        } else {
            self.backing.get(db, key)
        }
    }

    fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
        if db == self.target_db {
            let entries: Vec<(&[u8], &[u8])> = self.map.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
            Ok(OverlayCursor::Mem(MemCheckCursor { entries, pos: None }))
        } else {
            Ok(OverlayCursor::Backing(self.backing.cursor(db)?))
        }
    }

    fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
        if db == self.target_db { Ok(self.map.len() as u64) } else { self.backing.entries(db) }
    }

    fn count_in(
        &self,
        db: SubDbHandle,
        start: std::ops::Bound<&[u8]>,
        end: std::ops::Bound<&[u8]>,
    ) -> std::result::Result<Option<u64>, StorageError> {
        if db == self.target_db { Ok(None) } else { self.backing.count_in(db, start, end) }
    }

    fn rank(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<u64>, StorageError> {
        if db == self.target_db { Ok(None) } else { self.backing.rank(db, key) }
    }

    fn select(&self, db: SubDbHandle, n: u64) -> std::result::Result<Option<Option<KvEntry<'_>>>, StorageError> {
        if db == self.target_db { Ok(None) } else { self.backing.select(db, n) }
    }

    fn is_integer_key(&self, db: SubDbHandle) -> std::result::Result<bool, StorageError> {
        if db == self.target_db { Ok(false) } else { self.backing.is_integer_key(db) }
    }

    fn txnid(&self) -> u64 {
        self.backing.txnid()
    }

    fn open_subdb_existing(
        &self,
        name: &str,
        flags: DbFlags,
    ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
        self.backing.open_subdb_existing(name, flags)
    }
}

impl<'a, R: KvRead> KvMut for MemCheckTxn<'a, R> {
    fn open_subdb(&mut self, _name: &str, _flags: DbFlags) -> std::result::Result<SubDbHandle, StorageError> {
        Ok(self.target_db)
    }

    fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<(), StorageError> {
        debug_assert_eq!(db, self.target_db);
        self.map.insert(key.to_vec(), val.to_vec());
        Ok(())
    }

    fn put_no_overwrite(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<bool, StorageError> {
        debug_assert_eq!(db, self.target_db);
        if self.map.contains_key(key) {
            return Ok(false);
        }
        self.map.insert(key.to_vec(), val.to_vec());
        Ok(true)
    }

    fn del(&mut self, db: SubDbHandle, key: &[u8]) -> std::result::Result<bool, StorageError> {
        debug_assert_eq!(db, self.target_db);
        Ok(self.map.remove(key).is_some())
    }

    fn truncate(&mut self, db: SubDbHandle) -> std::result::Result<(), StorageError> {
        debug_assert_eq!(db, self.target_db);
        self.map.clear();
        Ok(())
    }
}

/// Compares a live sub-DB cursor byte-for-byte against an expected rebuilt `BTreeMap` using
/// constant-memory streaming merge-compare (never materializes the actual sub-DB into RAM!).
pub(crate) fn diff_subdb_against_expected<R: KvRead>(
    txn: &R,
    db: Option<SubDbHandle>,
    expected: &BTreeMap<Vec<u8>, Vec<u8>>,
    index_id: IndexId,
    index_name: &str,
    max_mismatches: usize,
) -> Result<Vec<IndexMismatch>> {
    let mut mismatches = Vec::new();
    let mut cur_opt = match db {
        Some(handle) => Some(txn.cursor(handle)?),
        None => None,
    };
    let mut act_cur = match cur_opt.as_mut() {
        Some(cur) => cur.first()?,
        None => None,
    };
    let mut exp_iter = expected.iter().peekable();

    while mismatches.len() < max_mismatches {
        match (exp_iter.peek().copied(), act_cur.as_ref()) {
            (None, None) => break,
            (Some((ek, _)), None) => {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: format!(
                        "missing derived key (len={}, tag=0x{:02x})",
                        ek.len(),
                        ek.first().copied().unwrap_or(0)
                    ),
                });
                exp_iter.next();
            }
            (None, Some((ak, _))) => {
                mismatches.push(IndexMismatch {
                    index_id,
                    index_name: index_name.to_owned(),
                    detail: format!(
                        "unexpected extra derived key (len={}, tag=0x{:02x})",
                        ak.len(),
                        ak.first().copied().unwrap_or(0)
                    ),
                });
                act_cur = match cur_opt.as_mut() {
                    Some(cur) => cur.next()?,
                    None => None,
                };
            }
            (Some((ek, ev)), Some((ak, av))) => match ek.as_slice().cmp(ak.as_ref()) {
                std::cmp::Ordering::Equal => {
                    if ev.as_slice() != av.as_ref() {
                        mismatches.push(IndexMismatch {
                            index_id,
                            index_name: index_name.to_owned(),
                            detail: format!(
                                "value mismatch on key (tag=0x{:02x}, expected {}B, actual {}B)",
                                ek.first().copied().unwrap_or(0),
                                ev.len(),
                                av.len()
                            ),
                        });
                    }
                    exp_iter.next();
                    act_cur = match cur_opt.as_mut() {
                        Some(cur) => cur.next()?,
                        None => None,
                    };
                }
                std::cmp::Ordering::Less => {
                    mismatches.push(IndexMismatch {
                        index_id,
                        index_name: index_name.to_owned(),
                        detail: format!(
                            "missing derived key (len={}, tag=0x{:02x})",
                            ek.len(),
                            ek.first().copied().unwrap_or(0)
                        ),
                    });
                    exp_iter.next();
                }
                std::cmp::Ordering::Greater => {
                    mismatches.push(IndexMismatch {
                        index_id,
                        index_name: index_name.to_owned(),
                        detail: format!(
                            "unexpected extra derived key (len={}, tag=0x{:02x})",
                            ak.len(),
                            ak.first().copied().unwrap_or(0)
                        ),
                    });
                    act_cur = match cur_opt.as_mut() {
                        Some(cur) => cur.next()?,
                        None => None,
                    };
                }
            },
        }
    }
    Ok(mismatches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use elmdb_storage::{DbFlags, KvBytes, KvCursor, KvEntry, KvRead};
    use std::borrow::Cow;

    struct DummyCursor;
    impl<'a> KvCursor<'a> for DummyCursor {
        fn first(&mut self) -> std::result::Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn last(&mut self) -> std::result::Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn seek_ge(&mut self, _key: &[u8]) -> std::result::Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn seek_exact(&mut self, _key: &[u8]) -> std::result::Result<Option<KvBytes<'a>>, StorageError> {
            Ok(None)
        }
        fn next(&mut self) -> std::result::Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
        fn prev(&mut self) -> std::result::Result<Option<KvEntry<'a>>, StorageError> {
            Ok(None)
        }
    }

    struct RankSelectShim;

    impl KvRead for RankSelectShim {
        type Cursor<'c>
            = DummyCursor
        where
            Self: 'c;

        fn get(&self, _db: SubDbHandle, _key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
            Ok(None)
        }
        fn cursor(&self, _db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
            Ok(DummyCursor)
        }
        fn entries(&self, _db: SubDbHandle) -> std::result::Result<u64, StorageError> {
            Ok(0)
        }
        fn rank(&self, _db: SubDbHandle, _key: &[u8]) -> std::result::Result<Option<u64>, StorageError> {
            Ok(Some(2))
        }
        fn select(&self, _db: SubDbHandle, _n: u64) -> std::result::Result<Option<Option<KvEntry<'_>>>, StorageError> {
            Ok(Some(Some((Cow::Borrowed(b"b"), Cow::Borrowed(b"2")))))
        }
        fn txnid(&self) -> u64 {
            1
        }
        fn open_subdb_existing(
            &self,
            _name: &str,
            _flags: DbFlags,
        ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
            Ok(None)
        }
    }

    #[test]
    fn mem_check_txn_rank_and_select_delegate_for_non_target_db() {
        let other_db = SubDbHandle::from_raw(1);
        let target_db = SubDbHandle::from_raw(2);
        let shim = RankSelectShim;
        let mem = MemCheckTxn::new(&shim, target_db);
        assert_eq!(mem.rank(target_db, b"a").unwrap(), None);
        assert!(mem.select(target_db, 0).unwrap().is_none());
        assert_eq!(mem.rank(other_db, b"c").unwrap(), Some(2));
        let sel = mem.select(other_db, 1).unwrap().expect("select supported").expect("row 1");
        assert_eq!(sel.0.as_ref(), b"b");
        assert_eq!(sel.1.as_ref(), b"2");
    }
}
