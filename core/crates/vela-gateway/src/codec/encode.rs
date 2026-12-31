//! Encoding of typed `Gateway` responses and events into `v1` JSON DTO frames.

use std::time::UNIX_EPOCH;

use serde::Serialize;
use vela_protocol::contracts::orchestrator::{ActiveRunInfo, StepPhaseSummary};
use vela_protocol::contracts::policy::PendingApprovalItem;
use vela_protocol::contracts::session::{HistoryEntry, HistoryItem};
use vela_protocol::{RunOutcome, RunStatus, RunSummary, Timestamp};

use crate::codec::error::GatewayError;
use crate::codec::translate::{GatewayEventKind, GatewayResult, OutboundEvent, OutboundResponse};
use crate::codec::v1::{
    ActiveRunDto, ApprovalRequiredPayload, ApprovalSubmitResultDto, ExternalTrace, HistoryEntryDto,
    HistoryItemDto, PendingApprovalDto, RunCancelResultDto, RunOutcomeDto, RunStartResultDto,
    RunStartedPayload, RunSummaryDto, ServerEvent, ServerResponse, SessionCreateResultDto,
    SessionGetResultDto, StepFinishedPayload, StepStartedPayload, StreamResetPayload,
    TextDeltaPayload, ToolCallDeltaPayload, ToolExceptionPayload, ToolFinishedPayload,
    ToolStartedPayload,
};

/// Encodes an [`OutboundResponse`] into a `v1` [`ServerResponse`].
#[must_use]
pub fn encode_v1_response(resp: &OutboundResponse) -> ServerResponse {
    match &resp.outcome {
        Ok(result) => ServerResponse {
            id: resp.request_id.clone(),
            ok: true,
            result: Some(encode_gateway_result(result)),
            error: None,
        },
        Err(err) => ServerResponse {
            id: resp.request_id.clone(),
            ok: false,
            result: None,
            error: Some(err.clone()),
        },
    }
}

/// Encodes an [`OutboundEvent`] into a `v1` [`ServerEvent`].
#[must_use]
pub fn encode_v1_event(event: &OutboundEvent) -> ServerEvent {
    let (topic, payload) = encode_event_kind(&event.kind);
    ServerEvent {
        topic: topic.to_owned(),
        trace: ExternalTrace::from(&event.trace),
        payload,
    }
}

fn encode_gateway_result(result: &GatewayResult) -> serde_json::Value {
    match result {
        GatewayResult::SessionCreated(meta) => to_json_value(&SessionCreateResultDto {
            session_id: meta.session_id.as_str().to_owned(),
            root_session_id: meta.root_session_id.as_str().to_owned(),
            title: meta.title.clone(),
        }),
        GatewayResult::SessionLoaded(snap) => to_json_value(&SessionGetResultDto {
            session_id: snap.session.meta.session_id.as_str().to_owned(),
            root_session_id: snap.session.meta.root_session_id.as_str().to_owned(),
            title: snap.session.meta.title.clone(),
            latest_seq: snap.session.latest_seq,
            entries: snap.session.entries.iter().map(entry_to_dto).collect(),
            latest_run: snap.session.latest_run.as_ref().map(run_summary_to_dto),
            active_runs: snap.active_runs.iter().map(active_run_to_dto).collect(),
            pending_approvals: snap
                .pending_approvals
                .iter()
                .map(pending_approval_to_dto)
                .collect(),
        }),
        GatewayResult::RunStarted(reply) => to_json_value(&RunStartResultDto {
            run_id: reply.run_id.as_str().to_owned(),
            session_id: reply.session_id.as_str().to_owned(),
            root_session_id: reply.root_session_id.as_str().to_owned(),
            resolved_profile_id: reply.resolved_profile_id.as_str().to_owned(),
        }),
        GatewayResult::RunCancelled(ack) => to_json_value(&RunCancelResultDto {
            accepted: ack.accepted,
        }),
        GatewayResult::PolicyModeSet(_) => serde_json::json!({}),
        GatewayResult::ApprovalSubmitted(ack) => to_json_value(&ApprovalSubmitResultDto {
            approval_id: ack.approval_id.as_str().to_owned(),
        }),
    }
}

