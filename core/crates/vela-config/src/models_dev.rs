//! Parse models.dev metadata. Only local configuration selects a route.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use vela_protocol::contracts::config::{ModelProtocol, PresetError};
use vela_protocol::{Modality, ModelCapabilities, ThinkingEffort};

use crate::pipeline::models::valid_id;

pub(crate) type Feed = BTreeMap<String, Vec<Model>>;

#[derive(Deserialize)]
struct Provider<'a> {
    id: Option<String>,
    #[serde(borrow)]
    models: BTreeMap<String, &'a RawValue>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Modalities {
    input: Vec<String>,
    output: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Limits {
    context: Option<u32>,
    output: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReasoningOption {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    values: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Model {
    pub id: String,
    name: Option<String>,
    status: Option<String>,
    release_date: Option<String>,
    tool_call: Option<bool>,
    structured_output: Option<bool>,
    reasoning: Option<bool>,
    #[serde(default)]
    reasoning_options: Vec<ReasoningOption>,
    #[serde(default)]
    modalities: Modalities,
    #[serde(default)]
    limit: Limits,
}

impl Model {
    pub fn retired(&self) -> Self {
        let mut record = self.clone();
        record.status = Some("retired".into());
        record
    }

    pub fn deprecated(&self) -> bool {
        matches!(self.status.as_deref(), Some("deprecated" | "retired"))
    }

    pub fn usable(&self) -> bool {
        let text = |items: &[String]| items.is_empty() || items.iter().any(|item| item == "text");
        valid_id(&self.id)
            && !self.id.contains("..")
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./:@~+".contains(&b))
            && self
                .name
                .as_ref()
                .is_none_or(|v| v.len() <= 256 && !v.chars().any(char::is_control))
            && text(&self.modalities.input)
            && text(&self.modalities.output)
            && self.limit.context != Some(0)
            && self.limit.output != Some(0)
            && !matches!((self.limit.context, self.limit.output), (Some(c),Some(o)) if o > c)
    }

    pub fn retained(&self) -> bool {
        self.status.as_deref() == Some("retired")
    }

    pub fn discoverable(&self) -> bool {
        self.tool_call == Some(true) && !self.deprecated() && self.limit.context.is_some()
    }

    pub fn display_name(&self) -> Option<&str> {
        self.name.as_deref().filter(|s| !s.trim().is_empty())
    }

    pub fn apply_capabilities(
        &self,
        caps: &mut ModelCapabilities,
        protocol: ModelProtocol,
        allowed: &[ThinkingEffort],
    ) {
        caps.context_window = self.limit.context.or(caps.context_window);
        caps.max_output_tokens = self.limit.output.or(caps.max_output_tokens);
        caps.tool_calling = self.tool_call.unwrap_or(caps.tool_calling);
        caps.structured_output = self.structured_output.unwrap_or(caps.structured_output);
        if !self.modalities.input.is_empty() {
            caps.input_modalities = vec![Modality::Text];
            if self.modalities.input.iter().any(|m| m == "image") {
                caps.input_modalities.push(Modality::Image);
            }
        }
        if self.reasoning == Some(false) {
            caps.thinking = vela_protocol::ThinkingCapability::default();
        } else if self.reasoning == Some(true) {
            caps.thinking.supported = true;
            // A toggle is independent of the upstream's list of enabled tiers.
            // Some gateways omit it even for known switchable bundled models.
            let levels = &mut caps.thinking.supported_efforts;
            let has_toggle = self.reasoning_options.iter().any(|o| o.kind == "toggle");
            if let Some(option) = self.reasoning_options.iter().find(|o| o.kind == "effort") {
                let off = has_toggle
                    || levels.contains(&ThinkingEffort::Off)
                    || option
                        .values
                        .iter()
                        .any(|v| matches!(v.as_str(), "none" | "off"));
                *levels = allowed
                    .iter()
                    .copied()
                    .filter(|tier| {
                        let name = match tier {
                            ThinkingEffort::Off => return off,
                            ThinkingEffort::Max if protocol == ModelProtocol::GenerateContent => {
                                "xhigh"
                            }
                            tier => tier.as_str(),
                        };
                        option.values.iter().any(|v| v == name)
                    })
                    .collect();
                caps.thinking.default_effort =
                    caps.thinking.default_effort.filter(|e| levels.contains(e));
            } else if has_toggle
                && allowed.contains(&ThinkingEffort::Off)
                && !levels.contains(&ThinkingEffort::Off)
            {
                levels.insert(0, ThinkingEffort::Off);
            }
        }
    }
}

pub(crate) fn parse<'a>(
    bytes: &[u8],
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<Feed, PresetError> {
    let raw: BTreeMap<String, &RawValue> =
        serde_json::from_slice(bytes).map_err(|_| PresetError("invalid models.dev JSON".into()))?;
    let mut feed = Feed::new();
    for id in ids {
        let Some(value) = raw.get(id) else { continue };
        let provider: Provider<'_> = serde_json::from_str(value.get())
            .map_err(|_| PresetError(format!("invalid models.dev provider: {id}")))?;
        if provider.id.as_deref().is_some_and(|v| v != id) {
            return Err(PresetError(format!("mismatched provider: {id}")));
        }
        let mut models: Vec<Model> = provider
            .models
            .into_iter()
            .filter_map(|(key, raw)| {
                let model: Model = serde_json::from_str(raw.get()).ok()?;
                (model.id == key && model.usable()).then_some(model)
            })
            .collect();
        models.sort_by(|a, b| b.release_date.cmp(&a.release_date).then(a.id.cmp(&b.id)));
        if !models.is_empty() {
            feed.insert(id.to_owned(), models);
        }
    }
    validate(&feed)?;
    Ok(feed)
}

pub(crate) fn validate(feed: &Feed) -> Result<(), PresetError> {
    if !feed.values().flatten().any(Model::discoverable)
        || feed.values().flatten().any(|m| !m.usable())
    {
        return Err(PresetError(
            "no usable directory or invalid cached model".into(),
        ));
    }
    Ok(())
}
