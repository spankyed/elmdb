//! Cross-process change awareness and cancellable wake pump (`api-decisions.md` §15).
//!
//! Powers `admin.changedElsewhere()` and `admin.onFoundElsewhere(listener)` (even when zero live
//! watches are registered):
//! - Ignores commits made by this handle itself (`record_local_commit`).
//! - Ignores purely maintenance commits (`Ranges::maintains() == true`).
//! - Stops cleanly and immediately on `close()` / `Drop` without leaking threads or hanging on
//!   `hardwood`'s currently non-cancellable `Db::wait_for_commit` (documented in `docs/v3/seam.md`
//!   §4.2 for stage-5 `wait_for_commit_timeout` / cancellation).

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Duration;

use elmdb_storage::locks::sync::{Arc, Condvar, Mutex};
use hardwood::{Ranges, Seq};

use crate::error::HardwoodError;
use crate::store::HardwoodStore;

/// Maximum local commits remembered for self-write filtering (bounds memory on long-lived handles).
const MAX_TRACKED_LOCAL_COMMITS: usize = 4096;

/// Default poll cadence for the cancellable cross-process wake pump until `hardwood` exposes
/// cancellable / timed `wait_for_commit` (`docs/v3/seam.md` §4.2).
const DEFAULT_WAKE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Listener invoked when an external (non-local, non-maintenance) commit is discovered.
pub type ExternalChangeListener = Arc<dyn Fn(Seq) + Send + Sync + 'static>;

/// Result of polling for external commits since the handle's last observed sequence.
#[derive(Debug)]
pub struct ExternalPollOutcome {
    /// `true` iff at least one non-local, non-maintenance commit was observed.
    pub found_elsewhere: bool,
    /// Newest committed sequence observed across the database.
    pub head_seq: Seq,
    /// Journal change ranges between the previous observed sequence and `head_seq`, or `None` if
    /// the previous sequence fell behind `hardwood`'s retained journal.
    pub changes: Option<Vec<(Seq, Ranges)>>,
}

struct WakeState {
    last_observed: Seq,
    /// Sequence of an in-flight local write on this handle (set inside the write closure right
    /// before commit, cleared once `db.write` returns) so the background wake thread never
    /// misclassifies our own commit in the window between hardwood publishing it and `write` returning.
    in_flight_local: Option<Seq>,
    local_set: HashSet<Seq>,
    local_order: VecDeque<Seq>,
    pending_changed_elsewhere: bool,
    next_listener_id: u64,
    listeners: Vec<(u64, ExternalChangeListener)>,
    closing: bool,
}

impl WakeState {
    fn new(initial_head: Seq) -> Self {
        Self {
            last_observed: initial_head,
            in_flight_local: None,
            local_set: HashSet::new(),
            local_order: VecDeque::new(),
            pending_changed_elsewhere: false,
            next_listener_id: 1,
            listeners: Vec::new(),
            closing: false,
        }
    }

    fn record_local(&mut self, seq: Seq) {
        if self.local_set.insert(seq) {
            self.local_order.push_back(seq);
            while self.local_order.len() > MAX_TRACKED_LOCAL_COMMITS {
                if let Some(evicted) = self.local_order.pop_front() {
                    self.local_set.remove(&evicted);
                }
            }
        }
    }

    fn classify_and_advance(
        &mut self,
        head_seq: Seq,
        changes: Option<&[(Seq, Ranges)]>,
    ) -> (bool, Vec<ExternalChangeListener>) {
        if head_seq == self.last_observed {
            return (false, Vec::new());
        }
        // Defer advancing past an in-flight local commit on this handle until `write` settles it
        // into `local_set` (or aborts it), avoiding false external-change triggers.
        if self.in_flight_local == Some(head_seq) {
            return (false, Vec::new());
        }
        let external = match changes {
            Some(list) if head_seq > self.last_observed => list.iter().any(|(seq, ranges)| {
                *seq > self.last_observed
                    && !ranges.maintains()
                    && !self.local_set.contains(seq)
                    && self.in_flight_local != Some(*seq)
            }),
            // Fell behind journal or recovery moved head backwards: conservatively report external
            // change unless `head_seq` itself is a known local commit.
            _ => !self.local_set.contains(&head_seq),
        };
        self.last_observed = head_seq;
        if external {
            self.pending_changed_elsewhere = true;
            let cbs = self.listeners.iter().map(|(_, cb)| Arc::clone(cb)).collect();
            (true, cbs)
        } else {
            (false, Vec::new())
        }
    }
}

pub(crate) struct WakeShared {
    state: Mutex<WakeState>,
    cv: Condvar,
}

/// RAII guard bracketing a local write so the wake pump never misclassifies an in-flight local
/// commit in the window between `hardwood`'s internal commit and `HardwoodStore::write` returning.
pub(crate) struct LocalCommitGuard {
    shared: Arc<WakeShared>,
    committed: bool,
}

impl LocalCommitGuard {
    pub(crate) fn new(shared: Arc<WakeShared>) -> Self {
        Self { shared, committed: false }
    }

