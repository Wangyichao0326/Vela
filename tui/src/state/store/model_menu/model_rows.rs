//! Model selection, custom model form, effort, removal, and saved confirmation rows.

use std::collections::BTreeSet;

use vela_protocol::contracts::config::{ModelSpec, PresetSource};
use vela_protocol::contracts::model::ModelDescriptor;

use crate::i18n::UiText;

use super::super::ConfigSlice;
use super::forms::{FormField, ModelForm, effort_key, presets};
use super::provider_rows::protocol_label;
use super::rows::{
    Action, ModelEffort, Row, matches_filter, model_effort, model_label, route_profiles,
};
use super::{Page, Saved};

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

pub(super) fn add_model_rows(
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

pub(super) fn custom_model_rows(form: &ModelForm, config: &ConfigSlice) -> Vec<Row> {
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

pub(super) fn effort_rows(config: &ConfigSlice, model: &ModelDescriptor) -> Vec<Row> {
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

pub(super) fn filtered_models<'a>(
    config: &'a ConfigSlice,
    query: &str,
    include: impl Fn(&ModelDescriptor) -> bool + 'a,
) -> impl Iterator<Item = &'a ModelDescriptor> {
    config
        .matching_models(query)
        .filter(move |model| include(model))
}

pub(super) fn remove_rows(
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

pub(super) fn saved_rows(config: &ConfigSlice, saved: &Saved, query: &str) -> Vec<Row> {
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
