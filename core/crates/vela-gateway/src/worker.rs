//! Tokio transport worker pool and internal callback commands for `Gateway`.

use std::time::Duration;

use tokio::runtime::{Builder as TokioRuntimeBuilder, Handle as TokioHandle, Runtime};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::{BusError, Command, Envelope, TraceContext};

use crate::codec::{GatewayError, GatewayRequest};
use crate::routing::{ConnId, ConnectionSender, TransportKind};

pub(crate) struct ConnectionOpened {
    pub(crate) conn_id: ConnId,
    pub(crate) kind: TransportKind,
    pub(crate) sender: ConnectionSender,
}

pub(crate) struct ConnectionInbound {
    pub(crate) conn_id: ConnId,
    pub(crate) request_id: String,
    pub(crate) action: Result<GatewayRequest, GatewayError>,
}

impl Command for ConnectionInbound {
    type Reply = ();
}

pub(crate) struct ConnectionClosed {
    pub(crate) conn_id: ConnId,
}

pub(crate) struct DrainElapsed;

#[derive(Clone)]
pub(crate) struct GatewayWorkerEndpoint {
    tokio: TokioHandle,
    accept_stop: CancellationToken,
    transport_stop: CancellationToken,
}

impl GatewayWorkerEndpoint {
    pub(crate) const fn tokio_handle(&self) -> &TokioHandle {
        &self.tokio
    }

    pub(crate) fn accept_stop_token(&self) -> CancellationToken {
        self.accept_stop.clone()
    }

    pub(crate) fn transport_stop_token(&self) -> CancellationToken {
        self.transport_stop.clone()
    }
}

pub(crate) struct GatewayWorker {
    runtime: Option<Runtime>,
    tokio: TokioHandle,
    accept_stop: CancellationToken,
    transport_stop: CancellationToken,
}

impl GatewayWorker {
    pub(crate) fn build(worker_threads: usize) -> Result<Self, BusError> {
        let runtime = TokioRuntimeBuilder::new_multi_thread()
            .worker_threads(worker_threads.max(1))
            .thread_name("vela-gateway-worker")
            .enable_all()
            .build()
            .map_err(|err| BusError::MailboxClosed {
                target: format!("gateway-tokio-init:{err}"),
            })?;
        let tokio = runtime.handle().clone();
        Ok(Self {
            runtime: Some(runtime),
            tokio,
            accept_stop: CancellationToken::new(),
            transport_stop: CancellationToken::new(),
        })
    }

    pub(crate) fn endpoint(&self) -> GatewayWorkerEndpoint {
        GatewayWorkerEndpoint {
            tokio: self.tokio.clone(),
            accept_stop: self.accept_stop.clone(),
            transport_stop: self.transport_stop.clone(),
        }
    }

    pub(crate) fn stop_accepting(&self) {
        self.accept_stop.cancel();
    }

    pub(crate) fn stop_all_transports(&self) {
        self.accept_stop.cancel();
        self.transport_stop.cancel();
    }

    pub(crate) fn schedule_shutdown_drain(
        &self,
        bus: BusHandle,
        mailbox: MailboxSender,
        drain_ms: u64,
    ) {
        self.tokio.spawn(async move {
            tokio::time::sleep(Duration::from_millis(drain_ms)).await;
            if let Err(err) =
                bus.send_control(&mailbox, Envelope::new(TraceContext::new(), DrainElapsed))
            {
                warn!(error = %err, "failed to deliver DrainElapsed control signal");
            }
        });
    }
}

impl Drop for GatewayWorker {
    fn drop(&mut self) {
        self.stop_all_transports();
        if let Some(rt) = self.runtime.take() {
            if TokioHandle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                rt.shutdown_timeout(Duration::from_millis(500));
            }
        }
    }
}
