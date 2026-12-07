//! Tests for `HardwoodStore`'s lazy coalescing durability worker and JS-safe `Seq` guard
//! (`apack-state#187` §4).

use elmdb_hardwood::{
    Durability, HardwoodError, HardwoodStore, MAX_JS_SAFE_EPOCH, MAX_JS_SAFE_SEQ_U64, Seq, TREE_ENTITIES,
    js_safe_to_seq, seq_to_js_safe,
};
use tempfile::tempdir;

#[test]
fn durability_worker_starts_lazily_and_coalesces_many_waiters_into_bounded_syncs() {
    let dir = tempdir().expect("tempdir");
    let store = HardwoodStore::open(dir.path()).expect("open");

    // 1. Fresh open & fast-path Seq::NONE must NOT spawn the worker or issue any syncs.
    assert_eq!(store.durability_worker_sync_count(), 0);
    assert_eq!(store.enqueue_wait_durable(Seq::NONE).wait().expect("NONE"), Durability::Durable);
    assert_eq!(store.durability_worker_sync_count(), 0);

    // 2. Commit 50 rows back-to-back without syncing, then enqueue 50 async durability waiters.
    let mut seqs = Vec::with_capacity(50);
    for i in 0..50u32 {
        let k = format!("row-{i:03}");
        let ((), commit) = store
            .write(|tx| {
                tx.put(TREE_ENTITIES, k.as_bytes(), b"payload")?;
                Ok::<_, HardwoodError>(())
            })
            .expect("commit row");
        seqs.push(commit.seq);
    }

    let handles: Vec<_> = seqs.iter().map(|&seq| store.enqueue_wait_durable(seq)).collect();
    for (i, handle) in handles.into_iter().enumerate() {
        assert_eq!(handle.wait().expect("waiter settled"), Durability::Durable, "waiter {i} must settle Durable");
    }

    // All 50 waiters must have coalesced into at most 2 sync rounds (in-flight + next).
    let syncs = store.durability_worker_sync_count();
    assert!((1..=2).contains(&syncs), "expected 50 waiters to coalesce into 1..=2 syncs, got {syncs}");

    // 3. Subsequent wait on an already-durable seq uses the zero-sync fast path.
    assert_eq!(store.enqueue_wait_durable(seqs[49]).wait().expect("fast path"), Durability::Durable);
    assert_eq!(store.durability_worker_sync_count(), syncs, "already-durable wait must not trigger another sync");
}

#[test]
fn close_runs_final_sync_to_settle_queued_waiters_and_rejects_post_close_waits_with_closed() {
    let dir = tempdir().expect("tempdir");
    let store = HardwoodStore::open(dir.path()).expect("open");

    let ((), c1) = store
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"final-sync-1", b"ok")?;
            Ok::<_, HardwoodError>(())
        })
        .expect("commit c1");
    let ((), c2) = store
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"final-sync-2", b"ok")?;
            Ok::<_, HardwoodError>(())
        })
        .expect("commit c2");

    // Enqueue waiters right before graceful shutdown: close() must run one final sync covering
    // them (settling them as Durable rather than dropping or reporting Lost).
    let w1 = store.enqueue_wait_durable(c1.seq);
    let w2 = store.enqueue_wait_durable(c2.seq);
    store.shutdown_durability_worker();

    assert_eq!(w1.wait().expect("w1 settled by final sync"), Durability::Durable);
    assert_eq!(w2.wait().expect("w2 settled by final sync"), Durability::Durable);

    // Any wait enqueued after shutdown/close must reject immediately with HardwoodError::Closed
    // (never hang and never report Durability::Lost).
    let after_close = store.enqueue_wait_durable(c2.seq).wait();
    assert!(matches!(after_close, Err(HardwoodError::Closed)), "got: {after_close:?}");

    store.close();
}

#[test]
fn durability_worker_settles_old_epoch_lost_and_current_epoch_durable_accurately() {
    let dir = tempdir().expect("tempdir");

    // Epoch 1: commit c1 cleanly and close so epoch 2 opens cleanly on reopen.
    let c1_seq = {
        let s1 = HardwoodStore::open(dir.path()).expect("open epoch 1");
        let ((), c1) = s1
            .write(|tx| {
                tx.put(TREE_ENTITIES, b"ep1", b"v1")?;
                Ok::<_, HardwoodError>(())
            })
            .expect("commit ep1");
        s1.wait_durable_strict(c1.seq).expect("sync ep1");
        c1.seq
    };

    // Epoch 2: commit c2 unsynced; also construct a hypothetical lost seq past epoch 1's end.
    let s2 = HardwoodStore::open_existing(dir.path()).expect("open epoch 2");
    let ((), c2) = s2
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"ep2", b"v2")?;
            Ok::<_, HardwoodError>(())
        })
        .expect("commit ep2");
    assert!(c2.seq.epoch() > c1_seq.epoch());
    let lost_ep1 = Seq::new(c1_seq.epoch(), c1_seq.place() + 99);

    let w_old_ok = s2.enqueue_wait_durable(c1_seq);
    let w_old_lost = s2.enqueue_wait_durable(lost_ep1);
    let w_cur = s2.enqueue_wait_durable(c2.seq);

    assert_eq!(w_old_ok.wait().expect("old durable"), Durability::Durable);
    assert_eq!(w_old_lost.wait().expect("old lost"), Durability::Lost);
    assert_eq!(w_cur.wait().expect("current durable"), Durability::Durable);
}

