//! Loom & Shuttle concurrency models for [`super::GroupCommitQueue`].
//!
//! Verifies across exhaustive (Loom) and randomized (Shuttle) interleavings:
//! 1. Mutual exclusion of leader execution (at most 1 active leader at any point).
//! 2. Exact 1-to-1 request/result linearizability (no dropped, duplicated, or misrouted tickets).
//! 3. Zero lost wakeups and zero deadlock under concurrent leader handoffs.
//! 4. Panic unwind safety: if a leader panics, followers receive the panic fallback and leadership recovers.

use elmdb_storage::locks::sync::{Arc, AtomicUsize, Ordering};

use super::GroupCommitQueue;

#[cfg(loom)]
mod loom_models {
    use super::*;

    #[test]
    fn group_commit_three_threads_no_lost_wakeup_or_overlap() {
        elmdb_storage::locks::model::explore(|| {
            let queue = Arc::new(GroupCommitQueue::<usize, usize>::new());
            let in_leader = Arc::new(AtomicUsize::new(0));
            let total_processed = Arc::new(AtomicUsize::new(0));

            let mut handles = Vec::new();
            for id in 1..=3usize {
                let q = Arc::clone(&queue);
                let active = Arc::clone(&in_leader);
                let proc = Arc::clone(&total_processed);
                handles.push(loom::thread::spawn(move || {
                    q.submit(
                        id,
                        |reqs| {
                            let prev = active.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(prev, 0, "at most one group-commit leader may run at once");
                            proc.fetch_add(reqs.len(), Ordering::SeqCst);
                            active.fetch_sub(1, Ordering::SeqCst);
                            reqs.into_iter().map(|v| v * 100 + 7).collect()
                        },
                        || 0,
                    )
                }));
            }

            for (idx, h) in handles.into_iter().enumerate() {
                let expected = (idx + 1) * 100 + 7;
                assert_eq!(h.join().unwrap(), expected);
            }
            assert_eq!(total_processed.load(Ordering::SeqCst), 3);
        });
    }
}

