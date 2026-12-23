//! Drives the composer authentication field while the sudo child streams output.

use tokio_util::sync::CancellationToken;

use crate::contracts::InputEvent;
use crate::input::PasswordInput;
use crate::state::{
    AppCommand, ExecId, InlineShellSpec, LocalExecEvent, StateEvent, TerminalCommandMode,
    run_in_terminal,
};

use super::super::sudo_prompt::{AskpassChannel, PasswordPrompt};
use super::{AppError, AppRunner, TerminalGuard};

impl AppRunner {
    pub(super) async fn run_inline_with_askpass(
        &mut self,
        term: &mut TerminalGuard,
        spec: InlineShellSpec,
    ) -> Result<LocalExecEvent, AppError> {
        let channel = match AskpassChannel::new() {
            Ok(channel) => channel,
            Err(error) => {
                return Ok(LocalExecEvent::InlineSpawnFailed {
                    session_id: spec.session_id,
                    exec_id: spec.exec_id,
                    error: error.to_string(),
                });
            }
        };
        let result = self.stream_askpass_command(term, spec, &channel).await;
        self.state.set_shell_password_prompt(None);
        result
    }

    async fn stream_askpass_command(
        &mut self,
        term: &mut TerminalGuard,
        spec: InlineShellSpec,
        channel: &AskpassChannel,
    ) -> Result<LocalExecEvent, AppError> {
        let exec_id = spec.exec_id;
        let (tx, mut output) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let command = run_in_terminal(
            spec,
            tx,
            TerminalCommandMode::Askpass {
                helper: channel.helper_path(),
                socket: channel.socket_path(),
                cancellation: cancellation.clone(),
                stdin_rx,
            },
        );
        tokio::pin!(command);
        let mut incoming = Box::pin(channel.next_prompt());
        let mut prompt: Option<PasswordPrompt> = None;
        let mut batch = Vec::new();
        loop {
            let composing = prompt.is_none()
                && self
                    .state
                    .input_context(&self.last_hit_map)
                    .accepts_composer_paste();
            tokio::select! {
                event = &mut command => {
                    while let Ok(line) = output.try_recv() {
                        self.state.dispatch(line)?;
                    }
                    return Ok(event);
                }
                req = &mut incoming, if prompt.is_none() && !cancellation.is_cancelled() => {
                    prompt = req.ok();
                    incoming.set(channel.next_prompt());
                    self.state.set_shell_password_prompt(prompt.as_ref().map(PasswordPrompt::view));
                }
                raw = self.input.next_raw_in(composing), if !cancellation.is_cancelled() => {
                    if let Some(raw) = raw? {
                        if prompt.is_some() {
                            if let Some(event) = raw.into_password_input() {
                                self.handle_password_input(event, &mut prompt, &cancellation).await?;
                            }
                        } else {
                            self.route_askpass_normal_input(raw, exec_id, &stdin_tx, &cancellation).await?;
                        }
                    } else {
                        cancellation.cancel();
                        self.should_quit = true;
                    }
                }
                count = output.recv_many(&mut batch, 128) => {
                    for line in batch.drain(..count) {
                        self.state.dispatch(line)?;
                    }
                }
                () = self.ui.next_tick() => self.draw_once(term)?,
            }
        }
    }

    async fn route_askpass_normal_input(
        &mut self,
        raw: crate::input::RawInput,
        exec_id: ExecId,
        stdin_tx: &tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        cancellation: &CancellationToken,
    ) -> Result<(), AppError> {
        let event = {
            let ctx = self.state.input_context(&self.last_hit_map);
            self.input.translate(raw, &ctx)
        };
        let Some(ev) = event else {
            return Ok(());
        };
        let mut pending =
            std::collections::VecDeque::from(self.state.dispatch(StateEvent::Input(ev))?);
        while let Some(cmd) = pending.pop_front() {
            match cmd {
                AppCommand::ReadClipboard => pending.extend(self.paste_clipboard().await?),
                AppCommand::SendShellStdin { exec_id: id, bytes } if id == exec_id => {
                    let _ = stdin_tx.send(bytes);
                }
                AppCommand::KillInlineShell { exec_id: id } if id == exec_id => {
                    cancellation.cancel();
                }
                AppCommand::ScheduleTimer { kind, at } => self.deadlines.schedule(kind, at),
                AppCommand::Quit => {
                    cancellation.cancel();
                    self.should_quit = true;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn handle_password_input(
        &mut self,
        event: PasswordInput,
        prompt: &mut Option<PasswordPrompt>,
        cancellation: &CancellationToken,
    ) -> Result<(), AppError> {
        match event {
            PasswordInput::System(event) => {
                self.state
                    .dispatch(StateEvent::Input(InputEvent::System(event)))?;
            }
            PasswordInput::Cancel => {
                *prompt = None;
                cancellation.cancel();
            }
            PasswordInput::Submit => {
                if let Some(prompt) = prompt.take() {
                    let _ = prompt.submit().await;
                }
            }
            event => {
                if let Some(prompt) = prompt.as_mut() {
                    match event {
                        PasswordInput::Insert(ch) => prompt.insert(ch),
                        PasswordInput::Paste(text) => {
                            for ch in text.chars().take_while(|ch| !matches!(ch, '\r' | '\n')) {
                                prompt.insert(ch);
                            }
                        }
                        PasswordInput::Backspace => prompt.backspace(),
                        PasswordInput::Clear => prompt.clear(),
                        _ => {}
                    }
                }
            }
        }
        self.state
            .set_shell_password_prompt(prompt.as_ref().map(PasswordPrompt::view));
        Ok(())
    }
}
