//! Lock-free `ToolRegistry`, Mode A handler contract, and pre-compiled `JsonSchema` validation.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use jsonschema::Validator;
use tokio_util::sync::CancellationToken;
use vela_bus::BusHandle;
use vela_protocol::contracts::tool::ToolException;
use vela_protocol::contracts::tool::{
    ToolDescriptorSummary, ToolExecutionMode, ToolRegister, ToolRegisterError, ToolUnregisterTarget,
};
use vela_protocol::{
    Envelope, JsonValue, ModelFacingError, Opcode, RunId, ToolArguments, ToolCall, ToolCallId,
    ToolExposure, ToolFilter, ToolOutcome, ToolRiskLevel, ToolSchema, TraceContext,
};

use crate::config::ToolLimits;

/// Execution context passed into a Mode A tool handler.
#[derive(Debug, Clone)]
pub struct ModeAToolContext {
    /// Canonical or configured working directory directory.
    pub working_directory: PathBuf,
    /// Active profile allowlist (used by `discover_tools`).
    pub tool_allowlist: ToolFilter,
    /// Cooperative cancellation token (cancelled on run cancel or timeout).
    pub cancellation: CancellationToken,
    /// Effective timeout budget for this invocation.
    pub timeout: Duration,
    /// Resource and output caps.
    pub limits: ToolLimits,
    /// Active run that owns this invocation, when one exists.
    pub(crate) run_id: Option<RunId>,
    /// Optional live event publisher available to built-in tools.
    pub(crate) events: Option<ToolEventPublisher>,
}

#[derive(Clone)]
pub(crate) struct ToolEventPublisher {
    bus: BusHandle,
    trace: TraceContext,
    call_id: ToolCallId,
}

impl std::fmt::Debug for ToolEventPublisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolEventPublisher")
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}

impl ToolEventPublisher {
    pub(crate) fn new(bus: BusHandle, trace: TraceContext, call_id: ToolCallId) -> Self {
        Self {
            bus,
            trace,
            call_id,
        }
    }

    pub(crate) fn shell_exception(&self, execution_id: &str, details: &str) {
        self.bus.publish_event(&Envelope::new(
            self.trace.clone(),
            ToolException {
                tool_call_id: self.call_id.clone(),
                tool_name: "shell".to_owned(),
                execution_id: execution_id.to_owned(),
                kind: "shell_suspected_stall".to_owned(),
                details: details.to_owned(),
            },
        ));
    }
}

/// Boxed `'static` future returned by Mode A tool handlers.
pub type ModeAToolFuture = Pin<Box<dyn Future<Output = ToolOutcome> + Send>>;

/// Asynchronous handler implemented by in-process Mode A tools.
pub trait ModeAToolHandler: Send + Sync {
    /// Executes the tool using pre-validated JSON arguments and execution context.
    fn invoke(&self, args: JsonValue, ctx: ModeAToolContext) -> ModeAToolFuture;
}

/// How the effective timeout of an invocation is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeoutPolicy {
    /// Budget the call: the tool default (else the registry default), clamped to the ceiling.
    ///
    /// Used by tools that hold a worker thread or an `in_flight` slot, where a hung call leaks
    /// resources.
    #[default]
    Budget,
    /// Run until cancelled, bounded only by the absolute ceiling as a wedged-run backstop.
    ///
    /// Used by `shell`, whose process group is cheap to hold and always killable.
    Backstop,
}

/// Specification for registering an in-process Mode A tool.
#[derive(Clone)]
pub struct ModeAToolRegistration {
    /// Tool JSON Schema and description.
    pub schema: ToolSchema,
    /// Risk classification.
    pub risk_level: ToolRiskLevel,
    /// Exposure tier controlling whether and how the tool is shown to the model.
    pub exposure: ToolExposure,
    /// Whether this tool is restricted to main sessions (hidden from sub-sessions).
    pub main_session_only: bool,
    /// Timeout selection policy for this tool.
    pub timeout_policy: TimeoutPolicy,
    /// Optional default timeout override in milliseconds (ignored by [`TimeoutPolicy::Backstop`]).
    pub default_timeout_ms: Option<u64>,
    /// Execution handler.
    pub handler: Arc<dyn ModeAToolHandler>,
}

/// Only additions, removals, and mode changes alter the public tool list.
pub(crate) enum SearchBindingChange {
    Unchanged,
    Added,
    Rebound { mode_changed: bool },
    Removed,
}