fn encode_event_kind(kind: &GatewayEventKind) -> (&'static str, serde_json::Value) {
    match kind {
        GatewayEventKind::RunStarted(_)
        | GatewayEventKind::StepStarted(_)
        | GatewayEventKind::StepFinished(_)
        | GatewayEventKind::RunFinished(_)
        | GatewayEventKind::RunFailed(_)
        | GatewayEventKind::RunCancelled(_) => encode_orchestrator_event(kind),
        GatewayEventKind::ModelTextDelta(_)
        | GatewayEventKind::ModelThinkingDelta(_)
        | GatewayEventKind::ModelWebSearch(_)
        | GatewayEventKind::ModelCitations(_)
        | GatewayEventKind::ModelToolCallDelta(_)
        | GatewayEventKind::ModelStreamReset(_)
        | GatewayEventKind::ModelRequestFinished(_) => encode_model_event(kind),
        GatewayEventKind::ApprovalRequired(e) => (
            "approval.required",
            to_json_value(&ApprovalRequiredPayload {
                approval_id: e.approval_id.as_str().to_owned(),
                tool_call_id: e.tool_call_id.as_str().to_owned(),
                tool_name: e.tool_name.clone(),
                risk_level: e.risk_level,
                reason: e.reason.clone(),
                args_summary: e.args_summary.clone(),
                suggested_scopes: e.suggested_scopes.clone(),
            }),
        ),
        GatewayEventKind::ApprovalWithdrawn(e) => (
            "approval.withdrawn",
            serde_json::json!({ "approval_id": e.approval_id.as_str() }),
        ),
        GatewayEventKind::ToolStarted(e) => (
            "tool.started",
            to_json_value(&ToolStartedPayload {
                tool_call_id: e.tool_call_id.as_str().to_owned(),
                tool_name: e.tool_name.clone(),
                risk_level: e.risk_level,
                args_summary: e.args_summary.clone(),
                command: e.command.clone(),
                task: e.task.clone(),
            }),
        ),
        GatewayEventKind::ToolFinished(e) => (
            "tool.finished",
            to_json_value(&ToolFinishedPayload {
                tool_call_id: e.tool_call_id.as_str().to_owned(),
                tool_name: e.tool_name.clone(),
                success: e.success,
                report: e.report.clone(),
                output_summary: e.output_summary.clone(),
                error_code: e.error_code,
                advisory: e.advisory,
            }),
        ),
        GatewayEventKind::ToolException(e) => (
            "tool.exception",
            to_json_value(&ToolExceptionPayload {
                tool_call_id: e.tool_call_id.as_str().to_owned(),
                tool_name: e.tool_name.clone(),
                execution_id: e.execution_id.clone(),
                kind: e.kind.clone(),
                details: e.details.clone(),
            }),
        ),
    }
}

fn encode_orchestrator_event(kind: &GatewayEventKind) -> (&'static str, serde_json::Value) {
    match kind {
        GatewayEventKind::RunStarted(e) => (
            "run.started",
            to_json_value(&RunStartedPayload {
                session_id: e.session_id.as_str().to_owned(),
                root_session_id: e.root_session_id.as_str().to_owned(),
                run_id: e.run_id.as_str().to_owned(),
                parent_run_id: e.parent_run_id.as_ref().map(|id| id.as_str().to_owned()),
                parent_tool_call_id: e
                    .parent_tool_call_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned()),
                profile_id: e.profile_id.as_str().to_owned(),
            }),
        ),
        GatewayEventKind::StepStarted(e) => (
            "step.started",
            to_json_value(&StepStartedPayload {
                step_index: e.step_index.as_u32(),
                max_steps: e.max_steps,
            }),
        ),
        GatewayEventKind::StepFinished(e) => (
            "step.finished",
            to_json_value(&StepFinishedPayload {
                step_index: e.step_index.as_u32(),
                has_tool_calls: e.has_tool_calls,
                usage: e.usage,
                status: e.status,
            }),
        ),
        GatewayEventKind::RunFinished(e) => {
            ("run.finished", to_json_value(&outcome_to_dto(&e.outcome)))
        }
        GatewayEventKind::RunFailed(e) => {
            ("run.failed", to_json_value(&outcome_to_dto(&e.outcome)))
        }
        GatewayEventKind::RunCancelled(e) => {
            ("run.cancelled", to_json_value(&outcome_to_dto(&e.outcome)))
        }
        _ => ("unknown", serde_json::Value::Null),
    }
}

fn encode_model_event(kind: &GatewayEventKind) -> (&'static str, serde_json::Value) {
    match kind {
        GatewayEventKind::ModelTextDelta(e) => (
            "model.text_delta",
            to_json_value(&TextDeltaPayload {
                delta: e.delta.clone(),
                attempt: e.attempt,
            }),
        ),
        GatewayEventKind::ModelThinkingDelta(e) => (
            "model.thinking_delta",
            to_json_value(&TextDeltaPayload {
                delta: e.delta.clone(),
                attempt: e.attempt,
            }),
        ),
        GatewayEventKind::ModelWebSearch(e) => ("model.web_search", to_json_value(e)),
        GatewayEventKind::ModelCitations(e) => ("model.citations", to_json_value(e)),
        GatewayEventKind::ModelToolCallDelta(e) => (
            "model.tool_call_delta",
            to_json_value(&ToolCallDeltaPayload {
                index: e.index,
                tool_call_id: e.tool_call_id.as_ref().map(|id| id.as_str().to_owned()),
                tool_name: e.tool_name.clone(),
                arguments_delta: e.arguments_delta.clone(),
                attempt: e.attempt,
            }),
        ),
        GatewayEventKind::ModelStreamReset(e) => (
            "model.stream_reset",
            to_json_value(&StreamResetPayload {
                failed_attempt: e.failed_attempt,
                next_attempt: e.next_attempt,
                reason: e.reason.clone(),
            }),
        ),
        GatewayEventKind::ModelRequestFinished(e) => ("model.request_finished", to_json_value(e)),
        _ => ("unknown", serde_json::Value::Null),
    }
}

