//! Connection registry, `root_session_id` tree subscriptions, `Syncing` reconnect buffer,
//! and per-connection bounded queue isolation.

use std::collections::{HashMap, HashSet};

use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;
use vela_protocol::{EventDeliveryClass, SessionId};

use crate::codec::{OutboundEvent, OutboundResponse};

/// Opaque per-connection identifier allocated by `Gateway`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnId(pub(crate) u64);

impl ConnId {
    /// Returns the numeric connection identifier.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Transport kind owning a registered connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportKind {
    /// In-process CLI channel transport.
    Cli,
    /// Local loopback WebSocket transport.
    WebSocket,
}

/// Frame queued into a connection's bounded outbound channel.
#[derive(Debug, Clone)]
pub(crate) enum OutboundFrame {
    Response(OutboundResponse),
    Event(OutboundEvent),
}

/// Bounded non-blocking outbound sender paired with a connection cancellation token.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionSender {
    tx: mpsc::Sender<OutboundFrame>,
    close_token: CancellationToken,
}

impl ConnectionSender {
    pub(crate) fn new(tx: mpsc::Sender<OutboundFrame>, close_token: CancellationToken) -> Self {
        Self { tx, close_token }
    }

    pub(crate) fn close(&self) {
        self.close_token.cancel();
    }
}

#[derive(Debug, Default)]
enum SubscriptionMode {
    #[default]
    Live,
    Syncing {
        buffer: Vec<OutboundEvent>,
    },
}

struct ConnectionEntry {
    kind: TransportKind,
    sender: ConnectionSender,
    sessions: HashSet<SessionId>,
}

/// Outcome returned after routing a broadcast event across subscribed connections.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RouteOutcome {
    pub(crate) dropped_deltas: u64,
    pub(crate) slow_disconnects: u64,
}

#[derive(Default)]
pub(crate) struct RoutingTable {
    connections: HashMap<ConnId, ConnectionEntry>,
    subscriptions: HashMap<(SessionId, ConnId), SubscriptionMode>,
    session_index: HashMap<SessionId, HashSet<ConnId>>,
}

impl RoutingTable {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn register_connection(
        &mut self,
        conn_id: ConnId,
        kind: TransportKind,
        sender: ConnectionSender,
    ) {
        self.connections.insert(
            conn_id,
            ConnectionEntry {
                kind,
                sender,
                sessions: HashSet::new(),
            },
        );
    }

    pub(crate) fn contains_connection(&self, conn_id: ConnId) -> bool {
        self.connections.contains_key(&conn_id)
    }

    pub(crate) fn remove_connection(&mut self, conn_id: ConnId) -> bool {
        let Some(entry) = self.connections.remove(&conn_id) else {
            return false;
        };
        entry.sender.close();
        for session_id in entry.sessions {
            self.subscriptions.remove(&(session_id.clone(), conn_id));
            if let Some(conns) = self.session_index.get_mut(&session_id) {
                conns.remove(&conn_id);
                if conns.is_empty() {
                    self.session_index.remove(&session_id);
                }
            }
        }
        true
    }

    pub(crate) fn close_all(&mut self) {
        let ids: Vec<ConnId> = self.connections.keys().copied().collect();
        for conn_id in ids {
            self.remove_connection(conn_id);
        }
    }

    pub(crate) fn subscribe_live(&mut self, conn_id: ConnId, session_id: SessionId) -> bool {
        let Some(entry) = self.connections.get_mut(&conn_id) else {
            return false;
        };
        entry.sessions.insert(session_id.clone());
        self.session_index
            .entry(session_id.clone())
            .or_default()
            .insert(conn_id);
        self.subscriptions
            .insert((session_id, conn_id), SubscriptionMode::Live);
        true
    }

    pub(crate) fn begin_syncing(&mut self, conn_id: ConnId, session_id: SessionId) -> bool {
        let Some(entry) = self.connections.get_mut(&conn_id) else {
            return false;
        };
        entry.sessions.insert(session_id.clone());
        self.session_index
            .entry(session_id.clone())
            .or_default()
            .insert(conn_id);
        self.subscriptions.insert(
            (session_id, conn_id),
            SubscriptionMode::Syncing { buffer: Vec::new() },
        );
        true
    }

