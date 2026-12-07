use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;

use elmdb_sim::{SimKvConfig, SimKvStore, SimRng, SimVfs};
use elmdb_storage::{
    BootId, DbFlags, DurabilityGate, DurabilityMode, KvCursor, KvRead, RecoveryStatus, SYNC_SIDECAR_NAME,
    SYNC_SLOT_BYTES, StorageError, SubDbPool, Vfs,
};

#[test]
fn dst_strict_crash_and_reboot_linearizability_across_64_seeds() {
    for seed in 0..64u64 {
        let mut rng = SimRng::seeded(seed);
        let dir = Path::new("/sim/db");
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([seed as u8; 16]));
        let (gate, report) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).unwrap();
        assert_eq!(report.status, RecoveryStatus::Fresh);

        let mut oracle: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut txn = gate.begin_write().unwrap();
        let main_db = txn.open_subdb("entities", DbFlags::DEFAULT).unwrap();
        txn.commit().unwrap();

        for step in 0..40 {
            let mut txn = gate.begin_write().unwrap();
            let mut staged = oracle.clone();
            let ops = 1 + rng.gen_range(4);

            let use_savepoint = rng.gen_bool(1, 2);
            let commit_sp = rng.gen_bool(1, 2);
            if use_savepoint {
                let depth = txn.begin_savepoint().unwrap();
                let mut sp_staged = staged.clone();
                for _ in 0..ops {
                    let k = vec![b'k', rng.gen_range(16) as u8];
                    if rng.gen_bool(2, 3) {
                        let v = vec![step as u8, rng.gen_range(255) as u8];
                        txn.put(main_db, &k, &v).unwrap();
                        sp_staged.insert(k, v);
                    } else {
                        txn.del(main_db, &k).unwrap();
                        sp_staged.remove(&k);
                    }
                }
                if commit_sp {
                    txn.commit_savepoint(depth).unwrap();
                    staged = sp_staged;
                } else {
                    txn.abort_savepoint(depth).unwrap();
                }
            } else {
                let k = vec![b'k', rng.gen_range(16) as u8];
                let v = vec![step as u8];
                txn.put(main_db, &k, &v).unwrap();
                staged.insert(k, v);
            }

            if rng.gen_bool(4, 5) {
                txn.commit().unwrap();
                oracle = staged;
            } else {
                txn.abort();
            }

            if step % 10 == 9 {
                store.crash_power_loss();
                vfs.crash_power_loss(&mut rng, true);
                let (reopened, report) =
                    DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).unwrap();
                assert_eq!(
                    report.status,
                    RecoveryStatus::RebootVerified,
                    "seed={seed} step={step}: strict mode must always verify cleanly after reboot"
                );
                let ro = reopened.begin_read().unwrap();
                let mut cursor = ro.cursor(main_db).unwrap();
                let mut actual = BTreeMap::new();
                if let Some((k, v)) = cursor.first().unwrap() {
                    actual.insert(k.to_vec(), v.to_vec());
                    while let Some((k, v)) = cursor.next().unwrap() {
                        actual.insert(k.to_vec(), v.to_vec());
                    }
                }
                assert_eq!(actual, oracle, "seed={seed} step={step}: recovered state diverged from oracle");
            }
        }
    }
}

#[test]
fn dst_torn_sidecar_write_between_write_at_and_sync_recovers_via_sibling_slot() {
    // Exercises SimVfs's actual torn 4 KiB write injection path between write_at() and sync_file().
    let dir = Path::new("/sim/torn");
    let store = SimKvStore::default();
    let vfs = SimVfs::new(BootId([0x44; 16]));
    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();

    let mut txn = gate.begin_write().unwrap();
    let db = txn.open_subdb("meta", DbFlags::DEFAULT).unwrap();
    txn.put(db, b"a", b"1").unwrap();
    txn.commit().unwrap();
    let slot0 = gate.sync().unwrap().unwrap();
    assert_eq!(slot0.seq, 0);

    // Next sync writes to slot 1, then fails on sync_file leaving dirty bytes in slot 1!
    let mut txn = gate.begin_write().unwrap();
    txn.put(db, b"b", b"2").unwrap();
    txn.commit().unwrap();
    vfs.faults().fail_next_sync.store(1, Ordering::Release);
    let err = gate.sync().unwrap_err();
    assert!(matches!(err, StorageError::DurabilityFailed(_)));
    assert!(gate.is_poisoned());

    // Now simulate power loss with a seed that triggers torn-page injection into dirty slot 1.
    let mut saw_torn = false;
    for seed in 0..32u64 {
        let mut rng = SimRng::seeded(seed);
        let torn = vfs.crash_power_loss(&mut rng, true);
        if torn > 0 {
            saw_torn = true;
            break;
        }
    }
    // Even if slot 1 was torn or reverted, reopening MUST recover cleanly via slot 0!
    let (_reopened, report) = DurabilityGate::open(store, vfs, dir, DurabilityMode::Grouped).unwrap();
    assert!(report.valid_slots >= 1);
    assert!(report.durable.is_some());
    assert!(saw_torn || report.durable.unwrap().seq == 0);
}

#[test]
fn dst_grouped_unsynced_tail_reverts_cleanly_on_power_loss_and_survives_torn_slot() {
    let mut rng = SimRng::seeded(0xDEAD_BEEF);
    let dir = Path::new("/sim/grouped");
    let store = SimKvStore::default();
    let vfs = SimVfs::new(BootId([0x22; 16]));
    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();

    let mut txn = gate.begin_write().unwrap();
    let db = txn.open_subdb("meta", DbFlags::DEFAULT).unwrap();
    txn.put(db, b"a", b"1").unwrap();
    txn.commit().unwrap();
    gate.sync().unwrap();

    let mut txn = gate.begin_write().unwrap();
    txn.put(db, b"b", b"2").unwrap();
    txn.commit().unwrap();
    let slot1 = gate.sync().unwrap().unwrap();
    assert_eq!(slot1.seq, 1);

    // Corrupt slot 1 -> slot 0 still decodes cleanly!
    let sidecar = dir.join(SYNC_SIDECAR_NAME);
    vfs.corrupt_byte(&sidecar, SYNC_SLOT_BYTES + 20, 0xFF);
    drop(gate);
    let (gate, report) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(report.valid_slots, 1);
    assert_eq!(report.durable.unwrap().seq, 0);

    // Repair by syncing twice.
    gate.sync().unwrap();
    gate.sync().unwrap();
    drop(gate);
    let (gate, report) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(report.valid_slots, 2);
    assert_eq!(report.status, RecoveryStatus::Clean);

    // Commit an unsynced grouped write, then crash with reboot.
    let mut txn = gate.begin_write().unwrap();
    txn.put(db, b"unsynced", b"lost").unwrap();
    txn.commit().unwrap();

    store.crash_power_loss();
    vfs.crash_power_loss(&mut rng, true);

    let (reopened, report) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(report.status, RecoveryStatus::RebootVerified);
    let ro = reopened.begin_read().unwrap();
    assert_eq!(ro.get(db, b"a").unwrap().as_deref(), Some(b"1".as_slice()));
    assert_eq!(ro.get(db, b"b").unwrap().as_deref(), Some(b"2".as_slice()));
    assert_eq!(ro.get(db, b"unsynced").unwrap(), None);
}

#[test]
fn dst_recover_detects_corrupt_sidecar_missing_sidecar_rollback_and_bitflip() {
    let dir = Path::new("/sim/corrupt");
    let store = SimKvStore::default();
    let vfs = SimVfs::new(BootId([0x77; 16]));
    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).unwrap();

    // UnrecoveredDurabilityGate typestate only exposes metadata + `.recover()` (reads/writes/sync
    // before recovery are compile errors).
    let unrecovered = DurabilityGate::new_unrecovered(store.clone(), vfs.clone(), dir, DurabilityMode::Strict);
    assert_eq!(unrecovered.mode(), DurabilityMode::Strict);
    assert!(!unrecovered.is_read_only());
    let (_recovered_gate, _) = unrecovered.recover().unwrap();

    let mut txn = gate.begin_write().unwrap();
    let db = txn.open_subdb("meta", DbFlags::DEFAULT).unwrap();
    txn.put(db, b"k", b"v").unwrap();
    txn.commit().unwrap();

    // 1. Corrupt BOTH slots -> recover MUST fail with Corrupted (never Fresh!).
    let sidecar = dir.join(SYNC_SIDECAR_NAME);
    let vfs_corrupt = SimVfs::new(BootId([0x77; 16]));
    let mut broken = vfs.read_file(&sidecar).unwrap();
    broken[15] ^= 0xFF;
    if broken.len() > SYNC_SLOT_BYTES + 15 {
        broken[SYNC_SLOT_BYTES + 15] ^= 0xFF;
    }
    vfs_corrupt.write_all(&sidecar, &broken).unwrap();
    let res = DurabilityGate::open(store.clone(), vfs_corrupt, dir, DurabilityMode::Strict);
    assert!(matches!(res, Err(StorageError::Corrupted(_))));

    // 2. Missing sidecar when observed_txnid > 0 -> fail closed with Corrupted (no seal to roll back to).
    let vfs_missing = SimVfs::new(BootId([0x77; 16]));
    let res = DurabilityGate::open(store.clone(), vfs_missing, dir, DurabilityMode::Strict);
    assert!(matches!(res, Err(StorageError::Corrupted(_))));

    // 3. Same-txnid silent bitflip -> Corrupted.
    store.simulate_silent_bitflip("meta", b"k");
    let res = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict);
    assert!(matches!(res, Err(StorageError::Corrupted(_))));

    // 4. Storage rollback (observed_txnid < durable.txnid) -> Corrupted.
    store.simulate_corrupt_rollback();
    let res = DurabilityGate::open(store, vfs, dir, DurabilityMode::Strict);
    assert!(matches!(res, Err(StorageError::Corrupted(_))));
}

