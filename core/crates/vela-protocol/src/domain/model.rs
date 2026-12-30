//! Model visibility, prompt cache hints, capabilities, options, and profile snapshots.

use serde::{Deserialize, Serialize};

use crate::core::id::ProfileId;
use crate::domain::execution::PolicyMode;
use crate::domain::tool::ToolFilter;

/// Visibility mode for a model generation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ModelVisibility {
    /// Stream delta and lifecycle events to `Bus` for UI rendering.
    #[default]
    UserFacing,
    /// Suppress all streaming events; only deliver the final command reply.
    InternalSilent,
    /// Provider search for an authorized tool call. Never stream into the parent answer.
    SearchTool,
    /// Silent connectivity probe limited to one upstream attempt.
    ConnectivityProbe,
}

/// Logical prefix-caching boundary hints emitted by `Context` for provider adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheHints {
    /// Whether to mark the static tools + `system_prompt` prefix for prompt caching.
    pub cache_static_prefix: bool,
    /// Index in `messages` marking the end of the stable masked/compacted history prefix.
    pub history_anchor_msg_index: Option<usize>,
}

/// Input/output modality supported by a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
pub enum Modality {
    /// Plain text modality.
    #[default]
    Text,
    /// User-provided image input.
    Image,
}

impl<'de> Deserialize<'de> for Modality {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        match raw.to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "image" => Ok(Self::Image),
            _ => Err(serde::de::Error::unknown_variant(&raw, &["text", "image"])),
        }
    }
}

/// Normalized completion reason returned by a model provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FinishReason {
    /// Model naturally completed its response without pending tool calls.
    Stop,
    /// Provider requires another step with the native assistant blocks to resume server tools.
    PauseTurn,
    /// Model paused to request tool calls.
    ToolCalls,
    /// Model hit output token limit.
    Length,
    /// Output blocked by upstream safety or content filter.
    ContentFilter,
    /// Unrecognized upstream finish reason preserved verbatim.
    Other(String),
}

/// Explicit reasoning choice. An absent choice leaves the upstream default intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum ThinkingEffort {
    /// Disable reasoning on a model that explicitly supports doing so.
    Off,
    /// Minimal reasoning budget.
    Minimal,
    /// Low reasoning budget.
    Low,
    /// Medium reasoning budget.
    Medium,
    /// High reasoning budget.
    High,
    /// Extra-high reasoning budget (`xhigh` on the wire).
    XHigh,
    /// Maximum reasoning budget.
    Max,
}

impl ThinkingEffort {
    /// Canonical spelling in Vela configuration and saved preferences.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Parse an explicit choice. The provider default is handled separately.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [
            Self::Off,
            Self::Minimal,
            Self::Low,
            Self::Medium,
            Self::High,
            Self::XHigh,
            Self::Max,
        ]
        .into_iter()
        .find(|effort| effort.as_str().eq_ignore_ascii_case(name))
    }
}

impl<'de> Deserialize<'de> for ThinkingEffort {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_name(&raw).ok_or_else(|| {
            serde::de::Error::unknown_variant(
                &raw,
                &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            )
        })
    }
}

/// Reasoning capability metadata declared for a model.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThinkingCapability {
    /// Whether reasoning/thinking mode is supported.
    pub supported: bool,
    /// Supported choices, including `Off` only for models that can disable reasoning.
    pub supported_efforts: Vec<ThinkingEffort>,
    /// Optional default reasoning effort tier.
    pub default_effort: Option<ThinkingEffort>,
}

impl ThinkingCapability {
    /// Unspecified tiers permit legacy profile budgets, but never imply an off switch.
    #[must_use]
    pub fn allows_request(&self, effort: ThinkingEffort) -> bool {
        self.supported
            && (self.supported_efforts.contains(&effort)
                || (effort != ThinkingEffort::Off && self.supported_efforts.is_empty()))
    }
}

