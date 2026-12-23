//! Project client activity into the batch's reporting schema.

use std::time::Instant;

use vela_core::{VelaCallError, VelaEvent, VelaEventKind, VelaReply};

use super::{EventKind, RequestInfo, RequestOperation};
use crate::{BatchEventData, CaseReporter, CoreEventDetail, CoreEventSummary, Diagnostic};

pub(super) fn request(reports: &CaseReporter, request: &RequestInfo) {
    let _ = reports.try_record(BatchEventData::ClientRequest {
        operation: request.operation.name().into(),
        request_id: request.request_id.clone(),
    });
}

pub(super) fn dispatch_failure(reports: &CaseReporter, request_id: &str) {
    let _ = reports.try_record(BatchEventData::Error(diagnostic(
        request_id,
        "client dispatch failed".into(),
    )));
}

pub(super) fn response(
    request_id: String,
    operation: Option<RequestOperation>,
    outcome: &Result<VelaReply, VelaCallError>,
    no_waiter: bool,
) -> BatchEventData {
    let (kind, error) = match outcome {
        Ok(reply) => (reply_kind(reply), None),
        Err(error) => {
            let message = format!(
                "core call error {:?}, retryable {}",
                error.code, error.retryable
            );
            ("error", Some(diagnostic(&request_id, message)))
        }
    };
    let run_id = match outcome {
        Ok(VelaReply::RunStarted(reply)) => Some(reply.run_id.to_string()),
        _ => None,
    };
    BatchEventData::ClientResponse {
        operation: operation.map_or("unknown", RequestOperation::name).into(),
        request_id,
        reply_kind: kind.into(),
        run_id,
        late: operation.is_some() && no_waiter,
        error,
    }
}

pub(super) fn event(reports: &CaseReporter, event: &VelaEvent, observed_at: Instant) {
    let _ = reports.try_record_at(
        BatchEventData::CoreEvent(CoreEventSummary {
            event_kind: EventKind::of(&event.kind).name().into(),
            session_id: event.trace.session_id.as_ref().map(ToString::to_string),
            run_id: event.trace.run_id.as_ref().map(ToString::to_string),
            step_index: event
                .trace
                .step_index
                .map(|value| u64::from(value.as_u32())),
            detail: detail(&event.kind),
        }),
        observed_at,
    );
}

fn detail(kind: &VelaEventKind) -> Option<CoreEventDetail> {
    match kind {
        VelaEventKind::ModelTextDelta(delta) => Some(CoreEventDetail::Text {
            text: delta.delta.clone(),
        }),
        VelaEventKind::ApprovalRequired(approval) => Some(CoreEventDetail::Approval {
            approval_id: approval.approval_id.to_string(),
        }),
        VelaEventKind::ToolStarted(tool) => Some(CoreEventDetail::Tool {
            name: tool.tool_name.clone(),
            outcome: None,
        }),
        VelaEventKind::ToolFinished(tool) => Some(CoreEventDetail::Tool {
            name: tool.tool_name.clone(),
            outcome: Some(if tool.success { "success" } else { "failed" }.into()),
        }),
        _ => None,
    }
}

pub(super) const fn reply_kind(reply: &VelaReply) -> &'static str {
    match reply {
        VelaReply::SessionCreated(_) => "session_created",
        VelaReply::SessionLoaded(_) => "session_loaded",
        VelaReply::RunStarted(_) => "run_started",
        VelaReply::PolicyModeSet(_) => "policy_mode_set",
        VelaReply::RunCancelled(_) => "run_cancelled",
        VelaReply::ApprovalSubmitted(_) => "approval_submitted",
    }
}

fn diagnostic(request_id: &str, message: String) -> Diagnostic {
    Diagnostic {
        source: "test_client".into(),
        message,
        phase: None,
        step_id: None,
        request_id: Some(request_id.into()),
        run_id: None,
    }
}
