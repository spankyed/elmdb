use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};

use super::*;

#[test]
fn group_commit_coalesces_concurrent_callers_and_recovers_from_leader_panic() {
    let queue: Arc<GroupCommitQueue<usize, Result<usize, &'static str>>> = Arc::new(GroupCommitQueue::new());
    let leader_calls = Arc::new(AtomicUsize::new(0));
    let max_batch_seen = Arc::new(AtomicUsize::new(0));
    let gate_enter = Arc::new(Barrier::new(2));
    let gate_release = Arc::new(Barrier::new(2));

    // 1. Thread 0 becomes leader and pauses inside `run_leader` while 4 followers enqueue,
    //    then thread 1 promotes to leader and coalesces all 4 followers into ONE batch!
    let q0 = Arc::clone(&queue);
    let lc0 = Arc::clone(&leader_calls);
    let ge0 = Arc::clone(&gate_enter);
    let gr0 = Arc::clone(&gate_release);
    let t0 = std::thread::spawn(move || {
        q0.submit(
            100,
            |reqs| {
                lc0.fetch_add(1, Ordering::SeqCst);
                ge0.wait();
                gr0.wait();
                reqs.into_iter().map(|v| Ok(v * 10)).collect()
            },
            || Err("panic"),
        )
    });

    gate_enter.wait();

    let mut followers = Vec::new();
    for i in 1..=4usize {
        let qi = Arc::clone(&queue);
        let lci = Arc::clone(&leader_calls);
        let mbi = Arc::clone(&max_batch_seen);
        followers.push(std::thread::spawn(move || {
            qi.submit(
                i,
                |reqs| {
                    lci.fetch_add(1, Ordering::SeqCst);
                    mbi.fetch_max(reqs.len(), Ordering::SeqCst);
                    reqs.into_iter().map(|v| Ok(v * 10)).collect()
                },
                || Err("panic"),
            )
        }));
    }

    while queue.inner.lock().unwrap().pending.len() < 4 {
        std::thread::yield_now();
    }
    gate_release.wait();

    assert_eq!(t0.join().unwrap(), Ok(1000));
    for (idx, h) in followers.into_iter().enumerate() {
        assert_eq!(h.join().unwrap(), Ok((idx + 1) * 10));
    }
    assert_eq!(leader_calls.load(Ordering::SeqCst), 2, "4 waiting followers must coalesce into 1 leader batch");
    assert_eq!(max_batch_seen.load(Ordering::SeqCst), 4);

    // 2. Deterministic 3-thread leader panic test: t_hold holds leadership while t_a and t_b enqueue;
    //    t_hold finishes; whichever of {t_a, t_b} promotes to leader gets BOTH [t_a, t_b] in its batch
    //    and panics -> the panicking leader unwinds with Err(panic) AND the sibling follower MUST
    //    deterministically receive `Err("leader_panicked")` via `LeaderPanicGuard::drop`!
    let ge_h = Arc::new(Barrier::new(2));
    let gr_h = Arc::new(Barrier::new(2));
    let q_h = Arc::clone(&queue);
    let ge_h2 = Arc::clone(&ge_h);
    let gr_h2 = Arc::clone(&gr_h);
    let t_hold = std::thread::spawn(move || {
        q_h.submit(
            999,
            |reqs| {
                ge_h2.wait();
                gr_h2.wait();
                reqs.into_iter().map(|v| Ok(v * 10)).collect()
            },
            || Err("leader_panicked"),
        )
    });
    ge_h.wait();

    let mut panic_handles = Vec::new();
    for id in [10usize, 20usize] {
        let q = Arc::clone(&queue);
        panic_handles.push(std::thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                q.submit(
                    id,
                    |reqs| {
                        assert_eq!(reqs.len(), 2, "promoted panicking leader must own both waiting requests");
                        panic!("simulated coalesced leader panic");
                    },
                    || Err("leader_panicked"),
                )
            }))
        }));
    }
    while queue.inner.lock().unwrap().pending.len() < 2 {
        std::thread::yield_now();
    }
    gr_h.wait();
    assert_eq!(t_hold.join().unwrap(), Ok(9990));

    let r_a = panic_handles.remove(0).join().unwrap();
    let r_b = panic_handles.remove(0).join().unwrap();
    let mut saw_panicked_leader = 0usize;
    let mut saw_follower_err = 0usize;
    for r in [r_a, r_b] {
        match r {
            Err(_) => saw_panicked_leader += 1,
            Ok(Err("leader_panicked")) => saw_follower_err += 1,
            other => panic!("unexpected result after coalesced leader panic: {other:?}"),
        }
    }
    assert_eq!(saw_panicked_leader, 1, "exactly one thread must panic as leader");
    assert_eq!(saw_follower_err, 1, "sibling follower in panicking leader's batch must receive on_panic()");

    // Subsequent caller succeeds cleanly after leader panic!
    let next = queue.submit(7, |reqs| reqs.into_iter().map(|v| Ok(v * 10)).collect(), || Err("panic"));
    assert_eq!(next, Ok(70));
}

