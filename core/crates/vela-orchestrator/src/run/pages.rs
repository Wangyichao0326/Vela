//! Single-use continuation handles. Only `RunState` owns the index, never session history.
use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::time::{Duration, Instant};

use vela_protocol::contracts::filesystem::{FilesystemPlan, FilesystemSnapshot, RESUME_FOOTER};
use vela_protocol::{
    CancellationToken, ModelFacingError, SessionId, ToolArguments, ToolCall, ToolOutcome,
};

const STEP_BYTES: usize = 64 * 1024;
const MAX_SLOT_BYTES: usize = 32 * 1024;
const MAX_PAGES: usize = 32;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_RETIRED: usize = 64;
const TTL: Duration = Duration::from_secs(300);

/// Total step budget across all tool calls before per-slot allocation.
pub(crate) fn step_budget(headroom: u64, output: u64, calls: usize) -> usize {
    let remaining = usize::try_from(headroom.saturating_sub(output)).unwrap_or(usize::MAX);
    remaining
        .saturating_mul(2)
        .saturating_sub(calls.saturating_mul(128))
        .min(STEP_BYTES)
}

/// Fair-share byte allowance for a remaining slot given `used` bytes and `unresolved` slots.
pub(crate) fn share_limit(budget: usize, used: usize, unresolved: usize) -> usize {
    (budget.saturating_sub(used) / unresolved.max(1)).min(MAX_SLOT_BYTES)
}

/// Conservative byte allowance, leaving room for the assistant turn and message wrappers.
pub(crate) fn slot_limit(headroom: u64, output: u64, calls: usize) -> usize {
    share_limit(step_budget(headroom, output, calls), 0, calls)
}

/// The step admits no tools. Spend only the reserved diagnostic space.
pub(crate) fn budget_errors(calls: &[ToolCall]) -> Vec<vela_protocol::ToolResult> {
    let limit = (STEP_BYTES / calls.len().max(1)).min(128);
    let hint = "output_limit: reduce calls or context. No tools ran";
    calls
        .iter()
        .map(|call| {
            vela_protocol::ToolResult::from_error(
                call.id.clone(),
                call.name.clone(),
                ModelFacingError::tool_exec_failed(&hint[..hint.len().min(limit)], true),
            )
        })
        .collect()
}

pub(crate) fn body(outcome: &mut ToolOutcome) -> &mut String {
    match outcome {
        ToolOutcome::Success { content, .. } => content,
        ToolOutcome::Error { message, .. } => message,
    }
}

pub(crate) fn body_len(outcome: &ToolOutcome) -> usize {
    match outcome {
        ToolOutcome::Success { content, .. } => content.len(),
        ToolOutcome::Error { message, .. } => message.len(),
    }
}

pub(crate) fn clamp(outcome: &mut ToolOutcome, limit: usize) {
    let text = body(outcome);
    if text.len() > limit {
        let note = "\n[truncated: output_limit]";
        text.truncate(text.floor_char_boundary(limit.saturating_sub(note.len())));
        text.push_str(&note[..limit.min(note.len())]);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetireReason {
    Consumed,
    Evicted,
    Expired,
    Revoked,
}

impl RetireReason {
    fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::Consumed => (
                "handle already consumed (single-use)",
                "use the newer resume handle returned by the previous page, or re-run files/shell",
            ),
            Self::Evicted => (
                "evicted by newer large outputs in this run",
                "re-run files with narrower scope/start_line or re-run shell with head_lines/tail_lines/max_output_bytes",
            ),
            Self::Expired => (
                "expired after 300s TTL",
                "request a fresh files (with start_line/ranges) or re-run shell",
            ),
            Self::Revoked => (
                "revoked after policy or mode change",
                "request a fresh files or re-run shell",
            ),
        }
    }
}

pub(crate) struct Source {
    pub plan: FilesystemPlan,
    pub revoked: CancellationToken,
    expires: Instant,
    summary: String,
}

impl Source {
    pub fn new(plan: FilesystemPlan, revoked: CancellationToken) -> Self {
        let summary = summarize_source(&plan);
        Self {
            plan,
            revoked,
            expires: Instant::now() + TTL,
            summary,
        }
    }

