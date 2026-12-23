//! Pure in-memory `ActiveRuns` registry and run domain module exports.

pub(crate) mod extensions;
pub(crate) mod pages;
pub(crate) mod phase;
pub(crate) mod settlement;
pub(crate) mod state;
pub(crate) mod subagent;
pub(crate) mod working_state;

use std::collections::HashMap;

use vela_protocol::contracts::orchestrator::ActiveRunInfo;
use vela_protocol::{RunId, SessionId};

pub(crate) use state::RunState;

/// Registry of currently active runs indexed by `RunId`.
#[derive(Debug, Default)]
pub(crate) struct ActiveRuns {
    runs: HashMap<RunId, RunState>,
}

impl ActiveRuns {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.runs.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    pub(crate) fn insert(&mut self, run: RunState) {
        self.runs.insert(run.run_id.clone(), run);
    }

    pub(crate) fn get(&self, run_id: &RunId) -> Option<&RunState> {
        self.runs.get(run_id)
    }

    pub(crate) fn get_mut(&mut self, run_id: &RunId) -> Option<&mut RunState> {
        self.runs.get_mut(run_id)
    }

    pub(crate) fn remove(&mut self, run_id: &RunId) -> Option<RunState> {
        self.runs.remove(run_id)
    }

    pub(crate) fn run_ids(&self) -> Vec<RunId> {
        self.runs.keys().cloned().collect()
    }

    /// Lists active runs matching `session_id` directly or sharing `root_session_id`.
    pub(crate) fn list_for_session(&self, session_id: &SessionId) -> Vec<ActiveRunInfo> {
        let mut items: Vec<ActiveRunInfo> = self
            .runs
            .values()
            .filter(|r| &r.session_id == session_id || &r.root_session_id == session_id)
            .map(|r| ActiveRunInfo {
                run_id: r.run_id.clone(),
                session_id: r.session_id.clone(),
                root_session_id: r.root_session_id.clone(),
                parent_run_id: r.parent_run_id.clone(),
                step_index: r.step_index,
                phase: r.phase.summary(),
                policy_mode: r.policy_mode,
            })
            .collect();
        items.sort_by(|a, b| a.run_id.as_str().cmp(b.run_id.as_str()));
        items
    }
}
