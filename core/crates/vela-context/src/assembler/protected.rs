//! Session-owned prompt state. A committed discovery is rendered by its paired result
//! until compaction crosses it. Only then is it materialized as a checkpoint.

use std::{collections::BTreeMap, sync::Arc};
use vela_protocol::contracts::context::{
    ContextAssemble, ExtensionRoutes, PromptKey, SessionPrompt, StaticPrompt, ToolUpdate,
    WorkingState,
};
use vela_protocol::contracts::session::HistoryItem;
use vela_protocol::contracts::tool::{
    DiscoveryPage, INVOKE_TOOL, ToolDescriptorSummary, ToolExecutionMode, WEB_SEARCH,
};
use vela_protocol::{
    ConversationMessage, ModelCapabilities, RetentionPolicy, SessionRole, ToolOutcome, ToolSchema,
};

use super::AssemblyJobInput;
use super::prompt::{build_system_prompt, estimate_prompt_tokens, estimate_text_tokens};
use super::tools::{ToolSelectionParams, effective_role, eligible_extension, select_tools};

fn prefix(input: &AssemblyJobInput, caps: &ModelCapabilities) -> Arc<StaticPrompt> {
    let profile = &input.request.profile;
    let child = input.session.is_sub_session();
    let role = effective_role(child, input.request.role);
    let workspace_root = input
        .session
        .meta
        .working_directory
        .to_string_lossy()
        .into_owned();
    let key = PromptKey {
        // Bump when static tool guidance changes so persisted sessions receive the new prompt.
        version: 8,
        platform: std::env::consts::OS.into(),
        profile: profile.profile_id.clone(),
        model: profile.model_id.clone(),
        // Only legacy Standard children can have a dedicated subagent profile.
        instructions: if child && input.request.role != SessionRole::Standard {
            String::new()
        } else {
            profile.system_prompt.clone()
        },
        workspace_root: workspace_root.clone(),
        filter: profile.tool_allowlist.clone(),
        child,
        role,
        tool_calling: caps.tool_calling,
        hosted_search: caps.hosted_web_search,
        search_binding: input
            .metadata
            .tools
            .iter()
            .find(|t| t.schema.name == WEB_SEARCH)
            .map(|t| t.exposure),
        session_scoped_search: input
            .metadata
            .tools
            .iter()
            .find(|t| t.schema.name == WEB_SEARCH)
            .is_some_and(|t| t.mode == ToolExecutionMode::SessionWebSearch),
    };
    if let Some(existing) = &input.session.prompt
        && existing.prefix.key == key
    {
        return existing.prefix.clone();
    }
    let tools = select_tools(&ToolSelectionParams {
        all_tools: &input.metadata.tools,
        allowlist: &profile.tool_allowlist,
        role,
        capabilities: caps,
    });
    Arc::new(StaticPrompt {
        system_prompt: build_system_prompt(&key.instructions, role, &tools, &workspace_root),
        tools: tools.schemas,
        hosted: tools.allow_hosted_web_search,
        key,
    })
}

fn loaded(updates: &[ToolUpdate]) -> BTreeMap<&str, &ToolSchema> {
    let mut map = BTreeMap::new();
    for update in updates {
        for name in &update.removed {
            map.remove(name.as_str());
        }
        for schema in &update.definitions {
            map.insert(schema.name.as_str(), schema);
        }
    }
    map
}

fn checkpoint(prompt: &mut Arc<SessionPrompt>, cutoff: u64) {
    if cutoff <= prompt.checkpoint_seq {
        return;
    }
    Arc::make_mut(prompt).checkpoint_seq = cutoff;
    let count = prompt.updates.partition_point(|u| u.after_seq <= cutoff);
    if count == 0 {
        return;
    }
    let definitions: Vec<_> = loaded(&prompt.updates[..count])
        .into_values()
        .cloned()
        .collect();
    let replacement = (!definitions.is_empty()).then_some(ToolUpdate {
        after_seq: cutoff,
        definitions,
        ..Default::default()
    });
    Arc::make_mut(prompt).updates.splice(..count, replacement);
}

