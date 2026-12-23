//! Typed internal gateway messages and `v1` inbound request decoding.

use std::path::PathBuf;

use serde::de::DeserializeOwned;
use vela_protocol::contracts::config::GlobalPolicyMode;
use vela_protocol::contracts::model::{
    ModelCitations, ModelRequestFinished, ModelStreamReset, ModelTextDelta, ModelThinkingDelta,
    ModelToolCallDelta, ModelWebSearch,
};
use vela_protocol::contracts::orchestrator::{
    ActiveRunInfo, RunCancel, RunCancelAck, RunCancelled, RunFailed, RunFinished, RunStart,
    RunStartReply, RunStarted, SetPolicyMode, StepFinished, StepStarted,
};
use vela_protocol::contracts::policy::{
    ApprovalRequired, ApprovalSubmit, ApprovalSubmitAck, ApprovalWithdrawn, PendingApprovalItem,
};
use vela_protocol::contracts::session::{SessionCreate, SessionLoadResult, SessionMeta};
use vela_protocol::contracts::tool::{ToolException, ToolFinished, ToolStarted};
use vela_protocol::{
    ApprovalId, CancelReason, ConversationMessage, EventDeliveryClass, ProfileId, RunId, SessionId,
    TraceContext,
};

use crate::codec::error::GatewayError;
use crate::codec::v1::{
    ApprovalSubmitParams, ClientRequest, PROTOCOL_VERSION_V1, RunCancelParams, RunStartParams,
    SessionCreateParams, SessionGetParams,
};

/// Decoded inbound request action shared by JSON and zero-serialization CLI transports.
#[derive(Debug, Clone)]
pub enum GatewayRequest {
    /// Creates a new root session and subscribes the connection to it.
    SessionCreate(SessionCreate),
    /// Subscribes in `Syncing` mode and fetches session history, active runs, and pending approvals.
    SessionGet {
        /// Target session identifier.
        session_id: SessionId,
    },
    /// Starts a new agent run on a target session.
    RunStart(RunStart),
    /// Changes the policy mode through the embedded client.
    SetPolicyMode(SetPolicyMode),
    /// Requests cancellation of an active run.
    RunCancel(RunCancel),
    /// Submits a human approval decision.
    ApprovalSubmit(ApprovalSubmit),
}

/// Aggregated snapshot returned by `session.get`.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    /// Loaded session metadata and committed history.
    pub session: SessionLoadResult,
    /// Active runs beneath the root session.
    pub active_runs: Vec<ActiveRunInfo>,
    /// Pending approval prompts beneath the root session.
    pub pending_approvals: Vec<PendingApprovalItem>,
}

/// Strongly-typed success result delivered back to transports.
#[derive(Debug, Clone)]
pub enum GatewayResult {
    /// Reply for `session.create`.
    SessionCreated(SessionMeta),
    /// Reply for `session.get`.
    SessionLoaded(Box<SessionSnapshot>),
    /// Reply for `run.start`.
    RunStarted(RunStartReply),
    /// Acknowledges a policy mode change with the updated global setting, where applicable.
    PolicyModeSet(Option<GlobalPolicyMode>),
    /// Reply for `run.cancel`.
    RunCancelled(RunCancelAck),
    /// Reply for `approval.submit`.
    ApprovalSubmitted(ApprovalSubmitAck),
}

/// Outbound response envelope routed to a specific client connection.
#[derive(Debug, Clone)]
pub struct OutboundResponse {
    /// Client-supplied request correlation identifier.
    pub request_id: String,
    /// Typed response outcome.
    pub outcome: Result<GatewayResult, GatewayError>,
}

/// Strongly-typed kernel event variants forwarded to subscribed frontends.
#[derive(Debug, Clone)]
pub enum GatewayEventKind {
    /// `Orchestrator::RunStarted`
    RunStarted(RunStarted),
    /// `Orchestrator::StepStarted`
    StepStarted(StepStarted),
    /// `Orchestrator::StepFinished`
    StepFinished(StepFinished),
    /// `Orchestrator::RunFinished`
    RunFinished(RunFinished),
    /// `Orchestrator::RunFailed`
    RunFailed(RunFailed),
    /// `Orchestrator::RunCancelled`
    RunCancelled(RunCancelled),
    /// `Model::ModelTextDelta`
    ModelTextDelta(ModelTextDelta),
    /// `Model::ModelThinkingDelta`
    ModelThinkingDelta(ModelThinkingDelta),
    /// Provider-hosted web activity.
    ModelWebSearch(ModelWebSearch),
    /// Final web citations for the assistant answer.
    ModelCitations(ModelCitations),
    /// `Model::ModelToolCallDelta`
    ModelToolCallDelta(ModelToolCallDelta),
    /// `Model::ModelStreamReset`
    ModelStreamReset(ModelStreamReset),
    /// `Model::ModelRequestFinished`
    ModelRequestFinished(ModelRequestFinished),
    /// `Policy::ApprovalRequired`
    ApprovalRequired(ApprovalRequired),
    /// `Policy::ApprovalWithdrawn`
    ApprovalWithdrawn(ApprovalWithdrawn),
    /// `Tool::ToolStarted`
    ToolStarted(ToolStarted),
    /// `Tool::ToolFinished`
    ToolFinished(ToolFinished),
    /// `Tool::ToolException`
    ToolException(ToolException),
}

/// Outbound event pushed to subscribed connections (`CLI` reads directly; `WS` encodes to `v1`).
#[derive(Debug, Clone)]
pub struct OutboundEvent {
    /// Delivery reliability class (`DroppableDelta` vs `CriticalState`).
    pub delivery_class: EventDeliveryClass,
    /// Session/run trace metadata from the originating `Bus` envelope.
    pub trace: TraceContext,
    /// Typed event payload.
    pub kind: GatewayEventKind,
}