/// Wire representation of a requested reasoning effort.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingMode {
    /// Use the protocol's native effort or level.
    #[default]
    Default,
    /// Encode effort as a token budget.
    Budget,
    /// Request interleaved thinking with a budget when tools are present.
    InterleavedBudget,
    /// Chat Completions with an `enable_thinking` boolean.
    EnableThinking,
    /// Chat Completions with a `thinking.type` switch.
    ThinkingType,
    /// Chat Completions with a `reasoning.enabled` switch.
    ReasoningEnabled,
    /// `GenerateContent` models that use `MINIMAL` as a binary off switch (Gemma 4).
    BinaryLevel,
}

/// Per-million-token pricing in micro-USD (`1e-6` USD) for exact integer cost accounting.
///
/// Serializes and deserializes as USD per 1M tokens (`{ input, output, cache_read?, cache_write? }`)
/// to match `models.dev` and keep user TOML readable while preserving `Eq` on [`ModelCapabilities`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ModelPricing {
    /// Standard uncached input token cost in micro-USD per 1M tokens.
    pub input_per_mtok_micros: u64,
    /// Output token cost (including reasoning) in micro-USD per 1M tokens.
    pub output_per_mtok_micros: u64,
    /// Cache-read input token cost in micro-USD per 1M tokens, if billed separately.
    pub cache_read_per_mtok_micros: Option<u64>,
    /// Cache-write input token cost in micro-USD per 1M tokens, if billed separately.
    pub cache_write_per_mtok_micros: Option<u64>,
}

/// Upper bound (`$1,000,000` / 1M tokens) guaranteeing safe `f64 -> u64` micro-USD conversion.
const MAX_USD_PER_MTOK: f64 = 1_000_000.0;
const MICROS_PER_USD: f64 = 1_000_000.0;

impl ModelPricing {
    /// Converts a USD-per-1M-tokens price into micro-USD, rejecting negative, non-finite, or huge values.
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn usd_to_micros(usd: f64) -> Option<u64> {
        if !usd.is_finite() || !(0.0..=MAX_USD_PER_MTOK).contains(&usd) {
            return None;
        }
        Some((usd * MICROS_PER_USD).round() as u64)
    }

    /// Computes total cost in micro-USD (`1e-6` USD) for a normalized [`crate::TokenUsage`].
    ///
    /// Expects `input_tokens` to already include cached reads and writes, and `output_tokens`
    /// to already include reasoning tokens. Missing cache rates fall back to the input rate.
    #[must_use]
    pub fn estimate_cost_micros(&self, usage: &crate::TokenUsage) -> u64 {
        let cached = usage.cached_tokens.unwrap_or(0).min(usage.input_tokens);
        let cache_write = usage
            .cache_write_tokens
            .unwrap_or(0)
            .min(usage.input_tokens.saturating_sub(cached));
        let uncached = usage
            .input_tokens
            .saturating_sub(cached)
            .saturating_sub(cache_write);
        let cache_read_rate = self
            .cache_read_per_mtok_micros
            .unwrap_or(self.input_per_mtok_micros);
        let cache_write_rate = self
            .cache_write_per_mtok_micros
            .unwrap_or(self.input_per_mtok_micros);
        // Each product is in picodollars (1e-12 USD): tokens * (micro-USD / 1e6 tokens).
        let pico = u128::from(uncached) * u128::from(self.input_per_mtok_micros)
            + u128::from(cached) * u128::from(cache_read_rate)
            + u128::from(cache_write) * u128::from(cache_write_rate)
            + u128::from(usage.output_tokens) * u128::from(self.output_per_mtok_micros);
        let rounded_micros = pico.saturating_add(500_000) / 1_000_000;
        u64::try_from(rounded_micros).unwrap_or(u64::MAX)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModelPricing {
    input: f64,
    output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_write: Option<f64>,
}

impl Serialize for ModelPricing {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[allow(clippy::cast_precision_loss)]
        let to_usd = |micros: u64| (micros as f64) / MICROS_PER_USD;
        RawModelPricing {
            input: to_usd(self.input_per_mtok_micros),
            output: to_usd(self.output_per_mtok_micros),
            cache_read: self.cache_read_per_mtok_micros.map(to_usd),
            cache_write: self.cache_write_per_mtok_micros.map(to_usd),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ModelPricing {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawModelPricing::deserialize(deserializer)?;
        let parse = |field, value| {
            Self::usd_to_micros(value).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "pricing.{field} must be a finite number in [0, {MAX_USD_PER_MTOK}]"
                ))
            })
        };
        Ok(Self {
            input_per_mtok_micros: parse("input", raw.input)?,
            output_per_mtok_micros: parse("output", raw.output)?,
            cache_read_per_mtok_micros: raw
                .cache_read
                .map(|val| parse("cache_read", val))
                .transpose()?,
            cache_write_per_mtok_micros: raw
                .cache_write
                .map(|val| parse("cache_write", val))
                .transpose()?,
        })
    }
}

