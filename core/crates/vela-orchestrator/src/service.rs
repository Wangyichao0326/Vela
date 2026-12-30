//! Bus-mounted `Orchestrator` module lifecycle and main-loop state container.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::warn;
use vela_bus::{BusRuntime, ModuleId, ModuleSpec, ReplyHandle};
use vela_protocol::contracts::config::GlobalPolicyMode;
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::orchestrator::{RunStart, RunStartReply, SessionTrashError};
use vela_protocol::contracts::session::SessionMeta;
use vela_protocol::contracts::session_folder::SessionFolder;
use vela_protocol::{BusError, FolderId, MessageId, RunId, SessionId, SystemError, TrashBatchId};

use crate::config::OrchestratorModuleConfig;
use crate::handle::OrchestratorHandle;
use crate::handlers::register_handlers;
use crate::locks::SessionLocks;
use crate::metrics::OrchestratorMetrics;
use crate::run::ActiveRuns;
use crate::run::pages::VersionSalts;
use crate::worker::InitTimeoutWorker;

/// Canonical `Bus` module identifier for the `Orchestrator` service.
pub const ORCHESTRATOR_MODULE_ID: &str = "orchestrator";

static NEXT_RUN_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn allocate_run_id() -> RunId {
    let seq = NEXT_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let raw = format!("run-{seq}-{}", uuid::Uuid::new_v4());
    RunId::new(raw).unwrap_or_else(|_| unreachable!())
}

#[derive(Debug)]
pub(crate) enum PendingInitStage {
    LoadingSession,
    LoadingProfile {
        meta: Box<SessionMeta>,
        root_session_id: SessionId,
    },
}

pub(crate) struct PendingInit {
    pub(crate) session_id: SessionId,
    pub(crate) generation: u64,
    pub(crate) cmd: RunStart,
    pub(crate) reply: ReplyHandle<Result<RunStartReply, SystemError>>,
    pub(crate) stage: PendingInitStage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderTrashStage {
    CollectingMeta,
    DeletingFolder,
}

pub(crate) struct FolderTrashTask {
    pub(crate) folder_id: FolderId,
    pub(crate) reply: ReplyHandle<Result<TrashBatchId, SessionTrashError>>,
    pub(crate) folders: Option<Vec<SessionFolder>>,
    pub(crate) sessions: Option<Vec<SessionMeta>>,
    pub(crate) locked_sessions: Vec<SessionId>,
    pub(crate) gate_held: bool,
    pub(crate) stage: FolderTrashStage,
}

pub(crate) enum PendingTrash {
    Session {
        session_id: SessionId,
        reply: ReplyHandle<Result<(), SessionTrashError>>,
    },
    Folder(Box<FolderTrashTask>),
}

#[derive(Debug, Clone)]
pub(crate) enum ReplyTargetRoute {
    Init(u64),
    Run(RunId),
    SubAgentSpawn {
        parent_run_id: RunId,
        child_task_id: u64,
    },
    Trash(u64),
}

pub(crate) enum FilesystemTarget {
    Probe(ReplyHandle<vela_protocol::contracts::filesystem::FilesystemReply<u64>>),
    Model(vela_protocol::ToolCallId, String),
}

pub(crate) struct PendingFilesystem {
    pub(crate) trace: vela_protocol::TraceContext,
    pub(crate) cancellation: vela_protocol::CancellationToken,
    pub(crate) plan: Option<vela_protocol::contracts::filesystem::FilesystemPlan>,
    pub(crate) source: Option<crate::run::pages::Source>,
    pub(crate) page: std::sync::Arc<vela_protocol::contracts::filesystem::FilesystemPage>,
    pub(crate) target: FilesystemTarget,
    pub(crate) revoked: Option<vela_protocol::CancellationToken>,
}

pub(crate) struct OrchestratorServiceState {
    pub(crate) filesystems: HashMap<MessageId, PendingFilesystem>,
    pub(crate) config: OrchestratorModuleConfig,
    pub(crate) locks: SessionLocks,
    pub(crate) runs: ActiveRuns,
    pub(crate) version_salts: VersionSalts,
    // Root RunStart is acknowledged only after the atomic database claim succeeds.
    pub(crate) awaiting_claim: HashMap<RunId, ReplyHandle<Result<RunStartReply, SystemError>>>,
    pub(crate) pending_inits: HashMap<u64, PendingInit>,
    pub(crate) pending_policy_edits:
        HashMap<MessageId, ReplyHandle<Result<Option<GlobalPolicyMode>, SystemError>>>,
    pub(crate) policy_config_revision: Option<u64>,
    pub(crate) hybrid_config_revision: Option<u64>,
    pub(crate) pending_trash: HashMap<u64, PendingTrash>,
    pub(crate) correlation_routes: HashMap<MessageId, ReplyTargetRoute>,
    pub(crate) spawning_subagents: usize,
    pub(crate) folder_trash_gate_count: usize,
    pub(crate) timer: InitTimeoutWorker,
    pub(crate) metrics: Arc<OrchestratorMetrics>,
    pub(crate) shutting_down: bool,
    next_seq_id: u64,
}

/// Spawns the `Orchestrator` single-layer step state machine onto [`BusRuntime`] in
/// [`ShutdownPhase::Active`], initialized with `config`.
///
/// # Errors
///
/// Returns [`BusError`] if an `orchestrator` module is already mounted or spawning its timer fails.
pub fn spawn_orchestrator_module(
    runtime: &mut BusRuntime,
    config: OrchestratorModuleConfig,
) -> Result<OrchestratorHandle, BusError> {
    let module_id = ModuleId::new(ORCHESTRATOR_MODULE_ID)?;
    let metrics = Arc::new(OrchestratorMetrics::default());
    let metrics_ref = Arc::clone(&metrics);
    let timer = InitTimeoutWorker::spawn()?;

    let spec = ModuleSpec::new(module_id.clone(), ShutdownPhase::Active);
    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        timer.bind_endpoints(bus.clone(), mailbox.clone());
        let mut state = OrchestratorServiceState::new(config, timer, metrics_ref);
        if let Err(err) = register_handlers(bus, &module_id, mailbox, table) {
            warn!(error = %err, "failed to register one or more orchestrator bus routes");
            state.shutting_down = true;
            state.timer.stop();
        }
        state
    })?;

    Ok(OrchestratorHandle { mailbox, metrics })
}

