//! External control handle returned after mounting `Gateway` onto [`vela_bus::BusRuntime`].

use std::net::SocketAddr;
use std::sync::Arc;

use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::{BusError, SecretString};

use crate::metrics::{GatewayMetrics, GatewayMetricsSnapshot};
use crate::transport::cli::{CliTransportClient, open_cli_connection};
use crate::worker::GatewayWorkerEndpoint;

/// Handle returned after mounting `Gateway` on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct GatewayHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) bus: BusHandle,
    pub(crate) worker: GatewayWorkerEndpoint,
    pub(crate) metrics: Arc<GatewayMetrics>,
    pub(crate) queue_capacity: usize,
    pub(crate) ws_addr: Option<SocketAddr>,
    pub(crate) ws_token: Option<SecretString>,
}

impl std::fmt::Debug for GatewayWorkerEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayWorkerEndpoint")
            .finish_non_exhaustive()
    }
}

impl GatewayHandle {
    /// Returns the `Gateway` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Gateway` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> GatewayMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Returns the bound loopback WebSocket address, if WebSocket transport is enabled.
    #[must_use]
    pub const fn ws_addr(&self) -> Option<SocketAddr> {
        self.ws_addr
    }

    /// Returns the per-startup WebSocket handshake token, if WebSocket transport is enabled.
    #[must_use]
    pub const fn ws_token(&self) -> Option<&SecretString> {
        self.ws_token.as_ref()
    }

    /// Opens an in-process CLI transport connection with zero JSON serialization.
    ///
    /// # Errors
    ///
    /// Returns [`BusError`] if the `Gateway` is stopping or its mailbox is closed.
    pub fn open_cli_connection(&self) -> Result<CliTransportClient, BusError> {
        open_cli_connection(&self.worker, &self.bus, &self.mailbox, self.queue_capacity)
    }
}
