//! Model 2 (`durability_model`): Shuttle concurrency model over real
//! `elmdb_storage::DurabilityGate<SimKvStore, SimVfs>`.
//!
//! Verifies:
//! - Concurrent Grouped commits, `sync()`, and `grow_map()` / `adopt_resized_map()` preserve
//!   monotonic `txnid`, durable-pin protection (`pinned_txnid <= durable_txnid`), and crash safety
//!   across 3+ post-remap unsynced commits (`D+1..D+3`, triggering `SimKvStore`'s freelist-reuse check).
//! - Automatic reboot meta-page rollback restores the last sealed snapshot cleanly without any
//!   manual acknowledgement step.
//! - Permanent fail-stop poisoning on sync failure blocks all subsequent concurrent readers,
//!   writers, and syncers with `StorageError::Poisoned`.
//! - Concurrent peer commits between `prepare_durable_pin` and `active_receipt`, plus `MapResized`
//!   and `peer_commit_on_adopt` races, retry cleanly without ever leaving `pinned > sealed`.

use std::path::Path;

use elmdb_storage::locks::model::{Arc, AtomicBool, Ordering, explore, thread};
use elmdb_storage::{BootId, DbFlags, DurabilityGate, DurabilityMode, KvRead, KvStore, RecoveryStatus, StorageError};

use crate::{SimKvConfig, SimKvStore, SimRng, SimVfs};

fn fresh_grouped_gate() -> (SimKvStore, SimVfs, Arc<DurabilityGate<SimKvStore, SimVfs>>) {
    let store = SimKvStore::new(SimKvConfig::default());
    let vfs = SimVfs::new(BootId([0xA1; 16]));
    let (gate, report) = DurabilityGate::open(store.clone(), vfs.clone(), "/sim-db", DurabilityMode::Grouped)
        .expect("fresh grouped open");
    assert_eq!(report.status, RecoveryStatus::Fresh);
    (store, vfs, Arc::new(gate))
}

#[test]
fn grouped_concurrent_writes_sync_and_remap_preserve_pin_and_crash_safety() {
    explore(|| {
        let (store, vfs, gate) = fresh_grouped_gate();

        // Seed subdb and initial durable commit so Grouped mode holds a live durable pin.
        {
            let mut w = gate.begin_write().expect("seed write");
            let db = w.open_subdb("data", DbFlags::DEFAULT).expect("open subdb");
            w.put(db, b"seed", b"v0").expect("put seed");
            w.commit().expect("commit seed");
        }
        let seed_slot = gate.sync().expect("seed sync").expect("grouped slot");
        assert!(store.pinned_txnid().is_some_and(|p| p <= seed_slot.txnid));

        let t_w1 = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let mut w = gate.begin_write().expect("w1");
                let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
                w.put(db, b"k1", b"v1").expect("put k1");
                w.commit().expect("commit k1")
            })
        };

        let t_sync = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || gate.sync().expect("concurrent sync"))
        };

        let t_grow = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || gate.grow_map(None).expect("concurrent grow_map"))
        };

        let r1 = t_w1.join().unwrap();
        let _s = t_sync.join().unwrap();
        let new_size = t_grow.join().unwrap();

        assert!(r1.txnid >= 2);
        assert!(new_size >= SimKvConfig::default().map_size * 2);
        // After sync + grow_map, Grouped mode must ALWAYS still hold a durable pin <= durable_txnid!
        let durable = store.durable_txnid();
        assert!(
            store.pinned_txnid().is_some_and(|p| p <= durable),
            "Grouped durable pin {:?} must be present and <= durable_txnid {durable}",
            store.pinned_txnid()
        );

        // Perform 3 unsynced commits (D+1, D+2, D+3) and simulate sudden power loss + reboot:
        // 3 unsynced commits cross SimKvStore's `freed_at + 2` freelist-reuse threshold, proving
        // the durable pin genuinely protected durable pages across concurrent sync & remap!
        for i in 0..3u8 {
            let mut w = gate.begin_write().expect("post-remap write");
            let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
            w.put(db, &[b'x', i], b"unsynced").expect("put");
            w.commit().expect("commit");
        }
        let mut rng = SimRng::seeded(7);
        store.crash_power_loss();
        let _ = vfs.crash_power_loss(&mut rng, true);

        let (reopened, report) =
            DurabilityGate::open(store.clone(), vfs.clone(), "/sim-db", DurabilityMode::Grouped).expect("reopen");
        assert!(
            matches!(report.status, RecoveryStatus::RebootVerified | RecoveryStatus::Clean),
            "unexpected recovery status after pinned crash: {:?}",
            report.status
        );
        let ro = reopened.begin_read().expect("read after crash");
        let db = reopened.open_subdb_ro(&ro, "data", DbFlags::DEFAULT).expect("open ro").expect("exists");
        assert_eq!(ro.get(db, b"seed").expect("get seed").as_deref(), Some(&b"v0"[..]));
    });
}

