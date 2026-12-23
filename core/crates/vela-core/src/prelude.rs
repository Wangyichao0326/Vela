//! Convenience re-exports for in-process frontends consuming `vela-core`.

pub use crate::{
    EnvSource, MapEnv, ProcessEnv, SessionBackend, ShutdownGraceConfig, ShutdownReport,
    TryRecvError, VelaCallError, VelaCallErrorCode, VelaClient, VelaCore, VelaError, VelaEvent,
    VelaEventKind, VelaInbound, VelaMetricsSnapshot, VelaOptions, VelaReply, VelaSessionSnapshot,
};

pub use vela_protocol::contracts::config::{
    ConfigGetModels, ConfigListProfiles, ConfigRefreshPresets, ConfigReload, ConfigReloadReply,
    ConfiguredModels, ModelPresets, PresetSyncStatus, ProfileSummary, ProviderPreset,
};
pub use vela_protocol::contracts::orchestrator::{
    FolderTrash, RunCancel, RunStart, SessionTrash, SetPolicyMode,
};
pub use vela_protocol::contracts::policy::ApprovalSubmit;
pub use vela_protocol::contracts::session::{
    ListScope, LoadView, SessionCreate, SessionList, SessionMeta,
};
pub use vela_protocol::contracts::session_folder::FolderFilter;
pub use vela_protocol::contracts::tool::ToolList;
pub use vela_protocol::{
    ApprovalDecision, ApprovalId, ApprovalScope, CancelReason, ConversationMessage,
    EventDeliveryClass, FolderId, PolicyMode, ProfileId, RunId, RunOutcome, RunStatus, RunSummary,
    SessionId, StepIndex, StepRecord, TokenUsage, TraceContext,
};
