//! Maps [`ConfigState`] and [`VelaOptions`] into per-module startup configs.

use std::path::Path;

use vela_config::{ConfigState, EnvSource, SessionBackend, SqliteSynchronous};
use vela_context::ContextModuleConfig;
use vela_gateway::GatewayModuleConfig;
use vela_model::ModelModuleConfig;
use vela_orchestrator::OrchestratorModuleConfig;
use vela_policy::PolicyModuleConfig;
use vela_protocol::contracts::config::{ContextConfig, PolicyStaticConfig, ProviderSnapshot};
use vela_session::{SessionModuleConfig, SessionSyncMode};
use vela_tool::ToolModuleConfig;

use super::VelaOptions;
use super::paths::{resolve_sqlite_db_path, resolve_working_directory};
use crate::error::VelaError;

pub(crate) struct MappedModuleConfigs {
    pub(crate) session: SessionModuleConfig,
    pub(crate) tool: ToolModuleConfig,
    pub(crate) model: ModelModuleConfig,
    pub(crate) initial_providers: ProviderSnapshot,
    pub(crate) policy: PolicyModuleConfig,
    pub(crate) initial_policy: PolicyStaticConfig,
    pub(crate) context: ContextModuleConfig,
    pub(crate) initial_context: ContextConfig,
    pub(crate) orchestrator: OrchestratorModuleConfig,
    pub(crate) gateway: GatewayModuleConfig,
}

pub(crate) fn resolve_options_working_directory(
    options: &VelaOptions,
) -> Result<std::path::PathBuf, VelaError> {
    resolve_working_directory(options.working_directory.as_deref())
}

pub(crate) fn build_module_configs(
    session_db_path: Option<&Path>,
    working_directory: &Path,
    state: &ConfigState,
    env: &dyn EnvSource,
) -> Result<MappedModuleConfigs, VelaError> {
    let session = map_session_config(session_db_path, working_directory, state, env)?;
    let tool = ToolModuleConfig::new(working_directory)
        .with_timeouts(
            state.extensions.default_tool_timeout_ms,
            state.extensions.max_tool_timeout_ms,
        )
        .with_web_search_hosted(matches!(
            state.web_search,
            vela_protocol::contracts::config::WebSearchConfig::Hosted
        ));
    let orchestrator = map_orchestrator_config(state);
    let gateway = map_gateway_config(state);

    Ok(MappedModuleConfigs {
        session,
        tool,
        model: ModelModuleConfig::default(),
        initial_providers: state.provider_snapshot(),
        policy: PolicyModuleConfig::default(),
        initial_policy: state.policy.clone(),
        context: ContextModuleConfig::default(),
        initial_context: state.context.clone(),
        orchestrator,
        gateway,
    })
}

fn map_session_config(
    session_db_path: Option<&Path>,
    working_directory: &Path,
    state: &ConfigState,
    env: &dyn EnvSource,
) -> Result<SessionModuleConfig, VelaError> {
    let sync_mode = match state.session.sqlite_synchronous {
        SqliteSynchronous::Normal => SessionSyncMode::Normal,
        SqliteSynchronous::Full => SessionSyncMode::Full,
    };

    match state.session.backend {
        SessionBackend::InMemory => Ok(SessionModuleConfig::in_memory(working_directory)),
        SessionBackend::Sqlite => {
            let db_path =
                resolve_sqlite_db_path(session_db_path, state.session.data_dir.as_deref(), env)?;
            Ok(SessionModuleConfig::sqlite(db_path, working_directory).with_sync_mode(sync_mode))
        }
    }
}

fn map_orchestrator_config(state: &ConfigState) -> OrchestratorModuleConfig {
    OrchestratorModuleConfig {
        prepare_skills: true,
        global_policy_mode: state.core.policy_mode,
        max_concurrent_subagents_per_step: state.core.max_concurrent_subagents_per_step,
        max_active_runs: state.core.max_active_runs,
        subagent_profile: state.core.subagent_profile.clone(),
        hybrid: state.hybrid.clone(),
        ..OrchestratorModuleConfig::default()
    }
}

fn map_gateway_config(state: &ConfigState) -> GatewayModuleConfig {
    let mut cfg = GatewayModuleConfig::cli_only();
    cfg.max_frame_bytes = state.gateway.max_frame_bytes;
    cfg.connection_queue_capacity = state.gateway.connection_queue_capacity;
    cfg
}
