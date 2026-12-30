//! Single-threaded `tokio::select!` coordinator uniting `input`, `state`, `ui`, and timers.

use std::collections::VecDeque;
use std::time::Instant;

use tracing::{debug, info, warn};

use crate::contracts::{HitMap, InputEvent, SystemEvent};
use crate::input::InputEngine;
use crate::state::store::SceneState;
use crate::state::{
    AppCommand, InlineShellSpec, LocalExecEvent, StateEngine, StateEvent, TerminalCommandMode,
    TimerEvent, TimerKind, run_in_terminal,
};
use crate::ui::UiEngine;

use super::AppError;
use super::terminal::TerminalGuard;

#[cfg(unix)]
mod askpass;
mod clipboard;
mod paste;

/// Active one-shot deadline slots requested by `StateEngine`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TimerDeadlines {
    /// Deadline for expiring the top-left toast notification.
    pub toast_expire: Option<Instant>,
    /// Deadline for completing `SceneState::Transitioning`.
    pub welcome_transition: Option<Instant>,
}

impl TimerDeadlines {
    /// Schedules or replaces the deadline for `kind`.
    pub fn schedule(&mut self, kind: TimerKind, at: Instant) {
        match kind {
            TimerKind::ToastExpire => self.toast_expire = Some(at),
            TimerKind::WelcomeTransitionFinish => self.welcome_transition = Some(at),
        }
    }

    /// Clears the deadline for `kind`.
    pub fn clear(&mut self, kind: TimerKind) {
        match kind {
            TimerKind::ToastExpire => self.toast_expire = None,
            TimerKind::WelcomeTransitionFinish => self.welcome_transition = None,
        }
    }

    /// Returns `true` when at least one timer is pending.
    #[must_use]
    pub const fn has_any(&self) -> bool {
        self.toast_expire.is_some() || self.welcome_transition.is_some()
    }

    /// Returns the earliest pending `(TimerKind, Instant)` deadline.
    #[must_use]
    pub fn next_deadline(&self) -> Option<(TimerKind, Instant)> {
        match (self.toast_expire, self.welcome_transition) {
            (Some(t), Some(w)) => {
                if t <= w {
                    Some((TimerKind::ToastExpire, t))
                } else {
                    Some((TimerKind::WelcomeTransitionFinish, w))
                }
            }
            (Some(t), None) => Some((TimerKind::ToastExpire, t)),
            (None, Some(w)) => Some((TimerKind::WelcomeTransitionFinish, w)),
            (None, None) => None,
        }
    }
}

/// Thin runtime loop coordinating `InputEngine`, `StateEngine`, and `UiEngine`.
pub struct AppRunner {
    input: InputEngine,
    state: StateEngine,
    ui: UiEngine,
    last_hit_map: HitMap,
    deadlines: TimerDeadlines,
    startup_cmds: Vec<AppCommand>,
    clipboard: clipboard::ClipboardService,
    next_drag_scroll: Instant,
    should_quit: bool,
}

impl AppRunner {
    /// Creates a new [`AppRunner`] with startup commands emitted by `StateEngine::boot`.
    #[must_use]
    pub fn new(
        input: InputEngine,
        state: StateEngine,
        ui: UiEngine,
        startup_cmds: Vec<AppCommand>,
    ) -> Self {
        Self {
            input,
            state,
            ui,
            last_hit_map: HitMap::new(),
            deadlines: TimerDeadlines::default(),
            startup_cmds,
            clipboard: clipboard::ClipboardService::default(),
            next_drag_scroll: Instant::now(),
            should_quit: false,
        }
    }

    /// Runs the `tokio::select!` loop until quit or OS shutdown signal, then cleans up subsystems.
    ///
    /// # Errors
    /// Returns [`AppError`] on unrecoverable terminal IO, input stream, or core bridge failures.
    pub async fn run(mut self, term: &mut TerminalGuard) -> Result<(), AppError> {
        let res = self
            .run_loop(term)
            .await
            .map_err(|error| error.localized(self.state.store().config.language()));
        info!("app main loop exiting, shutting down input/ui/state");
        let _ = self.input.suspend();
        self.ui.suspend();
        self.state.shutdown();
        res
    }

    async fn run_loop(&mut self, term: &mut TerminalGuard) -> Result<(), AppError> {
        let initial_cmds = std::mem::take(&mut self.startup_cmds);
        self.apply_commands(initial_cmds, term).await?;
        self.sync_initial_viewport(term)?;
        self.draw_once(term)?;

        while !self.should_quit {
            self.step_select(term).await?;
        }
        Ok(())
    }