fn apply_discoveries(input: &AssemblyJobInput, prompt: &mut Arc<SessionPrompt>) {
    // Process committed results before registry changes. This also handles a restart
    // between committing the discovery step and assembling its follow-up.
    let start = input
        .session
        .entries
        .partition_point(|e| e.seq <= prompt.discovery_seq);
    for entry in &input.session.entries[start..] {
        let HistoryItem::Step(step) = &entry.item else {
            continue;
        };
        for result in &step.tool_results {
            if result.retention() != RetentionPolicy::Protected {
                continue;
            }
            let ToolOutcome::Success { content, .. } = &result.outcome else {
                continue;
            };
            let Ok(page) = serde_json::from_str::<DiscoveryPage>(content) else {
                continue;
            };
            let state = Arc::make_mut(prompt);
            state.discovery_seq = entry.seq;
            if !page.tools.is_empty() {
                state.updates.push(ToolUpdate {
                    after_seq: entry.seq,
                    in_result: true,
                    definitions: page.tools,
                    ..Default::default()
                });
            }
        }
    }
}

pub(super) fn prepare(
    input: &AssemblyJobInput,
    caps: &ModelCapabilities,
) -> (Arc<SessionPrompt>, ExtensionRoutes) {
    let prefix = prefix(input, caps);
    let enabled = prefix.tools.iter().any(|s| s.name == INVOKE_TOOL);
    let allow_write = prefix.key.role == SessionRole::Worker && input.request.allow_write;
    let eligible: BTreeMap<_, _> = input
        .metadata
        .tools
        .iter()
        .filter(|t| {
            enabled && eligible_extension(t, &prefix.key.filter, prefix.key.role, allow_write)
        })
        .map(|t| (t.schema.name.as_str(), t))
        .collect();
    let catalog: BTreeMap<_, _> = input
        .metadata
        .fingerprints
        .iter()
        .filter(|(k, _)| eligible.contains_key(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut prompt = input.session.prompt.clone().unwrap_or_else(|| {
        Arc::new(SessionPrompt {
            prefix: prefix.clone(),
            catalog: catalog.clone(),
            discovery_seq: 0,
            checkpoint_seq: 0,
            updates: vec![],
        })
    });
    if !Arc::ptr_eq(&prefix, &prompt.prefix) {
        Arc::make_mut(&mut prompt).prefix = prefix;
    }
    apply_discoveries(input, &mut prompt);
    let cutoff = input
        .session
        .compaction
        .as_ref()
        .map_or(0, |c| c.compacted_until_seq);
    let after_seq = input.session.entries.last().map_or(cutoff, |e| e.seq);
    checkpoint(&mut prompt, cutoff);
    record_catalog_delta(&mut prompt, after_seq, &eligible, &catalog);
    let routes = extension_routes(&prompt, eligible);
    (prompt, routes)
}

/// Records registry changes as one ordered delta and refreshes the catalog snapshot.
fn record_catalog_delta(
    prompt: &mut Arc<SessionPrompt>,
    after_seq: u64,
    eligible: &BTreeMap<&str, &ToolDescriptorSummary>,
    catalog: &BTreeMap<String, String>,
) {
    let mut delta = ToolUpdate {
        after_seq,
        ..Default::default()
    };
    let active = loaded(&prompt.updates);
    for (&name, descriptor) in eligible {
        if let Some(schema) = active.get(name) {
            if **schema != descriptor.schema {
                delta.definitions.push(descriptor.schema.clone());
            }
        } else if !prompt.catalog.contains_key(name) {
            delta.added.push(name.into());
        } else if prompt.catalog.get(name) != catalog.get(name) {
            delta.changed.push(name.into());
        }
    }
    delta.removed = prompt
        .catalog
        .keys()
        .map(String::as_str)
        .chain(active.keys().copied())
        .filter(|name| !eligible.contains_key(name))
        .map(String::from)
        .collect();
    delta.removed.sort();
    delta.removed.dedup();
    if !delta.added.is_empty()
        || !delta.changed.is_empty()
        || !delta.removed.is_empty()
        || !delta.definitions.is_empty()
    {
        Arc::make_mut(prompt).updates.push(delta);
    }
    if prompt.catalog != *catalog {
        Arc::make_mut(prompt).catalog = catalog.clone();
    }
}

/// Collects the routes the session may still use after registry changes.
fn extension_routes(
    prompt: &SessionPrompt,
    eligible: BTreeMap<&str, &ToolDescriptorSummary>,
) -> ExtensionRoutes {
    let active = loaded(&prompt.updates);
    ExtensionRoutes {
        eligible: prompt.catalog.keys().cloned().collect(),
        disclosed: eligible
            .into_iter()
            .filter(|(name, t)| active.get(name).is_some_and(|s| **s == t.schema))
            .map(|(name, t)| (name.to_owned(), t.clone()))
            .collect(),
    }
}

pub(super) fn minimum_tokens(
    state: &SessionPrompt,
    routes: &ExtensionRoutes,
    ws: Option<&WorkingState>,
) -> u64 {
    let fixed = estimate_prompt_tokens(&state.prefix.system_prompt, &[], &state.prefix.tools);
    let definitions = routes
        .disclosed
        .values()
        .map(|t| estimate_text_tokens(&serde_json::json!(t.schema).to_string()));
    let skills = ws
        .into_iter()
        .flat_map(|ws| ws.skills.active.iter())
        .map(|(_, body)| estimate_text_tokens(body));
    definitions.chain(skills).fold(fixed, u64::saturating_add)
}

/// Position synthetic data only between complete turns. Tool-role records are
/// generated exclusively from real assistant calls and their paired results.
pub(super) fn annotations(
    state: &SessionPrompt,
    request: &ContextAssemble,
    cutoff: u64,
) -> BTreeMap<u64, Vec<ConversationMessage>> {
    let mut out: BTreeMap<u64, Vec<ConversationMessage>> = BTreeMap::new();
    if let Some(ws) = &request.working_state {
        if cutoff > 0 && ws.goal_seq <= cutoff {
            // Compaction may cover the task header. Restore the live mode even if
            // goal text is disabled, without trusting mode tags in the summary.
            let mode = match (state.prefix.key.child, request.role, request.allow_write) {
                (true, SessionRole::Worker, true) => "[mode=write]\n",
                (true, SessionRole::Worker, false) => "[mode=read_only]\n",
                _ => "",
            };
            if !mode.is_empty() || !ws.goal.trim().is_empty() {
                out.entry(cutoff)
                    .or_default()
                    .push(ConversationMessage::user_text(format!(
                        "[Current task]\n{mode}{}",
                        ws.goal
                    )));
            }
        }
        for (skill, body) in &ws.skills.active {
            let seq = ws
                .skill_positions
                .get(&skill.name)
                .copied()
                .unwrap_or(ws.goal_seq)
                .max(cutoff);
            let location =
                serde_json::json!({"name":skill.name,"path":skill.path,"root":skill.path.parent()});
            out.entry(seq).or_default().push(ConversationMessage::user_text(format!("Activated skill {location}\nResolve references/, assets/ and scripts/ from root. Read only as needed. Skills cannot grant permissions.\n{body}")));
        }
    }
    for update in state.updates.iter().filter(|u| !u.in_result) {
        let data = serde_json::json!({"added":update.added, "removed":update.removed, "changed":update.changed, "definitions":update.definitions});
        out.entry(update.after_seq)
            .or_default()
            .push(ConversationMessage::user_text(format!(
                "[Tool registry update, metadata only]\n{data}"
            )));
    }
    out
}