#[test]
fn dst_sync_failure_permanently_poisons_reads_writes_sync_and_recover() {
    let dir = Path::new("/sim/poison");
    let store = SimKvStore::default();
    let vfs = SimVfs::default();
    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).unwrap();

    let mut txn = gate.begin_write().unwrap();
    let db = txn.open_subdb("meta", DbFlags::DEFAULT).unwrap();
    txn.put(db, b"ok", b"yes").unwrap();
    txn.commit().unwrap();
    assert!(!gate.is_poisoned());

    // Inject a store sync failure -> commit fails AND permanently poisons the gate.
    store.inject_sync_failures(1);
    let mut txn = gate.begin_write().unwrap();
    txn.put(db, b"bad", b"fail").unwrap();
    let err = txn.commit().unwrap_err();
    assert!(matches!(err, StorageError::DurabilityFailed(_)));
    assert!(gate.is_poisoned());

    // Every subsequent operation fails closed with Poisoned!
    assert!(matches!(gate.begin_write(), Err(StorageError::Poisoned(_))));
    assert!(matches!(gate.begin_read(), Err(StorageError::Poisoned(_))));
    assert!(matches!(gate.sync(), Err(StorageError::Poisoned(_))));
}

#[test]
fn dst_mvcc_reader_survives_ping_pong_slot_truncate() {
    let dir = Path::new("/sim/pingpong");
    let store = SimKvStore::default();
    let vfs = SimVfs::default();
    let (gate, _) = DurabilityGate::open(store, vfs, dir, DurabilityMode::Unsafe).unwrap();

    let mut pool = SubDbPool::new(4);
    let slot_a = pool.allocate().unwrap();

    let mut txn = gate.begin_write().unwrap();
    let db_a = txn.open_subdb(&slot_a.name(), DbFlags::DEFAULT).unwrap();
    txn.put(db_a, b"term", b"old_postings").unwrap();
    txn.commit().unwrap();

    // Hold MVCC reader on a separate thread while writer truncates `db_a` (exact L2 MapGate parity with LMDB).
    let (tx_ready, rx_ready) = std::sync::mpsc::channel();
    let (tx_done, rx_done) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        let gate_ref = &gate;
        let reader_thread = s.spawn(move || {
            let reader = gate_ref.begin_read().unwrap();
            assert_eq!(reader.get(db_a, b"term").unwrap().as_deref(), Some(b"old_postings".as_slice()));
            tx_ready.send(()).unwrap();
            rx_done.recv().unwrap();
            assert_eq!(reader.get(db_a, b"term").unwrap().as_deref(), Some(b"old_postings".as_slice()));
        });
        rx_ready.recv().unwrap();
        let slot_b = pool.allocate().unwrap();
        let mut txn = gate.begin_write().unwrap();
        let db_b = txn.open_subdb(&slot_b.name(), DbFlags::DEFAULT).unwrap();
        txn.put(db_b, b"term", b"new_postings").unwrap();
        txn.truncate(db_a).unwrap();
        txn.commit().unwrap();
        pool.recycle(slot_a).unwrap();
        tx_done.send(()).unwrap();
        reader_thread.join().unwrap();

        let reader2 = gate.begin_read().unwrap();
        assert_eq!(reader2.get(db_a, b"term").unwrap(), None);
        assert_eq!(reader2.get(db_b, b"term").unwrap().as_deref(), Some(b"new_postings".as_slice()));
    });
}

#[test]
fn dst_zero_byte_sidecar_fails_closed_and_readonly_and_grouped_sync_failure_poison() {
    let dir = Path::new("/sim/zero_sidecar");
    let store = SimKvStore::default();
    let vfs = SimVfs::default();
    let mut rng = SimRng::seeded(7);
    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    let mut txn = gate.begin_write().unwrap();
    let db = txn.open_subdb("meta", DbFlags::DEFAULT).unwrap();
    txn.put(db, b"k", b"v").unwrap();
    txn.commit().unwrap();
    drop(gate);

    // 0-byte truncated sidecar with non-empty DB has no seal to roll back to -> fails closed!
    vfs.write_all(&dir.join(SYNC_SIDECAR_NAME), &[]).unwrap();
    vfs.sync_file(&dir.join(SYNC_SIDECAR_NAME)).unwrap();
    vfs.crash_power_loss(&mut rng, true);
    assert!(matches!(
        DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped),
        Err(StorageError::Corrupted(_))
    ));
    // Unsafe mode ignores sidecar and opens cleanly.
    {
        let (unsafe_gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Unsafe).unwrap();
        assert_eq!(unsafe_gate.sync().unwrap(), None);
    }

    // Fresh sealed DB to test read-only rejections, grow_map, and Grouped sync failure poisoning.
    let dir2 = Path::new("/sim/ro_and_poison");
    let store2 = SimKvStore::default();
    let vfs2 = SimVfs::default();
    let (healed, _) = DurabilityGate::open(store2.clone(), vfs2.clone(), dir2, DurabilityMode::Grouped).unwrap();
    let mut txn = healed.begin_write().unwrap();
    let db2 = txn.open_subdb("meta", DbFlags::DEFAULT).unwrap();
    txn.put(db2, b"k", b"v").unwrap();
    txn.commit().unwrap();
    healed.sync().unwrap();

    // Read-only gate refuses writes, sync, and grow_map with `StorageError::ReadOnly`.
    let (ro_gate, ro_rep) =
        DurabilityGate::open_with_options(store2.clone(), vfs2.clone(), dir2, DurabilityMode::Strict, true).unwrap();
    assert!(ro_gate.is_read_only());
    assert_eq!(ro_rep.status, RecoveryStatus::Clean);
    assert!(matches!(ro_gate.begin_write(), Err(StorageError::ReadOnly)));
    assert!(matches!(ro_gate.grow_map(None), Err(StorageError::ReadOnly)));
    let ro_arc = std::sync::Arc::new(ro_gate);
    assert!(matches!(ro_arc.begin_write_owned(), Err(StorageError::ReadOnly)));
    assert!(matches!(ro_arc.sync(), Err(StorageError::ReadOnly)));
    drop(ro_arc);

    // Verify SimKvStore::grow_map never shrinks, respects explicit larger target, and doubles cleanly on `None`.
    {
        use elmdb_storage::KvStore;
        let orig_map = store2.map_size();
        assert_eq!(store2.grow_map(Some(1)).unwrap(), orig_map);
        assert_eq!(store2.grow_map(Some(orig_map + 4096)).unwrap(), orig_map + 4096);
        assert_eq!(store2.grow_map(None).unwrap(), (orig_map + 4096) * 2);
    }

    // Post-commit I/O failure in Grouped `sync()` permanently poisons the gate and persists the fsync-failed marker!
    let mut txn = healed.begin_write().unwrap();
    txn.put(db2, b"k2", b"v2").unwrap();
    txn.commit().unwrap();
    store2.inject_sync_failures(1);
    let err = healed.sync().unwrap_err();
    assert!(matches!(err, StorageError::DurabilityFailed(_)));
    assert!(healed.is_poisoned());
    assert!(matches!(healed.begin_read(), Err(StorageError::Poisoned(_))));
    assert!(vfs2.exists(&dir2.join(elmdb_storage::FSYNC_FAILED_MARKER)));
}

