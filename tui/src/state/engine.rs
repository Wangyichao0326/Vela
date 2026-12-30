//! Online runtime facade (`StateEngine`) encapsulating store, reducer, and async executors.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use thiserror::Error;
use tokio::sync::mpsc;
use vela_core::VelaCore;

use crate::config::{TuiConfig, UiLanguage};
use crate::contracts::selection::PathLink;
use crate::contracts::{HitMap, InputContext, ScrollExtents};

use super::config_sync::ConfigSyncManager;
use super::core_client::{CoreClientBridge, CoreClientError};
use super::effect::{AppCommand, StateEffect};
use super::events::{ConfigSyncEvent, LocalExecEvent, StateEvent, TuiConfigLoadOutcome};
use super::handler::{StateHandler, reconcile_scroll_extents};
use super::local_exec::LocalExecManager;
use super::local_exec::inline_shell::InlineShellSpec;
use super::local_exec::terminal_command::needs_terminal;
use super::oauth::OAuthManager;
use super::store::{AppStore, ResumeTarget};

/// Top-level error raised by [`StateEngine`] initialization or dispatch.
#[derive(Debug, Error)]
pub enum StateError {
    /// Error interacting with `vela-core` transport or client channel.
    #[error("state core bridge failed: {0}")]
    Core(#[from] CoreClientError),
}

/// Online coordinator owned by the `app` main loop.
///
/// Wraps [`AppStore`], [`StateHandler`], [`CoreClientBridge`], [`LocalExecManager`], and
/// [`ConfigSyncManager`], draining internal side effects automatically and returning only
/// [`AppCommand`]s relevant to the outer terminal/event loop.
#[derive(Debug)]
pub struct StateEngine {
    store: AppStore,
    // A slow lookup must not take over Enter after the user has resumed typing.
    input_id: u64,
    handler: StateHandler,
    scroll_extents: ScrollExtents,
    core_client: CoreClientBridge,
    local_exec: LocalExecManager,
    oauth: OAuthManager,
    config_sync: ConfigSyncManager,
    async_tx: mpsc::UnboundedSender<StateEvent>,
    async_rx: mpsc::UnboundedReceiver<StateEvent>,
}

impl StateEngine {
    /// Initializes [`StateEngine`], loads `tui.toml`, and kicks off initial catalog refresh.
    ///
    /// Returns the ready [`StateEngine`] plus startup [`AppCommand`]s (e.g. `ApplyInputConfig`,
    /// `UpdateRenderFps`, or diagnostic toast timer).
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Core`] if opening the in-process `VelaClient` fails.
    pub fn boot(
        core: Arc<VelaCore>,
        explicit_config: Option<PathBuf>,
        working_directory: PathBuf,
    ) -> Result<(Self, Vec<AppCommand>), StateError> {
        let config_sync = ConfigSyncManager::new(explicit_config);
        let startup_cfg = config_sync.load_startup(Some(&working_directory));
        Self::boot_preloaded(
            core,
            working_directory,
            (config_sync, startup_cfg),
            None,
            None,
        )
    }

    pub(crate) fn boot_preloaded(
        core: Arc<VelaCore>,
        working_directory: PathBuf,
        (config_sync, startup_cfg): (ConfigSyncManager, TuiConfigLoadOutcome),
        language: Option<UiLanguage>,
        resume: Option<ResumeTarget>,
    ) -> Result<(Self, Vec<AppCommand>), StateError> {
        let core_client = CoreClientBridge::connect(core)?;
        let (async_tx, async_rx) = mpsc::unbounded_channel();

        let mut engine = Self {
            store: AppStore::with_working_directory(TuiConfig::default(), working_directory),
            input_id: 0,
            handler: StateHandler::new(),
            scroll_extents: ScrollExtents::default(),
            core_client,
            local_exec: LocalExecManager::new(),
            oauth: OAuthManager::new(),
            config_sync,
            async_tx,
            async_rx,
        };
        engine.store.config.language_override = language;
        engine.store.sessions.pending_resume = resume;

        let startup_cmds = engine.dispatch(StateEvent::ConfigSync(Box::new(
            ConfigSyncEvent::Loaded(startup_cfg),
        )))?;
        engine
            .core_client
            .watch_preset_changes(engine.async_tx.clone());
        engine
            .core_client
            .refresh_management(engine.async_tx.clone());

        Ok((engine, startup_cmds))
    }

    /// Returns a strictly read-only view of [`AppStore`] for `ui` rendering.
    #[must_use]
    pub const fn store(&self) -> &AppStore {
        &self.store
    }

    /// Applies bounds from the latest rendered frame and clamps stored scroll positions.
    pub fn update_scroll_extents(&mut self, extents: ScrollExtents) {
        self.scroll_extents = extents;
        reconcile_scroll_extents(&mut self.store, extents);
    }

    /// Projects current store state and the previous frame's [`HitMap`] for `input` routing.
    #[must_use]
    pub fn input_context<'a>(&self, hit_map: &'a HitMap) -> InputContext<'a> {
        self.store.to_input_context(hit_map)
    }

    /// Awaits the next inbound event from `vela-core`, `local_exec`, or `config_sync`.
    pub async fn next_event(&mut self) -> Option<StateEvent> {
        tokio::select! {
            core_ev = self.core_client.recv_event(), if !self.core_client.is_closed() => {
                match core_ev {
                    Some(ev) => Some(ev),
                    None => self.async_rx.recv().await,
                }
            }
            async_ev = self.async_rx.recv() => async_ev,
        }
    }

    /// Synchronously reduces `event`, executes internal state effects, and returns [`AppCommand`]s.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Core`] if dispatching a `vela-core` client request fails.
    pub fn dispatch(&mut self, event: StateEvent) -> Result<Vec<AppCommand>, StateError> {
        self.dispatch_at(event, Instant::now())
    }

