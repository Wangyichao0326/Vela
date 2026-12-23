//! Bus-mounted `Context` module lifecycle and main-loop state container.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tracing::warn;
use vela_bus::{BusRuntime, ModuleId, ModuleSpec};
use vela_protocol::contracts::config::ContextConfig;
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::{BusError, RunId};

use crate::cache::{MetadataCache, SessionHistoryCache, TokenCalibrator};
use crate::config::ContextModuleConfig;
use crate::handle::ContextHandle;
use crate::handlers::{config_sync, register_handlers};
use crate::metrics::ContextMetrics;
use crate::pending::PendingAssembles;
use crate::worker::ContextWorker;

/// Canonical `Bus` module identifier for the `Context` service.
pub const CONTEXT_MODULE_ID: &str = "context";

#[derive(Debug, Default)]
pub(crate) struct SyncInFlight {
    pub(crate) config: bool,
    pub(crate) tools: bool,
    pub(crate) models: bool,
}

pub(crate) struct ContextServiceState {
    pub(crate) module_config: ContextModuleConfig,
    pub(crate) context_config: ContextConfig,
    pub(crate) history_cache: SessionHistoryCache,
    pub(crate) metadata_cache: MetadataCache,
    pub(crate) calibrator: TokenCalibrator,
    pub(crate) pending: PendingAssembles,
    pub(crate) worker: ContextWorker,
    next_dispatch_id: u64,
    pub(crate) in_flight: HashMap<u64, Option<RunId>>,
    pub(crate) cancelled_dispatches: HashSet<u64>,
    pub(crate) metrics: Arc<ContextMetrics>,
    pub(crate) tools_stale: bool,
    pub(crate) models_stale: bool,
    pub(crate) sync_in_flight: SyncInFlight,
    pub(crate) shutting_down: bool,
}

/// Spawns the `Context` prompt assembly and budgeting module onto [`BusRuntime`] in
/// [`ShutdownPhase::Active`], initialized with `initial_config`.
///
/// # Errors
///
/// Returns [`BusError`] if a `context` module is already mounted or spawning the module/worker fails.
pub fn spawn_context_module(
    runtime: &mut BusRuntime,
    module_config: ContextModuleConfig,
    initial_config: ContextConfig,
) -> Result<ContextHandle, BusError> {
    let module_id = ModuleId::new(CONTEXT_MODULE_ID)?;
    let metrics = Arc::new(ContextMetrics::default());
    metrics.set_config_revision(initial_config.revision);
    let metrics_ref = Arc::clone(&metrics);
    let warmup = module_config.warmup_metadata_on_start;
    let worker = ContextWorker::spawn()?;

    let spec = ModuleSpec::new(module_id.clone(), ShutdownPhase::Active);
    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        worker.bind_endpoints(bus.clone(), mailbox.clone());
        let mut state =
            ContextServiceState::new(module_config, initial_config, worker, metrics_ref);
        if let Err(err) = register_handlers(bus, &module_id, mailbox, table) {
            warn!(error = %err, "failed to register one or more context bus routes");
            state.shutting_down = true;
            state.worker.stop_accepting();
        } else if warmup {
            config_sync::request_metadata_warmup(bus, mailbox, &mut state);
        }
        state
    })?;

    Ok(ContextHandle { mailbox, metrics })
}

impl ContextServiceState {
    fn new(
        module_config: ContextModuleConfig,
        initial_config: ContextConfig,
        worker: ContextWorker,
        metrics: Arc<ContextMetrics>,
    ) -> Self {
        let root_cap = initial_config.max_cached_sessions.max(1);
        let sub_cap = module_config.sub_session_cache_slots.max(1);
        Self {
            module_config,
            context_config: initial_config,
            history_cache: SessionHistoryCache::new(root_cap, sub_cap),
            metadata_cache: MetadataCache::new(),
            calibrator: TokenCalibrator::new(root_cap, sub_cap),
            pending: PendingAssembles::new(),
            worker,
            next_dispatch_id: 1,
            in_flight: HashMap::new(),
            cancelled_dispatches: HashSet::new(),
            metrics,
            tools_stale: false,
            models_stale: false,
            sync_in_flight: SyncInFlight::default(),
            shutting_down: false,
        }
    }

    pub(crate) fn next_dispatch_id(&mut self) -> u64 {
        let id = self.next_dispatch_id;
        self.next_dispatch_id = self.next_dispatch_id.saturating_add(1);
        id
    }

    pub(crate) fn mark_run_dispatches_cancelled(&mut self, run_id: &RunId) {
        for (dispatch_id, maybe_run) in &self.in_flight {
            if maybe_run.as_ref() == Some(run_id) {
                self.cancelled_dispatches.insert(*dispatch_id);
            }
        }
    }

    pub(crate) fn mark_all_dispatches_cancelled(&mut self) {
        for dispatch_id in self.in_flight.keys() {
            self.cancelled_dispatches.insert(*dispatch_id);
        }
    }

    pub(crate) fn sync_cache_metrics(&self) {
        let (root_count, sub_count) = self.history_cache.counts();
        self.metrics.set_cache_counts(root_count, sub_count);
        self.metrics.set_pending_assembles(self.pending.len());
    }

    pub(crate) fn should_stop_now(&self) -> bool {
        self.shutting_down && self.in_flight.is_empty()
    }
}
