//! Bus-mounted `Config` module lifecycle and main-loop state container.

use std::collections::VecDeque;
use std::sync::Arc;

use tracing::warn;
use vela_bus::{BusRuntime, ModuleId, ModuleSpec, ReplyHandle};
use vela_protocol::contracts::config::{
    ConfigReloadError, ConfigReloadReply, ConfiguredModels, GlobalPolicyMode, ModelPresets,
    PresetError, PresetSyncStatus,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::{BusError, PolicyMode};

use crate::auth::AuthStore;
use crate::files::CompanionPaths;
use crate::handle::ConfigHandle;
use crate::handlers::register_handlers;
use crate::loader::ConfigLoader;
use crate::metrics::ConfigMetrics;
use crate::state::ConfigState;
use crate::worker::ConfigWorker;

/// Canonical `Bus` module identifier for the `Config` service.
pub const CONFIG_MODULE_ID: &str = "config";

pub(crate) type PolicyModeWaiter = ReplyHandle<Result<GlobalPolicyMode, ConfigReloadError>>;

pub(crate) enum EditWaiter {
    Models(ReplyHandle<Result<ConfiguredModels, ConfigReloadError>>),
    PolicyMode(PolicyModeWaiter),
}

#[derive(Default)]
pub(crate) enum ReloadLifecycle {
    #[default]
    Idle,
    InFlight {
        active_waiters: Vec<ReplyHandle<Result<ConfigReloadReply, ConfigReloadError>>>,
        edit_waiter: Option<EditWaiter>,
        queued_waiters: Vec<ReplyHandle<Result<ConfigReloadReply, ConfigReloadError>>>,
        rerun_requested: bool,
    },
}

pub(crate) struct ConfigServiceState {
    pub(crate) snapshot: Arc<ConfigState>,
    /// Oldest configuration revision whose model and profile bindings are still current.
    pub(crate) model_revision: u64,
    pub(crate) metrics: Arc<ConfigMetrics>,
    pub(crate) reload: ReloadLifecycle,
    pub(crate) queued_policy_modes: VecDeque<(PolicyMode, PolicyModeWaiter)>,
    pub(crate) shutting_down: bool,
    pub(crate) worker: ConfigWorker,
    pub(crate) auth_store: Option<AuthStore>,
    pub(crate) presets: Arc<ModelPresets>,
    pub(crate) sync_status: PresetSyncStatus,
    pub(crate) preset_changes: tokio::sync::watch::Sender<()>,
    pub(crate) refresh_waiters: Vec<ReplyHandle<Result<PresetSyncStatus, PresetError>>>,
}

impl ConfigServiceState {
    pub(crate) fn models(&self) -> ConfiguredModels {
        self.snapshot
            .configured_models(self.presets.clone(), self.sync_status.clone())
    }
}

/// Spawns the `Config` module onto [`BusRuntime`] in [`ShutdownPhase::Passive`].
///
/// The caller should first load and validate `initial_state` synchronously via [`ConfigLoader::load`]
/// during startup assembly so all downstream modules receive validated initial snapshots.
///
/// # Errors
///
/// Returns [`BusError`] if a `config` module is already mounted or spawning the OS thread fails.
pub fn spawn_config_module(
    runtime: &mut BusRuntime,
    loader: ConfigLoader,
    initial_state: ConfigState,
) -> Result<ConfigHandle, BusError> {
    mount(
        runtime,
        loader,
        initial_state,
        crate::remote::SOURCE.to_owned(),
    )
}

pub(crate) fn mount(
    runtime: &mut BusRuntime,
    loader: ConfigLoader,
    initial_state: ConfigState,
    url: String,
) -> Result<ConfigHandle, BusError> {
    let module_id = ModuleId::new(CONFIG_MODULE_ID)?;
    let (inputs, data) = crate::worker::PresetInputs::open(&loader, initial_state.clone());
    let (updates, preset_changes) = tokio::sync::watch::channel(());
    let metrics = Arc::new(ConfigMetrics::new(&initial_state));
    let metrics_ref = Arc::clone(&metrics);
    let spec = ModuleSpec::new(module_id.clone(), ShutdownPhase::Passive);

    let auth_store = loader
        .resolve_global_config_path()
        .map(|(core_path, _)| AuthStore::new(CompanionPaths::for_config(&core_path).auth));
    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        let worker = ConfigWorker::spawn(
            (bus.clone(), mailbox.clone()),
            loader,
            inputs,
            url,
            auth_store.clone(),
        );
        let mut state = ConfigServiceState {
            model_revision: initial_state.revision,
            snapshot: Arc::new(initial_state),
            metrics: metrics_ref,
            reload: ReloadLifecycle::Idle,
            queued_policy_modes: VecDeque::new(),
            shutting_down: false,
            worker,
            auth_store,
            presets: Arc::default(),
            sync_status: PresetSyncStatus::default(),
            preset_changes: updates,
            refresh_waiters: Vec::new(),
        };
        state.install_presets(data, false);
        if let Err(err) = register_handlers(bus, &module_id, mailbox, table) {
            warn!(error = %err, "failed to register one or more config bus routes");
            state.shutting_down = true;
        }
        state
    })?;

    Ok(ConfigHandle {
        mailbox,
        preset_changes,
        metrics,
    })
}
