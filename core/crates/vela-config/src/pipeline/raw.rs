//! Raw TOML deserialization schemas and flexible enum parsers.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::{self, MapAccess, Visitor};
use vela_protocol::contracts::config::{ModelProtocol, ModelRule, OAuthBinding, ProtocolDialect};
use vela_protocol::{PolicyMode, ThinkingEffort, ThinkingMode, ToolFilter};

use super::capabilities::ModelSpecList;
use crate::state::{SessionBackend, SqliteSynchronous};

/// Top-level TOML configuration document parsed from a single layer.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawConfig {
    pub(crate) core: RawCoreConfig,
    pub(crate) hybrid: Option<RawHybridConfig>,
    pub(crate) web_search: Option<vela_protocol::contracts::config::WebSearchConfig>,
    pub(crate) models: Option<RawModelUpdates>,
    pub(crate) profiles: BTreeMap<String, RawProfileConfig>,
    pub(crate) policy: RawPolicyConfig,
    pub(crate) context: RawContextConfig,
    pub(crate) session: RawSessionConfig,
    pub(crate) gateway: RawGatewayConfig,
    pub(crate) extensions: RawExtensionsConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawHybridConfig {
    pub(crate) brain: Option<String>,
    pub(crate) eye: Option<String>,
    pub(crate) hand: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawModelUpdates {
    pub(crate) auto_update: Option<bool>,
    pub(crate) refresh_interval_hours: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawCoreConfig {
    pub(crate) default_profile: Option<String>,
    pub(crate) default_model: Option<String>,
    pub(crate) policy_mode: Option<RawPolicyMode>,
    pub(crate) subagent_profile: Option<String>,
    pub(crate) max_concurrent_subagents_per_step: Option<u32>,
    pub(crate) max_active_runs: Option<u32>,
    pub(crate) log_level: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawProviderConfig {
    pub(crate) default_protocol: Option<ModelProtocol>,
    pub(crate) supported_protocols: Option<Vec<ModelProtocol>>,
    pub(crate) dialect: Option<ProtocolDialect>,
    pub(crate) default_thinking_mode: Option<ThinkingMode>,
    pub(crate) model_rules: Option<Vec<ModelRule>>,
    pub(crate) preset: Option<String>,
    pub(crate) base_url: Option<String>,
    pub(crate) api_key: Option<String>,
    pub(crate) api_key_env: Option<String>,
    pub(crate) oauth: Option<OAuthBinding>,
    pub(crate) models: Option<ModelSpecList>,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) max_retries: Option<u32>,
    pub(crate) max_concurrent_requests: Option<u32>,
    pub(crate) max_queued_requests: Option<u32>,
}

impl fmt::Debug for RawProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawProviderConfig")
            .field("default_protocol", &self.default_protocol)
            .field("supported_protocols", &self.supported_protocols)
            .field("dialect", &self.dialect)
            .field("default_thinking_mode", &self.default_thinking_mode)
            .field("model_rules", &self.model_rules)
            .field("preset", &self.preset)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("api_key_env", &self.api_key_env)
            .field("oauth", &self.oauth)
            .field("models", &self.models)
            .field("timeout_secs", &self.timeout_secs)
            .field("max_retries", &self.max_retries)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("max_queued_requests", &self.max_queued_requests)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawEffortPreference {
    Explicit(ThinkingEffort),
    Default,
}

impl<'de> Deserialize<'de> for RawEffortPreference {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw.eq_ignore_ascii_case("default") {
            return Ok(Self::Default);
        }
        ThinkingEffort::from_name(&raw)
            .map(Self::Explicit)
            .ok_or_else(|| {
                de::Error::unknown_variant(
                    &raw,
                    &[
                        "off", "minimal", "low", "medium", "high", "xhigh", "max", "default",
                    ],
                )
            })
    }
}

impl RawEffortPreference {
    pub(crate) const fn effort(self) -> Option<ThinkingEffort> {
        match self {
            Self::Explicit(effort) => Some(effort),
            Self::Default => None,
        }
    }
}

impl serde::Serialize for RawEffortPreference {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.effort().map_or("default", ThinkingEffort::as_str))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawPolicyMode(pub(crate) PolicyMode);

impl<'de> Deserialize<'de> for RawPolicyMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let mode = match raw.to_ascii_lowercase().as_str() {
            "interactive" => PolicyMode::Interactive,
            "workspace_auto" | "workspace-auto" | "workspaceauto" => PolicyMode::WorkspaceAuto,
            "full_auto" | "full-auto" | "fullauto" => PolicyMode::FullAuto,
            _ => {
                return Err(de::Error::unknown_variant(
                    &raw,
                    &["interactive", "workspace_auto", "full_auto"],
                ));
            }
        };
        Ok(Self(mode))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawToolFilter(pub(crate) ToolFilter);

impl<'de> Deserialize<'de> for RawToolFilter {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ToolFilterVisitor;

        impl<'de> Visitor<'de> for ToolFilterVisitor {
            type Value = RawToolFilter;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"all\", { allow = [...] }, or { deny = [...] }")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.eq_ignore_ascii_case("all") {
                    Ok(RawToolFilter(ToolFilter::All))
                } else {
                    Err(E::unknown_variant(value, &["all"]))
                }
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut allow: Option<Vec<String>> = None;
                let mut deny: Option<Vec<String>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.to_ascii_lowercase().as_str() {
                        "allow" => {
                            if allow.is_some() {
                                return Err(de::Error::duplicate_field("allow"));
                            }
                            allow = Some(map.next_value()?);
                        }
                        "deny" => {
                            if deny.is_some() {
                                return Err(de::Error::duplicate_field("deny"));
                            }
                            deny = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, &["allow", "deny"])),
                    }
                }

                match (allow, deny) {
                    (Some(list), None) => Ok(RawToolFilter(ToolFilter::Allow(list))),
                    (None, Some(list)) => Ok(RawToolFilter(ToolFilter::Deny(list))),
                    (Some(_), Some(_)) => Err(de::Error::custom(
                        "tool_allowlist cannot specify both `allow` and `deny`",
                    )),
                    (None, None) => Err(de::Error::custom(
                        "tool_allowlist table must specify `allow` or `deny`",
                    )),
                }
            }
        }

        deserializer.deserialize_any(ToolFilterVisitor)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawModelOptions {
    pub(crate) temperature: Option<f32>,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) top_p: Option<f32>,
    pub(crate) stop_sequences: Option<Vec<String>>,
    pub(crate) thinking_effort: Option<ThinkingEffort>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawProfileConfig {
    pub(crate) system_prompt: Option<String>,
    pub(crate) system_prompt_file: Option<PathBuf>,
    pub(crate) model_id: Option<String>,
    pub(crate) tool_allowlist: Option<RawToolFilter>,
    pub(crate) policy_mode: Option<RawPolicyMode>,
    pub(crate) max_steps: Option<u32>,
    pub(crate) model_options: Option<RawModelOptions>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawPolicyConfig {
    pub(crate) allow: Option<Vec<String>>,
    pub(crate) deny: Option<Vec<String>>,
    pub(crate) protected_paths: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawContextConfig {
    pub(crate) mask_watermark_ratio: Option<f32>,
    pub(crate) compact_watermark_ratio: Option<f32>,
    pub(crate) protected_recent_steps_mask: Option<usize>,
    pub(crate) protected_recent_steps_compact: Option<usize>,
    pub(crate) max_cached_sessions: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawSessionBackend(pub(crate) SessionBackend);

impl<'de> Deserialize<'de> for RawSessionBackend {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        parse_session_backend(&raw)
            .map(Self)
            .ok_or_else(|| de::Error::unknown_variant(&raw, &["sqlite", "in_memory"]))
    }
}

pub(crate) fn parse_session_backend(raw: &str) -> Option<SessionBackend> {
    match raw.to_ascii_lowercase().as_str() {
        "sqlite" => Some(SessionBackend::Sqlite),
        "in_memory" | "in-memory" | "inmemory" => Some(SessionBackend::InMemory),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawSqliteSynchronous(pub(crate) SqliteSynchronous);

impl<'de> Deserialize<'de> for RawSqliteSynchronous {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let sync_mode = match raw.to_ascii_lowercase().as_str() {
            "normal" => SqliteSynchronous::Normal,
            "full" => SqliteSynchronous::Full,
            _ => return Err(de::Error::unknown_variant(&raw, &["normal", "full"])),
        };
        Ok(Self(sync_mode))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawSessionConfig {
    pub(crate) backend: Option<RawSessionBackend>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) sqlite_synchronous: Option<RawSqliteSynchronous>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawGatewayConfig {
    pub(crate) ws_bind_addr: Option<String>,
    pub(crate) max_frame_bytes: Option<usize>,
    pub(crate) connection_queue_capacity: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawMcpServerConfig {
    pub(crate) url: Option<String>,
    pub(crate) bearer_token_env: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) args: Option<Vec<String>>,
    pub(crate) env: Option<BTreeMap<String, String>>,
    pub(crate) timeout_ms: Option<u64>,
    pub(crate) enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawExtensionsConfig {
    pub(crate) skill_dirs: Option<Vec<PathBuf>>,
    pub(crate) default_tool_timeout_ms: Option<u64>,
    pub(crate) max_tool_timeout_ms: Option<u64>,
    pub(crate) mcp_servers: Option<BTreeMap<String, RawMcpServerConfig>>,
}
