//! Pure prompt assembly, budget evaluation, and progressive-reduction orchestration.

pub(crate) mod compact;
pub(crate) mod mask;
pub(crate) mod prompt;
mod protected;
pub(crate) mod sanitize;
pub(crate) mod tools;

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use vela_protocol::contracts::config::ContextConfig;
use vela_protocol::contracts::context::{
    AssembleStats, ContextAssemble, ExtensionRoutes, ModelInput, SessionPrompt,
};
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::{CacheHints, ModelCapabilities, ModelOptions, SystemError, ThinkingEffort};

use crate::assembler::compact::{
    CompactionRequestParams, build_compaction_request, plan_compaction_target,
};
use crate::assembler::mask::{MaskPlan, plan_observation_mask};
use crate::assembler::prompt::{append_final_note, calibrate_input_tokens, estimate_prompt_tokens};
use crate::assembler::sanitize::sanitize_history;
use crate::cache::{CalibrationSnapshot, MetadataSnapshot, SessionSnapshot};
use crate::config::ContextModuleConfig;

/// Input bundle passed from the main loop to `ContextWorker` for pure computation.
#[derive(Debug, Clone)]
pub(crate) struct AssemblyJobInput {
    pub(crate) request: ContextAssemble,
    pub(crate) session: SessionSnapshot,
    pub(crate) metadata: Arc<MetadataSnapshot>,
    pub(crate) context_config: ContextConfig,
    pub(crate) module_config: ContextModuleConfig,
    pub(crate) calibration: Option<CalibrationSnapshot>,
    pub(crate) stats: AssembleStats,
    pub(crate) allow_mask: bool,
    pub(crate) allow_compact: bool,
    pub(crate) compaction_child_token: CancellationToken,
}

/// Pure planning/assembly outcome emitted by [`evaluate_and_assemble`].
#[derive(Debug, Clone)]
pub(crate) enum AssemblyOutcome {
    Ready {
        model_input: ModelInput,
        raw_estimated_tokens: u64,
        disclosure_active: bool,
        session_latest_seq: u64,
        is_sub_session: bool,
    },
    NeedMask {
        plan: MaskPlan,
    },
    NeedCompaction {
        target_until_seq: u64,
        generate_request: ModelGenerate,
    },
    Failed(SystemError),
}

/// Evaluates watermarks and produces either a ready [`ModelInput`] or the next reduction step.
pub(crate) fn evaluate_and_assemble(
    input: &AssemblyJobInput,
) -> (AssemblyOutcome, Option<Arc<SessionPrompt>>) {
    let capabilities = match input
        .metadata
        .resolve_model(&input.request.profile.model_id)
    {
        Ok(caps) => caps,
        Err(err) => return (AssemblyOutcome::Failed(err), None),
    };

    let (state, extensions) = protected::prepare(input, &capabilities);
    let prefix = &state.prefix;
    let cutoff = input
        .session
        .compaction
        .as_ref()
        .map_or(0, |c| c.compacted_until_seq);
    let notes = protected::annotations(&state, &input.request, cutoff);
    let sanitized = sanitize_history(
        input.session.compaction.as_ref(),
        input.session.masked_until_seq,
        &input.session.entries,
        capabilities.preserve_thinking,
        Some(notes),
    );
    let mut messages = sanitized.messages;
    if input.request.is_final_step {
        append_final_note(&mut messages, input.request.role);
    }
    let cache_hints = CacheHints {
        cache_static_prefix: true,
        history_anchor_msg_index: sanitized.history_anchor_msg_index,
    };
    let raw_tokens = estimate_prompt_tokens(&prefix.system_prompt, &messages, &prefix.tools);
    let prefix_invalidated = input
        .session
        .prompt
        .as_ref()
        .is_none_or(|p| !Arc::ptr_eq(&p.prefix, prefix))
        || is_prefix_invalidated(&input.session, input.calibration);
    let estimated_tokens =
        calibrate_input_tokens(raw_tokens, input.calibration, prefix_invalidated);

    let outcome = finalize_with_budget(
        input,
        &capabilities,
        &state,
        PreparedPrompt {
            extensions,
            messages,
            cache_hints,
            raw_tokens,
            estimated_tokens,
        },
    );
    let changed = input
        .session
        .prompt
        .as_ref()
        .is_none_or(|p| !Arc::ptr_eq(p, &state));
    // SQLite drafts are not materialized until the first user message.
    (
        outcome,
        (changed && input.session.latest_seq > 0).then_some(state),
    )
}

struct PreparedPrompt {
    extensions: ExtensionRoutes,
    messages: Vec<vela_protocol::ConversationMessage>,
    cache_hints: CacheHints,
    raw_tokens: u64,
    estimated_tokens: u64,
}