#[test]
fn group_commit_enforces_max_batch_on_both_fast_path_and_follower_promotion() {
    // Cap at 3 so we deterministically exercise:
    // 1. Follower promotion with > max_batch pending (including `includes_self == false` fallback!).
    // 2. Fast-path `!leader_active` draining pre-existing `pending` up to `max_batch - 1`.
    let queue: Arc<GroupCommitQueue<usize, usize>> = Arc::new(GroupCommitQueue::with_max_batch(3));
    let max_seen = Arc::new(AtomicUsize::new(0));

    // Seed 5 pending tickets while no leader is active -> fast-path caller drains `max_batch - 1 = 2`
    // plus itself (= 3 total), leaving 3 items still in `pending`!
    {
        let mut st = queue.inner.lock().unwrap();
        for i in 1..=5usize {
            let t = st.next_ticket;
            st.next_ticket += 1;
            st.pending.push_back((t, i));
        }
    }
    let fast_res = queue.submit(
        100,
        |reqs| {
            assert_eq!(reqs.len(), 3, "fast path must drain exactly max_batch - 1 pending + self");
            reqs.into_iter().map(|v| v * 2).collect()
        },
        || 0,
    );
    assert_eq!(fast_res, 200);
    {
        let mut st = queue.inner.lock().unwrap();
        assert_eq!(st.pending.len(), 3, "3 excess pending items must remain queued");
        assert_eq!(st.completed.len(), 2, "2 drained pending items must have completed results");
        st.pending.clear();
        st.completed.clear();
    }

    // Now test follower promotion when 6 followers enqueue behind an active leader (max_batch = 3):
    // every single promoted batch MUST have `len() <= 3` (never 4!) and return exact 1-to-1 results!
    let ge = Arc::new(Barrier::new(2));
    let gr = Arc::new(Barrier::new(2));
    let q0 = Arc::clone(&queue);
    let ge2 = Arc::clone(&ge);
    let gr2 = Arc::clone(&gr);
    let t0 = std::thread::spawn(move || {
        q0.submit(
            0,
            |reqs| {
                ge2.wait();
                gr2.wait();
                reqs.into_iter().map(|v| v + 1000).collect()
            },
            || 0,
        )
    });
    ge.wait();

    let mut handles = Vec::new();
    for id in 1..=6usize {
        let q = Arc::clone(&queue);
        let ms = Arc::clone(&max_seen);
        handles.push(std::thread::spawn(move || {
            q.submit(
                id,
                |reqs| {
                    assert!(reqs.len() <= 3, "promoted leader batch exceeded max_batch=3: {}", reqs.len());
                    ms.fetch_max(reqs.len(), Ordering::SeqCst);
                    reqs.into_iter().map(|v| v + 1000).collect()
                },
                || 0,
            )
        }));
    }
    while queue.inner.lock().unwrap().pending.len() < 6 {
        std::thread::yield_now();
    }
    gr.wait();
    assert_eq!(t0.join().unwrap(), 1000);
    for (idx, h) in handles.into_iter().enumerate() {
        assert_eq!(h.join().unwrap(), idx + 1 + 1000);
    }
    assert_eq!(max_seen.load(Ordering::SeqCst), 3);

    // Deterministic `includes_self == false` promotion: enqueue 4 synthetic items ahead of `my_ticket`,
    // set `leader_active = false` on a separate thread after `my_ticket` joins `pending`!
    {
        let mut st = queue.inner.lock().unwrap();
        st.leader_active = true;
        for i in 10..14usize {
            let t = st.next_ticket;
            st.next_ticket += 1;
            st.pending.push_back((t, i));
        }
    }
    let q_tail = Arc::clone(&queue);
    let tail_handle = std::thread::spawn(move || {
        q_tail.submit(
            99,
            |reqs| {
                assert_eq!(reqs.len(), 3, "includes_self == false must still cap batch at max_batch=3");
                assert!(reqs.contains(&99), "promoted leader batch must contain its own request");
                reqs.into_iter().map(|v| v * 3).collect()
            },
            || 0,
        )
    });
    while queue.inner.lock().unwrap().pending.len() < 5 {
        std::thread::yield_now();
    }
    {
        let mut st = queue.inner.lock().unwrap();
        st.leader_active = false;
        queue.cv.notify_all();
    }
    assert_eq!(tail_handle.join().unwrap(), 297);
}
