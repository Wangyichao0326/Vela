//! Configuration and kernel catalog slice of [`super::AppStore`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use vela_protocol::contracts::config::{
    ModelPresets, OAuthScheme, PresetSyncStatus, ProviderSummary,
};

use vela_protocol::ProfileId;
use vela_protocol::contracts::config::{GlobalPolicyMode, HybridSummary, ProfileSummary};
use vela_protocol::contracts::model::ModelDescriptor;
use vela_protocol::{PolicyMode, ThinkingEffort};

use crate::config::{TuiConfig, UiLanguage};

pub(crate) const POLICY_MODES: [PolicyMode; 3] = [
    PolicyMode::Interactive,
    PolicyMode::WorkspaceAuto,
    PolicyMode::FullAuto,
];

pub(crate) const fn policy_mode_label(mode: PolicyMode) -> &'static str {
    match mode {
        PolicyMode::Interactive => "mode-interactive",
        PolicyMode::WorkspaceAuto => "mode-workspace-auto",
        PolicyMode::FullAuto => "mode-full-auto",
    }
}

/// Selected model and reasoning effort displayed in badges and matched against profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedModel {
    /// Provider name hosting the selected model (e.g. `"anthropic"`).
    pub provider: String,
    /// Canonical model identifier (e.g. `"claude-sonnet-4"`).
    pub model_id: String,
    /// Optional reasoning effort tier (`None` when unsupported or unset).
    pub thinking_effort: Option<ThinkingEffort>,
    /// Context window size in tokens, if advertised by `ModelDescriptor`.
    pub context_window: Option<u32>,
}

impl SelectedModel {
    pub(crate) fn matches(&self, model: &ModelDescriptor) -> bool {
        self.provider == model.provider && self.model_id == model.model_id
    }
}

/// The active run profile and its resolved model.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocalModelOverride {
    /// Active profile identifier passed to `RunStart`, if resolved.
    pub active_profile_id: Option<ProfileId>,
    /// Active model summary (`None` when no model is configured yet).
    pub selected_model: Option<SelectedModel>,
    /// Permission guardrail mode configured for the active profile.
    pub policy_mode: PolicyMode,
}

/// Role assignment flags displayed for one model row in `/model`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ModelRoles {
    pub(crate) manager: bool,
    pub(crate) worker: bool,
}

impl ModelRoles {
    pub(crate) const fn is_worker_only(self) -> bool {
        !self.manager && self.worker
    }
}

/// Fixed cycle position for the row currently being stepped with `Space`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CycleSlot {
    None,
    Worker,
    Manager,
}

/// Snapshot of other rows' roles while stepping one row through `None -> Worker -> Manager`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleCycle {
    pub(crate) route: (String, String),
    pub(crate) slot: CycleSlot,
    pub(crate) base_manager: Option<(String, String)>,
    pub(crate) base_worker: Option<(String, String)>,
}

/// Uncommitted `/model` role assignment draft edited with `Space` and validated on `Enter`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct HybridDraft {
    pub(crate) manager: Option<(String, String)>,
    pub(crate) worker: Option<(String, String)>,
    pub(crate) initial_manager: Option<(String, String)>,
    pub(crate) initial_worker: Option<(String, String)>,
    pub(crate) cycle: Option<RoleCycle>,
    pub(crate) error: Option<crate::i18n::UiText>,
    pub(crate) pending_id: Option<u64>,
}

impl HybridDraft {
    pub(crate) fn is_dirty(&self) -> bool {
        self.manager != self.initial_manager || self.worker != self.initial_worker
    }

    pub(crate) fn roles_for(&self, provider: &str, model_id: &str) -> ModelRoles {
        let matches = |slot: &Option<(String, String)>| {
            slot.as_ref()
                .is_some_and(|(p, m)| p == provider && m == model_id)
        };
        ModelRoles {
            manager: matches(&self.manager),
            worker: matches(&self.worker),
        }
    }
}