impl OutboundEvent {
    /// Returns the effective root session used for stateless tree routing.
    #[must_use]
    pub fn route_session_id(&self) -> Option<&SessionId> {
        self.trace.effective_root_session_id()
    }
}

/// Decodes a `v1` JSON [`ClientRequest`] into a typed [`GatewayRequest`].
///
/// # Errors
///
/// Returns [`GatewayError`] with [`crate::GatewayErrorCode::InvalidRequest`] on unsupported
/// version, unknown method, or invalid/empty parameters.
pub fn decode_v1_request(req: &ClientRequest) -> Result<GatewayRequest, GatewayError> {
    if req.version != PROTOCOL_VERSION_V1 {
        return Err(GatewayError::invalid_request(format!(
            "unsupported protocol version {:?}",
            req.version
        )));
    }
    if req.id.trim().is_empty() {
        return Err(GatewayError::invalid_request(
            "request id must not be empty",
        ));
    }
    match req.method.as_str() {
        "session.create" => decode_session_create(&req.params),
        "session.get" => decode_session_get(&req.params),
        "run.start" => decode_run_start(&req.params),
        "run.cancel" => decode_run_cancel(&req.params),
        "approval.submit" => decode_approval_submit(&req.params),
        other => Err(GatewayError::invalid_request(format!(
            "unknown method {other:?}"
        ))),
    }
}

fn parse_params<T: DeserializeOwned>(params: &serde_json::Value) -> Result<T, GatewayError> {
    serde_json::from_value(params.clone())
        .map_err(|err| GatewayError::invalid_request(format!("invalid params: {err}")))
}

fn decode_session_create(params: &serde_json::Value) -> Result<GatewayRequest, GatewayError> {
    let dto: SessionCreateParams = if params.is_null() {
        SessionCreateParams::default()
    } else {
        parse_params(params)?
    };
    let default_profile_id = dto
        .profile_id
        .map(ProfileId::new)
        .transpose()
        .map_err(|err| GatewayError::invalid_request(err.to_string()))?;
    Ok(GatewayRequest::SessionCreate(SessionCreate {
        title: dto.title,
        working_directory: dto.working_directory.map(PathBuf::from),
        default_profile_id,
        ..SessionCreate::default()
    }))
}

fn decode_session_get(params: &serde_json::Value) -> Result<GatewayRequest, GatewayError> {
    let dto: SessionGetParams = parse_params(params)?;
    let session_id = SessionId::new(dto.session_id)
        .map_err(|err| GatewayError::invalid_request(err.to_string()))?;
    Ok(GatewayRequest::SessionGet { session_id })
}

fn decode_run_start(params: &serde_json::Value) -> Result<GatewayRequest, GatewayError> {
    let dto: RunStartParams = parse_params(params)?;
    let session_id = SessionId::new(dto.session_id)
        .map_err(|err| GatewayError::invalid_request(err.to_string()))?;
    let profile_id = dto
        .profile_id
        .map(ProfileId::new)
        .transpose()
        .map_err(|err| GatewayError::invalid_request(err.to_string()))?;
    Ok(GatewayRequest::RunStart(RunStart {
        session_id,
        input: ConversationMessage::user_text(dto.input),
        profile_id,
        policy_mode: None,
        root_session_id: None,
        parent_run_id: None,
    }))
}

fn decode_run_cancel(params: &serde_json::Value) -> Result<GatewayRequest, GatewayError> {
    let dto: RunCancelParams = parse_params(params)?;
    let run_id =
        RunId::new(dto.run_id).map_err(|err| GatewayError::invalid_request(err.to_string()))?;
    Ok(GatewayRequest::RunCancel(RunCancel {
        run_id,
        reason: dto.reason.unwrap_or(CancelReason::UserRequested),
    }))
}

fn decode_approval_submit(params: &serde_json::Value) -> Result<GatewayRequest, GatewayError> {
    let dto: ApprovalSubmitParams = parse_params(params)?;
    let approval_id = ApprovalId::new(dto.approval_id)
        .map_err(|err| GatewayError::invalid_request(err.to_string()))?;
    Ok(GatewayRequest::ApprovalSubmit(ApprovalSubmit {
        approval_id,
        decision: dto.decision,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::error::GatewayErrorCode;

    #[test]
    fn decode_rejects_wrong_version_and_unknown_method() {
        let wrong_ver = ClientRequest {
            version: "2".to_owned(),
            id: "req-1".to_owned(),
            method: "session.create".to_owned(),
            params: serde_json::Value::Null,
        };
        assert_eq!(
            decode_v1_request(&wrong_ver).err().map(|e| e.code),
            Some(GatewayErrorCode::InvalidRequest)
        );

        let unknown = ClientRequest {
            version: "1".to_owned(),
            id: "req-2".to_owned(),
            method: "config.reload".to_owned(),
            params: serde_json::Value::Null,
        };
        assert_eq!(
            decode_v1_request(&unknown).err().map(|e| e.code),
            Some(GatewayErrorCode::InvalidRequest)
        );
    }

    #[test]
    fn decode_run_start_maps_fields() {
        let req = ClientRequest {
            version: "1".to_owned(),
            id: "req-9".to_owned(),
            method: "run.start".to_owned(),
            params: serde_json::json!({
                "session_id": "ses-1",
                "input": "hello",
            }),
        };
        let decoded = decode_v1_request(&req);
        assert!(matches!(decoded, Ok(GatewayRequest::RunStart(_))));
        if let Ok(GatewayRequest::RunStart(cmd)) = decoded {
            assert_eq!(cmd.session_id.as_str(), "ses-1");
            assert_eq!(cmd.input.plain_text(), "hello");
        }
    }
}
