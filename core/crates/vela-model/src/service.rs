//! Bus-mounted `Model` module lifecycle and main-loop state container.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arc_swap::ArcSwap;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use vela_bus::{BusRuntime, ModuleId, ModuleSpec, ReplyHandle};
use vela_protocol::contracts::config::ProviderSnapshot;
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::{BusError, RunId, SystemError, TraceContext};

use crate::config::ModelModuleConfig;
use crate::handle::ModelHandle;
use crate::handlers::register_handlers;
use crate::metrics::ModelMetrics;
use crate::transport::ProviderRegistrySnapshot;
use crate::worker::ModelWorker;

/// Canonical `Bus` module identifier for the `Model` service.
pub const MODEL_MODULE_ID: &str = "model";

pub(crate) struct PendingSyncGenerate {
    pub(crate) trace: TraceContext,
    pub(crate) request: ModelGenerate,
    pub(crate) reply: ReplyHandle<Result<ModelGenerateReply, SystemError>>,
}

pub(crate) struct ModelServiceState {
    pub(crate) config: ModelModuleConfig,
    pub(crate) snapshot: Arc<ArcSwap<ProviderRegistrySnapshot>>,
    pub(crate) metrics: Arc<ModelMetrics>,
    pub(crate) worker: ModelWorker,
    next_dispatch_id: u64,
    next_request_seq: u64,
    pub(crate) in_flight: HashSet<u64>,
    active_run_tokens: HashMap<RunId, HashMap<u64, CancellationToken>>,
    pub(crate) config_sync_in_flight: bool,
    pub(crate) pending_sync_generates: Vec<PendingSyncGenerate>,
    pub(crate) search_opcode: Option<vela_protocol::Opcode>,
    pub(crate) shutting_down: bool,
}

/// Spawns the `Model` streaming gateway module onto [`BusRuntime`] in [`ShutdownPhase::Active`],
/// initializing reusable HTTP client pools from `initial_providers`.
///
/// # Errors
///
/// Returns [`BusError`] if a `model` module is already mounted, building the internal Tokio runtime
/// fails, or initializing provider HTTP client pools fails.
pub fn spawn_model_module(
    runtime: &mut BusRuntime,
    config: ModelModuleConfig,
    initial_providers: ProviderSnapshot,
) -> Result<ModelHandle, BusError> {
    let module_id = ModuleId::new(MODEL_MODULE_ID)?;
    let metrics = Arc::new(ModelMetrics::default());
    let metrics_ref = Arc::clone(&metrics);
    let worker = ModelWorker::build(config.worker_threads)?;

    let initial_registry = ProviderRegistrySnapshot::build(initial_providers, &config, None)
        .map_err(|err| BusError::MailboxClosed {
            target: format!("model-http-init:{err}"),
        })?;
    metrics.set_snapshot_meta(initial_registry.revision, initial_registry.providers.len());
    let snapshot = Arc::new(ArcSwap::from_pointee(initial_registry));

    let spec = ModuleSpec::new(module_id.clone(), ShutdownPhase::Active);
    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        let mut state = ModelServiceState::new(config, snapshot, worker, metrics_ref);
        let registered = register_handlers(bus, &module_id, mailbox, table)
            .and_then(|()| crate::search::register(bus, &module_id, mailbox, table, &mut state));
        if let Err(err) = registered {
            warn!(error = %err, "failed to register one or more model bus routes");
            state.shutting_down = true;
        }
        state
    })?;

    Ok(ModelHandle { mailbox, metrics })
}

impl ModelServiceState {
    fn new(
        config: ModelModuleConfig,
        snapshot: Arc<ArcSwap<ProviderRegistrySnapshot>>,
        worker: ModelWorker,
        metrics: Arc<ModelMetrics>,
    ) -> Self {
        Self {
            config,
            snapshot,
            metrics,
            worker,
            next_dispatch_id: 1,
            next_request_seq: 1,
            in_flight: HashSet::new(),
            active_run_tokens: HashMap::new(),
            config_sync_in_flight: false,
            pending_sync_generates: Vec::new(),
            search_opcode: None,
            shutting_down: false,
        }
    }

    pub(crate) fn next_dispatch_id(&mut self) -> u64 {
        let id = self.next_dispatch_id;
        self.next_dispatch_id = self.next_dispatch_id.saturating_add(1);
        id
    }

    pub(crate) fn next_request_seq(&mut self) -> u64 {
        let seq = self.next_request_seq;
        self.next_request_seq = self.next_request_seq.saturating_add(1);
        seq
    }

    pub(crate) fn track_run_token(
        &mut self,
        run_id: &RunId,
        dispatch_id: u64,
        token: CancellationToken,
    ) {
        self.active_run_tokens
            .entry(run_id.clone())
            .or_default()
            .insert(dispatch_id, token);
    }

    pub(crate) fn remove_run_token(&mut self, run_id: Option<&RunId>, dispatch_id: u64) {
        if let Some(rid) = run_id
            && let Some(map) = self.active_run_tokens.get_mut(rid)
        {
            map.remove(&dispatch_id);
            if map.is_empty() {
                self.active_run_tokens.remove(rid);
            }
        }
    }

    pub(crate) fn cancel_run(&mut self, run_id: &RunId) {
        if let Some(tokens) = self.active_run_tokens.get(run_id) {
            for token in tokens.values() {
                token.cancel();
            }
        }

        let mut remaining = Vec::with_capacity(self.pending_sync_generates.len());
        for item in self.pending_sync_generates.drain(..) {
            if item.trace.run_id.as_ref() == Some(run_id) {
                item.reply
                    .reply(Err(SystemError::model_provider("model request cancelled")));
            } else {
                remaining.push(item);
            }
        }
        self.pending_sync_generates = remaining;
        self.metrics
            .set_pending_sync(self.pending_sync_generates.len());
    }

    pub(crate) fn cancel_all(&mut self) {
        for tokens in self.active_run_tokens.values() {
            for token in tokens.values() {
                token.cancel();
            }
        }

        for item in self.pending_sync_generates.drain(..) {
            item.reply.reply(Err(SystemError::model_provider(
                "model module is shutting down",
            )));
        }
        self.metrics.set_pending_sync(0);
    }

    pub(crate) fn should_stop_now(&self) -> bool {
        self.shutting_down && self.in_flight.is_empty()
    }
}
