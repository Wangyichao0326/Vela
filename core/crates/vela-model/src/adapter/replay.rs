//! Reassembly of provider blocks whose signatures depend on their original ordering.

use std::collections::BTreeMap;

use serde_json::Value;
use vela_protocol::contracts::config::ModelProtocol;
use vela_protocol::{ProviderReplay, ToolCall};

use super::{ReplayDelta, tool_arguments_object};

#[derive(Debug, Default)]
pub(super) struct ReplayParts {
    parts: BTreeMap<usize, Value>,
    thinking_start: usize,
}

impl ReplayParts {
    pub(super) fn apply(&mut self, delta: ReplayDelta, thinking: &str) {
        match delta {
            ReplayDelta::ThinkingBoundary => self.thinking_start = thinking.len(),
            ReplayDelta::Snapshot {
                mut part,
                thinking_field,
            } => {
                if !thinking.is_empty() {
                    part[thinking_field] =
                        Value::String(thinking[self.thinking_start..].to_owned());
                }
                self.append(part);
            }
            ReplayDelta::Append(part) => self.append(part),
            ReplayDelta::Block { index, part } => {
                self.parts.insert(index, part);
            }
            ReplayDelta::BlockCitation { index, citation } => {
                if let Some(part) = self.parts.get_mut(&index) {
                    if !part["citations"].is_array() {
                        part["citations"] = Value::Array(Vec::new());
                    }
                    if let Some(citations) = part["citations"].as_array_mut() {
                        citations.push(citation);
                    }
                }
            }
            ReplayDelta::Field {
                index,
                field,
                delta,
            } => {
                if let Some(Value::String(value)) = self
                    .parts
                    .get_mut(&index)
                    .and_then(|part| part.get_mut(field))
                {
                    value.push_str(&delta);
                }
            }
        }
    }

    fn append(&mut self, part: Value) {
        // Adjacent unsigned text fragments can share a part. Signed parts stay intact.
        if let Some((_, previous)) = self.parts.iter_mut().next_back()
            && is_unsigned_text(previous)
            && is_unsigned_text(&part)
            && previous.get("thought") == part.get("thought")
            && let Some(Value::String(previous_text)) = previous.get_mut("text")
            && let Some(text) = part["text"].as_str()
        {
            previous_text.push_str(text);
        } else {
            self.parts.insert(self.parts.len(), part);
        }
    }

    pub(super) fn finish(
        self,
        protocol: ModelProtocol,
        provider: &str,
        model: &str,
        tool_calls: &[ToolCall],
    ) -> Option<ProviderReplay> {
        let mut parts: Vec<_> = self.parts.into_values().collect();
        match protocol {
            ModelProtocol::ChatCompletions | ModelProtocol::Responses if !parts.is_empty() => {}
            ModelProtocol::Messages
                if parts.iter().any(|part| {
                    matches!(
                        part["type"].as_str(),
                        Some(
                            "thinking"
                                | "redacted_thinking"
                                | "server_tool_use"
                                | "web_search_tool_result"
                        )
                    ) || part["citations"].as_array().is_some_and(|a| !a.is_empty())
                }) =>
            {
                for (part, call) in parts
                    .iter_mut()
                    .filter(|part| part["type"] == "tool_use")
                    .zip(tool_calls)
                {
                    part["input"] = tool_arguments_object(&call.arguments);
                }
            }
            ModelProtocol::GenerateContent
                if parts.iter().any(|part| {
                    part.get("thoughtSignature").is_some()
                        || part.get("toolCall").is_some()
                        || part.get("toolResponse").is_some()
                        || part["functionCall"].get("id").is_some()
                }) => {}
            _ => return None,
        }
        Some(ProviderReplay {
            protocol,
            provider: provider.to_owned(),
            model: model.to_owned(),
            parts,
        })
    }
}

fn is_unsigned_text(part: &Value) -> bool {
    part.as_object().is_some_and(|obj| {
        obj.contains_key("text")
            && obj
                .keys()
                .all(|key| matches!(key.as_str(), "text" | "thought"))
    })
}
