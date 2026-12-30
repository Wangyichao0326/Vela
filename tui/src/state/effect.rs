//! Structured side-effect commands (`StateEffect`) returned by `state::handler`.

use std::path::PathBuf;
use std::time::Instant;

use vela_protocol::{ApprovalDecision, ApprovalId, PolicyMode, ProfileId, RunId, SessionId};

use crate::config::InputConfig;
use crate::state::InlineShellSpec;
use crate::state::events::ExecId;
use crate::state::store::{QueuedTurn, TextBuffer};

/// Optional action performed before fetching an extension catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionAction {
    /// Rescan only skill metadata.
    ReloadSkills,
    /// Change discovery for subsequent runs.
    Skills(vela_protocol::contracts::skill::SkillControl),
    /// Retry one offline MCP server.
    Retry(String),
    /// Temporarily change service state.
    Running(String, bool),
    /// Explicit MCP browser request.
    Browse(vela_protocol::contracts::mcp::Browse),
}

/// Scheduled timer categories requested by `state::handler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerKind {
    /// Expire the currently displayed top-left toast notification.
    ToastExpire,
    /// Finalize `SceneState::Transitioning` into `SceneState::Workspace`.
    WelcomeTransitionFinish,
}

/// Context attached to `CreateSession` so the reply automatically chains into the initial turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCreatePurpose {
    /// Optional first prompt or `!cmd` submitted from the welcome screen or `/new`.
    pub initial_turn: Option<QueuedTurn>,
}

/// Structured side-effect instructions emitted by [`super::StateHandler`].
///
/// `handler` never awaits or performs IO directly; `app` routes each variant to
/// `core_client`, `local_exec`, `config_sync`, or top-level runtime control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateEffect {
    /// Open a local file or directory with the system default application.
    OpenPath(crate::contracts::selection::PathLink),
    /// Read native clipboard contents for the composer.
    ReadClipboard,
    /// Write a logical selection or a whole code block to the clipboard.
    CopyText {
        /// Text without terminal decorations.
        text: String,
        /// Dismiss the selection after a successful explicit copy.
        dismiss: bool,
    },
    /// Create a new root session via `VelaClient::create_session_with`.
    CreateSession {
        /// Optional session title (e.g. from `/new <title>`).
        title: Option<String>,
        /// Optional working directory override.
        working_directory: Option<PathBuf>,
        /// Optional default profile binding.
        profile_id: Option<ProfileId>,
        /// Deferred first turn to run once `SessionCreated` returns.
        purpose: SessionCreatePurpose,
    },
    /// Subscribe to and load full history/active runs for `session_id`.
    LoadSession {
        /// Target session identifier.
        session_id: SessionId,
    },
    /// Start an agent run on `session_id`.
    StartRun {
        /// Target session identifier.
        session_id: SessionId,
        /// Complete user message including image snapshots.
        input: vela_protocol::ConversationMessage,
        /// Active profile override, if resolved.
        profile_id: Option<ProfileId>,
    },
    /// Save the global permission mode and update active runs.
    SetPolicyMode {
        /// New mode for policy checks.
        policy_mode: PolicyMode,
    },
    /// Request cancellation of an active run.
    CancelRun {
        /// Owning session identifier (used for rollback context on error).
        session_id: SessionId,
        /// Active run identifier.
        run_id: RunId,
    },
    /// Submit human approval decision (`[y]`/`[n]`/`[a]`).
    SubmitApproval {
        /// Owning session identifier.
        session_id: SessionId,
        /// Pending approval identifier.
        approval_id: ApprovalId,
        /// Decision payload.
        decision: ApprovalDecision,
    },
    /// Refresh profiles and model routes after a core config reload.
    RefreshModels,
    /// Run a manual preset directory operation without blocking the picker.
    RefreshPresets,
    /// Fetch extension metadata for the current profile.
    RefreshExtensions {
        /// Ignore superseded responses.
        id: u64,
        /// Current run profile.
        profile: Option<vela_protocol::ProfileId>,
        /// Request one action before fetching.
        action: Option<ExtensionAction>,
    },
    /// Reload `core.toml` via `VelaCore::reload_config`.
    ReloadCoreConfig,
    /// Validate, persist and activate an edit to the global model configuration.
    EditModelConfig {
        /// Correlation identifier for the active overlay.
        id: u64,
        /// Request based on the displayed catalog revision.
        request: vela_protocol::contracts::config::ConfigEditModels,
    },
    /// Send a minimal connectivity probe to a configured model.
    ProbeModel {
        /// Correlation identifier for the active overlay.
        id: u64,
        /// Fully qualified model route.
        model_id: String,
        /// Revision of the displayed catalog.
        revision: u64,
    },
    /// Cancel an in-flight model connectivity probe.
    CancelModelProbe {
        /// Correlation identifier of the probe.
        id: u64,
    },
    /// Start an interactive browser PKCE login flow.
    StartOAuth {
        /// Correlation identifier for the active login page.
        id: u64,
        /// Target provider flow.
        target: crate::state::oauth::OAuthTarget,
    },
    /// Submit a pasted callback URL for an active PKCE login flow.
    SubmitOAuthCallback {
        /// Correlation identifier of the login flow.
        id: u64,
        /// Full redirect callback URL pasted by the user.
        callback_url: String,
    },
    /// Refresh cached `(scheme, account)` pairs from `auth.toml` asynchronously.
    RefreshOAuthAccounts,
    /// Re-open the authorization URL of an active OAuth login flow.
    OpenOAuthUrl {
        /// Correlation identifier of the login flow.
        id: u64,
    },
    /// Cancel an active PKCE login flow.
    CancelOAuth {
        /// Correlation identifier of the login flow.
        id: u64,
    },
    /// Soft-delete a session via `VelaCore::trash_session`.
    TrashSession {
        /// Target session identifier.
        session_id: SessionId,
    },
    /// Load the recycle bin from Core.
    ListTrashedSessions {
        /// Correlates a result with the current list request.
        request_id: u64,
    },
    /// Restore a session from the recycle bin.
    RestoreSession {
        /// Target session identifier.
        session_id: SessionId,
    },
    /// Permanently delete a session in the recycle bin.
    PurgeSession {
        /// Target session identifier.
        session_id: SessionId,
    },
    /// Permanently delete the sessions in a confirmed empty-trash operation.
    EmptySessionTrash {
        /// Snapshot of the displayed recycle bin.
        sessions: Vec<SessionId>,
    },
    /// Spawn a non-timed-out inline `!cmd` subprocess under `cwd`.
    SpawnInlineShell {
        /// Owning session identifier.
        session_id: SessionId,
        /// Process-local execution identifier.
        exec_id: ExecId,
        /// Command string (without leading `!`).
        command: String,
        /// Working directory for execution.
        cwd: PathBuf,
    },
    /// Cancel a running inline `!cmd` subprocess.
    KillInlineShell {
        /// Process-local execution identifier.
        exec_id: ExecId,
    },
    /// Write raw bytes to a running inline `!cmd` subprocess's PTY stdin.
    SendShellStdin {
        /// Process-local execution identifier.
        exec_id: ExecId,
        /// Raw UTF-8 / control bytes to write.
        bytes: Vec<u8>,
    },
    /// Reload and validate `tui.toml` layers via `config_sync`.
    ReloadTuiConfig {
        /// Active working directory for optional `.vela/tui.toml` loading.
        working_directory: Option<PathBuf>,
    },
    /// Scan and cache working-directory files for `@` inline completion.
    ScanWorkingDirectoryFiles {
        /// Active working directory.
        working_directory: PathBuf,
    },
    /// Scan commands or filesystem paths for the active shell word.
    ScanShellCompletions {
        /// Shell working directory.
        cwd: PathBuf,
        /// Composer text at the time of the request.
        draft: TextBuffer,
    },
    /// Push updated `[input]` configuration to `InputEngine` after `/reload`.
    ApplyInputConfig(Box<InputConfig>),
    /// Update `render_loop` target frame rate (`[ui].fps`) after `/reload`.
    UpdateRenderFps(u16),
    /// Force a full terminal clear and redraw on the next frame.
    RedrawScreen,
    /// Schedule a one-shot timer wakeup in the `app` main loop.
    ScheduleTimer {
        /// Timer purpose.
        kind: TimerKind,
        /// Target monotonic deadline.
        at: Instant,
    },
    /// Initiate two-phase graceful shutdown of TUI and `VelaCore`.
    RequestQuit,
}

