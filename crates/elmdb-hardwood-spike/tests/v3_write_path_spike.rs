use std::ops::{Bound, ControlFlow};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use elmdb_hardwood_spike::{
    SpikeError, TREE_DERIVED, TREE_ENTITIES, TREE_INDEX, TREE_META, V3Store, seq_from_be_bytes, seq_to_be_bytes,
};
use hardwood::{Db, Durability, Error as DoorError, Seq};
use tempfile::tempdir;

#[test]
fn spike_1_read_to_write_conflicts_nested_units_refcell_and_stamps() {
    let dir = tempdir().unwrap();
    let store = V3Store::open(dir.path(), 100).unwrap();

    // Seed initial entity `k1`.
    let (_, seed_commit) = store
        .db
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"k1", b"v1")?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    assert_eq!(store.db.committed(), seed_commit.seq);

    // 1a. Read-only unit never bumps `committed()` / never takes writer.
    let (v, receipt) = store
        .read_then_maybe_write::<_, ()>(|snap| Ok(snap.get(TREE_ENTITIES, b"k1")?), |_| None, false)
        .unwrap();
    assert_eq!(v.as_deref(), Some(&b"v1"[..]));
    assert!(receipt.is_none());
    assert_eq!(store.db.committed(), seed_commit.seq);

    // 1b. Absent-key conflict: unit reads absent `k_absent`, another commit inserts `k_absent`,
    //     upgrade must refuse with `WriteConflict`.
    let (absent, snap_seq, tracked_absent) = store
        .db
        .read_tracked(|snap| Ok::<_, SpikeError>(snap.get(TREE_ENTITIES, b"k_absent")?))
        .unwrap();
    assert!(absent.is_none());
    store
        .db
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"k_absent", b"inserted-concurrently")?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let changes = store.db.changes(snap_seq).unwrap().unwrap();
    assert!(
        changes.iter().any(|(_, r)| tracked_absent.meets(r)),
        "absent-key read must conflict with concurrent insert of that key"
    );

    // 1c. Scanned-range gap conflict: unit scans [b"a", b"z"], another commit inserts b"m" inside it.
    let (_, scan_seq, tracked_range) = store
        .db
        .read_tracked(|snap| {
            let r = (Bound::Included(b"a".to_vec()), Bound::Included(b"z".to_vec()));
            Ok::<_, SpikeError>(snap.scan(TREE_ENTITIES, &r, false, 100)?)
        })
        .unwrap();
    store
        .db
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"m", b"gap-insert")?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let changes = store.db.changes(scan_seq).unwrap().unwrap();
    assert!(
        changes.iter().any(|(_, r)| tracked_range.meets(r)),
        "scanned range must conflict with concurrent key insert inside the gap"
    );

    // 1d. Disjoint-key non-conflict: unit reads `k1`, another commit writes `k_other` -> upgrade SUCCEEDS.
    let (_, disjoint_seq, tracked_k1) = store
        .db
        .read_tracked(|snap| Ok::<_, SpikeError>(snap.get(TREE_ENTITIES, b"k1")?))
        .unwrap();
    store
        .db
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"k_other", b"v_other")?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let changes = store.db.changes(disjoint_seq).unwrap().unwrap();
    assert!(
        !changes.iter().any(|(_, r)| tracked_k1.meets(r)),
        "disjoint write must NOT conflict with read of k1"
    );

    // 1e. `Tx::maintains()` commit touching a read range: `Ranges::meets` IS true, while `changed.maintains()` is true!
    let (_, maint_snap, tracked_idx) = store
        .db
        .read_tracked(|snap| Ok::<_, SpikeError>(snap.get(TREE_INDEX, b"entry1")?))
        .unwrap();
    store
        .db
        .write(|tx| {
            tx.maintains()?;
            tx.put(TREE_INDEX, b"entry1", b"folded")?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let changes = store.db.changes(maint_snap).unwrap().unwrap();
    assert_eq!(changes.len(), 1);
    assert!(changes[0].1.maintains(), "maintains() flag propagated into Ranges");
    assert!(
        tracked_idx.meets(&changes[0].1),
        "Ranges::meets returns true even on maintains() commits; upgrade logic must decide whether to ignore maintains()"
    );

    // 1f. Nested `Tx::unit` rollback + caught error leaving zero net mutations:
    //     Does `Db::write` still publish a new commit (advancing `Seq`)?
    let before_empty = store.db.committed();
    let (_, empty_commit) = store
        .db
        .write(|tx| {
            let inner: Result<(), SpikeError> = tx.unit(|tx| {
                tx.put(TREE_ENTITIES, b"rolled_back", b"nope")?;
                Err(SpikeError::User("abort inner".into()))
            });
            assert!(inner.is_err());
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let (rb_val, _) = store.db.read(|s| s.get(TREE_ENTITIES, b"rolled_back")).unwrap();
    assert!(rb_val.is_none(), "nested Tx::unit rolled back cleanly");
    println!(
        "[OBSERVED 1f] empty Db::write (caught nested rollback): before={before_empty:?}, after={:?}, bumped_seq={}",
        empty_commit.seq,
        empty_commit.seq > before_empty
    );

    // 1g. Calling `db.changes(...)` INSIDE `db.write(|tx| ...)` panics with RefCell already borrowed!
    let panic_inside_write = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = store.db.write(|_tx| {
            let _ = store.db.changes(seed_commit.seq)?;
            Ok::<_, SpikeError>(())
        });
    }));
    assert!(
        panic_inside_write.is_err(),
        "expected RefCell borrow panic calling db.changes() inside db.write()"
    );
    println!("[OBSERVED 1g] calling db.changes() inside db.write() panics (RefCell already borrowed)");

    // 1h. `Snap::changed_since` behavior on existing, newly-created, and dropped trees.
    let (_, before_tree_seq) = store.db.read(|s| s.get(b"ephemeral", b"a")).unwrap();
    store
        .db
        .write(|tx| {
            tx.put(b"ephemeral", b"a", b"1")?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let ((created_changed, unchanged_other), _) = store
        .db
        .read(|s| {
            let all = (Bound::Unbounded, Bound::Unbounded);
            Ok::<_, SpikeError>((
                s.changed_since(b"ephemeral", &all, before_tree_seq)?,
                s.changed_since(TREE_META, &all, before_tree_seq)?,
            ))
        })
        .unwrap();
    println!(
        "[OBSERVED 1h] changed_since on created tree={created_changed}, on never-created TREE_META={unchanged_other}"
    );
    assert!(created_changed, "newly created tree must report changed_since == true");
    let (_, before_drop_seq) = store.db.read(|s| s.get(b"ephemeral", b"a")).unwrap();
    store
        .db
        .write(|tx| {
            tx.drop_tree(b"ephemeral")?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let (dropped_changed, _) = store
        .db
        .read(|s| {
            let all = (Bound::Unbounded, Bound::Unbounded);
            s.changed_since(b"ephemeral", &all, before_drop_seq)
        })
        .unwrap();
    println!("[OBSERVED 1h] changed_since on dropped tree={dropped_changed}");
    assert!(dropped_changed, "dropped tree must report changed_since == true");

    // 1i. Durability receipt + wait_durable + checkpoint_failed.
    let (_, receipt) = store
        .read_then_maybe_write(
            |snap| Ok(snap.get(TREE_ENTITIES, b"k1")?),
            |_| {
                Some(Box::new(|tx: &mut hardwood::Tx<'_>| {
                    tx.put(TREE_ENTITIES, b"k2", b"v2")?;
                    Ok(((), b"put:k2".to_vec()))
                }))
            },
            true,
        )
        .unwrap();
    let (_, r) = receipt.unwrap();
    println!("[OBSERVED 1i] right after Db::write: seq={:?}, durable={:?}", r.seq, r.durable);
    let dur_after_wait = store.db.wait_durable(r.seq).unwrap();
    assert_eq!(dur_after_wait, Durability::Durable);
    assert!(store.db.checkpoint_failed().is_none());
}

#[test]
fn spike_2_feed_tree_same_commit_seq_alignment_and_reopen_epoch() {
    let dir = tempdir().unwrap();

    // 2a. Brand-new database: compare `tx.reads_from()`, `tx.reads_from().next()`, and `Commit { seq }`!
    let (reads_from_1, guessed_1, actual_1) = {
        let store = V3Store::open(dir.path(), 5).unwrap();
        let ((rf, guessed), commit) = store
            .db
            .write(|tx| {
                let rf = tx.reads_from()?;
                tx.put(TREE_ENTITIES, b"e1", b"v1")?;
                let guessed = store.write_feed_row_in_tx(tx, b"create:e1")?;
                Ok::<_, SpikeError>((rf, guessed))
            })
            .unwrap();
        println!(
            "[OBSERVED 2a] brand-new DB commit 1: reads_from={rf:?}, guessed_next={guessed:?}, actual_commit_seq={:?}, MATCH={}",
            commit.seq,
            guessed == commit.seq
        );

        // Write 8 more commits in the same session to verify O(log N) cap pruning at feed_cap = 5.
        for i in 2..=9u32 {
            let ((rf_i, g_i), c_i) = store
                .db
                .write(|tx| {
                    let rf = tx.reads_from()?;
                    tx.put(TREE_ENTITIES, format!("e{i}").as_bytes(), b"v")?;
                    let g = store.write_feed_row_in_tx(tx, format!("create:e{i}").as_bytes())?;
                    Ok::<_, SpikeError>((rf, g))
                })
                .unwrap();
            assert_eq!(g_i, c_i.seq, "same-session commit {i} reads_from={rf_i:?}");
        }
        let (entries, _) = store.changed_since(None, 100).unwrap();
        assert_eq!(entries.len(), 5, "feed pruned to feed_cap=5");
        assert_eq!(entries.first().unwrap().summary, b"create:e5");
        assert_eq!(entries.last().unwrap().summary, b"create:e9");

        // Ensure durable before closing.
        store.db.wait_durable(store.db.committed()).unwrap();
        (rf, guessed, commit.seq)
    };
    // Close first handle (`Drop` checkpoints cleanly).

    // 2b. REOPEN the database (new session -> NEW EPOCH?!) and commit again!
    let store2 = V3Store::open(dir.path(), 5).unwrap();
    let ((rf_reopen, guessed_reopen), commit_reopen) = store2
        .db
        .write(|tx| {
            let rf = tx.reads_from()?;
            tx.put(TREE_ENTITIES, b"e10", b"v10")?;
            let guessed = store2.write_feed_row_in_tx(tx, b"create:e10")?;
            Ok::<_, SpikeError>((rf, guessed))
        })
        .unwrap();
    println!(
        "[OBSERVED 2b] AFTER REOPEN commit: reads_from={rf_reopen:?}, guessed_next={guessed_reopen:?}, actual_commit_seq={:?}, MATCH={}",
        commit_reopen.seq,
        guessed_reopen == commit_reopen.seq
    );
    let _ = (reads_from_1, guessed_1, actual_1);

    // 2c. Verify `Seq::to_bytes()` is LE (broken for B-tree key ordering!) vs `seq_to_be_bytes()`.
    let s_a = Seq::new(0, 255);
    let s_b = Seq::new(0, 256);
    assert!(s_a < s_b);
    assert!(s_a.to_bytes() > s_b.to_bytes(), "Seq::to_bytes() is LE and inverts lexicographic order at 255 -> 256!");
    assert!(seq_to_be_bytes(s_a) < seq_to_be_bytes(s_b));
    assert_eq!(seq_from_be_bytes(seq_to_be_bytes(s_b)), s_b);

    // 2d. Feed consumer advances cursor atomically with derived writes.
    let (entries, _) = store2.changed_since(None, 100).unwrap();
    let last_entry_seq = entries.last().unwrap().seq;
    // Notice: if `guessed_reopen != commit_reopen.seq`, advancing cursor to `last_entry_seq` might fail with `NotInHistory`!
    let advance_res = store2.db.write(|tx| {
        tx.put(TREE_DERIVED, b"seen", &last_entry_seq.to_bytes())?;
        tx.advance(b"proj_a", None, last_entry_seq)?;
        Ok::<_, SpikeError>(())
    });
    println!(
        "[OBSERVED 2d] tx.advance to feed key {:?} (actual commit {:?}): {:?}",
        last_entry_seq, commit_reopen.seq, advance_res
    );
}

#[test]
fn spike_3_cursor_lifecycle_rollback_and_delete_stub() {
    let dir = tempdir().unwrap();
    let store = V3Store::open(dir.path(), 50).unwrap();

    // 3a. Can a cursor be initialized at `Seq::NONE` on an empty database (e.g., empty full rebuild)?
    let empty_adv = store.db.write(|tx| {
        let rf = tx.reads_from()?;
        tx.advance(b"empty_proj", None, rf)?;
        Ok::<_, SpikeError>(rf)
    });
    println!("[OBSERVED 3a] tx.advance on empty DB (reads_from=Seq::NONE): {empty_adv:?}");

    // Seed two commits.
    let (_, c1) = store.db.write(|tx| tx.put(TREE_ENTITIES, b"a", b"1")).unwrap();
    let (_, c2) = store.db.write(|tx| tx.put(TREE_ENTITIES, b"b", b"2")).unwrap();

    // 3b. Normal CAS create & advance, plus `CursorMoved` on stale `after`.
    store
        .db
        .write(|tx| {
            tx.advance(b"p1", None, c1.seq)?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let stale = store.db.write(|tx| {
        tx.advance(b"p1", None, c2.seq)?;
        Ok::<_, SpikeError>(())
    });
    assert_eq!(stale.unwrap_err(), SpikeError::CursorMoved);

    // Advance from c1 -> c2 succeeds.
    store
        .db
        .write(|tx| {
            tx.advance(b"p1", Some(c1.seq), c2.seq)?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();

    // 3c. Does `Tx::advance` allow moving a cursor BACKWARDS (c2 -> c1)?
    let backwards = store.db.write(|tx| {
        tx.advance(b"p1", Some(c2.seq), c1.seq)?;
        Ok::<_, SpikeError>(())
    });
    println!("[OBSERVED 3c] tx.advance backwards (c2 -> c1): {backwards:?}");

    // 3d. Does a rolled-back nested `Tx::unit` undo `Tx::advance`?
    let (before_unit, _) = store.db.read(|s| s.cursor(b"p1")).unwrap();
    store
        .db
        .write(|tx| {
            let res: Result<(), SpikeError> = tx.unit(|tx| {
                tx.advance(b"p1", before_unit, c2.seq)?;
                Err(SpikeError::User("rollback cursor advance".into()))
            });
            assert!(res.is_err());
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let (after_unit, _) = store.db.read(|s| s.cursor(b"p1")).unwrap();
    assert_eq!(after_unit, before_unit, "rolled-back Tx::unit must undo Tx::advance");

    // 3e. `NotInHistory` for a future/bogus seq.
    let bogus = Seq::new(99, 99);
    let not_in_hist = store.db.write(|tx| {
        tx.advance(b"p1", after_unit, bogus)?;
        Ok::<_, SpikeError>(())
    });
    assert_eq!(not_in_hist.unwrap_err(), SpikeError::NotInHistory(bogus));

    // 3f. Cursor delete stub (not in master today; promised in #202 stage 5).
    assert!(matches!(store.delete_cursor_stub(b"p1"), Err(SpikeError::UnsupportedToday(_))));

    // 3g. Notice: `Tx` has NO `tx.cursor(name)` method, and neither `Snap` nor `Tx` has `cursors()`!
    //     Reading `snap.cursor` inside `Db::write` panics with RefCell already borrowed.
    let read_cursor_in_write = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = store.db.write(|_tx| {
            let _ = store.db.read(|s| s.cursor(b"p1"))?;
            Ok::<_, SpikeError>(())
        });
    }));
    assert!(read_cursor_in_write.is_err());
    println!("[OBSERVED 3g] Tx has no cursor(name) or cursors(), and db.read inside db.write panics");
}

#[test]
fn spike_4_closure_reads_chunked_tracking_and_spilled_values() {
    let dir = tempdir().unwrap();
    let store = V3Store::open(dir.path(), 50).unwrap();

    // Populate 30 keys + 1 large 64 KiB staged value.
    let big_payload = vec![0xABu8; 64 * 1024];
    let mut staged = store.db.stage(big_payload.len() as u64).unwrap();
    staged.fill(&big_payload[..32 * 1024]).unwrap();
    staged.fill(&big_payload[32 * 1024..]).unwrap();
    let sealed = staged.seal().unwrap();

    store
        .db
        .write(|tx| {
            for i in 0..30u32 {
                tx.put(TREE_ENTITIES, format!("k{i:03}").as_bytes(), format!("val-{i:03}").as_bytes())?;
            }
            tx.link(b"blobs", b"big1", &sealed)?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();

    // 4a. Spilled value reads back intact.
    let (got_big, _) = store.db.read(|s| s.get(b"blobs", b"big1")).unwrap();
    assert_eq!(got_big.as_deref(), Some(big_payload.as_slice()));

    // 4b. Staging inside `Db::write` panics (cannot spill dynamically mid-write without leaving Db::write).
    let stage_in_write = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = store.db.write(|_tx| {
            let _ = store.db.stage(65_536);
            Ok::<_, SpikeError>(())
        });
    }));
    assert!(stage_in_write.is_err());
    println!("[OBSERVED 4b] db.stage() panics if called inside db.write() — large values must be staged before write");

    // 4c. Chunked closure scan (batch=4, early stop at 10) inside `read_tracked`:
    //     Does `Ranges` merge the chunks into one contiguous range and stop before `k020`?
    let (seen, seq, tracked) = store
        .db
        .read_tracked(|snap| {
            let mut keys = Vec::new();
            let all = (Bound::Unbounded, Bound::Unbounded);
            V3Store::scan_with_stub(snap, TREE_ENTITIES, &all, false, 4, |k, _v| {
                keys.push(k.to_vec());
                if keys.len() >= 10 {
                    Ok(ControlFlow::Break(()))
                } else {
                    Ok(ControlFlow::Continue(()))
                }
            })?;
            Ok::<_, SpikeError>(keys)
        })
        .unwrap();
    assert_eq!(seen.len(), 10);
    assert_eq!(seen.last().unwrap(), b"k009");
    // Notice: because batch=4 scanned [k000..k003], (k003..k007], (k007..k011] and broke at k009,
    // the stub over-tracked through k011! Stage 5 native closure reads will stop tracking at k009.
    println!("[OBSERVED 4c] chunked stub tracked ranges (stopped at k009, batch=4): {tracked:?}");

    // Mutate k025 (well past k011) -> must NOT meet tracked range!
    store.db.write(|tx| tx.put(TREE_ENTITIES, b"k025", b"updated")).unwrap();
    let changes = store.db.changes(seq).unwrap().unwrap();
    assert!(!changes.iter().any(|(_, r)| tracked.meets(r)), "write past early-stop range must not invalidate");

    // Mutate k005 (inside scanned prefix) -> MUST meet tracked range!
    let seq2 = store.db.committed();
    store.db.write(|tx| tx.put(TREE_ENTITIES, b"k005", b"updated")).unwrap();
    let changes2 = store.db.changes(seq2).unwrap().unwrap();
    assert!(changes2.iter().any(|(_, r)| tracked.meets(r)), "write inside early-stop range must invalidate");

    // 4d. Reverse closure scan with early stop.
    let (rev_seen, _) = store
        .db
        .read(|snap| {
            let mut keys = Vec::new();
            let all = (Bound::Unbounded, Bound::Unbounded);
            V3Store::scan_with_stub(snap, TREE_ENTITIES, &all, true, 3, |k, _v| {
                keys.push(k.to_vec());
                if keys.len() >= 5 {
                    Ok(ControlFlow::Break(()))
                } else {
                    Ok(ControlFlow::Continue(()))
                }
            })?;
            Ok::<_, SpikeError>(keys)
        })
        .unwrap();
    assert_eq!(rev_seen, vec![b"k029".to_vec(), b"k028".to_vec(), b"k027".to_vec(), b"k026".to_vec(), b"k025".to_vec()]);
}

#[test]
fn spike_5_wait_for_commit_two_threads_and_replace_with_plant() {
    let dir = tempdir().unwrap();
    let path = dir.path().to_path_buf();

    // Seed initial commit on main thread.
    let store = V3Store::open(&path, 50).unwrap();
    let (_, c1) = store.db.write(|tx| tx.put(TREE_META, b"replacement_epoch", &1u64.to_be_bytes())).unwrap();

    // 5a. Bounded deadline stub returns `Ok(None)` cleanly when no commit arrives (models `Database::close()`).
    let timed_out = store.wait_for_commit_deadline_stub(c1.seq, Duration::from_millis(30)).unwrap();
    assert_eq!(timed_out, None);

    // 5b. What happens TODAY when a second thread in the SAME process opens `Db::open(&path)`
    //     and calls `wait_for_commit(c1.seq)` while main thread commits?
    let barrier = Arc::new(Barrier::new(2));
    let b2 = Arc::clone(&barrier);
    let path2 = path.clone();
    let wait_after = c1.seq;
    let handle = std::thread::spawn(move || -> Result<Seq, DoorError> {
        let db2 = Db::open(&path2)?;
        b2.wait();
        db2.wait_for_commit(wait_after)
    });

    barrier.wait();
    std::thread::sleep(Duration::from_millis(30));
    let (_, c2) = store.db.write(|tx| tx.put(TREE_ENTITIES, b"wake", b"1")).unwrap();
    let woken = handle.join().expect("waiter thread panicked");
    println!("[OBSERVED 5b] two threads opening Db::open(same_dir) + wait_for_commit: c2={:?}, woken={woken:?}", c2.seq);
    assert_eq!(woken.unwrap(), c2.seq);

    // 5c. Atomic `replaceWith` / index rebuild via `Db::load()` + `Tx::drop_tree()` + `Tx::plant()`
    //     plus `replacement_epoch` bump in the same commit (`DATA_REPLACED` fence).
    let mut loader = store.db.load();
    loader.put(b"r1", b"replaced-1").unwrap();
    loader.put(b"r2", b"replaced-2").unwrap();
    let loaded = loader.seal().unwrap();
    let (_, c3) = store
        .db
        .write(|tx| {
            tx.drop_tree(TREE_ENTITIES)?;
            tx.plant(TREE_ENTITIES, &loaded)?;
            tx.put(TREE_META, b"replacement_epoch", &2u64.to_be_bytes())?;
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let ((count, epoch_bytes), _) = store
        .db
        .read(|s| Ok::<_, SpikeError>((s.count(TREE_ENTITIES)?, s.get(TREE_META, b"replacement_epoch")?)))
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(epoch_bytes.as_deref(), Some(&2u64.to_be_bytes()[..]));
    println!("[OBSERVED 5c] Db::load + Tx::drop_tree + Tx::plant atomic replaceWith succeeded at {:?}", c3.seq);
}

#[test]
fn spike_6_direct_put_large_value_reopen_changes_and_holds_after_checkpoint() {
    let dir = tempdir().unwrap();

    // 6a. Direct `Tx::put` with a 64 KiB value inside `Db::write` (without `Db::stage`).
    let big = vec![0xCDu8; 64 * 1024];
    let last_seq_session1 = {
        let store = V3Store::open(dir.path(), 50).unwrap();
        let (_, c1) = store
            .db
            .write(|tx| {
                tx.put(TREE_ENTITIES, b"direct_big", &big)?;
                Ok::<_, SpikeError>(())
            })
            .unwrap();
        let (got, _) = store.db.read(|s| s.get(TREE_ENTITIES, b"direct_big")).unwrap();
        assert_eq!(got.as_deref(), Some(big.as_slice()));
        println!("[OBSERVED 6a] direct Tx::put of 64 KiB value succeeded at {:?}", c1.seq);
        store.db.wait_durable(c1.seq).unwrap();
        c1.seq
    };

    // 6b. Reopen after clean checkpoint, read `last_seq_session1`, write a commit (triggers new epoch),
    //     and check `db.changes(last_seq_session1)` and `tx.holds(last_seq_session1)`.
    let store2 = V3Store::open(dir.path(), 50).unwrap();
    let (_, snap_before_epoch, tracked) = store2
        .db
        .read_tracked(|s| Ok::<_, SpikeError>(s.get(TREE_ENTITIES, b"direct_big")?))
        .unwrap();
    let (_, c_new_epoch) = store2
        .db
        .write(|tx| {
            let holds_old = tx.holds(last_seq_session1)?;
            let rf = tx.reads_from()?;
            tx.put(TREE_ENTITIES, b"k_new_session", b"1")?;
            println!(
                "[OBSERVED 6b] after reopen: snap_before_epoch={snap_before_epoch:?}, tx.reads_from()={rf:?}, tx.holds(session1_seq)={holds_old}"
            );
            assert!(holds_old, "previous durable session commit must still be held in history");
            Ok::<_, SpikeError>(())
        })
        .unwrap();
    let changes_across_epoch = store2.db.changes(snap_before_epoch).unwrap();
    println!(
        "[OBSERVED 6b] db.changes(snap_before_epoch) across reopen/epoch boundary: {:?} (meets tracked={:?})",
        changes_across_epoch.as_ref().map(|v| v.iter().map(|(s, _)| *s).collect::<Vec<_>>()),
        changes_across_epoch.as_ref().map(|v| v.iter().any(|(_, r)| tracked.meets(r)))
    );
    let _ = c_new_epoch;
}