/// Configuration and read-only kernel catalog slice (`Store.config`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigSlice {
    /// Cached extension metadata for completion and pickers.
    pub extensions: super::extensions::Catalog,
    pub(crate) extension_request: u64,
    pub(crate) browse_request: Option<u64>,
    /// Effective merged `tui.toml` configuration (`[ui]`, `[input]`, `[shell]`).
    pub tui_config: TuiConfig,
    /// Process-local choice from `--lang` or `/lang`.
    pub language_override: Option<UiLanguage>,
    /// Latest kernel `core.toml` revision observed from Config.
    pub core_config_revision: Option<u64>,
    /// Explicit user-global `core.toml` path passed to the TUI, if any.
    pub(crate) core_config_path: Option<PathBuf>,
    /// Cached `(scheme, account)` pairs currently stored in `auth.toml`.
    pub(crate) oauth_accounts: BTreeSet<(OAuthScheme, String)>,
    /// Available non-sensitive agent profiles from Config.
    pub profiles: Vec<ProfileSummary>,
    /// Available provider models from Config.
    pub models: Vec<ModelDescriptor>,
    /// Local protocol settings keyed by configured provider name.
    pub(crate) providers: BTreeMap<String, ProviderSummary>,
    /// Independently versioned, read-only templates from Config.
    pub(crate) presets: Option<Arc<ModelPresets>>,
    pub(crate) preset_status: PresetSyncStatus,
    /// Latest model selection awaiting creation of a compatible profile.
    pub(crate) pending_selection: Option<(u64, ModelDescriptor)>,
    /// In-flight default-model persistence request ID when an active profile already existed.
    pub(crate) pending_default_save: Option<u64>,
    /// Latest model selection waiting for `pending_default_save` to finish.
    pub(crate) queued_default_model: Option<ModelDescriptor>,
    /// Last confirmed permission setting from the user-global core configuration.
    pub global_policy_mode: Option<PolicyMode>,
    /// Resolved hybrid delegation roles (`manager` / `worker`) from Config.
    pub hybrid: HybridSummary,
    /// Staged `/model` role edits awaiting `Enter` validation and save.
    pub(crate) hybrid_draft: Option<HybridDraft>,
    policy_mode_revision: Option<u64>,
    pending_policy_saves: usize,
    requested_policy_mode: Option<PolicyMode>,
    /// Active profile and model selection.
    pub active_override: LocalModelOverride,
}

impl ConfigSlice {
    pub(crate) fn model_deprecated(&self, provider: &str, model: &str) -> bool {
        self.providers
            .get(provider)
            .and_then(|p| p.preset_id.as_ref())
            .and_then(|id| self.presets.as_ref()?.metadata.get(id))
            .and_then(|entries| entries.get(model))
            .is_some_and(|info| info.deprecated)
    }

    /// Returns the permission mode selected for new runs.
    #[must_use]
    pub fn policy_mode(&self) -> PolicyMode {
        self.global_policy_mode
            .unwrap_or(self.active_override.policy_mode)
    }

    pub(crate) fn policy_mode_for_cycle(&self) -> PolicyMode {
        self.requested_policy_mode
            .unwrap_or_else(|| self.policy_mode())
    }

    pub(crate) fn request_policy_save(&mut self, mode: PolicyMode) {
        self.requested_policy_mode = Some(mode);
        self.pending_policy_saves += 1;
    }

    pub(crate) fn finish_policy_save(&mut self) {
        self.pending_policy_saves = self.pending_policy_saves.saturating_sub(1);
        if self.pending_policy_saves == 0 {
            self.requested_policy_mode = None;
        }
    }

    pub(crate) fn apply_policy_mode(&mut self, setting: GlobalPolicyMode) {
        if self
            .policy_mode_revision
            .is_none_or(|revision| revision <= setting.revision)
        {
            self.global_policy_mode = setting.policy_mode;
            self.policy_mode_revision = Some(setting.revision);
        }
    }

    /// Returns the language of the interface after applying the current override.
    #[must_use]
    pub fn language(&self) -> UiLanguage {
        self.language_override
            .unwrap_or(self.tui_config.ui.language)
    }

    /// Creates a [`ConfigSlice`] initialized with the supplied `tui_config`.
    #[must_use]
    pub fn with_tui_config(tui_config: TuiConfig) -> Self {
        Self {
            tui_config,
            ..Self::default()
        }
    }

    /// Returns `true` when a usable model selection is available for display.
    #[must_use]
    pub const fn has_selected_model(&self) -> bool {
        self.active_override.selected_model.is_some()
    }

    pub(crate) fn text_only_model(&self) -> bool {
        self.active_override
            .selected_model
            .as_ref()
            .and_then(|selected| self.models.iter().find(|model| selected.matches(model)))
            .is_some_and(|model| {
                !model
                    .capabilities
                    .input_modalities
                    .contains(&vela_protocol::Modality::Image)
            })
    }

