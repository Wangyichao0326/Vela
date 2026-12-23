//! In-process CLI transport with zero JSON serialization overhead.

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::{BusError, Envelope, TraceContext};

use crate::codec::{GatewayError, GatewayRequest, OutboundEvent, OutboundResponse};
use crate::routing::{ConnId, OutboundFrame, TransportKind};
use crate::transport::{allocate_conn_id, create_connection_channel};
use crate::worker::{ConnectionClosed, ConnectionInbound, ConnectionOpened};

/// Outbound frame delivered directly to an in-process CLI client without JSON encoding.
#[derive(Debug, Clone)]
pub enum CliOutbound {
    /// Strongly-typed response to a prior request.
    Response(OutboundResponse),
    /// Strongly-typed broadcast event for a subscribed root session.
    Event(OutboundEvent),
}

/// Client handle for driving the in-process CLI transport over memory channels.
pub struct CliTransportClient {
    conn_id: ConnId,
    bus: BusHandle,
    gateway_mailbox: MailboxSender,
    inbound_rx: mpsc::Receiver<CliOutbound>,
    close_token: CancellationToken,
}

impl std::fmt::Debug for CliTransportClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliTransportClient")
            .field("conn_id", &self.conn_id)
            .finish_non_exhaustive()
    }
}

impl CliTransportClient {
    /// Returns the assigned connection identifier.
    #[must_use]
    pub const fn conn_id(&self) -> ConnId {
        self.conn_id
    }

    /// Sends a typed request to `Gateway` without JSON serialization.
    ///
    /// # Errors
    ///
    /// Returns [`BusError`] if the `Gateway` mailbox is closed or full, or [`BusError::MailboxClosed`]
    /// if this connection has already been closed.
    pub fn send_request(
        &self,
        request_id: impl Into<String>,
        request: GatewayRequest,
    ) -> Result<(), BusError> {
        if self.close_token.is_cancelled() {
            return Err(BusError::MailboxClosed {
                target: format!("cli-conn-{}", self.conn_id.as_u64()),
            });
        }
        let req_id = request_id.into();
        let action = if req_id.trim().is_empty() {
            Err(GatewayError::invalid_request(
                "request id must not be empty",
            ))
        } else {
            Ok(request)
        };
        let cmd = ConnectionInbound {
            conn_id: self.conn_id,
            request_id: req_id,
            action,
        };
        let _ = self.bus.send_command(
            &self.gateway_mailbox,
            Envelope::new(TraceContext::new(), cmd),
        )?;
        Ok(())
    }

    /// Receives the next typed response or event for this CLI connection.
    pub async fn recv(&mut self) -> Option<CliOutbound> {
        self.inbound_rx.recv().await
    }

    /// Attempts a non-blocking receive of the next typed response or event.
    ///
    /// # Errors
    ///
    /// Returns [`mpsc::error::TryRecvError`] if no frame is ready or the channel is closed.
    pub fn try_recv(&mut self) -> Result<CliOutbound, mpsc::error::TryRecvError> {
        self.inbound_rx.try_recv()
    }

    /// Explicitly disconnects this CLI client from `Gateway`.
    pub fn close(self) {
        drop(self);
    }
}

impl Drop for CliTransportClient {
    fn drop(&mut self) {
        self.close_token.cancel();
        let _ = self.bus.send_control(
            &self.gateway_mailbox,
            Envelope::new(
                TraceContext::new(),
                ConnectionClosed {
                    conn_id: self.conn_id,
                },
            ),
        );
    }
}

pub(crate) fn open_cli_connection(
    worker: &crate::worker::GatewayWorkerEndpoint,
    bus: &BusHandle,
    gateway_mailbox: &MailboxSender,
    queue_capacity: usize,
) -> Result<CliTransportClient, BusError> {
    let accept_stop = worker.accept_stop_token();
    if accept_stop.is_cancelled() {
        return Err(BusError::MailboxClosed {
            target: "gateway-accept-stopped".to_owned(),
        });
    }

    let tokio = worker.tokio_handle();

    let conn_id = allocate_conn_id();
    let transport_stop = worker.transport_stop_token();
    let (sender, mut outbound_rx, close_token) =
        create_connection_channel(queue_capacity, &transport_stop);
    let (client_tx, client_rx) = mpsc::channel(queue_capacity.max(1));

    bus.send_control(
        gateway_mailbox,
        Envelope::new(
            TraceContext::new(),
            ConnectionOpened {
                conn_id,
                kind: TransportKind::Cli,
                sender,
            },
        ),
    )?;

    let task_bus = bus.clone();
    let task_mailbox = gateway_mailbox.clone();
    let task_close = close_token.clone();
    tokio.spawn(async move {
        loop {
            tokio::select! {
                biased;
                () = task_close.cancelled() => break,
                maybe_frame = outbound_rx.recv() => {
                    let Some(frame) = maybe_frame else { break; };
                    let item = match frame {
                        OutboundFrame::Response(resp) => CliOutbound::Response(resp),
                        OutboundFrame::Event(evt) => CliOutbound::Event(evt),
                    };
                    if client_tx.send(item).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = task_bus.send_control(
            &task_mailbox,
            Envelope::new(TraceContext::new(), ConnectionClosed { conn_id }),
        );
    });

    Ok(CliTransportClient {
        conn_id,
        bus: bus.clone(),
        gateway_mailbox: gateway_mailbox.clone(),
        inbound_rx: client_rx,
        close_token,
    })
}