    /// Deterministic dispatch entry point with explicit `now` timestamp injection.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Core`] if dispatching a `vela-core` client request fails.
    pub fn dispatch_at(
        &mut self,
        event: StateEvent,
        now: Instant,
    ) -> Result<Vec<AppCommand>, StateError> {
        match &event {
            StateEvent::PathChoices { input_id, .. } if *input_id != self.input_id => {
                return Ok(Vec::new());
            }
            StateEvent::Input(crate::contracts::InputEvent::System(_)) => {}
            StateEvent::Input(_) => self.input_id = self.input_id.wrapping_add(1),
            _ => {}
        }
        if let StateEvent::Management(super::events::ManagementEvent::ModelProbeFinished {
            id,
            ..
        }) = &event
        {
            self.core_client.forget_probe(*id);
        }
        match &event {
            StateEvent::Management(super::events::ManagementEvent::OAuthStarted {
                id,
                auth_url,
                ..
            }) => self.oauth.record_started(*id, auth_url.clone()),
            StateEvent::Management(super::events::ManagementEvent::OAuthDeviceCode {
                id,
                verification_uri,
                ..
            }) => self.oauth.record_started(*id, verification_uri.clone()),
            StateEvent::Management(super::events::ManagementEvent::OAuthFinished {
                id, ..
            }) => {
                self.oauth.remove(*id);
            }
            _ => {}
        }
        if let StateEvent::LocalExec(
            LocalExecEvent::InlineExited { exec_id, .. }
            | LocalExecEvent::InlineSpawnFailed { exec_id, .. },
        ) = &event
        {
            let _ = self.local_exec.remove_inline(*exec_id);
        }

        let effects = self.handler.handle_with_scroll_extents(
            &mut self.store,
            event,
            now,
            self.scroll_extents,
        );
        let cmds = self.execute_effects(effects)?;
        self.reconcile_repo_status();
        Ok(cmds)
    }

