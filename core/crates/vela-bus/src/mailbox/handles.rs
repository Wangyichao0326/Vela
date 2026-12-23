//! Sender and receiver endpoints for one mailbox.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use vela_protocol::{BusError, EventDeliveryClass};

use super::DeliveryLane;
use super::QueuedMessage;
use super::inner::{EventPushOutcome, MailboxInner, MailboxMetricsSnapshot};
use crate::opcode::ModuleId;

/// Cloneable sender endpoint for pushing commands, replies, and events into a module's mailbox.
#[derive(Clone)]
pub struct MailboxSender {
    pub(super) inner: Arc<MailboxInner>,
}

impl std::fmt::Debug for MailboxSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailboxSender")
            .field("owner", &self.inner.owner)
            .finish_non_exhaustive()
    }
}

impl MailboxSender {
    /// Returns the owning module identifier.
    #[must_use]
    pub fn owner(&self) -> &ModuleId {
        &self.inner.owner
    }

    /// Returns whether two senders point to the same underlying mailbox instance.
    #[must_use]
    pub fn same_mailbox(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Closes the mailbox, rejecting future writes and waking blocked receivers to drain.
    pub fn close(&self) {
        self.inner.close();
    }

    /// Returns a point-in-time metrics snapshot for this mailbox.
    #[must_use]
    pub fn metrics(&self) -> MailboxMetricsSnapshot {
        MailboxMetricsSnapshot {
            high_depth: self.inner.high.len_relaxed(),
            normal_depth: self.inner.normal.len_relaxed(),
            backpressure_rejections: self.inner.backpressure_rejections.load(Ordering::Relaxed),
            dropped_delta_events: self.inner.dropped_delta_events.load(Ordering::Relaxed),
            critical_event_failures: self.inner.critical_event_failures.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn push_command(
        &self,
        lane: DeliveryLane,
        msg: QueuedMessage,
    ) -> Result<(), BusError> {
        self.inner.push_with_backpressure(lane, msg)
    }

    pub(crate) fn push_reply(&self, msg: QueuedMessage) -> Result<(), BusError> {
        self.inner.push_with_backpressure(DeliveryLane::Normal, msg)
    }

    pub(crate) fn try_push_event(
        &self,
        class: EventDeliveryClass,
        msg: QueuedMessage,
    ) -> EventPushOutcome {
        self.inner.try_push_event(class, msg)
    }
}

/// Exclusive receiving endpoint owned by a module's OS thread.
pub struct MailboxReceiver {
    pub(super) inner: Arc<MailboxInner>,
}

impl MailboxReceiver {
    /// Creates a [`MailboxSender`] paired with this receiver.
    #[must_use]
    pub fn sender(&self) -> MailboxSender {
        MailboxSender {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Blocks until a message arrives or the mailbox is closed and drained.
    ///
    /// Strictly drains the priority (`High`) lane before reading from the `Normal` lane.
    #[must_use]
    pub(crate) fn recv(&self) -> Option<QueuedMessage> {
        loop {
            if let Some(msg) = self.try_recv() {
                return Some(msg);
            }
            if self.inner.closed.load(Ordering::SeqCst) {
                return self.try_recv();
            }

            let Ok(guard) = self.inner.wake_lock.lock() else {
                return None;
            };
            self.inner.waiters.fetch_add(1, Ordering::SeqCst);

            let has_work = self.inner.closed.load(Ordering::SeqCst)
                || self.inner.high.len_seq_cst() > 0
                || self.inner.normal.len_seq_cst() > 0;
            if has_work {
                self.inner.waiters.fetch_sub(1, Ordering::SeqCst);
                drop(guard);
                continue;
            }

            let wait_res = self.inner.not_empty.wait(guard);
            self.inner.waiters.fetch_sub(1, Ordering::SeqCst);
            if wait_res.is_err() {
                return None;
            }
        }
    }

    /// Attempts to pop the highest-priority pending message without blocking.
    pub(crate) fn try_recv(&self) -> Option<QueuedMessage> {
        self.inner
            .high
            .try_pop()
            .or_else(|| self.inner.normal.try_pop())
    }
}

impl Drop for MailboxReceiver {
    fn drop(&mut self) {
        self.inner.close();
    }
}
