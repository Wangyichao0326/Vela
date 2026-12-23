//! Top-level [`VelaCore`] host lifecycle, direct `vela-protocol` RPC, and graceful shutdown.

mod bootstrap;
mod shutdown;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use vela_bus::{BusHandle, BusRuntime, ShutdownReport};
use vela_protocol::contracts::config::{
    ConfigListProfiles, ConfigReload, ConfigReloadReply, ProfileSummary,
};
use vela_protocol::contracts::orchestrator::SessionTrash;
use vela_protocol::contracts::session::{ListScope, SessionList, SessionMeta};
use vela_protocol::contracts::session_folder::FolderFilter;
use vela_protocol::contracts::tool::READ_SKILL_PAGE;
use vela_protocol::{Command, Envelope, SessionId, TraceContext};

use bootstrap::{CoreModuleHandles, boot_kernel, check_core_config, resolve_core_paths};
use shutdown::shutdown_runtime;

use crate::client::VelaClient;
use crate::config::{ShutdownGraceConfig, VelaOptions};
use crate::error::VelaError;
use crate::metrics::VelaMetricsSnapshot;

/// Default timeout used by high-level management convenience methods on [`VelaCore`].
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_SESSION_LIST_LIMIT: usize = 100;

static CORE_IN_USE: AtomicBool = AtomicBool::new(false);

struct CoreInstanceGuard;

impl CoreInstanceGuard {
    fn acquire() -> Result<Self, VelaError> {
        CORE_IN_USE
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| VelaError::CoreAlreadyRunning)?;
        Ok(Self)
    }
}

impl Drop for CoreInstanceGuard {
    fn drop(&mut self) {
        CORE_IN_USE.store(false, Ordering::Release);
    }
}

/// Assembled single-process Vela kernel host exposing typed `vela-protocol` interfaces
/// for in-process TUI/GUI frontends and integration harnesses.
pub struct VelaCore {
    runtime: Option<BusRuntime>,
    bus: BusHandle,
    handles: CoreModuleHandles,
    grace: ShutdownGraceConfig,
    // Drop this after the runtime and module handles have been released.
    _instance_guard: CoreInstanceGuard,
}

impl std::fmt::Debug for VelaCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VelaCore")
            .field("active", &self.runtime.is_some())
            .field("grace", &self.grace)
            .finish_non_exhaustive()
    }
}

impl VelaCore {
    /// Synchronously loads configuration, mounts kernel modules in dependency order,
    /// and returns a ready [`VelaCore`] instance.
    ///
    /// A process can have one core at a time. It can boot again after the previous core shuts down.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::CoreAlreadyRunning`] if a core is starting, running, or shutting down.
    /// Configuration, path resolution, and module startup errors are returned after any partially
    /// mounted modules have been shut down.
    pub fn boot(options: VelaOptions) -> Result<Self, VelaError> {
        let instance_guard = CoreInstanceGuard::acquire()?;
        let grace = options.shutdown_grace;
        let booted = boot_kernel(options)?;
        Ok(Self {
            runtime: Some(booted.runtime),
            bus: booted.bus,
            handles: booted.handles,
            grace,
            _instance_guard: instance_guard,
        })
    }

    /// Resolves effective workspace, config, and session storage paths without starting the kernel.
    ///
    /// # Errors
    /// Returns [`VelaError::Startup`] if the working directory cannot be resolved.
    pub fn resolve_paths(options: VelaOptions) -> Result<crate::CorePathsReport, VelaError> {
        resolve_core_paths(options)
    }

    /// Validates configuration files and module mapping without mounting runtime modules.
    ///
    /// # Errors
    /// Returns [`VelaError::Config`] or [`VelaError::Startup`] on invalid configuration or paths.
    pub fn check_config(options: VelaOptions) -> Result<crate::ConfigCheckReport, VelaError> {
        check_core_config(options)
    }

