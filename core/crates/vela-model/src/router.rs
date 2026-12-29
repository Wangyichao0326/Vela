//! Canonical model-ID routing, `:provider_name` disambiguation, and capability validation.

use std::collections::HashMap;

use vela_protocol::contracts::config::{ModelProtocol, ModelSpec, ProviderConfig};
use vela_protocol::contracts::model::{ModelDescriptor, ModelGenerate};
use vela_protocol::{Modality, ModelCapabilities, SystemError};

/// Result of resolving a `model_id` against configured providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedRoute {
    pub(crate) provider_name: String,
    pub(crate) wire_model_id: String,
    pub(crate) protocol: ModelProtocol,
    pub(crate) capabilities: ModelCapabilities,
}

/// Resolves `raw_model_id` using canonical name matching and optional `:provider_name` suffix.
pub(crate) fn resolve_route(
    providers: &HashMap<String, ProviderConfig>,
    raw_model_id: &str,
) -> Result<ResolvedRoute, SystemError> {
    let trimmed = raw_model_id.trim();
    if trimmed.is_empty() {
        return Err(SystemError::model_provider("model_id must not be empty"));
    }

    if let Some((model_name, provider_name)) = trimmed.rsplit_once(':')
        && let Some(provider) = providers.get(provider_name)
    {
        let spec = provider
            .models
            .iter()
            .find(|m| m.id == model_name)
            .ok_or_else(|| {
                SystemError::model_provider_for(
                    provider_name,
                    format!("model `{model_name}` is not configured on provider `{provider_name}`"),
                )
            })?;
        return Ok(ResolvedRoute {
            provider_name: provider_name.to_owned(),
            wire_model_id: spec.id.clone(),
            protocol: spec.protocol,
            capabilities: spec.capabilities.clone(),
        });
    }

    let mut matches: Vec<(&str, &ModelSpec)> = providers
        .iter()
        .filter_map(|(prov_name, cfg)| {
            cfg.models
                .iter()
                .find(|spec| spec.id == trimmed)
                .map(|spec| (prov_name.as_str(), spec))
        })
        .collect();
    matches.sort_by_key(|(name, _)| *name);

    match matches.len() {
        0 => Err(SystemError::model_provider(format!(
            "no configured provider serves model `{trimmed}`"
        ))),
        1 => {
            let (provider_name, spec) = matches[0];
            Ok(ResolvedRoute {
                provider_name: provider_name.to_owned(),
                wire_model_id: trimmed.to_owned(),
                protocol: spec.protocol,
                capabilities: spec.capabilities.clone(),
            })
        }
        _ => {
            let names: Vec<&str> = matches.iter().map(|(name, _)| *name).collect();
            Err(SystemError::model_provider(format!(
                "ambiguous model_id `{trimmed}` matched multiple providers ({}); specify `{trimmed}:<provider>`",
                names.join(", ")
            )))
        }
    }
}

/// Validates that `req` is compatible with the resolved model's declared [`ModelCapabilities`].
pub(crate) fn validate_capabilities(
    req: &ModelGenerate,
    route: &ResolvedRoute,
) -> Result<(), SystemError> {
    let caps = &route.capabilities;
    if !caps.input_modalities.contains(&Modality::Text)
        || !caps.output_modalities.contains(&Modality::Text)
    {
        return Err(SystemError::model_provider_for(
            &route.provider_name,
            format!(
                "model `{}` does not support Text modality",
                route.wire_model_id
            ),
        ));
    }

    if !caps.input_modalities.contains(&Modality::Image)
        && req
            .messages
            .iter()
            .any(vela_protocol::ConversationMessage::has_image)
    {
        return Err(SystemError::model_provider_for(
            &route.provider_name,
            format!(
                "model `{}` does not support image input",
                route.wire_model_id
            ),
        ));
    }

    if !req.tools.is_empty() && !caps.tool_calling {
        return Err(SystemError::model_provider_for(
            &route.provider_name,
            format!(
                "model `{}` does not support tool calling",
                route.wire_model_id
            ),
        ));
    }

    if let Some(effort) = req.options.thinking_effort {
        if !caps.thinking.supported {
            return Err(SystemError::model_provider_for(
                &route.provider_name,
                format!(
                    "model `{}` does not support thinking mode",
                    route.wire_model_id
                ),
            ));
        }
        if !caps.thinking.allows_request(effort) {
            return Err(SystemError::model_provider_for(
                &route.provider_name,
                format!(
                    "model `{}` does not support thinking effort {effort:?}",
                    route.wire_model_id
                ),
            ));
        }
    }

    if let (Some(requested), Some(limit)) = (req.options.max_tokens, caps.max_output_tokens)
        && requested > limit
    {
        return Err(SystemError::model_provider_for(
            &route.provider_name,
            format!(
                "requested max_tokens ({requested}) exceeds model limit ({limit}) for `{}`",
                route.wire_model_id
            ),
        ));
    }

    Ok(())
}

