//! Provider management, preset directory, and provider form row projections.

use std::collections::BTreeSet;

use vela_core::auth::providers::{self, AuthFlowKind, OAuthProviderSpec};
use vela_protocol::contracts::config::{ModelProtocol, PresetSyncStatus, ProtocolDialect};

use crate::i18n::UiText;

use super::super::ConfigSlice;
use super::Page;
use super::forms::{Auth, FormField, ProviderForm, presets};
use super::rows::{Action, Row, matches_filter, route_profiles};

pub(super) fn remove_context(config: &ConfigSlice, provider: &str) -> Vec<UiText> {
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

pub(super) fn provider_actions(config: &ConfigSlice, provider: &str) -> Vec<Row> {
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

pub(super) fn preset_rows(config: &ConfigSlice, query: &str) -> Vec<Row> {
    preset_rows_grouped(config, query).0
}

pub(super) fn protocol_label(protocol: ModelProtocol) -> &'static str {
    match protocol {
        ModelProtocol::ChatCompletions => "Chat Completions",
        ModelProtocol::Responses => "Responses",
        ModelProtocol::Messages => "Messages",
        ModelProtocol::GenerateContent => "GenerateContent",
    }
}

pub(super) fn provider_rows(form: &ProviderForm) -> Vec<Row> {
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
