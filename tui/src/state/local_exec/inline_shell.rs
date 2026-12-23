//! Inline `!cmd` asynchronous subprocess runner (non-timed-out, cancel-safe).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use process_wrap::tokio::{CommandWrap, KillOnDrop};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use vela_protocol::SessionId;

use crate::state::events::{ExecId, LocalExecEvent, StateEvent};
use crate::state::store::ShellStreamKind;

use super::change_directory::{capture_command, read_captured_path};
use super::pty::{PtyRunCtx, run_pty_shell};
use super::shell::Shell;

/// Launch specification for a single inline `!cmd` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineShellSpec {
    /// Owning session identifier.
    pub session_id: SessionId,
    /// Process-local execution identifier.
    pub exec_id: ExecId,
    /// Command string without leading `!`.
    pub command: String,
    /// Working directory bound to the owning session.
    pub cwd: PathBuf,
}

pub(crate) enum TerminalCommandMode {
    Foreground,
    #[cfg(unix)]
    Askpass {
        helper: PathBuf,
        socket: PathBuf,
        cancellation: CancellationToken,
        stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    },
}

/// Runs a terminal-related command and streams its output to the shell card.
pub(crate) async fn run_in_terminal(
    spec: InlineShellSpec,
    tx: mpsc::UnboundedSender<StateEvent>,
    mode: TerminalCommandMode,
) -> LocalExecEvent {
    let started = Instant::now();
    match mode {
        TerminalCommandMode::Foreground => run_foreground_terminal(spec, tx, started).await,
        #[cfg(unix)]
        TerminalCommandMode::Askpass {
            helper,
            socket,
            cancellation,
            stdin_rx,
        } => {
            let env_extra = [
                ("SUDO_ASKPASS", helper.as_path()),
                ("VELA_SUDO_ASKPASS_SOCKET", socket.as_path()),
            ];
            match run_pty_shell(
                PtyRunCtx {
                    spec: &spec,
                    extra_env: &env_extra,
                    tx,
                    stdin_rx,
                    cancellation,
                },
                &Shell::detect(),
            )
            .await
            {
                Ok((exit_code, cancelled)) => LocalExecEvent::InlineExited {
                    session_id: spec.session_id,
                    exec_id: spec.exec_id,
                    exit_code,
                    cancelled,
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                },
                Err(error) => LocalExecEvent::InlineSpawnFailed {
                    session_id: spec.session_id,
                    exec_id: spec.exec_id,
                    error,
                },
            }
        }
    }
}

async fn run_foreground_terminal(
    spec: InlineShellSpec,
    tx: mpsc::UnboundedSender<StateEvent>,
    started: Instant,
) -> LocalExecEvent {
    let mut command = shell_command(&spec.command, &spec.cwd, false, &Shell::detect());
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut wrap = CommandWrap::from(command);
    wrap.wrap(KillOnDrop);
    let child = wrap.spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(err) => {
            return LocalExecEvent::InlineSpawnFailed {
                session_id: spec.session_id,
                exec_id: spec.exec_id,
                error: err.to_string(),
            };
        }
    };
    let stdout = child.stdout().take();
    let stderr = child.stderr().take();
    let (status, (), ()) = tokio::join!(
        wait_foreground_command(child),
        async {
            if let Some(stdout) = stdout {
                stream_lines(
                    stdout,
                    spec.session_id.clone(),
                    spec.exec_id,
                    ShellStreamKind::Stdout,
                    tx.clone(),
                )
                .await;
            }
        },
        async {
            if let Some(stderr) = stderr {
                stream_lines(
                    stderr,
                    spec.session_id.clone(),
                    spec.exec_id,
                    ShellStreamKind::Stderr,
                    tx.clone(),
                )
                .await;
            }
        },
    );
    match status {
        Ok((exit_code, cancelled)) => LocalExecEvent::InlineExited {
            session_id: spec.session_id,
            exec_id: spec.exec_id,
            exit_code,
            cancelled,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        },
        Err(err) => LocalExecEvent::InlineSpawnFailed {
            session_id: spec.session_id,
            exec_id: spec.exec_id,
            error: err.to_string(),
        },
    }
}

async fn wait_foreground_command(
    mut child: Box<dyn process_wrap::tokio::ChildWrapper>,
) -> std::io::Result<(Option<i32>, bool)> {
    let status = child.wait().await?;
    let code = status.code();
    Ok((code, code.is_none() || code == Some(130)))
}

/// Spawns an inline `!cmd` subprocess inside a PTY (or PWD-capture pipe for `cd`) and streams output.
#[must_use]
pub fn spawn_inline_task(
    spec: InlineShellSpec,
    cancellation: CancellationToken,
    stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    tx: mpsc::UnboundedSender<StateEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let started = Instant::now();
        let shell = Shell::detect();
        if let Some(command) = capture_command(&spec.command, &shell) {
            run_capture_cd_task(spec, &command, cancellation, tx, &shell).await;
            return;
        }

        let outcome = run_pty_shell(
            PtyRunCtx {
                spec: &spec,
                extra_env: &[],
                tx: tx.clone(),
                stdin_rx,
                cancellation,
            },
            &shell,
        )
        .await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let ev = match outcome {
            Ok((exit_code, cancelled)) => LocalExecEvent::InlineExited {
                session_id: spec.session_id,
                exec_id: spec.exec_id,
                exit_code,
                cancelled,
                duration_ms,
            },
            Err(error) => LocalExecEvent::InlineSpawnFailed {
                session_id: spec.session_id,
                exec_id: spec.exec_id,
                error,
            },
        };
        let _ = tx.send(StateEvent::LocalExec(ev));
    })
}