#[test]
fn reboot_auto_rollback_restores_sealed_snapshot_and_allows_concurrent_ops() {
    explore(|| {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([0x11; 16]));
        {
            let (gate, _) =
                DurabilityGate::open(store.clone(), vfs.clone(), "/sim-db", DurabilityMode::Grouped).expect("open");
            let mut w = gate.begin_write().expect("write");
            let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
            w.put(db, b"a", b"1").expect("put");
            w.commit().expect("commit");
            gate.sync().expect("seal a");

            // Unsynced tail commit before reboot: must be automatically rolled back!
            let mut w2 = gate.begin_write().expect("write2");
            w2.put(db, b"unsynced", b"dropped").expect("put2");
            w2.commit().expect("commit2");
        }
        let mut rng = SimRng::seeded(19);
        let _ = vfs.crash_power_loss(&mut rng, true);

        let (gate, report) =
            DurabilityGate::open(store.clone(), vfs.clone(), "/sim-db", DurabilityMode::Grouped).expect("reopen");
        assert_eq!(report.status, RecoveryStatus::RebootRolledBack);

        let gate = Arc::new(gate);
        let t_reader = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let ro = gate.begin_read().expect("read after auto rollback");
                let db = gate.open_subdb_ro(&ro, "data", DbFlags::DEFAULT).expect("open ro").expect("exists");
                assert_eq!(ro.get(db, b"a").expect("get a").as_deref(), Some(b"1".as_slice()));
                assert_eq!(ro.get(db, b"unsynced").expect("get unsynced"), None);
            })
        };
        let t_writer = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let mut w = gate.begin_write().expect("write after auto rollback");
                let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
                w.put(db, b"b", b"2").expect("put");
                w.commit().expect("commit");
            })
        };
        let t_syncer = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let slot = gate.sync().expect("sync after auto rollback");
                assert!(slot.is_some(), "post-rollback sync must seal sidecar");
            })
        };

        t_reader.join().unwrap();
        t_writer.join().unwrap();
        t_syncer.join().unwrap();
    });
}

#[test]
fn sync_failure_permanently_poisons_concurrent_readers_and_writers() {
    explore(|| {
        let (store, _vfs, gate) = fresh_grouped_gate();
        {
            let mut w = gate.begin_write().expect("seed");
            let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
            w.put(db, b"k", b"v").expect("put");
            w.commit().expect("commit");
        }
        store.inject_sync_failures(1);

        let sync_failed = Arc::new(AtomicBool::new(false));

        let t_sync = {
            let gate = Arc::clone(&gate);
            let sync_failed = Arc::clone(&sync_failed);
            thread::spawn(move || {
                let err = gate.sync().expect_err("injected sync failure must fail");
                assert!(matches!(err, StorageError::DurabilityFailed(_) | StorageError::Poisoned(_)));
                sync_failed.store(true, Ordering::SeqCst);
            })
        };

        let t_reader = {
            let gate = Arc::clone(&gate);
            let sync_failed = Arc::clone(&sync_failed);
            thread::spawn(move || {
                let already_poisoned = sync_failed.load(Ordering::SeqCst);
                match gate.begin_read() {
                    Ok(_ro) => {
                        assert!(!already_poisoned, "reader begun AFTER sync failure poisoned gate must fail closed");
                    }
                    Err(StorageError::Poisoned(_)) => {}
                    Err(other) => panic!("unexpected reader error: {other:?}"),
                }
            })
        };

        let t_writer = {
            let gate = Arc::clone(&gate);
            let sync_failed = Arc::clone(&sync_failed);
            thread::spawn(move || {
                let already_poisoned = sync_failed.load(Ordering::SeqCst);
                match gate.begin_write() {
                    Ok(mut w) => {
                        assert!(!already_poisoned, "writer begun AFTER sync failure poisoned gate must fail closed");
                        let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
                        w.put(db, b"k2", b"v2").expect("put");
                        match w.commit() {
                            Ok(_) | Err(StorageError::Poisoned(_)) => {}
                            Err(other) => panic!("unexpected commit error: {other:?}"),
                        }
                    }
                    Err(StorageError::Poisoned(_)) => {}
                    Err(other) => panic!("unexpected writer error: {other:?}"),
                }
            })
        };

        t_sync.join().unwrap();
        t_reader.join().unwrap();
        t_writer.join().unwrap();

        assert!(gate.is_poisoned(), "gate must stay permanently poisoned");
        assert!(matches!(gate.begin_read(), Err(StorageError::Poisoned(_))));
        assert!(matches!(gate.begin_write(), Err(StorageError::Poisoned(_))));
        assert!(matches!(gate.sync(), Err(StorageError::Poisoned(_))));
    });
}