/// Execution routing target stored in [`ToolRegistry`].
#[derive(Clone)]
pub(crate) enum ToolBackend {
    ModeA(Arc<dyn ModeAToolHandler>),
    WebSearch {
        model: Option<String>,
        target_opcode: Opcode,
    },
    ModeB {
        owner_id: String,
        target_opcode: Opcode,
    },
    /// Built-in descriptor owned by `Tool` whose execution runs outside `ToolExecute`.
    NonDirect,
}

/// Single registered tool entry owned by the `Tool` main loop.
#[derive(Clone)]
pub(crate) struct RegisteredTool {
    pub(crate) summary: ToolDescriptorSummary,
    pub(crate) validator: Arc<Validator>,
    pub(crate) default_timeout_ms: u64,
    pub(crate) backend: ToolBackend,
}

/// Shared read-only catalog of extension tools queried by `discover_tools`.
#[derive(Debug, Clone, Default)]
pub struct ExtensionCatalog {
    entries: Arc<RwLock<Vec<ToolDescriptorSummary>>>,
}

impl ExtensionCatalog {
    /// Rank exact names first, then name hits, then matches spanning name and description.
    #[must_use]
    pub fn discover(&self, query: &str, filter: &ToolFilter) -> Vec<ToolDescriptorSummary> {
        let mut page = self.discover_page(query, filter, 0);
        page.truncate(8);
        page
    }

    pub(crate) fn discover_page(
        &self,
        query: &str,
        filter: &ToolFilter,
        offset: usize,
    ) -> Vec<ToolDescriptorSummary> {
        let query = query.trim().to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let Ok(guard) = self.entries.read() else {
            return Vec::new();
        };
        let mut hits = guard
            .iter()
            .filter(|item| filter.allows(&item.schema.name))
            .filter_map(|item| {
                let name = item.schema.name.to_lowercase();
                let description = item.schema.description.to_lowercase();
                let mut score = 0;
                for term in &terms {
                    if name.contains(term) {
                        score += 1;
                    } else if !description.contains(term) {
                        return None;
                    }
                }
                Some((std::cmp::Reverse((name == query, score)), item))
            })
            .collect::<Vec<_>>();
        hits.sort_by_key(|(rank, item)| (*rank, &item.schema.name));
        hits.into_iter()
            .skip(offset)
            .take(9)
            .map(|(_, item)| item.clone())
            .collect()
    }

    fn replace(&self, items: Vec<ToolDescriptorSummary>) {
        if let Ok(mut guard) = self.entries.write() {
            *guard = items;
        }
    }
}

/// Registry maintaining all active Mode A and Mode B tools on the `Tool` main loop thread.
pub(crate) struct ToolRegistry {
    tools: BTreeMap<String, RegisteredTool>,
    default_timeout_ms: u64,
    max_timeout_ms: u64,
    extension_catalog: ExtensionCatalog,
}

impl ToolRegistry {
    pub(crate) fn new(default_timeout_ms: u64, max_timeout_ms: u64) -> Self {
        Self {
            tools: BTreeMap::new(),
            default_timeout_ms,
            max_timeout_ms,
            extension_catalog: ExtensionCatalog::default(),
        }
    }

    pub(crate) fn extension_catalog(&self) -> ExtensionCatalog {
        self.extension_catalog.clone()
    }

    // Only disclose schema constraints and public parameter names. Instance keys,
    // rejected values and raw parser diagnostics can contain private data.
    fn validation_detail(&self, err: &jsonschema::ValidationError<'_>) -> String {
        use jsonschema::error::ValidationErrorKind;

        let location = err.schema_path();
        let detail = match err.kind() {
            ValidationErrorKind::Required { property } => format!("{location}: missing {property}"),
            ValidationErrorKind::Type { .. }
            | ValidationErrorKind::MinItems { .. }
            | ValidationErrorKind::MaxItems { .. } => format!("{location}: {}", err.masked()),
            ValidationErrorKind::AdditionalProperties { unexpected } => {
                let known = unexpected.iter().take(4).find(|key| {
                    self.tools
                        .values()
                        .filter(|tool| tool.summary.exposure == ToolExposure::Core)
                        .any(|tool| {
                            let schema = tool.summary.schema.parameters_schema.as_value();
                            schema
                                .get("properties")
                                .and_then(|props| props.get(key.as_str()))
                                .is_some()
                        })
                });
                if let Some(key) = known {
                    format!("{location}: '{key}' was unexpected, remove it")
                } else {
                    format!("{location}: remove fields not listed in the schema")
                }
            }
            _ => format!("{location}: check this constraint"),
        };
        detail.chars().take(180).collect()
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        let mut mode_a = 0;
        let mut mode_b = 0;
        for entry in self.tools.values() {
            match entry.summary.mode {
                ToolExecutionMode::ModeA => mode_a += 1,
                ToolExecutionMode::ModeB | ToolExecutionMode::SessionWebSearch => mode_b += 1,
                ToolExecutionMode::FilesystemPlan
                | ToolExecutionMode::OrchestratorBuiltin
                | ToolExecutionMode::ProviderHosted
                | ToolExecutionMode::Internal => {}
            }
        }
        (mode_a, mode_b)
    }

