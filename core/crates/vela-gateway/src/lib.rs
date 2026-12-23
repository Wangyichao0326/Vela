//! Vela `Gateway` module: edge transports, `v1` protocol translation,
//! stateless `root_session_id` tree routing, and connection isolation.

mod codec;
mod config;
mod handle;
mod handlers;
mod metrics;
mod routing;
mod service;
mod transport;
mod worker;

pub use codec::{
    ClientRequest, ExternalTrace, GatewayError, GatewayErrorCode, GatewayEventKind, GatewayRequest,
    GatewayResult, OutboundEvent, OutboundResponse, PROTOCOL_VERSION_V1, ServerEvent,
    ServerResponse, SessionSnapshot,
};
pub use config::{
    DEFAULT_CONNECTION_QUEUE_CAPACITY, DEFAULT_MAX_FRAME_BYTES, DEFAULT_SHUTDOWN_DRAIN_MS,
    DEFAULT_WORKER_THREADS, DEFAULT_WS_BIND_ADDR, GatewayConfigError, GatewayModuleConfig,
};
pub use handle::GatewayHandle;
pub use metrics::GatewayMetricsSnapshot;
pub use routing::{ConnId, TransportKind};
pub use service::{GATEWAY_MODULE_ID, spawn_gateway_module};
pub use transport::cli::{CliOutbound, CliTransportClient};
