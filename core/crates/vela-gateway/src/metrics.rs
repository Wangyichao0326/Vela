//! Thread-safe runtime observability counters for the `Gateway` module.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Point-in-time snapshot of `Gateway` connections, queues, and boundary error metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GatewayMetricsSnapshot {
    /// Total currently registered active connections across all transports.
    pub active_connections: usize,
    /// Active in-process CLI connections.
    pub cli_connections: usize,
    /// Active local WebSocket connections.
    pub ws_connections: usize,
    /// Number of root sessions with at least one active subscriber.
    pub subscribed_sessions: usize,
    /// Number of in-flight `Bus` requests awaiting replies.
    pub pending_requests: usize,
    /// Total `DroppableDelta` events discarded due to full per-connection queues.
    pub dropped_delta_events: u64,
    /// Total connections forcibly closed because a `CriticalState` frame hit a full queue.
    pub slow_client_disconnects: u64,
    /// Total malformed or unsupported external protocol frames rejected at the boundary.
    pub protocol_errors: u64,
    /// Total unauthorized WebSocket handshake attempts rejected.
    pub auth_rejections: u64,
}

#[derive(Debug, Default)]
pub(crate) struct GatewayMetrics {
    active_connections: AtomicUsize,
    cli_connections: AtomicUsize,
    ws_connections: AtomicUsize,
    subscribed_sessions: AtomicUsize,
    pending_requests: AtomicUsize,
    dropped_delta_events: AtomicU64,
    slow_client_disconnects: AtomicU64,
    protocol_errors: AtomicU64,
    auth_rejections: AtomicU64,
}

impl GatewayMetrics {
    pub(crate) fn set_connection_counts(
        &self,
        active: usize,
        cli: usize,
        ws: usize,
        subscribed_sessions: usize,
    ) {
        self.active_connections.store(active, Ordering::Relaxed);
        self.cli_connections.store(cli, Ordering::Relaxed);
        self.ws_connections.store(ws, Ordering::Relaxed);
        self.subscribed_sessions
            .store(subscribed_sessions, Ordering::Relaxed);
    }

    pub(crate) fn set_pending_requests(&self, count: usize) {
        self.pending_requests.store(count, Ordering::Relaxed);
    }

    pub(crate) fn inc_dropped_deltas(&self, delta: u64) {
        if delta > 0 {
            self.dropped_delta_events
                .fetch_add(delta, Ordering::Relaxed);
        }
    }

    pub(crate) fn inc_slow_disconnects(&self, count: u64) {
        if count > 0 {
            self.slow_client_disconnects
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    pub(crate) fn inc_protocol_errors(&self) {
        self.protocol_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_auth_rejections(&self) {
        self.auth_rejections.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> GatewayMetricsSnapshot {
        GatewayMetricsSnapshot {
            active_connections: self.active_connections.load(Ordering::Relaxed),
            cli_connections: self.cli_connections.load(Ordering::Relaxed),
            ws_connections: self.ws_connections.load(Ordering::Relaxed),
            subscribed_sessions: self.subscribed_sessions.load(Ordering::Relaxed),
            pending_requests: self.pending_requests.load(Ordering::Relaxed),
            dropped_delta_events: self.dropped_delta_events.load(Ordering::Relaxed),
            slow_client_disconnects: self.slow_client_disconnects.load(Ordering::Relaxed),
            protocol_errors: self.protocol_errors.load(Ordering::Relaxed),
            auth_rejections: self.auth_rejections.load(Ordering::Relaxed),
        }
    }
}
