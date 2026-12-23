//! Cross-platform PTY subprocess runner with ANSI-safe streaming and partial-prompt detection.

#[cfg(windows)]
mod conpty;

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::state::events::{LocalExecEvent, StateEvent};
use crate::state::store::ShellStreamKind;

use super::inline_shell::InlineShellSpec;
use super::shell::Shell;

const PTY_PARTIAL_FLUSH_MS: u64 = 65;
const PTY_READ_BUF_BYTES: usize = 4096;
const PTY_DRAIN_AFTER_EXIT_MS: u64 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum AnsiState {
    #[default]
    Normal,
    Escape,
    Csi,
    Osc,
    OscEsc,
}

/// Incremental UTF-8 byte decoder stripping ANSI/control escapes and tracking partial lines.
#[derive(Debug, Default)]
pub(crate) struct AnsiLineTracker {
    state: AnsiState,
    pending_utf8: Vec<u8>,
    current_line: String,
    saw_cr: bool,
}

impl AnsiLineTracker {
    /// Feeds raw PTY output bytes and returns any newly completed lines.
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut combined = Vec::with_capacity(self.pending_utf8.len() + bytes.len());
        combined.extend_from_slice(&self.pending_utf8);
        combined.extend_from_slice(bytes);
        self.pending_utf8.clear();

        let mut completed = Vec::new();
        let mut cursor = 0;
        while cursor < combined.len() {
            match std::str::from_utf8(&combined[cursor..]) {
                Ok(valid) => {
                    self.feed_str(valid, &mut completed);
                    cursor = combined.len();
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) =
                            std::str::from_utf8(&combined[cursor..cursor + valid_up_to])
                        {
                            self.feed_str(valid, &mut completed);
                        }
                        cursor += valid_up_to;
                    }
                    if let Some(bad_len) = err.error_len() {
                        self.feed_char('\u{FFFD}', &mut completed);
                        cursor += bad_len;
                    } else {
                        self.pending_utf8.extend_from_slice(&combined[cursor..]);
                        break;
                    }
                }
            }
        }
        completed
    }

    /// Returns the current unterminated line if non-empty (e.g. `[Y/n] ` prompt).
    #[must_use]
    pub(crate) fn pending_partial(&self) -> Option<&str> {
        (!self.current_line.is_empty()).then_some(self.current_line.as_str())
    }

    /// Flushes any remaining UTF-8 and unterminated text when the PTY reaches EOF.
    pub(crate) fn finish(&mut self) -> Option<String> {
        if !self.pending_utf8.is_empty() {
            let tail = String::from_utf8_lossy(&self.pending_utf8).into_owned();
            self.pending_utf8.clear();
            let mut unused = Vec::new();
            self.feed_str(&tail, &mut unused);
        }
        self.saw_cr = false;
        if self.current_line.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.current_line))
        }
    }

    fn feed_str(&mut self, text: &str, completed: &mut Vec<String>) {
        for ch in text.chars() {
            self.feed_char(ch, completed);
        }
    }

    fn feed_char(&mut self, ch: char, completed: &mut Vec<String>) {
        match self.state {
            AnsiState::Normal => self.feed_normal(ch, completed),
            AnsiState::Escape => match ch {
                '[' => self.state = AnsiState::Csi,
                ']' => self.state = AnsiState::Osc,
                _ => self.state = AnsiState::Normal,
            },
            AnsiState::Csi => {
                if ('@'..='~').contains(&ch) {
                    self.state = AnsiState::Normal;
                }
            }
            AnsiState::Osc => match ch {
                '\x07' => self.state = AnsiState::Normal,
                '\x1b' => self.state = AnsiState::OscEsc,
                _ => {}
            },
            AnsiState::OscEsc => {
                self.state = if ch == '\\' {
                    AnsiState::Normal
                } else {
                    AnsiState::Osc
                };
            }
        }
    }

    fn feed_normal(&mut self, ch: char, completed: &mut Vec<String>) {
        match ch {
            '\x1b' => self.state = AnsiState::Escape,
            '\n' => {
                self.saw_cr = false;
                completed.push(std::mem::take(&mut self.current_line));
            }
            '\r' => self.saw_cr = true,
            '\x08' => {
                self.saw_cr = false;
                let _ = self.current_line.pop();
            }
            '\t' => {
                if self.saw_cr {
                    self.current_line.clear();
                    self.saw_cr = false;
                }
                self.current_line.push_str("    ");
            }
            ch if ch.is_control() => {}
            ch => {
                if self.saw_cr {
                    self.current_line.clear();
                    self.saw_cr = false;
                }
                self.current_line.push(ch);
            }
        }
    }
}