    pub fn valid(&self) -> bool {
        self.invalid_reason().is_none()
    }

    fn invalid_reason(&self) -> Option<RetireReason> {
        if self.revoked.is_cancelled() || self.plan.cancellation().is_cancelled() {
            Some(RetireReason::Revoked)
        } else if Instant::now() >= self.expires {
            Some(RetireReason::Expired)
        } else {
            None
        }
    }
}

fn summarize_source(plan: &FilesystemPlan) -> String {
    if plan.shell().is_some() {
        return "shell".to_owned();
    }
    let ids: Vec<_> = plan.steps().iter().take(4).map(|s| s.id.as_str()).collect();
    if ids.is_empty() {
        "files".to_owned()
    } else if plan.steps().len() > 4 {
        format!("files [{}, +{}]", ids.join(", "), plan.steps().len() - 4)
    } else {
        format!("files [{}]", ids.join(", "))
    }
}

pub(crate) struct Stored {
    pub source: Source,
    pub snapshot: Arc<FilesystemSnapshot>,
}

pub(crate) struct Pages {
    entries: VecDeque<(String, Stored)>,
    salt: [u8; 16],
    retired: VecDeque<(String, RetireReason, String)>,
}

/// File version salts shared by every run of one root session.
///
/// A tag minted in an earlier turn stays valid while the file bytes are unchanged;
/// rotating the salt retires every tag of that session at once.
#[derive(Default)]
pub(crate) struct VersionSalts {
    salts: HashMap<SessionId, [u8; 16]>,
}

impl VersionSalts {
    /// Returns the salt of `root`, minting one on the session's first run.
    pub fn for_session(&mut self, root: &SessionId) -> [u8; 16] {
        *self.salts.entry(root.clone()).or_insert_with(new_salt)
    }

    /// Replaces the salt of `root`, invalidating every tag minted for it so far.
    pub fn rotate(&mut self, root: &SessionId) -> [u8; 16] {
        let salt = new_salt();
        self.salts.insert(root.clone(), salt);
        salt
    }

    /// Drops the salt once its session is gone.
    pub fn forget(&mut self, root: &SessionId) {
        self.salts.remove(root);
    }
}

fn new_salt() -> [u8; 16] {
    *uuid::Uuid::new_v4().as_bytes()
}

impl fmt::Debug for Pages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pages")
            .field("count", &self.entries.len())
            .finish_non_exhaustive()
    }
}

fn parse_resume_args(
    args: &serde_json::Value,
) -> Result<Option<(&str, Option<&str>)>, ModelFacingError> {
    let Some(value) = args.get("resume") else {
        return Ok(None);
    };
    let Some(map) = args.as_object() else {
        return Err(ModelFacingError::invalid_tool_args(
            "invalid_resume: when using 'resume', pass only resume and optional op (omit ops and workspace)",
        ));
    };
    if map.keys().any(|k| !matches!(k.as_str(), "resume" | "op")) {
        return Err(ModelFacingError::invalid_tool_args(
            "invalid_resume: when using 'resume', pass only resume and optional op (omit ops and workspace)",
        ));
    }
    let Some(key) = value.as_str().filter(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) else {
        return Err(ModelFacingError::invalid_tool_args(
            "invalid_resume: supply a 32-hex resume handle",
        ));
    };
    let op = match map.get("op") {
        None => None,
        Some(raw) => {
            let valid = raw.as_str().filter(|id| {
                (1..=32).contains(&id.len())
                    && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            });
            let Some(id) = valid else {
                return Err(ModelFacingError::invalid_tool_args(
                    "invalid_resume: op must be 1 to 32 ASCII letters, digits, or underscores",
                ));
            };
            Some(id)
        }
    };
    Ok(Some((key, op)))
}

impl Pages {
    pub fn new(salt: [u8; 16]) -> Self {
        Self {
            entries: VecDeque::new(),
            salt,
            retired: VecDeque::new(),
        }
    }

    pub fn version_salt(&self) -> [u8; 16] {
        self.salt
    }

    /// Retires every stored page and adopts a rotated session salt.
    pub fn rotate_salt(&mut self, salt: [u8; 16]) {
        while let Some((id, stored)) = self.entries.pop_front() {
            self.record_retired(id, RetireReason::Revoked, stored.source.summary);
        }
        self.salt = salt;
    }