/// Input and output share one window, so a metadata-derived output reserve may claim
/// at most this share of it. Directories sometimes report `output == context` for
/// shared-window models; without the cap that reserve leaves an input budget of zero.
const MAX_OUTPUT_RESERVE_DIVISOR: u32 = 4;

const WORKER_OUTPUT_LIMIT: u32 = 16_384;

/// Bound individual generations on large-window read-only workers.
/// Never raise a smaller profile limit or require a larger reserve than the one
/// used for assembly. Leave the stored profile and compaction options alone.
fn generation_options(request: &ContextAssemble, caps: &ModelCapabilities) -> ModelOptions {
    let mut options = request.profile.model_options.clone();
    if !request.role.is_child() || request.allow_write {
        return options;
    }
    if caps
        .max_output_tokens
        .is_some_and(|n| n > WORKER_OUTPUT_LIMIT)
        && caps
            .context_window
            .is_some_and(|n| n / MAX_OUTPUT_RESERVE_DIVISOR >= WORKER_OUTPUT_LIMIT)
        && options.max_tokens.is_none_or(|n| n > WORKER_OUTPUT_LIMIT)
    {
        options.max_tokens = Some(WORKER_OUTPUT_LIMIT);
    }
    if request.is_final_step
        && options
            .thinking_effort
            .is_some_and(|e| e > ThinkingEffort::Low)
        && !caps.thinking.supported_efforts.is_empty()
        && caps.thinking.allows_request(ThinkingEffort::Low)
    {
        options.thinking_effort = Some(ThinkingEffort::Low);
    }
    options
}

fn input_budget(input: &AssemblyJobInput, capabilities: &vela_protocol::ModelCapabilities) -> u32 {
    let context_window = capabilities
        .context_window
        .unwrap_or(input.module_config.default_context_window);
    let derived = capabilities
        .max_output_tokens
        .unwrap_or(input.module_config.default_output_reserve_tokens)
        .min((context_window / MAX_OUTPUT_RESERVE_DIVISOR).max(1));
    // An explicit profile override is a real request ceiling, not a guess: it is
    // honoured verbatim so an impossible one fails loudly instead of silently
    // shrinking the budget it was meant to claim.
    let output_reserve = input
        .request
        .profile
        .model_options
        .max_tokens
        .unwrap_or(derived);
    context_window.saturating_sub(output_reserve).max(1)
}

fn finalize_with_budget(
    input: &AssemblyJobInput,
    capabilities: &vela_protocol::ModelCapabilities,
    state: &SessionPrompt,
    prepared: PreparedPrompt,
) -> AssemblyOutcome {
    let limits = BudgetLimits::new(input, capabilities);
    if let Some(failure) = protected_overflow(input, state, &prepared, &limits) {
        return failure;
    }
    if let Some(outcome) = reduction_outcome(input, capabilities, state, &prepared, &limits) {
        return outcome;
    }
    if prepared.estimated_tokens > limits.hard {
        return AssemblyOutcome::Failed(SystemError::ContextOverflow(format!(
            "assembled prompt ({} tokens) exceeds input budget ({}) after output reserve. Protected definitions cannot be truncated",
            prepared.estimated_tokens, limits.hard
        )));
    }
    let disclosure_active = !prepared.extensions.eligible.is_empty();
    AssemblyOutcome::Ready {
        model_input: ModelInput {
            extensions: prepared.extensions,
            model_id: input.request.profile.model_id.clone(),
            system_prompt: state.prefix.system_prompt.clone(),
            messages: prepared.messages,
            tools: state.prefix.tools.clone(),
            allow_hosted_web_search: state.prefix.hosted
                && !(input.request.role.is_child() && input.request.is_final_step),
            cache_hints: prepared.cache_hints,
            options: generation_options(&input.request, capabilities),
            estimated_input_tokens: prepared.estimated_tokens,
            remaining_input_tokens: u64::from(limits.available)
                .saturating_sub(prepared.estimated_tokens),
            stats: input.stats,
        },
        raw_estimated_tokens: prepared.raw_tokens,
        disclosure_active,
        session_latest_seq: input.session.latest_seq,
        is_sub_session: input.session.is_sub_session(),
    }
}

/// Token ceilings derived once per assembly attempt.
struct BudgetLimits {
    available: u32,
    mask: u64,
    compact: u64,
    hard: u64,
}

impl BudgetLimits {
    fn new(input: &AssemblyJobInput, capabilities: &vela_protocol::ModelCapabilities) -> Self {
        let available = input_budget(input, capabilities);
        Self {
            available,
            mask: ratio_threshold(available, input.context_config.mask_watermark_ratio),
            compact: ratio_threshold(available, input.context_config.compact_watermark_ratio),
            hard: u64::from(available),
        }
    }
}

