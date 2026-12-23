//! Bus-mounted `Tool` module lifecycle and main-loop state container.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::warn;
use vela_bus::{BusRuntime, ModuleId, ModuleSpec};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::{BusError, RunId};

use crate::builtin;
use crate::builtin::shell::ShellJobs;
use crate::config::ToolModuleConfig;
use crate::dispatch::ModeBTracker;
use crate::handle::ToolHandle;
use crate::handlers::register_handlers;
use crate::metrics::ToolMetrics;
use crate::registry::{ModeAToolRegistration, ToolRegistry};
use crate::worker::ToolWorker;

/// Canonical `Bus` module identifier for the `Tool` service.
pub const TOOL_MODULE_ID: &str = "tool";

pub(crate) struct ToolServiceState {
    pub(crate) config: ToolModuleConfig,
    pub(crate) registry: ToolRegistry,
    pub(crate) metrics: Arc<ToolMetrics>,
    pub(crate) worker: ToolWorker,
    next_dispatch_id: u64,
    pub(crate) in_flight_mode_a: HashSet<u64>,
    pub(crate) mode_b: ModeBTracker,
    pub(crate) shell_jobs: ShellJobs,
    active_run_tokens: HashMap<RunId, HashMap<u64, CancellationToken>>,
    pub(crate) shutting_down: bool,
}

/// Spawns the `Tool` module onto [`BusRuntime`] in [`ShutdownPhase::Active`], pre-registering the
/// the shell and extension discovery tools
/// plus any extra Mode A tools supplied by the caller.
///
/// # Errors
///
/// Returns [`BusError`] if a `tool` module is already mounted, building the internal Tokio runtime
/// fails, or registering a built-in tool conflicts.
pub fn spawn_tool_module(
    runtime: &mut BusRuntime,
    config: ToolModuleConfig,
    extra_mode_a: Vec<ModeAToolRegistration>,
) -> Result<ToolHandle, BusError> {
    let module_id = ModuleId::new(TOOL_MODULE_ID)?;
    let metrics = Arc::new(ToolMetrics::default());
    let metrics_ref = Arc::clone(&metrics);
    let worker = ToolWorker::build(config.worker_threads)?;

    let spec = ModuleSpec::new(module_id.clone(), ShutdownPhase::Active);
    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        let mut state = ToolServiceState::new(config, worker, metrics_ref, extra_mode_a);
        if let Err(err) = register_handlers(bus, &module_id, mailbox, table) {
            warn!(error = %err, "failed to register one or more tool bus routes");
            state.shutting_down = true;
        }
        state
    })?;

    Ok(ToolHandle { mailbox, metrics })
}

impl ToolServiceState {
    fn new(
        config: ToolModuleConfig,
        worker: ToolWorker,
        metrics: Arc<ToolMetrics>,
        extra_mode_a: Vec<ModeAToolRegistration>,
    ) -> Self {
        let mut registry = ToolRegistry::new(config.default_timeout_ms, config.max_timeout_ms);
        let shell_jobs = ShellJobs::default();
        let builtins = builtin::registrations(registry.extension_catalog(), shell_jobs.clone());
        for reg in builtins.chain(extra_mode_a) {
            let name = reg.schema.name.clone();
            if let Err(err) = registry.register_mode_a(reg) {
                warn!(tool = %name, error = %err, "failed to register Mode A tool");
            }
        }
        for desc in builtin::descriptor_registrations() {
            let name = desc.schema.name.clone();
            if let Err(err) = registry.register_descriptor(desc) {
                warn!(tool = %name, error = %err, "failed to register built-in descriptor");
            }
        }
        if config.web_search_hosted
            && let Err(err) = registry.register_hosted_web_search()
        {
            warn!(error = %err, "failed to register initial hosted web_search descriptor");
        }
        let (mode_a, mode_b) = registry.counts();
        metrics.set_registry_counts(mode_a, mode_b);
        let grace_ms = config.mode_b_cancel_grace_ms;

        Self {
            config,
            registry,
            mode_b: ModeBTracker::new(grace_ms, Arc::clone(&metrics)),
            shell_jobs,
            metrics,
            worker,
            next_dispatch_id: 1,
            in_flight_mode_a: HashSet::new(),
            active_run_tokens: HashMap::new(),
            shutting_down: false,
        }
    }

    pub(crate) fn next_dispatch_id(&mut self) -> u64 {
        let id = self.next_dispatch_id;
        self.next_dispatch_id = self.next_dispatch_id.saturating_add(1);
        id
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

    pub(crate) fn cancel_run_tokens(&self, run_id: &RunId) {
        if let Some(tokens) = self.active_run_tokens.get(run_id) {
            for token in tokens.values() {
                token.cancel();
            }
        }
    }

    pub(crate) fn cancel_all_tokens(&self) {
        for tokens in self.active_run_tokens.values() {
            for token in tokens.values() {
                token.cancel();
            }
        }
    }

    pub(crate) fn should_stop_now(&self) -> bool {
        self.shutting_down && self.in_flight_mode_a.is_empty() && self.mode_b.is_empty()
    }
}