    /// Opens a zero-serialization in-process [`VelaClient`] for streaming runs, approvals,
    /// and root-session event subscriptions.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::ShuttingDown`] if the core is already stopping, or [`VelaError::Bus`]
    /// if the underlying connection channel fails to initialize.
    pub fn open_client(&self) -> Result<VelaClient, VelaError> {
        if self.runtime.is_none() {
            return Err(VelaError::ShuttingDown);
        }
        let inner = self.handles.gateway.open_cli_connection()?;
        Ok(VelaClient::from_gateway(inner))
    }

    /// Lists configured non-sensitive agent profiles.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError`] if the bus request times out or configuration querying fails.
    pub async fn list_profiles(&self) -> Result<Vec<ProfileSummary>, VelaError> {
        Ok(self
            .request_async(ConfigListProfiles, DEFAULT_REQUEST_TIMEOUT)
            .await??)
    }

    /// Lists active root sessions ordered by most recently updated (up to 100 entries).
    ///
    /// # Errors
    ///
    /// Returns [`VelaError`] if the bus request times out or session storage fails.
    pub async fn list_sessions(&self) -> Result<Vec<SessionMeta>, VelaError> {
        let cmd = SessionList {
            folder_id: FolderFilter::default(),
            scope: ListScope::Active,
            include_sub_sessions: false,
            limit: DEFAULT_SESSION_LIST_LIMIT,
            offset: 0,
        };
        Ok(self.request_async(cmd, DEFAULT_REQUEST_TIMEOUT).await??)
    }

    /// Soft-deletes a session through `Orchestrator`'s exclusive lock gate.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError`] if the session has an active run/lock, does not exist, or IO fails.
    pub async fn trash_session(&self, session_id: SessionId) -> Result<(), VelaError> {
        self.request_async(SessionTrash { session_id }, DEFAULT_REQUEST_TIMEOUT)
            .await??;
        Ok(())
    }

    /// Triggers an atomic configuration hot-reload and returns the new revision summary.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Config`] if reloading or validating the updated files fails
    /// (preserving the previous valid configuration snapshot).
    pub async fn reload_config(&self) -> Result<ConfigReloadReply, VelaError> {
        let result = self
            .request_async(ConfigReload, DEFAULT_REQUEST_TIMEOUT)
            .await??;
        let (revision, servers) = self
            .request_async(
                vela_protocol::contracts::mcp::ConfigGetMcpServers,
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await?;
        self.handles.mcp.apply(revision, servers).await?;
        self.reload_skills().await?;
        Ok(result)
    }

    /// Rescan skills without reloading the rest of the configuration.
    ///
    /// # Errors
    /// Returns a bus error if the background scan cannot complete.
    pub fn reload_skills(&self) -> impl Future<Output = Result<(), VelaError>> + use<> {
        let bus = self.bus.clone();
        async move {
            tokio::task::spawn_blocking(move || -> Result<(), VelaError> {
                bus.send_command_wait(
                    Envelope::new(
                        TraceContext::new(),
                        vela_protocol::contracts::skill::SkillReload,
                    ),
                    DEFAULT_REQUEST_TIMEOUT,
                )??;
                Ok(())
            })
            .await
            .map_err(|_| VelaError::ShuttingDown)?
        }
    }

    /// Sends a typed `vela-protocol` [`Command`] directly to its registered module handler and
    /// blocks up to `timeout` for the reply.
    ///
    /// Intended for synchronous callers and setup/teardown code; async frontends running on a
    /// Tokio runtime should prefer [`Self::request_async`].
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::ShuttingDown`] if stopping, or [`VelaError::Bus`] on routing,
    /// backpressure, or reply timeout errors.
    pub fn request<C: Command>(&self, cmd: C, timeout: Duration) -> Result<C::Reply, VelaError> {
        if self.runtime.is_none() {
            return Err(VelaError::ShuttingDown);
        }
        let reply = self
            .bus
            .send_command_wait(Envelope::new(TraceContext::new(), cmd), timeout)?;
        Ok(reply)
    }

    /// Async-friendly wrapper around [`Self::request`] that executes the blocking wait on Tokio's
    /// blocking pool so frontend UI event loops never stall.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::ShuttingDown`] if stopping or the blocking task is cancelled, or
    /// [`VelaError::Bus`] if command delivery or reply waiting fails.
    pub fn request_async<C: Command>(
        &self,
        cmd: C,
        timeout: Duration,
    ) -> impl Future<Output = Result<C::Reply, VelaError>> + use<C> {
        // A pending frontend request must not keep the kernel alive during shutdown.
        let bus = self.runtime.as_ref().map(|_| self.bus.clone());
        async move {
            let bus = bus.ok_or(VelaError::ShuttingDown)?;
            tokio::task::spawn_blocking(move || {
                bus.send_command_wait(Envelope::new(TraceContext::new(), cmd), timeout)
            })
            .await
            .map_err(|_| VelaError::ShuttingDown)?
            .map_err(VelaError::from)
        }
    }

