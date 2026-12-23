//! Dual-lane bounded priority mailbox with high-watermark capacity reservation.
//!
//! `lane` holds the per-lane queue primitives, `inner` the shared state and the
//! event drop policy, and `handles` the sender/receiver pair modules talk to.

mod handles;
mod inner;
mod lane;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::opcode::ModuleId;

pub use handles::{MailboxReceiver, MailboxSender};
pub use inner::{EventPushOutcome, MailboxMetricsSnapshot};
pub(crate) use lane::QueuedMessage;

use inner::MailboxInner;
use lane::Lane;

/// Default high-priority lane capacity for control-plane signals.
pub const DEFAULT_HIGH_LANE_CAPACITY: usize = 1024;
/// Default normal-priority lane capacity for ordinary commands, replies, and events.
pub const DEFAULT_NORMAL_LANE_CAPACITY: usize = 16384;
/// Default normal-lane high-watermark numerator (`75%`) reserving `25%` for critical traffic.
pub const DEFAULT_HIGH_WATERMARK_NUM: usize = 3;
/// Default normal-lane high-watermark denominator (`75%`).
pub const DEFAULT_HIGH_WATERMARK_DEN: usize = 4;
/// Default bounded wait timeout when pushing commands or replies into a full lane.
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_millis(50);

/// Target lane inside the dual-lane priority mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DeliveryLane {
    /// Control-plane priority lane drained strictly before [`Self::Normal`].
    High,
    /// Standard lane for commands, replies, and events.
    #[default]
    Normal,
}

/// Configuration for a module's dual-lane bounded priority mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxConfig {
    /// Capacity of the priority (`High`) lane.
    pub high_capacity: usize,
    /// Capacity of the `Normal` lane.
    pub normal_capacity: usize,
    /// Threshold below which
    /// [`DroppableDelta`](vela_protocol::EventDeliveryClass::DroppableDelta) events may enqueue.
    pub normal_high_watermark: usize,
    /// Maximum time to wait for space when sending commands or replies.
    pub send_timeout: Duration,
}

impl MailboxConfig {
    /// Creates a custom mailbox configuration, clamping capacities to at least `1`
    /// and ensuring `normal_high_watermark <= normal_capacity`.
    #[must_use]
    pub fn new(high_capacity: usize, normal_capacity: usize, send_timeout: Duration) -> Self {
        let high = high_capacity.max(1);
        let normal = normal_capacity.max(1);
        let watermark = (normal * DEFAULT_HIGH_WATERMARK_NUM / DEFAULT_HIGH_WATERMARK_DEN).max(1);
        Self {
            high_capacity: high,
            normal_capacity: normal,
            normal_high_watermark: watermark.min(normal),
            send_timeout,
        }
    }

    /// Creates a configuration suited for high-throughput subscribers such as `Gateway`.
    #[must_use]
    pub fn high_throughput(normal_capacity: usize) -> Self {
        Self::new(
            DEFAULT_HIGH_LANE_CAPACITY,
            normal_capacity.max(16_384),
            DEFAULT_SEND_TIMEOUT,
        )
    }
}

impl Default for MailboxConfig {
    fn default() -> Self {
        Self::new(
            DEFAULT_HIGH_LANE_CAPACITY,
            DEFAULT_NORMAL_LANE_CAPACITY,
            DEFAULT_SEND_TIMEOUT,
        )
    }
}