fn to_json_value<T: Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

fn timestamp_ms(ts: Timestamp) -> u64 {
    ts.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn outcome_to_dto(outcome: &RunOutcome) -> RunOutcomeDto {
    match outcome {
        RunOutcome::Completed {
            total_steps,
            total_usage,
            finish_reason,
            truncated,
        } => RunOutcomeDto::Completed {
            total_steps: *total_steps,
            total_usage: *total_usage,
            finish_reason: finish_reason.clone(),
            truncated: *truncated,
        },
        RunOutcome::Failed { error, total_steps } => RunOutcomeDto::Failed {
            error: GatewayError::from_system_error(error),
            total_steps: *total_steps,
        },
        RunOutcome::Cancelled {
            reason,
            total_steps,
        } => RunOutcomeDto::Cancelled {
            reason: *reason,
            total_steps: *total_steps,
        },
    }
}

fn run_summary_to_dto(summary: &RunSummary) -> RunSummaryDto {
    let status = match summary.status {
        RunStatus::Running => "running",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    };
    RunSummaryDto {
        run_id: summary.run_id.as_str().to_owned(),
        session_id: summary.session_id.as_str().to_owned(),
        parent_run_id: summary
            .parent_run_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        status: status.to_owned(),
        outcome: summary.outcome.as_ref().map(outcome_to_dto),
        started_at_ms: timestamp_ms(summary.started_at),
        finished_at_ms: summary.finished_at.map(timestamp_ms),
    }
}

fn entry_to_dto(entry: &HistoryEntry) -> HistoryEntryDto {
    let item = match &entry.item {
        HistoryItem::UserMessage {
            run_id,
            message,
            created_at,
        } => HistoryItemDto::UserMessage {
            run_id: run_id.as_str().to_owned(),
            message: message.clone(),
            created_at_ms: timestamp_ms(*created_at),
        },
        HistoryItem::Step(step) => HistoryItemDto::Step(step.clone()),
        HistoryItem::ObservationMask {
            masked_until_seq,
            created_at,
        } => HistoryItemDto::ObservationMask {
            masked_until_seq: *masked_until_seq,
            created_at_ms: timestamp_ms(*created_at),
        },
        HistoryItem::Compaction {
            compacted_until_seq,
            summary,
            created_at,
        } => HistoryItemDto::Compaction {
            compacted_until_seq: *compacted_until_seq,
            summary: summary.clone(),
            created_at_ms: timestamp_ms(*created_at),
        },
    };
    HistoryEntryDto {
        seq: entry.seq,
        item,
    }
}

fn active_run_to_dto(info: &ActiveRunInfo) -> ActiveRunDto {
    let phase = match info.phase {
        StepPhaseSummary::AppendingUserInput => "appending_user_input",
        StepPhaseSummary::AssemblingContext => "assembling_context",
        StepPhaseSummary::GeneratingModel => "generating_model",
        StepPhaseSummary::CheckingPolicy => "checking_policy",
        StepPhaseSummary::ExecutingTools => "executing_tools",
        StepPhaseSummary::CommittingStep => "committing_step",
    };
    ActiveRunDto {
        run_id: info.run_id.as_str().to_owned(),
        session_id: info.session_id.as_str().to_owned(),
        root_session_id: info.root_session_id.as_str().to_owned(),
        parent_run_id: info.parent_run_id.as_ref().map(|id| id.as_str().to_owned()),
        step_index: info.step_index.as_u32(),
        phase: phase.to_owned(),
    }
}

fn pending_approval_to_dto(item: &PendingApprovalItem) -> PendingApprovalDto {
    PendingApprovalDto {
        approval_id: item.approval_id.as_str().to_owned(),
        session_id: item.session_id.as_str().to_owned(),
        run_id: item.run_id.as_str().to_owned(),
        tool_call_id: item.tool_call_id.as_str().to_owned(),
        tool_name: item.tool_name.clone(),
        risk_level: item.risk_level,
        reason: item.reason.clone(),
        args_summary: item.args_summary.clone(),
        suggested_scopes: item.suggested_scopes.clone(),
    }
}

#[cfg(test)]
mod tests {
    use vela_protocol::contracts::model::ModelTextDelta;
    use vela_protocol::{EventDeliveryClass, SessionId, TraceContext};

    use super::*;

    #[test]
    fn encode_v1_event_maps_topic_and_trace() {
        let evt = OutboundEvent {
            delivery_class: EventDeliveryClass::DroppableDelta,
            trace: TraceContext::new()
                .with_session_id(SessionId::new("child-1").unwrap_or_else(|_| unreachable!()))
                .with_root_session_id(SessionId::new("root-1").unwrap_or_else(|_| unreachable!())),
            kind: GatewayEventKind::ModelTextDelta(ModelTextDelta {
                delta: "hi".to_owned(),
                attempt: 1,
            }),
        };
        let encoded = encode_v1_event(&evt);
        assert_eq!(encoded.topic, "model.text_delta");
        assert_eq!(encoded.trace.root_session_id.as_deref(), Some("root-1"));
        assert_eq!(encoded.payload["delta"], "hi");
    }
}