    async fn step_select(&mut self, term: &mut TerminalGuard) -> Result<(), AppError> {
        let next_timer = self.deadlines.next_deadline();
        let composing = self
            .state
            .input_context(&self.last_hit_map)
            .accepts_composer_paste();

        tokio::select! {
            raw_res = self.input.next_raw_in(composing) => {
                self.on_raw_input(raw_res?, term).await?;
            }
            maybe_ev = self.state.next_event() => {
                self.on_state_event(maybe_ev, term).await?;
            }
            () = self.ui.next_tick() => {
                self.scroll_selection(term)?;
                self.draw_once(term)?;
            }
            () = wait_deadline(next_timer), if next_timer.is_some() => {
                if let Some((kind, _)) = next_timer {
                    self.on_timer_fired(kind, term).await?;
                }
            }
            () = wait_shutdown_signal() => {
                info!("received OS shutdown signal");
                self.should_quit = true;
            }
        }
        Ok(())
    }

    async fn on_raw_input(
        &mut self,
        raw: Option<crate::input::RawInput>,
        term: &mut TerminalGuard,
    ) -> Result<(), AppError> {
        let Some(raw) = raw else {
            debug!("input stream closed (EOF); requesting graceful quit");
            self.should_quit = true;
            return Ok(());
        };
        let event = {
            let ctx = self.state.input_context(&self.last_hit_map);
            self.input.translate(raw, &ctx)
        };
        if let Some(ev) = event {
            let cmds = self.state.dispatch(StateEvent::Input(ev))?;
            self.apply_commands(cmds, term).await?;
        }
        Ok(())
    }

    async fn on_state_event(
        &mut self,
        maybe_ev: Option<StateEvent>,
        term: &mut TerminalGuard,
    ) -> Result<(), AppError> {
        let Some(ev) = maybe_ev else {
            warn!("state inbound event stream closed unexpectedly");
            self.should_quit = true;
            return Ok(());
        };
        let cmds = self.state.dispatch(ev)?;
        self.apply_commands(cmds, term).await
    }

    async fn on_timer_fired(
        &mut self,
        kind: TimerKind,
        term: &mut TerminalGuard,
    ) -> Result<(), AppError> {
        self.deadlines.clear(kind);
        let now = Instant::now();
        let ev = match kind {
            TimerKind::ToastExpire => StateEvent::Timer(TimerEvent::ToastExpired { now }),
            TimerKind::WelcomeTransitionFinish => {
                StateEvent::Timer(TimerEvent::WelcomeTransitionFinished)
            }
        };
        let cmds = self.state.dispatch_at(ev, now)?;
        self.apply_commands(cmds, term).await
    }

    async fn apply_commands(
        &mut self,
        cmds: Vec<AppCommand>,
        term: &mut TerminalGuard,
    ) -> Result<(), AppError> {
        let mut pending = VecDeque::from(cmds);
        while let Some(cmd) = pending.pop_front() {
            match cmd {
                AppCommand::ReadClipboard => {
                    pending.extend(self.paste_clipboard().await?);
                }
                AppCommand::CopyText { text, dismiss } => {
                    let backend = self.state.store().config.tui_config.input.clipboard_backend;
                    let result = self.clipboard.copy(&text, backend);
                    if dismiss && result != crate::state::ClipboardResult::Failed {
                        pending.extend(self.state.dispatch(StateEvent::Input(
                            InputEvent::Selection(
                                crate::contracts::selection::SelectionEvent::Clear,
                            ),
                        ))?);
                    }
                    pending.extend(self.state.dispatch(StateEvent::Clipboard(result))?);
                }
                AppCommand::ApplyInputConfig(cfg) => {
                    let diags = self.input.apply_config(*cfg)?;
                    for diag in diags {
                        warn!(?diag, "keymap diagnostic");
                    }
                }
                AppCommand::UpdateRenderFps(fps) => self.ui.set_fps(fps),
                AppCommand::RedrawScreen => self.ui.request_full_redraw(),
                AppCommand::ScheduleTimer { kind, at } => self.deadlines.schedule(kind, at),
                AppCommand::RunInlineWithTerminal(spec) => {
                    let event = self.run_inline_with_terminal(term, spec).await?;
                    let follow = self.state.dispatch(StateEvent::LocalExec(event))?;
                    for cmd in follow.into_iter().rev() {
                        pending.push_front(cmd);
                    }
                }
                AppCommand::SendShellStdin { .. } | AppCommand::KillInlineShell { .. } => {}
                AppCommand::Quit => {
                    self.should_quit = true;
                }
            }
        }
        Ok(())
    }

