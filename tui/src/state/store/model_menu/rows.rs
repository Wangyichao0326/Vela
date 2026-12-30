//! Menu row primitives, shared formatting helpers, and top-level `Frame` projections.

use vela_protocol::ThinkingEffort;
use vela_protocol::contracts::config::ProfileSummary;
use vela_protocol::contracts::model::ModelDescriptor;

use crate::i18n::UiText;

use super::super::ConfigSlice;
use super::forms::{Auth, FormField, effort_key};
use super::model_rows::{
    add_model_rows, custom_model_rows, effort_rows, filtered_models, remove_rows, saved_rows,
};
use super::oauth_rows::{oauth_context, oauth_form_context, oauth_rows};
use super::provider_rows::{
    manage_rows, preset_rows, provider_actions, provider_rows, remove_context,
};
use super::{Field, Frame, Page, Saved};

#[derive(Debug, Clone, Copy)]
pub(crate) enum RoleChoice {
    Manager,
    Worker,
    ClearWorker,
}

#[derive(Debug)]
pub(crate) enum Action {
    Open(Box<Page>),
    ProviderPreset(Option<String>),
    ProviderPresetOAuth(&'static str),
    RefreshPresets,
    Field(FormField),
    Protocol,
    Auth,
    StartOAuth,
    OpenOAuthUrl,
    CopyOAuthUrl,
    CopyOAuthCode,
    ToggleOAuthManual,
    SubmitOAuthCallback,
    RetryOAuth,
    SaveProvider(bool),
    Mark(String),
    ToggleAll,
    AddSelected,
    ToggleTools,
    ToggleImages,
    ToggleThinking,
    ToggleEffort(ThinkingEffort),
    SaveCustom,
    ApplyRole(RoleChoice),
    ApplyEffort(Option<ThinkingEffort>),
    Test,
    Replace(ModelDescriptor),
    Remove,
    Select(ModelDescriptor),
    Root,
    Back,
    Discard,
}

impl Action {
    pub(super) fn open(page: Page) -> Self {
        Self::Open(Box::new(page))
    }
}

pub(crate) struct Row {
    pub(crate) title: UiText,
    pub(crate) detail: Option<UiText>,
    pub(crate) input: Option<(String, usize)>,
    pub(crate) action: Option<Action>,
}

impl Row {
    pub(super) fn action(title: UiText, action: Action) -> Self {
        Self {
            title,
            detail: None,
            input: None,
            action: Some(action),
        }
    }

    pub(super) fn key(key: &'static str, action: Action) -> Self {
        Self::action(UiText::key(key), action)
    }

    pub(super) fn field(key: &'static str, field: FormField, value: &Field) -> Self {
        let mut row = Self::key(key, Action::Field(field));
        row.input = Some(value.display());
        row
    }

    pub(super) fn detail(mut self, value: UiText) -> Self {
        self.detail = Some(value);
        self
    }

    pub(super) fn disabled(mut self, reason: &'static str) -> Self {
        self.detail = Some(UiText::key(reason));
        self.action = None;
        self
    }
}

pub(super) fn model_label(model: &ModelDescriptor) -> String {
    model
        .display_name
        .as_ref()
        .filter(|name| *name != &model.model_id)
        .map_or_else(
            || format!("{} · {}", model.provider, model.model_id),
            |name| format!("{} · {} ({})", model.provider, name, model.model_id),
        )
}

pub(crate) fn supports_effort(model: &ModelDescriptor) -> bool {
    let thinking = &model.capabilities.thinking;
    thinking.supported && !thinking.supported_efforts.is_empty()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelEffort {
    Default,
    Level(ThinkingEffort),
}

impl ModelEffort {
    pub(super) fn from_setting(effort: Option<ThinkingEffort>) -> Self {
        effort.map_or(Self::Default, Self::Level)
    }

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Default => "model-effort-default",
            Self::Level(effort) => effort_key(effort),
        }
    }
}

pub(crate) fn model_effort(config: &ConfigSlice, model: &ModelDescriptor) -> Option<ModelEffort> {
    config
        .active_override
        .selected_model
        .as_ref()
        .filter(|current| current.matches(model))
        .map(|current| current.thinking_effort)
        .or_else(|| {
            config
                .profile_for_model(model)
                .map(|profile| profile.thinking_effort)
        })
        .map(ModelEffort::from_setting)
}

pub(super) fn matches_filter(query: &str, text: &str) -> bool {
    text.to_lowercase().contains(&query.trim().to_lowercase())
}

pub(super) fn route_profiles<'a>(
    config: &'a ConfigSlice,
    provider: &'a str,
) -> impl Iterator<Item = &'a ProfileSummary> {
    config.profiles.iter().filter(move |profile| {
        (!profile.profile_id.as_str().starts_with("vela-model:") || profile.is_default)
            && config
                .resolve_model(&profile.model_id)
                .is_some_and(|model| model.provider == provider)
    })
}