#[test]
fn grouped_pin_race_and_map_resized_retries_safely_under_concurrency() {
    explore(|| {
        let (store, _vfs, gate) = fresh_grouped_gate();
        {
            let mut w = gate.begin_write().expect("seed");
            let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
            w.put(db, b"k0", b"v0").expect("put");
            w.commit().expect("commit");
        }
        // Phase 1: Inject ONLY a peer commit between `prepare_durable_pin` (P) and `active_receipt` (S)
        // so `persist_durable_locked` genuinely exercises the `P <= S` pin-before-receipt path!
        store.inject_peer_commit_on_receipt(1);

        let t_sync = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || gate.sync().expect("sync must seal P <= S cleanly"))
        };

        let t_writer = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let mut w = gate.begin_write().expect("concurrent write");
                let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
                w.put(db, b"k1", b"v1").expect("put");
                w.commit().expect("commit")
            })
        };

        let slot = t_sync.join().unwrap().expect("grouped sync slot");
        let _ = t_writer.join().unwrap();

        let pinned = store.pinned_txnid().expect("pin must be installed after sync");
        assert!(pinned <= slot.txnid, "pin {pinned} must never exceed sealed txnid {}", slot.txnid);

        // Phase 2: Inject `MapResized` on pin + peer commit on adopt under concurrent writer activity,
        // proving `adopt_and_pin_grouped` retries cleanly and still leaves `pinned <= sealed`!
        store.inject_pin_map_resized(1);
        store.inject_peer_commit_on_adopt(1);
        let t_sync2 = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || gate.sync().expect("sync after MapResized + peer commit on adopt").expect("slot2"))
        };
        let t_writer2 = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let mut w = gate.begin_write().expect("concurrent write during adopt");
                let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
                w.put(db, b"k2", b"v2").expect("put");
                w.commit().expect("commit")
            })
        };
        let slot2 = t_sync2.join().unwrap();
        let _ = t_writer2.join().unwrap();
        let pinned2 = store.pinned_txnid().expect("pin after adopt");
        assert!(pinned2 <= slot2.txnid, "pin {pinned2} must never exceed sealed txnid {}", slot2.txnid);
    });
}

#[test]
fn fresh_grouped_grow_map_pins_before_releasing_map_read_under_racing_writes() {
    explore(|| {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([0x71; 16]));
        let dir = Path::new("/sim-fresh-grow-race");
        let (gate, rep) =
            DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Grouped).expect("fresh open");
        assert_eq!(rep.status, RecoveryStatus::Fresh);
        assert_eq!(store.pinned_txnid(), Some(0), "Fresh Grouped open must pin txnid 0");
        let gate = Arc::new(gate);

        // Commit 1 unsynced txn on the Fresh DB, then race `grow_map` against 3 concurrent commits
        // so that if Phase 1 failed to install a durable pin before releasing `MapGate::read`, the
        // 3 racing commits could advance past LMDB's freelist reuse threshold before Phase 2.
        let db = {
            let mut w = gate.begin_write().expect("seed write");
            let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
            w.put(db, b"seed", b"v0").expect("put");
            w.commit().expect("commit");
            db
        };

        let t_grow = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || gate.grow_map(Some(128 * 1024 * 1024)).expect("grow_map must succeed"))
        };
        let t_writers = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                for i in 0u8..3 {
                    let mut w = gate.begin_write().expect("racing write");
                    w.put(db, &[b'r', i], &[i]).expect("put");
                    w.commit().expect("commit");
                }
            })
        };

        let _ = t_grow.join().unwrap();
        t_writers.join().unwrap();

        let durable = store.durable_txnid();
        let pinned = store.pinned_txnid().expect("Grouped DB must remain pinned after grow_map");
        assert!(durable >= 1, "grow_map must seal seed commit");
        assert!(pinned <= durable, "pin {pinned} must never exceed durable txnid {durable}");
    });
}

