//! Inbound event envelope consumed synchronously by `state::handler`.

use std::fmt;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use vela_core::{VelaCallError, VelaEvent, VelaReply};
use vela_protocol::SessionId;
use vela_protocol::contracts::config::{ConfigReloadReply, ConfiguredModels};
use vela_protocol::contracts::session::SessionMeta;

use crate::config::TuiConfig;
use crate::contracts::InputEvent;
use crate::state::core_client::PendingCoreRequest;
use crate::state::store::{CompletionItem, RepoStatus, ShellStreamKind, TextBuffer};

/// Monotonically increasing process-local identifier for an inline `!cmd` execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExecId(u64);

static NEXT_EXEC_ID: AtomicU64 = AtomicU64::new(1);

impl ExecId {
    /// Allocates the next process-local [`ExecId`].
    #[must_use]
    pub fn next() -> Self {
        Self(NEXT_EXEC_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Creates an [`ExecId`] from a raw `u64` value.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the underlying `u64` value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ExecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "exec-{}", self.0)
    }
}

/// The outcome of an application clipboard request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardResult {
    /// The local clipboard accepted this many graphemes.
    Copied(usize),
    /// A write was sent to the terminal host.
    Sent,
    /// Clipboard unavailable, empty, or unreadable.
    PasteFailed,
    /// Invalid or unreadable copied files.
    InvalidFile,
    /// An image exceeds the paste budget.
    ImageTooLarge,
    /// No clipboard was available.
    Failed,
}

/// Unified inbound event processed by [`super::StateHandler`].
#[derive(Debug, Clone)]
pub enum StateEvent {
    /// A clicked filename matched multiple files in the session's workspace.
    PathChoices {
        /// Input sequence number of the click that started the search.
        input_id: u64,
        /// Session that displayed the link.
        session_id: SessionId,
        /// Canonical directory used by the background lookup.
        root: PathBuf,
        /// Sorted workspace-relative paths with the same filename.
        paths: Vec<String>,
    },
    /// A local path could not be opened or was rejected by the file type check.
    PathOpenFailed(super::PathOpenError),
    /// Result of a clipboard operation. The terminal may not acknowledge OSC 52.
    Clipboard(ClipboardResult),
    /// Semantic keyboard/mouse/resize event translated by `input`.
    Input(InputEvent),
    /// Response to an earlier `VelaClient` request, paired with its rollback context.
    CoreResponse {
        /// Request correlation identifier.
        request_id: String,
        /// Tracked outbound context popped from `CoreClientTracker`.
        pending: Option<PendingCoreRequest>,
        /// Typed reply or boundary error.
        outcome: Box<Result<VelaReply, VelaCallError>>,
    },
    /// Broadcast event pushed by `VelaClient::recv`.
    CoreEvent(Box<VelaEvent>),
    /// Asynchronous management RPC result from `VelaCore::request_async`.
    Management(ManagementEvent),
    /// Output or completion event from `state::local_exec`.
    LocalExec(LocalExecEvent),
    /// Configuration or workspace file scan result from `state::config_sync`.
    ConfigSync(Box<ConfigSyncEvent>),
    /// Background `git` status probe result from `state::repo`.
    RepoStatus(RepoStatusEvent),
    /// Scheduled timer expiration dispatched by `app`.
    Timer(TimerEvent),
}

/// Result of one background `git status` probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoStatusEvent {
    /// Probe finished for `root`.
    Probed {
        /// Request ID allocated by the repository status cache.
        id: u64,
        /// Directory the probe ran in.
        root: PathBuf,
        /// Detected status, or `None` when the probe could not read a work tree.
        status: Option<RepoStatus>,
    },
}