/// Creates a bounded dual-lane priority mailbox split into sender and receiver handles.
#[must_use]
pub fn priority_mailbox(
    owner: ModuleId,
    config: MailboxConfig,
) -> (MailboxSender, MailboxReceiver) {
    let inner = Arc::new(MailboxInner {
        owner,
        config,
        high: Lane::new(config.high_capacity, config.high_capacity),
        normal: Lane::new(config.normal_capacity, config.normal_capacity.min(256)),
        closed: AtomicBool::new(false),
        wake_lock: Mutex::new(()),
        not_empty: Condvar::new(),
        waiters: AtomicUsize::new(0),
        backpressure_rejections: AtomicU64::new(0),
        dropped_delta_events: AtomicU64::new(0),
        critical_event_failures: AtomicU64::new(0),
    });
    (
        MailboxSender {
            inner: Arc::clone(&inner),
        },
        MailboxReceiver { inner },
    )
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::time::Instant;

    use vela_protocol::{
        BusError, EventDeliveryClass, MessageMeta, Opcode, OpcodeKind, TraceContext,
    };

    use super::*;

    fn test_msg(tag: &str) -> QueuedMessage {
        QueuedMessage {
            opcode: Opcode::new(1, OpcodeKind::Event),
            meta: MessageMeta::new(TraceContext::new()),
            payload: Box::new(tag.to_owned()),
            reply_target: None,
        }
    }

    #[test]
    fn priority_lane_preempts_normal_lane() -> Result<(), Box<dyn Error>> {
        let owner = ModuleId::new("test-mod")?;
        let (sender, receiver) = priority_mailbox(owner, MailboxConfig::default());

        sender.push_command(DeliveryLane::Normal, test_msg("normal-1"))?;
        sender.push_command(DeliveryLane::Normal, test_msg("normal-2"))?;
        sender.push_command(DeliveryLane::High, test_msg("high-cancel"))?;

        let first = receiver.try_recv().ok_or("expected first message")?;
        let first_tag = first.payload.downcast::<String>().map_err(|_| "bad cast")?;
        assert_eq!(*first_tag, "high-cancel");

        let second = receiver.try_recv().ok_or("expected second message")?;
        let second_tag = second
            .payload
            .downcast::<String>()
            .map_err(|_| "bad cast")?;
        assert_eq!(*second_tag, "normal-1");
        Ok(())
    }

    #[test]
    fn droppable_delta_respects_75_percent_watermark_reservation() -> Result<(), Box<dyn Error>> {
        let owner = ModuleId::new("gateway")?;
        let config = MailboxConfig::new(4, 4, Duration::from_millis(10));
        assert_eq!(config.normal_high_watermark, 3);
        let (sender, receiver) = priority_mailbox(owner, config);

        for idx in 0..3 {
            let outcome = sender.try_push_event(
                EventDeliveryClass::DroppableDelta,
                test_msg(&format!("delta-{idx}")),
            );
            assert_eq!(outcome, EventPushOutcome::Enqueued);
        }

        // At 3/4 (75%), droppable deltas must be rejected while top 25% stays reserved.
        let dropped =
            sender.try_push_event(EventDeliveryClass::DroppableDelta, test_msg("delta-drop"));
        assert_eq!(dropped, EventPushOutcome::DroppedDelta);

        // CriticalState events can still claim the reserved 25% slot.
        let critical =
            sender.try_push_event(EventDeliveryClass::CriticalState, test_msg("run-finished"));
        assert_eq!(critical, EventPushOutcome::Enqueued);

        // Now 4/4 full: another critical event reports FailedCritical without blocking.
        let overflow =
            sender.try_push_event(EventDeliveryClass::CriticalState, test_msg("overflow"));
        assert_eq!(overflow, EventPushOutcome::FailedCritical);

        let metrics = sender.metrics();
        assert_eq!(metrics.normal_depth, 4);
        assert_eq!(metrics.dropped_delta_events, 1);
        assert_eq!(metrics.critical_event_failures, 1);

        drop(receiver);
        Ok(())
    }

    #[test]
    fn backpressure_timeout_when_lane_is_full() -> Result<(), Box<dyn Error>> {
        let owner = ModuleId::new("slow-worker")?;
        let config = MailboxConfig::new(2, 1, Duration::from_millis(15));
        let (sender, _receiver) = priority_mailbox(owner, config);

        sender.push_command(DeliveryLane::Normal, test_msg("first"))?;
        let err = sender
            .push_command(DeliveryLane::Normal, test_msg("second"))
            .err()
            .ok_or("expected backpressure timeout")?;
        assert!(matches!(err, BusError::BackpressureTimeout { .. }));
        assert_eq!(sender.metrics().backpressure_rejections, 1);
        Ok(())
    }

    #[test]
    fn normal_backpressure_does_not_block_high_lane() -> Result<(), Box<dyn Error>> {
        let owner = ModuleId::new("isolated-lanes")?;
        let config = MailboxConfig::new(2, 1, Duration::from_millis(80));
        let (sender, receiver) = priority_mailbox(owner, config);

        sender.push_command(DeliveryLane::Normal, test_msg("normal-full"))?;

        let normal_sender = sender.clone();
        let blocked_normal = std::thread::spawn(move || {
            normal_sender.push_command(DeliveryLane::Normal, test_msg("normal-blocked"))
        });

        // Give the normal sender thread a moment to block on `normal.not_full`.
        std::thread::sleep(Duration::from_millis(10));

        // High lane uses an independent lock and must succeed immediately.
        let started = Instant::now();
        sender.push_command(DeliveryLane::High, test_msg("high-fast"))?;
        assert!(started.elapsed() < Duration::from_millis(30));

        let first = receiver.try_recv().ok_or("expected high message first")?;
        let first_tag = first.payload.downcast::<String>().map_err(|_| "bad cast")?;
        assert_eq!(*first_tag, "high-fast");

        // Drain normal-full so the blocked normal sender wakes up and completes.
        let second = receiver.try_recv().ok_or("expected normal message")?;
        let second_tag = second
            .payload
            .downcast::<String>()
            .map_err(|_| "bad cast")?;
        assert_eq!(*second_tag, "normal-full");

        blocked_normal
            .join()
            .map_err(|_| "blocked normal thread panicked")??;
        let third = receiver.recv().ok_or("expected unblocked normal message")?;
        let third_tag = third.payload.downcast::<String>().map_err(|_| "bad cast")?;
        assert_eq!(*third_tag, "normal-blocked");
        Ok(())
    }

    #[test]
    fn concurrent_producers_wake_and_drain_on_close() -> Result<(), Box<dyn Error>> {
        let owner = ModuleId::new("mpsc-drain")?;
        let config = MailboxConfig::new(128, 256, Duration::from_millis(200));
        let (sender, receiver) = priority_mailbox(owner, config);

        let consumer = std::thread::spawn(move || {
            let mut count = 0_usize;
            while receiver.recv().is_some() {
                count += 1;
            }
            count
        });

        let mut producers = Vec::new();
        for worker in 0..4_usize {
            let tx = sender.clone();
            producers.push(std::thread::spawn(move || -> Result<(), BusError> {
                for idx in 0..100_usize {
                    let lane = if idx % 5 == 0 {
                        DeliveryLane::High
                    } else {
                        DeliveryLane::Normal
                    };
                    tx.push_command(lane, test_msg(&format!("w{worker}-{idx}")))?;
                }
                Ok(())
            }));
        }

        for handle in producers {
            handle.join().map_err(|_| "producer thread panicked")??;
        }
        sender.close();

        let drained_count = consumer.join().map_err(|_| "consumer thread panicked")?;
        assert_eq!(drained_count, 400);
        Ok(())
    }
}