impl OrchestratorServiceState {
    fn new(
        config: OrchestratorModuleConfig,
        timer: InitTimeoutWorker,
        metrics: Arc<OrchestratorMetrics>,
    ) -> Self {
        Self {
            config,
            locks: SessionLocks::new(),
            filesystems: HashMap::new(),
            runs: ActiveRuns::new(),
            version_salts: VersionSalts::default(),
            pending_inits: HashMap::new(),
            awaiting_claim: HashMap::new(),
            pending_policy_edits: HashMap::new(),
            policy_config_revision: None,
            hybrid_config_revision: None,
            pending_trash: HashMap::new(),
            correlation_routes: HashMap::new(),
            spawning_subagents: 0,
            folder_trash_gate_count: 0,
            timer,
            metrics,
            shutting_down: false,
            next_seq_id: 1,
        }
    }

    pub(crate) fn next_seq_id(&mut self) -> u64 {
        let id = self.next_seq_id;
        self.next_seq_id = self.next_seq_id.saturating_add(1);
        id
    }

    pub(crate) fn active_and_pending_count(&self) -> usize {
        self.runs
            .len()
            .saturating_add(self.pending_inits.len())
            .saturating_add(self.spawning_subagents)
    }

    pub(crate) fn sync_counts(&self) {
        self.metrics
            .set_counts(self.runs.len(), self.pending_inits.len());
    }

    pub(crate) fn track_reply(&mut self, msg_id: MessageId, route: ReplyTargetRoute) {
        self.correlation_routes.insert(msg_id, route);
    }

    pub(crate) fn take_reply_route(
        &mut self,
        corr_id: Option<MessageId>,
    ) -> Option<ReplyTargetRoute> {
        let id = corr_id?;
        self.correlation_routes.remove(&id)
    }

    pub(crate) fn should_stop_now(&self) -> bool {
        self.shutting_down
            && self.runs.is_empty()
            && self.pending_inits.is_empty()
            && self.pending_trash.is_empty()
    }
}
