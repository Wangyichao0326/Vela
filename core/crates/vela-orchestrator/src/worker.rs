//! Lightweight `InitTimeout` timer thread delivering priority-lane callbacks.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::{BusError, Envelope, SessionId, TraceContext};

/// High-priority internal callback delivered when a `RunStart` `PendingInit` lock times out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InitTimeoutTick {
    pub(crate) session_id: SessionId,
    pub(crate) generation: u64,
}

#[derive(Default)]
struct TimerSchedule {
    queue: BTreeSet<(Instant, SessionId)>,
    entries: HashMap<SessionId, (Instant, u64)>,
    stopped: bool,
}

#[derive(Clone)]
struct TimerEndpoints {
    bus: BusHandle,
    mailbox: MailboxSender,
}

struct SharedTimer {
    endpoints: OnceLock<TimerEndpoints>,
    state: Mutex<TimerSchedule>,
    cv: Condvar,
}

/// Independent lightweight timing thread waking `Orchestrator` via priority-lane control messages.
pub(crate) struct InitTimeoutWorker {
    shared: Arc<SharedTimer>,
    thread: Option<JoinHandle<()>>,
}

impl InitTimeoutWorker {
    pub(crate) fn spawn() -> Result<Self, BusError> {
        let shared = Arc::new(SharedTimer {
            endpoints: OnceLock::new(),
            state: Mutex::new(TimerSchedule::default()),
            cv: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("vela-orchestrator-timer".to_owned())
            .spawn(move || run_timer_loop(&worker_shared))
            .map_err(|err| BusError::MailboxClosed {
                target: format!("orchestrator-timer-init:{err}"),
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub(crate) fn bind_endpoints(&self, bus: BusHandle, mailbox: MailboxSender) {
        let _ = self.shared.endpoints.set(TimerEndpoints { bus, mailbox });
    }

    pub(crate) fn schedule_init(&self, session_id: SessionId, deadline: Instant, generation: u64) {
        self.upsert(session_id, deadline, generation);
    }

    pub(crate) fn cancel_init(&self, session_id: &SessionId) {
        self.remove(session_id);
    }

    pub(crate) fn stop(&mut self) {
        if let Ok(mut guard) = self.shared.state.lock() {
            guard.stopped = true;
            guard.queue.clear();
            guard.entries.clear();
            self.shared.cv.notify_all();
        }
    }

    fn upsert(&self, key: SessionId, deadline: Instant, generation: u64) {
        if let Ok(mut guard) = self.shared.state.lock() {
            if guard.stopped {
                return;
            }
            if let Some((old_deadline, _)) =
                guard.entries.insert(key.clone(), (deadline, generation))
            {
                guard.queue.remove(&(old_deadline, key.clone()));
            }
            guard.queue.insert((deadline, key));
            self.shared.cv.notify_all();
        }
    }

    fn remove(&self, key: &SessionId) {
        if let Ok(mut guard) = self.shared.state.lock()
            && let Some((old_deadline, _)) = guard.entries.remove(key)
        {
            guard.queue.remove(&(old_deadline, key.clone()));
            self.shared.cv.notify_all();
        }
    }
}

impl Drop for InitTimeoutWorker {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_timer_loop(shared: &SharedTimer) {
    loop {
        let due = wait_next_due(shared);
        let Some((session_id, generation)) = due else {
            return;
        };
        let Some(ep) = shared.endpoints.get() else {
            continue;
        };
        dispatch_tick(ep, session_id, generation);
    }
}

fn wait_next_due(shared: &SharedTimer) -> Option<(SessionId, u64)> {
    let mut guard = shared.state.lock().ok()?;
    loop {
        if guard.stopped {
            return None;
        }
        let Some((next_deadline, next_key)) = guard.queue.first().cloned() else {
            guard = shared.cv.wait(guard).ok()?;
            continue;
        };
        let now = Instant::now();
        if next_deadline <= now {
            guard.queue.remove(&(next_deadline, next_key.clone()));
            if let Some((_, generation)) = guard.entries.remove(&next_key) {
                return Some((next_key, generation));
            }
            continue;
        }
        let wait_dur = next_deadline.saturating_duration_since(now);
        let wait_capped = wait_dur.min(Duration::from_mins(1));
        let (next_guard, _) = shared.cv.wait_timeout(guard, wait_capped).ok()?;
        guard = next_guard;
    }
}

fn dispatch_tick(ep: &TimerEndpoints, session_id: SessionId, generation: u64) {
    let trace = TraceContext::new().with_session_id(session_id.clone());
    let _ = ep.bus.send_control(
        &ep.mailbox,
        Envelope::new(
            trace,
            InitTimeoutTick {
                session_id,
                generation,
            },
        ),
    );
}