    pub(crate) fn send_response(&mut self, conn_id: ConnId, response: OutboundResponse) -> bool {
        let Some(entry) = self.connections.get(&conn_id) else {
            return false;
        };
        match entry.sender.tx.try_send(OutboundFrame::Response(response)) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Closed(_)) => {
                self.remove_connection(conn_id);
                false
            }
        }
    }

    pub(crate) fn abort_syncing(&mut self, conn_id: ConnId, session_id: &SessionId) {
        let key = (session_id.clone(), conn_id);
        self.subscriptions.remove(&key);
        if let Some(entry) = self.connections.get_mut(&conn_id) {
            entry.sessions.remove(session_id);
        }
        if let Some(conns) = self.session_index.get_mut(session_id) {
            conns.remove(&conn_id);
            if conns.is_empty() {
                self.session_index.remove(session_id);
            }
        }
    }

    pub(crate) fn finish_syncing(
        &mut self,
        conn_id: ConnId,
        session_id: &SessionId,
    ) -> RouteOutcome {
        let key = (session_id.clone(), conn_id);
        let buffered = match self.subscriptions.get_mut(&key) {
            Some(SubscriptionMode::Syncing { buffer }) => std::mem::take(buffer),
            _ => return RouteOutcome::default(),
        };
        self.subscriptions.insert(key, SubscriptionMode::Live);

        let mut outcome = RouteOutcome::default();
        for event in buffered {
            self.deliver_to_connection(conn_id, event, &mut outcome);
            if !self.contains_connection(conn_id) {
                break;
            }
        }
        outcome
    }

    pub(crate) fn route_event(&mut self, event: &OutboundEvent) -> RouteOutcome {
        let Some(route_key) = event.route_session_id().cloned() else {
            return RouteOutcome::default();
        };
        let Some(targets) = self.session_index.get(&route_key) else {
            return RouteOutcome::default();
        };

        let conn_ids: Vec<ConnId> = targets.iter().copied().collect();
        let mut outcome = RouteOutcome::default();

        for conn_id in conn_ids {
            let key = (route_key.clone(), conn_id);
            match self.subscriptions.get_mut(&key) {
                Some(SubscriptionMode::Syncing { buffer }) => {
                    buffer.push(event.clone());
                }
                Some(SubscriptionMode::Live) => {
                    self.deliver_to_connection(conn_id, event.clone(), &mut outcome);
                }
                None => {}
            }
        }
        outcome
    }

    pub(crate) fn counts(&self) -> (usize, usize, usize, usize) {
        let mut cli = 0usize;
        let mut ws = 0usize;
        for entry in self.connections.values() {
            match entry.kind {
                TransportKind::Cli => cli = cli.saturating_add(1),
                TransportKind::WebSocket => ws = ws.saturating_add(1),
            }
        }
        (self.connections.len(), cli, ws, self.session_index.len())
    }

    fn deliver_to_connection(
        &mut self,
        conn_id: ConnId,
        event: OutboundEvent,
        outcome: &mut RouteOutcome,
    ) {
        let delivery_class = event.delivery_class;
        let Some(entry) = self.connections.get(&conn_id) else {
            return;
        };
        match entry.sender.tx.try_send(OutboundFrame::Event(event)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => match delivery_class {
                EventDeliveryClass::DroppableDelta => {
                    outcome.dropped_deltas = outcome.dropped_deltas.saturating_add(1);
                }
                EventDeliveryClass::CriticalState => {
                    outcome.slow_disconnects = outcome.slow_disconnects.saturating_add(1);
                    self.remove_connection(conn_id);
                }
            },
            Err(TrySendError::Closed(_)) => {
                self.remove_connection(conn_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use vela_protocol::contracts::model::ModelTextDelta;
    use vela_protocol::contracts::orchestrator::RunStarted;
    use vela_protocol::{ProfileId, RunId, TraceContext};

    use super::*;
    use crate::codec::GatewayEventKind;

    fn sid(s: &str) -> SessionId {
        SessionId::new(s).unwrap_or_else(|_| unreachable!())
    }

    fn make_delta(root: &str, text: &str) -> OutboundEvent {
        OutboundEvent {
            delivery_class: EventDeliveryClass::DroppableDelta,
            trace: TraceContext::new()
                .with_session_id(sid("child-1"))
                .with_root_session_id(sid(root)),
            kind: GatewayEventKind::ModelTextDelta(ModelTextDelta {
                delta: text.to_owned(),
                attempt: 1,
            }),
        }
    }

    fn make_critical(root: &str) -> OutboundEvent {
        OutboundEvent {
            delivery_class: EventDeliveryClass::CriticalState,
            trace: TraceContext::new().with_root_session_id(sid(root)),
            kind: GatewayEventKind::RunStarted(RunStarted {
                session_id: sid(root),
                root_session_id: sid(root),
                run_id: RunId::new("run-1").unwrap_or_else(|_| unreachable!()),
                parent_run_id: None,
                parent_tool_call_id: None,
                profile_id: ProfileId::default(),
            }),
        }
    }

    #[test]
    fn slow_client_drops_delta_but_disconnects_on_critical_state() {
        let mut table = RoutingTable::new();
        let (tx, mut rx) = mpsc::channel(1);
        let conn = ConnId(1);
        table.register_connection(
            conn,
            TransportKind::WebSocket,
            ConnectionSender::new(tx, CancellationToken::new()),
        );
        assert!(table.subscribe_live(conn, sid("root-1")));

        // Fill capacity=1.
        let r1 = table.route_event(&make_delta("root-1", "a"));
        assert_eq!(r1, RouteOutcome::default());

        // Droppable delta on full queue is discarded without disconnecting.
        let r2 = table.route_event(&make_delta("root-1", "b"));
        assert_eq!(r2.dropped_deltas, 1);
        assert_eq!(r2.slow_disconnects, 0);
        assert!(table.contains_connection(conn));

        // Critical state on full queue forces immediate disconnect.
        let r3 = table.route_event(&make_critical("root-1"));
        assert_eq!(r3.slow_disconnects, 1);
        assert!(!table.contains_connection(conn));

        let _ = rx.try_recv();
    }

    #[test]
    fn syncing_buffers_events_until_finish_syncing() {
        let mut table = RoutingTable::new();
        let (tx, mut rx) = mpsc::channel(8);
        let conn = ConnId(2);
        table.register_connection(
            conn,
            TransportKind::Cli,
            ConnectionSender::new(tx, CancellationToken::new()),
        );
        assert!(table.begin_syncing(conn, sid("root-2")));

        table.route_event(&make_delta("root-2", "buffered-1"));
        assert!(rx.try_recv().is_err());

        table.finish_syncing(conn, &sid("root-2"));
        assert!(matches!(
            rx.try_recv(),
            Ok(OutboundFrame::Event(OutboundEvent {
                kind: GatewayEventKind::ModelTextDelta(_),
                ..
            }))
        ));
    }
}
