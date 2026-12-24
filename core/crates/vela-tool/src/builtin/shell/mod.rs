//! Built-in `shell` tool with session/job-object isolation, bounded capture, and clean reaping.

mod capture;
mod format;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod guard;
mod health;
mod jobs;

use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vela_protocol::{
    JsonValue, ModelFacingError, ToolAdvisory, ToolExposure, ToolOutcome, ToolRiskLevel, ToolSchema,
};

use crate::builtin::{parse_args, resolve_path, schema_for};
use crate::registry::{
    ModeAToolContext, ModeAToolFuture, ModeAToolHandler, ModeAToolRegistration, TimeoutPolicy,
};

use capture::{CaptureConfig, CaptureMode, OutputStreams};
use format::{format_exit_outcome, idle_abort_message, timeout_message};
pub(crate) use jobs::ShellJobs;
use jobs::{JobState, ShellJob};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShellArgs {
    /// `run` starts a command, `wait` retrieves its result, and `interrupt` stops it.
    #[serde(default)]
    action: ShellAction,
    /// Required for `action=run`, in this tool's shell syntax.
    command: Option<String>,
    /// Execution identifier returned by a suspected-stall notice.
    execution_id: Option<String>,
    /// Maximum time to wait for a running command before returning its current state, up to the tool timeout.
    wait_ms: Option<u64>,
    /// Working directory, absolute or relative to the working directory. Defaults to that root.
    working_dir: Option<String>,
    /// Abort the command after this many milliseconds. Never extends the module's own ceiling.
    timeout_ms: Option<u64>,
    /// Treat a nonzero exit code as success, reporting the code in the content and metadata.
    ///
    /// Use it for expected nonzero exits, including `git diff --exit-code`, `git commit` hooks,
    /// format or lint checks, or external/ignored search misses whose output you need to files.
    allow_nonzero: Option<bool>,
    /// Maximum combined stdout/stderr bytes to retain (clamped to the runtime capture ceiling).
    max_output_bytes: Option<usize>,
    /// Keep at most this many leading lines per output stream while preserving exit status.
    head_lines: Option<usize>,
    /// Keep at most this many trailing lines per output stream while preserving exit status.
    tail_lines: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ShellAction {
    #[default]
    Run,
    Wait,
    Interrupt,
}

struct ShellTool {
    jobs: ShellJobs,
}

pub(super) fn registration(jobs: ShellJobs) -> ModeAToolRegistration {
    let (os, shell) = match std::env::consts::OS {
        "windows" => ("Windows", "PowerShell 7 (`pwsh.exe`)"),
        "macos" => ("macOS", "POSIX `sh` (not bash)"),
        "linux" => ("Linux", "POSIX `sh` (not bash)"),
        os => (os, "POSIX `sh`"),
    };
    let capture_note = if vela_protocol::contracts::filesystem::FILESYSTEM_SUPPORTED {
        "In-memory capture retains up to 128 KiB per stream (64 KiB head + 64 KiB tail, 256 KiB total); step return budget is up to 32 KiB per call (64 KiB shared across parallel calls in one step). \
         Pass max_output_bytes, head_lines, or tail_lines to limit output while preserving the true command exit code. \
         When files is enabled, output exceeding the step budget pages via files resume; omitted middle bytes past the capture cap are unavailable."
    } else {
        "In-memory capture retains up to 16 KiB per stream (8 KiB head + 8 KiB tail, 32 KiB total); omitted middle bytes are unavailable. \
         Pass max_output_bytes, head_lines, or tail_lines to limit output while preserving the true command exit code."
    };
    ModeAToolRegistration {
        schema: ToolSchema {
            name: "shell".to_owned(),
            description: format!(
                "Run and supervise a non-interactive {shell} command on {os}. It starts in the current working directory. Do not prefix commands with `cd <current workspace>` or `cd .`; run them directly. Set `working_dir` only to run in a different directory. No stdin, no controlling terminal, no persistent state (chain steps with `&&`). \
                 Terminal prompts fail at once instead of waiting, so pass non-interactive flags (`-y`, `--no-pager`, `CI=1`). \
                 Use `action=run` with `command` to execute. After about 90 seconds without output and three samples without CPU or I/O counter changes, the watchdog reports a possible stall and returns an `execution_id` while the process continues. Use `action=wait` to collect its result or `action=interrupt` with that ID to stop it. \
                 Use `timeout_ms` to bound total execution time; independently, the configured idle limit (four minutes by default) stops a silent command as a backstop. Set `shell_idle_abort_ms = 0` in tool limits for known-silent workloads. \
                 To let a background process outlive this call, detach it from the current process group or job and redirect its output. Pipes still open after the shell leader exits are captured for at most two seconds. \
                 A nonzero exit returns an error unless `allow_nonzero` is true (use for `git diff --exit-code`, commit hooks, lint checks, or ignored searches). \
                 {capture_note} Use `files` for workspace listing, glob lookup, text search, and file reads. Reserve `shell` for builds, tests, git, formatters, linters, process commands, pipelines that transform command output, ignored or binary targets, symlinks, and paths outside the workspace."
            ),
            parameters_schema: schema_for::<ShellArgs>(),
        },
        risk_level: ToolRiskLevel::Destructive,
        exposure: ToolExposure::Core,
        main_session_only: false,
        timeout_policy: TimeoutPolicy::Backstop,
        default_timeout_ms: None,
        handler: Arc::new(ShellTool { jobs }),
    }
}

impl ModeAToolHandler for ShellTool {
    fn invoke(&self, args: JsonValue, ctx: ModeAToolContext) -> ModeAToolFuture {
        let jobs = self.jobs.clone();
        Box::pin(async move {
            let parsed: ShellArgs = match parse_args("shell", args) {
                Ok(val) => val,
                Err(err) => return err.into(),
            };
            if parsed.max_output_bytes == Some(0)
                || parsed.head_lines == Some(0)
                || parsed.tail_lines == Some(0)
            {
                return ModelFacingError::invalid_tool_args(
                    "max_output_bytes, head_lines, and tail_lines must be at least 1",
                )
                .into();
            }
            match &parsed.action {
                ShellAction::Wait => {
                    return wait_for_command(&jobs, &parsed, ctx.timeout, ctx.run_id.as_ref())
                        .await;
                }
                ShellAction::Interrupt => {
                    return interrupt_command(&jobs, &parsed, ctx.timeout, ctx.run_id.as_ref())
                        .await;
                }
                ShellAction::Run => {}
            }
            run_action(&ctx, &jobs, parsed).await
        })
    }
}

async fn run_action(ctx: &ModeAToolContext, jobs: &ShellJobs, parsed: ShellArgs) -> ToolOutcome {
    let Some(command) = parsed.command.as_deref() else {
        return ModelFacingError::invalid_tool_args("shell action `run` requires `command`").into();
    };
    if command.trim().is_empty() {
        return ModelFacingError::invalid_tool_args("shell command must not be empty").into();
    }
    if ctx.cancellation.is_cancelled() {
        return ModelFacingError::tool_cancelled("shell cancelled before spawn").into();
    }
    let cwd = match parsed.working_dir.as_deref() {
        Some(dir) => match resolve_path(&ctx.working_directory, dir) {
            Ok(path) => path,
            Err(err) => return err.into(),
        },
        None => ctx.working_directory.clone(),
    };
    if !cwd.is_dir() {
        return ModelFacingError::tool_exec_failed(
            format!("working_dir `{}` is not a directory", cwd.display()),
            false,
        )
        .into();
    }

    let advisory = advisory_for(command, &cwd, &ctx.working_directory, &ctx.tool_allowlist);

    let paged = vela_protocol::contracts::filesystem::filesystem_enabled(&ctx.tool_allowlist);
    let default_total = if paged {
        ctx.limits.shell_max_output_bytes.min(256 * 1024)
    } else {
        ctx.limits.shell_max_output_bytes.clamp(2048, 32 * 1024)
    };
    let run = ShellRun {
        command: command.to_owned(),
        cwd,
        budget: effective_budget(ctx, parsed.timeout_ms),
        idle: idle_window(ctx),
        allow_nonzero: parsed.allow_nonzero.unwrap_or(false),
        output: OutputOptions {
            max_output_bytes: parsed.max_output_bytes,
            head_lines: parsed.head_lines,
            tail_lines: parsed.tail_lines,
        },
        default_total,
        advisory,
    };
    run_shell_command(ctx, jobs, run).await
}

/// Pre-flight suggestion for a command that runs anyway: a better-suited route exists,
/// but the command's own output usually answers the question, so aborting it would only
/// cost the model a round trip.
fn advisory_for(
    command: &str,
    cwd: &Path,
    working_directory: &Path,
    allowlist: &vela_protocol::ToolFilter,
) -> Option<Advisory> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        guard::check_advisory(command, cwd, working_directory, allowlist)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (command, cwd, working_directory, allowlist);
        None
    }
}

