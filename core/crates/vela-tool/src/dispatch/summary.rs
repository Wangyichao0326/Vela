//! Event broadcasting and redacted argument/output summarization for `Tool`.

use vela_bus::BusHandle;
use vela_protocol::contracts::tool::{
    ToolFinished, ToolStarted, shell_command, summarize_tool_arguments,
};
use vela_protocol::{Envelope, JsonValue, ToolCallId, ToolOutcome, ToolRiskLevel, TraceContext};

#[derive(Clone, Copy)]
pub(crate) struct StartedNotice<'a> {
    pub(crate) trace: &'a TraceContext,
    pub(crate) call_id: &'a ToolCallId,
    pub(crate) tool_name: &'a str,
    pub(crate) risk_level: ToolRiskLevel,
    pub(crate) args: &'a JsonValue,
}

#[derive(Clone, Copy)]
pub(crate) struct FinishedNotice<'a> {
    pub(crate) trace: &'a TraceContext,
    pub(crate) call_id: &'a ToolCallId,
    pub(crate) tool_name: &'a str,
    pub(crate) outcome: &'a ToolOutcome,
}

pub(crate) fn publish_started(bus: &BusHandle, notice: &StartedNotice<'_>) {
    let evt = Envelope::new(
        notice.trace.clone(),
        ToolStarted {
            tool_call_id: notice.call_id.clone(),
            tool_name: notice.tool_name.to_owned(),
            risk_level: notice.risk_level,
            args_summary: summarize_tool_arguments(notice.tool_name, notice.args),
            command: shell_command(notice.tool_name, notice.args).map(str::to_owned),
            task: None,
        },
    );
    bus.publish_event(&evt);
}

pub(crate) fn publish_finished(bus: &BusHandle, notice: &FinishedNotice<'_>) {
    bus.publish_event(&Envelope::new(
        notice.trace.clone(),
        ToolFinished::from_outcome(notice.call_id, notice.tool_name, notice.outcome),
    ));
}