    /// Probes `git` status whenever the cached footer badge can no longer be trusted.
    ///
    /// Scheduling lives here rather than in the handler so the reducer stays a pure function of
    /// `(store, event)`: the store's in-flight marker keeps a burst of events (streaming output,
    /// key repeat) from stacking `git` subprocesses, and every path that changes the effective
    /// working directory — session switch, inline `cd`, shell exit — re-syncs from this one place.
    fn reconcile_repo_status(&mut self) {
        let root = self.store.effective_working_directory().to_path_buf();
        let Some(id) = self.store.repo.start_probe(&root) else {
            return;
        };
        super::repo::spawn_probe(id, root, self.async_tx.clone());
    }

    pub(crate) fn set_core_config_path(&mut self, path: Option<PathBuf>) {
        self.store.config.core_config_path.clone_from(&path);
        self.oauth.set_core_config_path(path);
    }

    #[cfg(unix)]
    pub(crate) fn set_shell_password_prompt(&mut self, prompt: Option<(String, usize)>) {
        if self.store.ui_view.shell_password_prompt != prompt {
            self.store.ui_view.shell_password_prompt = prompt;
            self.store.bump_revision();
        }
    }

    /// Cancels all active inline `!cmd` processes and closes the `VelaClient` stream.
    pub fn shutdown(mut self) {
        self.local_exec.cancel_all();
        self.core_client.close();
    }

    fn execute_effects(
        &mut self,
        effects: Vec<StateEffect>,
    ) -> Result<Vec<AppCommand>, StateError> {
        let mut app_commands = Vec::new();
        for effect in effects {
            if let Some(cmd) = self.execute_single_effect(effect)? {
                app_commands.push(cmd);
            }
        }
        Ok(app_commands)
    }

    fn execute_single_effect(
        &mut self,
        effect: StateEffect,
    ) -> Result<Option<AppCommand>, StateError> {
        match effect {
            StateEffect::ApplyInputConfig(cfg) => Ok(Some(AppCommand::ApplyInputConfig(cfg))),
            StateEffect::UpdateRenderFps(fps) => Ok(Some(AppCommand::UpdateRenderFps(fps))),
            StateEffect::RedrawScreen => Ok(Some(AppCommand::RedrawScreen)),
            StateEffect::SpawnInlineShell {
                session_id,
                exec_id,
                command,
                cwd,
            } if needs_terminal(&command) => {
                Ok(Some(AppCommand::RunInlineWithTerminal(InlineShellSpec {
                    session_id,
                    exec_id,
                    command,
                    cwd,
                })))
            }
            StateEffect::ScheduleTimer { kind, at } => {
                Ok(Some(AppCommand::ScheduleTimer { kind, at }))
            }
            StateEffect::SendShellStdin { exec_id, bytes } => {
                if self.local_exec.send_stdin(exec_id, bytes.clone()) {
                    Ok(None)
                } else {
                    Ok(Some(AppCommand::SendShellStdin { exec_id, bytes }))
                }
            }
            StateEffect::KillInlineShell { exec_id } => {
                if self.local_exec.cancel_inline(exec_id) {
                    Ok(None)
                } else {
                    Ok(Some(AppCommand::KillInlineShell { exec_id }))
                }
            }
            StateEffect::ReadClipboard => Ok(Some(AppCommand::ReadClipboard)),
            StateEffect::OpenPath(link) => Ok(activate_path(
                link,
                self.input_id,
                self.store.sessions.active_session_id.clone(),
                crate::path_link::is_ssh(),
                &self.async_tx,
            )),
            StateEffect::CopyText { text, dismiss } => {
                Ok(Some(AppCommand::CopyText { text, dismiss }))
            }
            StateEffect::RequestQuit => Ok(Some(AppCommand::Quit)),
            other => {
                self.dispatch_internal_effect(other)?;
                Ok(None)
            }
        }
    }