    pub(crate) fn register_mode_a(
        &mut self,
        reg: ModeAToolRegistration,
    ) -> Result<(), ToolRegisterError> {
        let name = reg.schema.name.clone();
        self.ensure_available(&name)?;
        let validator = compile_schema(&name, &reg.schema)?;
        let timeout_ms = match reg.timeout_policy {
            TimeoutPolicy::Budget => self.clamp_timeout(reg.default_timeout_ms),
            TimeoutPolicy::Backstop => self.max_timeout_ms,
        };

        self.tools.insert(
            name,
            RegisteredTool {
                summary: ToolDescriptorSummary {
                    registration_id: 0,
                    schema: reg.schema,
                    risk_level: reg.risk_level,
                    exposure: reg.exposure,
                    mode: ToolExecutionMode::ModeA,
                    main_session_only: reg.main_session_only,
                },
                validator: Arc::new(validator),
                default_timeout_ms: timeout_ms,
                backend: ToolBackend::ModeA(reg.handler),
            },
        );
        self.sync_extension_catalog();
        Ok(())
    }

    pub(crate) fn register_descriptor(
        &mut self,
        summary: ToolDescriptorSummary,
    ) -> Result<(), ToolRegisterError> {
        let name = summary.schema.name.clone();
        if name.trim().is_empty() {
            return Err(ToolRegisterError::InvalidSchema {
                name,
                reason: "tool name must not be empty".to_owned(),
            });
        }
        if self.tools.contains_key(&name) {
            return Err(ToolRegisterError::DuplicateTool { name });
        }
        let validator = compile_schema(&name, &summary.schema)?;
        self.tools.insert(
            name,
            RegisteredTool {
                summary,
                validator: Arc::new(validator),
                default_timeout_ms: self.default_timeout_ms,
                backend: ToolBackend::NonDirect,
            },
        );
        Ok(())
    }

    pub(crate) fn register_hosted_web_search(&mut self) -> Result<(), ToolRegisterError> {
        use vela_protocol::contracts::tool::WEB_SEARCH;
        let schema = crate::builtin::web_search::schema();
        let validator = compile_schema(WEB_SEARCH, &schema)?;
        self.tools.insert(
            WEB_SEARCH.into(),
            RegisteredTool {
                summary: ToolDescriptorSummary {
                    registration_id: 0,
                    schema,
                    risk_level: ToolRiskLevel::ReadOnly,
                    exposure: ToolExposure::ProviderHosted,
                    mode: ToolExecutionMode::ProviderHosted,
                    main_session_only: false,
                },
                validator: Arc::new(validator),
                default_timeout_ms: self.default_timeout_ms,
                backend: ToolBackend::NonDirect,
            },
        );
        Ok(())
    }

