//! Spawning, waiting, interrupting, and stopping supervised shell executions.

use std::sync::Arc;
use std::time::Duration;

use process_wrap::tokio::ChildWrapper;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vela_protocol::{ModelFacingError, ToolOutcome};

use crate::registry::ModeAToolContext;

use super::capture::{CaptureConfig, OutputStreams};
use super::format::{self, format_exit_outcome, idle_abort_message, timeout_message};
use super::jobs::{JobState, ShellJob, ShellJobs};
use super::spawn::build_wrapped_command;
use super::watchdog::{WatchdogSignals, race_bounds};
use super::{ShellArgs, ShellRun};

struct ShellExecution {
    cancellation: CancellationToken,
    interrupt: CancellationToken,
    events: Option<crate::registry::ToolEventPublisher>,
    execution_id: String,
    state: watch::Sender<JobState>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum AbortKind {
    /// No byte on either stream for the idle window.
    Idle,
    Timeout,
    Cancelled,
    Interrupted,
}

pub(super) async fn run_shell_command(
    ctx: &ModeAToolContext,
    jobs: &ShellJobs,
    run: ShellRun,
) -> ToolOutcome {
    let execution_id = Uuid::new_v4().to_string();
    let interrupt = CancellationToken::new();
    let (state_tx, state_rx) = watch::channel(JobState::default());
    if !jobs.insert(
        execution_id.clone(),
        ctx.run_id.clone(),
        interrupt.clone(),
        state_rx.clone(),
    ) {
        return ModelFacingError::tool_exec_failed(
            "too many shell executions are still active; wait for or interrupt an existing execution",
            false,
        )
        .into();
    }
    let cancellation = ctx.cancellation.clone();
    let events = ctx.events.clone();
    let job_id = execution_id.clone();
    let advisory = run.advisory.clone();
    tokio::spawn(async move {
        let execution = ShellExecution {
            cancellation,
            interrupt,
            events,
            execution_id: job_id,
            state: state_tx.clone(),
        };
        let outcome = execute_shell_command(run, execution).await;
        let previous = state_tx.borrow().clone();
        state_tx.send_replace(JobState {
            anomaly: previous.anomaly,
            outcome: Some(outcome),
        });
    });

    let state = wait_for_first_notice(state_rx).await;
    if let Some(outcome) = state.outcome {
        jobs.remove(&execution_id);
        return outcome;
    }
    let details = state
        .anomaly
        .unwrap_or_else(|| "the shell execution ended without a final status".to_owned());
    format::apply_advisory(
        ToolOutcome::Success {
            report: None,
            content: format!(
                "Shell execution {execution_id} is still running and may be stalled. {details} Use shell action `interrupt` with this execution_id to stop it, or action `wait` to let it continue and collect the result."
            ),
            metadata: Some(serde_json::json!({
                "execution_id": execution_id,
                "state": "suspected_stall",
                "details": details,
            })),
        },
        advisory.as_ref(),
    )
}

async fn wait_for_first_notice(mut state: watch::Receiver<JobState>) -> JobState {
    loop {
        let current = state.borrow().clone();
        if current.anomaly.is_some() || current.outcome.is_some() {
            return current;
        }
        if state.changed().await.is_err() {
            return JobState {
                anomaly: None,
                outcome: Some(
                    ModelFacingError::tool_exec_failed(
                        "shell monitor stopped before reporting an execution result",
                        false,
                    )
                    .into(),
                ),
            };
        }
    }
}

pub(super) async fn wait_for_command(
    jobs: &ShellJobs,
    args: &ShellArgs,
    timeout: Duration,
    run_id: Option<&vela_protocol::RunId>,
) -> ToolOutcome {
    let Some(execution_id) = args
        .execution_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    else {
        return ModelFacingError::invalid_tool_args("shell action `wait` requires `execution_id`")
            .into();
    };
    let Some(job) = jobs.get(execution_id, run_id) else {
        return ModelFacingError::tool_exec_failed(
            format!(
                "shell execution `{execution_id}` is unknown or its result was already collected"
            ),
            false,
        )
        .into();
    };
    let requested = Duration::from_millis(args.wait_ms.unwrap_or(10_000).max(1));
    let wait = requested.min(timeout);
    if let Some(outcome) = wait_for_completion(Arc::clone(&job), wait).await {
        jobs.remove(execution_id);
        outcome
    } else {
        let current = job.state.borrow().clone();
        let detail = current.anomaly.map_or_else(String::new, |details| {
            format!(" Latest watchdog observation: {details}")
        });
        ToolOutcome::Success {
            report: None,
            content: format!(
                "Shell execution {execution_id} is still running after {}ms.{detail}",
                wait.as_millis()
            ),
            metadata: Some(serde_json::json!({
                "execution_id": execution_id,
                "state": "running",
            })),
        }
    }
}

pub(super) async fn interrupt_command(
    jobs: &ShellJobs,
    args: &ShellArgs,
    timeout: Duration,
    run_id: Option<&vela_protocol::RunId>,
) -> ToolOutcome {
    let Some(execution_id) = args
        .execution_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    else {
        return ModelFacingError::invalid_tool_args(
            "shell action `interrupt` requires `execution_id`",
        )
        .into();
    };
    let Some(job) = jobs.get(execution_id, run_id) else {
        return ModelFacingError::tool_exec_failed(
            format!(
                "shell execution `{execution_id}` is unknown or its result was already collected"
            ),
            false,
        )
        .into();
    };
    job.interrupt.cancel();
    let interrupt_wait = timeout.min(Duration::from_secs(5));
    match wait_for_completion(job, interrupt_wait).await {
        Some(outcome) => {
            jobs.remove(execution_id);
            outcome
        }
        None => ToolOutcome::Success {
            report: None,
            content: format!(
                "Interrupt was sent to shell execution {execution_id}, but the process has not reported its final status yet. Use action `wait` with this execution_id to collect it."
            ),
            metadata: Some(serde_json::json!({
                "execution_id": execution_id,
                "state": "interrupt_sent",
            })),
        },
    }
}

async fn wait_for_completion(job: Arc<ShellJob>, wait: Duration) -> Option<ToolOutcome> {
    let mut state = job.state.clone();
    tokio::time::timeout(wait, async move {
        loop {
            if let Some(outcome) = state.borrow().outcome.clone() {
                return Some(outcome);
            }
            if state.changed().await.is_err() {
                return Some(
                    ModelFacingError::tool_exec_failed(
                        "shell monitor stopped before reporting an execution result",
                        false,
                    )
                    .into(),
                );
            }
        }
    })
    .await
    .ok()
    .flatten()
}

async fn execute_shell_command(run: ShellRun, execution: ShellExecution) -> ToolOutcome {
    let ShellExecution {
        cancellation,
        interrupt,
        events,
        execution_id,
        state,
    } = execution;
    let mut child =
        match build_wrapped_command(&run.command, &run.cwd).and_then(|mut cmd| cmd.spawn()) {
            Ok(child) => child,
            Err(err) => {
                return ModelFacingError::tool_exec_failed(
                    format!("failed to spawn shell command: {err}"),
                    false,
                )
                .into();
            }
        };
    tracing::debug!(pid = child.id(), command = %run.command, "spawned shell command");

    let effective_total = run
        .output
        .max_output_bytes
        .map_or(run.default_total, |limit| limit.min(run.default_total));
    let per_stream_cap = if run.output.max_output_bytes.is_some() {
        effective_total.min(run.default_total / 2).max(1)
    } else {
        (effective_total / 2).max(1024)
    };
    let streams = OutputStreams::start(
        child.stdout().take(),
        child.stderr().take(),
        CaptureConfig {
            per_stream_cap,
            combined_cap: run.output.max_output_bytes.map(|_| effective_total),
            mode: run.output.capture_mode(),
        },
    );
    let first = race_bounds(
        &mut child,
        &streams,
        &run,
        WatchdogSignals {
            cancellation: &cancellation,
            interrupt: &interrupt,
            events: events.as_ref(),
            execution_id: &execution_id,
            state: &state,
        },
    )
    .await;

    let outcome = match first {
        Ok(Ok(status)) => {
            let (stdout, stderr, pipes_drained) = streams.drain().await;
            // The leader is gone, but a child still holds an inherited pipe. Stop any
            // remaining members of this process group/job before returning.
            if !pipes_drained && let Err(err) = child.start_kill() {
                tracing::debug!(
                    pid = child.id(),
                    %err,
                    "failed to stop remaining shell descendants"
                );
            }
            format_exit_outcome(status.code(), &stdout, &stderr, run.allow_nonzero)
        }
        Ok(Err(err)) => {
            let _ = streams.drain().await;
            ModelFacingError::tool_exec_failed(format!("failed waiting for command: {err}"), false)
                .into()
        }
        Err(abort) => stop_command(&mut child, streams, abort, &run).await,
    };
    format::apply_advisory(outcome, run.advisory.as_ref())
}

/// Kills a command that hit a bound and reports which bound stopped it.
async fn stop_command(
    child: &mut Box<dyn ChildWrapper>,
    streams: OutputStreams,
    abort: AbortKind,
    run: &ShellRun,
) -> ToolOutcome {
    // The window may lapse in the same tick the process exits; the exit wins.
    if matches!(abort, AbortKind::Idle)
        && let Ok(Some(status)) = child.inner_mut().try_wait()
    {
        let (stdout, stderr, pipes_drained) = streams.drain().await;
        if !pipes_drained && let Err(err) = child.start_kill() {
            tracing::debug!(
                pid = child.id(),
                %err,
                "failed to stop remaining shell descendants"
            );
        }
        return format_exit_outcome(status.code(), &stdout, &stderr, run.allow_nonzero);
    }
    let idle_ms = streams.idle_ms();
    tracing::warn!(pid = child.id(), idle_ms, kind = ?abort, "aborting shell command");
    let _ = Box::into_pin(child.kill()).await;
    let (stdout, stderr, _) = streams.drain().await;
    abort_outcome(abort, idle_ms, run.budget, &stdout, &stderr)
}

/// Builds the outcome for a command the runtime had to stop.
fn abort_outcome(
    abort: AbortKind,
    idle_ms: u64,
    budget: Duration,
    stdout: &str,
    stderr: &str,
) -> ToolOutcome {
    match abort {
        AbortKind::Idle => {
            ModelFacingError::tool_timed_out(idle_abort_message(idle_ms, stdout, stderr)).into()
        }
        AbortKind::Timeout => {
            ModelFacingError::tool_timed_out(timeout_message(budget, idle_ms, stdout, stderr))
                .into()
        }
        AbortKind::Cancelled => ModelFacingError::tool_cancelled("shell command cancelled").into(),
        AbortKind::Interrupted => {
            let output = format::combine_streams(stdout, stderr);
            let message = if output.is_empty() {
                "shell command interrupted by the model".to_owned()
            } else {
                format!("shell command interrupted by the model\n\n{output}")
            };
            ModelFacingError::tool_interrupted(message).into()
        }
    }
}