/// Clamps a model-supplied timeout into the ceiling the module already budgeted in `ctx.timeout`.
fn effective_budget(ctx: &ModeAToolContext, requested_ms: Option<u64>) -> Duration {
    requested_ms.map_or(ctx.timeout, |ms| {
        Duration::from_millis(ms.max(1)).min(ctx.timeout)
    })
}

/// Silence the command may accumulate before the idle window aborts it, or `None` when off.
///
/// `shell_idle_abort_ms = 0` turns the window off for deployments that would rather wait.
fn idle_window(ctx: &ModeAToolContext) -> Option<Duration> {
    let idle_ms = ctx.limits.shell_idle_abort_ms;
    (idle_ms > 0).then_some(Duration::from_millis(idle_ms))
}

/// Resolves once `window` passes with no byte on either stream.
async fn wait_for_silence(window: Duration, last_output_ms: Arc<AtomicU64>, started: Instant) {
    let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    loop {
        tokio::time::sleep(Duration::from_millis(IDLE_ABORT_TICK_MS)).await;
        let idle = elapsed_ms(started).saturating_sub(last_output_ms.load(Ordering::Relaxed));
        if idle >= window_ms {
            return;
        }
    }
}

/// Per-call output shaping options.
#[derive(Clone, Copy, Default)]
struct OutputOptions {
    max_output_bytes: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
}

