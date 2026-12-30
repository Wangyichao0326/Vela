//! Capability micro-contract for the `Context` prompt assembly and budgeting module.

use crate::contracts::tool::ToolDescriptorSummary;
use crate::{ProfileId, ToolFilter};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::contracts::session::HistoryEntry;
use crate::core::envelope::{Command, Event};
use crate::core::error::SystemError;
use crate::core::id::SessionId;
use crate::domain::conversation::ConversationMessage;
use crate::domain::execution::{SessionRole, TokenUsage};
use crate::domain::model::{CacheHints, ModelOptions, ProfileSnapshot};
use crate::domain::tool::ToolSchema;

/// Explicit prefix identity. Unrelated configuration revisions and extension changes
/// do not invalidate a session's prefix.
#[allow(
    clippy::struct_excessive_bools,
    reason = "persisted prefix identity: each flag is an independent cache-key input, and folding them into enums would change stored session state"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptKey {
    /// Bump only for incompatible changes to the built-in prompt contract.
    pub version: u32,
    /// Host platform supplying built-ins.
    pub platform: String,
    /// Profile selected by the user.
    pub profile: ProfileId,
    /// Selected model and provider.
    pub model: String,
    /// Explicitly configured system instructions.
    pub instructions: String,
    /// Canonical workspace root bound to this session.
    #[serde(default)]
    pub workspace_root: String,
    /// Effective profile filter.
    pub filter: ToolFilter,
    /// Whether this is a focused child session.
    pub child: bool,
    /// Session orchestration role (defaults to `Standard` for older persisted sessions).
    #[serde(default)]
    pub role: SessionRole,
    /// Whether hybrid mode exposes `delegate_hand` alongside `delegate_eye`.
    #[serde(default)]
    pub has_hand: bool,
    /// Whether native functions are supported.
    pub tool_calling: bool,
    /// Whether the selected provider can search.
    pub hosted_search: bool,
    /// Configured search binding (hosted, local or absent).
    pub search_binding: Option<crate::ToolExposure>,
    /// Whether `web_search` uses the active session model instead of a fixed global route.
    #[serde(default)]
    pub session_scoped_search: bool,
}

/// Frozen wire prefix shared by all steps in the same session and profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticPrompt {
    /// Configuration that produced this prefix.
    pub key: PromptKey,
    /// Fully assembled system instructions.
    pub system_prompt: String,
    /// Ordered native function definitions, excluding all extensions.
    pub tools: Vec<ToolSchema>,
    /// Native provider search enabled for this prefix.
    pub hosted: bool,
}

/// One append-only change at an atomic conversation boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUpdate {
    /// Insert after this history entry.
    pub after_seq: u64,
    /// Definitions already rendered in the associated discovery result.
    pub in_result: bool,
    /// New available names, without loading their schemas.
    pub added: Vec<String>,
    /// Tools no longer available.
    pub removed: Vec<String>,
    /// Changed names awaiting discovery.
    pub changed: Vec<String>,
    /// Exact schemas loaded by discovery or refreshed by a registry change.
    pub definitions: Vec<ToolSchema>,
}

/// Session-owned state independent of the ordinary conversation projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPrompt {
    /// Session's immutable system text and native tools.
    pub prefix: Arc<StaticPrompt>,
    /// Fingerprints for detecting registry changes without retaining undisclosed schemas.
    pub catalog: BTreeMap<String, String>,
    /// Last discovery applied from committed history.
    pub discovery_seq: u64,
    /// Only fold updates once for each new summary. Later updates can share its position.
    #[serde(default)]
    pub checkpoint_seq: u64,
    /// Protected checkpoint and subsequent ordered deltas.
    pub updates: Vec<ToolUpdate>,
}

/// Per-request extension routes. This never enters the provider's native tools array.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionRoutes {
    /// Names eligible for discovery in this session.
    pub eligible: Vec<String>,
    /// Disclosed schemas still permitted and present in the current registry.
    pub disclosed: BTreeMap<String, ToolDescriptorSummary>,
}

/// Status of an item tracked in [`WorkingState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkingStateItemStatus {
    /// Not started yet.
    Pending,
    /// Currently in progress.
    InProgress,
    /// Completed.
    Done,
    /// Blocked on an issue or external dependency.
    Blocked,
}

/// Single task progress item inside [`WorkingState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingStateItem {
    /// Short task item title.
    pub title: String,
    /// Current item status.
    pub status: WorkingStateItemStatus,
}