    /// Resolves a profile's route using the same qualified and unambiguous matching as the router.
    pub(crate) fn resolve_model(&self, raw_model_id: &str) -> Option<&ModelDescriptor> {
        let model_id = raw_model_id.trim();
        if let Some((id, provider)) = model_id.rsplit_once(':')
            && self.providers.contains_key(provider)
        {
            return self
                .models
                .iter()
                .find(|model| model.provider == provider && model.model_id == id);
        }
        let mut matches = self
            .models
            .iter()
            .filter(|model| model.model_id == model_id);
        let model = matches.next()?;
        matches.next().is_none().then_some(model)
    }

    pub(crate) fn activate_profile(&mut self, profile: &ProfileSummary) {
        self.active_override.selected_model =
            self.resolve_model(&profile.model_id)
                .map(|model| SelectedModel {
                    provider: model.provider.clone(),
                    model_id: model.model_id.clone(),
                    thinking_effort: profile.thinking_effort,
                    context_window: model.capabilities.context_window,
                });
        self.active_override.active_profile_id = Some(profile.profile_id.clone());
        self.active_override.policy_mode = profile.policy_mode;
    }

    pub(crate) fn matching_models(&self, query: &str) -> impl Iterator<Item = &ModelDescriptor> {
        let needle = query.trim().to_ascii_lowercase();
        self.models.iter().filter(move |model| {
            needle.is_empty()
                || model.model_id.to_ascii_lowercase().contains(&needle)
                || model.provider.to_ascii_lowercase().contains(&needle)
                || format!("{}/{}", model.provider, model.model_id)
                    .to_ascii_lowercase()
                    .contains(&needle)
                || format!("{}:{}", model.model_id, model.provider)
                    .to_ascii_lowercase()
                    .contains(&needle)
                || model
                    .display_name
                    .as_ref()
                    .is_some_and(|name| name.to_ascii_lowercase().contains(&needle))
        })
    }

    pub(crate) fn profile_for_model(&self, model: &ModelDescriptor) -> Option<&ProfileSummary> {
        self.profiles
            .iter()
            .filter(|profile| self.resolve_model(&profile.model_id) == Some(model))
            .min_by_key(|profile| {
                (
                    Some(&profile.profile_id) != self.active_override.active_profile_id.as_ref(),
                    !profile.is_default,
                )
            })
    }

    pub(crate) fn is_default_model(&self, model: &ModelDescriptor) -> bool {
        self.profiles.iter().any(|profile| {
            profile.is_default && self.resolve_model(&profile.model_id) == Some(model)
        })
    }

    pub(crate) fn active_model_index(&self) -> usize {
        self.active_override
            .selected_model
            .as_ref()
            .and_then(|current| self.models.iter().position(|model| current.matches(model)))
            .unwrap_or_default()
    }

    /// Returns `true` when hybrid `worker` delegation is active.
    #[must_use]
    pub const fn has_hybrid_workers(&self) -> bool {
        self.hybrid.worker.is_some()
    }

    pub(crate) fn committed_hybrid_draft(&self) -> HybridDraft {
        let split = |route: &Option<String>| {
            route
                .as_deref()
                .and_then(|raw| raw.split_once('/'))
                .map(|(p, m)| (p.to_owned(), m.to_owned()))
        };
        let manager = self
            .active_override
            .selected_model
            .as_ref()
            .map(|m| (m.provider.clone(), m.model_id.clone()));
        let worker = split(&self.hybrid.worker);
        HybridDraft {
            initial_manager: manager.clone(),
            initial_worker: worker.clone(),
            manager,
            worker,
            ..HybridDraft::default()
        }
    }

    pub(crate) fn model_roles(&self, model: &ModelDescriptor) -> ModelRoles {
        if let Some(draft) = self.hybrid_draft.as_ref() {
            return draft.roles_for(&model.provider, &model.model_id);
        }
        let route = format!("{}/{}", model.provider, model.model_id);
        let manager = self
            .active_override
            .selected_model
            .as_ref()
            .is_some_and(|active| active.matches(model));
        let worker = self.hybrid.worker.as_deref() == Some(&route);
        ModelRoles { manager, worker }
    }
}
