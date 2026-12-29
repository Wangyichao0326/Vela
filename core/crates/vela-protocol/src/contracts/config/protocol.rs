//! Wire protocol and local routing policy types for providers and models.

use crate::domain::model::{ModelCapabilities, ThinkingEffort, ThinkingMode};

/// Wire format used by an individual model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProtocol {
    /// Chat Completions API.
    ChatCompletions,
    /// Responses API.
    Responses,
    /// Anthropic Messages API.
    Messages,
    /// Gemini `GenerateContent` API.
    GenerateContent,
}

/// Provider-specific differences within a wire protocol.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolDialect {
    /// Use the unmodified protocol.
    #[default]
    Standard,
    /// `DeepSeek` extensions for Chat Completions and Responses.
    #[serde(rename = "deepseek")]
    DeepSeek,
}

/// A provider-local protocol choice for models with a common ID prefix.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRule {
    /// Case-sensitive prefix of the full wire model ID.
    pub id_prefix: String,
    /// Protocol selected when no model-specific protocol is set.
    pub protocol: ModelProtocol,
    /// Optional reasoning encoding for a model family.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_mode: Option<ThinkingMode>,
}

/// Local routing policy shared by the picker and provider instances.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProviderProtocols {
    /// Protocol used when no declaration or prefix matches.
    pub default_protocol: ModelProtocol,
    /// Permitted protocols, including the default.
    pub supported_protocols: Vec<ModelProtocol>,
    /// Encoding behavior shared by the provider's protocols.
    pub dialect: ProtocolDialect,
    /// Reasoning encoding for the default protocol unless a model rule overrides it.
    pub default_thinking_mode: ThinkingMode,
    /// Longest matching prefix wins.
    pub model_rules: Vec<ModelRule>,
}

impl ProviderProtocols {
    /// A provider using one standard wire format.
    #[must_use]
    pub fn single(protocol: ModelProtocol) -> Self {
        Self {
            default_protocol: protocol,
            supported_protocols: vec![protocol],
            dialect: ProtocolDialect::Standard,
            default_thinking_mode: ThinkingMode::Default,
            model_rules: Vec::new(),
        }
    }

    /// Tiers the selected encoder can represent distinctly.
    #[must_use]
    pub const fn supported_efforts(&self, protocol: ModelProtocol) -> &'static [ThinkingEffort] {
        use ThinkingEffort::{High, Low, Max, Medium, Minimal, Off, XHigh};
        if matches!(self.dialect, ProtocolDialect::DeepSeek) {
            return &[Off, Low, High, Max];
        }
        match protocol {
            ModelProtocol::ChatCompletions
            | ModelProtocol::Responses
            | ModelProtocol::GenerateContent => &[Off, Minimal, Low, Medium, High, XHigh, Max],
            ModelProtocol::Messages => &[Off, Low, Medium, High, XHigh, Max],
        }
    }

    /// Resolve the wire format and family defaults before model capability overrides.
    #[must_use]
    pub fn model_defaults(
        &self,
        id: &str,
        explicit: Option<ModelProtocol>,
        template: Option<ModelProtocol>,
    ) -> (ModelProtocol, ThinkingMode) {
        let rule = self
            .model_rules
            .iter()
            .filter(|rule| id.starts_with(&rule.id_prefix))
            .max_by_key(|rule| rule.id_prefix.len());
        let protocol = explicit
            .or(template)
            .or_else(|| rule.map(|r| r.protocol))
            .unwrap_or(self.default_protocol);
        let mode = rule
            .filter(|r| r.protocol == protocol)
            .and_then(|r| r.thinking_mode)
            .unwrap_or(if protocol == self.default_protocol {
                self.default_thinking_mode
            } else {
                ThinkingMode::Default
            });
        (protocol, mode)
    }
}

/// Specification and capabilities of a configured model under a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    /// Canonical model identifier (e.g., `"claude-sonnet-4-5"`).
    pub id: String,
    /// Optional human-friendly display name.
    pub display_name: Option<String>,
    /// Resolved wire protocol, independent of optional tools.
    pub protocol: ModelProtocol,
    /// Declared model capabilities.
    pub capabilities: ModelCapabilities,
}