pub(crate) struct PtyRunCtx<'a> {
    pub spec: &'a InlineShellSpec,
    pub extra_env: &'a [(&'a str, &'a Path)],
    pub tx: mpsc::UnboundedSender<StateEvent>,
    pub stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pub cancellation: CancellationToken,
}

/// Runs an inline shell command inside a real PTY with async stdin forwarding and output streaming.
pub(super) async fn run_pty_shell(
    ctx: PtyRunCtx<'_>,
    shell: &Shell,
) -> Result<(Option<i32>, bool), String> {
    if ctx.cancellation.is_cancelled() {
        return Ok((None, true));
    }

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| err.to_string())?;

    let cmd = build_pty_command(ctx.spec, ctx.extra_env, shell);
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|err| err.to_string())?;
    drop(pair.slave);

    let mut killer = child.clone_killer();
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|err| err.to_string())?;
    let mut writer = pair.master.take_writer().map_err(|err| err.to_string())?;
    let master = pair.master;

    #[cfg(windows)]
    let (cursor_query_tx, cursor_query_rx) = oneshot::channel();
    let chunk_rx = spawn_pty_reader(
        reader,
        #[cfg(windows)]
        cursor_query_tx,
    );

    let mut stdin_rx = ctx.stdin_rx;
    let writer_cancel = ctx.cancellation.clone();
    let _writer_task = tokio::task::spawn_blocking(move || {
        let _keep_master = master;
        // ConPTY needs the startup reply even if the command was already cancelled.
        #[cfg(windows)]
        if cursor_query_rx.blocking_recv().is_ok()
            && writer.write_all(conpty::CURSOR_POSITION_REPLY).is_err()
        {
            return;
        }
        while let Some(bytes) = stdin_rx.blocking_recv() {
            if writer_cancel.is_cancelled() {
                break;
            }
            if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                break;
            }
        }
    });

    let (exit_tx, exit_rx) = oneshot::channel::<Option<i32>>();
    let _wait_task = tokio::task::spawn_blocking(move || {
        let code = child
            .wait()
            .ok()
            .and_then(|status| i32::try_from(status.exit_code()).ok());
        let _ = exit_tx.send(code);
    });

    drive_pty_io(PtyIoChannels {
        spec: ctx.spec,
        tx: &ctx.tx,
        cancellation: &ctx.cancellation,
        killer: &mut *killer,
        chunk_rx,
        exit_rx,
    })
    .await
}

fn spawn_pty_reader(
    mut reader: Box<dyn Read + Send>,
    #[cfg(windows)] cursor_query_tx: oneshot::Sender<()>,
) -> mpsc::UnboundedReceiver<Vec<u8>> {
    let (chunk_tx, chunk_rx) = mpsc::unbounded_channel();
    let _reader_task = tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        {
            let initial_output = conpty::read_startup_output(&mut *reader, cursor_query_tx);
            if !initial_output.is_empty() && chunk_tx.send(initial_output).is_err() {
                return;
            }
        }
        let mut buf = [0_u8; PTY_READ_BUF_BYTES];
        while let Ok(read) = reader.read(&mut buf) {
            if read == 0 || chunk_tx.send(buf[..read].to_vec()).is_err() {
                break;
            }
        }
    });
    chunk_rx
}

struct PtyIoChannels<'a> {
    spec: &'a InlineShellSpec,
    tx: &'a mpsc::UnboundedSender<StateEvent>,
    cancellation: &'a CancellationToken,
    killer: &'a mut dyn portable_pty::ChildKiller,
    chunk_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    exit_rx: oneshot::Receiver<Option<i32>>,
}

