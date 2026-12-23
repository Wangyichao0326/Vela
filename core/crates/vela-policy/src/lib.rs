//! Vela `Policy` module: four-layer tool guardrail funnel, sequential human approval queue,
//! shared operation risk analysis, session-scoped grants, and rule hot reload.

mod approval;
mod cache;
mod config;
mod handle;
mod handlers;
mod metrics;
mod rules;
mod service;
mod worker;

pub use config::{DEFAULT_MAX_GRANTS_PER_ROOT_SESSION, PolicyModuleConfig};
pub use handle::PolicyHandle;
pub use metrics::{ApprovalCounts, PolicyMetrics, PolicyMetricsSnapshot};
pub use service::{POLICY_MODULE_ID, spawn_policy_module};
