//! Ordered four-stage kernel module assembly and rollback-on-failure.

use std::sync::Arc;

use tracing::{info, warn};
use vela_bus::{BusHandle, BusRuntime};
use vela_config::{ConfigHandle, ConfigLoader, ConfigState, ProcessEnv, spawn_config_module};
use vela_context::{ContextHandle, spawn_context_module};
use vela_gateway::{GatewayHandle, spawn_gateway_module};
use vela_mcp::{McpHandle, McpModuleConfig, spawn_mcp_module};
use vela_model::{ModelHandle, spawn_model_module};
use vela_orchestrator::{OrchestratorHandle, spawn_orchestrator_module};
use vela_policy::{PolicyHandle, spawn_policy_module};
use vela_session::{SessionHandle, spawn_session_module};
use vela_skill::{SkillModuleConfig, spawn_skill_module};
use vela_tool::{ToolHandle, spawn_tool_module};

use super::shutdown::shutdown_runtime;
use crate::config::{
    ConfigCheckReport, CorePathsReport, MappedModuleConfigs, VelaOptions, build_module_configs,
    resolve_options_working_directory, resolve_sqlite_db_path,
};
use crate::error::VelaError;
use crate::metrics::VelaMetricsSnapshot;

pub(crate) struct CoreModuleHandles {
    pub(crate) config: ConfigHandle,
    pub(crate) session: SessionHandle,
    pub(crate) tool: ToolHandle,
    pub(crate) mcp: McpHandle,
    pub(crate) model: ModelHandle,
    pub(crate) policy: PolicyHandle,
    pub(crate) context: ContextHandle,
    pub(crate) orchestrator: OrchestratorHandle,
    pub(crate) gateway: GatewayHandle,
}

impl CoreModuleHandles {
    pub(crate) fn snapshot(&self, bus: &BusHandle) -> VelaMetricsSnapshot {
        VelaMetricsSnapshot {
            bus: bus.metrics(),
            config: self.config.metrics(),
            session: self.session.metrics(),
            tool: self.tool.metrics(),
            model: self.model.metrics(),
            policy: self.policy.metrics(),
            context: self.context.metrics(),
            orchestrator: self.orchestrator.metrics(),
            gateway: self.gateway.metrics(),
        }
    }
}

pub(crate) struct BootedKernel {
    pub(crate) runtime: BusRuntime,
    pub(crate) bus: BusHandle,
    pub(crate) handles: CoreModuleHandles,
}

pub(crate) fn resolve_core_paths(mut options: VelaOptions) -> Result<CorePathsReport, VelaError> {
    let working_directory = resolve_options_working_directory(&options)?;
    let session_db_override = options.session_db_path.take();
    let explicit_backend = options.session_backend;
    let env = options.env.take().unwrap_or_else(|| Arc::new(ProcessEnv));
    let overrides = options.into_config_overrides(working_directory.clone());
    let loader = ConfigLoader::new(overrides, Arc::clone(&env));
    let paths = loader.resolved_paths();

    let existing_state = loader.load().ok();
    let session_backend = existing_state
        .as_ref()
        .map(|state| state.session.backend)
        .or(explicit_backend)
        .unwrap_or_default();
    let config_data_dir = existing_state
        .as_ref()
        .and_then(|state| state.session.data_dir.as_deref());
    let session_db_path = match session_backend {
        vela_config::SessionBackend::InMemory => None,
        vela_config::SessionBackend::Sqlite => resolve_sqlite_db_path(
            session_db_override.as_deref(),
            config_data_dir,
            env.as_ref(),
        )
        .ok(),
    };

    Ok(CorePathsReport {
        working_directory,
        user_core_config: paths.user_global,
        user_core_config_required: paths.user_global_required,
        global_config_dir: paths.global_config_dir,
        companions: paths.companions,
        project_core_config: paths.project_local,
        session_backend,
        session_db_path,
    })
}