    pub(crate) fn mark_in_flight(&self, seq: Seq) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight_local = Some(seq);
    }

    pub(crate) fn commit(mut self, seq: Seq) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight_local = None;
        state.record_local(seq);
        self.committed = true;
    }
}

impl Drop for LocalCommitGuard {
    fn drop(&mut self) {
        if !self.committed {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight_local = None;
        }
    }
}

/// Per-store cross-process change tracker with an optional lazily-spawned cancellable wake thread.
pub(crate) struct ExternalChangePump {
    shared: Arc<WakeShared>,
    thread: Option<JoinHandle<()>>,
}

impl ExternalChangePump {
    pub(crate) fn new(initial_head: Seq) -> Self {
        Self {
            shared: Arc::new(WakeShared { state: Mutex::new(WakeState::new(initial_head)), cv: Condvar::new() }),
            thread: None,
        }
    }

    /// Clones the shared wake state handle so local writes can guard commits without holding a
    /// `RefCell` borrow across `Db::write`.
    pub(crate) fn shared_handle(&self) -> Arc<WakeShared> {
        Arc::clone(&self.shared)
    }

    /// Records a commit authored by this handle so it is never reported as an external change.
    #[allow(dead_code)]
    pub(crate) fn record_local_commit(&self, seq: Seq) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.record_local(seq);
    }

    /// Subscribes an `onFoundElsewhere` listener, lazily spawning the cancellable wake thread if
    /// not yet started. Returns the subscription ID for [`Self::unsubscribe`].
    pub(crate) fn subscribe(&mut self, dir: PathBuf, listener: ExternalChangeListener) -> Result<u64, HardwoodError> {
        let id = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closing {
                return Err(HardwoodError::Closed);
            }
            let id = state.next_listener_id;
            state.next_listener_id += 1;
            state.listeners.push((id, listener));
            id
        };
        if self.thread.is_none() {
            let worker_shared = Arc::clone(&self.shared);
            let handle = std::thread::Builder::new()
                .name("elmdb-hw-wake".to_owned())
                .spawn(move || run_wake_loop(dir, worker_shared, DEFAULT_WAKE_POLL_INTERVAL))?;
            self.thread = Some(handle);
        }
        self.shared.cv.notify_one();
        Ok(id)
    }

    /// Removes a previously registered `onFoundElsewhere` listener.
    pub(crate) fn unsubscribe(&self, id: u64) -> bool {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let before = state.listeners.len();
        state.listeners.retain(|(existing, _)| *existing != id);
        state.listeners.len() != before
    }

    /// Polls `store` synchronously for any external commits since the last observation, firing
    /// registered `onFoundElsewhere` listeners outside the lock when an external commit is found.
    pub(crate) fn poll(&self, store: &HardwoodStore) -> Result<ExternalPollOutcome, HardwoodError> {
        let prev = {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.last_observed
        };
        let head_seq = store.committed()?;
        if head_seq == prev {
            return Ok(ExternalPollOutcome { found_elsewhere: false, head_seq, changes: Some(Vec::new()) });
        }
        let changes = store.changes(prev)?;
        let (found_elsewhere, listeners) = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.classify_and_advance(head_seq, changes.as_deref())
        };
        invoke_listeners(&listeners, head_seq);
        Ok(ExternalPollOutcome { found_elsewhere, head_seq, changes })
    }

    /// Polls `store` and returns `true` iff any external (non-local, non-maintenance) commit has
    /// occurred since the previous `changed_elsewhere()` call, clearing the latched flag.
    pub(crate) fn changed_elsewhere(&self, store: &HardwoodStore) -> Result<bool, HardwoodError> {
        let _ = self.poll(store)?;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let found = state.pending_changed_elsewhere;
        state.pending_changed_elsewhere = false;
        Ok(found)
    }

    /// Stops the background wake thread cleanly and joins it before the primary store closes.
    pub(crate) fn shutdown(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closing = true;
            state.listeners.clear();
            self.shared.cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ExternalChangePump {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn invoke_listeners(listeners: &[ExternalChangeListener], head_seq: Seq) {
    for listener in listeners {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            listener(head_seq);
        }));
    }
}

fn run_wake_loop(dir: PathBuf, shared: Arc<WakeShared>, poll_interval: Duration) {
    let Ok(worker_store) = HardwoodStore::open_existing(&dir) else {
        return;
    };

    loop {
        let (should_stop, has_listeners, prev) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closing {
                return;
            }
            if state.listeners.is_empty() {
                state = shared.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                if state.closing {
                    return;
                }
            } else {
                let (next_state, _) = shared.cv.wait_timeout(state, poll_interval).unwrap_or_else(|e| e.into_inner());
                state = next_state;
                if state.closing {
                    return;
                }
            }
            (state.closing, !state.listeners.is_empty(), state.last_observed)
        };
        if should_stop {
            return;
        }
        if !has_listeners {
            continue;
        }
        let Ok(head_seq) = worker_store.committed() else {
            continue;
        };
        if head_seq == prev {
            continue;
        }
        let changes = match worker_store.changes(prev) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let (_, listeners) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closing {
                return;
            }
            state.classify_and_advance(head_seq, changes.as_deref())
        };
        invoke_listeners(&listeners, head_seq);
    }
}
