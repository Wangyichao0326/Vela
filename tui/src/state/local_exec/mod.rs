//! Local process execution for inline `!cmd` commands.

mod change_directory;
pub(super) mod completion;
pub mod inline_shell;
mod pty;
mod shell;
pub(super) mod terminal_command;

use std::collections::HashMap;

use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::state::events::{ExecId, StateEvent};

use inline_shell::{InlineShellSpec, spawn_inline_task};

/// Applies the inline terminal's text decoding to captured shell tool output.
pub(super) fn plain_shell_output(output: String) -> String {
    if !output.contains('\x1b') {
        return output;
    }
    let mut tracker = pty::AnsiLineTracker::default();
    let mut lines = tracker.push_bytes(output.as_bytes());
    lines.extend(tracker.finish());
    lines.join("\n")
}

/// Error raised by local process execution.
#[derive(Debug, Error)]
pub enum LocalExecError {
    /// Underlying process spawn or IO failure.
    #[error("local process execution failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Handle for a running inline `!cmd` subprocess managed by [`LocalExecManager`].
#[derive(Debug)]
pub struct InlineShellHandle {
    /// Execution identifier.
    pub exec_id: ExecId,
    /// Cooperative cancellation token triggered on `Ctrl+C` / `Esc` / shutdown.
    pub cancellation: CancellationToken,
    /// Optional channel for writing raw bytes to the running child's PTY stdin.
    pub stdin_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
}

/// Registry of active inline `!cmd` subprocesses (`state::local_exec` facade).
#[derive(Debug, Default)]
pub struct LocalExecManager {
    active_inline: HashMap<ExecId, InlineShellHandle>,
}

impl LocalExecManager {
    /// Creates an empty [`LocalExecManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an active inline shell handle.
    pub fn register_inline(&mut self, handle: InlineShellHandle) {
        self.active_inline.insert(handle.exec_id, handle);
    }

    /// Spawns a non-timed-out inline `!cmd` subprocess and tracks its cancellation and stdin handles.
    pub fn spawn_inline(&mut self, spec: InlineShellSpec, tx: mpsc::UnboundedSender<StateEvent>) {
        let cancellation = CancellationToken::new();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        self.register_inline(InlineShellHandle {
            exec_id: spec.exec_id,
            cancellation: cancellation.clone(),
            stdin_tx: Some(stdin_tx),
        });
        let _task = spawn_inline_task(spec, cancellation, stdin_rx, tx);
    }

    /// Writes `bytes` to an active inline shell's PTY stdin channel, returning `true` if owned.
    #[must_use]
    pub fn send_stdin(&self, exec_id: ExecId, bytes: Vec<u8>) -> bool {
        self.active_inline
            .get(&exec_id)
            .and_then(|handle| handle.stdin_tx.as_ref())
            .is_some_and(|tx| tx.send(bytes).is_ok())
    }

    /// Triggers cancellation for a specific `exec_id`, returning `true` if found.
    pub fn cancel_inline(&mut self, exec_id: ExecId) -> bool {
        if let Some(handle) = self.active_inline.get(&exec_id) {
            handle.cancellation.cancel();
            return true;
        }
        false
    }

    /// Removes a completed inline handle and returns it.
    pub fn remove_inline(&mut self, exec_id: ExecId) -> Option<InlineShellHandle> {
        self.active_inline.remove(&exec_id)
    }

    /// Cancels all active inline `!cmd` processes during graceful shutdown.
    pub fn cancel_all(&self) {
        for handle in self.active_inline.values() {
            handle.cancellation.cancel();
        }
    }

    /// Returns the count of currently running inline `!cmd` subprocesses.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active_inline.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::events::LocalExecEvent;
    use crate::state::store::ShellStreamKind;
    use tokio::time::{Duration, timeout};
    use vela_protocol::SessionId;

