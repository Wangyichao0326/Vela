//! In-memory tool risk metadata cache and LRU root-session grant cache.

use std::collections::{HashMap, VecDeque};

use crate::rules::Risk;
use std::path::PathBuf;
use vela_protocol::contracts::tool::ToolDescriptorSummary;
use vela_protocol::{
    ApprovalScope, PolicyMode, SessionId, ToolArguments, ToolCall, ToolExposure, ToolRiskLevel,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionGrant {
    pub(crate) scope: ApprovalScope,
    pub(crate) mode: PolicyMode,
    pub(crate) working_directory: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) risk: Risk,
}

/// Cached map from registered tool name to its declared [`ToolRiskLevel`].
#[derive(Debug, Default)]
pub(crate) struct ToolRiskCache {
    entries: HashMap<String, ToolRiskLevel>,

    builtin_shell: bool,

    populated: bool,
}

impl ToolRiskCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn replace_from_descriptors(&mut self, descriptors: &[ToolDescriptorSummary]) {
        self.entries.clear();
        self.builtin_shell = descriptors.iter().any(|desc| {
            desc.schema.name == "shell"
                && desc.exposure == ToolExposure::Core
                && desc.mode == vela_protocol::contracts::tool::ToolExecutionMode::ModeA
                && desc.risk_level == ToolRiskLevel::Destructive
        });
        for desc in descriptors {
            self.entries
                .insert(desc.schema.name.clone(), desc.risk_level);
        }
        self.populated = true;
    }

    pub(crate) fn has_builtin_shell(&self) -> bool {
        self.builtin_shell && self.risk_of("shell") == Some(ToolRiskLevel::Destructive)
    }

    pub(crate) fn needs_refresh(&self, calls: &[ToolCall]) -> bool {
        calls.iter().any(|call| {
            !matches!(call.arguments, ToolArguments::Malformed { .. })
                && (!self.is_populated() || self.risk_of(&call.name).is_none())
        })
    }

    pub(crate) fn risk_of(&self, tool_name: &str) -> Option<ToolRiskLevel> {
        self.entries.get(tool_name).copied()
    }

    pub(crate) const fn is_populated(&self) -> bool {
        self.populated
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Bounded LRU cache of approved [`ApprovalScope`] entries indexed by `root_session_id`.
#[derive(Debug)]
pub(crate) struct SessionGrantCache {
    capacity_per_session: usize,
    epoch: u64,
    grants: HashMap<SessionId, VecDeque<SessionGrant>>,
}

impl SessionGrantCache {
    pub(crate) fn new(capacity_per_session: usize) -> Self {
        Self {
            capacity_per_session: capacity_per_session.max(1),
            epoch: 0,
            grants: HashMap::new(),
        }
    }

    pub(crate) const fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn insert(&mut self, root_session_id: &SessionId, scope: SessionGrant) {
        self.epoch = self.epoch.saturating_add(1);
        let queue = self.grants.entry(root_session_id.clone()).or_default();
        if let Some(pos) = queue.iter().position(|existing| existing == &scope) {
            queue.remove(pos);
        }
        queue.push_back(scope);
        while queue.len() > self.capacity_per_session {
            queue.pop_front();
        }
    }

    /// Returns a cloned snapshot of cached grants (oldest-to-newest) for worker evaluation.
    pub(crate) fn snapshot_for_session(&self, root_session_id: &SessionId) -> Vec<SessionGrant> {
        self.grants
            .get(root_session_id)
            .map_or_default(|q| q.iter().cloned().collect())
    }

    /// Promotes `scope` to most-recently-used in pure memory without touching the filesystem.
    pub(crate) fn touch_scope(&mut self, root_session_id: &SessionId, scope: &SessionGrant) {
        if let Some(queue) = self.grants.get_mut(root_session_id)
            && let Some(pos) = queue.iter().rposition(|existing| existing == scope)
            && let Some(item) = queue.remove(pos)
        {
            queue.push_back(item);
        }
    }

    #[cfg(test)]
    pub(crate) fn len_for_session(&self, root_session_id: &SessionId) -> usize {
        self.grants.get(root_session_id).map_or(0, VecDeque::len)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vela_protocol::{JsonSchema, ToolSchema};

    use super::*;

    #[test]
    fn tool_risk_cache_replaces_entries() {
        let mut cache = ToolRiskCache::new();
        assert!(!cache.is_populated());

        let summary = ToolDescriptorSummary {
            registration_id: 0,
            schema: ToolSchema {
                name: "custom_tool".to_owned(),
                description: "desc".to_owned(),
                parameters_schema: JsonSchema::new(json!({})),
            },
            risk_level: ToolRiskLevel::ReadOnly,
            exposure: ToolExposure::Extension,
            mode: vela_protocol::contracts::tool::ToolExecutionMode::ModeA,
            main_session_only: false,
        };
        cache.replace_from_descriptors(&[summary]);
        assert!(cache.is_populated());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.risk_of("custom_tool"), Some(ToolRiskLevel::ReadOnly));
        assert_eq!(cache.risk_of("missing"), None);
    }

    #[test]
    fn session_grant_cache_evicts_lru_and_promotes_mru() {
        let Ok(root_id) = SessionId::new("root-1") else {
            return;
        };

        let mut cache = SessionGrantCache::new(2);
        let grant = |tool: &str| SessionGrant {
            scope: ApprovalScope::Tool {
                tool_name: tool.into(),
            },
            mode: PolicyMode::Interactive,
            working_directory: PathBuf::new(),
            cwd: PathBuf::new(),
            risk: Risk::EDIT,
        };
        let scope_a = grant("files");
        let scope_b = grant("edit");
        let scope_c = grant("doc_search");
        cache.insert(&root_id, scope_a.clone());
        cache.insert(&root_id, scope_b.clone());
        cache.touch_scope(&root_id, &scope_a);
        cache.insert(&root_id, scope_c.clone());

        assert_eq!(cache.len_for_session(&root_id), 2);
        assert_eq!(cache.snapshot_for_session(&root_id), vec![scope_a, scope_c]);
        assert_eq!(cache.epoch(), 3);
    }
}