    /// Receive a signal when Config refreshes model presets or their status.
    /// Read the current model management view with `ConfigGetModels`.
    #[must_use]
    pub fn watch_preset_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.handles.config.watch_preset_changes()
    }

    /// Returns a point-in-time read-only observability snapshot across `Bus` and instrumented modules.
    #[must_use]
    pub fn metrics(&self) -> VelaMetricsSnapshot {
        self.handles.snapshot(&self.bus)
    }

    /// Performs two-phase graceful shutdown (`Active` modules first, `Passive` storage/config
    /// second) using the configured [`ShutdownGraceConfig`].
    #[must_use]
    pub fn shutdown(self) -> ShutdownReport {
        let grace = self.grace;
        self.shutdown_with_grace(grace.active, grace.passive)
    }

    /// Performs two-phase graceful shutdown using explicit `active` and `passive` grace timeouts.
    #[must_use]
    pub fn shutdown_with_grace(mut self, active: Duration, passive: Duration) -> ShutdownReport {
        self.shutdown_inner(ShutdownGraceConfig { active, passive })
    }

    fn shutdown_inner(&mut self, grace: ShutdownGraceConfig) -> ShutdownReport {
        match self.runtime.as_mut() {
            Some(rt) => {
                let report = shutdown_runtime(rt, grace);
                self.runtime = None;
                report
            }
            None => ShutdownReport::default(),
        }
    }
}

impl Drop for VelaCore {
    fn drop(&mut self) {
        if self.runtime.is_some() {
            let _ = self.shutdown_inner(self.grace);
        }
    }
}

impl VelaCore {
    /// List resources, list prompts or expand a user-selected prompt for review.
    ///
    /// # Errors
    /// Returns a profile resolution, transport or content error.
    pub fn browse_mcp(
        &self,
        profile_id: Option<vela_protocol::ProfileId>,
        request: vela_protocol::contracts::mcp::Browse,
    ) -> impl Future<Output = Result<vela_protocol::contracts::mcp::Page, VelaError>> + use<> {
        use vela_protocol::contracts::{config::ConfigGetProfile, mcp::McpBrowse};
        let bus = self.bus.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let profile = bus.send_command_wait(
                    Envelope::new(TraceContext::new(), ConfigGetProfile { profile_id }),
                    DEFAULT_REQUEST_TIMEOUT,
                )??;
                let command = McpBrowse {
                    request,
                    filter: profile.tool_allowlist,
                };
                bus.send_command_wait(
                    Envelope::new(TraceContext::new(), command),
                    Duration::from_secs(12),
                )?
                .map_err(VelaError::Mcp)
            })
            .await
            .map_err(|_| VelaError::ShuttingDown)?
        }
    }

    /// Live status without command arguments, environment variables or credentials.
    #[must_use]
    pub fn mcp_servers(&self) -> std::collections::BTreeMap<String, crate::McpServerState> {
        self.handles.mcp.states()
    }

    /// Connection failures and retry schedules, with no launch arguments.
    #[must_use]
    pub fn mcp_diagnostics(&self) -> std::collections::BTreeMap<String, crate::McpStatus> {
        self.handles.mcp.diagnostics()
    }

    /// Temporarily start or stop a configured service without editing its settings.
    #[must_use]
    pub fn set_mcp_running(&self, server: &str, running: bool) -> bool {
        self.handles.mcp.set_running(server, running)
    }

    /// Schedule a retry for an offline server.
    #[must_use]
    pub fn retry_mcp(&self, server: &str) -> bool {
        self.handles.mcp.retry(server)
    }
}