    fn dispatch_internal_effect(&mut self, effect: StateEffect) -> Result<(), StateError> {
        match effect {
            StateEffect::CreateSession {
                title,
                working_directory,
                profile_id,
                purpose,
            } => self
                .core_client
                .create_session(title, working_directory, profile_id, purpose)?,
            StateEffect::LoadSession { session_id } => {
                self.core_client.load_session(session_id)?;
            }
            StateEffect::StartRun {
                session_id,
                input,
                profile_id,
            } => self.core_client.start_run(session_id, input, profile_id)?,
            StateEffect::SetPolicyMode { policy_mode } => {
                self.core_client.set_policy_mode(policy_mode)?;
            }
            StateEffect::CancelRun { session_id, run_id } => {
                self.core_client.cancel_run(session_id, run_id)?;
            }
            StateEffect::SubmitApproval {
                session_id,
                approval_id,
                decision,
            } => self
                .core_client
                .submit_approval(session_id, approval_id, decision)?,
            StateEffect::RefreshExtensions {
                id,
                profile,
                action,
            } => self
                .core_client
                .refresh_extensions(id, profile, action, self.async_tx.clone()),
            StateEffect::RefreshModels => self.core_client.refresh_models(self.async_tx.clone()),
            StateEffect::RefreshPresets => self.core_client.refresh_presets(self.async_tx.clone()),
            StateEffect::ReloadCoreConfig => {
                self.core_client.reload_core_config(self.async_tx.clone());
            }
            StateEffect::EditModelConfig { id, request } => {
                self.core_client
                    .edit_models(id, request, self.async_tx.clone());
            }
            StateEffect::ProbeModel {
                id,
                model_id,
                revision,
            } => {
                self.core_client
                    .probe_model(id, model_id, revision, self.async_tx.clone());
            }
            StateEffect::CancelModelProbe { id } => self.core_client.cancel_probe(id),
            StateEffect::TrashSession { session_id } => {
                self.core_client
                    .trash_session(session_id, self.async_tx.clone());
            }
            StateEffect::ListTrashedSessions { request_id } => {
                self.core_client
                    .list_trashed_sessions(request_id, self.async_tx.clone());
            }
            StateEffect::RestoreSession { session_id } => {
                self.core_client
                    .restore_session(session_id, self.async_tx.clone());
            }
            StateEffect::PurgeSession { session_id } => {
                self.core_client
                    .purge_session(session_id, self.async_tx.clone());
            }
            StateEffect::EmptySessionTrash { sessions } => {
                self.core_client
                    .empty_session_trash(sessions, self.async_tx.clone());
            }
            other => self.dispatch_local_or_config_effect(other),
        }
        Ok(())
    }

    fn dispatch_local_or_config_effect(&mut self, effect: StateEffect) {
        match effect {
            StateEffect::SpawnInlineShell {
                session_id,
                exec_id,
                command,
                cwd,
            } => self.local_exec.spawn_inline(
                InlineShellSpec {
                    session_id,
                    exec_id,
                    command,
                    cwd,
                },
                self.async_tx.clone(),
            ),
            StateEffect::ReloadTuiConfig { working_directory } => {
                let mgr = self.config_sync.clone();
                let tx = self.async_tx.clone();
                tokio::spawn(async move {
                    let ev = mgr.reload_async(working_directory).await;
                    let _ = tx.send(StateEvent::ConfigSync(Box::new(ev)));
                });
            }
            StateEffect::ScanWorkingDirectoryFiles { working_directory } => {
                let mgr = self.config_sync.clone();
                let tx = self.async_tx.clone();
                tokio::spawn(async move {
                    let ev = mgr.scan_working_directory_files(working_directory).await;
                    let _ = tx.send(StateEvent::ConfigSync(Box::new(ev)));
                });
            }
            StateEffect::ScanShellCompletions { cwd, draft } => {
                super::local_exec::completion::spawn_scan(cwd, draft, self.async_tx.clone());
            }
            StateEffect::StartOAuth { id, target } => {
                self.oauth.start(id, target, self.async_tx.clone());
            }
            StateEffect::SubmitOAuthCallback { id, callback_url } => {
                self.oauth.submit_callback(id, callback_url);
            }
            StateEffect::RefreshOAuthAccounts => {
                self.oauth.refresh_accounts(self.async_tx.clone());
            }
            StateEffect::OpenOAuthUrl { id } => self.oauth.open_url(id),
            StateEffect::CancelOAuth { id } => self.oauth.cancel(id),
            StateEffect::CreateSession { .. }
            | StateEffect::LoadSession { .. }
            | StateEffect::StartRun { .. }
            | StateEffect::SetPolicyMode { .. }
            | StateEffect::CancelRun { .. }
            | StateEffect::SubmitApproval { .. }
            | StateEffect::RefreshExtensions { .. }
            | StateEffect::RefreshModels
            | StateEffect::RefreshPresets
            | StateEffect::ReloadCoreConfig
            | StateEffect::EditModelConfig { .. }
            | StateEffect::ProbeModel { .. }
            | StateEffect::CancelModelProbe { .. }
            | StateEffect::TrashSession { .. }
            | StateEffect::ListTrashedSessions { .. }
            | StateEffect::RestoreSession { .. }
            | StateEffect::PurgeSession { .. }
            | StateEffect::EmptySessionTrash { .. }
            | StateEffect::KillInlineShell { .. }
            | StateEffect::SendShellStdin { .. }
            | StateEffect::ApplyInputConfig(_)
            | StateEffect::UpdateRenderFps(_)
            | StateEffect::RedrawScreen
            | StateEffect::ScheduleTimer { .. }
            | StateEffect::ReadClipboard
            | StateEffect::OpenPath(_)
            | StateEffect::CopyText { .. }
            | StateEffect::RequestQuit => {}
        }
    }
}