/// Capability matrix advertised by a configured model specification.
#[allow(
    clippy::struct_excessive_bools,
    reason = "wire contract: these switches are independent options, and folding them into enums would change the serialized config shape"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCapabilities {
    /// Whether streaming SSE output is supported (default `true`).
    pub streaming: bool,
    /// Whether native tool calling is supported (default `true`).
    pub tool_calling: bool,
    /// Whether structured JSON output mode is supported (default `false`).
    pub structured_output: bool,
    /// Reasoning capability metadata.
    pub thinking: ThinkingCapability,
    /// Local choice of how to encode a thinking effort.
    pub thinking_mode: ThinkingMode,
    /// Preserve historical reasoning when assembling requests for this model.
    pub preserve_thinking: bool,
    /// Whether the model supports provider-hosted web search.
    pub hosted_web_search: bool,
    /// Supported input modalities (default `[Modality::Text]`).
    pub input_modalities: Vec<Modality>,
    /// Supported output modalities (default `[Modality::Text]`).
    pub output_modalities: Vec<Modality>,
    /// Maximum context window size in tokens, if known.
    pub context_window: Option<u32>,
    /// Maximum single-response output tokens, if constrained.
    pub max_output_tokens: Option<u32>,
    /// Optional per-million-token pricing in micro-USD for real cost accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            streaming: true,
            tool_calling: true,
            structured_output: false,
            thinking: ThinkingCapability::default(),
            thinking_mode: ThinkingMode::default(),
            preserve_thinking: false,
            hosted_web_search: false,
            input_modalities: vec![Modality::Text],
            output_modalities: vec![Modality::Text],
            context_window: None,
            max_output_tokens: None,
            pricing: None,
        }
    }
}

impl ModelCapabilities {
    /// Check invariants shared by configured models and picker templates.
    ///
    /// # Errors
    /// Returns the relative field path and a diagnostic for the first invalid value.
    pub fn validate(&self) -> Result<(), (&'static str, &'static str)> {
        if !self.input_modalities.contains(&Modality::Text) {
            return Err(("input_modalities", "modalities must include Text"));
        }
        if self.output_modalities != [Modality::Text] {
            return Err(("output_modalities", "only Text output is supported"));
        }
        if self.context_window == Some(0) {
            return Err(("context_window", "context window must be positive"));
        }
        if self.max_output_tokens == Some(0) {
            return Err(("max_output_tokens", "output limit must be positive"));
        }
        if let (Some(window), Some(limit)) = (self.context_window, self.max_output_tokens)
            && limit > window
        {
            return Err(("max_output_tokens", "output limit exceeds context window"));
        }
        let thinking = &self.thinking;
        if !thinking.supported && !thinking.supported_efforts.is_empty() {
            return Err((
                "thinking.supported_efforts",
                "efforts require thinking.supported = true",
            ));
        }
        if let Some(default) = thinking.default_effort {
            if !thinking.supported {
                return Err((
                    "thinking.default_effort",
                    "default effort requires thinking.supported = true",
                ));
            }
            if !thinking.allows_request(default) {
                return Err((
                    "thinking.default_effort",
                    "default effort must appear in supported_efforts",
                ));
            }
        }
        Ok(())
    }
}

/// Optional sampling and reasoning parameters attached to a profile or model call.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelOptions {
    /// Sampling temperature.
    pub temperature: Option<f32>,
    /// Maximum output tokens per generation request.
    pub max_tokens: Option<u32>,
    /// Nucleus sampling cutoff.
    pub top_p: Option<f32>,
    /// Custom stop sequences.
    pub stop_sequences: Vec<String>,
    /// Requested reasoning effort tier.
    pub thinking_effort: Option<ThinkingEffort>,
}

