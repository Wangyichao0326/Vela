//! Built-in `shell` tool with session/job-object isolation, bounded capture, and clean reaping.

mod capture;
mod format;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod guard;
mod health;
mod jobs;
mod runner;
mod spawn;
mod watchdog;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Deserialize;
use vela_protocol::{
    JsonValue, ModelFacingError, ToolAdvisory, ToolExposure, ToolOutcome, ToolRiskLevel, ToolSchema,
};

use crate::builtin::{parse_args, resolve_path, schema_for};
use crate::registry::{
    ModeAToolContext, ModeAToolFuture, ModeAToolHandler, ModeAToolRegistration, TimeoutPolicy,
};

use capture::CaptureMode;
pub(crate) use jobs::ShellJobs;
use runner::{interrupt_command, run_shell_command, wait_for_command};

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
        handler: std::sync::Arc::new(ShellTool { jobs }),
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

/// Silence at which the timeout result may hint that a command was waiting on input.
const STALL_HINT_MS: u64 = 5_000;
/// Grace window for the output pumps to drain once the process is gone.
const DRAIN_GRACE_MS: u64 = 2_000;

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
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