fn activate_path(
    link: PathLink,
    input_id: u64,
    session_id: Option<vela_protocol::SessionId>,
    remote: bool,
    tx: &mpsc::UnboundedSender<StateEvent>,
) -> Option<AppCommand> {
    if remote {
        return Some(AppCommand::CopyText {
            text: link.path().to_string_lossy().into_owned(),
            dismiss: false,
        });
    }
    let tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let event = match crate::path_link::open(&link) {
            Ok(None) => return,
            Ok(Some(choices)) => {
                let Some(session_id) = session_id else { return };
                StateEvent::PathChoices {
                    input_id,
                    session_id,
                    root: choices.root,
                    paths: choices.paths,
                }
            }
            Err(error) => StateEvent::PathOpenFailed(error),
        };
        let _ = tx.send(event);
    });
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ambiguous_links_send_sorted_workspace_choices()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let dir = tempfile::tempdir()?;
        let root = dunce::canonicalize(dir.path())?;
        let session = vela_protocol::SessionId::new("path-choices")?;
        for sub in ["user settings", "core"] {
            std::fs::create_dir(root.join(sub))?;
            std::fs::write(root.join(sub).join("models.toml"), "")?;
        }
        let link = PathLink::WorkspaceFile(root.join("models.toml"));
        assert!(activate_path(link, 42, Some(session.clone()), false, &tx).is_none());
        drop(tx);
        let Some(StateEvent::PathChoices {
            input_id: 42,
            session_id,
            root: found,
            paths,
        }) = rx.recv().await
        else {
            return Err("expected file choices".into());
        };
        assert_eq!(session_id, session);
        assert_eq!(found, root);
        assert_eq!(paths, ["core/models.toml", "user settings/models.toml"]);
        assert!(rx.recv().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn remote_links_copy_without_opening_and_local_failures_return_as_events()
    -> std::io::Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("missing file.md");
        assert_eq!(
            activate_path(PathLink::WorkspaceFile(missing.clone()), 0, None, true, &tx),
            Some(AppCommand::CopyText {
                text: missing.to_string_lossy().into_owned(),
                dismiss: false,
            })
        );
        assert!(activate_path(PathLink::WorkspaceFile(missing), 0, None, false, &tx).is_none());
        drop(tx);
        assert!(matches!(
            rx.recv().await,
            Some(StateEvent::PathOpenFailed(
                crate::state::PathOpenError::Unavailable
            ))
        ));
        assert!(rx.recv().await.is_none());
        Ok(())
    }
}