/// Lightweight in-memory task progress card maintained by `Orchestrator` and rehydrated by `Context`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkingState {
    /// Position of this run's original request, for restoring the goal after compaction.
    pub goal_seq: u64,
    /// Stable insertion positions for approved, run-local skill bodies.
    pub skill_positions: BTreeMap<String, u64>,
    /// Per-run skill snapshot and explicitly requested instructions.
    pub skills: super::skill::RunSkills,
    /// Concise summary of the current run goal.
    pub goal: String,
    /// Structured task progress items.
    pub items: Vec<WorkingStateItem>,
    /// Key constraints specified by the user.
    pub constraints: Vec<String>,
    /// Recently accessed or modified workspace file paths.
    pub active_files: Vec<String>,
}

/// Summary of optional context reduction actions performed during [`ContextAssemble`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AssembleStats {
    /// Sequence number persisted by a newly triggered observation mask, if any.
    pub newly_masked_until_seq: Option<u64>,
    /// Sequence number persisted by a newly triggered compaction, if any.
    pub newly_compacted_until_seq: Option<u64>,
}

/// Assembles a cache-friendly [`ModelInput`] for the next inference step.
#[derive(Debug, Clone)]
pub struct ContextAssemble {
    /// Target session identifier.
    pub session_id: SessionId,
    /// Frozen run profile snapshot.
    pub profile: ProfileSnapshot,
    /// Expected latest committed sequence number for cache-continuity checks.
    pub expected_seq: u64,
    /// Optional newly committed entry appended since the previous step.
    pub committed_delta: Option<HistoryEntry>,
    /// Current run working state snapshot.
    pub working_state: Option<WorkingState>,
    /// Real token usage reported by the previous model call in this session.
    pub last_usage: Option<TokenUsage>,
    /// Sequence number associated with `last_usage`.
    pub last_usage_seq: Option<u64>,
    /// When `true`, appends final-step wrap-up guidance to the tail without hiding tools.
    pub is_final_step: bool,
    /// Session role controlling tool exposure, description hints, and system prompt guidance.
    pub role: SessionRole,
    /// Whether hybrid mode exposes `delegate_hand` in this session (meaningful for `Brain`).
    pub has_hand: bool,
    /// Cooperative cancellation token bound to the run.
    pub cancellation: CancellationToken,
}

/// Assembled prompt input ready for [`crate::contracts::model::ModelGenerate`].
#[derive(Debug, Clone, PartialEq)]
pub struct ModelInput {
    /// Validated extension bindings for the orchestrator.
    pub extensions: ExtensionRoutes,
    /// Target model identifier.
    pub model_id: String,
    /// Layered static system prompt.
    pub system_prompt: String,
    /// Validated, masked/compacted, and rehydrated conversation message list.
    pub messages: Vec<ConversationMessage>,
    /// Ordered tool schemas exposed on this step.
    pub tools: Vec<ToolSchema>,
    /// Whether provider-hosted web search is permitted on this step.
    pub allow_hosted_web_search: bool,
    /// Logical prompt cache breakpoint hints.
    pub cache_hints: CacheHints,
    /// Model sampling and reasoning options forwarded from `ProfileSnapshot`.
    pub options: ModelOptions,
    /// Estimated input token count for this assembled prompt.
    pub estimated_input_tokens: u64,
    /// Estimated headroom after the assembled input and model output reserve.
    pub remaining_input_tokens: u64,
    /// Reduction actions taken during this assembly.
    pub stats: AssembleStats,
}

impl Command for ContextAssemble {
    type Reply = Result<ModelInput, SystemError>;
}

/// Broadcast after deterministic batch observation masking persists a new baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMasked {
    /// Session identifier.
    pub session_id: SessionId,
    /// Sequence number covered by the mask baseline.
    pub masked_until_seq: u64,
    /// Number of tool outputs masked in this pass.
    pub masked_tool_outputs: usize,
    /// Estimated tokens saved.
    pub saved_tokens_est: u64,
}

impl Event for ContextMasked {}

/// Broadcast immediately before invoking `ModelGenerate(InternalSilent)` for compaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCompacting {
    /// Session identifier.
    pub session_id: SessionId,
    /// Target sequence upper bound being compacted.
    pub target_until_seq: u64,
}

impl Event for ContextCompacting {}

/// Broadcast after a fallback compaction summary is persisted to `Session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCompacted {
    /// Session identifier.
    pub session_id: SessionId,
    /// Sequence number covered by the compaction anchor.
    pub compacted_until_seq: u64,
    /// Estimated token length of the generated summary.
    pub summary_tokens_est: u64,
}

impl Event for ContextCompacted {}
