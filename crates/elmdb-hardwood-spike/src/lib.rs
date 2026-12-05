//! Spike (not to merge): exercises `elmdb` v3's write path directly over `hardwood` `master`
//! (`a1f0d697cf5a65a98872b3222d0536dce3580094`) to verify what works today, stub what
//! `spankyed/hardwood#202` already promises for stage 5, and surface any gaps `#202` does not cover.

use std::ops::{Bound, ControlFlow};
use std::path::Path;
use std::time::{Duration, Instant};

use hardwood::{Commit, Db, Durability, Error as DoorError, Ranges, Row, Seq, Tx};

/// Primary named trees for `elmdb` v3 on `hardwood`.
pub const TREE_META: &[u8] = b"meta";
pub const TREE_ENTITIES: &[u8] = b"entities";
pub const TREE_EXT_ID: &[u8] = b"ext_id";
pub const TREE_FEED: &[u8] = b"feed";
pub const TREE_DERIVED: &[u8] = b"derived";
pub const TREE_INDEX: &[u8] = b"idx/1/main";

/// Encode a `hardwood::Seq` as big-endian 8 bytes so lexicographic B-tree order matches `Seq::cmp`.
///
/// NOTE: `Seq::to_bytes()` is little-endian (`self.0.to_le_bytes()`), which does NOT preserve
/// chronological order as a B-tree key!
#[must_use]
pub fn seq_to_be_bytes(seq: Seq) -> [u8; 8] {
    let raw = ((seq.epoch() as u64) << 32) | (seq.place() as u64);
    raw.to_be_bytes()
}

/// Decode big-endian 8 bytes back into a `hardwood::Seq`.
#[must_use]
pub fn seq_from_be_bytes(bytes: [u8; 8]) -> Seq {
    let raw = u64::from_be_bytes(bytes);
    Seq::new((raw >> 32) as u32, raw as u32)
}

/// Errors surfaced by the `elmdb` v3 write-path prototype.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpikeError {
    WriteConflict { snapshot: Seq, head: Seq },
    CursorMoved,
    NotInHistory(Seq),
    DataReplaced,
    UnsupportedToday(&'static str),
    Door(DoorError),
    User(String),
}

impl From<DoorError> for SpikeError {
    fn from(e: DoorError) -> Self {
        match e {
            DoorError::CursorMoved => Self::CursorMoved,
            DoorError::NotInHistory { seq } => Self::NotInHistory(seq),
            other => Self::Door(other),
        }
    }
}

/// Write receipt returned by `elmdb` v3 commits (`api-decisions.md` §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteReceipt {
    pub seq: Seq,
    pub durable: Durability,
}

/// Compact feed payload written into `TREE_FEED` in the same commit as the change it records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedEntry {
    pub seq: Seq,
    pub summary: Vec<u8>,
}

/// Minimal `elmdb` v3 write-path prototype over `hardwood::Db`.
pub struct V3Store {
    pub db: Db,
    pub feed_cap: u64,
}

impl V3Store {
    pub fn open(dir: impl AsRef<Path>, feed_cap: u64) -> Result<Self, SpikeError> {
        Ok(Self { db: Db::open(dir)?, feed_cap })
    }

