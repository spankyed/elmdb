//! Leader-follower group-commit coalescing queue for `DurabilityMode::Strict` standalone batches.
//!
//! Coalesces concurrent `Strict` write batches onto a single leader LMDB write transaction,
//! a single `fdatasync(data.mdb)`, and a single `synced.v2` durability seal while keeping
//! the queue mutex **strictly outside** the L1–L5 lock hierarchy (never held across `run_leader`,
//! LMDB I/O, or `DurabilityGate`).
//!
//! Every request transitions monotonically through:
//! `pending -> active_leader_batch -> completed -> returned`.
//! An RAII panic guard guarantees that even if a leader panics mid-batch, `leader_active` is
//! cleared, every follower in the leader's batch receives a panic-error response, and all
//! remaining waiting threads are woken so no caller can ever hang.

use std::collections::VecDeque;

use elmdb_storage::locks::sync::{Condvar, Mutex};

/// Maximum number of concurrent requests coalesced into a single leader transaction.
/// Keeps latency bounded and prevents unbounded savepoint/memory buildup under extreme contention.
pub(crate) const MAX_GROUP_BATCH: usize = 64;

struct QueueState<Req, Res> {
    leader_active: bool,
    pending: VecDeque<(u64, Req)>,
    completed: Vec<(u64, Res)>,
    next_ticket: u64,
}

/// Thread-safe, deadlock-free, panic-safe leader-follower coalescing queue.
pub(crate) struct GroupCommitQueue<Req, Res> {
    inner: Mutex<QueueState<Req, Res>>,
    cv: Condvar,
    max_batch: usize,
}

impl<Req, Res> Default for GroupCommitQueue<Req, Res> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Req, Res> GroupCommitQueue<Req, Res> {
    pub(crate) fn new() -> Self {
        Self::with_max_batch(MAX_GROUP_BATCH)
    }

    pub(crate) fn with_max_batch(max_batch: usize) -> Self {
        assert!(max_batch >= 1, "max_batch must be >= 1");
        Self {
            inner: Mutex::new(QueueState {
                leader_active: false,
                pending: VecDeque::new(),
                completed: Vec::new(),
                next_ticket: 1,
            }),
            cv: Condvar::new(),
            max_batch,
        }
    }

    /// Submits `req` for coalesced execution.
    ///
    /// - If no leader is currently active, the caller immediately becomes leader (zero `Condvar::wait`,
    ///   zero sleep) and executes `run_leader` with any already-queued items plus `req`.
    /// - If a leader is active, the caller enqueues `req` and waits on `self.cv` until either
    ///   its result appears in `completed` or leadership becomes free (in which case it promotes
    ///   to leader and coalesces all waiting requests into one batch).
    /// - `run_leader` is NEVER invoked while `self.inner` is locked.
    pub(crate) fn submit<F, E>(&self, req: Req, run_leader: F, on_panic: E) -> Res
    where
        F: FnOnce(Vec<Req>) -> Vec<Res>,
        E: Fn() -> Res,
    {
        let (my_ticket, my_batch) = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let my_ticket = state.next_ticket;
            state.next_ticket = state.next_ticket.wrapping_add(1);

            if !state.leader_active {
                state.leader_active = true;
                let max_extra = self.max_batch - 1;
                let mut batch = Vec::with_capacity(state.pending.len().min(max_extra) + 1);
                while batch.len() < max_extra {
                    let Some(item) = state.pending.pop_front() else {
                        break;
                    };
                    batch.push(item);
                }
                batch.push((my_ticket, req));
                (my_ticket, batch)
            } else {
                state.pending.push_back((my_ticket, req));
                loop {
                    if let Some(pos) = state.completed.iter().position(|(t, _)| *t == my_ticket) {
                        let (_, res) = state.completed.swap_remove(pos);
                        return res;
                    }
                    if !state.leader_active {
                        state.leader_active = true;
                        let mut batch = Vec::with_capacity(state.pending.len().min(self.max_batch));
                        let mut includes_self = false;
                        // Reserve 1 slot for `my_ticket` until we pop it so `batch.len() <= self.max_batch` always.
                        while batch.len() < self.max_batch - usize::from(!includes_self) {
                            let Some(item) = state.pending.pop_front() else {
                                break;
                            };
                            if item.0 == my_ticket {
                                includes_self = true;
                            }
                            batch.push(item);
                        }
                        if !includes_self
                            && let Some(pos) = state.pending.iter().position(|(t, _)| *t == my_ticket)
                            && let Some(self_item) = state.pending.remove(pos)
                        {
                            batch.push(self_item);
                        }
                        break (my_ticket, batch);
                    }
                    state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            }
        };

        let mut tickets = Vec::with_capacity(my_batch.len());
        let mut reqs = Vec::with_capacity(my_batch.len());
        for (t, r) in my_batch {
            tickets.push(t);
            reqs.push(r);
        }

        struct LeaderPanicGuard<'a, Req, Res, E: Fn() -> Res> {
            queue: &'a GroupCommitQueue<Req, Res>,
            tickets: Vec<u64>,
            my_ticket: u64,
            on_panic: E,
            armed: bool,
        }
        impl<Req, Res, E: Fn() -> Res> Drop for LeaderPanicGuard<'_, Req, Res, E> {
            fn drop(&mut self) {
                if self.armed {
                    let mut state = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                    for &t in &self.tickets {
                        if t != self.my_ticket {
                            state.completed.push((t, (self.on_panic)()));
                        }
                    }
                    state.leader_active = false;
                    self.queue.cv.notify_all();
                }
            }
        }

        let mut panic_guard = LeaderPanicGuard { queue: self, tickets, my_ticket, on_panic, armed: true };
        let results = run_leader(reqs);
        assert_eq!(results.len(), panic_guard.tickets.len(), "group-commit leader returned mismatched result count");
        panic_guard.armed = false;

        let mut my_res: Option<Res> = None;
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for (t, res) in panic_guard.tickets.iter().copied().zip(results) {
                if t == my_ticket {
                    my_res = Some(res);
                } else {
                    state.completed.push((t, res));
                }
            }
            state.leader_active = false;
            self.cv.notify_all();
        }
        my_res.expect("leader batch must contain leader's own ticket")
    }
}

#[cfg(all(test, any(loom, shuttle)))]
#[path = "group_commit_model.rs"]
mod model;

#[cfg(all(test, not(any(loom, shuttle))))]
#[path = "group_commit_tests.rs"]
mod unit_tests;