/// Builds a deterministically sorted list of [`ModelDescriptor`] entries across all providers.
pub(crate) fn list_models(providers: &HashMap<String, ProviderConfig>) -> Vec<ModelDescriptor> {
    let mut descriptors = Vec::new();
    let mut provider_names: Vec<&String> = providers.keys().collect();
    provider_names.sort();

    for prov_name in provider_names {
        if let Some(cfg) = providers.get(prov_name) {
            for spec in &cfg.models {
                descriptors.push(ModelDescriptor {
                    model_id: spec.id.clone(),
                    provider: prov_name.clone(),
                    display_name: spec.display_name.clone(),
                    capabilities: spec.capabilities.clone(),
                });
            }
        }
    }

    descriptors
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use vela_protocol::contracts::config::{ModelSpec, ProviderProtocols};
    use vela_protocol::{JsonSchema, ToolSchema};
    use vela_protocol::{ModelOptions, ModelVisibility, ThinkingCapability, ThinkingEffort};

    use super::*;

    fn provider(protocol: ModelProtocol, models: Vec<ModelSpec>) -> ProviderConfig {
        ProviderConfig {
            protocols: ProviderProtocols::single(protocol),
            base_url: "https://api.example.com/v1".to_owned(),
            api_key: None,
            oauth: None,
            models,
            timeout_secs: 60,
            max_retries: 2,
            max_concurrent_requests: None,
            max_queued_requests: None,
        }
    }

    fn model_spec(id: &str) -> ModelSpec {
        ModelSpec {
            id: id.to_owned(),
            protocol: ModelProtocol::ChatCompletions,
            display_name: None,
            capabilities: ModelCapabilities::default(),
        }
    }

    #[test]
    fn disambiguates_colon_suffix_only_when_provider_matches()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut providers = HashMap::new();
        providers.insert(
            "ollama".to_owned(),
            provider(
                ModelProtocol::ChatCompletions,
                vec![model_spec("qwen2.5:7b")],
            ),
        );
        providers.insert(
            "official".to_owned(),
            provider(ModelProtocol::ChatCompletions, vec![model_spec("gpt-4o")]),
        );
        providers.insert(
            "proxy".to_owned(),
            provider(ModelProtocol::ChatCompletions, vec![model_spec("gpt-4o")]),
        );

        let local = resolve_route(&providers, "qwen2.5:7b")?;
        assert_eq!(local.provider_name, "ollama");
        assert_eq!(local.wire_model_id, "qwen2.5:7b");

        let explicit = resolve_route(&providers, "gpt-4o:proxy")?;
        assert_eq!(explicit.provider_name, "proxy");
        assert_eq!(explicit.wire_model_id, "gpt-4o");

        let ambiguous = resolve_route(&providers, "gpt-4o");
        assert!(matches!(
            ambiguous,
            Err(SystemError::ModelProviderError { .. })
        ));
        Ok(())
    }

    #[test]
    fn protocol_override_survives_both_route_forms() -> Result<(), SystemError> {
        let mut spec = model_spec("future");
        spec.protocol = ModelProtocol::Responses;
        let providers = HashMap::from([(
            "work".into(),
            provider(ModelProtocol::ChatCompletions, vec![spec]),
        )]);
        for id in ["future", "future:work"] {
            let route = resolve_route(&providers, id)?;
            assert_eq!(route.protocol, ModelProtocol::Responses);
            assert!(!route.capabilities.hosted_web_search);
        }
        Ok(())
    }

    #[test]
    fn validates_thinking_and_tool_capabilities() {
        let mut route = ResolvedRoute {
            provider_name: "openai".to_owned(),
            wire_model_id: "gpt-4o".to_owned(),
            protocol: ModelProtocol::ChatCompletions,
            capabilities: ModelCapabilities {
                tool_calling: false,
                thinking: ThinkingCapability {
                    supported: false,
                    supported_efforts: vec![],
                    default_effort: None,
                },
                ..ModelCapabilities::default()
            },
        };

        let mut req = ModelGenerate {
            model_id: "gpt-4o".to_owned(),
            expected_config_revision: 1,
            system_prompt: None,
            messages: vec![],
            tools: vec![ToolSchema {
                name: "files".to_owned(),
                description: "files".to_owned(),
                parameters_schema: JsonSchema::new(serde_json::json!({"type": "object"})),
            }],
            cache_hints: None,
            allow_hosted_web_search: true,
            visibility: ModelVisibility::UserFacing,
            options: ModelOptions::default(),
            cancellation: CancellationToken::new(),
        };
        assert!(validate_capabilities(&req, &route).is_err());

        req.tools.clear();
        req.options.thinking_effort = Some(ThinkingEffort::High);
        assert!(validate_capabilities(&req, &route).is_err());
        route.capabilities.thinking.supported = true;
        assert!(validate_capabilities(&req, &route).is_ok());
        req.options.thinking_effort = Some(ThinkingEffort::Off);
        assert!(validate_capabilities(&req, &route).is_err());
        route.capabilities.thinking.supported_efforts = vec![ThinkingEffort::Low];
        assert!(validate_capabilities(&req, &route).is_err());
        route
            .capabilities
            .thinking
            .supported_efforts
            .push(ThinkingEffort::Off);
        assert!(validate_capabilities(&req, &route).is_ok());
    }
}