async fn drive_pty_io(mut io: PtyIoChannels<'_>) -> Result<(Option<i32>, bool), String> {
    let mut tracker = AnsiLineTracker::default();
    let mut dirty_partial = false;
    let mut cancelled = false;
    let mut exit_code = None;
    let mut child_done = false;
    let mut eof = false;

    while !(child_done && eof) {
        let wait_timeout = Duration::from_millis(PTY_PARTIAL_FLUSH_MS);
        tokio::select! {
            () = io.cancellation.cancelled(), if !cancelled => {
                cancelled = true;
                let _ = io.killer.kill();
                break;
            }
            res = &mut io.exit_rx, if !child_done => {
                exit_code = res.ok().flatten();
                child_done = true;
            }
            recv = tokio::time::timeout(wait_timeout, io.chunk_rx.recv()), if !eof => {
                match recv {
                    Ok(Some(bytes)) => {
                        emit_completed_lines(io.spec, io.tx, tracker.push_bytes(&bytes));
                        dirty_partial = tracker.pending_partial().is_some();
                    }
                    Ok(None) => eof = true,
                    Err(_) if dirty_partial => {
                        if let Some(partial) = tracker.pending_partial() {
                            emit_partial_prompt(io.spec, io.tx, partial.to_owned());
                        }
                        dirty_partial = false;
                    }
                    Err(_) if child_done => eof = true,
                    Err(_) => {}
                }
            }
        }
        if child_done && !eof {
            drain_briefly(&mut io.chunk_rx, &mut tracker, io.spec, io.tx).await;
            eof = true;
        }
    }

    if !cancelled && let Some(tail) = tracker.finish() {
        emit_completed_lines(io.spec, io.tx, vec![tail]);
    }
    Ok((if cancelled { None } else { exit_code }, cancelled))
}

async fn drain_briefly(
    chunk_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    tracker: &mut AnsiLineTracker,
    spec: &InlineShellSpec,
    tx: &mpsc::UnboundedSender<StateEvent>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(PTY_DRAIN_AFTER_EXIT_MS);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(25), chunk_rx.recv()).await {
            Ok(Some(bytes)) => emit_completed_lines(spec, tx, tracker.push_bytes(&bytes)),
            Ok(None) | Err(_) => break,
        }
    }
}

fn emit_completed_lines(
    spec: &InlineShellSpec,
    tx: &mpsc::UnboundedSender<StateEvent>,
    lines: Vec<String>,
) {
    for line in lines {
        let _ = tx.send(StateEvent::LocalExec(LocalExecEvent::InlineOutput {
            session_id: spec.session_id.clone(),
            exec_id: spec.exec_id,
            stream: ShellStreamKind::Stdout,
            line,
        }));
    }
}

fn emit_partial_prompt(
    spec: &InlineShellSpec,
    tx: &mpsc::UnboundedSender<StateEvent>,
    line: String,
) {
    let _ = tx.send(StateEvent::LocalExec(LocalExecEvent::InlinePartialOutput {
        session_id: spec.session_id.clone(),
        exec_id: spec.exec_id,
        stream: ShellStreamKind::Stdout,
        line,
        awaiting_input: true,
    }));
}

fn build_pty_command(
    spec: &InlineShellSpec,
    extra_env: &[(&str, &Path)],
    shell: &Shell,
) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(shell.program());
    cmd.args(shell.flags(false));
    cmd.arg(&spec.command);
    cmd.cwd(&spec.cwd);
    #[cfg(unix)]
    if spec.cwd.is_absolute() {
        cmd.env("PWD", &spec.cwd);
    }
    if std::env::var_os("TERM").is_none() {
        cmd.env("TERM", "xterm-256color");
    }
    for &(key, val) in extra_env {
        cmd.env(key, val);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_tracker_strips_escapes_handles_cr_overwrite_and_utf8_splits() {
        let mut tracker = AnsiLineTracker::default();
        // Split Chinese UTF-8 char '是' across two chunks + CSI color + \r progress overwrite.
        let sample = "是否继续？ [Y/n] ";
        let bytes = sample.as_bytes();
        let first = tracker.push_bytes(&bytes[..2]);
        assert_eq!(first.len(), 0);
        let second = tracker.push_bytes(&bytes[2..]);
        assert_eq!(second.len(), 0);
        assert_eq!(tracker.pending_partial(), Some("是否继续？ [Y/n] "));

        let lines = tracker.push_bytes(b"y\r\n\x1b[32mok\x1b[0m\r\n10%\r20%\r\n");
        assert_eq!(
            lines,
            vec![
                "是否继续？ [Y/n] y".to_owned(),
                "ok".to_owned(),
                "20%".to_owned(),
            ]
        );
        assert_eq!(tracker.pending_partial(), None);
    }
}