impl OutputOptions {
    fn capture_mode(self) -> CaptureMode {
        match (self.head_lines, self.tail_lines) {
            (Some(head), Some(tail)) => CaptureMode::HeadAndTailLines { head, tail },
            (Some(head), None) => CaptureMode::HeadOnly(head),
            (None, Some(tail)) => CaptureMode::TailOnly(tail),
            (None, None) => CaptureMode::HeadTail,
        }
    }
}

/// One `shell` execution: what to run, where, and how long it may stay silent.
struct ShellRun {
    /// Command line handed to the platform shell.
    command: String,
    /// Working directory pinned for the command.
    cwd: PathBuf,
    /// Wall-clock budget, already clamped to the module ceiling.
    budget: Duration,
    /// Silence allowed before the command counts as wedged.
    idle: Option<Duration>,
    /// Whether a nonzero exit code counts as success.
    allow_nonzero: bool,
    /// Output shaping and size limits.
    output: OutputOptions,
    /// Captured output ceiling selected from the active profile.
    default_total: usize,
    /// Pre-flight suggestion appended to the outcome when a better route existed.
    advisory: Option<Advisory>,
}

/// Non-blocking suggestion attached to a command that ran anyway.
///
/// The guard recognizes a better-suited route (a `files` operation, or a redundant
/// `cd`). The command still runs: its output is usually what the caller wanted, and
/// aborting it would cost a round trip to ask the same thing again.
#[derive(Clone, Debug)]
pub(super) struct Advisory {
    /// Stable tag carried into outcome metadata for the UI.
    pub(super) kind: ToolAdvisory,
    /// Model-facing note appended after the command output.
    pub(super) note: String,
}