/// Results from `VelaCore` management RPCs.
#[derive(Debug, Clone)]
pub enum ManagementEvent {
    /// MCP content requested by a local user.
    McpContent {
        /// Matching request identifier.
        id: u64,
        /// Browser response or safe diagnostic.
        result: Result<vela_protocol::contracts::mcp::Page, String>,
    },
    /// Fresh extension metadata.
    ExtensionsLoaded {
        /// Matching catalog request.
        id: u64,
        /// Current snapshot or load error.
        result: Result<super::store::extensions::Catalog, String>,
        /// Whether a requested retry was accepted.
        retried: Option<bool>,
    },
    /// Result of `VelaCore::list_sessions`.
    SessionsListed(Result<Vec<SessionMeta>, String>),
    /// Shared session metadata changed since the previous background read.
    SessionsChanged {
        /// Active sessions in database order.
        sessions: Vec<SessionMeta>,
        /// Previously persisted sessions no longer present.
        removed: Vec<SessionId>,
    },
    /// Config has a fresher model management view.
    PresetsChanged,
    /// Result of a manual provider and model preset check.
    PresetsRefreshed(Result<(), String>),
    /// Profiles and model routes from a single configuration snapshot.
    ConfiguredModelsLoaded(Result<ConfiguredModels, String>),
    /// Result of a user-global model configuration edit.
    ModelConfigEdited {
        /// Correlation identifier of the edit.
        id: u64,
        /// Updated model configuration, or a redacted diagnostic.
        outcome: Result<ConfiguredModels, String>,
    },
    /// Result of one model connectivity probe.
    ModelProbeFinished {
        /// Correlation identifier of the probe.
        id: u64,
        /// Request elapsed time in milliseconds, or a redacted diagnostic.
        outcome: Result<u128, String>,
    },
    /// Interactive OAuth login loopback listener started and authorization URL is ready.
    OAuthStarted {
        /// Correlation identifier of the login flow.
        id: u64,
        /// Authorization URL to display in the modal.
        auth_url: String,
        /// Whether a system browser was launched automatically.
        browser_opened: bool,
    },
    /// Interactive OAuth device flow issued a user code and started polling.
    OAuthDeviceCode {
        /// Correlation identifier of the login flow.
        id: u64,
        /// Verification page URL (complete URL preferred when supplied).
        verification_uri: String,
        /// Short code entered by the user in the browser.
        user_code: String,
        /// Whether a system browser was launched automatically.
        browser_opened: bool,
        /// Remaining lifetime of the device authorization code in seconds.
        expires_in_secs: u64,
    },
    /// Refreshed set of stored `(scheme, account)` slots from `auth.toml`.
    OAuthAccountsLoaded {
        /// Persisted account keys (never contains secrets).
        accounts:
            std::collections::BTreeSet<(vela_protocol::contracts::config::OAuthScheme, String)>,
    },
    /// Interactive OAuth login completed or failed.
    OAuthFinished {
        /// Correlation identifier of the login flow.
        id: u64,
        /// Outcome containing non-sensitive summary or provisioned API key.
        outcome: Result<crate::state::oauth::OAuthResult, String>,
    },
    /// Result of `VelaCore::reload_config` triggered by `/reload`.
    CoreConfigReloaded(Result<ConfigReloadReply, String>),
    /// Result of `VelaCore::trash_session`.
    SessionTrashed {
        /// Target session identifier.
        session_id: SessionId,
        /// Success or localized failure feedback.
        outcome: Result<(), crate::i18n::UiText>,
    },
    /// Result of querying sessions in the recycle bin.
    TrashedSessionsListed {
        /// Identifier of the associated list request.
        request_id: u64,
        /// Current trash metadata or diagnostic error message.
        outcome: Result<Vec<SessionMeta>, String>,
    },
    /// Result of restoring a trashed session.
    SessionRestored {
        /// Target session identifier.
        session_id: SessionId,
        /// Restored metadata, including its final folder, or a diagnostic error message.
        outcome: Result<SessionMeta, String>,
    },
    /// Result of permanently deleting a trashed session.
    SessionPurged {
        /// Target session identifier.
        session_id: SessionId,
        /// Success or diagnostic error message.
        outcome: Result<(), String>,
    },
    /// Results of emptying the recycle bin for one workspace.
    SessionTrashEmptied {
        /// Results in the order the requests were sent.
        outcomes: Vec<(SessionId, Result<(), String>)>,
    },
}

