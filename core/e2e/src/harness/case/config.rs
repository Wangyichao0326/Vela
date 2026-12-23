//! Field-wise suite and case configuration overlays.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value as Json;
use toml::{Table, Value};

use super::CaseDefinitionError;
use crate::CaseConfigSummary;

const DEFAULT_TOML: &str = r#"
[core]
default_profile = "assistant"

[providers.mock]
default_protocol = "chat_completions"
models = ["mock-gpt"]

[profiles.assistant]
model_id = "mock-gpt:mock"
policy_mode = "interactive"
max_steps = 8
"#;

/// Field overrides applied to the repository's test configuration for a suite.
#[derive(Clone, Default)]
pub struct TestConfig {
    overrides: TestConfigOverride,
}

impl fmt::Debug for TestConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("TestConfig").finish_non_exhaustive()
    }
}

impl TestConfig {
    /// Uses the given settings as suite defaults.
    #[must_use]
    pub const fn with_overrides(overrides: TestConfigOverride) -> Self {
        Self { overrides }
    }
}

/// An explicit TOML overlay. Tables merge recursively and arrays replace earlier values.
#[derive(Clone, Default)]
pub struct TestConfigOverride(Table);

impl fmt::Debug for TestConfigOverride {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TestConfigOverride")
            .finish_non_exhaustive()
    }
}

impl TestConfigOverride {
    /// Parses a configuration layer.
    ///
    /// # Errors
    ///
    /// Returns a definition error if the layer is not valid TOML.
    pub fn from_toml(source: &str) -> Result<Self, CaseDefinitionError> {
        toml::from_str(source)
            .map(Self)
            .map_err(|error| definition("configuration overlay", error.message()))
    }

    /// Changes the default profile for the case.
    #[must_use]
    pub fn profile(profile: impl Into<String>) -> Self {
        let core = Table::from_iter([("default_profile".into(), Value::String(profile.into()))]);
        Self(Table::from_iter([("core".into(), Value::Table(core))]))
    }

    /// Builds a layer from a typed TOML table.
    #[must_use]
    pub const fn from_table(table: Table) -> Self {
        Self(table)
    }
}

pub(in crate::harness) struct EffectiveConfig {
    pub(in crate::harness) table: Table,
    pub(in crate::harness) summary: CaseConfigSummary,
    pub(in crate::harness) protected_values: Vec<String>,
}

pub(super) fn resolve(
    suite: &TestConfig,
    case: &TestConfigOverride,
) -> Result<EffectiveConfig, CaseDefinitionError> {
    let mut table: Table = toml::from_str(DEFAULT_TOML)
        .map_err(|error| definition("repository test configuration", error.message()))?;
    merge(&mut table, &suite.overrides.0);
    merge(&mut table, &case.0);
    validate(&table)?;

    let mut protected_values = Vec::new();
    for layer in [&suite.overrides.0, &case.0] {
        if let Some(secret) = at(layer, &["providers", "mock", "api_key"]).and_then(Value::as_str) {
            protected_values.push(secret.to_owned());
        }
        collect_environment_values(layer, &mut protected_values);
    }
    let summary = CaseConfigSummary {
        suite: report_fields(&suite.overrides.0, &protected_values),
        overrides: report_fields(&case.0, &protected_values),
        effective: report_fields(&table, &protected_values),
    };
    Ok(EffectiveConfig {
        table,
        summary,
        protected_values,
    })
}

fn merge(target: &mut Table, layer: &Table) {
    for (key, value) in layer {
        if let (Some(Value::Table(base)), Value::Table(overlay)) = (target.get_mut(key), value) {
            merge(base, overlay);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn validate(config: &Table) -> Result<(), CaseDefinitionError> {
    let providers = at(config, &["providers"])
        .and_then(Value::as_table)
        .ok_or_else(|| definition("providers", "expected the mock provider table"))?;
    if providers.len() != 1 || !providers.contains_key("mock") {
        return Err(definition(
            "providers",
            "expected exactly one provider named mock",
        ));
    }
    if at(config, &["providers", "mock", "default_protocol"]).and_then(Value::as_str)
        != Some("chat_completions")
    {
        return Err(definition(
            "providers.mock.default_protocol",
            "expected chat_completions",
        ));
    }
    let profile = at(config, &["core", "default_profile"])
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| definition("core.default_profile", "expected a profile name"))?;
    if at(config, &["profiles", profile, "model_id"])
        .and_then(Value::as_str)
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err(definition("profiles", "default profile needs a model_id"));
    }
    Ok(())
}

fn at<'a>(table: &'a Table, path: &[&str]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    let mut value = table.get(*first)?;
    for key in rest {
        value = value.get(*key)?;
    }
    Some(value)
}

fn report_fields(table: &Table, protected_values: &[String]) -> BTreeMap<String, Json> {
    let paths: &[&[&str]] = &[
        &["core", "default_profile"],
        &["core", "max_active_runs"],
        &["providers", "mock", "default_protocol"],
        &["providers", "mock", "max_concurrent_requests"],
        &["providers", "mock", "max_queued_requests"],
        &["providers", "mock", "max_retries"],
        &["providers", "mock", "timeout_secs"],
        &["gateway", "connection_queue_capacity"],
        &["session", "sqlite_synchronous"],
    ];
    let mut fields = BTreeMap::new();
    for path in paths {
        record_field(table, path, &mut fields);
    }
    if let Some(profiles) = table.get("profiles").and_then(Value::as_table) {
        for profile in profiles.keys() {
            for field in ["model_id", "policy_mode", "max_steps", "tool_allowlist"] {
                record_field(table, &["profiles", profile, field], &mut fields);
            }
        }
    }
    fields.retain(|path, _| {
        !protected_values
            .iter()
            .any(|value| !value.is_empty() && path.contains(value))
    });
    fields
}

fn record_field(table: &Table, path: &[&str], report: &mut BTreeMap<String, Json>) {
    let Some(value) = at(table, path) else { return };
    let known_shape = match value {
        Value::String(_) | Value::Integer(_) | Value::Boolean(_) => true,
        Value::Array(items) => items.iter().all(Value::is_str),
        Value::Table(fields) if path.last() == Some(&"tool_allowlist") => {
            fields.len() == 1
                && fields.iter().all(|(key, value)| {
                    matches!(key.as_str(), "allow" | "deny")
                        && value
                            .as_array()
                            .is_some_and(|items| items.iter().all(Value::is_str))
                })
        }
        _ => false,
    };
    if known_shape && let Ok(json) = serde_json::to_value(value) {
        report.insert(path.join("."), json);
    }
}

fn collect_environment_values(layer: &Table, values: &mut Vec<String>) {
    let Some(servers) = at(layer, &["extensions", "mcp_servers"]).and_then(Value::as_table) else {
        return;
    };
    for server in servers.values() {
        if let Some(env) = server.get("env").and_then(Value::as_table) {
            values.extend(env.values().filter_map(Value::as_str).map(str::to_owned));
        }
    }
}

fn definition(location: &str, message: &str) -> CaseDefinitionError {
    CaseDefinitionError {
        location: location.into(),
        message: message.into(),
    }
}