struct ShellExecution {
    cancellation: CancellationToken,
    interrupt: CancellationToken,
    events: Option<crate::registry::ToolEventPublisher>,
    execution_id: String,
    state: watch::Sender<JobState>,
}

struct WatchdogSignals<'a> {
    cancellation: &'a CancellationToken,
    interrupt: &'a CancellationToken,
    events: Option<&'a crate::registry::ToolEventPublisher>,
    execution_id: &'a str,
    state: &'a watch::Sender<JobState>,
}

async fn run_shell_command(ctx: &ModeAToolContext, jobs: &ShellJobs, run: ShellRun) -> ToolOutcome {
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

async fn wait_for_command(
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

async fn interrupt_command(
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

/// Waits for the command against its bounds: the idle window, the budget and the cancellation.
///
/// `biased` polls the exit first, so a command that finished as the idle window lapsed counts as
/// a completion rather than a stall.
async fn race_bounds(
    child: &mut Box<dyn ChildWrapper>,
    streams: &OutputStreams,
    run: &ShellRun,
    signals: WatchdogSignals<'_>,
) -> Result<io::Result<ExitStatus>, AbortKind> {
    let WatchdogSignals {
        cancellation,
        interrupt,
        events,
        execution_id,
        state,
    } = signals;
    let timeout_fut = tokio::time::sleep(run.budget);
    tokio::pin!(timeout_fut);
    let pid = child.id();
    // `process-wrap`'s outer wait waits for the complete job/process group. The shell
    // invocation completes when its direct leader exits, so wait on the wrapped native child.
    let mut wait_fut = child.inner_mut().wait();
    let idle_fut = async {
        if let Some(window) = run.idle {
            wait_for_silence(window, Arc::clone(&streams.last_output_ms), streams.started).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(idle_fut);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(WATCHDOG_TICK_MS),
        Duration::from_millis(WATCHDOG_TICK_MS),
    );
    let mut previous = health::sample(pid);
    let mut inactive_samples = 0_u8;
    let mut anomaly_reported = false;
    loop {
        tokio::select! {
            biased;
            res = &mut wait_fut => return Ok(res),
            () = &mut idle_fut => return Err(AbortKind::Idle),
            () = &mut timeout_fut => return Err(AbortKind::Timeout),
            () = cancellation.cancelled() => return Err(AbortKind::Cancelled),
            () = interrupt.cancelled() => return Err(AbortKind::Interrupted),
            _ = ticker.tick() => {
                let current = health::sample(pid);
                if process_activity_advanced(previous, current) {
                    inactive_samples = 0;
                } else {
                    inactive_samples = inactive_samples.saturating_add(1);
                }
                if !anomaly_reported
                    && streams.idle_ms() >= SILENT_NOTICE_MS
                    && inactive_samples >= STALL_SAMPLE_PERIODS
                {
                    let details = watchdog_details(
                        streams.idle_ms(),
                        previous,
                        current,
                        inactive_samples,
                    );
                    let prior = state.borrow().clone();
                    state.send_replace(JobState {
                        anomaly: Some(details.clone()),
                        outcome: prior.outcome,
                    });
                    if let Some(events) = events {
                        events.shell_exception(execution_id, &details);
                    }
                    tracing::warn!(
                        pid,
                        execution_id,
                        idle_ms = streams.idle_ms(),
                        "shell watchdog observed a possible stall"
                    );
                    anomaly_reported = true;
                }
                previous = current;
            }
        }
    }
}

fn process_activity_advanced(
    previous: health::ProcessSample,
    current: health::ProcessSample,
) -> bool {
    current
        .cpu
        .zip(previous.cpu)
        .is_some_and(|(new, old)| new != old)
        || current
            .io
            .zip(previous.io)
            .is_some_and(|(new, old)| new != old)
}

fn watchdog_details(
    idle_ms: u64,
    previous: health::ProcessSample,
    current: health::ProcessSample,
    inactive_samples: u8,
) -> String {
    let alive = match current.alive {
        Some(true) => "tracked process scope is alive",
        Some(false) => "tracked process scope was not present in the latest sample",
        None => "process liveness could not be sampled",
    };
    let cpu = match current.cpu.zip(previous.cpu) {
        Some((new, old)) if new != old => "CPU time changed in the latest sample",
        Some(_) => "CPU time did not advance across recent samples",
        None => "CPU time is unavailable on this sample",
    };
    let io = match current.io.zip(previous.io) {
        Some((new, old)) if new != old => {
            format!("I/O counters changed by {} bytes", new.abs_diff(old))
        }
        Some(_) => "I/O counters did not advance across recent samples".to_owned(),
        None => "I/O counters are unavailable on this sample".to_owned(),
    };
    format!(
        "No stdout or stderr for {idle_ms}ms. {alive}; {cpu}; {io}. No progress was observed in readable counters across {inactive_samples} consecutive watchdog samples. Unavailable counters remain unknown. This is a suspicion, not proof of a hang."
    )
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

#[derive(Clone, Copy, Debug)]
enum AbortKind {
    /// No byte on either stream for the idle window.
    Idle,
    Timeout,
    Cancelled,
    Interrupted,
}

/// Silence before the watchdog reports a possible stall to the model.
const SILENT_NOTICE_MS: u64 = 90_000;
/// Poll interval of the silence watchdog.
const WATCHDOG_TICK_MS: u64 = 15_000;
/// Silence at which the timeout result may hint that a command was waiting on input.
const STALL_HINT_MS: u64 = 5_000;
/// Number of consecutive samples without CPU or I/O progress required for a stall notice.
const STALL_SAMPLE_PERIODS: u8 = 3;
/// Grace window for the output pumps to drain once the process is gone.
const DRAIN_GRACE_MS: u64 = 2_000;
/// Poll interval of the idle-window check.
const IDLE_ABORT_TICK_MS: u64 = 250;
fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Prefix that pins PowerShell's stdout encoding to UTF-8, so captured output decodes losslessly
/// instead of inheriting the console's ANSI code page (e.g. GBK).
#[cfg(windows)]
const POWERSHELL_UTF8_PREAMBLE: &str = "[Console]::OutputEncoding = [Text.UTF8Encoding]::new(); ";

/// Builds the wrapper a `shell` invocation spawns: pinned CWD, no stdin, no controlling
/// terminal (a fresh Unix session, so reading `/dev/tty` fails instead of blocking), piped
/// output, and session / job-object isolation with kill-on-drop.
///
/// Fallible only on Windows, where the `pwsh` executable must be located; on Unix the standard
/// `sh` is always there, so the `Result` is a platform artifact rather than a real error path.
/// Exempting the lint here beats splitting into two signatures and two diverging call sites.
#[cfg_attr(not(windows), allow(clippy::unnecessary_wraps))]
fn build_wrapped_command(command: &str, cwd: &Path) -> io::Result<CommandWrap> {
    #[cfg(windows)]
    let mut wrap = CommandWrap::with_new(find_pwsh()?, |c| {
        c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("{POWERSHELL_UTF8_PREAMBLE}{command}"));
    });
    #[cfg(not(windows))]
    let mut wrap = CommandWrap::with_new("sh", |c| {
        c.arg("-c").arg(command);
    });

    wrap.command_mut()
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    wrap.wrap(process_wrap::tokio::JobObject);
    #[cfg(unix)]
    wrap.wrap(process_wrap::tokio::ProcessSession);
    wrap.wrap(KillOnDrop);
    Ok(wrap)
}

#[cfg(windows)]
fn find_pwsh() -> io::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path)
        .filter_map(|dir| std::path::absolute(dir).ok())
        .map(|dir| dir.join("pwsh.exe"));
    let installed = ["ProgramW6432", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join(r"PowerShell\7\pwsh.exe"));
    on_path
        .chain(installed)
        .find(|exe| exe.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "PowerShell 7 (pwsh.exe) was not found. Install PowerShell 7 or add it to PATH.",
            )
        })
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use vela_protocol::{ModelErrorCode, ToolFilter};

    use super::*;
    use crate::config::{DEFAULT_SHELL_IDLE_ABORT_MS, ToolLimits};

    /// A command that prints nothing for `ms` and then succeeds, so silence is its only signal.
    fn silent_for(ms: u64) -> String {
        if cfg!(windows) {
            return format!("Start-Sleep -Milliseconds {ms}");
        }
        let seconds = f64::from(u32::try_from(ms).unwrap_or(u32::MAX)) / 1000.0;
        format!("sleep {seconds:.3}")
    }

    fn context(idle_ms: u64) -> ModeAToolContext {
        ModeAToolContext {
            working_directory: std::env::temp_dir(),
            tool_allowlist: ToolFilter::All,
            cancellation: CancellationToken::new(),
            timeout: Duration::from_secs(30),
            limits: ToolLimits {
                shell_idle_abort_ms: idle_ms,
                ..ToolLimits::default()
            },
            run_id: None,
            events: None,
        }
    }

    async fn run(ctx: &ModeAToolContext, command: &str, budget_ms: u64) -> ToolOutcome {
        let run = ShellRun {
            command: command.to_owned(),
            cwd: ctx.working_directory.clone(),
            budget: Duration::from_millis(budget_ms),
            idle: idle_window(ctx),
            allow_nonzero: false,
            output: OutputOptions::default(),
            default_total: ctx.limits.shell_max_output_bytes.min(32 * 1024),
            advisory: None,
        };
        run_shell_command(ctx, &ShellJobs::default(), run).await
    }

    #[test]
    fn idle_window_uses_tool_limits_and_switches_off_at_zero() {
        let windowed = context(DEFAULT_SHELL_IDLE_ABORT_MS);
        assert_eq!(
            idle_window(&windowed),
            Some(Duration::from_millis(DEFAULT_SHELL_IDLE_ABORT_MS))
        );
        assert_eq!(idle_window(&context(0)), None);
    }

    #[tokio::test]
    async fn a_silent_command_is_aborted_once_the_idle_window_lapses()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = context(400);
        let started = Instant::now();
        let outcome = run(&ctx, &silent_for(30_000), 20_000).await;
        let ToolOutcome::Error { code, message, .. } = outcome else {
            return Err(format!("a silent command must be aborted, got {outcome:?}").into());
        };
        assert_eq!(code, ModelErrorCode::ToolTimedOut);
        assert!(
            message.contains("no output on stdout or stderr"),
            "{message}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the wall-clock budget must not be what stopped it"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_command_that_exits_before_the_window_completes_instead_of_aborting() {
        let ctx = context(2_500);
        let outcome = run(&ctx, &silent_for(200), 20_000).await;
        assert!(
            matches!(outcome, ToolOutcome::Success { .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_zero_window_lets_a_silent_command_run_to_completion() {
        let ctx = context(0);
        let outcome = run(&ctx, &silent_for(600), 20_000).await;
        assert!(
            matches!(outcome, ToolOutcome::Success { .. }),
            "{outcome:?}"
        );
    }

    /// A command that asks the terminal for input must fail at once rather than wait out its
    /// budget: the child has no stdin and no controlling terminal.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_that_asks_the_terminal_for_input_fails_fast()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = context(0);
        let started = Instant::now();
        let outcome = run(&ctx, "read -r answer </dev/tty", 20_000).await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a terminal prompt must fail instead of waiting: {outcome:?}"
        );
        let ToolOutcome::Error { code, message, .. } = outcome else {
            return Err(format!("a terminal prompt must fail, got {outcome:?}").into());
        };
        assert_eq!(code, ModelErrorCode::ToolExecFailed);
        assert!(!message.contains("timed out"), "{message}");
        Ok(())
    }
}