    #[tokio::test]
    async fn inline_shell_streams_output_and_exits() {
        let Ok(session_id) = SessionId::new("sess-exec") else {
            return;
        };
        let Ok(cwd) = std::env::current_dir() else {
            return;
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut manager = LocalExecManager::new();
        let exec_id = ExecId::next();
        manager.spawn_inline(
            InlineShellSpec {
                session_id,
                exec_id,
                command: "echo hello-vela".to_owned(),
                cwd,
            },
            tx,
        );
        assert_eq!(manager.active_count(), 1);

        let mut saw_output = false;
        let mut exited_code = None;
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                if let StateEvent::LocalExec(local) = ev {
                    match local {
                        LocalExecEvent::InlineOutput {
                            stream: ShellStreamKind::Stdout,
                            line,
                            ..
                        } if line.contains("hello-vela") => saw_output = true,
                        LocalExecEvent::InlineExited {
                            exit_code,
                            cancelled,
                            ..
                        } => {
                            assert!(!cancelled);
                            exited_code = exit_code;
                            break;
                        }
                        LocalExecEvent::InlineSpawnFailed { .. } => break,
                        _ => {}
                    }
                }
            }
        })
        .await;

        assert!(saw_output);
        assert_eq!(exited_code, Some(0));
        let _ = manager.remove_inline(exec_id);
        assert_eq!(manager.active_count(), 0);
    }

    #[tokio::test]
    async fn inline_shell_can_be_cancelled_via_manager() {
        let Ok(session_id) = SessionId::new("sess-cancel") else {
            return;
        };
        let Ok(cwd) = std::env::current_dir() else {
            return;
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut manager = LocalExecManager::new();
        let exec_id = ExecId::next();
        #[cfg(windows)]
        let command = "ping -n 10 127.0.0.1".to_owned();
        #[cfg(not(windows))]
        let command = "sleep 10".to_owned();

        manager.spawn_inline(
            InlineShellSpec {
                session_id,
                exec_id,
                command,
                cwd,
            },
            tx,
        );
        assert!(manager.cancel_inline(exec_id));

        let mut was_cancelled = false;
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                if let StateEvent::LocalExec(LocalExecEvent::InlineExited { cancelled, .. }) = ev {
                    was_cancelled = cancelled;
                    break;
                }
            }
        })
        .await;

        assert!(was_cancelled);
    }

    #[tokio::test]
    async fn pty_inline_shell_emits_partial_prompt_and_accepts_stdin() {
        let Ok(session_id) = SessionId::new("sess-pty") else {
            return;
        };
        let Ok(cwd) = std::env::current_dir() else {
            return;
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut manager = LocalExecManager::new();
        let exec_id = ExecId::next();
        #[cfg(unix)]
        let (command, expected) = (
            "printf 'Continue? [Y/n] '; read ans; echo \"GOT:$ans\"",
            "GOT:y",
        );
        #[cfg(windows)]
        let (command, expected) = match shell::Shell::detect() {
            shell::Shell::PowerShell(_) => (
                "[Console]::Write('Continue? [Y/n] '); \
                 $answer = [Console]::ReadLine(); [Console]::WriteLine('GOT:' + $answer)",
                "GOT:y",
            ),
            shell::Shell::Cmd => ("set /p ans=Continue? [Y/n] & set ans", "ans=y"),
        };
        manager.spawn_inline(
            InlineShellSpec {
                session_id,
                exec_id,
                command: command.to_owned(),
                cwd,
            },
            tx,
        );

        let mut saw_partial = false;
        let mut saw_got = false;
        let mut exited_code = None;
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                if let StateEvent::LocalExec(local) = ev {
                    match local {
                        LocalExecEvent::InlinePartialOutput {
                            line,
                            awaiting_input,
                            ..
                        } if awaiting_input && line.contains("Continue? [Y/n]") => {
                            saw_partial = true;
                            assert!(manager.send_stdin(exec_id, b"y\r".to_vec()));
                        }
                        LocalExecEvent::InlineOutput { line, .. } if line.contains(expected) => {
                            saw_got = true;
                        }
                        LocalExecEvent::InlineExited { exit_code, .. } => {
                            exited_code = exit_code;
                            break;
                        }
                        LocalExecEvent::InlineSpawnFailed { .. } => break,
                        _ => {}
                    }
                }
            }
        })
        .await;

        assert!(
            saw_partial,
            "PTY should emit partial prompt without newline"
        );
        assert!(
            saw_got,
            "PTY child should receive stdin and print {expected}"
        );
        assert_eq!(exited_code, Some(0));
    }
}
