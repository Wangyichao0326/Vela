//! Per-lane bounded FIFO with a backpressure wait.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use vela_protocol::{MessageMeta, Opcode};

use crate::reply::{AnyPayload, ReplyTarget};

pub(crate) struct QueuedMessage {
    pub(crate) opcode: Opcode,
    pub(crate) meta: MessageMeta,
    pub(crate) payload: AnyPayload,
    pub(crate) reply_target: Option<ReplyTarget>,
}

struct LaneState {
    queue: VecDeque<QueuedMessage>,
    closed: bool,
}

pub(super) enum LanePushError {
    Closed,
    TimedOut,
}

#[derive(Clone, Copy)]
pub(super) enum TryPushStatus {
    Enqueued,
    Closed,
    LimitReached,
}

pub(super) struct Lane {
    capacity: usize,
    state: Mutex<LaneState>,
    not_full: Condvar,
    len: AtomicUsize,
}

impl Lane {
    pub(super) fn new(capacity: usize, initial_capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(LaneState {
                queue: VecDeque::with_capacity(initial_capacity),
                closed: false,
            }),
            not_full: Condvar::new(),
            len: AtomicUsize::new(0),
        }
    }

    pub(super) fn len_relaxed(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }

    pub(super) fn len_seq_cst(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }

    pub(super) fn push_with_backpressure(
        &self,
        msg: QueuedMessage,
        timeout: Duration,
    ) -> Result<(), LanePushError> {
        let deadline = Instant::now() + timeout;
        let Ok(mut guard) = self.state.lock() else {
            return Err(LanePushError::Closed);
        };

        loop {
            if guard.closed {
                return Err(LanePushError::Closed);
            }
            if guard.queue.len() < self.capacity {
                guard.queue.push_back(msg);
                self.len.fetch_add(1, Ordering::SeqCst);
                return Ok(());
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(LanePushError::TimedOut);
            }
            let wait_for = deadline.saturating_duration_since(now);
            let Ok((next_guard, _)) = self.not_full.wait_timeout(guard, wait_for) else {
                return Err(LanePushError::Closed);
            };
            guard = next_guard;
        }
    }

    pub(super) fn try_push_within_limit(
        &self,
        slot: &mut Option<QueuedMessage>,
        limit: usize,
    ) -> TryPushStatus {
        let Ok(mut guard) = self.state.lock() else {
            return TryPushStatus::Closed;
        };
        if guard.closed {
            return TryPushStatus::Closed;
        }
        if guard.queue.len() >= limit {
            return TryPushStatus::LimitReached;
        }
        if let Some(msg) = slot.take() {
            guard.queue.push_back(msg);
            self.len.fetch_add(1, Ordering::SeqCst);
        }
        TryPushStatus::Enqueued
    }

    pub(super) fn try_pop(&self) -> Option<QueuedMessage> {
        let mut guard = self.state.lock().ok()?;
        let msg = guard.queue.pop_front()?;
        self.len.fetch_sub(1, Ordering::SeqCst);
        self.not_full.notify_one();
        Some(msg)
    }

    pub(super) fn close(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.closed = true;
            self.not_full.notify_all();
        }
    }
}