/// Result of completing one word in an inline shell draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCompletion {
    /// Full byte range of the word being completed.
    pub range: Range<usize>,
    /// Matching commands, arguments, or paths.
    pub items: Vec<CompletionItem>,
    /// Escaped shared prefix longer than the typed text, when one exists.
    pub common_prefix: Option<String>,
}

/// Events emitted by `state::local_exec` for inline shell execution and completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalExecEvent {
    /// Streamed output line from a running inline `!cmd` subprocess.
    InlineOutput {
        /// Owning session identifier.
        session_id: SessionId,
        /// Inline execution identifier.
        exec_id: ExecId,
        /// Stream origin (stdout or stderr).
        stream: ShellStreamKind,
        /// Single line without trailing newline.
        line: String,
    },
    /// Unterminated partial output line (e.g. interactive `[Y/n] ` prompt waiting on stdin).
    InlinePartialOutput {
        /// Owning session identifier.
        session_id: SessionId,
        /// Inline execution identifier.
        exec_id: ExecId,
        /// Stream origin (stdout or stderr).
        stream: ShellStreamKind,
        /// Partial line text without trailing newline.
        line: String,
        /// Whether the subprocess paused without a newline, likely awaiting stdin.
        awaiting_input: bool,
    },
    /// Inline `!cmd` subprocess terminated (naturally or cancelled).
    InlineExited {
        /// Owning session identifier.
        session_id: SessionId,
        /// Inline execution identifier.
        exec_id: ExecId,
        /// Exit code (`None` when killed or signal-terminated).
        exit_code: Option<i32>,
        /// Whether termination was caused by user cancellation.
        cancelled: bool,
        /// Elapsed duration in milliseconds.
        duration_ms: u64,
    },
    /// Standalone `cd` resolved a new working directory.
    InlineDirectoryChanged {
        /// Owning session identifier.
        session_id: SessionId,
        /// Inline execution identifier.
        exec_id: ExecId,
        /// Directory reported by the shell.
        cwd: PathBuf,
    },
    /// Inline `!cmd` failed to spawn.
    InlineSpawnFailed {
        /// Owning session identifier.
        session_id: SessionId,
        /// Inline execution identifier.
        exec_id: ExecId,
        /// Diagnostic error text.
        error: String,
    },
    /// A shell completion scan returned candidates for a draft word.
    ShellCompletionsScanned {
        /// Shell working directory used for the scan.
        cwd: PathBuf,
        /// Composer text at the time of the request.
        draft: TextBuffer,
        /// Result for the active shell word.
        completion: ShellCompletion,
    },
}

/// Non-fatal diagnostic recorded while loading or merging `tui.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    /// Config layer or file path where the issue occurred.
    pub source: String,
    /// Concise human-readable description.
    pub message: String,
}

/// Merged `tui.toml` payload alongside any non-fatal warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiConfigLoadOutcome {
    /// Validated effective configuration (safe fallback on parse failure).
    pub config: TuiConfig,
    /// Non-fatal warnings (syntax errors fallen back, project `[shell]` fields stripped, etc.).
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Working-directory file or directory candidate returned for `@` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingDirectoryFileEntry {
    /// Working-directory-relative POSIX-style display path.
    pub relative_path: String,
    /// Whether this entry is a directory.
    pub is_dir: bool,
}

/// Events emitted by `state::config_sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSyncEvent {
    /// Initial `tui.toml` discovery and merge finished.
    Loaded(TuiConfigLoadOutcome),
    /// `/reload` finished loading and validating `tui.toml`.
    Reloaded(Result<TuiConfigLoadOutcome, String>),
    /// `@` working-directory file scan completed.
    WorkingDirectoryFilesScanned {
        /// Scanned working directory.
        working_directory: PathBuf,
        /// Full file/directory index for `working_directory` (bounded by the scanner cap).
        entries: Vec<WorkingDirectoryFileEntry>,
    },
}

/// Scheduled timer expirations delivered by `app`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerEvent {
    /// A scheduled toast expiration deadline fired.
    ToastExpired {
        /// Current monotonic timestamp.
        now: Instant,
    },
    /// Welcome-to-workspace dissolve animation window elapsed.
    WelcomeTransitionFinished,
}