    fn record_retired(&mut self, id: String, reason: RetireReason, summary: String) {
        while self.retired.len() >= MAX_RETIRED {
            self.retired.pop_front();
        }
        self.retired.push_back((id, reason, summary));
    }

    pub fn prune(&mut self) {
        let mut kept = VecDeque::with_capacity(self.entries.len());
        let mut expired = Vec::new();
        while let Some((id, entry)) = self.entries.pop_front() {
            if let Some(reason) = entry.source.invalid_reason() {
                expired.push((id, reason, entry.source.summary));
            } else {
                kept.push_back((id, entry));
            }
        }
        self.entries = kept;
        for (id, reason, summary) in expired {
            self.record_retired(id, reason, summary);
        }
    }

    fn unavailable_error(&self, key: &str) -> ModelFacingError {
        let (reason, recovery) = self
            .retired
            .iter()
            .rev()
            .find(|(id, _, _)| id == key)
            .map_or(
                (
                    "not found in current run (handles do not survive across finished runs or resets)",
                    "request a fresh files (use read start_line/ranges or narrower scope) or re-run shell with head_lines/tail_lines/max_output_bytes",
                ),
                |(_, reason, _)| reason.describe(),
            );
        let active: Vec<_> = self
            .entries
            .iter()
            .rev()
            .take(4)
            .map(|(id, entry)| {
                let rem = entry
                    .snapshot
                    .text
                    .len()
                    .saturating_sub(entry.snapshot.offset);
                format!("{id} ({}, {rem} B left)", entry.source.summary)
            })
            .collect();
        let active_note = if active.is_empty() {
            "none".to_owned()
        } else {
            active.join("; ")
        };
        ModelFacingError::tool_exec_failed(
            format!("resume_unavailable ({reason}): {recovery}. Active handles: {active_note}"),
            false,
        )
    }

    pub fn take(&mut self, call: &ToolCall) -> Result<Option<Stored>, ModelFacingError> {
        let ToolArguments::Valid(args) = &call.arguments else {
            return Ok(None);
        };
        let Some((key, op)) = parse_resume_args(args)? else {
            return Ok(None);
        };
        self.prune();
        let Some(index) = self.entries.iter().position(|(id, _)| id == key) else {
            return Err(self.unavailable_error(key));
        };
        if let Some(op_id) = op
            && !self.entries[index].1.snapshot.has_section(op_id)
        {
            let available: Vec<_> = self.entries[index]
                .1
                .snapshot
                .active_sections()
                .into_iter()
                .map(|(id, bytes)| format!("{id} ({bytes} B)"))
                .collect();
            let hint = if available.is_empty() {
                "this handle has no per-op sections; omit `op` to read linearly".to_owned()
            } else {
                format!("available ops: {}", available.join(", "))
            };
            return Err(ModelFacingError::invalid_tool_args(format!(
                "unknown_op: `{op_id}` has no unread output in this resume handle ({hint})"
            )));
        }
        let Some((id, mut stored)) = self.entries.remove(index) else {
            return Err(self.unavailable_error(key));
        };
        self.record_retired(id, RetireReason::Consumed, stored.source.summary.clone());
        if let Some(op_id) = op
            && let Some(focused) = stored.snapshot.focus_section(op_id)
        {
            stored.snapshot = Arc::new(focused);
        }
        Ok(Some(stored))
    }

    pub fn attach(&mut self, source: Source, snapshot: FilesystemSnapshot, text: &mut String) {
        self.prune();
        if snapshot.text.len() > MAX_TEXT || !source.valid() {
            text.push_str("\n[capture_limit: no further pages]");
            return;
        }
        while self.entries.len() >= MAX_PAGES
            || self
                .entries
                .iter()
                .map(|(_, v)| v.snapshot.text.len())
                .sum::<usize>()
                + snapshot.text.len()
                > MAX_TEXT
        {
            if let Some((old_id, old)) = self.entries.pop_front() {
                self.record_retired(old_id, RetireReason::Evicted, old.source.summary);
            }
        }
        let key = uuid::Uuid::new_v4().simple().to_string();
        let remaining = snapshot.text.len().saturating_sub(snapshot.offset);
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        let _ = write!(
            text,
            "\n[{remaining} B remaining]\n[truncated] files {{\"resume\":\"{key}\"}}"
        );
        self.entries.push_back((
            key,
            Stored {
                source,
                snapshot: Arc::new(snapshot),
            },
        ));
    }