async fn run_capture_cd_task(
    spec: InlineShellSpec,
    command: &str,
    cancellation: CancellationToken,
    tx: mpsc::UnboundedSender<StateEvent>,
    shell: &Shell,
) {
    let started = Instant::now();
    let mut wrap = build_command_wrap(command, &spec.cwd, shell);
    let mut child = match wrap.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = tx.send(StateEvent::LocalExec(LocalExecEvent::InlineSpawnFailed {
                session_id: spec.session_id,
                exec_id: spec.exec_id,
                error: err.to_string(),
            }));
            return;
        }
    };

    let stdout_task = child.stdout().take().map(|mut reader| {
        tokio::spawn(async move {
            let mut output = Vec::new();
            reader.read_to_end(&mut output).await.ok()?;
            Some(output)
        })
    });
    let stderr_task = child.stderr().take().map(|reader| {
        spawn_line_reader(
            reader,
            spec.session_id.clone(),
            spec.exec_id,
            ShellStreamKind::Stderr,
            tx.clone(),
        )
    });

    let (exit_code, cancelled) = await_child_or_cancel(child, &cancellation).await;
    if let Some(handle) = stdout_task
        && let Ok(Some(output)) = handle.await
        && let Some(cwd) = read_captured_path(&output, shell)
        && exit_code == Some(0)
        && !cancelled
        && !cancellation.is_cancelled()
    {
        let _ = tx.send(StateEvent::LocalExec(
            LocalExecEvent::InlineDirectoryChanged {
                session_id: spec.session_id.clone(),
                exec_id: spec.exec_id,
                cwd,
            },
        ));
    }
    if let Some(handle) = stderr_task {
        let _ = handle.await;
    }

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let _ = tx.send(StateEvent::LocalExec(LocalExecEvent::InlineExited {
        session_id: spec.session_id,
        exec_id: spec.exec_id,
        exit_code,
        cancelled,
        duration_ms,
    }));
}

async fn await_child_or_cancel(
    mut child: Box<dyn process_wrap::tokio::ChildWrapper>,
    cancellation: &CancellationToken,
) -> (Option<i32>, bool) {
    tokio::select! {
        status_res = child.wait() => {
            let code = status_res.ok().and_then(|status| status.code());
            (code, false)
        }
        () = cancellation.cancelled() => {
            let _ = Box::into_pin(child.kill()).await;
            (None, true)
        }
    }
}

fn spawn_line_reader<R>(
    reader: R,
    session_id: SessionId,
    exec_id: ExecId,
    stream: ShellStreamKind,
    tx: mpsc::UnboundedSender<StateEvent>,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(stream_lines(reader, session_id, exec_id, stream, tx))
}

async fn stream_lines<R>(
    reader: R,
    session_id: SessionId,
    exec_id: ExecId,
    stream: ShellStreamKind,
    tx: mpsc::UnboundedSender<StateEvent>,
) where
    R: AsyncRead + Unpin,
{
    let mut buf_reader = BufReader::new(reader);
    let mut line_bytes = Vec::new();
    loop {
        line_bytes.clear();
        match buf_reader.read_until(b'\n', &mut line_bytes).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                    line_bytes.pop();
                }
                let line = String::from_utf8_lossy(&line_bytes).into_owned();
                let _ = tx.send(StateEvent::LocalExec(LocalExecEvent::InlineOutput {
                    session_id: session_id.clone(),
                    exec_id,
                    stream,
                    line,
                }));
            }
        }
    }
}

pub(super) fn shell_command(
    command: &str,
    cwd: &Path,
    capture_directory: bool,
    shell: &Shell,
) -> Command {
    let mut child = Command::new(shell.program());
    child.args(shell.flags(capture_directory));
    #[cfg(windows)]
    if matches!(shell, Shell::Cmd) && capture_directory {
        child.raw_arg(format!("\"{command}\""));
    } else {
        child.arg(command);
    }
    #[cfg(not(windows))]
    child.arg(command);
    child.current_dir(cwd);
    #[cfg(unix)]
    if cwd.is_absolute() {
        child.env("PWD", cwd);
    }
    child
}

fn build_command_wrap(command: &str, cwd: &Path, shell: &Shell) -> CommandWrap {
    let mut child = shell_command(command, cwd, true, shell);
    child
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut wrap = CommandWrap::from(child);
    #[cfg(windows)]
    wrap.wrap(process_wrap::tokio::JobObject);
    #[cfg(unix)]
    wrap.wrap(process_wrap::tokio::ProcessGroup::leader());
    wrap.wrap(KillOnDrop);
    wrap
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn foreground_command_captures_both_streams_before_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut output) = mpsc::unbounded_channel();
        let session_id = SessionId::new("foreground-test")?;
        let exec_id = ExecId::next();
        let exit = run_in_terminal(
            InlineShellSpec {
                session_id: session_id.clone(),
                exec_id,
                command: "printf 'regular output\\n'; printf 'error output' >&2".to_owned(),
                cwd: std::env::current_dir()?,
            },
            tx,
            TerminalCommandMode::Foreground,
        )
        .await;
        assert!(matches!(
            exit,
            LocalExecEvent::InlineExited {
                exit_code: Some(0),
                cancelled: false,
                ..
            }
        ));

        let mut lines = Vec::new();
        while let Ok(event) = output.try_recv() {
            if let StateEvent::LocalExec(LocalExecEvent::InlineOutput {
                session_id: owner,
                exec_id: id,
                stream,
                line,
            }) = event
            {
                assert_eq!((owner, id), (session_id.clone(), exec_id));
                lines.push((stream, line));
            }
        }
        assert_eq!(lines.len(), 2);
        assert!(lines.contains(&(ShellStreamKind::Stdout, "regular output".to_owned())));
        assert!(lines.contains(&(ShellStreamKind::Stderr, "error output".to_owned())));
        Ok(())
    }
}