    /// 1. Read-to-write unit prototype built from today's `Db::read_tracked` + `Db::changes` + `Db::write`.
    ///
    /// STUBBED (`#202` stage 5):
    /// - Today's `Db::read_tracked` is closure-scoped and releases its snapshot on return, so
    ///   multiple separate read calls cannot share one pinned snapshot across a JS/N-API `transact()`.
    /// - Today's `Db::changes(after)` cannot be called *inside* `Db::write(|tx| ...)` (RefCell panic),
    ///   and `Tx` exposes neither `changes` nor `changed_since`, so conflict checking outside `Db::write`
    ///   has a TOCTOU window until stage 5's door upgrade lands.
    /// - We run the conflict check against `Db::changes(snap_seq)` (falling back to `Snap::changed_since`
    ///   when behind the journal) and then verify inside `Db::write` that `tx.reads_from() == checked_head`
    ///   and `tx.holds(snap_seq)` to close the TOCTOU window in the spike!
    pub fn read_then_maybe_write<R, W>(
        &self,
        read_phase: impl FnOnce(&mut hardwood::Snap<'_>) -> Result<R, SpikeError>,
        decide_write: impl FnOnce(&R) -> Option<Box<dyn FnOnce(&mut Tx<'_>) -> Result<(W, Vec<u8>), SpikeError>>>,
        skip_maintains_on_conflict: bool,
    ) -> Result<(R, Option<(W, WriteReceipt)>), SpikeError> {
        // Phase 1: tracked read WITHOUT acquiring the writer lock.
        let (read_val, snap_seq, tracked) = self.db.read_tracked(read_phase)?;

        // If the unit decides not to write, return immediately without ever touching the writer lock.
        let Some(write_fn) = decide_write(&read_val) else {
            return Ok((read_val, None));
        };

        // Phase 2: conflict check on `(snap_seq, head]` before taking writer, then verify head inside `Db::write`.
        let checked_head = self.check_tracked_conflicts(snap_seq, &tracked, skip_maintains_on_conflict)?;

        let mut write_fn = Some(write_fn);
        let (write_val, commit) = self.db.write(|tx| {
            // If recovery dropped `snap_seq` from history, refuse!
            if snap_seq != Seq::NONE && !tx.holds(snap_seq)? {
                return Err(SpikeError::WriteConflict { snapshot: snap_seq, head: tx.reads_from()? });
            }
            let head = tx.reads_from()?;
            // TOCTOU guard because `Db::changes` / `Snap::changed_since` cannot be called inside `Db::write` today.
            if head != checked_head {
                return Err(SpikeError::WriteConflict { snapshot: snap_seq, head });
            }
            let f = write_fn.take().expect("write closure runs once");
            let (out, feed_summary) = f(tx)?;
            self.write_feed_row_in_tx(tx, &feed_summary)?;
            Ok(out)
        })?;

        let durable = self.db.durable(commit.seq)?;
        Ok((read_val, Some((write_val, WriteReceipt { seq: commit.seq, durable }))))
    }

    fn check_tracked_conflicts(
        &self,
        snap_seq: Seq,
        tracked: &Ranges,
        skip_maintains: bool,
    ) -> Result<Seq, SpikeError> {
        if let Some(changes) = self.db.changes(snap_seq)? {
            let mut head = snap_seq;
            for (seq, changed) in &changes {
                head = *seq;
                if skip_maintains && changed.maintains() {
                    continue;
                }
                if tracked.meets(changed) {
                    return Err(SpikeError::WriteConflict { snapshot: snap_seq, head: *seq });
                }
            }
            // Note: if `changes` was empty, `snap_seq` is still the head at check time.
            Ok(head)
        } else {
            // Behind the journal: fall back to stamps via `Snap::changed_since`.
            let (conflicted, head) = self.db.read(|snap| {
                // GAP: `tracked.of_catalog()` has no `Snap::changed_since` equivalent for catalog names.
                if !tracked.of_catalog().is_empty() {
                    return Ok::<_, SpikeError>(true);
                }
                for (tree, ranges) in tracked.of_trees() {
                    for range in ranges {
                        if snap.changed_since(tree, range, snap_seq)? {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            })?;
            if conflicted {
                return Err(SpikeError::WriteConflict { snapshot: snap_seq, head });
            }
            Ok(head)
        }
    }

    /// 2. Feed tree written in the same commit as the change it records, pruned against `self.feed_cap`.
    ///
    /// NOTE: Because `Tx` does NOT expose the `Seq` being assigned to *this* commit, we have to
    /// guess `tx.reads_from()?.next()`. We explicitly test in `tests/v3_write_path_spike.rs`
    /// whether this guess diverges from `Commit { seq }` across fresh opens, reopens, and epochs!
    pub fn write_feed_row_in_tx(&self, tx: &mut Tx<'_>, payload: &[u8]) -> Result<Seq, SpikeError> {
        let prev = tx.reads_from()?;
        // Best guess available from today's door:
        let guessed_seq = prev.next().unwrap_or_else(|| Seq::new(prev.epoch().saturating_add(1), 1));
        tx.put(TREE_FEED, &seq_to_be_bytes(guessed_seq), payload)?;

        // Prune oldest feed rows in O(log N) using `Tx::count` + `Tx::select` + `Tx::delete_range`.
        if self.feed_cap > 0 {
            let count = tx.count(TREE_FEED)?;
            if count > self.feed_cap {
                let excess = count - self.feed_cap;
                if let Some((cut_key, _)) = tx.select(TREE_FEED, excess)? {
                    let range = (Bound::Unbounded, Bound::Excluded(cut_key));
                    tx.delete_range(TREE_FEED, &range)?;
                }
            }
        }
        Ok(guessed_seq)
    }

    /// Read feed rows strictly after `after` (or all feed rows if `None`).
    pub fn changed_since(&self, after: Option<Seq>, limit: usize) -> Result<(Vec<FeedEntry>, Seq), SpikeError> {
        let range = match after {
            Some(seq) => (Bound::Excluded(seq_to_be_bytes(seq).to_vec()), Bound::Unbounded),
            None => (Bound::Unbounded, Bound::Unbounded),
        };
        let (rows, head) = self.db.read(|snap| snap.scan(TREE_FEED, &range, false, limit))?;
        let mut out = Vec::with_capacity(rows.len());
        for (k, v) in rows {
            let arr: [u8; 8] = k.try_into().map_err(|_| SpikeError::User("corrupt feed key".into()))?;
            out.push(FeedEntry { seq: seq_from_be_bytes(arr), summary: v });
        }
        Ok((out, head))
    }

    /// 3. Cursor delete stub (`#202` stage 5: "A cursor ended. A write that removes a feed cursor.").
    ///
    /// Today's `Tx` only exposes `advance(name, after, seq)` — there is no `delete_cursor(name)`.
    pub fn delete_cursor_stub(&self, _name: &[u8]) -> Result<Commit, SpikeError> {
        Err(SpikeError::UnsupportedToday(
            "Tx::delete_cursor is not in hardwood master @ a1f0d697cf5a (promised in hardwood#202, stage 5)",
        ))
    }

    /// 4. Closure-read adapter stub (`#202` stage 5: "Reads without a copy of each row").
    ///
    /// Today's `Snap::get` / `Snap::scan` allocate `Vec<u8>` / `Vec<Row>`; this stub mimics
    /// the stage-5 closure signature (point + range with early stop & reverse) on top of them
    /// so we can test how `elmdb` consumes it (including chunked resumption & tracked ranges).
    pub fn scan_with_stub<F>(
        snap: &mut hardwood::Snap<'_>,
        tree: &[u8],
        range: &(Bound<Vec<u8>>, Bound<Vec<u8>>),
        reverse: bool,
        batch_size: usize,
        mut visit: F,
    ) -> Result<usize, SpikeError>
    where
        F: FnMut(&[u8], &[u8]) -> Result<ControlFlow<()>, SpikeError>,
    {
        let mut cur_range = range.clone();
        let mut visited = 0usize;
        loop {
            let rows: Vec<Row> = snap.scan(tree, &cur_range, reverse, batch_size)?;
            if rows.is_empty() {
                break;
            }
            let got = rows.len();
            let mut last_key = Vec::new();
            for (k, v) in &rows {
                visited += 1;
                last_key.clear();
                last_key.extend_from_slice(k);
                if matches!(visit(k, v)?, ControlFlow::Break(())) {
                    return Ok(visited);
                }
            }
            if got < batch_size {
                break;
            }
            if reverse {
                cur_range.1 = Bound::Excluded(last_key);
            } else {
                cur_range.0 = Bound::Excluded(last_key);
            }
        }
        Ok(visited)
    }

    /// 5. Bounded wait-for-commit stub (`#202` stage 5: "`wait_for_commit` gets a deadline").
    ///
    /// Today's `Db::wait_for_commit(after)` blocks without a deadline; this stub polls
    /// `Db::committed()` until `deadline` to model what `Database::close()` needs.
    pub fn wait_for_commit_deadline_stub(&self, after: Seq, timeout: Duration) -> Result<Option<Seq>, SpikeError> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = self.db.committed();
            if now > after {
                return Ok(Some(now));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