/// Immutable profile snapshot frozen at `RunStart` for the lifetime of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileSnapshot {
    /// Resolved profile identifier.
    pub profile_id: ProfileId,
    /// `ConfigState` revision from which this snapshot was generated.
    pub config_revision: u64,
    /// Configured system prompt override. Blank text uses the built-in default.
    pub system_prompt: String,
    /// Target model identifier (`"model"` or `"model:provider"`).
    pub model_id: String,
    /// Effective tool allowlist/denylist filter.
    pub tool_allowlist: ToolFilter,
    /// Effective permission policy mode.
    pub policy_mode: PolicyMode,
    /// Maximum allowed model inference steps (`1..=max_steps`).
    pub max_steps: u32,
    /// Sampling and reasoning parameters.
    pub model_options: ModelOptions,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_pricing_serde_round_trips_and_rejects_invalid_values() -> Result<(), serde_json::Error>
    {
        let pricing = ModelPricing {
            input_per_mtok_micros: 3_000_000,
            output_per_mtok_micros: 15_000_000,
            cache_read_per_mtok_micros: Some(300_000),
            cache_write_per_mtok_micros: Some(3_750_000),
        };
        let json = serde_json::to_string(&pricing)?;
        let decoded: ModelPricing = serde_json::from_str(&json)?;
        assert_eq!(decoded, pricing);

        let minimal: ModelPricing = serde_json::from_str(r#"{"input":0.15,"output":1.2}"#)?;
        assert_eq!(
            minimal,
            ModelPricing {
                input_per_mtok_micros: 150_000,
                output_per_mtok_micros: 1_200_000,
                cache_read_per_mtok_micros: None,
                cache_write_per_mtok_micros: None,
            }
        );

        assert!(serde_json::from_str::<ModelPricing>(r#"{"input":-1.0,"output":2.0}"#).is_err());
        assert!(
            serde_json::from_str::<ModelPricing>(r#"{"input":1000000.1,"output":2.0}"#).is_err()
        );
        assert!(
            serde_json::from_str::<ModelPricing>(r#"{"input":1.0,"output":2.0,"extra":3.0}"#)
                .is_err()
        );
        assert_eq!(ModelPricing::usd_to_micros(f64::NAN), None);
        assert_eq!(ModelPricing::usd_to_micros(f64::INFINITY), None);
        assert_eq!(ModelPricing::usd_to_micros(0.0), Some(0));
        Ok(())
    }

    #[test]
    fn model_pricing_estimates_normalized_usage_without_double_counting() {
        let usage = crate::TokenUsage {
            input_tokens: 20_000,
            output_tokens: 2_000,
            cached_tokens: Some(15_000),
            cache_write_tokens: Some(4_000),
            reasoning_tokens: Some(1_000),
        };
        let full = ModelPricing {
            input_per_mtok_micros: 3_000_000,
            output_per_mtok_micros: 15_000_000,
            cache_read_per_mtok_micros: Some(300_000),
            cache_write_per_mtok_micros: Some(3_750_000),
        };
        // 1k * $3 + 15k * $0.3 + 4k * $3.75 + 2k * $15 = 3k + 4.5k + 15k + 30k = 52.5k micros.
        assert_eq!(full.estimate_cost_micros(&usage), 52_500);

        // Missing cache rates fall back to the input rate: 20k * $3 + 2k * $15 = 90k micros.
        let base_only = ModelPricing {
            cache_read_per_mtok_micros: None,
            cache_write_per_mtok_micros: None,
            ..full
        };
        assert_eq!(base_only.estimate_cost_micros(&usage), 90_000);

        // Oversized cache counts clamp instead of underflowing uncached input tokens.
        let clamped_usage = crate::TokenUsage {
            input_tokens: 100,
            output_tokens: 0,
            cached_tokens: Some(80),
            cache_write_tokens: Some(50),
            reasoning_tokens: None,
        };
        // 80 * $0.3 + 20 * $3.75 = 24 + 75 = 99 micros.
        assert_eq!(full.estimate_cost_micros(&clamped_usage), 99);
    }
}
