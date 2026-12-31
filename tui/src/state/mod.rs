//! Central state store, pure synchronous reducer, and async executors (`FCIS`).
//!
//! External callers interact through curated facades:
//! - Online runtime (`app`): [`StateEngine`], [`AppCommand`], [`StateError`]
//! - Offline deterministic testing: [`StateHandler`], [`AppStore`], [`StateEffect`]
//! - Read-only rendering (`ui`): [`AppStore`] and slice/command catalog types

pub(crate) mod commands;
pub(crate) mod config_sync;
pub(crate) mod core_client;
pub(crate) mod effect;
mod engine;
pub(crate) mod events;
pub(crate) mod fuzzy;
pub(crate) mod handler;
pub(crate) mod local_exec;
pub(crate) mod oauth;
pub(crate) mod repo;
pub(crate) mod store;

pub use crate::path_link::PathOpenError;
pub use commands::{
    CommandAvailability, CommandId, CommandRegistry, CommandSource, CommandSpec,
    ParsedSlashCommand, SlashParseOutcome,
};
pub use config_sync::{
    ConfigPathSet, ConfigSyncError, ConfigSyncManager, load_tui_config_lenient,
    load_tui_config_strict, scan_working_directory_files_sync,
};
pub use core_client::{CoreClientBridge, CoreClientError, CoreClientTracker, PendingCoreRequest};
pub use effect::{AppCommand, ExtensionAction, SessionCreatePurpose, StateEffect, TimerKind};
pub use engine::{StateEngine, StateError};
pub use events::{
    ClipboardResult, ConfigDiagnostic, ConfigSyncEvent, ExecId, LocalExecEvent, ManagementEvent,
    RepoStatusEvent, ShellCompletion, StateEvent, TimerEvent, TuiConfigLoadOutcome,
    WorkingDirectoryFileEntry,
};
pub use handler::StateHandler;
pub use local_exec::inline_shell::InlineShellSpec;
pub(crate) use local_exec::inline_shell::{TerminalCommandMode, run_in_terminal};
#[cfg(unix)]
pub(crate) use local_exec::terminal_command::askpass_command;
pub use local_exec::{InlineShellHandle, LocalExecError, LocalExecManager};
pub use store::{
    ActiveOverlay, ActiveRunMetrics, ActiveStreamBuffer, AgentPhase, AppStore,
    CHILD_ACTIVITY_LIMIT, ChildActiveTool, ChildActivity, ChildActivityDetail,
    ChildActivityOutcome, ChildFileOperation, ChildOutcome, ChildPhase, ChildProgress,
    CompletionItem, CompletionState, CompletionTrigger, ComposerMode, ComposerSlice, ConfigSlice,
    ContextUsage, DetailSource, DividerNotice, FILE_INDEX_TTL, InFlightToolCall, InputHistory,
    LARGE_PASTE_CHAR_THRESHOLD, LlmRunStats, LocalModelOverride, MAX_COMPLETION_VISIBLE,
    NoticeLevel, PickerState, QueuedTurn, RepoStatus, RepoStatusSlice, ResumeTarget,
    RunCompletionMetrics, SceneState, ScrollState, SelectedModel, SessionActivity,
    SessionRegistrySlice, SessionState, SessionSyncStatus, ShellCardState, ShellCardStatus,
    ShellOutputLine, ShellStreamKind, SidebarViewState, TextBuffer, TimelineItem, ToastLevel,
    ToastNotification, ToolCardStatus, TurnQueueState, UiViewSlice, ViewportSize,
    WorkingDirectoryFileIndex,
};