/// Avoid running a summary that cannot free enough space even with all ordinary
/// history removed. Count only the current versions, not superseded definitions.
fn protected_overflow(
    input: &AssemblyJobInput,
    state: &SessionPrompt,
    prepared: &PreparedPrompt,
    limits: &BudgetLimits,
) -> Option<AssemblyOutcome> {
    if prepared.estimated_tokens <= limits.hard {
        return None;
    }
    let minimum = protected::minimum_tokens(
        state,
        &prepared.extensions,
        input.request.working_state.as_ref(),
    );
    (minimum > limits.hard).then(|| {
        AssemblyOutcome::Failed(SystemError::ContextOverflow(format!(
            "fixed prompt and protected definitions alone need {minimum} tokens (input budget {}). No definitions were truncated.",
            limits.hard
        )))
    })
}

/// Picks the next progressive reduction when a watermark is crossed.
fn reduction_outcome(
    input: &AssemblyJobInput,
    capabilities: &vela_protocol::ModelCapabilities,
    state: &SessionPrompt,
    prepared: &PreparedPrompt,
    limits: &BudgetLimits,
) -> Option<AssemblyOutcome> {
    if input.allow_mask
        && prepared.estimated_tokens > limits.mask
        && let Some(plan) = plan_observation_mask(
            &input.session.entries,
            input.session.masked_until_seq,
            input.context_config.protected_recent_steps_mask,
            capabilities.preserve_thinking,
        )
    {
        return Some(AssemblyOutcome::NeedMask { plan });
    }
    if input.allow_compact
        && prepared.estimated_tokens > limits.compact
        && let Some(target_until_seq) = plan_compaction_target(
            &input.session.entries,
            input
                .session
                .compaction
                .as_ref()
                .map(|c| c.compacted_until_seq),
            input.context_config.protected_recent_steps_compact,
        )
    {
        let end = input
            .session
            .entries
            .partition_point(|entry| entry.seq <= target_until_seq);
        let summary = sanitize_history(
            input.session.compaction.as_ref(),
            input.session.masked_until_seq,
            &input.session.entries[..end],
            capabilities.preserve_thinking,
            None,
        );
        let generate_request = build_compaction_request(CompactionRequestParams {
            model_id: input.request.profile.model_id.clone(),
            expected_config_revision: input.request.profile.config_revision,
            system_prompt: state.prefix.system_prompt.clone(),
            messages: summary.messages,
            tools: state.prefix.tools.clone(),
            cache_hints: CacheHints {
                cache_static_prefix: true,
                history_anchor_msg_index: summary.history_anchor_msg_index,
            },
            options: input.request.profile.model_options.clone(),
            cancellation: input.compaction_child_token.clone(),
        });
        return Some(AssemblyOutcome::NeedCompaction {
            target_until_seq,
            generate_request,
        });
    }
    None
}