#[test]
fn strict_commit_and_adopt_resized_map_maintain_linearizability() {
    explore(|| {
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([0x82; 16]));
        let dir = Path::new("/sim-strict-adopt");
        let (gate, _) =
            DurabilityGate::open(store.clone(), vfs.clone(), dir, DurabilityMode::Strict).expect("strict open");
        let gate = Arc::new(gate);

        let db = {
            let mut w = gate.begin_write().expect("init write");
            let db = w.open_subdb("data", DbFlags::DEFAULT).expect("subdb");
            w.put(db, b"init", b"1").expect("put");
            w.commit().expect("strict commit");
            db
        };

        store.inject_read_map_resized(1);
        let t_read = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let ro = gate.begin_read().expect("begin_read adopts MapResized");
                assert_eq!(ro.get(db, b"init").unwrap().as_deref(), Some(b"1".as_slice()));
            })
        };
        let t_write = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let mut w = gate.begin_write().expect("strict write");
                w.put(db, b"k2", b"2").expect("put");
                let r = w.commit().expect("strict commit");
                assert!(r.txnid >= 2);
            })
        };
        t_read.join().unwrap();
        t_write.join().unwrap();
        assert_eq!(store.durable_txnid(), gate.last_txnid().unwrap());
    });
}

#[test]
fn commit_io_and_corruption_poisoning_respects_durability_mode() {
    explore(|| {
        // 1. Strict mode poisons on StorageError::Io and StorageError::Corrupted during commit_raw.
        for inject_corrupted in [false, true] {
            let store = SimKvStore::new(SimKvConfig::default());
            let vfs = SimVfs::new(BootId([0x91; 16]));
            let (gate, _) =
                DurabilityGate::open(store.clone(), vfs, Path::new("/sim-commit-poison"), DurabilityMode::Strict)
                    .expect("strict open");
            let gate = Arc::new(gate);

            let db = {
                let mut w = gate.begin_write().expect("init");
                let db = w.open_subdb("d", DbFlags::DEFAULT).expect("subdb");
                w.put(db, b"a", b"1").expect("put");
                w.commit().expect("commit");
                db
            };

            if inject_corrupted {
                store.inject_commit_corruption_failures(1);
            } else {
                store.inject_commit_io_failures(1);
            }

            let t_fail = {
                let gate = Arc::clone(&gate);
                thread::spawn(move || {
                    let mut w = gate.begin_write().expect("begin write");
                    w.put(db, b"b", b"2").expect("put");
                    let err = w.commit().expect_err("injected commit failure must error");
                    if inject_corrupted {
                        assert!(matches!(err, StorageError::Corrupted(_)), "expected Corrupted, got {err:?}");
                    } else {
                        assert!(
                            matches!(err, StorageError::DurabilityFailed(_)),
                            "expected DurabilityFailed, got {err:?}"
                        );
                    }
                })
            };
            let t_probe = {
                let gate = Arc::clone(&gate);
                thread::spawn(move || {
                    let _ = gate.begin_read();
                })
            };
            t_fail.join().unwrap();
            t_probe.join().unwrap();

            assert!(gate.is_poisoned(), "Strict gate must be poisoned after commit error");
            assert!(gate.begin_read().is_err(), "poisoned gate must reject reads");
        }

        // 2. Unsafe mode surfaces the error WITHOUT poisoning the gate.
        let store = SimKvStore::new(SimKvConfig::default());
        let vfs = SimVfs::new(BootId([0x92; 16]));
        let (gate, _) =
            DurabilityGate::open(store.clone(), vfs, Path::new("/sim-unsafe-commit"), DurabilityMode::Unsafe)
                .expect("unsafe open");
        let gate = Arc::new(gate);
        let db = {
            let mut w = gate.begin_write().expect("init");
            let db = w.open_subdb("d", DbFlags::DEFAULT).expect("subdb");
            w.commit().expect("commit");
            db
        };
        store.inject_commit_io_failures(1);
        let t_err = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let mut w = gate.begin_write().expect("begin");
                w.put(db, b"x", b"1").expect("put");
                let err = w.commit().expect_err("injected io error");
                assert!(matches!(err, StorageError::Io(_)));
            })
        };
        t_err.join().unwrap();
        assert!(!gate.is_poisoned(), "Unsafe gate must not poison on commit error");
        let mut w = gate.begin_write().expect("subsequent write must succeed");
        w.put(db, b"y", b"2").expect("put");
        w.commit().expect("subsequent commit must succeed");
    });
}