impl Frame {
    pub(crate) fn title(&self) -> &'static str {
        match self.page {
            Page::Manage => "model-manage-title",
            Page::Provider(_) => "model-provider-manage-title",
            Page::Presets | Page::ProviderForm(_) => "model-provider-title",
            Page::OAuthLogin(_) => "model-oauth-title",
            Page::Models { .. } | Page::ModelForm(_) => "model-add-title",
            Page::TestModels(_) | Page::Test(_) => "model-probe-title",
            Page::Remove { .. } | Page::Replacements(_) => "model-remove-title",
            Page::Role(_) => "model-role-title",
            Page::Thinking(_) => "model-thinking-title",
            Page::Saved(_) => "model-saved-title",
            Page::Discard => "model-discard-title",
        }
    }

    pub(crate) fn search(&self) -> bool {
        matches!(
            self.page,
            Page::Manage
                | Page::Presets
                | Page::Models { .. }
                | Page::TestModels(_)
                | Page::Replacements(_)
                | Page::Saved(Saved::SelectAdded { .. })
        )
    }

    pub(crate) fn rows(&self, config: &ConfigSlice) -> Vec<Row> {
        let query = &self.picker.query;
        match &self.page {
            Page::Manage => manage_rows(config, query).rows,
            Page::Provider(provider) => provider_actions(config, provider),
            Page::Presets => preset_rows(config, query),
            Page::ProviderForm(form) => provider_rows(form),
            Page::OAuthLogin(login) => oauth_rows(login),
            Page::Models { provider, selected } => {
                add_model_rows(config, provider, selected, query)
            }
            Page::ModelForm(form) => custom_model_rows(form, config),
            Page::Role(model) => {
                let roles = config.model_roles(model);
                let manager = if roles.manager {
                    Row::key("model-role-manager", Action::Back)
                        .detail(UiText::key("picker-current"))
                } else {
                    Row::key("model-role-manager", Action::ApplyRole(RoleChoice::Manager))
                };
                let worker = if roles.worker {
                    Row::key(
                        "model-role-clear-worker",
                        Action::ApplyRole(RoleChoice::ClearWorker),
                    )
                } else {
                    Row::key("model-role-worker", Action::ApplyRole(RoleChoice::Worker))
                };
                vec![manager, worker]
            }
            Page::Thinking(model) => effort_rows(config, model),
            Page::TestModels(provider) => {
                filtered_models(config, query, |model| model.provider == *provider)
                    .map(|model| {
                        Row::action(
                            UiText::from(model_label(model)),
                            Action::open(Page::Test(model.clone())),
                        )
                    })
                    .collect()
            }
            Page::Test(_) => vec![
                Row::key(
                    if self.status.is_empty() {
                        "model-start-test"
                    } else {
                        "model-retry"
                    },
                    Action::Test,
                ),
                Row::key("model-back", Action::Back),
            ],
            Page::Remove {
                provider,
                replacement,
                require_replacement,
            } => remove_rows(config, provider, replacement.as_ref(), *require_replacement),
            Page::Replacements(provider) => {
                filtered_models(config, query, |model| model.provider != *provider)
                    .map(|model| {
                        Row::action(
                            UiText::from(model_label(model)),
                            Action::Replace(model.clone()),
                        )
                    })
                    .collect()
            }
            Page::Saved(saved) => saved_rows(config, saved, query),
            Page::Discard => vec![
                Row::key("model-continue-editing", Action::Back),
                Row::key("model-discard", Action::Discard),
            ],
        }
    }

    pub(crate) fn context(&self, config: &ConfigSlice) -> Vec<UiText> {
        match &self.page {
            Page::ProviderForm(form) if form.auth == Auth::Inline => {
                vec![UiText::key("model-key-storage")]
            }
            Page::ProviderForm(form) if form.auth == Auth::OAuth => oauth_form_context(form),
            Page::OAuthLogin(login) => oauth_context(login),
            Page::Presets if config.presets.is_none() => {
                vec![UiText::key("model-catalog-unavailable")]
            }
            Page::Provider(provider) => {
                let mut lines = vec![UiText::from(provider.as_str())];
                let models: Vec<_> = config
                    .models
                    .iter()
                    .filter(|model| model.provider == *provider)
                    .map(|model| model.model_id.as_str())
                    .collect();
                if !models.is_empty() {
                    lines.push(UiText::from(models.join(" · ")));
                }
                lines
            }
            Page::Models { provider, selected } => {
                if selected.is_empty() {
                    vec![UiText::from(provider.as_str())]
                } else {
                    vec![UiText::with_args(
                        "model-provider-selected",
                        [
                            ("provider", provider.clone()),
                            ("count", selected.len().to_string()),
                        ],
                    )]
                }
            }
            Page::Replacements(provider) => {
                vec![UiText::from(provider.as_str())]
            }
            Page::TestModels(provider) => {
                let mut lines = vec![UiText::from(provider.as_str())];
                if !config
                    .models
                    .iter()
                    .any(|model| model.provider == *provider)
                {
                    lines.push(UiText::key("model-no-test-models"));
                }
                lines
            }
            Page::ModelForm(form) => vec![UiText::from(form.provider.as_str())],
            Page::Role(model) | Page::Thinking(model) => vec![UiText::from(model_label(model))],
            Page::Test(model) => vec![
                UiText::from(model_label(model)),
                UiText::key("model-probe-cost"),
            ],
            Page::Remove { provider, .. } => remove_context(config, provider),
            _ => Vec::new(),
        }
    }
}