/// Filtered extension data with no credentials or launch parameters.
pub struct ExtensionCatalog {
    /// Skills readable by the profile.
    pub skills: Vec<vela_protocol::contracts::config::SkillSummary>,
    /// Local detail rows, including disabled skills and activation mode.
    pub skill_details: Vec<vela_protocol::contracts::skill::SkillDiagnostic>,
    /// Local discovery and shadowing issues.
    pub skill_diagnostics: Vec<vela_protocol::contracts::skill::SkillDiagnostic>,
    /// MCP tools allowed by the profile.
    pub tools: Vec<vela_protocol::ToolSchema>,
    /// Current connection states.
    pub servers: std::collections::BTreeMap<String, crate::McpServerState>,
}

impl VelaCore {
    /// Fetch a lightweight catalog without holding the kernel open during shutdown.
    ///
    /// # Errors
    /// Returns the underlying bus or profile resolution error.
    pub fn extension_catalog(
        &self,
        profile_id: Option<vela_protocol::ProfileId>,
    ) -> impl Future<Output = Result<ExtensionCatalog, VelaError>> + use<> {
        use vela_protocol::contracts::config::ConfigGetProfile;
        use vela_protocol::contracts::skill::SkillList;
        use vela_protocol::contracts::tool::ToolList;
        let bus = self.bus.clone();
        let servers = self.mcp_servers();
        async move {
            tokio::task::spawn_blocking(move || {
                let profile = bus.send_command_wait(
                    Envelope::new(TraceContext::new(), ConfigGetProfile { profile_id }),
                    DEFAULT_REQUEST_TIMEOUT,
                )??;
                let mut skills = Vec::new();
                let mut skill_diagnostics = Vec::new();
                let mut skill_details = Vec::new();
                if profile.tool_allowlist.allows(READ_SKILL_PAGE) {
                    let (index, settings) = bus.send_command_wait(
                        Envelope::new(TraceContext::new(), SkillList),
                        DEFAULT_REQUEST_TIMEOUT,
                    )?;
                    skill_diagnostics.clone_from(&index.diagnostics);
                    for skill in index
                        .skills
                        .iter()
                        .filter(|s| profile.tool_allowlist.allows(&format!("skill:{}", s.name)))
                    {
                        let meta = &index.metadata[&skill.name];
                        let enabled = !settings.disabled.contains(&skill.name);
                        let automatic = (!meta.project || settings.trust_project)
                            && profile.tool_allowlist.allows("activate_skill");
                        let mode = if !enabled {
                            "disabled"
                        } else if automatic {
                            "auto"
                        } else {
                            "explicit"
                        };
                        let origin = if meta.project { "project" } else { "user" };
                        let mut reason = format!("{origin} · {mode}");
                        for (key, value) in [
                            ("compatibility", &meta.compatibility),
                            ("allowed-tools", &meta.allowed_tools),
                        ] {
                            if let Some(value) = value {
                                use std::fmt::Write;
                                let _ = write!(reason, " · {key}={value}");
                            }
                        }
                        skill_details.push(vela_protocol::contracts::skill::SkillDiagnostic {
                            path: skill.path.clone(),
                            reason,
                        });
                        if enabled {
                            skills.push(skill.clone());
                        }
                    }
                }
                let list = ToolList {
                    filter: Some(profile.tool_allowlist),
                };
                let tools = bus
                    .send_command_wait(
                        Envelope::new(TraceContext::new(), list),
                        DEFAULT_REQUEST_TIMEOUT,
                    )??
                    .into_iter()
                    .filter(|t| t.schema.name.starts_with("mcp__"))
                    .map(|t| t.schema)
                    .collect();
                Ok(ExtensionCatalog {
                    skills,
                    skill_details,
                    skill_diagnostics,
                    tools,
                    servers,
                })
            })
            .await
            .map_err(|_| VelaError::ShuttingDown)?
        }
    }
}
