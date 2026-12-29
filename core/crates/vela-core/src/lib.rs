//! Vela single-process kernel assembler and in-process `vela-protocol` host facade.

mod client;
mod config;
mod error;
mod metrics;
pub mod prelude;
mod runtime;

pub use tokio::sync::mpsc::error::TryRecvError;
pub use vela_bus::ShutdownReport;
pub use vela_config::{
    CompanionPaths, ConfigDiagnostic, EnvSource, MapEnv, ProcessEnv, ProviderCredentialStatus,
    ProviderDiagnostic, RebuildConfigReport, SessionBackend, auth, default_config_dir,
    resolve_user_config_path,
};
pub use vela_protocol as protocol;

pub use client::{
    VelaClient, VelaEvent, VelaEventKind, VelaInbound, VelaReply, VelaSessionSnapshot,
};
pub use config::{
    ConfigCheckReport, CorePathsReport, DEFAULT_ACTIVE_SHUTDOWN_GRACE,
    DEFAULT_PASSIVE_SHUTDOWN_GRACE, ShutdownGraceConfig, VelaOptions,
};
pub use error::{VelaCallError, VelaCallErrorCode, VelaError};
pub use metrics::VelaMetricsSnapshot;
pub use runtime::{DEFAULT_REQUEST_TIMEOUT, ExtensionCatalog, VelaCore};

pub use vela_mcp::{ServerState as McpServerState, Status as McpStatus};
pub use vela_skill::mentions as skill_mentions;