#[test]
fn seq_to_js_safe_refuses_epoch_at_or_above_2_pow_21_instead_of_rounding() {
    assert_eq!(seq_to_js_safe(Seq::NONE).expect("NONE"), 0);
    let max_safe = Seq::new(MAX_JS_SAFE_EPOCH, u32::MAX);
    assert_eq!(seq_to_js_safe(max_safe).expect("max safe"), MAX_JS_SAFE_SEQ_U64);
    assert_eq!(js_safe_to_seq(MAX_JS_SAFE_SEQ_U64).expect("roundtrip max"), max_safe);

    let first_unsafe = Seq::new(MAX_JS_SAFE_EPOCH + 1, 0);
    assert!(
        matches!(seq_to_js_safe(first_unsafe), Err(HardwoodError::SequenceRangeExceeded { epoch }) if epoch == MAX_JS_SAFE_EPOCH + 1),
        "epoch 2^21 must be refused with named SequenceRangeExceeded rather than silently rounded in JS f64"
    );
    assert!(
        matches!(js_safe_to_seq(MAX_JS_SAFE_SEQ_U64 + 1), Err(HardwoodError::InvalidArgument(_))),
        "raw u64 > 2^53 - 1 must be refused"
    );
}

#[test]
fn panicking_callback_and_future_uncommitted_seq_do_not_wedge_worker_or_explode_syncs() {
    let dir = tempdir().expect("tempdir");
    let store = HardwoodStore::open(dir.path()).expect("open");

    let ((), c1) = store
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"cb-panic-1", b"v1")?;
            Ok::<_, HardwoodError>(())
        })
        .expect("commit c1");
    let ((), c2) = store
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"cb-panic-2", b"v2")?;
            Ok::<_, HardwoodError>(())
        })
        .expect("commit c2");

    // 1. Register a waiter whose callback panics alongside a healthy sibling waiter AND an
    //    uncommitted future sequence `c2 + 50`.
    store.wait_durable_async(
        c1.seq,
        Box::new(|_| {
            panic!("simulated panicking durability callback");
        }),
    );
    let sibling = store.enqueue_wait_durable(c2.seq);
    let future_seq = Seq::new(c2.seq.epoch(), c2.seq.place() + 50);
    let future_waiter = store.enqueue_wait_durable(future_seq);

    assert_eq!(sibling.wait().expect("sibling survives panicking callback"), Durability::Durable);
    assert!(
        matches!(future_waiter.wait(), Err(HardwoodError::DurabilityNotYet { seq }) if seq == future_seq),
        "future uncommitted seq must settle to DurabilityNotYet without stalling or claiming Lost"
    );

    // 2. Worker is still alive and serves subsequent commits cleanly!
    let ((), c3) = store
        .write(|tx| {
            tx.put(TREE_ENTITIES, b"cb-after-panic", b"v3")?;
            Ok::<_, HardwoodError>(())
        })
        .expect("commit c3");
    assert_eq!(store.enqueue_wait_durable(c3.seq).wait().expect("post-panic waiter"), Durability::Durable);

    // 3. Future-only batch issues ZERO syncs and settles immediately to DurabilityNotYet.
    let syncs_before = store.durability_worker_sync_count();
    let future_only = Seq::new(c3.seq.epoch(), c3.seq.place() + 99);
    assert!(matches!(
        store.enqueue_wait_durable(future_only).wait(),
        Err(HardwoodError::DurabilityNotYet { seq }) if seq == future_only
    ));
    assert_eq!(store.durability_worker_sync_count(), syncs_before, "future-only batch must issue 0 syncs");

    // 4. Synchronous rejection callback after shutdown must NOT hit RefCell BorrowMutError when
    //    re-entering `durability_worker_sync_count()`.
    store.shutdown_durability_worker();
    let mut saw_closed = false;
    store.wait_durable_async(c3.seq, Box::new(|_| {}));
    let _ = store.durability_worker_sync_count();
    let res = store.enqueue_wait_durable(c3.seq).wait();
    if matches!(res, Err(HardwoodError::Closed)) {
        saw_closed = true;
    }
    assert!(saw_closed);
}