#[test]
fn copy_compacted_strict_peer_receipt_and_grouped_freelist_backpressure() {
    explore(|| {
        // 1. `copy_compacted` forwards to `store.copy_compacted_with_meta` under concurrent
        //    reader activity (kills `copy_compacted -> Ok(())` at durability.rs:385).
        let (_store, _vfs, gate) = fresh_grouped_gate();
        let t_copy = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let err = gate.copy_compacted(Path::new("/sim-backup")).expect_err("SimKvStore returns Unsupported");
                assert!(matches!(err, StorageError::Io(_)), "expected Unsupported Io error, got {err:?}");
            })
        };
        let t_read = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                let _ = gate.begin_read().expect("concurrent read during copy_compacted");
            })
        };
        t_copy.join().unwrap();
        t_read.join().unwrap();

        // 2. Strict commit with concurrent peer commit between `commit_raw` and `persist_durable_locked`:
        //    returned receipt MUST carry THIS transaction's own `txnid` and `roots_sha256` (not peer's),
        //    killing `if slot.txnid == receipt.txnid -> !=` at durability.rs:1405.
        let s_strict = SimKvStore::new(SimKvConfig::default());
        let v_strict = SimVfs::new(BootId([0xA2; 16]));
        let (g_strict, _) =
            DurabilityGate::open(s_strict.clone(), v_strict, Path::new("/sim-strict-peer"), DurabilityMode::Strict)
                .expect("strict open");
        let db = {
            let mut w = g_strict.begin_write().expect("init");
            let db = w.open_subdb("d", DbFlags::DEFAULT).expect("subdb");
            w.put(db, b"a", b"1").expect("put");
            w.commit().expect("commit");
            db
        };
        s_strict.inject_peer_commit_on_receipt(1);
        let committed = {
            let mut w = g_strict.begin_write().expect("w");
            w.put(db, b"b", b"2").expect("put");
            w.commit().expect("strict commit with peer race")
        };
        let peer_roots = s_strict.roots_sha256().expect("peer roots");
        assert_ne!(
            committed.roots_sha256, peer_roots,
            "Strict commit must return its own roots_sha256, not the concurrent peer's"
        );

        // 3. Grouped freelist backpressure:
        //    - enabled (`min_bytes = 1`): overwrites cross ceiling and trigger auto-sync (`durable == committed`).
        //    - disabled (`min_bytes = 0`): overwrites do NOT trigger auto-sync (`durable < committed`).
        //    - Unsafe mode (`min_bytes = 1`): overwrites do NOT trigger auto-sync (`durable == 0`).
        let run_churn = |mode: DurabilityMode, min_bytes: u64| -> (u64, u64) {
            let st = SimKvStore::new(SimKvConfig::default());
            let vf = SimVfs::new(BootId([0xA3; 16]));
            let (g, _) = DurabilityGate::open(st.clone(), vf, Path::new("/sim-bp"), mode).expect("open");
            g.set_freelist_backpressure_min_bytes(min_bytes);
            let db = {
                let mut w = g.begin_write().expect("init");
                let db = w.open_subdb("d", DbFlags::DEFAULT).expect("subdb");
                w.put(db, b"k", b"v0").expect("put");
                w.commit().expect("commit");
                db
            };
            if mode == DurabilityMode::Grouped {
                g.sync().expect("pin");
            }
            let mut last_txnid = 0;
            for i in 1u8..=2 {
                let mut w = g.begin_write().expect("ow");
                w.put(db, b"k", &[i; 64]).expect("put");
                last_txnid = w.commit().expect("commit").txnid;
            }
            (st.durable_txnid(), last_txnid)
        };
        let (dur_on, tip_on) = run_churn(DurabilityMode::Grouped, 1);
        assert_eq!(dur_on, tip_on, "Grouped backpressure (min_bytes=1) must auto-sync on retained freelist");
        let (dur_off, tip_off) = run_churn(DurabilityMode::Grouped, 0);
        assert!(dur_off < tip_off, "Grouped backpressure (min_bytes=0) must not auto-sync");
        let (dur_unsafe, tip_unsafe) = run_churn(DurabilityMode::Unsafe, 1);
        assert_eq!(dur_unsafe, 0, "Unsafe mode must never run Grouped freelist backpressure (tip={tip_unsafe})");
    });
}
