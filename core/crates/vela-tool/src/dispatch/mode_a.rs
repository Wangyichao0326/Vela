//! Mode A worker-pool task spawning and completion notification.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::runtime::Handle as TokioHandle;
use tokio_util::sync::CancellationToken;
use vela_bus::{BusHandle, MailboxSender, ReplyHandle};
use vela_protocol::{
    Envelope, JsonValue, SystemError, ToolCallId, ToolFilter, ToolResult, TraceContext,
};

use crate::config::ToolLimits;
use crate::metrics::ToolMetrics;
use crate::registry::{ModeAToolContext, ModeAToolHandler, ToolEventPublisher};
use crate::worker::ModeACompleted;

use super::summary::{FinishedNotice, publish_finished};

pub(crate) struct ModeADispatch {
    pub(crate) dispatch_id: u64,
    pub(crate) trace: TraceContext,
    pub(crate) call_id: ToolCallId,
    pub(crate) tool_name: String,
    pub(crate) args: JsonValue,
    pub(crate) allowlist: ToolFilter,
    pub(crate) timeout_ms: u64,
    pub(crate) exec_cancel: CancellationToken,
    pub(crate) working_directory: std::path::PathBuf,
    pub(crate) limits: ToolLimits,
    pub(crate) handler: Arc<dyn ModeAToolHandler>,
    pub(crate) reply: ReplyHandle<Result<ToolResult, SystemError>>,
}

pub(crate) fn spawn_mode_a_task(
    rt_handle: &TokioHandle,
    bus: &BusHandle,
    mailbox: &MailboxSender,
    metrics: &Arc<ToolMetrics>,
    req: ModeADispatch,
) {
    let run_id = req.trace.run_id.clone();
    let tool_ctx = ModeAToolContext {
        working_directory: req.working_directory,
        tool_allowlist: req.allowlist,
        cancellation: req.exec_cancel,
        timeout: Duration::from_millis(req.timeout_ms),
        limits: req.limits,
        run_id: req.trace.run_id.clone(),
        events: Some(ToolEventPublisher::new(
            bus.clone(),
            req.trace.clone(),
            req.call_id.clone(),
        )),
    };
    let bus = bus.clone();
    let mailbox = mailbox.clone();
    let metrics = Arc::clone(metrics);

    rt_handle.spawn(async move {
        let started = Instant::now();
        let outcome = req
            .handler
            .invoke(req.args, tool_ctx)
            .await
            .for_tool(&req.tool_name);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        metrics.record_outcome(&req.tool_name, &outcome, duration_ms);
        // Orchestrator owns workspace events, including rejected plans and post-read revocation.
        if !matches!(req.tool_name.as_str(), "files" | "edit") {
            publish_finished(
                &bus,
                &FinishedNotice {
                    trace: &req.trace,
                    call_id: &req.call_id,
                    tool_name: &req.tool_name,
                    outcome: &outcome,
                },
            );
        }
        req.reply.reply(Ok(ToolResult {
            tool_call_id: req.call_id,
            tool_name: req.tool_name,
            outcome,
        }));

        let _ = bus.send_command(
            &mailbox,
            Envelope::new(
                TraceContext::new(),
                ModeACompleted {
                    dispatch_id: req.dispatch_id,
                    run_id,
                },
            ),
        );
    });
}