/// Top-level runtime commands emitted by [`super::StateEngine`] for the thin `app` shell.
///
/// All `core_client`, `local_exec`, and `config_sync` side effects are consumed internally by
/// [`super::StateEngine`]; only terminal/loop-level actions surface here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppCommand {
    /// Read native clipboard contents for the composer.
    ReadClipboard,
    /// Write a logical selection or a whole code block to the clipboard.
    CopyText {
        /// Text without terminal decorations.
        text: String,
        /// Dismiss the selection after a successful explicit copy.
        dismiss: bool,
    },
    /// Push updated `[input]` configuration to `InputEngine` after startup or `/reload`.
    ApplyInputConfig(Box<InputConfig>),
    /// Update `render_loop` target frame rate (`[ui].fps`) after startup or `/reload`.
    UpdateRenderFps(u16),
    /// Force a full terminal clear and redraw on the next frame.
    RedrawScreen,
    /// Run an inline shell command with the foreground terminal for authentication.
    RunInlineWithTerminal(InlineShellSpec),
    /// Forward raw bytes to a foreground/askpass inline PTY child's stdin.
    SendShellStdin {
        /// Process-local execution identifier.
        exec_id: ExecId,
        /// Bytes to write.
        bytes: Vec<u8>,
    },
    /// Cancel an askpass/foreground inline PTY child.
    KillInlineShell {
        /// Process-local execution identifier.
        exec_id: ExecId,
    },
    /// Schedule a one-shot timer wakeup in the `app` main loop.
    ScheduleTimer {
        /// Timer purpose.
        kind: TimerKind,
        /// Target monotonic deadline.
        at: Instant,
    },
    /// Initiate two-phase graceful shutdown of TUI and `VelaCore`.
    Quit,
}
