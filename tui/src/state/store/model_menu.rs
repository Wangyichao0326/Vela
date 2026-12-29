//! State and read-only row projections for the nested model menus.

use std::collections::BTreeSet;
use std::fmt;

use vela_core::auth::providers::{self, AuthFlowKind, OAuthProviderSpec};
use vela_protocol::ThinkingEffort;
use vela_protocol::contracts::config::{
    ModelProtocol, ModelSpec, PresetSyncStatus, ProtocolDialect, ProviderPreset, ProviderProtocols,
};
use vela_protocol::contracts::model::ModelDescriptor;

use crate::i18n::UiText;

use super::{ConfigSlice, PickerState, TextBuffer};

/// Nested pages within the centered model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMenu {
    pub(crate) root: Option<PickerState>,
    pub(crate) pages: Vec<Frame>,
    pub(crate) pending: Option<Pending>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) page: Page,
    pub(crate) picker: PickerState,
    pub(crate) status: Vec<UiText>,
    pub(crate) dirty: bool,
}

impl Frame {
    pub(crate) fn new(page: Page) -> Self {
        Self {
            page,
            picker: PickerState::default(),
            status: Vec::new(),
            dirty: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Page {
    Manage,
    Presets,
    Provider(String),
    ProviderForm(ProviderForm),
    OAuthLogin(OAuthLoginState),
    Models {
        provider: String,
        selected: BTreeSet<String>,
    },
    ModelForm(ModelForm),
    Thinking(ModelDescriptor),
    TestModels(String),
    Test(ModelDescriptor),
    Remove {
        provider: String,
        replacement: Option<ModelDescriptor>,
        require_replacement: bool,
    },
    Replacements(String),
    Saved(Saved),
    Discard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Saved {
    Provider(String),
    Models { provider: String, ids: Vec<String> },
    Removed,
    SelectAdded { provider: String, ids: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AfterSave {
    Provider { name: String, add_models: bool },
    Models { provider: String, ids: Vec<String> },
    Thinking(ModelDescriptor),
    Removed { select: Option<ModelDescriptor> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pending {
    Save { id: u64, after: AfterSave },
    Test(u64),
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Field {
    pub(crate) buffer: TextBuffer,
    masked: bool,
}

impl fmt::Debug for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Field")
            .field("masked", &self.masked)
            .finish_non_exhaustive()
    }
}

impl Field {
    fn new(text: &str) -> Self {
        let mut buffer = TextBuffer::new();
        buffer.set_text(text.to_owned(), false);
        Self {
            buffer,
            masked: false,
        }
    }

    fn display(&self) -> (String, usize) {
        let text = self.buffer.as_str();
        let cursor = self.buffer.cursor_byte();
        if self.masked {
            let prefix = "•".repeat(text[..cursor].chars().count());
            let index = prefix.len();
            return (prefix + &"•".repeat(text[cursor..].chars().count()), index);
        }
        (text.to_owned(), cursor)
    }
}

#[allow(
    clippy::enum_variant_names,
    reason = "OAuth is the standard protocol name matching ProviderCredential::OAuth"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Auth {
    None,
    Environment,
    Inline,
    OAuth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OAuthStage {
    Starting,
    Waiting {
        auth_url: String,
        browser_opened: bool,
    },
    DeviceCode {
        verification_uri: String,
        user_code: String,
        browser_opened: bool,
        expires_in_secs: u64,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthLoginState {
    pub(crate) id: u64,
    pub(crate) target: crate::state::oauth::OAuthTarget,
    pub(crate) stage: OAuthStage,
    pub(crate) callback: Field,
    pub(crate) manual: bool,
}

impl OAuthLoginState {
    pub(crate) fn new(id: u64, target: crate::state::oauth::OAuthTarget) -> Self {
        Self {
            id,
            target,
            stage: OAuthStage::Starting,
            callback: Field::default(),
            manual: false,
        }
    }

    pub(crate) fn auth_url(&self) -> Option<&str> {
        match &self.stage {
            OAuthStage::Waiting { auth_url, .. } => Some(auth_url.as_str()),
            OAuthStage::DeviceCode {
                verification_uri, ..
            } => Some(verification_uri.as_str()),
            OAuthStage::Starting | OAuthStage::Failed(_) => None,
        }
    }

    pub(crate) fn user_code(&self) -> Option<&str> {
        match &self.stage {
            OAuthStage::DeviceCode { user_code, .. } => Some(user_code.as_str()),
            OAuthStage::Starting | OAuthStage::Waiting { .. } | OAuthStage::Failed(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderForm {
    pub(crate) preset_id: Option<String>,
    pub(crate) name: Field,
    pub(crate) url: Field,
    pub(crate) key_env: Field,
    pub(crate) key: Field,
    pub(crate) oauth_account: Box<Field>,
    pub(crate) protocols: ProviderProtocols,
    pub(crate) auth: Auth,
    pub(crate) oauth_ready: bool,
    pub(crate) oauth_label: Option<String>,
}

impl ProviderForm {
    pub(crate) fn oauth_spec(&self) -> Option<&'static OAuthProviderSpec> {
        self.preset_id.as_deref().and_then(providers::by_preset_id)
    }

    pub(crate) fn supports_oauth(&self) -> bool {
        self.oauth_spec().is_some()
    }

    pub(crate) fn is_key_provisioning(&self) -> bool {
        self.oauth_spec()
            .is_some_and(|spec| spec.flow == AuthFlowKind::PkceApiKey)
    }

    pub(crate) fn new(preset: Option<&ProviderPreset>, config: &ConfigSlice) -> Self {
        let id = preset.map_or("", |preset| preset.id.as_str());
        let name = if id.is_empty() || !config.providers.contains_key(id) {
            id.to_owned()
        } else {
            (2..=config.providers.len().saturating_add(1))
                .map(|suffix| format!("{id}-{suffix}"))
                .find(|name| !config.providers.contains_key(name))
                .unwrap_or_default()
        };
        let env = preset.and_then(|preset| preset.api_key_env.as_deref());
        Self {
            preset_id: preset.map(|preset| preset.id.clone()),
            name: Field::new(&name),
            url: Field::new(preset.map_or("", |preset| preset.base_url.as_str())),
            key_env: Field::new(env.unwrap_or_default()),
            key: Field {
                masked: true,
                ..Field::default()
            },
            oauth_account: Box::new(Field::new("default")),
            protocols: preset.map_or_else(
                || ProviderProtocols::single(ModelProtocol::ChatCompletions),
                |p| p.protocols.clone(),
            ),
            auth: if preset.is_some() && env.is_none() {
                Auth::None
            } else {
                Auth::Inline
            },
            oauth_ready: false,
            oauth_label: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelForm {
    pub(crate) provider: String,
    pub(crate) protocol: Option<ModelProtocol>,
    pub(crate) id: Field,
    pub(crate) name: Field,
    pub(crate) context: Field,
    pub(crate) tool_calling: bool,
    pub(crate) thinking: bool,
    pub(crate) image_input: bool,
    pub(crate) efforts: BTreeSet<ThinkingEffort>,
}

impl ModelForm {
    pub(crate) fn allowed_efforts(&self, config: &ConfigSlice) -> &'static [ThinkingEffort] {
        let Some(provider) = config.providers.get(&self.provider) else {
            return &[];
        };
        let protocol = provider.protocol_for(self.id.buffer.as_str().trim(), self.protocol);
        provider.protocols.supported_efforts(protocol)
    }

    pub(crate) fn cycle_protocol(&mut self, config: &ConfigSlice) {
        let Some(provider) = config.providers.get(&self.provider) else {
            return;
        };
        let choices = &provider.protocols.supported_protocols;
        self.protocol = match self.protocol {
            None => choices.first().copied(),
            Some(current) => choices
                .iter()
                .position(|p| *p == current)
                .and_then(|i| choices.get(i + 1))
                .copied(),
        };
        let allowed = self.allowed_efforts(config);
        self.efforts.retain(|e| allowed.contains(e));
    }

    pub(crate) fn new(provider: String) -> Self {
        Self {
            provider,
            protocol: None,
            id: Field::default(),
            name: Field::default(),
            context: Field::default(),
            tool_calling: true,
            thinking: false,
            image_input: false,
            efforts: BTreeSet::new(),
        }
    }
}

pub(crate) const fn effort_key(effort: ThinkingEffort) -> &'static str {
    match effort {
        ThinkingEffort::Off => "effort-off",
        ThinkingEffort::Minimal => "effort-minimal",
        ThinkingEffort::Low => "effort-low",
        ThinkingEffort::Medium => "effort-medium",
        ThinkingEffort::High => "effort-high",
        ThinkingEffort::Max => "effort-max",
    }
}

pub(crate) fn presets(config: &ConfigSlice) -> &[ProviderPreset] {
    config
        .presets
        .as_ref()
        .map_or(&[], |snapshot| snapshot.providers.as_slice())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormField {
    ProviderName,
    Url,
    ApiKey,
    OAuthAccount,
    OAuthCallback,
    ModelId,
    ModelName,
    Context,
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
    fn open(page: Page) -> Self {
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
    fn action(title: UiText, action: Action) -> Self {
        Self {
            title,
            detail: None,
            input: None,
            action: Some(action),
        }
    }

    fn key(key: &'static str, action: Action) -> Self {
        Self::action(UiText::key(key), action)
    }

    fn field(key: &'static str, field: FormField, value: &Field) -> Self {
        let mut row = Self::key(key, Action::Field(field));
        row.input = Some(value.display());
        row
    }

    fn detail(mut self, value: UiText) -> Self {
        self.detail = Some(value);
        self
    }

    fn disabled(mut self, reason: &'static str) -> Self {
        self.detail = Some(UiText::key(reason));
        self.action = None;
        self
    }
}

pub(crate) fn model_label(model: &ModelDescriptor) -> String {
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
    fn from_setting(effort: Option<ThinkingEffort>) -> Self {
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

fn matches_filter(query: &str, text: &str) -> bool {
    text.to_lowercase().contains(&query.trim().to_lowercase())
}

pub(crate) fn route_profiles<'a>(
    config: &'a ConfigSlice,
    provider: &'a str,
) -> impl Iterator<Item = &'a vela_protocol::contracts::config::ProfileSummary> {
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
            Page::Thinking(model) => vec![UiText::from(model_label(model))],
            Page::Test(model) => vec![
                UiText::from(model_label(model)),
                UiText::key("model-probe-cost"),
            ],
            Page::Remove { provider, .. } => remove_context(config, provider),
            _ => Vec::new(),
        }
    }
}

fn remove_context(config: &ConfigSlice, provider: &str) -> Vec<UiText> {
    const MAX_LISTED_PROFILES: usize = 3;
    let models = config
        .models
        .iter()
        .filter(|model| model.provider == *provider)
        .count();
    let profiles: Vec<_> = route_profiles(config, provider)
        .map(|profile| profile.profile_id.as_str())
        .collect();
    let summary = if !profiles.is_empty() {
        UiText::with_args(
            "model-remove-impact",
            [
                ("provider", provider.to_owned()),
                ("models", models.to_string()),
                ("profiles", profiles.len().to_string()),
            ],
        )
    } else if models == 1 {
        UiText::with_args(
            "model-remove-summary-one",
            [("provider", provider.to_owned())],
        )
    } else {
        UiText::with_args(
            "model-remove-summary",
            [
                ("provider", provider.to_owned()),
                ("models", models.to_string()),
            ],
        )
    };
    let mut lines = vec![summary];
    if !profiles.is_empty() {
        let shown = profiles[..profiles.len().min(MAX_LISTED_PROFILES)].join(", ");
        let text = if profiles.len() > MAX_LISTED_PROFILES {
            format!("{shown} (+{})", profiles.len() - MAX_LISTED_PROFILES)
        } else {
            shown
        };
        lines.push(UiText::from(text));
    }
    if let Some(current) = config
        .active_override
        .selected_model
        .as_ref()
        .filter(|model| model.provider == *provider)
    {
        lines.push(UiText::with_args(
            "model-removes-current",
            [("model", current.model_id.as_str())],
        ));
    }
    lines
}

/// The add action follows the matching providers. Catalog actions come last.
pub(crate) struct ProviderRows {
    pub(crate) rows: Vec<Row>,
    pub(crate) matched: usize,
}

pub(crate) fn manage_rows(config: &ConfigSlice, query: &str) -> ProviderRows {
    let mut rows: Vec<_> = config
        .providers
        .keys()
        .filter(|name| matches_filter(query, name))
        .map(|name| {
            let count = config
                .models
                .iter()
                .filter(|model| model.provider == *name)
                .count();
            Row::action(
                UiText::from(name.as_str()),
                Action::open(Page::Provider(name.clone())),
            )
            .detail(if count == 1 {
                UiText::key("model-provider-one")
            } else {
                UiText::with_args("model-provider-count", [("count", count.to_string())])
            })
        })
        .collect();
    let matched = rows.len();
    rows.push(Row::key("model-add-provider", Action::open(Page::Presets)));
    if query.trim().is_empty() {
        rows.push(refresh_action(&config.preset_status));
    }
    ProviderRows { rows, matched }
}

fn refresh_action(status: &PresetSyncStatus) -> Row {
    let mut update = Row::key("model-catalog-update", Action::RefreshPresets);
    if status.refreshing {
        update.action = None;
        update.title = UiText::key("model-catalog-updating");
    } else if status.last_error.is_none() && status.revision > 0 {
        let minutes = status
            .checked_at
            .map(|time| time.elapsed().unwrap_or_default().as_secs() / 60);
        update.detail = Some(match minutes {
            None => UiText::key("model-catalog-local"),
            Some(0) => UiText::key("model-catalog-just-checked"),
            Some(n) => UiText::with_args("model-catalog-checked", [("minutes", n.to_string())]),
        });
    }
    update
}

fn provider_actions(config: &ConfigSlice, provider: &str) -> Vec<Row> {
    let test = Row::key(
        "model-test",
        Action::open(Page::TestModels(provider.to_owned())),
    );
    let test = if config.models.iter().any(|model| model.provider == provider) {
        test
    } else {
        test.disabled("model-no-test-models")
    };
    vec![
        Row::key(
            "model-add-models",
            Action::open(Page::Models {
                provider: provider.to_owned(),
                selected: BTreeSet::new(),
            }),
        ),
        test,
        Row::key(
            "model-remove",
            Action::open(Page::Remove {
                provider: provider.to_owned(),
                replacement: None,
                require_replacement: false,
            }),
        ),
    ]
}

fn oauth_shortcut_matches(query: &str, spec: &OAuthProviderSpec) -> bool {
    matches_filter(query, spec.preset_id)
        || matches_filter(query, spec.cli_name)
        || spec
            .cli_aliases
            .iter()
            .any(|alias| matches_filter(query, alias))
        || matches_filter(query, "oauth")
        || matches_filter(query, "login")
        || (spec.flow == AuthFlowKind::DeviceCode && matches_filter(query, "device"))
        || matches_filter(query, spec.search_terms)
}

pub(crate) fn preset_rows_grouped(config: &ConfigSlice, query: &str) -> (Vec<Row>, usize) {
    let list = presets(config);
    let mut rows = Vec::new();
    for spec in providers::OAUTH_PROVIDERS {
        if list.iter().any(|p| p.id == spec.preset_id && p.available)
            && oauth_shortcut_matches(query, spec)
        {
            rows.push(Row::key(
                spec.label_key,
                Action::ProviderPresetOAuth(spec.preset_id),
            ));
        }
    }
    let oauth_count = rows.len();
    rows.extend(
        list.iter()
            .filter(|preset| {
                matches_filter(query, &preset.name) || matches_filter(query, &preset.id)
            })
            .map(|preset| {
                let row = Row::action(
                    UiText::from(preset.name.as_str()),
                    Action::ProviderPreset(Some(preset.id.clone())),
                );
                if preset.available {
                    row
                } else {
                    row.disabled("model-adapter-unavailable")
                }
            }),
    );
    rows.push(Row::key(
        "model-custom-provider",
        Action::ProviderPreset(None),
    ));
    (rows, oauth_count)
}

fn preset_rows(config: &ConfigSlice, query: &str) -> Vec<Row> {
    preset_rows_grouped(config, query).0
}

fn protocol_label(protocol: ModelProtocol) -> &'static str {
    match protocol {
        ModelProtocol::ChatCompletions => "Chat Completions",
        ModelProtocol::Responses => "Responses",
        ModelProtocol::Messages => "Messages",
        ModelProtocol::GenerateContent => "GenerateContent",
    }
}

fn provider_rows(form: &ProviderForm) -> Vec<Row> {
    let policy = &form.protocols;
    let mut protocol = protocol_label(policy.default_protocol).to_owned();
    if policy.dialect == ProtocolDialect::DeepSeek {
        protocol.insert_str(0, "DeepSeek ");
    }
    for &other in &policy.supported_protocols {
        if other != policy.default_protocol {
            protocol.push_str(" / ");
            protocol.push_str(protocol_label(other));
        }
    }
    let mut protocol_row =
        Row::key("model-protocol", Action::Protocol).detail(UiText::from(protocol));
    if form.preset_id.is_some() {
        protocol_row.action = None;
    }
    let auth = match form.auth {
        Auth::None => "model-auth-none",
        Auth::Environment => "model-auth-env",
        Auth::Inline => "model-auth-inline",
        Auth::OAuth => "model-auth-oauth",
    };
    let mut rows = vec![
        Row::field("model-provider-name", FormField::ProviderName, &form.name),
        protocol_row,
        Row::field("model-base-url", FormField::Url, &form.url),
        Row::key("model-auth", Action::Auth).detail(UiText::key(auth)),
    ];
    match form.auth {
        Auth::None => {}
        Auth::Environment => rows.push(Row::field(
            "model-env-name",
            FormField::ApiKey,
            &form.key_env,
        )),
        Auth::Inline => rows.push(Row::field("model-key", FormField::ApiKey, &form.key)),
        Auth::OAuth => {
            if !form.is_key_provisioning() {
                rows.push(Row::field(
                    "model-oauth-account",
                    FormField::OAuthAccount,
                    &form.oauth_account,
                ));
            }
            if form.oauth_ready {
                let label = form
                    .oauth_label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        let raw = form.oauth_account.buffer.as_str().trim();
                        if raw.is_empty() { "default" } else { raw }
                    });
                rows.push(Row::key("model-oauth-reauth", Action::StartOAuth).detail(
                    UiText::with_args(
                        "model-oauth-status-connected",
                        [("account", label.to_owned())],
                    ),
                ));
            } else {
                rows.push(Row::key("model-oauth-start", Action::StartOAuth));
            }
        }
    }
    rows.extend([
        Row::key("model-save-provider-and-models", Action::SaveProvider(true)),
        Row::key("model-save-provider", Action::SaveProvider(false)),
        Row::key("model-back", Action::Back),
    ]);
    rows
}

fn oauth_form_context(form: &ProviderForm) -> Vec<UiText> {
    let Some(spec) = form.oauth_spec() else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if spec.unofficial {
        lines.push(UiText::key("model-oauth-unofficial-notice"));
    }
    lines.push(UiText::key(spec.storage_key));
    if let Some(env_name) = spec.client_id_env {
        lines.push(UiText::with_args(
            "model-oauth-client-id-env",
            [("env", env_name)],
        ));
    }
    lines
}

fn oauth_rows(login: &OAuthLoginState) -> Vec<Row> {
    match &login.stage {
        OAuthStage::Starting => vec![Row::key("model-oauth-cancel", Action::Back)],
        OAuthStage::Waiting { .. } if !login.manual => vec![
            Row::key("model-oauth-open-browser", Action::OpenOAuthUrl),
            Row::key("model-oauth-copy-url", Action::CopyOAuthUrl),
            Row::key("model-oauth-manual-mode", Action::ToggleOAuthManual),
            Row::key("model-oauth-cancel", Action::Back),
        ],
        OAuthStage::Waiting { .. } => vec![
            Row::field(
                "model-oauth-callback",
                FormField::OAuthCallback,
                &login.callback,
            ),
            Row::key("model-oauth-submit-callback", Action::SubmitOAuthCallback),
            Row::key("model-oauth-copy-url", Action::CopyOAuthUrl),
            Row::key("model-oauth-open-browser", Action::OpenOAuthUrl),
            Row::key("model-oauth-cancel", Action::Back),
        ],
        OAuthStage::DeviceCode { .. } => vec![
            Row::key("model-oauth-open-browser", Action::OpenOAuthUrl),
            Row::key("model-oauth-copy-code", Action::CopyOAuthCode),
            Row::key("model-oauth-copy-url", Action::CopyOAuthUrl),
            Row::key("model-oauth-cancel", Action::Back),
        ],
        OAuthStage::Failed(_) => vec![
            Row::key("model-retry", Action::RetryOAuth),
            Row::key("model-back", Action::Back),
        ],
    }
}

fn oauth_context(login: &OAuthLoginState) -> Vec<UiText> {
    let mut lines = Vec::new();
    if let Some(spec) = login.target.spec()
        && spec.unofficial
    {
        lines.push(UiText::key("model-oauth-unofficial-notice"));
    }
    match &login.stage {
        OAuthStage::Starting => lines.push(UiText::key("model-oauth-starting")),
        OAuthStage::Waiting {
            auth_url,
            browser_opened,
        } => {
            if login.manual {
                lines.push(UiText::key("model-oauth-waiting-manual"));
                if !*browser_opened {
                    lines.push(UiText::from(auth_url.as_str()));
                } else if let Some(uri) = extract_redirect_uri(auth_url) {
                    lines.push(UiText::with_args("model-oauth-listening", [("uri", uri)]));
                }
                if let Some(hint) = callback_input_hint(login.callback.buffer.as_str()) {
                    lines.push(UiText::key(hint));
                }
            } else {
                lines.push(UiText::key("model-oauth-waiting-browser"));
                if let Some(uri) = extract_redirect_uri(auth_url) {
                    lines.push(UiText::with_args("model-oauth-listening", [("uri", uri)]));
                }
                lines.push(UiText::key("model-oauth-waiting-tip"));
            }
        }
        OAuthStage::DeviceCode {
            verification_uri,
            user_code,
            browser_opened,
            expires_in_secs,
        } => {
            lines.push(UiText::key(if *browser_opened {
                "model-oauth-device-opened"
            } else {
                "model-oauth-device-manual"
            }));
            lines.push(UiText::with_args(
                "model-oauth-device-code",
                [("code", user_code.clone())],
            ));
            lines.push(UiText::with_args(
                "model-oauth-device-url",
                [("url", verification_uri.clone())],
            ));
            let minutes = expires_in_secs.div_ceil(60);
            lines.push(UiText::with_args(
                "model-oauth-device-waiting",
                [("minutes", minutes.to_string())],
            ));
        }
        OAuthStage::Failed(error) => lines.push(UiText::with_args(
            "model-oauth-failed",
            [("error", error.clone())],
        )),
    }
    lines
}

fn extract_redirect_uri(auth_url: &str) -> Option<String> {
    let parsed = url::Url::parse(auth_url).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri" || k == "callback_url")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
}

fn callback_input_hint(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let mut has_code = false;
    let mut has_error = false;
    for (k, v) in parsed.query_pairs() {
        if v.is_empty() {
            continue;
        }
        match k.as_ref() {
            "code" => has_code = true,
            "error" => has_error = true,
            _ => {}
        }
    }
    if has_error {
        Some("model-oauth-callback-error-detected")
    } else if has_code {
        Some("model-oauth-callback-detected")
    } else {
        None
    }
}

pub(crate) fn model_presets<'a>(config: &'a ConfigSlice, provider: &str) -> &'a [ModelSpec] {
    let Some(instance) = config.providers.get(provider) else {
        return &[];
    };
    presets(config)
        .iter()
        .find(|preset| {
            instance.preset_id.as_ref() == Some(&preset.id)
                && instance.protocols == preset.protocols
        })
        .map_or(&[], |preset| preset.models.as_slice())
}

fn matches_spec_filter(spec: &ModelSpec, query: &str) -> bool {
    matches_filter(query, &spec.id)
        || spec
            .display_name
            .as_ref()
            .is_some_and(|name| matches_filter(query, name))
}

fn is_model_added(config: &ConfigSlice, provider: &str, model_id: &str) -> bool {
    config
        .models
        .iter()
        .any(|m| m.provider == provider && m.model_id == model_id)
}

pub(crate) fn selectable_preset_ids(
    config: &ConfigSlice,
    provider: &str,
    query: &str,
) -> Vec<String> {
    model_presets(config, provider)
        .iter()
        .filter(|spec| {
            !is_model_added(config, provider, &spec.id)
                && !config.model_deprecated(provider, &spec.id)
                && matches_spec_filter(spec, query)
        })
        .map(|spec| spec.id.clone())
        .collect()
}

fn select_all_row(selectable: &[String], selected: &BTreeSet<String>) -> Row {
    let selected_visible = selectable
        .iter()
        .filter(|id| selected.contains(*id))
        .count();
    let mark = if selected_visible == selectable.len() {
        "x"
    } else if selected_visible > 0 {
        "-"
    } else {
        " "
    };
    Row::action(
        UiText::with_args(
            "model-select-all",
            [
                ("mark", mark.to_owned()),
                ("count", selectable.len().to_string()),
            ],
        ),
        Action::ToggleAll,
    )
}

fn preset_model_row(
    config: &ConfigSlice,
    provider: &str,
    selected: &BTreeSet<String>,
    spec: &ModelSpec,
) -> Row {
    let added = is_model_added(config, provider, &spec.id);
    let mark = if added || selected.contains(&spec.id) {
        'x'
    } else {
        ' '
    };
    let title = spec
        .display_name
        .as_ref()
        .filter(|name| *name != &spec.id)
        .map_or_else(|| spec.id.clone(), |name| format!("{name} ({})", spec.id));
    let mut row = Row::action(
        UiText::from(format!(
            "[{mark}] {title} · {}",
            protocol_label(spec.protocol)
        )),
        Action::Mark(spec.id.clone()),
    );
    if let Some(info) = config
        .providers
        .get(provider)
        .and_then(|p| p.preset_id.as_ref())
        .and_then(|id| config.presets.as_ref()?.metadata.get(id))
        .and_then(|models| models.get(&spec.id))
    {
        use vela_protocol::contracts::config::PresetSource;
        if info.deprecated {
            return row.disabled("model-catalog-deprecated");
        }
        let key = match info.source {
            PresetSource::Builtin => "model-catalog-builtin",
            PresetSource::Published => "model-catalog-published",
            PresetSource::Remote => "model-catalog-remote",
            PresetSource::User => "model-catalog-user",
        };
        row = row.detail(UiText::key(key));
    }
    if added {
        row.disabled("model-already-added")
    } else {
        row
    }
}

fn add_model_rows(
    config: &ConfigSlice,
    provider: &str,
    selected: &BTreeSet<String>,
    query: &str,
) -> Vec<Row> {
    let selectable = selectable_preset_ids(config, provider, query);
    let mut rows = Vec::new();
    if !selectable.is_empty() {
        rows.push(select_all_row(&selectable, selected));
    }
    rows.extend(
        model_presets(config, provider)
            .iter()
            .filter(|spec| matches_spec_filter(spec, query))
            .map(|spec| preset_model_row(config, provider, selected, spec)),
    );
    rows.push(Row::key(
        "model-custom-model",
        Action::open(Page::ModelForm(ModelForm::new(provider.to_owned()))),
    ));
    if !selected.is_empty() {
        rows.push(Row::action(
            UiText::with_args(
                "model-save-selected",
                [("count", selected.len().to_string())],
            ),
            Action::AddSelected,
        ));
    }
    rows
}

fn custom_model_rows(form: &ModelForm, config: &ConfigSlice) -> Vec<Row> {
    let toggle = |enabled| UiText::key(if enabled { "model-yes" } else { "model-no" });
    let mut rows = vec![
        Row::field("model-id", FormField::ModelId, &form.id),
        Row::field("model-display-name", FormField::ModelName, &form.name),
        Row::field("model-context-window", FormField::Context, &form.context),
        Row::key("model-tool-calling", Action::ToggleTools).detail(toggle(form.tool_calling)),
        Row::key("model-thinking-support", Action::ToggleThinking).detail(toggle(form.thinking)),
    ];
    if let Some(provider) = config.providers.get(&form.provider)
        && provider.protocols.supported_protocols.len() > 1
    {
        let protocol = provider.protocol_for(form.id.buffer.as_str().trim(), form.protocol);
        let name = protocol_label(protocol);
        let label = if form.protocol.is_some() {
            UiText::from(name)
        } else {
            UiText::with_args("model-protocol-auto", [("protocol", name.to_owned())])
        };
        rows.insert(
            1,
            Row::key("model-protocol", Action::Protocol).detail(label),
        );
    }
    if form.thinking {
        rows.extend(form.allowed_efforts(config).iter().copied().map(|effort| {
            Row::key(effort_key(effort), Action::ToggleEffort(effort))
                .detail(toggle(form.efforts.contains(&effort)))
        }));
    }
    rows.extend([
        Row::key("model-image-input", Action::ToggleImages).detail(toggle(form.image_input)),
        Row::key("model-save-model", Action::SaveCustom),
        Row::key("model-back", Action::Back),
    ]);
    rows
}

fn effort_rows(config: &ConfigSlice, model: &ModelDescriptor) -> Vec<Row> {
    let selected = model_effort(config, model);
    std::iter::once(None)
        .chain(
            model
                .capabilities
                .thinking
                .supported_efforts
                .iter()
                .copied()
                .map(Some),
        )
        .map(|effort| {
            let row = Row::key(
                effort.map_or("model-effort-provider-default", effort_key),
                Action::ApplyEffort(effort),
            );
            if selected == Some(ModelEffort::from_setting(effort)) {
                row.detail(UiText::key("picker-current"))
            } else {
                row
            }
        })
        .collect()
}

fn filtered_models<'a>(
    config: &'a ConfigSlice,
    query: &str,
    include: impl Fn(&ModelDescriptor) -> bool + 'a,
) -> impl Iterator<Item = &'a ModelDescriptor> {
    config
        .matching_models(query)
        .filter(move |model| include(model))
}

fn remove_rows(
    config: &ConfigSlice,
    provider: &str,
    replacement: Option<&ModelDescriptor>,
    require_replacement: bool,
) -> Vec<Row> {
    let mut rows = vec![Row::key("model-back", Action::Back)];
    let has_alternative = config.models.iter().any(|model| model.provider != provider);
    let in_use = require_replacement
        || route_profiles(config, provider).next().is_some()
        || config
            .active_override
            .selected_model
            .as_ref()
            .is_some_and(|model| model.provider == provider);
    if in_use && has_alternative {
        let mut choose = Row::key(
            "model-pick-replacement",
            Action::open(Page::Replacements(provider.to_owned())),
        );
        if let Some(model) = replacement {
            choose = choose.detail(UiText::from(model_label(model)));
        }
        rows.push(choose);
    }
    let remove = Row::key("model-confirm-remove", Action::Remove);
    rows.push(if in_use && has_alternative && replacement.is_none() {
        remove.disabled("model-replacement-required")
    } else {
        remove
    });
    rows
}

fn saved_rows(config: &ConfigSlice, saved: &Saved, query: &str) -> Vec<Row> {
    let open = |key, page| Row::key(key, Action::open(page));
    let models = |provider: &String| Page::Models {
        provider: provider.clone(),
        selected: BTreeSet::new(),
    };
    let mut rows = match saved {
        Saved::Provider(provider) => vec![
            open("model-add-models", models(provider)),
            open("model-test", Page::TestModels(provider.clone())),
        ],
        Saved::Models { provider, ids } => {
            let select = if ids.len() == 1 {
                config
                    .models
                    .iter()
                    .find(|model| model.provider == *provider && ids.contains(&model.model_id))
                    .map(|model| Row::key("model-select-added", Action::Select(model.clone())))
            } else {
                Some(open(
                    "model-select-added",
                    Page::Saved(Saved::SelectAdded {
                        provider: provider.clone(),
                        ids: ids.clone(),
                    }),
                ))
            };
            let mut rows: Vec<_> = select.into_iter().collect();
            rows.extend([
                open("model-add-more", models(provider)),
                open("model-test", Page::TestModels(provider.clone())),
            ]);
            rows
        }
        Saved::Removed => Vec::new(),
        Saved::SelectAdded { provider, ids } => filtered_models(config, query, |model| {
            model.provider == *provider && ids.contains(&model.model_id)
        })
        .map(|model| {
            Row::action(
                UiText::from(model_label(model)),
                Action::Select(model.clone()),
            )
        })
        .collect(),
    };
    rows.push(Row::key("model-return-picker", Action::Root));
    rows
}

#[cfg(test)]
mod tests {
    use super::Field;

    #[test]
    fn masked_field_hides_key_and_keeps_cursor_position() {
        let mut field = Field {
            masked: true,
            ..Field::default()
        };
        field.buffer.set_text("key密".to_owned(), false);
        field.buffer.move_left();

        let (display, cursor) = field.display();
        assert_eq!(display, "••••");
        assert_eq!(cursor, "•••".len());
        assert!(!format!("{field:?}").contains("key密"));
    }
}
