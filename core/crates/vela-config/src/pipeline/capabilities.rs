//! Resolve model declarations against a provider's local defaults and exact templates.
use std::collections::BTreeSet;
use std::fmt;

use serde::Deserialize;
use serde::de::{self, MapAccess, Visitor, value::MapAccessDeserializer};
use toml::{Table, Value};
use vela_protocol::ModelCapabilities;
use vela_protocol::contracts::config::{
    ConfigReloadError, ModelProtocol, ModelSpec, ProtocolDialect, ProviderProtocols,
};

use super::{protocols, reload_err};
use crate::models_dev::Model;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub(crate) struct ModelSpecList(Vec<RawModelSpec>);

#[derive(Debug, Clone, PartialEq)]
enum RawModelSpec {
    Short(String),
    Full(ModelDeclaration),
}

impl<'de> Deserialize<'de> for RawModelSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RawModelSpecVisitor;

        impl<'de> Visitor<'de> for RawModelSpecVisitor {
            type Value = RawModelSpec;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a model ID string or a model table { id = \"...\", ... }")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RawModelSpec::Short(value.to_owned()))
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                ModelDeclaration::deserialize(MapAccessDeserializer::new(map))
                    .map(RawModelSpec::Full)
            }
        }

        deserializer.deserialize_any(RawModelSpecVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelDeclaration {
    pub id: String,
    display_name: Option<String>,
    protocol: Option<ModelProtocol>,
    #[serde(default)]
    capabilities: Table,
}

impl ModelSpecList {
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|item| match item {
            RawModelSpec::Short(name) => name == id,
            RawModelSpec::Full(model) => model.id == id,
        })
    }

    pub(crate) fn resolve(
        &self,
        provider: &str,
        policy: &ProviderProtocols,
        templates: &[ModelSpec],
    ) -> Result<Vec<ModelSpec>, ConfigReloadError> {
        let resolver = ModelResolver::new(policy, templates);
        let mut seen = BTreeSet::new();
        let mut models = Vec::with_capacity(self.0.len());
        for (index, raw) in self.0.iter().enumerate() {
            let path = format!("providers.{provider}.models[{index}]");
            let (id, overrides) = match raw {
                RawModelSpec::Short(id) => (id, None),
                RawModelSpec::Full(table) => (&table.id, Some(table)),
            };
            if id.trim().is_empty() {
                return Err(reload_err(
                    format!("{path}.id"),
                    "model id must not be empty",
                ));
            }
            if !seen.insert(id) {
                return Err(reload_err(
                    format!("{path}.id"),
                    format!("duplicate model id `{id}` in provider `{provider}`"),
                ));
            }
            models.push(resolver.resolve(id, overrides, None, &path)?);
        }
        Ok(models)
    }
}

/// The same local defaults are used by configuration reads, edits and catalog imports.
pub(crate) struct ModelResolver<'a> {
    policy: &'a ProviderProtocols,
    templates: &'a [ModelSpec],
}

impl<'a> ModelResolver<'a> {
    pub(crate) fn new(policy: &'a ProviderProtocols, templates: &'a [ModelSpec]) -> Self {
        Self { policy, templates }
    }

    pub(crate) fn baseline(&self, id: &str, explicit: Option<ModelProtocol>) -> ModelSpec {
        let template = self.templates.iter().find(|m| m.id == id);
        let (protocol, thinking_mode) =
            self.policy
                .model_defaults(id, explicit, template.map(|m| m.protocol));
        if let Some(base) = template
            && base.protocol == protocol
        {
            return base.clone();
        }
        // Switching protocols must not carry over native tools or reasoning defaults.
        let mut caps = template.map_or_else(ModelCapabilities::default, |m| m.capabilities.clone());
        caps.preserve_thinking = self.policy.dialect == ProtocolDialect::DeepSeek
            || matches!(
                protocol,
                ModelProtocol::Messages | ModelProtocol::GenerateContent
            );
        caps.hosted_web_search = false;
        caps.thinking_mode = thinking_mode;
        let allowed = self.policy.supported_efforts(protocol);
        caps.thinking
            .supported_efforts
            .retain(|e| allowed.contains(e));
        caps.thinking.default_effort = caps.thinking.default_effort.filter(|e| allowed.contains(e));
        ModelSpec {
            id: id.to_owned(),
            display_name: template.and_then(|m| m.display_name.clone()),
            protocol,
            capabilities: caps,
        }
    }

    pub(super) fn resolve(
        &self,
        id: &str,
        declaration: Option<&ModelDeclaration>,
        metadata: Option<&Model>,
        path: &str,
    ) -> Result<ModelSpec, ConfigReloadError> {
        let mut spec = self.baseline(id, declaration.and_then(|m| m.protocol));
        if let Some(record) = metadata {
            let allowed = self.policy.supported_efforts(spec.protocol);
            if let Some(name) = record.display_name() {
                spec.display_name = Some(name.to_owned());
            }
            record.apply_capabilities(&mut spec.capabilities, spec.protocol, allowed);
        }
        if let Some(model) = declaration {
            apply_overrides(
                &mut spec,
                model.display_name.as_deref(),
                &model.capabilities,
                path,
            )?;
        }
        validate(self.policy, &spec, path)?;
        Ok(spec)
    }
}