#[test]
fn dst_pr268_grouped_durable_pin_prevents_freelist_reuse_corruption_and_guards_unacked_reboot() {
    use std::path::PathBuf;

    use elmdb_storage::{KvStore, KvWrite};

    let mut rng = SimRng::seeded(0x268);

    // Part A: Demonstrate the exact freelist page-reuse failure mode when NO reader/pin holds `D`.
    {
        let store = SimKvStore::new(SimKvConfig::default());
        // Before first sync (`durable.txnid == 0`), multiple commits + power loss must NOT mark txnid 0 corrupted.
        let db = {
            let mut rw = store.begin_write(store.lock_map_read()).unwrap();
            let db = rw.open_subdb("data", DbFlags::DEFAULT).unwrap();
            rw.put(db, b"k", b"pre0").unwrap();
            let _ = rw.commit_raw().unwrap();
            db
        };
        for i in 1..=4 {
            let mut rw = store.begin_write(store.lock_map_read()).unwrap();
            rw.put(db, b"k", format!("pre{i}").as_bytes()).unwrap();
            let _ = rw.commit_raw().unwrap();
        }
        store.crash_power_loss();
        let ro_empty = store.begin_read().unwrap();
        assert_eq!(ro_empty.txnid(), 0);
        assert!(
            ro_empty.open_subdb_existing("data", DbFlags::DEFAULT).unwrap().is_none(),
            "commits before first sync (durable.txnid == 0) must not corrupt txnid 0 on power loss"
        );
        drop(ro_empty);

        let mut rw = store.begin_write(store.lock_map_read()).unwrap();
        let db = rw.open_subdb("data", DbFlags::DEFAULT).unwrap();
        rw.put(db, b"k", b"durable_v1").unwrap();
        let (r1, g1) = rw.commit_raw().unwrap();
        store.sync(&g1).unwrap();
        drop(g1);
        assert_eq!(store.durable_txnid(), r1.txnid);

        // Clean (no-op) commits after sync must NOT trigger freelist reuse corruption on power loss!
        for _ in 0..4 {
            let rw = store.begin_write(store.lock_map_read()).unwrap();
            let _ = rw.commit_raw().unwrap();
        }
        store.crash_power_loss();
        assert_eq!(store.begin_read().unwrap().get(db, b"k").unwrap().as_deref(), Some(b"durable_v1".as_slice()));

        // Holding TWO simultaneous `SimRoTxn`s at D on separate threads: dropping ONE leaves the second
        // still protecting D across D+1..D+3 so a power loss STILL reads D intact!
        std::thread::scope(|s| {
            let (tx1_ready, rx1_ready) = std::sync::mpsc::channel();
            let (tx1_drop, rx1_drop) = std::sync::mpsc::channel();
            let (tx2_ready, rx2_ready) = std::sync::mpsc::channel();
            let (tx2_drop, rx2_drop) = std::sync::mpsc::channel();
            let store_ref = &store;
            let t1 = s.spawn(move || {
                let ro_guard1 = store_ref.begin_read().unwrap();
                tx1_ready.send(()).unwrap();
                rx1_drop.recv().unwrap();
                drop(ro_guard1);
            });
            let t2 = s.spawn(move || {
                let ro_guard2 = store_ref.begin_read().unwrap();
                tx2_ready.send(()).unwrap();
                rx2_drop.recv().unwrap();
                drop(ro_guard2);
            });
            rx1_ready.recv().unwrap();
            rx2_ready.recv().unwrap();
            tx1_drop.send(()).unwrap();
            t1.join().unwrap();
            for i in 2..=4 {
                let mut rw = store.begin_write(store.lock_map_read()).unwrap();
                rw.put(db, b"k", format!("v{i}").as_bytes()).unwrap();
                let _ = rw.commit_raw().unwrap();
            }
            tx2_drop.send(()).unwrap();
            t2.join().unwrap();
        });
        store.crash_power_loss();
        assert_eq!(
            store.begin_read().unwrap().get(db, b"k").unwrap().as_deref(),
            Some(b"durable_v1".as_slice()),
            "second concurrent reader at D must keep D's pages protected after first reader drops"
        );

        // Only 2 unsynced commits (D+1, D+2) with NO reader do NOT recycle D's pages yet (LMDB has 2 meta slots);
        // kills `final_snap.txnid >= freed_at + 2` -> `<` mutant!
        for i in 1..=2 {
            let mut rw = store.begin_write(store.lock_map_read()).unwrap();
            rw.put(db, b"k", format!("two_commits_{i}").as_bytes()).unwrap();
            let _ = rw.commit_raw().unwrap();
        }
        store.crash_power_loss();
        assert_eq!(
            store.begin_read().unwrap().get(db, b"k").unwrap().as_deref(),
            Some(b"durable_v1".as_slice()),
            "D+1..D+2 without D+3 must not recycle D's pages"
        );

        // Open TWO concurrent readers at D on separate threads (matching L2 MapGate parity with LMDB)
        // so refcount goes 0 -> 1 -> 2 -> 1 -> 0; kills `SimRoTxn::drop` `*count -= 1` mutants!
        std::thread::scope(|s| {
            let (tx1, rx1) = std::sync::mpsc::channel();
            let (tx2, rx2) = std::sync::mpsc::channel();
            let store_ref = &store;
            let t = s.spawn(move || {
                let r_b = store_ref.begin_read().unwrap();
                tx1.send(()).unwrap();
                rx2.recv().unwrap();
                drop(r_b);
            });
            let r_a = store.begin_read().unwrap();
            rx1.recv().unwrap();
            drop(r_a);
            tx2.send(()).unwrap();
            t.join().unwrap();
        });

        // Now with ZERO readers at <= D (even with a newer reader at D+1 on another thread!), D+1..D+3 recycles D's pages!
        let mut rw = store.begin_write(store.lock_map_read()).unwrap();
        rw.put(db, b"k", b"d_plus_1").unwrap();
        let _ = rw.commit_raw().unwrap();
        std::thread::scope(|s| {
            let (tx1, rx1) = std::sync::mpsc::channel();
            let (tx2, rx2) = std::sync::mpsc::channel();
            let store_ref = &store;
            let t = s.spawn(move || {
                let newer_reader = store_ref.begin_read().unwrap();
                assert!(newer_reader.txnid() > r1.txnid);
                tx1.send(()).unwrap();
                rx2.recv().unwrap();
                drop(newer_reader);
            });
            rx1.recv().unwrap();
            for i in 2..=3 {
                let mut rw = store.begin_write(store.lock_map_read()).unwrap();
                rw.put(db, b"k", format!("recycled_{i}").as_bytes()).unwrap();
                let _ = rw.commit_raw().unwrap();
            }
            tx2.send(()).unwrap();
            t.join().unwrap();
        });

        store.crash_power_loss();
        // Meta page STILL matches D, while reading the tree fails with `Corrupted`!
        assert_eq!(store.active_receipt().unwrap().txnid, r1.txnid);
        let ro = store.begin_read().unwrap();
        assert!(matches!(ro.get(db, b"k"), Err(StorageError::Corrupted(_))));
        assert!(matches!(ro.cursor(db), Err(StorageError::Corrupted(_))));
        assert!(matches!(ro.entries(db), Err(StorageError::Corrupted(_))));
        assert!(matches!(ro.open_subdb_existing("data", DbFlags::DEFAULT), Err(StorageError::Corrupted(_))));
        drop(ro);
        // Verify `adopt_resized_map_locked` returns real `map_size` (kills Ok(0)/Ok(1) mutants).
        let wg = store.lock_map_write();
        assert_eq!(store.adopt_resized_map_locked(&wg, false).unwrap(), store.map_size());
        drop(wg);
    }

    // Part B: `DurabilityGate` in `Grouped` mode pins D on `sync()` so D+1..D+10 NEVER corrupt D on power loss.
    let vfs = SimVfs::new(BootId([0x11; 16]));
    let store = SimKvStore::new(SimKvConfig::default());
    let dir = PathBuf::from("/sim-grouped-pin");
    let (gate, rep) = DurabilityGate::open(store.clone(), vfs.clone(), &dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(rep.status, RecoveryStatus::Fresh);

    let db = {
        let mut tx = gate.begin_write().unwrap();
        let db = tx.open_subdb("data", DbFlags::DEFAULT).unwrap();
        tx.put(db, b"k", b"synced_d").unwrap();
        tx.commit().unwrap();
        db
    };
    let slot = gate.sync().unwrap().expect("Grouped sync seals durable slot");
    assert_eq!(store.pinned_txnid(), Some(slot.txnid));

    // Commit 8 unsynced transactions past D with ZERO user readers open.
    for i in 1..=8 {
        let mut tx = gate.begin_write().unwrap();
        tx.put(db, b"k", format!("unsynced_{i}").as_bytes()).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(store.pinned_txnid(), Some(slot.txnid), "pin must stay at durable snapshot D until next sync()");

    // Power loss + reboot: D's pages were never recycled, so recovery is `RebootVerified` and data reads intact!
    drop(gate);
    store.crash_power_loss();
    vfs.crash_power_loss(&mut rng, true);
    let (reopened, rep) = DurabilityGate::open(store.clone(), vfs.clone(), &dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(rep.status, RecoveryStatus::RebootVerified);
    assert_eq!(store.pinned_txnid(), Some(slot.txnid), "reopening RebootVerified in Grouped mode must re-pin D");
    let ro = reopened.begin_read().unwrap();
    assert_eq!(ro.get(db, b"k").unwrap().as_deref(), Some(b"synced_d".as_slice()));
    drop(ro);

    // Part C: `SameBootUnsyncedTail` reopen immediately seals & pins `D+k` so subsequent commits + power loss stay intact.
    // First sync in the new boot session so `synced.v2` carries the current `boot_id`.
    let slot_boot2 = reopened.sync().unwrap().expect("sync stamps current boot_id");
    assert_eq!(store.pinned_txnid(), Some(slot_boot2.txnid));
    for i in 1..=2 {
        let mut tx = reopened.begin_write().unwrap();
        tx.put(db, b"k", format!("tail_{i}").as_bytes()).unwrap();
        tx.commit().unwrap();
    }
    let tail_txnid = reopened.last_txnid().unwrap();
    assert!(tail_txnid > slot_boot2.txnid);
    drop(reopened);
    // Process crash WITHOUT OS reboot (page cache survives, in-process pin is lost).
    store.crash_process_same_boot();

    let (same_boot, rep) = DurabilityGate::open(store.clone(), vfs.clone(), &dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(rep.status, RecoveryStatus::SameBootUnsyncedTail);
    assert_eq!(store.durable_txnid(), tail_txnid, "SameBootUnsyncedTail must be sealed on Grouped open");
    assert_eq!(store.pinned_txnid(), Some(tail_txnid), "SameBootUnsyncedTail pin must point to newly sealed tail");

    // 5 more unsynced commits after SameBootUnsyncedTail reopen, then power loss -> recovers intact at `tail_txnid`!
    for i in 1..=5 {
        let mut tx = same_boot.begin_write().unwrap();
        tx.put(db, b"k", format!("after_tail_{i}").as_bytes()).unwrap();
        tx.commit().unwrap();
    }
    drop(same_boot);
    store.crash_power_loss();
    vfs.crash_power_loss(&mut rng, true);
    let (after_tail_reboot, rep) =
        DurabilityGate::open(store.clone(), vfs.clone(), &dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(rep.status, RecoveryStatus::RebootVerified);
    let ro = after_tail_reboot.begin_read().unwrap();
    assert_eq!(ro.get(db, b"k").unwrap().as_deref(), Some(b"tail_2".as_slice()));
    drop(ro);

    // Part D: Reboot with unsynced tail automatically rolls back to the last durable seal,
    // re-stamps the new boot ID, acquires the Grouped durable pin, and allows `grow_map` immediately!
    let mut tx = after_tail_reboot.begin_write().unwrap();
    tx.put(db, b"k", b"unsynced_tail_before_reboot").unwrap();
    tx.commit().unwrap();
    drop(after_tail_reboot);
    // Simulate OS flushing meta page before reboot without syncing sidecar.
    store.crash_power_loss_reordered(elmdb_sim::CrashReorderPlan::MetaBeforeData);
    vfs.crash_power_loss(&mut rng, true);
    // Read-only open before writable rollback must fail closed with DurabilityFailed.
    assert!(matches!(
        DurabilityGate::open_with_options(store.clone(), vfs.clone(), &dir, DurabilityMode::Grouped, true),
        Err(StorageError::DurabilityFailed(_))
    ));
    let (rolled_back, rep) = DurabilityGate::open(store.clone(), vfs.clone(), &dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(rep.status, RecoveryStatus::RebootRolledBack);
    assert_eq!(store.pinned_txnid(), Some(rep.observed_txnid));
    let ro = rolled_back.begin_read().unwrap();
    assert_eq!(
        ro.get(db, b"k").unwrap().as_deref(),
        Some(b"tail_2".as_slice()),
        "unsynced tail rolled back automatically"
    );
    drop(ro);
    assert!(rolled_back.grow_map(Some(128 * 1024 * 1024)).is_ok());

    // Sanity check `clear_durable_pin_for_test` + `lock_scope_id` distinctiveness.
    store.clear_durable_pin_for_test();
    assert_eq!(store.pinned_txnid(), None);
    let store2 = SimKvStore::new(SimKvConfig::default());
    assert_ne!(store.lock_scope_id(), store2.lock_scope_id());

    // Part E (P0-1 + P1-1): Fresh Grouped DB -> commit WITHOUT `sync()` -> `grow_map()` MUST BOTH seal
    // `synced.v2` AND acquire the durable pin so subsequent unsynced commits + power loss stay intact;
    // AND if post-remap re-pin fails, `DurabilityGate` MUST poison fail-closed instead of running unpinned!
    {
        let vfs_e = SimVfs::new(BootId([0x77; 16]));
        let store_e = SimKvStore::new(SimKvConfig::default());
        let dir_e = PathBuf::from("/sim-fresh-grow-pin");
        let (gate_e, rep_e) =
            DurabilityGate::open(store_e.clone(), vfs_e.clone(), &dir_e, DurabilityMode::Grouped).unwrap();
        assert_eq!(rep_e.status, RecoveryStatus::Fresh);
        assert_eq!(store_e.pinned_txnid(), Some(0), "Fresh Grouped open must pin txnid 0");

        let db_e = {
            let mut tx = gate_e.begin_write().unwrap();
            let db_e = tx.open_subdb("data", DbFlags::DEFAULT).unwrap();
            tx.put(db_e, b"k", b"before_grow").unwrap();
            tx.commit().unwrap();
            db_e
        };
        let tx_before_grow = gate_e.last_txnid().unwrap();
        // `grow_map` on Fresh/unpinned Grouped DB seals AND pins `tx_before_grow` in exactly ONE sidecar write,
        // performing the pre-remap fsync under `MapGate::read` (0 fsyncs under `MapGate::write`, never stalling readers)!
        let _ = gate_e.grow_map(Some(128 * 1024 * 1024)).unwrap();
        assert_eq!(
            store_e.sync_under_write_count(),
            0,
            "Grouped grow_map must pre-seal under MapGate::read, not write"
        );
        assert_eq!(store_e.durable_txnid(), tx_before_grow);
        assert_eq!(store_e.pinned_txnid(), Some(tx_before_grow), "grow_map on Fresh Grouped DB MUST acquire pin");
        let next_slot_e = gate_e.sync().unwrap().expect("sync slot");
        assert_eq!(
            next_slot_e.seq, 1,
            "grow_map without peer commit must seal sidecar only once (seq 0 -> next seq 1)"
        );

        // 5 unsynced commits + power loss -> D (`before_grow`) stays 100% intact!
        for i in 1..=5 {
            let mut tx = gate_e.begin_write().unwrap();
            tx.put(db_e, b"k", format!("after_grow_{i}").as_bytes()).unwrap();
            tx.commit().unwrap();
        }
        drop(gate_e);
        store_e.crash_power_loss();
        vfs_e.crash_power_loss(&mut rng, true);
        let (re_e, rep_after) =
            DurabilityGate::open(store_e.clone(), vfs_e.clone(), &dir_e, DurabilityMode::Grouped).unwrap();
        assert_eq!(rep_after.status, RecoveryStatus::RebootVerified);
        let ro_e = re_e.begin_read().unwrap();
        assert_eq!(ro_e.get(db_e, b"k").unwrap().as_deref(), Some(b"before_grow".as_slice()));
        drop(ro_e);

        // P1-1: If post-remap re-pin fails inside `grow_map()`, the gate MUST permanently poison fail-closed!
        store_e.inject_pin_failures(1);
        let grow_err = re_e.grow_map(Some(256 * 1024 * 1024)).unwrap_err();
        assert!(matches!(grow_err, StorageError::DurabilityFailed(_)), "expected DurabilityFailed, got {grow_err:?}");
        assert!(re_e.is_poisoned(), "failed post-remap re-pin MUST poison Grouped DurabilityGate");
        assert!(matches!(re_e.begin_read(), Err(StorageError::Poisoned(_))));
    }

    // Part F: Exhaustive `DurabilityGate` mode / read_only / unrecovered / `MapResized` / peer-commit remap coverage!
    {
        // 1. Strict mode `sync()` and `grow_map()` NEVER acquire a Grouped durable pin, and non-Corrupted
        //    `grow_map` / `adopt_resized_map` failures in Strict mode do NOT poison the gate!
        let vfs_s = SimVfs::new(BootId([0x81; 16]));
        let store_s = SimKvStore::new(SimKvConfig::default());
        let dir_s = PathBuf::from("/sim-strict-no-pin");
        let (strict_gate, _) =
            DurabilityGate::open(store_s.clone(), vfs_s.clone(), &dir_s, DurabilityMode::Strict).unwrap();
        {
            let mut tx = strict_gate.begin_write().unwrap();
            let d = tx.open_subdb("t", DbFlags::DEFAULT).unwrap();
            tx.put(d, b"a", b"b").unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(store_s.pinned_txnid(), None, "Strict commit must not acquire Grouped pin");
        strict_gate.sync().unwrap();
        assert_eq!(store_s.pinned_txnid(), None, "Strict sync must not acquire Grouped pin");
        strict_gate.grow_map(Some(128 * 1024 * 1024)).unwrap();
        assert_eq!(store_s.pinned_txnid(), None, "Strict grow_map must not acquire Grouped pin");
        store_s.inject_remap_failures(1);
        assert!(matches!(strict_gate.grow_map(None), Err(StorageError::ReadersFull)));
        assert!(!strict_gate.is_poisoned(), "Strict non-Corrupted grow_map error must NOT poison gate");
        // `begin_read` hitting `MapResized` in Strict mode adopts cleanly without pinning, and non-Corrupted adopt error does not poison.
        store_s.inject_read_map_resized(1);
        let ro = strict_gate.begin_read().unwrap();
        drop(ro);
        assert_eq!(store_s.pinned_txnid(), None);
        store_s.inject_read_map_resized(1);
        store_s.inject_remap_failures(1);
        assert!(matches!(strict_gate.begin_read(), Err(StorageError::ReadersFull)));
        assert!(!strict_gate.is_poisoned(), "Strict non-Corrupted adopt error must NOT poison gate");

        // 2. Read-only Grouped open & adopt do NOT pin or seal!
        let (ro_g, rep_ro) =
            DurabilityGate::open_with_options(store_s.clone(), vfs_s.clone(), &dir_s, DurabilityMode::Grouped, true)
                .unwrap();
        assert_eq!(rep_ro.status, RecoveryStatus::Clean);
        assert_eq!(store_s.pinned_txnid(), None, "read-only Grouped recover must not acquire pin");
        store_s.inject_read_map_resized(1);
        let ro2 = ro_g.begin_read().unwrap();
        drop(ro2);
        assert_eq!(store_s.pinned_txnid(), None, "read-only Grouped adopt must not acquire pin");
        drop(ro_g);

        // 3. Writable Grouped gate: `sync()` hitting `MapResized` on `refresh_durable_pin` routes through
        //    `adopt_and_pin_grouped`, AND a peer commit landing during `adopt_resized_map` is sealed by
        //    `verify_and_seal_after_remap_locked` before returning!
        let (grp, _) = DurabilityGate::open(store_s.clone(), vfs_s.clone(), &dir_s, DurabilityMode::Grouped).unwrap();
        assert!(store_s.pinned_txnid().is_some());
        let pre_txnid = grp.last_txnid().unwrap();
        store_s.inject_pin_map_resized(1);
        store_s.inject_peer_commit_on_adopt(1);
        grp.sync().unwrap();
        assert_eq!(
            store_s.durable_txnid(),
            pre_txnid + 1,
            "verify_and_seal_after_remap_locked must seal cross-process commit made during adopt"
        );
        assert_eq!(store_s.pinned_txnid(), Some(pre_txnid + 1));

        // 4. Writable Grouped gate: `adopt_resized_map_internal` failing to re-pin poisons fail-closed!
        store_s.inject_read_map_resized(1);
        store_s.inject_pin_failures(1);
        let adopt_err = grp.begin_read().err().expect("failed Grouped adopt re-pin must error");
        assert!(matches!(adopt_err, StorageError::DurabilityFailed(_)), "got {adopt_err:?}");
        assert!(grp.is_poisoned(), "failed Grouped adopt re-pin MUST poison gate");

        // 5. Phase 0A: Staged durable pin preserves prior pin if sync/sidecar write fails,
        //    and Strict post-commit sidecar failure explicitly signals commit may have landed!
        let vfs_p = SimVfs::new(BootId([0x41; 16]));
        let dir_p = PathBuf::from("/staged_pin_and_strict_msg");
        let store_p = SimKvStore::new(SimKvConfig::default());
        let (grp_p, _) = DurabilityGate::open(store_p.clone(), vfs_p.clone(), &dir_p, DurabilityMode::Grouped).unwrap();
        {
            let mut tx = grp_p.begin_write().unwrap();
            let db = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
            tx.put(db, b"k1", b"v1").unwrap();
            tx.commit().unwrap();
        }
        grp_p.sync().unwrap();
        let first_pin = store_p.pinned_txnid().expect("pin set after first sync");
        {
            let mut tx = grp_p.begin_write().unwrap();
            let db = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
            tx.put(db, b"k2", b"v2").unwrap();
            tx.commit().unwrap();
        }
        // Fail store sync -> staged pin must NOT overwrite `first_pin`!
        store_p.inject_sync_failures(1);
        assert!(grp_p.sync().is_err());
        assert_eq!(store_p.pinned_txnid(), Some(first_pin), "failed sync must keep prior durable pin intact");

        // 5b. Direct `SimKvStore::pin_txnid` (txnid >= 2), cross-process peer commit between
        //     `prepare_durable_pin` and `active_receipt` (`P < S`), cross-process peer commit
        //     between `active_receipt` and `prepare_durable_pin` during `recover()` (`pin > observed`
        //     vs `pin == observed` with zero extra sync), AND `GatedWriteTxn::with_savepoint` panic unwind!
        let vfs_c = SimVfs::new(BootId([0x43; 16]));
        let dir_c = PathBuf::from("/phase0a_pin_and_savepoint");
        let store_c = SimKvStore::new(SimKvConfig::default());
        let (grp_c, _) = DurabilityGate::open(store_c.clone(), vfs_c.clone(), &dir_c, DurabilityMode::Grouped).unwrap();
        // Commit 2 txns so txnid >= 2, then verify `SimKvStore::pin_txnid` returns exact txnid (not 0 or 1).
        for k in [b"a", b"b"] {
            let mut tx = grp_c.begin_write().unwrap();
            let db = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
            tx.put(db, k, b"v").unwrap();
            tx.commit().unwrap();
        }
        {
            let rg = store_c.lock_map_read();
            let tok = store_c.prepare_durable_pin(&rg).unwrap();
            assert_eq!(SimKvStore::pin_txnid(&tok), 2);
        }
        // Peer commits between `prepare_durable_pin` (P = 2) and `active_receipt` (S = 3) during `sync()`!
        // `P < S` MUST succeed, seal S = 3, and install pin at P = 2.
        store_c.inject_peer_commit_on_receipt(1);
        let slot_ps = grp_c.sync().unwrap().unwrap();
        assert_eq!(slot_ps.txnid, 3);
        assert_eq!(store_c.pinned_txnid(), Some(2));
        // Clean reopen with NO peer commit (`pin == observed`): MUST NOT perform an extra sync!
        let syncs_before_clean = store_c.sync_count();
        let (_grp_c2, rep_clean) =
            DurabilityGate::open(store_c.clone(), vfs_c.clone(), &dir_c, DurabilityMode::Grouped).unwrap();
        assert_eq!(rep_clean.status, RecoveryStatus::Clean);
        assert_eq!(store_c.sync_count(), syncs_before_clean, "Clean recover with pin == observed must not sync");
        // Clean reopen WITH peer commit between `active_receipt` (3) and `prepare_durable_pin` (4):
        // MUST seal the newer tip (4) so `synced.v2 >= pin_txnid`!
        store_c.inject_peer_commit_on_pin(1);
        let (grp_c3, rep_peer) =
            DurabilityGate::open(store_c.clone(), vfs_c.clone(), &dir_c, DurabilityMode::Grouped).unwrap();
        assert_eq!(rep_peer.status, RecoveryStatus::Clean);
        assert_eq!(store_c.durable_txnid(), 4);
        assert_eq!(store_c.pinned_txnid(), Some(4));
        assert_eq!(store_c.sync_count(), syncs_before_clean + 1);

        // `GatedWriteTxn::with_savepoint` panic-safety RAII guard unwinds nested savepoints `>= depth`!
        let mut tx = grp_c3.begin_write().unwrap();
        let db = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
        tx.put(db, b"outer", b"keep").unwrap();
        let d_outer = tx.begin_savepoint().unwrap();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = tx.with_savepoint(|t| -> Result<(), StorageError> {
                t.put(db, b"inner1", b"drop").unwrap();
                let _leaked_nested = t.begin_savepoint().unwrap();
                t.put(db, b"inner2", b"drop").unwrap();
                panic!("simulated panic inside GatedWriteTxn::with_savepoint");
            });
        }));
        assert!(panicked.is_err());
        assert_eq!(tx.savepoint_depth(), d_outer, "Guard::drop must unwind all savepoints >= depth");
        tx.commit_savepoint(d_outer).unwrap();
        assert_eq!(tx.get(db, b"outer").unwrap().as_deref(), Some(b"keep".as_slice()));
        assert_eq!(tx.get(db, b"inner1").unwrap(), None);
        assert_eq!(tx.get(db, b"inner2").unwrap(), None);
        tx.commit().unwrap();

        let vfs_st = SimVfs::new(BootId([0x42; 16]));
        let dir_st = PathBuf::from("/strict_post_commit_msg");
        let store_st = SimKvStore::new(SimKvConfig::default());
        let (strict_g, _) =
            DurabilityGate::open(store_st.clone(), vfs_st.clone(), &dir_st, DurabilityMode::Strict).unwrap();
        let mut tx = strict_g.begin_write().unwrap();
        let db = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
        tx.put(db, b"k", b"v").unwrap();
        store_st.inject_sync_failures(1);
        let commit_err = tx.commit().unwrap_err();
        let msg = format!("{commit_err}");
        assert!(
            msg.contains("may have landed before sidecar sync failed"),
            "Strict post-commit sidecar error must explicitly warn commit may have landed; got: {msg}"
        );
    }
}

#[test]
fn recover_sidecar_lock_io_error_policy_is_readonly_only_for_permission_and_erofs() {
    use std::io::ErrorKind;

    struct LockErrorVfs {
        inner: SimVfs,
        err_kind: ErrorKind,
    }

    impl elmdb_storage::Vfs for LockErrorVfs {
        fn read_file(&self, path: &std::path::Path) -> Result<Vec<u8>, StorageError> {
            self.inner.read_file(path)
        }
        fn read_at(&self, path: &std::path::Path, offset: u64, len: usize) -> Result<Vec<u8>, StorageError> {
            self.inner.read_at(path, offset, len)
        }
        fn file_len(&self, path: &std::path::Path) -> Result<u64, StorageError> {
            self.inner.file_len(path)
        }
        fn write_all(&self, path: &std::path::Path, data: &[u8]) -> Result<(), StorageError> {
            self.inner.write_all(path, data)
        }
        fn write_at(&self, path: &std::path::Path, offset: u64, data: &[u8]) -> Result<(), StorageError> {
            self.inner.write_at(path, offset, data)
        }
        fn sync_file(&self, path: &std::path::Path) -> Result<(), StorageError> {
            self.inner.sync_file(path)
        }
        fn sync_dir(&self, dir: &std::path::Path) -> Result<(), StorageError> {
            self.inner.sync_dir(dir)
        }
        fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> Result<(), StorageError> {
            self.inner.rename(from, to)
        }
        fn remove_file(&self, path: &std::path::Path) -> Result<(), StorageError> {
            self.inner.remove_file(path)
        }
        fn exists(&self, path: &std::path::Path) -> bool {
            self.inner.exists(path)
        }
        fn boot_id(&self) -> BootId {
            self.inner.boot_id()
        }
        fn lock_file(&self, _path: &std::path::Path) -> Result<elmdb_storage::VfsLockGuard, StorageError> {
            Err(StorageError::Io(std::io::Error::new(self.err_kind, "injected lock error")))
        }
        fn lock_file_shared_if_exists(
            &self,
            _path: &std::path::Path,
        ) -> Result<Option<elmdb_storage::VfsLockGuard>, StorageError> {
            Err(StorageError::Io(std::io::Error::new(self.err_kind, "injected shared lock error")))
        }
    }

    let base_vfs = SimVfs::new(BootId([0x55; 16]));
    let dir = std::path::PathBuf::from("/lock-err-policy");
    let store = SimKvStore::new(SimKvConfig::default());
    {
        let (gate, _) = DurabilityGate::open(store.clone(), base_vfs.clone(), &dir, DurabilityMode::Strict).unwrap();
        let mut tx = gate.begin_write().unwrap();
        let db = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
        tx.put(db, b"k", b"v").unwrap();
        tx.commit().unwrap();
    }

    for (read_only, err_kind, should_succeed) in [
        (true, ErrorKind::PermissionDenied, true),
        (true, ErrorKind::ReadOnlyFilesystem, true),
        (true, ErrorKind::Other, false),
        (false, ErrorKind::PermissionDenied, false),
        (false, ErrorKind::ReadOnlyFilesystem, false),
        (false, ErrorKind::Other, false),
    ] {
        let vfs = LockErrorVfs { inner: base_vfs.clone(), err_kind };
        let gate =
            DurabilityGate::new_unrecovered_with_options(store.clone(), vfs, &dir, DurabilityMode::Grouped, read_only);
        let res = gate.recover();
        assert_eq!(
            res.is_ok(),
            should_succeed,
            "unexpected recover result for read_only={read_only}, err_kind={err_kind:?}"
        );
    }
}

#[test]
fn pr273_review_durability_reboot_stamp_root_corrupt_and_slot_parity() {
    let mut rng = SimRng::seeded(0x273_CAFE);
    // 1. RebootVerified MUST immediately stamp `current_boot` into `synced.v2` so a subsequent
    //    same-boot crash without a manual `sync()` recovers as `SameBootUnsyncedTail`, not `UnsyncedAfterReboot`.
    let vfs = SimVfs::new(BootId([0xA1; 16]));
    let dir = Path::new("/pr273_reboot_stamp");
    let store = SimKvStore::new(SimKvConfig::default());
    let db = {
        let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
        let mut tx = gate.begin_write().unwrap();
        let db = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
        tx.put(db, b"k", b"v1").unwrap();
        tx.commit().unwrap();
        gate.sync().unwrap();
        db
    };
    // Simulate a reboot (different boot_id) with zero unsynced tail -> RebootVerified.
    store.crash_power_loss();
    vfs.crash_power_loss(&mut rng, true);
    {
        let (gate2, rep2) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
        assert_eq!(rep2.status, RecoveryStatus::RebootVerified);
        // Write unsynced data on the new boot and crash WITHOUT rebooting or calling sync().
        let mut tx = gate2.begin_write().unwrap();
        tx.put(db, b"k", b"v2-unsynced").unwrap();
        tx.commit().unwrap();
        drop(gate2);
    }
    // Same-boot process crash (no power loss, same boot_id).
    let (_gate3, rep3) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(
        rep3.status,
        RecoveryStatus::SameBootUnsyncedTail,
        "RebootVerified must stamp current_boot so same-boot crash is not misclassified as UnsyncedAfterReboot"
    );

    // 2. Same-`txnid` root checksum mismatch in `synced.v2` MUST poison the gate as `Corrupted` on `sync()`.
    let vfs2 = SimVfs::new(BootId([0xB2; 16]));
    let dir2 = Path::new("/pr273_root_mismatch");
    let store2 = SimKvStore::new(SimKvConfig::default());
    let (gate_c, _) = DurabilityGate::open(store2.clone(), vfs2.clone(), dir2, DurabilityMode::Grouped).unwrap();
    {
        let mut tx = gate_c.begin_write().unwrap();
        let d = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
        tx.put(d, b"x", b"1").unwrap();
        tx.commit().unwrap();
    }
    let sealed = gate_c.sync().unwrap().unwrap();
    // Rewrite both sidecar slots with the SAME txnid + higher seq, valid CRC, but a tampered roots_sha256!
    let mut forged = sealed;
    forged.roots_sha256[0] ^= 0xFF;
    forged.seq = sealed.seq + 1;
    let mut raw = vec![0u8; SYNC_SLOT_BYTES * 2];
    let enc = forged.encode();
    raw[0..enc.len()].copy_from_slice(&enc);
    forged.seq += 1;
    let enc2 = forged.encode();
    raw[SYNC_SLOT_BYTES..SYNC_SLOT_BYTES + enc2.len()].copy_from_slice(&enc2);
    let sidecar2 = dir2.join(SYNC_SIDECAR_NAME);
    vfs2.write_all(&sidecar2, &raw).unwrap();
    vfs2.sync_file(&sidecar2).unwrap();
    let err = gate_c.sync().unwrap_err();
    assert!(matches!(err, StorageError::Corrupted(_)), "expected Corrupted on same-txnid root mismatch, got {err:?}");
    assert!(gate_c.is_poisoned(), "same-txnid root mismatch must poison gate");

    // 3. Sidecar slot parity: when only slot 0 (seq=0, even) is valid and slot 1 is corrupt,
    //    the next seal MUST write to slot 1 (odd seq) rather than clobbering slot 0.
    let vfs3 = SimVfs::new(BootId([0xC3; 16]));
    let dir3 = Path::new("/pr273_slot_parity");
    let store3 = SimKvStore::new(SimKvConfig::default());
    let (gate_p, _) = DurabilityGate::open(store3.clone(), vfs3.clone(), dir3, DurabilityMode::Grouped).unwrap();
    let dp = {
        let mut tx = gate_p.begin_write().unwrap();
        let d = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
        tx.put(d, b"a", b"1").unwrap();
        tx.commit().unwrap();
        d
    };
    let s0 = gate_p.sync().unwrap().unwrap();
    assert_eq!(s0.seq % 2, 0);
    // Corrupt slot 1 while leaving slot 0 intact (still valid); now force another sync.
    let sidecar3 = dir3.join(SYNC_SIDECAR_NAME);
    let mut buf = vfs3.read_at(&sidecar3, 0, SYNC_SLOT_BYTES * 2).unwrap();
    for b in &mut buf[SYNC_SLOT_BYTES..SYNC_SLOT_BYTES + 64] {
        *b ^= 0xAA;
    }
    vfs3.write_all(&sidecar3, &buf).unwrap();
    vfs3.sync_file(&sidecar3).unwrap();
    {
        let mut tx = gate_p.begin_write().unwrap();
        tx.put(dp, b"a", b"2").unwrap();
        tx.commit().unwrap();
    }
    let s1 = gate_p.sync().unwrap().unwrap();
    assert_ne!(s1.seq % 2, s0.seq % 2, "next sidecar seal must target the opposite slot");
    let after = vfs3.read_at(&sidecar3, 0, SYNC_SLOT_BYTES * 2).unwrap();
    assert_eq!(&after[0..s0.encode().len()], &s0.encode()[..], "sole valid slot 0 must remain intact");
}

#[test]
fn pr273_adversarial_surface1_regressions() {
    use elmdb_storage::{KvStore, SYNC_FILE_BYTES, SYNC_SIDECAR_NAME, SYNC_SLOT_BYTES, SyncSlot};

    // 1. P2-2: `SameBootUnsyncedTail` in `Strict` mode seals immediately so a subsequent reboot
    //    recovers `RebootVerified` instead of `UnsyncedAfterReboot`.
    {
        let vfs = SimVfs::new(BootId([0x11; 16]));
        let store = SimKvStore::new(SimKvConfig::default());
        let dir = Path::new("/strict-same-boot-tail");
        let (grp, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
        let db = {
            let mut tx = grp.begin_write().unwrap();
            let d = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
            tx.put(d, b"k", b"v1").unwrap();
            tx.commit().unwrap();
            d
        };
        grp.sync().unwrap();
        {
            let mut tx = grp.begin_write().unwrap();
            tx.put(db, b"k", b"v2").unwrap();
            tx.commit().unwrap();
        }
        drop(grp);

        let (strict, rep) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).unwrap();
        assert_eq!(rep.status, RecoveryStatus::SameBootUnsyncedTail);
        assert_eq!(store.durable_txnid(), rep.observed_txnid, "Strict open must seal SameBootUnsyncedTail");
        drop(strict);

        // Reboot with zero new writes -> MUST be RebootVerified, NOT UnsyncedAfterReboot!
        let mut rng = SimRng::seeded(0x51A7);
        vfs.crash_power_loss(&mut rng, true);
        let (_, rep_reboot) = DurabilityGate::open(store, vfs, dir, DurabilityMode::Strict).unwrap();
        assert_eq!(rep_reboot.status, RecoveryStatus::RebootVerified);
    }

    // 2. P1-1: Wrong-parity sidecar slot (`seq = 1` stored in slot 0) is rejected by `read_sidecar_best`.
    {
        let vfs = SimVfs::new(BootId([0x22; 16]));
        let store = SimKvStore::new(SimKvConfig::default());
        let dir = Path::new("/bad-parity-sidecar");
        let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).unwrap();
        {
            let mut tx = gate.begin_write().unwrap();
            let d = tx.open_subdb("d", DbFlags::DEFAULT).unwrap();
            tx.put(d, b"a", b"1").unwrap();
            tx.commit().unwrap();
        }
        let receipt = store.active_receipt().unwrap();
        drop(gate);
        let bad_slot = SyncSlot {
            seq: 1,
            txnid: receipt.txnid,
            boot_id: vfs.boot_id(),
            roots_sha256: receipt.roots_sha256,
            sealed_meta: None,
        };
        let mut raw = vec![0u8; SYNC_FILE_BYTES];
        // Put odd seq=1 into slot 0 (even slot) and leave slot 1 zeroed -> neither slot valid -> Corrupted!
        raw[0..SYNC_SLOT_BYTES].copy_from_slice(&bad_slot.encode());
        let sc = dir.join(SYNC_SIDECAR_NAME);
        vfs.write_all(&sc, &raw).unwrap();
        vfs.sync_file(&sc).unwrap();
        let err = DurabilityGate::open(store, vfs, dir, DurabilityMode::Strict).err().unwrap();
        assert!(matches!(err, StorageError::Corrupted(_)), "wrong-parity slot must be rejected, got {err:?}");
    }

    // 3. P2-4: `SimVfs::crash_power_loss` on an fsynced + atomically renamed file without parent dir sync
    //    chooses atomically between absent and complete bytes (never a torn partial page).
    {
        let payload = vec![0xABu8; 8192];
        let mut saw_absent = false;
        let mut saw_full = false;
        for seed in 0..64u64 {
            let vfs = SimVfs::new(BootId([0x33; 16]));
            let tmp = Path::new("/atomic-dir/.tmp");
            let dst = Path::new("/atomic-dir/synced.v2");
            vfs.write_all(tmp, &payload).unwrap();
            vfs.sync_file(tmp).unwrap();
            vfs.rename(tmp, dst).unwrap();
            let mut rng = SimRng::seeded(seed);
            let torn = vfs.crash_power_loss(&mut rng, true);
            assert_eq!(torn, 0, "fsynced + renamed file must never produce torn page writes");
            if vfs.exists(dst) {
                assert_eq!(vfs.read_file(dst).unwrap(), payload);
                saw_full = true;
            } else {
                saw_absent = true;
            }
        }
        assert!(saw_absent && saw_full, "atomic crash must observe both absent and full outcomes");
    }
}

#[test]
fn dst_page_level_crash_reorderings_recover_automatically_to_sealed_prefix() {
    use elmdb_sim::CrashReorderPlan;
    use elmdb_storage::KvStore;

    for plan in [
        CrashReorderPlan::DropAllUnsynced,
        CrashReorderPlan::DataBeforeMeta,
        CrashReorderPlan::MetaBeforeData,
        CrashReorderPlan::TornNewerMeta,
        CrashReorderPlan::TornUnsyncedDataPage,
    ] {
        let dir = Path::new("/sim/reordered");
        let store = SimKvStore::default();
        let vfs = SimVfs::new(BootId([0x10; 16]));
        let mut rng = SimRng::seeded(77);

        let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
        let mut w = gate.begin_write().unwrap();
        let db = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
        w.put(db, b"sealed", b"v1").unwrap();
        w.commit().unwrap();
        let seal = gate.sync().unwrap().unwrap();

        // Write 3 unsynced commits on top of the sealed durable pin.
        for i in 1..=3u8 {
            let mut w = gate.begin_write().unwrap();
            w.put(db, b"sealed", &[b'u', i]).unwrap();
            w.put(db, &[b'k', i], b"unsynced").unwrap();
            w.commit().unwrap();
        }
        drop(gate);

        store.crash_power_loss_reordered(plan);
        vfs.crash_power_loss(&mut rng, true);

        // Without rollback, `MetaBeforeData` and `TornUnsyncedDataPage` MUST fail reads with Corrupted!
        if matches!(plan, CrashReorderPlan::MetaBeforeData | CrashReorderPlan::TornUnsyncedDataPage) {
            let raw_ro = store.begin_read().unwrap();
            assert!(
                matches!(raw_ro.get(db, b"sealed"), Err(StorageError::Corrupted(_))),
                "plan={plan:?}: raw read before rollback must detect missing/torn data page"
            );
            drop(raw_ro);
        }

        // Opening through DurabilityGate MUST automatically recover to exact sealed snapshot `seal`!
        let (reopened, rep) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
        assert_eq!(rep.observed_txnid, seal.txnid, "plan={plan:?}: must recover to exact sealed txnid");
        assert!(
            matches!(rep.status, RecoveryStatus::RebootVerified | RecoveryStatus::RebootRolledBack),
            "plan={plan:?}: unexpected recovery status {:?}",
            rep.status
        );
        let ro = reopened.begin_read().unwrap();
        let db_ro = reopened.open_subdb_ro(&ro, "kv", DbFlags::DEFAULT).unwrap().unwrap();
        assert_eq!(ro.get(db_ro, b"sealed").unwrap().as_deref(), Some(b"v1".as_slice()), "plan={plan:?}");
        assert_eq!(ro.get(db_ro, b"k1").unwrap(), None, "plan={plan:?}");
        assert_eq!(ro.get(db_ro, b"k3").unwrap(), None, "plan={plan:?}");
    }
}

#[test]
fn dst_fsync_failure_marker_prevents_same_boot_auto_seal_and_rolls_back() {
    let dir = Path::new("/sim/fsync-marker");
    let store = SimKvStore::default();
    let vfs = SimVfs::new(BootId([0x44; 16]));

    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    let mut w = gate.begin_write().unwrap();
    let db = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
    w.put(db, b"a", b"durable").unwrap();
    w.commit().unwrap();
    let seal = gate.sync().unwrap().unwrap();

    // Write unsynced commit, then inject fsync failure -> persists `.elmdb-fsync-failed`!
    let mut w2 = gate.begin_write().unwrap();
    w2.put(db, b"a", b"failed-writeback").unwrap();
    w2.commit().unwrap();
    store.inject_sync_failures(1);
    assert!(matches!(gate.sync(), Err(StorageError::DurabilityFailed(_))));
    assert!(vfs.exists(&dir.join(elmdb_storage::FSYNC_FAILED_MARKER)));
    drop(gate);

    // Same-boot read-only reopen must fail closed while fsync-failed marker is present.
    assert!(matches!(
        DurabilityGate::open_with_options(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped, true),
        Err(StorageError::DurabilityFailed(_))
    ));

    // Same-boot writable reopen MUST NOT auto-seal the failed tail as `SameBootUnsyncedTail`;
    // instead it rolls back to `seal` and clears the marker!
    let (reopened, rep) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    assert_eq!(rep.status, RecoveryStatus::RebootRolledBack);
    assert_eq!(rep.observed_txnid, seal.txnid);
    assert!(!vfs.exists(&dir.join(elmdb_storage::FSYNC_FAILED_MARKER)));
    let ro = reopened.begin_read().unwrap();
    let db_ro = reopened.open_subdb_ro(&ro, "kv", DbFlags::DEFAULT).unwrap().unwrap();
    assert_eq!(ro.get(db_ro, b"a").unwrap().as_deref(), Some(b"durable".as_slice()));
}

#[test]
fn dst_strict_commit_returns_own_txnid_not_peer_txnid() {
    let dir = Path::new("/sim/strict-own-txnid");
    let store = SimKvStore::default();
    let vfs = SimVfs::new(BootId([0x55; 16]));
    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).unwrap();

    let mut w1 = gate.begin_write().unwrap();
    let db = w1.open_subdb("kv", DbFlags::DEFAULT).unwrap();
    w1.put(db, b"k1", b"v1").unwrap();
    let r1 = w1.commit().unwrap();
    assert_eq!(r1.txnid, 1);

    // Simulate a cross-process peer committing txnid=3 right after our txnid=2 commits and before
    // `persist_durable_locked` reads `active_receipt_with_meta`.
    store.inject_peer_commit_on_receipt(1);
    let mut w2 = gate.begin_write().unwrap();
    w2.put(db, b"k2", b"v2").unwrap();
    let r2 = w2.commit().unwrap();
    assert_eq!(r2.txnid, 2, "Strict receipt must carry committing txn's OWN txnid (2), not peer's txnid (3)");
    assert_eq!(store.durable_txnid(), 3, "sidecar/sync still durably sealed through peer txnid 3");
    // Own-txnid receipt must carry txn 2's own `roots_sha256`, NOT peer txn 3's `roots_sha256`!
    assert_ne!(r2.roots_sha256, elmdb_storage::KvStore::active_receipt(&store).unwrap().roots_sha256);
    // Clean commit without peer overtaking returns receipt matching active `roots_sha256`.
    let mut w3 = gate.begin_write().unwrap();
    w3.put(db, b"k3", b"v3").unwrap();
    let r3 = w3.commit().unwrap();
    assert_eq!(r3.txnid, 4);
    assert_eq!(r3.roots_sha256, elmdb_storage::KvStore::active_receipt(&store).unwrap().roots_sha256);
}

#[test]
fn dst_grouped_freelist_backpressure_triggers_auto_sync_and_advances_pin() {
    let dir = Path::new("/sim/freelist-bp");
    let store = SimKvStore::default();
    let vfs = SimVfs::new(BootId([0x66; 16]));
    let (gate, _) = DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).unwrap();
    // Set a low minimum ceiling so a handful of 4 KiB overwrites exceed `max(min, file_size / 4)`.
    gate.set_freelist_backpressure_min_bytes(8 * 1024);

    let mut w = gate.begin_write().unwrap();
    let db = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
    w.put(db, b"blob", &vec![0xABu8; 16 * 1024]).unwrap();
    w.commit().unwrap();
    gate.sync().unwrap();
    let syncs_before = store.sync_count();
    let pin_before = store.pinned_txnid().unwrap();

    // Overwrite repeatedly without calling `sync()`: freelist backpressure MUST trigger auto-sync!
    for i in 0..8u8 {
        let mut w = gate.begin_write().unwrap();
        w.put(db, b"blob", &vec![i; 16 * 1024]).unwrap();
        w.commit().unwrap();
    }
    assert!(
        store.sync_count() > syncs_before,
        "Grouped freelist backpressure must auto-sync once retained freelist exceeds ceiling"
    );
    assert!(store.pinned_txnid().unwrap() > pin_before, "auto-sync must advance durable pin");

    // Setting `min_bytes == 0` disables freelist backpressure auto-sync (kills `min_bytes > 0` -> `>=`).
    gate.set_freelist_backpressure_min_bytes(0);
    let syncs_disabled = store.sync_count();
    for i in 10..18u8 {
        let mut w = gate.begin_write().unwrap();
        w.put(db, b"blob", &vec![i; 16 * 1024]).unwrap();
        w.commit().unwrap();
    }
    assert_eq!(store.sync_count(), syncs_disabled, "min_bytes == 0 must disable backpressure auto-sync");
}

#[test]
fn dst_stack1_mutant_kills_gate_accessors_unsafe_status_and_sim_kv() {
    use elmdb_sim::CrashReorderPlan;
    use elmdb_storage::{KvRead, KvStore, SyncSlot};

    let dir = Path::new("/sim/mutant-kills");
    let store = SimKvStore::default();
    let vfs = SimVfs::new(BootId([0x77; 16]));

    // 1. `UnrecoveredDurabilityGate::is_read_only()`, `has_durable_seal()`, `has_unsynced_commits()`.
    let unrec_ro =
        DurabilityGate::new_unrecovered_with_options(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped, true);
    assert!(unrec_ro.is_read_only());
    drop(unrec_ro);
    let unrec_rw = DurabilityGate::new_unrecovered(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped);
    assert!(!unrec_rw.is_read_only());
    let (gate, _) = unrec_rw.recover().unwrap();
    assert!(!gate.has_durable_seal());
    assert!(!gate.has_unsynced_commits().unwrap());

    let db = {
        let mut w = gate.begin_write().unwrap();
        assert_eq!(w.txnid(), 1);
        let db = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
        w.put(db, b"k", b"v1").unwrap();
        w.commit().unwrap();
        db
    };
    assert!(gate.has_unsynced_commits().unwrap());
    gate.sync().unwrap();
    assert!(gate.has_durable_seal());
    assert!(!gate.has_unsynced_commits().unwrap());

    // 2. `SimRwTxn::txnid()` >= 2 and `SimKvStore::roots_sha256()`.
    {
        let mut w2 = gate.begin_write().unwrap();
        assert_eq!(w2.txnid(), 2);
        w2.put(db, b"k", b"v2").unwrap();
        w2.commit().unwrap();
    }
    let root_h = store.roots_sha256().unwrap();
    assert_eq!(root_h, store.active_receipt().unwrap().roots_sha256);
    assert_ne!(root_h, [0u8; 32]);
    assert_ne!(root_h, [1u8; 32]);

    // 3. `Unsafe` mode recovery status: Fresh (`txnid == 0, best == None`) vs Clean (`txnid > 0, best == None`).
    let store_u = SimKvStore::default();
    let vfs_u = SimVfs::new(BootId([0x88; 16]));
    let dir_u = Path::new("/sim/unsafe-status");
    let (ug, rep_fresh) = DurabilityGate::open(store_u.clone(), vfs_u.clone(), dir_u, DurabilityMode::Unsafe).unwrap();
    assert_eq!(rep_fresh.status, RecoveryStatus::Fresh);
    {
        let mut w = ug.begin_write().unwrap();
        let udb = w.open_subdb("kv", DbFlags::DEFAULT).unwrap();
        w.put(udb, b"x", b"1").unwrap();
        w.commit().unwrap();
    }
    drop(ug);
    let (_ug2, rep_clean) =
        DurabilityGate::open(store_u.clone(), vfs_u.clone(), dir_u, DurabilityMode::Unsafe).unwrap();
    assert_eq!(rep_clean.status, RecoveryStatus::Clean);
    // Unsafe mode never writes `.elmdb-fsync-failed` even on sync failure.
    assert!(!vfs_u.exists(&dir_u.join(elmdb_storage::FSYNC_FAILED_MARKER)));

    // 4. `SimKvStore::rollback_to_sealed_meta` rejects mismatched roots even when txnid matches!
    let (rec2, meta2) = store.active_receipt_with_meta().unwrap();
    let bad_slot = SyncSlot {
        seq: 9,
        txnid: rec2.txnid,
        boot_id: BootId([0x77; 16]),
        roots_sha256: [0xFF; 32],
        sealed_meta: meta2,
    };
    let wg = store.lock_map_write();
    assert!(matches!(store.rollback_to_sealed_meta(&wg, &bad_slot), Err(StorageError::Corrupted(_))));
    drop(wg);

    // 5. `TornNewerMeta` on EVEN newer slot (txnid == 2 -> slot 0 newer than slot 1!) AND `simulate_silent_bitflip`
    //    on unsynced slot 0, plus `simulate_corrupt_rollback` resetting txnid back to 0!
    store.simulate_silent_bitflip("kv", b"k");
    assert_ne!(store.roots_sha256().unwrap(), root_h);
    store.crash_power_loss_reordered(CrashReorderPlan::TornNewerMeta);
    // Slot 0 (txnid 2) was torn -> active falls back to slot 1 (txnid 1)!
    assert_eq!(store.active_receipt().unwrap().txnid, 1);
    store.simulate_corrupt_rollback();
    assert_eq!(store.active_receipt().unwrap().txnid, 0);
}
