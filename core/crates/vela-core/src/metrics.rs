//! Aggregated point-in-time observability snapshot across `Bus` and all 8 core modules.

use vela_bus::BusMetricsSnapshot;
use vela_config::ConfigMetricsSnapshot;
use vela_context::ContextMetricsSnapshot;
use vela_gateway::GatewayMetricsSnapshot;
use vela_model::ModelMetricsSnapshot;
use vela_orchestrator::OrchestratorMetricsSnapshot;
use vela_policy::PolicyMetricsSnapshot;
use vela_session::SessionMetricsSnapshot;
use vela_tool::ToolMetricsSnapshot;

/// Read-only observability snapshot aggregated by [`crate::VelaCore::metrics`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VelaMetricsSnapshot {
    /// In-process `Bus` routing table metrics.
    pub bus: BusMetricsSnapshot,
    /// `Config` service metrics.
    pub config: ConfigMetricsSnapshot,
    /// `Session` persistence metrics.
    pub session: SessionMetricsSnapshot,
    /// `Tool` execution metrics.
    pub tool: ToolMetricsSnapshot,
    /// `Model` HTTP/SSE gateway metrics.
    pub model: ModelMetricsSnapshot,
    /// `Policy` guardrail and approval queue metrics.
    pub policy: PolicyMetricsSnapshot,
    /// `Context` prompt assembly and cache metrics.
    pub context: ContextMetricsSnapshot,
    /// `Orchestrator` run and lock metrics.
    pub orchestrator: OrchestratorMetricsSnapshot,
    /// Internal `Gateway` in-process transport metrics.
    pub gateway: GatewayMetricsSnapshot,
}
