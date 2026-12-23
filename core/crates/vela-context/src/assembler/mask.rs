//! Deterministic observation-masking helpers and masking-plan calculation.

use std::sync::Arc;

use vela_protocol::contracts::session::{HistoryEntry, HistoryItem};
use vela_protocol::{ContentPart, StepRecord, ToolOutcome, ToolResult};

/// Planned deterministic observation mask ready to be persisted via `SessionSaveMask`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaskPlan {
    pub(crate) masked_until_seq: u64,
    pub(crate) masked_tool_outputs: usize,
    pub(crate) saved_tokens_est: u64,
}

/// Plans a deterministic batch observation mask protecting the most recent `protected_steps`.
pub(crate) fn plan_observation_mask(
    entries: &[Arc<HistoryEntry>],
    current_masked_until_seq: Option<u64>,
    protected_steps: usize,
    preserve_thinking: bool,
) -> Option<MaskPlan> {
    let step_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| matches!(entry.item, HistoryItem::Step(_)).then_some(idx))
        .collect();

    if step_indices.len() <= protected_steps {
        return None;
    }

    let cutoff_pos = step_indices.len() - protected_steps;
    let candidate_indices = &step_indices[..cutoff_pos];
    let min_seq = current_masked_until_seq.unwrap_or(0);

    let mut newest_masked_seq: Option<u64> = None;
    let mut masked_tool_outputs: usize = 0;
    let mut saved_tokens_est: u64 = 0;

    for &idx in candidate_indices {
        let entry = &entries[idx];
        if entry.seq <= min_seq {
            continue;
        }
        let HistoryItem::Step(step) = &entry.item else {
            continue;
        };
        let (outputs, saved) = estimate_step_mask_savings(step, preserve_thinking);
        if outputs > 0 || saved > 0 {
            newest_masked_seq = Some(entry.seq);
            masked_tool_outputs += outputs;
            saved_tokens_est = saved_tokens_est.saturating_add(saved);
        }
    }

    let masked_until_seq = newest_masked_seq?;
    if saved_tokens_est == 0 && masked_tool_outputs == 0 {
        return None;
    }

    Some(MaskPlan {
        masked_until_seq,
        masked_tool_outputs,
        saved_tokens_est,
    })
}

/// Masks a single [`ToolResult`] in-place-equivalent while preserving failure codes and first-line summaries.
pub(crate) fn mask_tool_result(result: &ToolResult) -> ToolResult {
    if result.retention() == vela_protocol::RetentionPolicy::Protected {
        return result.clone();
    }
    let outcome = match &result.outcome {
        ToolOutcome::Success { content, .. } => ToolOutcome::Success {
            report: None,
            content: format_masked_output(&result.tool_name, content),
            metadata: None,
        },
        ToolOutcome::Error {
            code,
            message,
            retryable,
            ..
        } => ToolOutcome::Error {
            report: None,
            code: *code,
            message: format_masked_error(message),
            retryable: *retryable,
        },
    };

    ToolResult {
        tool_call_id: result.tool_call_id.clone(),
        tool_name: result.tool_name.clone(),
        outcome,
    }
}

/// Placeholder emitted in place of a masked historical [`ContentPart::Thinking`] segment.
const MASKED_THINKING_PLACEHOLDER: &str = "[thinking masked]";

/// Suffix appended to a masked tool error message whose detail was truncated.
const MASKED_ERROR_PLACEHOLDER: &str = "[error details masked]";

/// Masks a historical [`ContentPart::Thinking`] segment with a compact placeholder.
pub(crate) fn mask_thinking_part() -> ContentPart {
    ContentPart::Text(MASKED_THINKING_PLACEHOLDER.to_owned())
}

fn estimate_step_mask_savings(step: &StepRecord, preserve_thinking: bool) -> (usize, u64) {
    let mut outputs = 0usize;
    let mut saved_bytes = 0usize;

    for part in &step.assistant_message.parts {
        if let ContentPart::Thinking { text, signature } = part
            && !preserve_thinking
        {
            let sig_len = signature.as_ref().map_or(0, String::len);
            let orig = text.len() + sig_len;
            let placeholder = MASKED_THINKING_PLACEHOLDER.len();
            if orig > placeholder {
                saved_bytes += orig - placeholder;
            }
        }
    }

    for result in &step.tool_results {
        if result.retention() == vela_protocol::RetentionPolicy::Protected {
            continue;
        }
        let (orig_len, masked_len) = match &result.outcome {
            ToolOutcome::Success {
                content, metadata, ..
            } => {
                let meta_len = metadata
                    .as_ref()
                    .and_then(|v| serde_json::to_string(v).ok())
                    .map_or(0, |s| s.len());
                let masked = format_masked_output(&result.tool_name, content);
                (content.len() + meta_len, masked.len())
            }
            ToolOutcome::Error { message, .. } => {
                let masked = format_masked_error(message);
                (message.len(), masked.len())
            }
        };
        if orig_len > masked_len {
            outputs += 1;
            saved_bytes += orig_len - masked_len;
        }
    }

    let est_tokens = (saved_bytes as u64).div_ceil(4);
    (outputs, est_tokens)
}

fn format_masked_output(tool_name: &str, content: &str) -> String {
    let lines = content
        .lines()
        .count()
        .max(usize::from(!content.is_empty()));
    let bytes = content.len();
    format!("[observation masked: {tool_name} ({lines} lines, ~{bytes} B)]")
}

fn format_masked_error(message: &str) -> String {
    let first_line = message.lines().next().unwrap_or("").trim();
    let preview: String = first_line.chars().take(160).collect();
    if preview.len() < message.len() {
        format!("{preview} {MASKED_ERROR_PLACEHOLDER}")
    } else {
        message.to_owned()
    }
}