fn apply_overrides(
    spec: &mut ModelSpec,
    display_name: Option<&str>,
    overrides: &Table,
    path: &str,
) -> Result<(), ConfigReloadError> {
    if let Some(name) = display_name {
        if name.chars().any(char::is_control) {
            return Err(reload_err(
                format!("{path}.display_name"),
                "invalid display name",
            ));
        }
        spec.display_name = Some(name.to_owned());
    }
    if !overrides.is_empty() {
        let mut merged = as_table(&spec.capabilities, path)?;
        // Turning thinking off drops inherited tiers, but contradictory explicit values still fail.
        if overrides
            .get("thinking")
            .and_then(|v| v.get("supported"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            merged.remove("thinking");
        }
        overlay(&mut merged, overrides);
        spec.capabilities = merged.try_into().map_err(|err| {
            let mut field = String::new();
            let mut detail = err.message().to_owned();
            for (key, value) in overrides {
                let single = Table::from_iter([(key.clone(), value.clone())]);
                if let Err(field_err) = single.try_into::<ModelCapabilities>() {
                    field = format!(".{key}");
                    field_err.message().clone_into(&mut detail);
                    break;
                }
            }
            reload_err(format!("{path}.capabilities{field}"), detail)
        })?;
    }
    Ok(())
}

fn validate(
    policy: &ProviderProtocols,
    spec: &ModelSpec,
    path: &str,
) -> Result<(), ConfigReloadError> {
    if !policy.supported_protocols.contains(&spec.protocol) {
        return Err(reload_err(
            format!("{path}.protocol"),
            "model protocol is not supported by this provider",
        ));
    }
    let caps = &spec.capabilities;
    caps.validate()
        .map_err(|(field, message)| reload_err(format!("{path}.capabilities.{field}"), message))?;
    protocols::validate_mode(
        spec.protocol,
        caps.thinking_mode,
        &format!("{path}.capabilities.thinking_mode"),
    )?;
    let allowed = policy.supported_efforts(spec.protocol);
    if caps
        .thinking
        .supported_efforts
        .iter()
        .any(|e| !allowed.contains(e))
    {
        return Err(reload_err(
            format!("{path}.capabilities.thinking.supported_efforts"),
            "thinking effort is unsupported by the selected protocol and dialect",
        ));
    }
    if caps
        .thinking
        .default_effort
        .is_some_and(|e| !allowed.contains(&e))
    {
        return Err(reload_err(
            format!("{path}.capabilities.thinking.default_effort"),
            "default effort is unsupported by the selected protocol and dialect",
        ));
    }
    if caps.hosted_web_search
        && spec.protocol == ModelProtocol::ChatCompletions
        && policy.dialect != ProtocolDialect::DeepSeek
    {
        return Err(reload_err(
            format!("{path}.capabilities.hosted_web_search"),
            "hosted web search requires Responses, Messages, GenerateContent or DeepSeek Chat Completions",
        ));
    }
    Ok(())
}

fn overlay(base: &mut Table, patch: &Table) {
    for (key, value) in patch {
        // Pricing is one atomic record: a local `pricing` table replaces inherited
        // rates wholesale instead of mixing user prices with remote ones.
        let replace_wholesale = key == "pricing";
        if !replace_wholesale
            && let (Some(Value::Table(old)), Value::Table(new)) = (base.get_mut(key), value)
        {
            overlay(old, new);
        } else {
            base.insert(key.clone(), value.clone());
        }
    }
}

fn as_table(caps: &ModelCapabilities, path: &str) -> Result<Table, ConfigReloadError> {
    Table::try_from(caps).map_err(|e| reload_err(format!("{path}.capabilities"), e.to_string()))
}

pub(crate) fn difference(
    caps: &ModelCapabilities,
    base: &ModelCapabilities,
    path: &str,
) -> Result<Table, ConfigReloadError> {
    let mut changes = as_table(caps, path)?;
    let mut inherited = as_table(base, path)?;
    if base.thinking.supported && !caps.thinking.supported {
        // supported = false already resets inherited effort settings on read.
        if let Some(Value::Table(thinking)) = inherited.get_mut("thinking") {
            thinking.insert("supported_efforts".into(), Value::Array(Vec::new()));
        }
    }
    remove_inherited(&mut changes, &inherited);
    Ok(changes)
}

fn remove_inherited(changes: &mut Table, base: &Table) {
    changes.retain(|key, value| {
        let Some(old) = base.get(key) else {
            return true;
        };
        if let (Value::Table(current), Value::Table(previous)) = (&mut *value, old) {
            remove_inherited(current, previous);
            !current.is_empty()
        } else {
            value != old
        }
    });
}