    async fn run_inline_with_terminal(
        &mut self,
        term: &mut TerminalGuard,
        spec: InlineShellSpec,
    ) -> Result<LocalExecEvent, AppError> {
        #[cfg(unix)]
        if let Some(command) = crate::state::askpass_command(&spec.command) {
            return self
                .run_inline_with_askpass(term, InlineShellSpec { command, ..spec })
                .await;
        }

        // Ctrl+C reaches the child through the foreground process group.
        #[cfg(unix)]
        let _interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

        self.draw_once(term)?;
        self.input.suspend()?;
        if let Err(error) = term.suspend_for_inline_prompt() {
            let _ = self.input.resume();
            return Err(error.into());
        }

        let result = self.stream_terminal_command(term, spec).await;
        let terminal_result = term.resume();
        let input_result = self.input.resume();
        self.ui.resume();
        terminal_result?;
        input_result?;
        self.sync_initial_viewport(term)?;
        result
    }

    async fn stream_terminal_command(
        &mut self,
        term: &mut TerminalGuard,
        spec: InlineShellSpec,
    ) -> Result<LocalExecEvent, AppError> {
        let (tx, mut output) = tokio::sync::mpsc::unbounded_channel();
        let command = run_in_terminal(spec, tx, TerminalCommandMode::Foreground);
        tokio::pin!(command);
        let mut batch = Vec::new();
        loop {
            tokio::select! {
                event = &mut command => {
                    while let Ok(line) = output.try_recv() {
                        self.state.dispatch(line)?;
                    }
                    return Ok(event);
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

    fn sync_initial_viewport(&mut self, term: &mut TerminalGuard) -> Result<(), AppError> {
        let size = term.terminal_mut().size()?;
        let _ =
            self.state
                .dispatch(StateEvent::Input(InputEvent::System(SystemEvent::Resize {
                    cols: size.width,
                    rows: size.height,
                })))?;
        Ok(())
    }

    fn scroll_selection(&mut self, term: &mut TerminalGuard) -> Result<(), AppError> {
        let now = Instant::now();
        if now < self.next_drag_scroll {
            return Ok(());
        }
        let Some((x, y, delta)) = self
            .state
            .store()
            .ui_view
            .selection
            .as_ref()
            .and_then(|selection| selection.scroll(&self.last_hit_map.text))
        else {
            return Ok(());
        };
        self.next_drag_scroll = now + std::time::Duration::from_millis(65);
        let revision = self.state.store().revision();
        let _ = self.state.dispatch(StateEvent::Input(InputEvent::Timeline(
            crate::contracts::TimelineEvent::ScrollLines(delta),
        )))?;
        if revision != self.state.store().revision() {
            self.draw_once(term)?;
            let ctx = self.state.input_context(&self.last_hit_map);
            if let Some(event @ InputEvent::Selection(_)) = self
                .input
                .translate(crate::input::RawInput::mouse_left_drag(x, y), &ctx)
            {
                let _ = self.state.dispatch(StateEvent::Input(event))?;
            }
        }
        Ok(())
    }

    fn draw_once(&mut self, term: &mut TerminalGuard) -> Result<(), AppError> {
        let now = Instant::now();
        if !self.ui.needs_redraw(self.state.store(), now) {
            return Ok(());
        }
        let ui = &mut self.ui;
        let store = self.state.store();
        let ctx = store.to_input_context(&self.last_hit_map);
        ui.set_clear_key(self.input.clear_binding(&ctx));
        let rendered = if matches!(store.ui_view.scene, SceneState::Welcome) {
            // Avoid DEC 2026 synchronized update toggles during 60Hz welcome animation so terminal
            // IME pre-edit overlays do not flicker; SoftCursorBackend flushes each frame atomically.
            ui.render_at(term.terminal_mut(), store, now)?
        } else {
            term.draw_synchronized(|terminal| ui.render_at(terminal, store, now))?
        };
        if let Some(hit_map) = rendered {
            self.state.update_scroll_extents(hit_map.scroll_extents());
            self.last_hit_map = hit_map;
        }
        Ok(())
    }
}

async fn wait_deadline(next: Option<(TimerKind, Instant)>) {
    match next {
        Some((_, at)) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending::<()>().await,
    }
}

pub(super) async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