fn is_prefix_invalidated(
    session: &SessionSnapshot,
    calibration: Option<CalibrationSnapshot>,
) -> bool {
    let Some(base) = calibration else {
        return true;
    };
    if session
        .masked_until_seq
        .is_some_and(|mask_seq| mask_seq > base.baseline_seq)
    {
        return true;
    }
    session
        .compaction
        .as_ref()
        .is_some_and(|comp| comp.compacted_until_seq > base.baseline_seq)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn ratio_threshold(budget: u32, ratio: f32) -> u64 {
    let scaled = f64::from(budget) * f64::from(ratio.clamp(0.0, 1.0));
    scaled.floor() as u64
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::SystemTime;

    use serde_json::json;
    use vela_protocol::contracts::model::ModelDescriptor;
    use vela_protocol::contracts::session::{
        HistoryEntry, HistoryItem, SessionLoadResult, SessionMeta,
    };
    use vela_protocol::contracts::tool::{
        READ_SKILL_PAGE, ToolDescriptorSummary, ToolExecutionMode, WEB_SEARCH,
    };
    use vela_protocol::{
        ConversationMessage, JsonSchema, ModelCapabilities, ModelErrorCode, ModelFacingError,
        ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, RunId, SessionId, StepIndex,
        StepRecord, StepStatus, TokenUsage, ToolArguments, ToolCall, ToolCallId, ToolExposure,
        ToolFilter, ToolResult, ToolRiskLevel, ToolSchema,
    };

    use super::*;
    use crate::assembler::tools::{ToolSelectionParams, select_tools};

    fn make_tool(
        name: &str,
        exposure: ToolExposure,
        risk_level: ToolRiskLevel,
        mode: ToolExecutionMode,
        main_session_only: bool,
    ) -> ToolDescriptorSummary {
        ToolDescriptorSummary {
            registration_id: 0,
            schema: ToolSchema {
                name: name.to_owned(),
                description: format!("tool {name}"),
                parameters_schema: JsonSchema::new(json!({})),
            },
            risk_level,
            exposure,
            mode,
            main_session_only,
        }
    }

    fn builtin_tools() -> Vec<ToolDescriptorSummary> {
        let mut tools = vec![
            make_tool(
                "invoke_tool",
                ToolExposure::Core,
                ToolRiskLevel::Mutating,
                ToolExecutionMode::OrchestratorBuiltin,
                false,
            ),
            make_tool(
                "shell",
                ToolExposure::Core,
                ToolRiskLevel::Destructive,
                ToolExecutionMode::ModeA,
                false,
            ),
            make_tool(
                "discover_tools",
                ToolExposure::Core,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::ModeA,
                false,
            ),
            make_tool(
                "delegate_task",
                ToolExposure::Core,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::OrchestratorBuiltin,
                true,
            ),
            make_tool(
                "activate_skill",
                ToolExposure::Core,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::OrchestratorBuiltin,
                false,
            ),
            make_tool(
                "discover_skills",
                ToolExposure::Core,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::OrchestratorBuiltin,
                false,
            ),
            make_tool(
                READ_SKILL_PAGE,
                ToolExposure::InternalOnly,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::Internal,
                false,
            ),
            make_tool(
                WEB_SEARCH,
                ToolExposure::ProviderHosted,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::ProviderHosted,
                false,
            ),
        ];
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            tools.push(make_tool(
                "files",
                ToolExposure::Core,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::FilesystemPlan,
                false,
            ));
            tools.push(make_tool(
                "edit",
                ToolExposure::Core,
                ToolRiskLevel::Mutating,
                ToolExecutionMode::FilesystemPlan,
                true,
            ));
        }
        tools
    }

    fn base_metadata(ext_count: usize) -> Arc<MetadataSnapshot> {
        let mut tools = builtin_tools();
        for i in 0..ext_count {
            tools.push(make_tool(
                &format!("ext_{i:02}"),
                ToolExposure::Extension,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::ModeB,
                false,
            ));
        }
        let models = vec![ModelDescriptor {
            model_id: "test-model".to_owned(),
            provider: "mock".to_owned(),
            display_name: None,
            capabilities: ModelCapabilities {
                context_window: Some(10_000),
                max_output_tokens: Some(1_000),
                hosted_web_search: true,
                ..ModelCapabilities::default()
            },
        }];
        Arc::new(MetadataSnapshot {
            fingerprints: Arc::new(crate::cache::metadata::fingerprints(&tools)),
            tools: Arc::from(tools),
            models: Arc::from(models),
            tools_populated: true,
            models_populated: true,
        })
    }

    fn make_session(parent: Option<&str>, entries: Vec<HistoryEntry>) -> SessionSnapshot {
        let sid = |s: &str| SessionId::new(s).unwrap_or_else(|e| unreachable!("{e}"));
        let now = SystemTime::now();
        let latest_seq = entries.last().map_or(0, |e| e.seq);
        SessionSnapshot::from_load_result(SessionLoadResult {
            prompt: None,
            meta: SessionMeta {
                busy_elsewhere: false,
                session_id: sid("sess-1"),
                title: None,
                folder_id: None,
                root_session_id: sid("root"),
                parent_session_id: parent.map(sid),
                parent_run_id: None,
                working_directory: PathBuf::from("/tmp"),
                default_profile_id: None,
                next_seq: latest_seq + 1,
                created_at: now,
                updated_at: now,
                deleted_at: None,
                trash_batch_id: None,
            },
            latest_seq,
            latest_run: None,
            entries,
        })
    }

    fn make_profile(allowlist: ToolFilter) -> ProfileSnapshot {
        ProfileSnapshot {
            profile_id: ProfileId::new("default").unwrap_or_else(|e| unreachable!("{e}")),
            config_revision: 1,
            system_prompt: "Base prompt".to_owned(),
            model_id: "test-model".to_owned(),
            tool_allowlist: allowlist,
            policy_mode: PolicyMode::Interactive,
            max_steps: 8,
            model_options: ModelOptions::default(),
        }
    }

    fn make_request(allowlist: ToolFilter, is_final_step: bool) -> ContextAssemble {
        ContextAssemble {
            session_id: SessionId::new("sess-1").unwrap_or_else(|e| unreachable!("{e}")),
            profile: make_profile(allowlist),
            expected_seq: 1,
            committed_delta: None,
            working_state: None,
            last_usage: None,
            last_usage_seq: None,
            is_final_step,
            role: vela_protocol::SessionRole::Standard,
            allow_write: false,
            cancellation: CancellationToken::new(),
        }
    }

    #[test]
    fn worker_generation_limits_preserve_effort_until_report_and_respect_capabilities() {
        let mut request = make_request(ToolFilter::All, false);
        request.role = vela_protocol::SessionRole::Worker;
        request.profile.model_options.thinking_effort = Some(ThinkingEffort::High);
        let mut caps = ModelCapabilities {
            context_window: Some(1_000_000),
            max_output_tokens: Some(384_000),
            thinking: vela_protocol::ThinkingCapability {
                supported: true,
                supported_efforts: vec![ThinkingEffort::High, ThinkingEffort::Low],
                default_effort: None,
            },
            ..ModelCapabilities::default()
        };
        let options = generation_options(&request, &caps);
        assert_eq!(options.max_tokens, Some(16_384));
        assert_eq!(options.thinking_effort, Some(ThinkingEffort::High));
        request.is_final_step = true;
        let report = generation_options(&request, &caps);
        assert_eq!(report.thinking_effort, Some(ThinkingEffort::Low));
        request.allow_write = true;
        assert_eq!(
            generation_options(&request, &caps),
            request.profile.model_options
        );
        request.allow_write = false;
        request.role = vela_protocol::SessionRole::Manager;
        assert_eq!(
            generation_options(&request, &caps),
            request.profile.model_options
        );
        request.role = vela_protocol::SessionRole::Worker;
        caps.thinking.supported_efforts = vec![ThinkingEffort::High];
        request.profile.model_options.max_tokens = Some(1024);
        assert_eq!(
            generation_options(&request, &caps),
            request.profile.model_options
        );
        request.profile.model_options.max_tokens = None;
        caps.max_output_tokens = Some(4096);
        assert_eq!(
            generation_options(&request, &caps),
            request.profile.model_options
        );
    }

    #[test]
    fn worker_report_effort_only_lowers_explicit_higher_settings() {
        let mut request = make_request(ToolFilter::All, true);
        request.role = vela_protocol::SessionRole::Worker;
        let caps = ModelCapabilities {
            context_window: Some(1_000_000),
            max_output_tokens: Some(384_000),
            thinking_mode: vela_protocol::ThinkingMode::Budget,
            thinking: vela_protocol::ThinkingCapability {
                supported: true,
                supported_efforts: vec![
                    ThinkingEffort::Off,
                    ThinkingEffort::Minimal,
                    ThinkingEffort::Low,
                    ThinkingEffort::High,
                    ThinkingEffort::XHigh,
                    ThinkingEffort::Max,
                ],
                default_effort: None,
            },
            ..ModelCapabilities::default()
        };

        request.profile.model_options.max_tokens = Some(1024);
        request.profile.model_options.thinking_effort = None;
        let unset = generation_options(&request, &caps);
        assert_eq!(unset.max_tokens, Some(1024));
        assert_eq!(unset.thinking_effort, None);

        for effort in [
            ThinkingEffort::Off,
            ThinkingEffort::Minimal,
            ThinkingEffort::Low,
        ] {
            request.profile.model_options.thinking_effort = Some(effort);
            assert_eq!(
                generation_options(&request, &caps).thinking_effort,
                Some(effort)
            );
        }

        request.profile.model_options.max_tokens = None;
        for effort in [
            ThinkingEffort::High,
            ThinkingEffort::XHigh,
            ThinkingEffort::Max,
        ] {
            request.profile.model_options.thinking_effort = Some(effort);
            let report = generation_options(&request, &caps);
            assert_eq!(report.max_tokens, Some(16_384));
            assert_eq!(report.thinking_effort, Some(ThinkingEffort::Low));
        }
    }

    #[test]
    fn internal_only_never_exposes_and_skills_require_permission() {
        let metadata = base_metadata(0);
        for permitted in [true, false] {
            let filter = ToolFilter::Allow(vec![
                "files".into(),
                "activate_skill".into(),
                "discover_skills".into(),
                if permitted {
                    READ_SKILL_PAGE.into()
                } else {
                    "other".into()
                },
            ]);
            let selected = select_tools(&ToolSelectionParams {
                all_tools: &metadata.tools,
                allowlist: &filter,
                role: vela_protocol::SessionRole::Standard,
                capabilities: &metadata.models[0].capabilities,
            });
            let has = |name| selected.schemas.iter().any(|s| s.name == name);
            assert!(!has(READ_SKILL_PAGE));
            assert_eq!(has("activate_skill"), permitted);
            assert_eq!(has("discover_skills"), permitted);
        }
    }

    #[test]
    fn hosted_web_search_is_governed_by_allowlist_and_capabilities() {
        let metadata = base_metadata(0);
        let run = |allowlist: ToolFilter, parent: Option<&str>, tool_call: bool| {
            let mut caps = metadata.models[0].capabilities.clone();
            caps.tool_calling = tool_call;
            select_tools(&ToolSelectionParams {
                all_tools: &metadata.tools,
                allowlist: &allowlist,
                role: if parent.is_some() {
                    vela_protocol::SessionRole::Worker
                } else {
                    vela_protocol::SessionRole::Standard
                },
                capabilities: &caps,
            })
        };

        // Allowed in main and sub-sessions when allowlist permits web_search.
        let main = run(ToolFilter::All, None, true);
        assert!(main.allow_hosted_web_search);
        assert!(!main.schemas.iter().any(|s| s.name == WEB_SEARCH));

        let sub = run(ToolFilter::All, Some("root"), true);
        assert!(sub.allow_hosted_web_search);

        // Denied when allowlist excludes web_search (empty allow or explicit deny).
        assert!(!run(ToolFilter::Allow(vec![]), None, true).allow_hosted_web_search);
        assert!(
            !run(ToolFilter::Deny(vec![WEB_SEARCH.into()]), None, true).allow_hosted_web_search
        );

        // Denied when model does not support tool calling.
        assert!(!run(ToolFilter::All, None, false).allow_hosted_web_search);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn legacy_prefix_gains_files_once_then_stays_frozen() {
        let mut job = AssemblyJobInput {
            request: make_request(ToolFilter::All, false),
            session: make_session(None, vec![discovery(1, "ext_00")]),
            metadata: base_metadata(1),
            context_config: ContextConfig::default(),
            module_config: ContextModuleConfig::default(),
            calibration: None,
            stats: AssembleStats::default(),
            allow_mask: true,
            allow_compact: true,
            compaction_child_token: CancellationToken::new(),
        };
        let (_, Some(mut legacy)) = evaluate_and_assemble(&job) else {
            unreachable!()
        };
        let prefix = Arc::make_mut(&mut Arc::make_mut(&mut legacy).prefix);
        prefix.key.version = 1;
        prefix
            .tools
            .retain(|t| !matches!(t.name.as_str(), "files" | "edit"));
        job.session.prompt = Some(legacy);
        let (AssemblyOutcome::Ready { model_input, .. }, Some(upgraded)) =
            evaluate_and_assemble(&job)
        else {
            unreachable!()
        };
        for name in ["files", "shell", "edit"] {
            assert_eq!(
                model_input.tools.iter().filter(|t| t.name == name).count(),
                1
            );
        }
        job.session.prompt = Some(upgraded);
        let (
            AssemblyOutcome::Ready {
                model_input: next, ..
            },
            dirty,
        ) = evaluate_and_assemble(&job)
        else {
            unreachable!()
        };
        assert!(dirty.is_none());
        assert!(next.extensions.disclosed.contains_key("ext_00"));
        assert_eq!(next.tools, model_input.tools);
        assert_eq!(next.system_prompt, model_input.system_prompt);
    }

    #[test]
    fn workspace_tools_are_baseline_and_children_cannot_edit() {
        let explicit = ToolFilter::Allow(vec!["files".into()]);
        let editing = ToolFilter::Allow(["files", "edit"].map(String::from).into());
        let supported = vela_protocol::contracts::filesystem::FILESYSTEM_SUPPORTED;
        for (filter, parent, visible, can_edit) in [
            (ToolFilter::All, None, supported, supported),
            (ToolFilter::Deny(vec![]), None, supported, supported),
            (ToolFilter::Allow(vec![]), None, supported, false),
            (
                ToolFilter::Deny(vec!["files".into(), "shell".into()]),
                None,
                supported,
                supported,
            ),
            // Worker keeps `edit` in the static tool list when allowed by `tool_allowlist`
            // so resuming preserves the prompt cache; Orchestrator blocks it at runtime.
            (editing.clone(), Some("root"), supported, supported),
            (explicit, None, supported, false),
            (editing, None, supported, supported),
        ] {
            let (result, _) = evaluate_and_assemble(&AssemblyJobInput {
                request: make_request(filter, false),
                session: make_session(parent, vec![]),
                metadata: base_metadata(0),
                context_config: ContextConfig::default(),
                module_config: ContextModuleConfig::default(),
                calibration: None,
                stats: AssembleStats::default(),
                allow_mask: true,
                allow_compact: true,
                compaction_child_token: CancellationToken::new(),
            });
            let AssemblyOutcome::Ready { model_input, .. } = result else {
                unreachable!()
            };
            assert_eq!(
                model_input.remaining_input_tokens,
                9000_u64.saturating_sub(model_input.estimated_input_tokens)
            );
            assert_eq!(model_input.tools.iter().any(|t| t.name == "files"), visible);
            assert_eq!(model_input.tools.iter().any(|t| t.name == "edit"), can_edit);
            if supported {
                assert!(model_input.tools.iter().any(|t| t.name == "shell"));
            }
        }
    }

    #[test]
    fn sub_session_hides_restricted_tools_and_wraps_malformed() {
        let call_id = ToolCallId::new("call-1").unwrap_or_else(|e| unreachable!("{e}"));
        let step = StepRecord {
            run_id: RunId::new("run-1").unwrap_or_else(|e| unreachable!("{e}")),
            step_index: StepIndex::new(1).unwrap_or_else(|e| unreachable!("{e}")),
            assistant_message: ConversationMessage::assistant(
                vec![],
                vec![ToolCall {
                    id: call_id.clone(),
                    name: "files".to_owned(),
                    arguments: ToolArguments::Malformed {
                        raw: "{bad".to_owned(),
                        error: "eof".to_owned(),
                    },
                }],
            ),
            tool_results: vec![ToolResult::from_error(
                call_id,
                "files",
                ModelFacingError::new(ModelErrorCode::InvalidToolArgs, "bad json", true),
            )],
            usage: TokenUsage::default(),
            status: StepStatus::Complete,
        };
        let session = make_session(
            Some("root"),
            vec![HistoryEntry {
                seq: 1,
                item: HistoryItem::Step(step),
            }],
        );
        let (outcome, _) = evaluate_and_assemble(&AssemblyJobInput {
            request: make_request(ToolFilter::Deny(vec!["edit".into()]), false),
            session,
            metadata: base_metadata(2),
            context_config: ContextConfig::default(),
            module_config: ContextModuleConfig::default(),
            calibration: None,
            stats: AssembleStats::default(),
            allow_mask: true,
            allow_compact: true,
            compaction_child_token: CancellationToken::new(),
        });

        let AssemblyOutcome::Ready { model_input, .. } = outcome else {
            unreachable!("expected ready outcome");
        };
        let names: Vec<&str> = model_input.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!names.contains(&"delegate_task"));
        assert!(!names.contains(&"edit"));
        assert!(names.contains(&"shell"));
        assert!(!names.contains(&READ_SKILL_PAGE));
        assert_eq!(
            names.contains(&"files"),
            vela_protocol::contracts::filesystem::FILESYSTEM_SUPPORTED
        );
        assert!(!names.contains(&"ext_00"));
        assert!(
            model_input
                .extensions
                .eligible
                .iter()
                .any(|s| s == "ext_00")
        );
        assert!(model_input.allow_hosted_web_search);
        assert!(matches!(
            model_input.messages[0].tool_calls[0].arguments,
            ToolArguments::Valid(_)
        ));
    }

    #[test]
    fn native_tools_are_independent_of_extension_count() {
        let native = |count| {
            let metadata = base_metadata(count);
            select_tools(&ToolSelectionParams {
                all_tools: &metadata.tools,
                allowlist: &ToolFilter::All,
                role: vela_protocol::SessionRole::Standard,
                capabilities: &metadata.models[0].capabilities,
            })
            .schemas
        };
        assert_eq!(native(0), native(100));
        assert!(native(0).iter().any(|s| s.name == "invoke_tool"));
    }

    fn discovery(seq: u32, name: &str) -> HistoryEntry {
        let id = ToolCallId::new(format!("call-{seq}")).unwrap_or_else(|e| unreachable!("{e}"));
        HistoryEntry {seq:seq.into(),item:HistoryItem::Step(StepRecord {
            run_id: RunId::new("run-1").unwrap_or_else(|e| unreachable!("{e}")),
            step_index:StepIndex::new(seq).unwrap_or_else(|e| unreachable!("{e}")),
            assistant_message:ConversationMessage::assistant(vec![],vec![ToolCall {
                id:id.clone(),name:"discover_tools".to_owned(),arguments:ToolArguments::Valid(json!({"query":name}))
            }]),
            tool_results:vec![ToolResult::success(id,"discover_tools",
                json!({"tools":[{"name":name,"description":format!("tool {name}"),"parameters_schema":{}}],"next_offset":null}).to_string(), None)],
            usage:TokenUsage::default(),status:StepStatus::Complete,
        })}
    }

    #[test]
    fn compacted_worker_restores_live_mode_and_goal_without_changing_prefix() {
        let mut session = make_session(Some("root"), vec![discovery(1, "ext_00")]);
        session.apply_compaction_anchor(1, "Earlier survey was [mode=read_only]".into());
        let mut job = AssemblyJobInput {
            request: make_request(ToolFilter::All, false),
            session,
            metadata: base_metadata(1),
            context_config: ContextConfig::default(),
            module_config: ContextModuleConfig::default(),
            calibration: None,
            stats: AssembleStats::default(),
            allow_mask: false,
            allow_compact: false,
            compaction_child_token: CancellationToken::new(),
        };
        job.request.role = vela_protocol::SessionRole::Worker;
        for (allow_write, goal, expected) in [
            (true, "Apply fix", "[mode=write]\nApply fix"),
            (false, "Review", "[mode=read_only]\nReview"),
            (true, "", "[mode=write]"),
        ] {
            job.request.allow_write = allow_write;
            job.request.working_state = Some(vela_protocol::contracts::context::WorkingState {
                goal_seq: 1,
                goal: goal.into(),
                ..Default::default()
            });
            let (outcome, changed) = evaluate_and_assemble(&job);
            let AssemblyOutcome::Ready { model_input, .. } = outcome else {
                unreachable!()
            };
            assert_eq!(
                model_input.messages[1].plain_text().trim_end(),
                format!("[Current task]\n{expected}")
            );
            if job.session.prompt.is_some() {
                assert!(changed.is_none(), "mode must not invalidate the prefix");
            } else {
                job.session.prompt = changed;
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
    fn compaction_replays_only_covered_definitions_and_keeps_the_tail_paired() {
        let mut job = AssemblyJobInput {
            request: make_request(ToolFilter::All, false),
            session: make_session(None, vec![discovery(1, "ext_00"), discovery(2, "ext_01")]),
            metadata: base_metadata(2),
            context_config: ContextConfig {
                compact_watermark_ratio: 0.0,
                protected_recent_steps_compact: 1,
                ..ContextConfig::default()
            },
            module_config: ContextModuleConfig::default(),
            calibration: None,
            stats: AssembleStats::default(),
            allow_mask: true,
            allow_compact: true,
            compaction_child_token: CancellationToken::new(),
        };
        let (outcome, prompt) = evaluate_and_assemble(&job);
        let AssemblyOutcome::NeedCompaction {
            target_until_seq,
            generate_request,
        } = outcome
        else {
            unreachable!()
        };
        assert_eq!(target_until_seq, 1);
        assert_eq!(generate_request.messages.len(), 3);
        let pair = &generate_request.messages;
        assert_eq!(
            pair[0].tool_calls[0].id,
            pair[1].tool_results[0].tool_call_id
        );
        assert!(!format!("{pair:?}").contains("parameters_schema"));
        assert!(!format!("{pair:?}").contains("ext_01"));
        job.session.prompt = prompt;
        job.session
            .apply_compaction_anchor(target_until_seq, "summary".into());
        job.allow_compact = false;
        let (outcome, prompt) = evaluate_and_assemble(&job);
        let AssemblyOutcome::Ready { model_input, .. } = outcome else {
            unreachable!()
        };
        assert_eq!(model_input.extensions.disclosed.len(), 2);
        assert_eq!(model_input.messages.len(), 4);
        assert!(model_input.messages[1].plain_text().contains("tool ext_00"));
        assert!(!model_input.messages[1].plain_text().contains("ext_01"));
        assert_eq!(
            model_input.messages[2].tool_calls[0].id,
            model_input.messages[3].tool_results[0].tool_call_id
        );
        assert_eq!(model_input.tools, generate_request.tools);
        assert_eq!(
            Some(&model_input.system_prompt),
            generate_request.system_prompt.as_ref()
        );
        job.session.prompt = prompt;
        job.request.is_final_step = true;
        job.request.profile.config_revision += 1;
        let (outcome, dirty) = evaluate_and_assemble(&job);
        assert!(dirty.is_none());
        let AssemblyOutcome::Ready {
            model_input: final_input,
            ..
        } = outcome
        else {
            unreachable!()
        };
        assert_eq!(model_input.tools, final_input.tools);
        assert_eq!(model_input.system_prompt, final_input.system_prompt);
        assert!(final_input.messages.starts_with(&model_input.messages));
        assert_eq!(final_input.messages.len(), model_input.messages.len() + 1);
        job.request.profile.tool_allowlist = ToolFilter::Deny(vec!["ext_00".into()]);
        let (outcome, _) = evaluate_and_assemble(&job);
        let AssemblyOutcome::Ready {
            model_input: restricted,
            ..
        } = outcome
        else {
            unreachable!()
        };
        assert!(!restricted.extensions.disclosed.contains_key("ext_00"));
        assert!(restricted.extensions.disclosed.contains_key("ext_01"));
    }

    #[test]
    fn oversized_protected_set_fails_before_summarization() {
        let mut request = make_request(ToolFilter::All, false);
        request.profile.model_options.max_tokens = Some(9_999);
        let job = AssemblyJobInput {
            request,
            session: make_session(None, vec![discovery(1, "ext_00")]),
            metadata: base_metadata(1),
            context_config: ContextConfig {
                protected_recent_steps_compact: 0,
                ..ContextConfig::default()
            },
            module_config: ContextModuleConfig::default(),
            calibration: None,
            stats: AssembleStats::default(),
            allow_mask: true,
            allow_compact: true,
            compaction_child_token: CancellationToken::new(),
        };
        let (outcome, state) = evaluate_and_assemble(&job);
        assert!(
            matches!(outcome, AssemblyOutcome::Failed(SystemError::ContextOverflow(reason))
            if reason.contains("protected definitions"))
        );
        assert_eq!(
            state
                .as_ref()
                .map(|s| s.updates[0].definitions[0].name.as_str()),
            Some("ext_00")
        );
    }
}