pub(crate) fn check_core_config(mut options: VelaOptions) -> Result<ConfigCheckReport, VelaError> {
    let working_directory = resolve_options_working_directory(&options)?;
    let session_db_override = options.session_db_path.take();
    let env = options.env.take().unwrap_or_else(|| Arc::new(ProcessEnv));
    let overrides = options.into_config_overrides(working_directory.clone());
    let loader = ConfigLoader::new(overrides, Arc::clone(&env));
    let paths = loader.resolved_paths();
    let state = loader.load()?;

    let _mapped = build_module_configs(
        session_db_override.as_deref(),
        &working_directory,
        &state,
        env.as_ref(),
    )?;
    let session_db_path = match state.session.backend {
        vela_config::SessionBackend::InMemory => None,
        vela_config::SessionBackend::Sqlite => Some(resolve_sqlite_db_path(
            session_db_override.as_deref(),
            state.session.data_dir.as_deref(),
            env.as_ref(),
        )?),
    };
    let web_search = match &state.web_search {
        vela_protocol::contracts::config::WebSearchConfig::Hosted => "hosted".to_owned(),
        vela_protocol::contracts::config::WebSearchConfig::Off => "off".to_owned(),
        vela_protocol::contracts::config::WebSearchConfig::Tool {
            model: Some(model),
            timeout_ms,
        } => {
            format!("tool ({model}, {timeout_ms}ms)")
        }
        vela_protocol::contracts::config::WebSearchConfig::Tool {
            model: None,
            timeout_ms,
        } => {
            format!("tool (session model, {timeout_ms}ms)")
        }
    };
    let mcp_servers = state
        .extensions
        .mcp_servers
        .iter()
        .map(|(name, cfg)| (name.clone(), cfg.enabled))
        .collect();

    Ok(ConfigCheckReport {
        paths: CorePathsReport {
            working_directory,
            user_core_config: paths.user_global,
            user_core_config_required: paths.user_global_required,
            global_config_dir: paths.global_config_dir,
            companions: paths.companions,
            project_core_config: paths.project_local,
            session_backend: state.session.backend,
            session_db_path,
        },
        diagnostic: state.redacted_diagnostic(),
        policy_mode: state.core.policy_mode,
        log_level: state.core.log_level,
        web_search,
        mcp_servers,
        skill_dirs: state.extensions.skill_dirs,
    })
}

pub(crate) fn boot_kernel(mut options: VelaOptions) -> Result<BootedKernel, VelaError> {
    let working_directory = resolve_options_working_directory(&options)?;
    let session_db_path = options.session_db_path.take();
    let shutdown_grace = options.shutdown_grace;
    let rebuild_config = options.rebuild_config;
    let env = options.env.take().unwrap_or_else(|| Arc::new(ProcessEnv));
    let overrides = options.into_config_overrides(working_directory.clone());
    let loader = ConfigLoader::new(overrides, Arc::clone(&env));
    let initial_state = if rebuild_config {
        let report = loader.rebuild_global_config()?;
        info!(
            path = %report.config_path.display(),
            backup = ?report.backup_path,
            companions = ?report.companion_backups,
            "reset user-global configuration and selections"
        );
        let (state, skipped_project) = loader.load_ignoring_invalid_project()?;
        if let Some(err) = skipped_project {
            warn!(
                location = %err.location,
                message = %err.message,
                "skipped invalid workspace .vela/core.toml during --rebuild-config boot"
            );
        }
        state
    } else {
        loader.load()?
    };

    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(|key| env.get_var(key))
        .find(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from);
    let mapped = build_module_configs(
        session_db_path.as_deref(),
        &working_directory,
        &initial_state,
        env.as_ref(),
    )?;
    let mut runtime = BusRuntime::new(BusHandle::new());

    let skill_config = SkillModuleConfig::new(
        home,
        working_directory,
        initial_state.extensions.skill_dirs.clone(),
    );
    let _skill = spawn_skill_module(&mut runtime, skill_config)?;
    match mount_all_modules(&mut runtime, loader, initial_state, mapped) {
        Ok(handles) => {
            let bus = runtime.bus();
            info!(
                modules = runtime.module_count(),
                "vela core kernel booted cleanly"
            );
            Ok(BootedKernel {
                runtime,
                bus,
                handles,
            })
        }
        Err(err) => {
            warn!(error = %err, "vela core boot failed mid-assembly; rolling back mounted modules");
            let _ = shutdown_runtime(&mut runtime, shutdown_grace);
            Err(err)
        }
    }
}

fn mount_all_modules(
    runtime: &mut BusRuntime,
    loader: ConfigLoader,
    initial_state: ConfigState,
    mapped: MappedModuleConfigs,
) -> Result<CoreModuleHandles, VelaError> {
    let servers = initial_state.extensions.mcp_servers.clone();
    // Stage 1: Passive foundation (Config -> Session with SQLite WAL & crash reconciliation).
    let config = spawn_config_module(runtime, loader, initial_state)?;
    let session = spawn_session_module(runtime, &mapped.session)?;

    // Stage 2: Active capability providers (must precede Policy/Context startup warmups).
    let tool = spawn_tool_module(runtime, mapped.tool, Vec::new())?;
    let mcp = spawn_mcp_module(runtime, McpModuleConfig::new(servers))?;
    let model = spawn_model_module(runtime, mapped.model, mapped.initial_providers)?;

    // Stage 3: Active guardrails, context, orchestration, and hidden in-process gateway.
    let policy = spawn_policy_module(runtime, mapped.policy, mapped.initial_policy)?;
    let context = spawn_context_module(runtime, mapped.context, mapped.initial_context)?;
    let orchestrator = spawn_orchestrator_module(runtime, mapped.orchestrator)?;
    let gateway = spawn_gateway_module(runtime, mapped.gateway)?;

    Ok(CoreModuleHandles {
        config,
        session,
        tool,
        mcp,
        model,
        policy,
        context,
        orchestrator,
        gateway,
    })
}
