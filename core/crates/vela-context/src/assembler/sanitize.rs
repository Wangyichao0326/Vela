//! History sanitization, `Compaction` anchor translation, and `ToolArguments::Malformed` wrapping.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use vela_protocol::contracts::session::{HistoryEntry, HistoryItem};
use vela_protocol::{
    ContentPart, ConversationMessage, MessageRole, StepRecord, ToolArguments, ToolCall,
};

use crate::assembler::mask::{mask_thinking_part, mask_tool_result};
use crate::cache::CompactionAnchor;

/// Sanitized message stream plus the inclusive end index of the stable cacheable history prefix.
#[derive(Debug, Clone)]
pub(crate) struct SanitizedHistory {
    pub(crate) messages: Vec<ConversationMessage>,
    pub(crate) history_anchor_msg_index: Option<usize>,
}

/// Converts cached effective history into protocol-safe [`ConversationMessage`] turns.
pub(crate) fn sanitize_history(
    compaction: Option<&CompactionAnchor>,
    masked_until_seq: Option<u64>,
    entries: &[Arc<HistoryEntry>],
    preserve_thinking: bool,
    mut annotations: Option<BTreeMap<u64, Vec<ConversationMessage>>>,
) -> SanitizedHistory {
    let mut messages = Vec::new();
    let mut history_anchor_msg_index: Option<usize> = None;

    if let Some(anchor) = compaction {
        messages.push(ConversationMessage::user_text(format_compaction_anchor(
            anchor,
        )));
        history_anchor_msg_index = Some(messages.len() - 1);
    }

    // None is the summarizer view. Reattach protected data only in the inference view.
    if let Some(notes) = &mut annotations {
        messages.extend(
            notes
                .remove(&compaction.map_or(0, |c| c.compacted_until_seq))
                .unwrap_or_default(),
        );
    }
    for entry in entries {
        let is_masked = masked_until_seq.is_some_and(|limit| entry.seq <= limit);
        match &entry.item {
            HistoryItem::UserMessage { message, .. } => {
                messages.push(ensure_user_message(message));
            }
            HistoryItem::Step(step) => {
                append_sanitized_step(
                    &mut messages,
                    step,
                    is_masked,
                    preserve_thinking,
                    annotations.is_none(),
                );
            }
            HistoryItem::ObservationMask { .. } | HistoryItem::Compaction { .. } => {}
        }

        if let Some(notes) = &mut annotations
            && let Some(extra) = notes.remove(&entry.seq)
        {
            messages.extend(extra);
        }
        if is_masked && !messages.is_empty() {
            history_anchor_msg_index = Some(messages.len() - 1);
        }
    }

    SanitizedHistory {
        messages,
        history_anchor_msg_index,
    }
}

fn format_compaction_anchor(anchor: &CompactionAnchor) -> String {
    format!(
        "[conversation handoff summary (through seq {})]\n{}",
        anchor.compacted_until_seq, anchor.summary
    )
}

fn ensure_user_message(message: &ConversationMessage) -> ConversationMessage {
    if message.role == MessageRole::User {
        message.clone()
    } else {
        ConversationMessage::user_text(message.plain_text())
    }
}

fn append_sanitized_step(
    messages: &mut Vec<ConversationMessage>,
    step: &StepRecord,
    is_masked: bool,
    preserve_thinking: bool,
    summarizing: bool,
) {
    let mask_thinking = is_masked && !preserve_thinking;
    let parts = sanitize_parts(&step.assistant_message.parts, mask_thinking);
    let tool_calls: Vec<ToolCall> = step
        .assistant_message
        .tool_calls
        .iter()
        .map(sanitize_tool_call)
        .collect();

    let mut message = ConversationMessage::assistant(parts, tool_calls);
    if !mask_thinking {
        message
            .provider_replay
            .clone_from(&step.assistant_message.provider_replay);
    }
    messages.push(message);

    if !step.tool_results.is_empty() {
        let mut results = if is_masked {
            step.tool_results.iter().map(mask_tool_result).collect()
        } else {
            step.tool_results.clone()
        };
        if summarizing {
            for result in &mut results {
                if result.retention() == vela_protocol::RetentionPolicy::Protected {
                    *result = vela_protocol::ToolResult::success(
                        result.tool_call_id.clone(),
                        &result.tool_name,
                        "[Definitions retained separately]",
                        None,
                    );
                }
            }
        }
        messages.push(ConversationMessage::tool_results(results));
    }
}

fn sanitize_parts(parts: &[ContentPart], is_masked: bool) -> Vec<ContentPart> {
    if !is_masked {
        return parts.to_vec();
    }

    let mut out = Vec::with_capacity(parts.len());
    let mut emitted_thinking_mask = false;
    for part in parts {
        match part {
            ContentPart::Text(_) | ContentPart::Image(_) => out.push(part.clone()),
            ContentPart::Thinking { .. } => {
                if !emitted_thinking_mask {
                    out.push(mask_thinking_part());
                    emitted_thinking_mask = true;
                }
            }
        }
    }
    out
}

fn sanitize_tool_call(call: &ToolCall) -> ToolCall {
    let arguments = match &call.arguments {
        ToolArguments::Valid(val) => ToolArguments::Valid(val.clone()),
        ToolArguments::Malformed { raw, error } => ToolArguments::Valid(json!({
            "_malformed_raw": raw,
            "_parse_error": error,
        })),
    };

    ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_history_preserves_reasoning_when_provider_requires_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        let parts = vec![
            ContentPart::Thinking {
                text: "original reasoning".into(),
                signature: None,
            },
            ContentPart::Text("answer".into()),
        ];
        let mut assistant = ConversationMessage::assistant(parts.clone(), vec![]);
        assistant.provider_replay = Some(Box::new(vela_protocol::ProviderReplay {
            protocol: vela_protocol::contracts::config::ModelProtocol::Messages,
            provider: "anthropic".to_owned(),
            model: "claude".to_owned(),
            parts: vec![
                json!({"type":"thinking","thinking":"original reasoning","signature":"signed"}),
            ],
        }));
        let entry = Arc::new(HistoryEntry {
            seq: 1,
            item: HistoryItem::Step(StepRecord {
                run_id: vela_protocol::RunId::new("run-1")?,
                step_index: vela_protocol::StepIndex::new(1)?,
                assistant_message: assistant.clone(),
                tool_results: vec![],
                usage: vela_protocol::TokenUsage::default(),
                status: vela_protocol::StepStatus::Complete,
            }),
        });
        let entries = [entry];
        let preserved = sanitize_history(None, Some(1), &entries, true, Some(BTreeMap::new()));
        assert_eq!(preserved.messages[0], assistant);
        let masked = sanitize_history(None, Some(1), &entries, false, Some(BTreeMap::new()));
        assert_eq!(
            masked.messages[0].parts[0],
            ContentPart::Text("[thinking masked]".into())
        );
        assert!(masked.messages[0].provider_replay.is_none());
        Ok(())
    }
}
