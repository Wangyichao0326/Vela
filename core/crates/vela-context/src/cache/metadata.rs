//! Cached `ToolList` and `ModelList` descriptors with `model:provider` routing resolution.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;

use vela_protocol::contracts::model::ModelDescriptor;
use vela_protocol::contracts::tool::ToolDescriptorSummary;
use vela_protocol::{ModelCapabilities, SystemError};

/// Immutable snapshot of tool descriptors and model capabilities shared with `ContextWorker`.
#[derive(Debug, Clone, Default)]
pub(crate) struct MetadataSnapshot {
    pub(crate) fingerprints: Arc<BTreeMap<String, String>>,
    pub(crate) tools: Arc<[ToolDescriptorSummary]>,
    pub(crate) models: Arc<[ModelDescriptor]>,
    pub(crate) tools_populated: bool,
    pub(crate) models_populated: bool,
}

pub(crate) fn fingerprints(tools: &[ToolDescriptorSummary]) -> BTreeMap<String, String> {
    tools
        .iter()
        .filter(|t| t.exposure == vela_protocol::ToolExposure::Extension)
        .map(|t| {
            let bytes = serde_json::json!(t.schema).to_string();
            (
                t.schema.name.clone(),
                format!("{:x}", Sha256::digest(bytes)),
            )
        })
        .collect()
}

impl MetadataSnapshot {
    /// Resolves capabilities for `"model_name"` or `"model_name:provider_name"`.
    pub(crate) fn resolve_model(
        &self,
        raw_model_id: &str,
    ) -> Result<ModelCapabilities, SystemError> {
        let trimmed = raw_model_id.trim();
        if trimmed.is_empty() {
            return Err(SystemError::model_provider("model_id must not be empty"));
        }

        if let Some((model_name, provider_name)) = trimmed.rsplit_once(':')
            && self.models.iter().any(|m| m.provider == provider_name)
        {
            return self
                .models
                .iter()
                .find(|m| m.provider == provider_name && m.model_id == model_name)
                .map(|m| m.capabilities.clone())
                .ok_or_else(|| {
                    SystemError::model_provider_for(
                        provider_name,
                        format!(
                            "model `{model_name}` is not configured on provider `{provider_name}`"
                        ),
                    )
                });
        }

        let mut matches: Vec<&ModelDescriptor> = self
            .models
            .iter()
            .filter(|m| m.model_id == trimmed)
            .collect();
        matches.sort_by(|lhs, rhs| lhs.provider.cmp(&rhs.provider));

        match matches.len() {
            0 => Err(SystemError::model_provider(format!(
                "no configured provider serves model `{trimmed}`"
            ))),
            1 => Ok(matches[0].capabilities.clone()),
            _ => {
                let providers: Vec<&str> = matches.iter().map(|m| m.provider.as_str()).collect();
                Err(SystemError::model_provider(format!(
                    "ambiguous model_id `{trimmed}` matched multiple providers ({}); specify `{trimmed}:<provider>`",
                    providers.join(", ")
                )))
            }
        }
    }
}

/// Main-loop owned metadata cache refreshed via `ToolList` and `ModelList`.
#[derive(Debug, Default)]
pub(crate) struct MetadataCache {
    snapshot: Arc<MetadataSnapshot>,
}

impl MetadataCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn snapshot(&self) -> Arc<MetadataSnapshot> {
        Arc::clone(&self.snapshot)
    }

    pub(crate) fn invalidate_tools(&mut self) {
        Arc::make_mut(&mut self.snapshot).tools_populated = false;
    }

    pub(crate) fn tools_populated(&self) -> bool {
        self.snapshot.tools_populated
    }

    pub(crate) fn invalidate_models(&mut self) {
        Arc::make_mut(&mut self.snapshot).models_populated = false;
    }

    pub(crate) fn models_populated(&self) -> bool {
        self.snapshot.models_populated
    }

    pub(crate) fn has_model(&self, model_id: &str) -> bool {
        self.snapshot.models_populated && self.snapshot.resolve_model(model_id).is_ok()
    }

    pub(crate) fn update_tools(&mut self, tools: Vec<ToolDescriptorSummary>) -> (usize, usize) {
        let mut next = (*self.snapshot).clone();
        next.fingerprints = Arc::new(fingerprints(&tools));
        next.tools = Arc::from(tools);
        next.tools_populated = true;
        let counts = (next.tools.len(), next.models.len());
        self.snapshot = Arc::new(next);
        counts
    }

    pub(crate) fn update_models(&mut self, models: Vec<ModelDescriptor>) -> (usize, usize) {
        let mut next = (*self.snapshot).clone();
        next.models = Arc::from(models);
        next.models_populated = true;
        let counts = (next.tools.len(), next.models.len());
        self.snapshot = Arc::new(next);
        counts
    }
}
