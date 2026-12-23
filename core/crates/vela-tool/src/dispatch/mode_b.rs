//! Mode B plugin forwarding, correlation tracking, Bus error degradation, and grace settlement.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use vela_bus::{BusHandle, MailboxSender, ReplyHandle};
use vela_protocol::contracts::tool::{ToolInvoke, ToolInvokeReply};
use vela_protocol::{
    BusError, Envelope, JsonValue, MessageId, ModelErrorCode, ModelFacingError, Opcode, RunId,
    SystemError, ToolCallId, ToolOutcome, ToolResult, TraceContext,
};

use crate::metrics::ToolMetrics;
use crate::worker::{ModeBDeadline, ModeBGraceExpired};

use super::summary::{FinishedNotice, publish_finished};

pub(crate) struct BusEndpoints<'a> {
    pub(crate) bus: &'a BusHandle,
    pub(crate) mailbox: &'a MailboxSender,
}

pub(crate) struct ModeBDispatch {
    pub(crate) dispatch_id: u64,
    pub(crate) target_opcode: Opcode,
    pub(crate) trace: TraceContext,
    pub(crate) call_id: ToolCallId,
    pub(crate) tool_name: String,
    pub(crate) args: JsonValue,
    pub(crate) timeout_ms: u64,
    pub(crate) exec_cancel: CancellationToken,
    pub(crate) reply: ReplyHandle<Result<ToolResult, SystemError>>,
}

struct InFlightModeB {
    tool_call_id: ToolCallId,
    tool_name: String,
    trace: TraceContext,
    started_at: Instant,
    timeout_ms: u64,
    correlation_id: MessageId,
    exec_cancel: CancellationToken,
    deadline_timed_out: Option<bool>,
    settled_tx: Option<oneshot::Sender<()>>,
    reply: Option<ReplyHandle<Result<ToolResult, SystemError>>>,
    run_id: Option<RunId>,
}

/// Tracks all in-flight Mode B plugin invocations on the `Tool` main loop thread.
pub(crate) struct ModeBTracker {
    in_flight: HashMap<u64, InFlightModeB>,
    correlation_to_dispatch: HashMap<MessageId, u64>,
    grace_ms: u64,
    metrics: Arc<ToolMetrics>,
}

