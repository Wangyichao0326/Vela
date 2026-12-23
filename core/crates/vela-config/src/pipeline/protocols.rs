//! Local protocol declarations shared by bundled presets, picker overrides and instances.
use std::collections::BTreeSet;

use vela_protocol::ThinkingMode;
use vela_protocol::contracts::config::{
    ConfigReloadError, ModelProtocol, ModelRule, ProtocolDialect, ProviderProtocols,
};

use super::{models::valid_id, reload_err};

pub(super) struct ProtocolInput<'a> {
    pub default_protocol: Option<ModelProtocol>,
    pub supported_protocols: Option<&'a [ModelProtocol]>,
    pub dialect: Option<ProtocolDialect>,
    pub default_thinking_mode: Option<ThinkingMode>,
    pub model_rules: Option<&'a [ModelRule]>,
}

impl ProtocolInput<'_> {
    /// An explicit default starts a new policy, including when replacing a preset.
    pub(super) fn resolve(
        self,
        inherited: Option<&ProviderProtocols>,
        path: &str,
    ) -> Result<ProviderProtocols, ConfigReloadError> {
        let mut policy = self
            .default_protocol
            .map(ProviderProtocols::single)
            .or_else(|| inherited.cloned())
            .ok_or_else(|| {
                reload_err(
                    format!("{path}.default_protocol"),
                    "default_protocol is required without a preset",
                )
            })?;
        if let Some(supported) = self.supported_protocols {
            policy.supported_protocols = supported.to_vec();
        }
        if let Some(dialect) = self.dialect {
            policy.dialect = dialect;
        }
        if let Some(mode) = self.default_thinking_mode {
            policy.default_thinking_mode = mode;
        }
        if let Some(rules) = self.model_rules {
            policy.model_rules = rules.to_vec();
        }
        validate(&policy, path)?;
        Ok(policy)
    }
}

fn validate(policy: &ProviderProtocols, path: &str) -> Result<(), ConfigReloadError> {
    validate_mode(
        policy.default_protocol,
        policy.default_thinking_mode,
        &format!("{path}.default_thinking_mode"),
    )?;
    let supported = &policy.supported_protocols;
    if !supported.contains(&policy.default_protocol) {
        return Err(reload_err(
            format!("{path}.supported_protocols"),
            "supported_protocols must include default_protocol",
        ));
    }
    for (i, protocol) in supported.iter().enumerate() {
        if supported[..i].contains(protocol) {
            return Err(reload_err(
                format!("{path}.supported_protocols[{i}]"),
                "duplicate protocol",
            ));
        }
        if policy.dialect == ProtocolDialect::DeepSeek
            && !matches!(
                protocol,
                ModelProtocol::ChatCompletions | ModelProtocol::Responses
            )
        {
            return Err(reload_err(
                format!("{path}.dialect"),
                "deepseek requires chat_completions or responses",
            ));
        }
    }
    let mut prefixes = BTreeSet::new();
    for (i, rule) in policy.model_rules.iter().enumerate() {
        if !valid_id(&rule.id_prefix) || !prefixes.insert(&rule.id_prefix) {
            return Err(reload_err(
                format!("{path}.model_rules[{i}].id_prefix"),
                "invalid or duplicate model prefix",
            ));
        }
        if let Some(mode) = rule.thinking_mode {
            validate_mode(
                rule.protocol,
                mode,
                &format!("{path}.model_rules[{i}].thinking_mode"),
            )?;
        }
        if !supported.contains(&rule.protocol) {
            return Err(reload_err(
                format!("{path}.model_rules[{i}].protocol"),
                "rule selects an unsupported protocol",
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_mode(
    protocol: ModelProtocol,
    mode: ThinkingMode,
    path: &str,
) -> Result<(), ConfigReloadError> {
    match (protocol, mode) {
        (_, ThinkingMode::Default)
        | (
            ModelProtocol::ChatCompletions,
            ThinkingMode::EnableThinking
            | ThinkingMode::ThinkingType
            | ThinkingMode::ReasoningEnabled,
        )
        | (ModelProtocol::Messages, ThinkingMode::Budget | ThinkingMode::InterleavedBudget)
        | (ModelProtocol::GenerateContent, ThinkingMode::Budget | ThinkingMode::BinaryLevel) => {
            Ok(())
        }
        _ => Err(reload_err(
            path,
            "thinking mode is unsupported by this protocol",
        )),
    }
}
