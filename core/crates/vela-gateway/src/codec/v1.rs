//! Versioned (`v1`) full-duplex JSON wire frame DTOs for external `Gateway` transports.

use serde::{Deserialize, Serialize};
use vela_protocol::{
    ApprovalDecision, ApprovalScope, CancelReason, ConversationMessage, FinishReason,
    ModelErrorCode, StepRecord, StepStatus, TokenUsage, ToolRiskLevel, TraceContext,
};

use crate::codec::error::GatewayError;

/// Supported external protocol version string.
pub const PROTOCOL_VERSION_V1: &str = "1";

/// Inbound client request frame (`Client -> Gateway`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRequest {
    /// Wire protocol version (must be `"1"`).
    pub version: String,
    /// Client-assigned correlation identifier echoed in [`ServerResponse`].
    pub id: String,
    /// Target RPC method name (e.g., `"session.create"`, `"run.start"`).
    pub method: String,
    /// Method-specific JSON parameters.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Outbound response frame (`Gateway -> Client`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerResponse {
    /// Echoed [`ClientRequest::id`].
    pub id: String,
    /// `true` when the request succeeded.
    pub ok: bool,
    /// Serialized result payload when `ok == true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Boundary error payload when `ok == false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<GatewayError>,
}

/// Tree-routing trace metadata attached to every [`ServerEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTrace {
    /// Session identifier where the event originated.
    pub session_id: Option<String>,
    /// Top-level root session identifier for stateless tree routing.
    pub root_session_id: Option<String>,
    /// Run identifier, if scoped to a run.
    pub run_id: Option<String>,
    /// Parent run identifier when emitted by a single-level sub-agent.
    pub parent_run_id: Option<String>,
    /// One-based step index, if scoped to a step.
    pub step_index: Option<u32>,
}

impl From<&TraceContext> for ExternalTrace {
    fn from(trace: &TraceContext) -> Self {
        Self {
            session_id: trace.session_id.as_ref().map(|id| id.as_str().to_owned()),
            root_session_id: trace
                .root_session_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            run_id: trace.run_id.as_ref().map(|id| id.as_str().to_owned()),
            parent_run_id: trace
                .parent_run_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            step_index: trace.step_index.map(vela_protocol::StepIndex::as_u32),
        }
    }
}

