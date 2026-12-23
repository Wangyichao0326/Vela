//! Shared mailbox state and the event delivery drop policy.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use tracing::error;
use vela_protocol::{BusError, EventDeliveryClass};

use super::lane::{Lane, LanePushError, QueuedMessage, TryPushStatus};
use super::{DeliveryLane, MailboxConfig};
use crate::opcode::ModuleId;

/// Snapshot of queue depth and drop/backpressure counters for a single mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MailboxMetricsSnapshot {
    /// Current messages waiting in the priority lane.
    pub high_depth: usize,
    /// Current messages waiting in the normal lane.
    pub normal_depth: usize,
    /// Cumulative command/reply rejections due to backpressure timeout.
    pub backpressure_rejections: u64,
    /// Cumulative [`EventDeliveryClass::DroppableDelta`] drops at or above high watermark.
    pub dropped_delta_events: u64,
    /// Cumulative [`EventDeliveryClass::CriticalState`] delivery failures when completely full.
    pub critical_event_failures: u64,
}

/// Outcome of attempting a non-blocking event push into a subscriber mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventPushOutcome {
    /// Event was enqueued.
    Enqueued,
    /// Droppable delta skipped because normal lane reached high watermark.
    DroppedDelta,
    /// Critical event failed because normal lane was completely full or mailbox was closed.
    FailedCritical,
}

pub(super) struct MailboxInner {
    pub(super) owner: ModuleId,
    pub(super) config: MailboxConfig,
    pub(super) high: Lane,
    pub(super) normal: Lane,
    pub(super) closed: AtomicBool,
    pub(super) wake_lock: Mutex<()>,
    pub(super) not_empty: Condvar,
    pub(super) waiters: AtomicUsize,
    pub(super) backpressure_rejections: AtomicU64,
    pub(super) dropped_delta_events: AtomicU64,
    pub(super) critical_event_failures: AtomicU64,
}

impl MailboxInner {
    const fn lane(&self, lane: DeliveryLane) -> &Lane {
        match lane {
            DeliveryLane::High => &self.high,
            DeliveryLane::Normal => &self.normal,
        }
    }

    fn notify_receiver(&self) {
        if self.waiters.load(Ordering::SeqCst) > 0
            && let Ok(_guard) = self.wake_lock.lock()
        {
            self.not_empty.notify_one();
        }
    }

    pub(super) fn close(&self) {
        // Close both lanes before publishing `self.closed` so a draining receiver
        // never observes `closed == true` while a producer can still enqueue.
        self.high.close();
        self.normal.close();
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(_guard) = self.wake_lock.lock() {
            self.not_empty.notify_all();
        }
    }

    pub(super) fn push_with_backpressure(
        &self,
        lane: DeliveryLane,
        msg: QueuedMessage,
    ) -> Result<(), BusError> {
        match self
            .lane(lane)
            .push_with_backpressure(msg, self.config.send_timeout)
        {
            Ok(()) => {
                self.notify_receiver();
                Ok(())
            }
            Err(LanePushError::Closed) => Err(BusError::MailboxClosed {
                target: self.owner.to_string(),
            }),
            Err(LanePushError::TimedOut) => {
                self.backpressure_rejections.fetch_add(1, Ordering::Relaxed);
                Err(BusError::BackpressureTimeout {
                    target: self.owner.to_string(),
                })
            }
        }
    }

    pub(super) fn try_push_event(
        &self,
        class: EventDeliveryClass,
        msg: QueuedMessage,
    ) -> EventPushOutcome {
        let limit = match class {
            EventDeliveryClass::DroppableDelta => self.config.normal_high_watermark,
            EventDeliveryClass::CriticalState => self.config.normal_capacity,
        };
        let mut slot = Some(msg);

        match self.normal.try_push_within_limit(&mut slot, limit) {
            TryPushStatus::Enqueued => {
                self.notify_receiver();
                EventPushOutcome::Enqueued
            }
            TryPushStatus::Closed => self.record_event_rejection(class),
            TryPushStatus::LimitReached => match class {
                EventDeliveryClass::DroppableDelta => {
                    self.dropped_delta_events.fetch_add(1, Ordering::Relaxed);
                    EventPushOutcome::DroppedDelta
                }
                EventDeliveryClass::CriticalState => self.retry_critical_push(&mut slot),
            },
        }
    }

    fn retry_critical_push(&self, slot: &mut Option<QueuedMessage>) -> EventPushOutcome {
        std::thread::yield_now();
        match self
            .normal
            .try_push_within_limit(slot, self.config.normal_capacity)
        {
            TryPushStatus::Enqueued => {
                self.notify_receiver();
                EventPushOutcome::Enqueued
            }
            TryPushStatus::Closed | TryPushStatus::LimitReached => self.record_critical_drop(),
        }
    }

    fn record_event_rejection(&self, class: EventDeliveryClass) -> EventPushOutcome {
        match class {
            EventDeliveryClass::DroppableDelta => {
                self.dropped_delta_events.fetch_add(1, Ordering::Relaxed);
                EventPushOutcome::DroppedDelta
            }
            EventDeliveryClass::CriticalState => self.record_critical_drop(),
        }
    }

    fn record_critical_drop(&self) -> EventPushOutcome {
        let count = self.critical_event_failures.fetch_add(1, Ordering::Relaxed) + 1;
        error!(
            target = %self.owner,
            critical_event_failures = count,
            "critical state event dropped because target mailbox normal lane is full or closed"
        );
        EventPushOutcome::FailedCritical
    }
}