    /// Only Tool owns the public schema. Backend updates atomically replace its binding.
    pub(crate) fn set_search_backends(
        &mut self,
        update: &vela_protocol::contracts::tool::WebSearchBackends,
    ) -> Result<SearchBindingChange, ToolRegisterError> {
        use vela_protocol::contracts::config::WebSearchConfig;
        use vela_protocol::contracts::tool::WEB_SEARCH;

        if matches!(update.config, WebSearchConfig::Hosted) {
            if let Some(existing) = self.tools.get(WEB_SEARCH)
                && existing.summary.exposure == ToolExposure::ProviderHosted
            {
                return Ok(SearchBindingChange::Unchanged);
            }
            let had_mode_b = self
                .tools
                .get(WEB_SEARCH)
                .is_some_and(|e| matches!(e.backend, ToolBackend::WebSearch { .. }));
            self.register_hosted_web_search()?;
            return Ok(if had_mode_b {
                SearchBindingChange::Removed
            } else {
                SearchBindingChange::Added
            });
        }

        let Some((model, timeout_ms)) = select_search_backend(update) else {
            return Ok(if self.tools.remove(WEB_SEARCH).is_some() {
                SearchBindingChange::Removed
            } else {
                SearchBindingChange::Unchanged
            });
        };

        let mode = if model.is_some() {
            ToolExecutionMode::ModeB
        } else {
            ToolExecutionMode::SessionWebSearch
        };
        let timeout = self.clamp_timeout(Some(timeout_ms));
        if let Some(entry) = self.tools.get_mut(WEB_SEARCH)
            && let ToolBackend::WebSearch {
                model: current,
                target_opcode,
            } = &mut entry.backend
        {
            // A new default only affects future invocations, never an active deadline.
            entry.default_timeout_ms = timeout;
            let mode_changed = entry.summary.mode != mode;
            if *current == model && *target_opcode == update.target_opcode && !mode_changed {
                return Ok(SearchBindingChange::Unchanged);
            }
            *current = model;
            *target_opcode = update.target_opcode;
            entry.summary.mode = mode;
            return Ok(SearchBindingChange::Rebound { mode_changed });
        }

        let schema = crate::builtin::web_search::schema();
        let validator = compile_schema(WEB_SEARCH, &schema)?;
        self.tools.insert(
            WEB_SEARCH.into(),
            RegisteredTool {
                summary: ToolDescriptorSummary {
                    registration_id: 0,
                    schema,
                    risk_level: ToolRiskLevel::ReadOnly,
                    exposure: ToolExposure::Core,
                    mode,
                    main_session_only: false,
                },
                validator: Arc::new(validator),
                default_timeout_ms: timeout,
                backend: ToolBackend::WebSearch {
                    model,
                    target_opcode: update.target_opcode,
                },
            },
        );
        Ok(SearchBindingChange::Added)
    }

    pub(crate) fn register_mode_b(&mut self, cmd: ToolRegister) -> Result<(), ToolRegisterError> {
        self.insert_mode_b(cmd)?;
        self.sync_extension_catalog();
        Ok(())
    }

    fn insert_mode_b(&mut self, cmd: ToolRegister) -> Result<(), ToolRegisterError> {
        let name = cmd.schema.name.clone();
        self.ensure_available(&name)?;
        if cmd.owner_id.trim().is_empty() {
            return Err(ToolRegisterError::InvalidSchema {
                name,
                reason: "owner_id must not be empty".to_owned(),
            });
        }
        let validator = compile_schema(&name, &cmd.schema)?;
        let timeout_ms = self.clamp_timeout(cmd.default_timeout_ms);

        self.tools.insert(
            name,
            RegisteredTool {
                summary: ToolDescriptorSummary {
                    registration_id: next_registration_id(),
                    schema: cmd.schema,
                    risk_level: cmd.risk_level,
                    exposure: ToolExposure::Extension,
                    mode: ToolExecutionMode::ModeB,
                    main_session_only: false,
                },
                validator: Arc::new(validator),
                default_timeout_ms: timeout_ms,
                backend: ToolBackend::ModeB {
                    owner_id: cmd.owner_id,
                    target_opcode: cmd.target_opcode,
                },
            },
        );
        Ok(())
    }

    pub(crate) fn apply_delta(
        &mut self,
        delta: vela_protocol::contracts::tool::ToolDelta,
    ) -> Result<Vec<String>, ToolRegisterError> {
        let mut next = Self {
            tools: self.tools.clone(),
            default_timeout_ms: self.default_timeout_ms,
            max_timeout_ms: self.max_timeout_ms,
            extension_catalog: self.extension_catalog.clone(),
        };
        for name in &delta.removed {
            if !matches!(next.tools.get(name).map(|t|&t.backend),Some(ToolBackend::ModeB{owner_id,..}) if *owner_id==delta.owner_id)
            {
                return Err(ToolRegisterError::InvalidSchema {
                    name: name.clone(),
                    reason: "tool owner mismatch".into(),
                });
            }
            next.tools.remove(name);
        }
        for registration in delta.added {
            if registration.owner_id != delta.owner_id {
                return Err(ToolRegisterError::InvalidSchema {
                    name: registration.schema.name,
                    reason: "tool owner mismatch".into(),
                });
            }
            next.insert_mode_b(registration)?;
        }
        self.tools = next.tools;
        self.sync_extension_catalog();
        Ok(delta.removed)
    }

