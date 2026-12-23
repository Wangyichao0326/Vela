//! Transport abstractions, per-connection writer loops, and transport implementations.

pub(crate) mod cli;
pub(crate) mod ws;

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::routing::{ConnId, ConnectionSender, OutboundFrame};

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn allocate_conn_id() -> ConnId {
    ConnId(NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed))
}

pub(crate) fn create_connection_channel(
    capacity: usize,
    transport_stop: &CancellationToken,
) -> (
    ConnectionSender,
    mpsc::Receiver<OutboundFrame>,
    CancellationToken,
) {
    let (tx, rx) = mpsc::channel(capacity.max(1));
    let conn_close = transport_stop.child_token();
    let sender = ConnectionSender::new(tx, conn_close.clone());
    (sender, rx, conn_close)
}