    pub fn shell(&mut self, plan: FilesystemPlan, outcome: &mut ToolOutcome, limit: usize) {
        let text = body(outcome);
        if text.len() <= limit || limit < RESUME_FOOTER + 4 {
            return;
        }
        let target = limit - RESUME_FOOTER;
        let mut end = text.floor_char_boundary(target);
        if let Some(nl) = text[..end].rfind('\n')
            && nl >= target / 2
        {
            end = nl + 1;
        }
        let tail = text.split_off(end);
        let source = Source::new(plan, CancellationToken::new());
        self.attach(
            source,
            FilesystemSnapshot {
                text: tail.into(),
                offset: 0,
                sections: Arc::default(),
                versions: Arc::default(),
            },
            text,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vela_protocol::contracts::filesystem::{CompileFilesystem, FilesystemScope};
    use vela_protocol::{
        PolicyMode, RunId, SessionId, StepIndex, ToolCallId, ToolFilter, TraceContext,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn source() -> TestResult<Source> {
        let request = CompileFilesystem {
            call: ToolCall {
                id: ToolCallId::new("origin")?,
                name: "shell".into(),
                arguments: ToolArguments::Valid(json!({"command":"true"})),
            },
            scope: FilesystemScope {
                working_directory: "/workspace".into(),
                workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
                    "/workspace".into(),
                ),
                mode: PolicyMode::Interactive,
                filter: ToolFilter::Allow(vec!["files".into(), "shell".into()]),
                expected_revision: 1,
            },
            cancellation: CancellationToken::new(),
        };
        let trace = TraceContext::new()
            .with_run_id(RunId::new("run")?)
            .with_session_id(SessionId::new("session")?)
            .with_step_index(StepIndex::FIRST);
        Ok(Source::new(
            FilesystemPlan::captured_shell(trace, request),
            CancellationToken::new(),
        ))
    }

    fn attach(pages: &mut Pages, size: usize) -> TestResult<ToolCall> {
        let snapshot = FilesystemSnapshot {
            text: "s".repeat(size).into(),
            offset: 0,
            sections: Arc::default(),
            versions: Arc::default(),
        };
        let mut visible = String::new();
        pages.attach(source()?, snapshot, &mut visible);
        assert!(visible.len() <= RESUME_FOOTER);
        let args = visible.rsplit_once("files ").ok_or("missing footer")?.1;
        Ok(ToolCall {
            id: ToolCallId::new("page")?,
            name: "files".into(),
            arguments: ToolArguments::Valid(serde_json::from_str(args)?),
        })
    }

    fn assert_unavailable(err: Option<&ModelFacingError>, expected_part: &str) {
        assert!(
            matches!(
                err,
                Some(ModelFacingError {
                    code: vela_protocol::ModelErrorCode::ToolExecFailed,
                    message,
                    retryable: false,
                }) if message.contains("resume_unavailable") && message.contains(expected_part)
            ),
            "expected resume_unavailable containing `{expected_part}`, got {err:?}"
        );
    }

    #[test]
    fn isolation_single_use_expiry_revocation_and_cleanup() -> TestResult {
        let mut pages = Pages::new([7; 16]);
        let call = attach(&mut pages, 100)?;
        let mut mixed = call.clone();
        if let ToolArguments::Valid(args) = &mut mixed.arguments {
            args["ops"] = json!([]);
        }
        assert!(pages.take(&mixed).is_err());
        let mut other = Pages::new([7; 16]);
        assert_unavailable(other.take(&call).err().as_ref(), "not found in current run");
        let stored = pages.take(&call)?.ok_or("missing page")?;
        assert_unavailable(pages.take(&call).err().as_ref(), "already consumed");
        let request = CompileFilesystem {
            call,
            scope: stored.source.plan.scope().clone(),
            cancellation: CancellationToken::new(),
        };
        let foreign = TraceContext::new()
            .with_run_id(RunId::new("other")?)
            .with_session_id(SessionId::new("session")?)
            .with_step_index(StepIndex::FIRST);
        assert!(
            stored
                .source
                .plan
                .resume(foreign, request, stored.snapshot)
                .is_err()
        );
        let expired = attach(&mut pages, 100)?;
        pages.entries[0].1.source.expires = Instant::now();
        assert_unavailable(pages.take(&expired).err().as_ref(), "expired");
        let revoked = attach(&mut pages, 100)?;
        pages.entries[0].1.source.revoked.cancel();
        assert_unavailable(pages.take(&revoked).err().as_ref(), "revoked");
        let _ = attach(&mut pages, 100)?;
        let retained = Arc::downgrade(&pages.entries[0].1.snapshot);
        drop(pages);
        assert!(retained.upgrade().is_none());
        Ok(())
    }

    #[test]
    fn oldest_pages_evicted_by_count_and_bytes() -> TestResult {
        let mut pages = Pages::new([7; 16]);
        let first = attach(&mut pages, 1)?;
        for _ in 0..MAX_PAGES {
            attach(&mut pages, 1)?;
        }
        assert_unavailable(pages.take(&first).err().as_ref(), "evicted");
        assert_eq!(pages.entries.len(), MAX_PAGES);
        let before = attach(&mut pages, MAX_TEXT / 2 + 1)?;
        let after = attach(&mut pages, MAX_TEXT / 2)?;
        assert_unavailable(pages.take(&before).err().as_ref(), "evicted");
        assert!(pages.take(&after)?.is_some());
        Ok(())
    }

    #[test]
    fn step_allocation_and_utf8_clamp_bound_errors_and_successes() {
        assert_eq!(slot_limit(10, 11, 2), 0);
        assert_eq!(slot_limit(1024, 64, 2), 832);
        for calls in 1..=512 {
            let limit = slot_limit(u64::MAX, 0, calls);
            assert!(limit * calls <= STEP_BYTES && limit <= MAX_SLOT_BYTES);
        }
        let mut result: ToolOutcome =
            ModelFacingError::tool_exec_failed("文".repeat(512), true).into();
        clamp(&mut result, 128);
        let text = body(&mut result);
        assert!(text.len() <= 128 && text.contains("output_limit"));
    }

    #[test]
    fn shell_paging_splits_on_line_boundary_and_reports_remaining_bytes() -> TestResult {
        let mut pages = Pages::new([7; 16]);
        let plan = source()?.plan;
        let line = format!("{}\n", "x".repeat(80));
        let mut outcome = ToolOutcome::Success {
            content: line.repeat(20),
            metadata: None,
            report: None,
        };
        pages.shell(plan, &mut outcome, 512);
        let text = body(&mut outcome);
        assert!(text.len() <= 512, "text exceeded limit: {}", text.len());
        assert!(text.contains("B remaining]\n[truncated] files"), "{text}");
        let prefix = text.split("\n\n[").next().ok_or("missing prefix")?;
        assert!(
            prefix.lines().all(|l| l.len() == 80),
            "cut mid-line: {prefix:?}"
        );
        Ok(())
    }

    #[test]
    fn version_salts_are_shared_per_session_and_rotate_on_demand() -> TestResult {
        let mut salts = VersionSalts::default();
        let root = SessionId::new("session")?;
        let other = SessionId::new("other")?;
        let first = salts.for_session(&root);
        assert_eq!(salts.for_session(&root), first);
        assert_ne!(salts.for_session(&other), first);
        let rotated = salts.rotate(&root);
        assert_ne!(rotated, first);
        assert_eq!(salts.for_session(&root), rotated);
        salts.forget(&root);
        assert_ne!(salts.for_session(&root), rotated);
        Ok(())
    }

    #[test]
    fn rotating_the_salt_retires_stored_pages() -> TestResult {
        let mut pages = Pages::new([7; 16]);
        let call = attach(&mut pages, 100)?;
        pages.rotate_salt([9; 16]);
        assert_eq!(pages.version_salt(), [9; 16]);
        assert_unavailable(
            pages.take(&call).err().as_ref(),
            "revoked after policy or mode change",
        );
        Ok(())
    }
}