impl ModeBTracker {
    pub(crate) fn new(grace_ms: u64, metrics: Arc<ToolMetrics>) -> Self {
        Self {
            in_flight: HashMap::new(),
            correlation_to_dispatch: HashMap::new(),
            grace_ms,
            metrics,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.in_flight.is_empty()
    }

    pub(crate) fn cancel_all(&self) {
        for entry in self.in_flight.values() {
            entry.exec_cancel.cancel();
        }
    }

    pub(crate) fn dispatch(
        &mut self,
        bus: &BusHandle,
        mailbox: &MailboxSender,
        rt: Option<&TokioHandle>,
        req: ModeBDispatch,
    ) -> Option<(RunId, u64, CancellationToken)> {
        let reply_opcode = bus.registry().reply_opcode::<ToolInvoke>();
        let invoke = ToolInvoke {
            dispatch_id: req.dispatch_id,
            tool_call_id: req.call_id.clone(),
            tool_name: req.tool_name.clone(),
            arguments: req.args,
            timeout_ms: req.timeout_ms,
            cancellation: req.exec_cancel.clone(),
        };

        let sent = bus.send_dynamic_command(
            req.target_opcode,
            reply_opcode,
            mailbox,
            Envelope::new(req.trace.clone(), Box::new(invoke)),
        );

        let msg_id = match sent {
            Ok(id) => id,
            Err(bus_err) => {
                let outcome: ToolOutcome = degrade_bus_error(&req.tool_name, &bus_err).into();
                self.metrics.record_outcome(&req.tool_name, &outcome, 0);
                publish_finished(
                    bus,
                    &FinishedNotice {
                        trace: &req.trace,
                        call_id: &req.call_id,
                        tool_name: &req.tool_name,
                        outcome: &outcome,
                    },
                );
                req.reply.reply(Ok(ToolResult {
                    tool_call_id: req.call_id,
                    tool_name: req.tool_name,
                    outcome,
                }));
                return None;
            }
        };

        let settled_tx = spawn_deadline_watcher(
            rt,
            &BusEndpoints { bus, mailbox },
            req.dispatch_id,
            req.timeout_ms,
            &req.exec_cancel,
        );
        let run_entry = req
            .trace
            .run_id
            .clone()
            .map(|rid| (rid, req.dispatch_id, req.exec_cancel.clone()));

        self.correlation_to_dispatch.insert(msg_id, req.dispatch_id);
        self.in_flight.insert(
            req.dispatch_id,
            InFlightModeB {
                tool_call_id: req.call_id,
                tool_name: req.tool_name,
                trace: req.trace.clone(),
                started_at: Instant::now(),
                timeout_ms: req.timeout_ms,
                correlation_id: msg_id,
                exec_cancel: req.exec_cancel,
                deadline_timed_out: None,
                settled_tx: Some(settled_tx),
                reply: Some(req.reply),
                run_id: req.trace.run_id,
            },
        );
        self.metrics.adjust_in_flight(0, 1);
        run_entry
    }

    pub(crate) fn handle_reply(
        &mut self,
        bus: &BusHandle,
        env: Envelope<Result<ToolInvokeReply, BusError>>,
    ) -> Option<(Option<RunId>, u64)> {
        match env.payload {
            Ok(reply_msg) => self.settle(bus, reply_msg.dispatch_id, reply_msg.outcome),
            Err(bus_err) => {
                let corr = env.meta.correlation_id?;
                let &dispatch_id = self.correlation_to_dispatch.get(&corr)?;
                let tool_name = self
                    .in_flight
                    .get(&dispatch_id)
                    .map_or_else(|| "unknown".to_owned(), |e| e.tool_name.clone());
                let outcome = degrade_bus_error(&tool_name, &bus_err).into();
                self.settle(bus, dispatch_id, outcome)
            }
        }
    }

    pub(crate) fn handle_deadline(
        &mut self,
        endpoints: &BusEndpoints<'_>,
        rt: Option<&TokioHandle>,
        dispatch_id: u64,
        timed_out: bool,
    ) {
        let Some(entry) = self.in_flight.get_mut(&dispatch_id) else {
            return;
        };
        if entry.deadline_timed_out.is_some() {
            return;
        }
        entry.deadline_timed_out = Some(timed_out);
        entry.exec_cancel.cancel();

        let (grace_tx, grace_rx) = oneshot::channel();
        entry.settled_tx = Some(grace_tx);
        if let Some(rt_handle) = rt {
            let bus = endpoints.bus.clone();
            let mailbox = endpoints.mailbox.clone();
            let grace = Duration::from_millis(self.grace_ms);
            rt_handle.spawn(async move {
                tokio::select! {
                    _ = grace_rx => {}
                    () = tokio::time::sleep(grace) => {
                        let _ = bus.send_command(
                            &mailbox,
                            Envelope::new(TraceContext::new(), ModeBGraceExpired { dispatch_id }),
                        );
                    }
                }
            });
        }
    }

    pub(crate) fn handle_grace_expired(
        &mut self,
        bus: &BusHandle,
        dispatch_id: u64,
    ) -> Option<(Option<RunId>, u64)> {
        let entry = self.in_flight.get(&dispatch_id)?;
        warn!(
            dispatch_id,
            tool = %entry.tool_name,
            "mode B plugin did not settle within cancel/timeout grace window; settling orphan invocation"
        );
        let outcome: ToolOutcome = if entry.deadline_timed_out == Some(true) {
            ModelFacingError::tool_timed_out(format!(
                "tool `{}` timed out after {}ms",
                entry.tool_name, entry.timeout_ms
            ))
            .into()
        } else {
            ModelFacingError::tool_cancelled(format!("tool `{}` cancelled", entry.tool_name)).into()
        };
        self.settle(bus, dispatch_id, outcome)
    }

    pub(crate) fn settle_unregistered(
        &mut self,
        bus: &BusHandle,
        removed: &[String],
    ) -> Vec<(Option<RunId>, u64)> {
        if removed.is_empty() {
            return Vec::new();
        }
        let removed_set: HashSet<&str> = removed.iter().map(String::as_str).collect();
        self.settle_matching(bus, |name| {
            removed_set.contains(name).then(|| {
                ModelFacingError::tool_not_found(format!(
                    "tool `{name}` was unregistered while in flight"
                ))
            })
        })
    }

    pub(crate) fn settle_rebound(
        &mut self,
        bus: &BusHandle,
        tool: &str,
    ) -> Vec<(Option<RunId>, u64)> {
        self.settle_matching(bus, |name| {
            (name == tool).then(|| {
                ModelFacingError::tool_cancelled(format!(
                    "tool `{name}` cancelled because its backend changed"
                ))
            })
        })
    }

    fn settle_matching(
        &mut self,
        bus: &BusHandle,
        error_for: impl Fn(&str) -> Option<ModelFacingError>,
    ) -> Vec<(Option<RunId>, u64)> {
        let pending: Vec<_> = self
            .in_flight
            .iter()
            .filter_map(|(&id, entry)| {
                let error = error_for(&entry.tool_name)?;
                entry.exec_cancel.cancel();
                Some((id, error))
            })
            .collect();
        pending
            .into_iter()
            .filter_map(|(id, error)| self.settle(bus, id, error.into()))
            .collect()
    }

    fn settle(
        &mut self,
        bus: &BusHandle,
        dispatch_id: u64,
        outcome: ToolOutcome,
    ) -> Option<(Option<RunId>, u64)> {
        let mut entry = self.in_flight.remove(&dispatch_id)?;
        // A plugin timer racing the deadline can answer the cancel with `tool_cancelled`
        // after the deadline already expired; the expired deadline is what the caller saw.
        let outcome = if entry.deadline_timed_out == Some(true) && is_cancelled(&outcome) {
            ModelFacingError::tool_timed_out(format!(
                "tool `{}` timed out after {}ms",
                entry.tool_name, entry.timeout_ms
            ))
            .into()
        } else if outcome.report().is_some()
            || matches!(
                outcome,
                ToolOutcome::Error {
                    code: ModelErrorCode::ToolPending,
                    ..
                }
            )
        {
            ModelFacingError::tool_exec_failed(
                "invalid plugin response: reserved workspace report or pending status",
                false,
            )
            .into()
        } else {
            outcome
        };
        self.correlation_to_dispatch.remove(&entry.correlation_id);
        self.metrics.adjust_in_flight(0, -1);
        entry.settled_tx.take();

        let duration_ms = u64::try_from(entry.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.metrics
            .record_outcome(&entry.tool_name, &outcome, duration_ms);
        publish_finished(
            bus,
            &FinishedNotice {
                trace: &entry.trace,
                call_id: &entry.tool_call_id,
                tool_name: &entry.tool_name,
                outcome: &outcome,
            },
        );
        if let Some(reply) = entry.reply.take() {
            reply.reply(Ok(ToolResult {
                tool_call_id: entry.tool_call_id,
                tool_name: entry.tool_name,
                outcome,
            }));
        }
        Some((entry.run_id, dispatch_id))
    }
}

fn is_cancelled(outcome: &ToolOutcome) -> bool {
    matches!(
        outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled,
            ..
        }
    )
}

fn spawn_deadline_watcher(
    rt: Option<&TokioHandle>,
    endpoints: &BusEndpoints<'_>,
    dispatch_id: u64,
    timeout_ms: u64,
    exec_cancel: &CancellationToken,
) -> oneshot::Sender<()> {
    let (settled_tx, settled_rx) = oneshot::channel();
    if let Some(rt_handle) = rt {
        let bus = endpoints.bus.clone();
        let mailbox = endpoints.mailbox.clone();
        let cancel_watch = exec_cancel.clone();
        rt_handle.spawn(async move {
            let sleep_fut = tokio::time::sleep(Duration::from_millis(timeout_ms));
            tokio::pin!(sleep_fut);
            tokio::select! {
                _ = settled_rx => {}
                () = &mut sleep_fut => {
                    let _ = bus.send_command(
                        &mailbox,
                        Envelope::new(TraceContext::new(), ModeBDeadline { dispatch_id, timed_out: true }),
                    );
                }
                () = cancel_watch.cancelled() => {
                    let _ = bus.send_command(
                        &mailbox,
                        Envelope::new(TraceContext::new(), ModeBDeadline { dispatch_id, timed_out: false }),
                    );
                }
            }
        });
    }
    settled_tx
}

fn degrade_bus_error(tool_name: &str, err: &BusError) -> ModelFacingError {
    match err {
        BusError::NoHandler { .. } => ModelFacingError::tool_not_found(format!(
            "mode B tool `{tool_name}` is unavailable: {err}"
        )),
        BusError::MailboxClosed { .. }
        | BusError::BackpressureTimeout { .. }
        | BusError::ReplyDropped { .. }
        | BusError::OpcodeConflict { .. } => ModelFacingError::tool_exec_failed(
            format!("mode B plugin `{tool_name}` failed via bus: {err}"),
            true,
        ),
    }
}
