//! Configuration types and defaults for the `Gateway` module.

use std::net::SocketAddr;

use thiserror::Error;

/// Default loopback WebSocket bind address for [`GatewayModuleConfig`].
pub const DEFAULT_WS_BIND_ADDR: &str = "127.0.0.1:0";
/// Default maximum incoming WebSocket frame payload size in bytes (`1 MiB`).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Default bounded outbound queue capacity per connected client.
pub const DEFAULT_CONNECTION_QUEUE_CAPACITY: usize = 256;
/// Default worker thread count for the `Gateway` Tokio transport runtime.
pub const DEFAULT_WORKER_THREADS: usize = 2;
/// Default shutdown drain window in milliseconds while flushing terminal events.
pub const DEFAULT_SHUTDOWN_DRAIN_MS: u64 = 200;

/// Error returned when [`GatewayModuleConfig::validate`] rejects an invalid setting.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GatewayConfigError {
    /// WebSocket bind address could not be parsed as a socket address.
    #[error("invalid gateway.ws_bind_addr {addr:?}: {reason}")]
    InvalidBindAddr {
        /// Configured address string.
        addr: String,
        /// Parse failure reason.
        reason: String,
    },
    /// WebSocket bind address is not a loopback address (`127.0.0.1` / `::1`).
    #[error("gateway.ws_bind_addr must be a loopback address, got {addr}")]
    NonLoopbackBindAddr {
        /// Configured non-loopback address.
        addr: String,
    },
    /// Numeric limit or capacity must be strictly positive.
    #[error("gateway.{field} must be >= 1")]
    ZeroLimit {
        /// Field name that failed validation.
        field: &'static str,
    },
}

/// Runtime configuration for mounting the `Gateway` module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayModuleConfig {
    /// Whether the local loopback WebSocket transport is enabled.
    pub enable_ws: bool,
    /// Loopback bind address for `LocalWebSocketTransport`.
    pub ws_bind_addr: String,
    /// Maximum incoming WebSocket frame size in bytes.
    pub max_frame_bytes: usize,
    /// Bounded outbound frame queue capacity per external connection.
    pub connection_queue_capacity: usize,
    /// Number of worker threads in the internal Tokio transport runtime.
    pub worker_threads: usize,
    /// Graceful drain window in milliseconds after `ShutdownSignal`.
    pub shutdown_drain_ms: u64,
}

impl Default for GatewayModuleConfig {
    fn default() -> Self {
        Self {
            enable_ws: true,
            ws_bind_addr: DEFAULT_WS_BIND_ADDR.to_owned(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            connection_queue_capacity: DEFAULT_CONNECTION_QUEUE_CAPACITY,
            worker_threads: DEFAULT_WORKER_THREADS,
            shutdown_drain_ms: DEFAULT_SHUTDOWN_DRAIN_MS,
        }
    }
}

impl GatewayModuleConfig {
    /// Returns a CLI-only configuration with WebSocket listening disabled.
    #[must_use]
    pub fn cli_only() -> Self {
        Self {
            enable_ws: false,
            ..Self::default()
        }
    }

    /// Validates configuration invariants, enforcing loopback-only WebSocket binding.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayConfigError`] if the bind address is invalid/non-loopback or any capacity
    /// setting is zero.
    pub fn validate(&self) -> Result<(), GatewayConfigError> {
        if self.enable_ws {
            let parsed: SocketAddr =
                self.ws_bind_addr
                    .parse()
                    .map_err(|err: std::net::AddrParseError| {
                        GatewayConfigError::InvalidBindAddr {
                            addr: self.ws_bind_addr.clone(),
                            reason: err.to_string(),
                        }
                    })?;
            if !parsed.ip().is_loopback() {
                return Err(GatewayConfigError::NonLoopbackBindAddr {
                    addr: self.ws_bind_addr.clone(),
                });
            }
        }
        if self.max_frame_bytes == 0 {
            return Err(GatewayConfigError::ZeroLimit {
                field: "max_frame_bytes",
            });
        }
        if self.connection_queue_capacity == 0 {
            return Err(GatewayConfigError::ZeroLimit {
                field: "connection_queue_capacity",
            });
        }
        if self.worker_threads == 0 {
            return Err(GatewayConfigError::ZeroLimit {
                field: "worker_threads",
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        assert_eq!(GatewayModuleConfig::default().validate(), Ok(()));
    }

    #[test]
    fn non_loopback_ws_addr_is_rejected() {
        let cfg = GatewayModuleConfig {
            ws_bind_addr: "0.0.0.0:8080".to_owned(),
            ..GatewayModuleConfig::default()
        };
        assert!(matches!(
            cfg.validate(),
            Err(GatewayConfigError::NonLoopbackBindAddr { .. })
        ));
    }

    #[test]
    fn cli_only_skips_ws_bind_validation() {
        let cfg = GatewayModuleConfig {
            enable_ws: false,
            ws_bind_addr: "not-an-addr".to_owned(),
            ..GatewayModuleConfig::default()
        };
        assert_eq!(cfg.validate(), Ok(()));
    }
}