    /// Removes matching Mode B tools and returns the list of removed tool names.
    pub(crate) fn unregister_mode_b(&mut self, target: &ToolUnregisterTarget) -> Vec<String> {
        let to_remove: Vec<String> = self
            .tools
            .iter()
            .filter_map(|(name, entry)| match (&entry.backend, target) {
                (ToolBackend::ModeB { .. }, ToolUnregisterTarget::ByName(target_name))
                    if name == target_name =>
                {
                    Some(name.clone())
                }
                (
                    ToolBackend::ModeB { owner_id, .. },
                    ToolUnregisterTarget::ByOwner(target_owner),
                ) if owner_id == target_owner => Some(name.clone()),
                _ => None,
            })
            .collect();

        for name in &to_remove {
            self.tools.remove(name);
        }
        if !to_remove.is_empty() {
            self.sync_extension_catalog();
        }
        to_remove
    }

    pub(crate) fn list(&self, filter: Option<&ToolFilter>) -> Vec<ToolDescriptorSummary> {
        self.tools
            .values()
            .filter(|entry| filter.is_none_or(|f| f.allows(&entry.summary.schema.name)))
            .map(|entry| entry.summary.clone())
            .collect()
    }

    /// Performs the 4-step fast-fail entry validation before dispatching execution.
    pub(crate) fn validate_execution<'a>(
        &'a self,
        tool_call: &ToolCall,
        allowlist: &ToolFilter,
    ) -> Result<(&'a RegisteredTool, JsonValue), ModelFacingError> {
        // 1. Existence check & direct-execution eligibility
        let entry = self
            .tools
            .get(&tool_call.name)
            .filter(|entry| !matches!(entry.backend, ToolBackend::NonDirect))
            .ok_or_else(|| {
                ModelFacingError::tool_not_found(format!(
                    "tool `{}` is not registered",
                    tool_call.name
                ))
            })?;

        // 2. Profile allowlist verification
        if !allowlist.allows(&tool_call.name) {
            return Err(ModelFacingError::tool_not_found(format!(
                "tool `{}` is not permitted by the active profile",
                tool_call.name
            )));
        }

        // 3. Argument JSON syntax check
        let args = match &tool_call.arguments {
            ToolArguments::Valid(val) => val.clone(),
            ToolArguments::Malformed { .. } => {
                return Err(ModelFacingError::invalid_tool_args(
                    "malformed_json: provide a valid JSON object matching the tool schema",
                ));
            }
        };

        // 4. Pre-compiled JSON Schema validation
        let errors: Vec<String> = entry
            .validator
            .iter_errors(&args)
            .take(4)
            .map(|err| self.validation_detail(&err))
            .collect();
        if !errors.is_empty() {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "arguments for `{}` failed JSON schema validation: {}",
                tool_call.name,
                errors.join("; ")
            )));
        }

        Ok((entry, args))
    }

    pub(crate) fn effective_timeout_ms(
        &self,
        entry: &RegisteredTool,
        override_ms: Option<u64>,
    ) -> u64 {
        override_ms
            .unwrap_or(entry.default_timeout_ms)
            .clamp(1, self.max_timeout_ms)
    }

    fn ensure_available(&self, name: &str) -> Result<(), ToolRegisterError> {
        if name.trim().is_empty() {
            return Err(ToolRegisterError::InvalidSchema {
                name: name.to_owned(),
                reason: "tool name must not be empty".to_owned(),
            });
        }
        if matches!(
            name,
            "files"
                | "edit"
                | vela_protocol::contracts::tool::INVOKE_TOOL
                | vela_protocol::contracts::tool::DELEGATE_TASK
                | vela_protocol::contracts::tool::DELEGATE_EYE
                | vela_protocol::contracts::tool::DELEGATE_HAND
                | "activate_skill"
                | "discover_skills"
                | vela_protocol::contracts::tool::READ_SKILL_PAGE
                | vela_protocol::contracts::tool::WEB_SEARCH
        ) || self.tools.contains_key(name)
        {
            return Err(ToolRegisterError::DuplicateTool {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    fn clamp_timeout(&self, timeout_ms: Option<u64>) -> u64 {
        timeout_ms
            .unwrap_or(self.default_timeout_ms)
            .clamp(1, self.max_timeout_ms)
    }

    fn sync_extension_catalog(&self) {
        let extensions: Vec<ToolDescriptorSummary> = self
            .tools
            .values()
            .filter(|entry| entry.summary.exposure == ToolExposure::Extension)
            .map(|entry| entry.summary.clone())
            .collect();
        self.extension_catalog.replace(extensions);
    }
}

// In-flight approvals must not transfer to a re-registered plugin.
fn next_registration_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn compile_schema(name: &str, schema: &ToolSchema) -> Result<Validator, ToolRegisterError> {
    if !schema.parameters_schema.as_value().is_object() {
        return Err(ToolRegisterError::InvalidSchema {
            name: name.to_owned(),
            reason: "parameters_schema must be a JSON object".to_owned(),
        });
    }
    jsonschema::validator_for(schema.parameters_schema.as_value()).map_err(|err| {
        ToolRegisterError::InvalidSchema {
            name: name.to_owned(),
            reason: err.to_string(),
        }
    })
}

/// Resolves the configured search backend to a concrete model route. `None` means no
/// search tool is registered for the current configuration.
fn select_search_backend(
    update: &vela_protocol::contracts::tool::WebSearchBackends,
) -> Option<(Option<String>, u64)> {
    use vela_protocol::contracts::config::WebSearchConfig;
    match &update.config {
        WebSearchConfig::Tool {
            model: Some(model),
            timeout_ms,
        } if update.models.contains(model) => Some((Some(model.clone()), *timeout_ms)),
        WebSearchConfig::Tool {
            model: Some(model), ..
        } => {
            tracing::warn!(%model, "configured search backend is unavailable");
            None
        }
        WebSearchConfig::Tool {
            model: None,
            timeout_ms,
        } if !update.models.is_empty() => Some((None, *timeout_ms)),
        WebSearchConfig::Tool { model: None, .. }
        | WebSearchConfig::Off
        | WebSearchConfig::Hosted => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extension(name: String) -> ToolDescriptorSummary {
        ToolDescriptorSummary {
            registration_id: 0,
            schema: ToolSchema {
                name,
                description: "Show assigned tickets".into(),
                parameters_schema: vela_protocol::JsonSchema::new(
                    serde_json::json!({"type":"object"}),
                ),
            },
            risk_level: ToolRiskLevel::ReadOnly,
            exposure: ToolExposure::Extension,
            mode: ToolExecutionMode::ModeB,
            main_session_only: false,
        }
    }

    #[test]
    fn rejected_delta_leaves_original_tools_discoverable() -> Result<(), ToolRegisterError> {
        use vela_protocol::contracts::tool::ToolDelta;
        let mut registry = ToolRegistry::new(1000, 5000);
        let register = |name: &str| ToolRegister {
            owner_id: "owner".into(),
            schema: extension(name.into()).schema,
            risk_level: ToolRiskLevel::Mutating,
            target_opcode: Opcode::new(1, vela_protocol::OpcodeKind::Command),
            default_timeout_ms: None,
        };
        registry.register_mode_b(register("original"))?;
        let mut invalid = register("invalid");
        invalid.schema.parameters_schema = vela_protocol::JsonSchema::new(serde_json::json!(null));
        for delta in [
            ToolDelta {
                owner_id: "other".into(),
                removed: vec!["original".into()],
                added: vec![],
            },
            ToolDelta {
                owner_id: "owner".into(),
                removed: vec!["original".into()],
                added: vec![register("new"), invalid],
            },
        ] {
            assert!(registry.apply_delta(delta).is_err());
            let found = registry.extension_catalog().discover("", &ToolFilter::All);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].schema.name, "original");
            assert_eq!(registry.list(None), found);
        }
        Ok(())
    }

    #[test]
    fn exact_names_rank_first_and_discovery_respects_filter_before_limit() {
        let catalog = ExtensionCatalog::default();
        let mut items: Vec<_> = (0..12)
            .map(|i| extension(format!("repo_tickets_{i:02}")))
            .collect();
        items.push(extension("tickets".into()));
        catalog.replace(items);
        let hits = catalog.discover("TICKETS", &ToolFilter::Deny(vec!["repo_tickets_00".into()]));
        assert_eq!(hits.len(), 8);
        assert_eq!(hits[0].schema.name, "tickets");
        assert_eq!(hits[1].schema.name, "repo_tickets_01");
        let only = ToolFilter::Allow(vec!["repo_tickets_11".into()]);
        assert_eq!(catalog.discover("assigned REPO", &only).len(), 1);
        assert_eq!(catalog.discover("repo absent", &only).len(), 0);
    }
}
