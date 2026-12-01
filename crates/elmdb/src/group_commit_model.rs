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

#[cfg(shuttle)]
mod shuttle_models {
    use super::*;

    #[test]
    fn group_commit_five_threads_multi_round_linearizable() {
        elmdb_storage::locks::model::explore(|| {
            let queue = Arc::new(GroupCommitQueue::<(usize, usize), Result<(usize, usize), ()>>::new());
            let in_leader = Arc::new(AtomicUsize::new(0));
            let commits = Arc::new(AtomicUsize::new(0));

            let mut handles = Vec::new();
            for tid in 0..5usize {
                let q = Arc::clone(&queue);
                let active = Arc::clone(&in_leader);
                let cm = Arc::clone(&commits);
                handles.push(shuttle::thread::spawn(move || {
                    for round in 0..3usize {
                        let res = q.submit(
                            (tid, round),
                            |reqs| {
                                let prev = active.fetch_add(1, Ordering::SeqCst);
                                assert_eq!(prev, 0, "leader mutual exclusion violated");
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
    }

    #[test]
    fn group_commit_leader_panic_delivers_fallback_and_recovers() {
        elmdb_storage::locks::model::explore(|| {
            let queue = Arc::new(GroupCommitQueue::<usize, Result<usize, &'static str>>::new());
            let mut handles = Vec::new();
            for tid in 0..3usize {
                let q = Arc::clone(&queue);
                handles.push(shuttle::thread::spawn(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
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
                    }))
                }));
            }
            for (tid, h) in handles.into_iter().enumerate() {
                match h.join().unwrap() {
                    Ok(Ok(v)) => assert_eq!(v, tid),
                    Ok(Err("leader_panicked")) => {}
                    Err(_) => assert_eq!(tid, 1, "only thread 1 injects a panic"),
                    other => panic!("unexpected shuttle panic-recovery result: {other:?}"),
                }
            }
            // Subsequent submission always succeeds cleanly after any panic interleaving!
            assert_eq!(queue.submit(42, |reqs| reqs.into_iter().map(Ok).collect(), || Err("panic")), Ok(42));
        });
    }

    #[test]
    fn group_commit_max_batch_cap_enforced_with_four_threads() {
        elmdb_storage::locks::model::explore(|| {
            let queue = Arc::new(GroupCommitQueue::<(usize, usize), (usize, usize)>::with_max_batch(2));
            let in_leader = Arc::new(AtomicUsize::new(0));
            let total_processed = Arc::new(AtomicUsize::new(0));

            let mut handles = Vec::new();
            for tid in 0..4usize {
                let q = Arc::clone(&queue);
                let active = Arc::clone(&in_leader);
                let proc = Arc::clone(&total_processed);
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
    }
}
