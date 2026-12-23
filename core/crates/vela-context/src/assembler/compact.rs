//! Fallback cache-friendly LLM compaction planning and structured handoff instruction builder.

use std::sync::Arc;

use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::contracts::session::{HistoryEntry, HistoryItem};
use vela_protocol::{CacheHints, ConversationMessage, ModelOptions, ModelVisibility, ToolSchema};

use tokio_util::sync::CancellationToken;

/// Computes `compacted_until_seq` protecting the most recent `protected_steps` steps.
pub(crate) fn plan_compaction_target(
    entries: &[Arc<HistoryEntry>],
    current_compacted_until_seq: Option<u64>,
    protected_steps: usize,
) -> Option<u64> {
    if protected_steps == 0 {
        let last_seq = entries.last()?.seq;
        return current_compacted_until_seq
            .is_none_or(|prev| last_seq > prev)
            .then_some(last_seq);
    }

    let step_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| matches!(entry.item, HistoryItem::Step(_)).then_some(idx))
        .collect();

    if step_indices.len() < protected_steps {
        return None;
    }

    let cutoff_step_idx = step_indices[step_indices.len() - protected_steps];
    if cutoff_step_idx == 0 {
        return None;
    }

    let target_until_seq = entries[cutoff_step_idx - 1].seq;
    if current_compacted_until_seq.is_some_and(|prev| target_until_seq <= prev) {
        return None;
    }
    Some(target_until_seq)
}

/// Parameter bundle for building a cache-friendly silent compaction [`ModelGenerate`] request.
pub(crate) struct CompactionRequestParams {
    pub(crate) model_id: String,
    pub(crate) expected_config_revision: u64,
    pub(crate) system_prompt: String,
    pub(crate) messages: Vec<ConversationMessage>,
    pub(crate) tools: Vec<ToolSchema>,
    pub(crate) cache_hints: CacheHints,
    pub(crate) options: ModelOptions,
    pub(crate) cancellation: CancellationToken,
}

/// Builds a cache-friendly `ModelGenerate(InternalSilent)` request reusing the warm prompt prefix.
pub(crate) fn build_compaction_request(mut params: CompactionRequestParams) -> ModelGenerate {
    params
        .messages
        .push(ConversationMessage::user_text(COMPACTION_HANDOFF_PROMPT));

    ModelGenerate {
        model_id: params.model_id,
        expected_config_revision: params.expected_config_revision,
        system_prompt: (!params.system_prompt.is_empty()).then_some(params.system_prompt),
        messages: params.messages,
        tools: params.tools,
        cache_hints: Some(params.cache_hints),
        allow_hosted_web_search: false,
        visibility: ModelVisibility::InternalSilent,
        options: params.options,
        cancellation: params.cancellation,
    }
}

const COMPACTION_HANDOFF_PROMPT: &str = "\
[context compaction instruction] Stop calling any tools. Based on the conversation above, write a structured handoff summary with exactly these four sections:\n\
1. The user's original goal and key constraints\n\
2. Completed work and key technical decisions\n\
3. Key file paths and important symbols\n\
4. Current errors or blockers and the next steps to take";
