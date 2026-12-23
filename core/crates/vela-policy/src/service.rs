//! Bus-mounted `Policy` module lifecycle and main-loop state container.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tracing::warn;
use vela_bus::{BusRuntime, ModuleId, ModuleSpec};
use vela_protocol::contracts::config::PolicyStaticConfig;
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::{BusError, PolicyMode, RunId};

use crate::approval::{PendingApprovals, PendingMetadata};
use crate::cache::{SessionGrantCache, ToolRiskCache};
use crate::config::PolicyModuleConfig;
use crate::handle::PolicyHandle;
use crate::handlers::{config_sync, register_handlers};
use crate::metrics::PolicyMetrics;
use crate::rules::StaticRules;
use crate::worker::PolicyWorker;

/// Canonical `Bus` module identifier for the `Policy` service.
pub const POLICY_MODULE_ID: &str = "policy";

pub(crate) struct PolicyServiceState {
    pub(crate) filesystem_epoch: vela_protocol::CancellationToken,
    pub(crate) required_policy_revision: u64,
    pub(crate) filesystem_profile_revision: u64,
    pub(crate) static_rules: Arc<StaticRules>,
    pub(crate) tool_risk_cache: Arc<ToolRiskCache>,
    pub(crate) session_grants: SessionGrantCache,
    pub(crate) pending_metadata: PendingMetadata,
    pub(crate) pending_approvals: PendingApprovals,
    pub(crate) worker: PolicyWorker,
    next_dispatch_id: u64,
    pub(crate) in_flight: HashMap<u64, InFlight>,
    pub(crate) cancelled_dispatches: HashSet<u64>,
    pub(crate) metrics: Arc<PolicyMetrics>,
    pub(crate) tool_sync: ToolSync,
    pub(crate) config_sync_in_flight: Option<u64>,
    pub(crate) shutting_down: bool,
}

#[derive(Default)]
pub(crate) struct InFlight {
    pub(crate) run_id: Option<RunId>,
    pub(crate) updated_mode: Option<PolicyMode>,
}

/// Spawns the `Policy` permission guardrail module onto [`BusRuntime`] in [`ShutdownPhase::Active`],
/// initialized with `initial_policy` rules.
///
/// # Errors
///
/// Returns [`BusError`] if a `policy` module is already mounted or spawning the module/worker fails.
pub fn spawn_policy_module(
    runtime: &mut BusRuntime,
    config: PolicyModuleConfig,
    initial_policy: PolicyStaticConfig,
) -> Result<PolicyHandle, BusError> {
    let module_id = ModuleId::new(POLICY_MODULE_ID)?;
    let metrics = Arc::new(PolicyMetrics::default());
    metrics.set_config_revision(initial_policy.revision);
    let metrics_ref = Arc::clone(&metrics);
    let warmup_tools = config.warmup_tool_cache_on_start;
    let worker = PolicyWorker::spawn()?;

    let spec = ModuleSpec::new(module_id.clone(), ShutdownPhase::Active);
    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        worker.bind_endpoints(bus.clone(), mailbox.clone());
        let mut state = PolicyServiceState::new(config, initial_policy, worker, metrics_ref);
        if let Err(err) = register_handlers(bus, &module_id, mailbox, table) {
            warn!(error = %err, "failed to register one or more policy bus routes");
            state.shutting_down = true;
            state.worker.stop_accepting();
        } else if warmup_tools {
            config_sync::request_tool_list_warmup(bus, mailbox, &mut state);
        }
        state
    })?;

    Ok(PolicyHandle { mailbox, metrics })
}

impl PolicyServiceState {
    fn new(
        config: PolicyModuleConfig,
        initial_policy: PolicyStaticConfig,
        worker: PolicyWorker,
        metrics: Arc<PolicyMetrics>,
    ) -> Self {
        let grant_cap = config.max_grants_per_root_session.max(1);
        Self {
            filesystem_epoch: vela_protocol::CancellationToken::new(),
            required_policy_revision: initial_policy.revision,
            filesystem_profile_revision: 0,
            static_rules: Arc::new(StaticRules::compile(initial_policy)),
            tool_risk_cache: Arc::new(ToolRiskCache::new()),
            session_grants: SessionGrantCache::new(grant_cap),
            pending_metadata: PendingMetadata::new(),
            pending_approvals: PendingApprovals::new(),
            worker,
            next_dispatch_id: 1,
            in_flight: HashMap::new(),
            cancelled_dispatches: HashSet::new(),
            metrics,
            tool_sync: ToolSync::Idle,
            config_sync_in_flight: None,
            shutting_down: false,
        }
    }

    pub(crate) fn next_dispatch_id(&mut self) -> u64 {
        let id = self.next_dispatch_id;
        self.next_dispatch_id = self.next_dispatch_id.saturating_add(1);
        id
    }

    pub(crate) fn mark_run_dispatches_cancelled(&mut self, run_id: &RunId) {
        for (dispatch_id, work) in &self.in_flight {
            if work.run_id.as_ref() == Some(run_id) {
                self.cancelled_dispatches.insert(*dispatch_id);
            }
        }
    }

    pub(crate) fn mark_all_dispatches_cancelled(&mut self) {
        for dispatch_id in self.in_flight.keys() {
            self.cancelled_dispatches.insert(*dispatch_id);
        }
    }

    pub(crate) fn should_stop_now(&self) -> bool {
        self.shutting_down && self.in_flight.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolSync {
    Idle,
    Loading,
    Invalidated,
}

impl ToolSync {
    pub(crate) fn invalidate(&mut self) {
        if *self == Self::Loading {
            *self = Self::Invalidated;
        }
    }

    pub(crate) fn needs_retry(&mut self) -> bool {
        std::mem::replace(self, Self::Idle) == Self::Invalidated
    }
}

#[cfg(test)]
mod tool_sync_tests {
    use super::ToolSync;
    #[test]
    fn changes_during_refresh_require_one_followup() {
        let mut state = ToolSync::Loading;
        state.invalidate();
        state.invalidate();
        assert!(state.needs_retry());
        assert_eq!(state, ToolSync::Idle);
        state = ToolSync::Loading;
        assert!(!state.needs_retry());
    }
}