#[cfg(all(test, shuttle))]
mod shuttle_models {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicBool as StdAtomicBool, Ordering as StdOrdering};

    use super::*;

    #[test]
    fn group_commit_five_threads_multi_round_linearizable() {
        let saw_coalesced = StdArc::new(StdAtomicBool::new(false));
        let saw_coalesced_in = StdArc::clone(&saw_coalesced);
        elmdb_storage::locks::model::explore(move || {
            let queue = Arc::new(GroupCommitQueue::<(usize, usize), Result<(usize, usize), ()>>::new());
            let in_leader = Arc::new(AtomicUsize::new(0));
            let commits = Arc::new(AtomicUsize::new(0));

            let mut handles = Vec::new();
            for tid in 0..5usize {
                let q = Arc::clone(&queue);
                let active = Arc::clone(&in_leader);
                let cm = Arc::clone(&commits);
                let coal = StdArc::clone(&saw_coalesced_in);
                handles.push(shuttle::thread::spawn(move || {
                    for round in 0..3usize {
                        let res = q.submit(
                            (tid, round),
                            |reqs| {
                                let prev = active.fetch_add(1, Ordering::SeqCst);
                                assert_eq!(prev, 0, "leader mutual exclusion violated");
                                if reqs.len() >= 2 {
                                    coal.store(true, StdOrdering::Relaxed);
                                }
                                shuttle::thread::yield_now();
                                cm.fetch_add(1, Ordering::SeqCst);
                                active.fetch_sub(1, Ordering::SeqCst);
                                reqs.into_iter()
                                    .map(|(t, r)| if r == 1 && t == 2 { Err(()) } else { Ok((t, r)) })
                                    .collect()
                            },
                            || Err(()),
                        );
                        if round == 1 && tid == 2 {
                            assert_eq!(res, Err(()));
                        } else {
                            assert_eq!(res, Ok((tid, round)));
                        }
                    }
                }));
            }

            for h in handles {
                h.join().unwrap();
            }
            assert!(commits.load(Ordering::SeqCst) >= 1);
        });
        assert!(saw_coalesced.load(StdOrdering::Relaxed), "expected coalesced batches (len >= 2) across schedules");
    }

    #[test]
    fn group_commit_leader_panic_delivers_fallback_and_recovers() {
        let saw_follower_fallback = StdArc::new(StdAtomicBool::new(false));
        let saw_fallback_in = StdArc::clone(&saw_follower_fallback);
        elmdb_storage::locks::model::explore(move || {
            let queue = Arc::new(GroupCommitQueue::<usize, Result<usize, &'static str>>::new());
            let mut handles = Vec::new();
            for tid in 0..3usize {
                let q = Arc::clone(&queue);
                handles.push(shuttle::thread::spawn(move || {
                    elmdb_storage::locks::model::catch_expected_panic("injected shuttle leader panic", || {
                        q.submit(
                            tid,
                            |reqs| {
                                if tid == 1 {
                                    panic!("injected shuttle leader panic");
                                }
                                reqs.into_iter().map(Ok).collect()
                            },
                            || Err("leader_panicked"),
                        )
                    })
                }));
            }
            for (tid, h) in handles.into_iter().enumerate() {
                match h.join().unwrap() {
                    Ok(Ok(v)) => assert_eq!(v, tid),
                    Ok(Err("leader_panicked")) => {
                        saw_fallback_in.store(true, StdOrdering::Relaxed);
                    }
                    Err(_) => assert_eq!(tid, 1, "only thread 1 injects a panic"),
                    other => panic!("unexpected shuttle panic-recovery result: {other:?}"),
                }
            }
            // Subsequent submission always succeeds cleanly after any panic interleaving!
            assert_eq!(queue.submit(42, |reqs| reqs.into_iter().map(Ok).collect(), || Err("panic")), Ok(42));
        });
        assert!(
            saw_follower_fallback.load(StdOrdering::Relaxed),
            "expected at least one schedule where a coalesced follower received the panic fallback"
        );
    }

    #[test]
    fn group_commit_max_batch_cap_enforced_with_four_threads() {
        let saw_fast_coalesce = StdArc::new(StdAtomicBool::new(false));
        let saw_promoted_coalesce = StdArc::new(StdAtomicBool::new(false));
        let fast_in = StdArc::clone(&saw_fast_coalesce);
        let prom_in = StdArc::clone(&saw_promoted_coalesce);
        elmdb_storage::locks::model::explore(move || {
            let queue = Arc::new(GroupCommitQueue::<(usize, usize), (usize, usize)>::with_max_batch(2));
            let in_leader = Arc::new(AtomicUsize::new(0));
            let total_processed = Arc::new(AtomicUsize::new(0));

            let mut handles = Vec::new();
            for tid in 0..4usize {
                let q = Arc::clone(&queue);
                let active = Arc::clone(&in_leader);
                let proc = Arc::clone(&total_processed);
                let fast_flag = StdArc::clone(&fast_in);
                let prom_flag = StdArc::clone(&prom_in);
                handles.push(shuttle::thread::spawn(move || {
                    for round in 0..2usize {
                        let out = q.submit(
                            (tid, round),
                            |reqs| {
                                let prev = active.fetch_add(1, Ordering::SeqCst);
                                assert_eq!(prev, 0, "leader mutual exclusion violated");
                                assert!(
                                    !reqs.is_empty() && reqs.len() <= 2,
                                    "max_batch=2 must cap every leader batch, got {}",
                                    reqs.len()
                                );
                                // On the fast-leader path (`!leader_active` with queued pending items),
                                // the leader appends its own item LAST; on follower promotion when its
                                // own item was at the front of `pending`, its own item is FIRST.
                                if reqs.len() == 2 {
                                    if reqs[0] == (tid, round) {
                                        prom_flag.store(true, StdOrdering::Relaxed);
                                    } else if reqs[1] == (tid, round) {
                                        fast_flag.store(true, StdOrdering::Relaxed);
                                    }
                                }
                                shuttle::thread::yield_now();
                                proc.fetch_add(reqs.len(), Ordering::SeqCst);
                                active.fetch_sub(1, Ordering::SeqCst);
                                reqs
                            },
                            || (usize::MAX, usize::MAX),
                        );
                        assert_eq!(out, (tid, round), "1-to-1 ticket linearizability under max_batch cap");
                    }
                }));
            }

            for h in handles {
                h.join().unwrap();
            }
            assert_eq!(total_processed.load(Ordering::SeqCst), 8);
        });
        assert!(
            saw_fast_coalesce.load(StdOrdering::Relaxed),
            "expected fast-leader coalescing (reqs.len() == 2 with self last) across schedules"
        );
        assert!(
            saw_promoted_coalesce.load(StdOrdering::Relaxed),
            "expected follower-promotion coalescing (reqs.len() == 2 with self first) across schedules"
        );
    }

    #[test]
    fn group_commit_fast_leader_coalesces_waiting_pending_item() {
        let saw_fast_path_pop = StdArc::new(StdAtomicBool::new(false));
        let saw_in = StdArc::clone(&saw_fast_path_pop);
        elmdb_storage::locks::model::explore(move || {
            let queue = Arc::new(GroupCommitQueue::<usize, usize>::with_max_batch(2));
            let h0 = {
                let q = Arc::clone(&queue);
                shuttle::thread::spawn(move || {
                    q.submit(
                        0,
                        |reqs| {
                            shuttle::thread::yield_now();
                            reqs
                        },
                        || usize::MAX,
                    )
                })
            };
            let h1 = {
                let q = Arc::clone(&queue);
                shuttle::thread::spawn(move || q.submit(1, |reqs| reqs, || usize::MAX))
            };
            // Wait until thread 0 has completely exited `submit(0)` (so `leader_active` was released
            // by thread 0). If thread 1 queued in `pending` while thread 0 was leader and has not
            // yet woken from `cv.wait`, this main-thread `submit(2)` enters the `!leader_active`
            // fast-leader path and pops thread 1 from `pending`, yielding `reqs == [1, 2]`.
            // If thread 1 already woke and became leader, it already popped `1`, so `submit(2)`
            // can never see `reqs == [1, 2]` via follower promotion.
            assert_eq!(h0.join().unwrap(), 0);
            let saw = StdArc::clone(&saw_in);
            let r2 = queue.submit(
                2,
                |reqs| {
                    if reqs == [1, 2] {
                        saw.store(true, StdOrdering::Relaxed);
                    }
                    reqs
                },
                || usize::MAX,
            );
            assert_eq!(r2, 2);
            assert_eq!(h1.join().unwrap(), 1);
        });
        assert!(
            saw_fast_path_pop.load(StdOrdering::Relaxed),
            "expected fast-leader path to pop waiting pending item [1, 2] across schedules"
        );
    }
}