/// Outbound push event frame (`Gateway -> Client`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerEvent {
    /// External event topic (e.g., `"run.started"`, `"model.text_delta"`).
    pub topic: String,
    /// Session/run tree trace metadata.
    pub trace: ExternalTrace,
    /// Topic-specific JSON payload.
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct SessionCreateParams {
    pub(crate) profile_id: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) working_directory: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionGetParams {
    pub(crate) session_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RunStartParams {
    pub(crate) session_id: String,
    pub(crate) input: String,
    pub(crate) profile_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RunCancelParams {
    pub(crate) run_id: String,
    pub(crate) reason: Option<CancelReason>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ApprovalSubmitParams {
    pub(crate) approval_id: String,
    pub(crate) decision: ApprovalDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionCreateResultDto {
    pub(crate) session_id: String,
    pub(crate) root_session_id: String,
    pub(crate) title: Option<String>,
}

#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunStartResultDto {
    pub(crate) run_id: String,
    pub(crate) session_id: String,
    pub(crate) root_session_id: String,
    pub(crate) resolved_profile_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunCancelResultDto {
    pub(crate) accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ApprovalSubmitResultDto {
    pub(crate) approval_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RunOutcomeDto {
    Completed {
        total_steps: u32,
        total_usage: TokenUsage,
        finish_reason: FinishReason,
        truncated: bool,
    },
    Failed {
        error: GatewayError,
        total_steps: u32,
    },
    Cancelled {
        reason: CancelReason,
        total_steps: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunSummaryDto {
    pub(crate) run_id: String,
    pub(crate) session_id: String,
    pub(crate) parent_run_id: Option<String>,
    pub(crate) status: String,
    pub(crate) outcome: Option<RunOutcomeDto>,
    pub(crate) started_at_ms: u64,
    pub(crate) finished_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HistoryItemDto {
    UserMessage {
        run_id: String,
        message: ConversationMessage,
        created_at_ms: u64,
    },
    Step(StepRecord),
    ObservationMask {
        masked_until_seq: u64,
        created_at_ms: u64,
    },
    Compaction {
        compacted_until_seq: u64,
        summary: String,
        created_at_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HistoryEntryDto {
    pub(crate) seq: u64,
    pub(crate) item: HistoryItemDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ActiveRunDto {
    pub(crate) run_id: String,
    pub(crate) session_id: String,
    pub(crate) root_session_id: String,
    pub(crate) parent_run_id: Option<String>,
    pub(crate) step_index: u32,
    pub(crate) phase: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingApprovalDto {
    pub(crate) approval_id: String,
    pub(crate) session_id: String,
    pub(crate) run_id: String,
    pub(crate) tool_call_id: String,
    pub(crate) tool_name: String,
    pub(crate) risk_level: ToolRiskLevel,
    pub(crate) reason: String,
    pub(crate) args_summary: String,
    pub(crate) suggested_scopes: Vec<ApprovalScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionGetResultDto {
    pub(crate) session_id: String,
    pub(crate) root_session_id: String,
    pub(crate) title: Option<String>,
    pub(crate) latest_seq: u64,
    pub(crate) entries: Vec<HistoryEntryDto>,
    pub(crate) latest_run: Option<RunSummaryDto>,
    pub(crate) active_runs: Vec<ActiveRunDto>,
    pub(crate) pending_approvals: Vec<PendingApprovalDto>,
}

#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RunStartedPayload {
    pub(crate) session_id: String,
    pub(crate) root_session_id: String,
    pub(crate) run_id: String,
    pub(crate) parent_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent_tool_call_id: Option<String>,
    pub(crate) profile_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StepStartedPayload {
    pub(crate) step_index: u32,
    pub(crate) max_steps: u32,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StepFinishedPayload {
    pub(crate) step_index: u32,
    pub(crate) has_tool_calls: bool,
    pub(crate) usage: TokenUsage,
    pub(crate) status: StepStatus,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TextDeltaPayload {
    pub(crate) delta: String,
    pub(crate) attempt: u32,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolCallDeltaPayload {
    pub(crate) index: usize,
    pub(crate) tool_call_id: Option<String>,
    pub(crate) tool_name: Option<String>,
    pub(crate) arguments_delta: String,
    pub(crate) attempt: u32,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StreamResetPayload {
    pub(crate) failed_attempt: u32,
    pub(crate) next_attempt: u32,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ApprovalRequiredPayload {
    pub(crate) approval_id: String,
    pub(crate) tool_call_id: String,
    pub(crate) tool_name: String,
    pub(crate) risk_level: ToolRiskLevel,
    pub(crate) reason: String,
    pub(crate) args_summary: String,
    pub(crate) suggested_scopes: Vec<ApprovalScope>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolStartedPayload {
    pub(crate) tool_call_id: String,
    pub(crate) tool_name: String,
    pub(crate) risk_level: ToolRiskLevel,
    pub(crate) args_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) task: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolFinishedPayload {
    pub(crate) tool_call_id: String,
    pub(crate) tool_name: String,
    pub(crate) success: bool,
    pub(crate) report: Option<std::sync::Arc<vela_protocol::FilesystemReport>>,
    pub(crate) output_summary: String,
    pub(crate) error_code: Option<ModelErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) advisory: Option<vela_protocol::ToolAdvisory>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolExceptionPayload {
    pub(crate) tool_call_id: String,
    pub(crate) tool_name: String,
    pub(crate) execution_id: String,
    pub(crate) kind: String,
    pub(crate) details: String,
}
