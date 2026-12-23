//! Single on-disk step format. Keep calls and outcomes adjacent, without
//! duplicating identifiers, argument arrays or the assistant role.
use super::{
    ContentPart, ConversationMessage, ProviderReplay, StepRecord, StepStatus, WebCitation,
    WebSearchCall,
};
use crate::{
    CommitState, FilesystemReport, FilesystemStats, FilesystemStatus, ModelErrorCode, RunId,
    StepIndex, TokenUsage, ToolArguments, ToolCall, ToolOutcome, ToolResult,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredStep<'a> {
    run_id: Cow<'a, RunId>,
    step_index: StepIndex,
    status: StepStatus,
    usage: TokenUsage,
    parts: Cow<'a, [ContentPart]>,
    #[serde(default, skip_serializing_if = "is_empty")]
    web_searches: Cow<'a, [WebSearchCall]>,
    #[serde(default, skip_serializing_if = "is_empty")]
    citations: Cow<'a, [WebCitation]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_replay: Option<Cow<'a, ProviderReplay>>,
    executions: Vec<Execution<'a>>,
}

fn is_empty<T>(items: &[T]) -> bool {
    items.is_empty()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Execution<'a> {
    call: Cow<'a, ToolCall>,
    outcome: Cow<'a, ToolOutcome>,
}

impl Serialize for StepRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate_pairing().map_err(serde::ser::Error::custom)?;
        let assistant = &self.assistant_message;
        StoredStep {
            run_id: Cow::Borrowed(&self.run_id),
            step_index: self.step_index,
            status: self.status,
            usage: self.usage,
            parts: Cow::Borrowed(&assistant.parts),
            web_searches: Cow::Borrowed(&assistant.web_searches),
            citations: Cow::Borrowed(&assistant.citations),
            provider_replay: assistant.provider_replay.as_deref().map(Cow::Borrowed),
            executions: assistant
                .tool_calls
                .iter()
                .zip(&self.tool_results)
                .map(|(call, result)| Execution {
                    call: Cow::Borrowed(call),
                    outcome: Cow::Borrowed(&result.outcome),
                })
                .collect(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StepRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = StoredStep::deserialize(deserializer)?;
        let (calls, tool_results) = stored
            .executions
            .into_iter()
            .map(|execution| {
                let call = execution.call.into_owned();
                let result = ToolResult {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    outcome: execution.outcome.into_owned(),
                };
                (call, result)
            })
            .unzip();
        let mut assistant_message =
            ConversationMessage::assistant(stored.parts.into_owned(), calls);
        assistant_message.web_searches = stored.web_searches.into_owned();
        assistant_message.citations = stored.citations.into_owned();
        assistant_message.provider_replay =
            stored.provider_replay.map(|v| Box::new(v.into_owned()));
        let step = Self {
            run_id: stored.run_id.into_owned(),
            step_index: stored.step_index,
            status: stored.status,
            usage: stored.usage,
            assistant_message,
            tool_results,
        };
        step.validate_pairing().map_err(serde::de::Error::custom)?;
        Ok(step)
    }
}

pub(super) fn valid_execution(call: &ToolCall, outcome: &ToolOutcome, status: StepStatus) -> bool {
    let report = outcome.report().map(AsRef::as_ref);
    if matches!(
        outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolPending,
            ..
        }
    ) {
        return status == StepStatus::InProgress && report.is_none();
    }
    if !matches!(call.name.as_str(), "edit" | "files") {
        return report.is_none();
    }
    let error = matches!(outcome, ToolOutcome::Error { .. });
    let Some(report) = report else {
        return false;
    };
    if matches!(report, FilesystemReport::Failed) {
        return error;
    }
    if matches!(report, FilesystemReport::Unknown) {
        return error && call.name == "edit";
    }
    if matches!(report, FilesystemReport::WorkspaceAdded) {
        return call.name == "files"
            && !error
            && matches!(
                &call.arguments,
                ToolArguments::Valid(args)
                    if args.get("ops").is_none() && args.get("workspace").is_some_and(serde_json::Value::is_object)
            );
    }
    let ToolArguments::Valid(args) = &call.arguments else {
        return false;
    };
    if matches!(report, FilesystemReport::Resume { .. }) {
        return call.name == "files" && !error && args["resume"].is_string();
    }
    let Some(requests) = args["ops"]
        .as_array()
        .filter(|a| (1..=16).contains(&a.len()))
    else {
        return false;
    };
    match report {
        FilesystemReport::Operations { ops } if call.name == "files" => {
            valid_filesystem(ops, requests, error)
        }
        FilesystemReport::Edit {
            ops,
            files,
            failed_at,
        } if call.name == "edit" => valid_edit(ops, files, *failed_at, requests, error),
        _ => false,
    }
}

// Windows plans normalize separators in reports. The stored call keeps the model's spelling.
fn report_path_matches(requested: &str, reported: &str) -> bool {
    requested == reported
        || (cfg!(windows) && requested.contains('\\') && requested.replace('\\', "/") == reported)
}

fn valid_filesystem(
    ops: &[crate::FilesystemResult],
    requests: &[crate::JsonValue],
    error: bool,
) -> bool {
    ops.len() == requests.len()
        && error
            == ops.iter().all(|op| {
                !matches!(
                    op.status,
                    FilesystemStatus::Ok | FilesystemStatus::Incomplete
                )
            })
        && ops
            .iter()
            .zip(requests)
            .enumerate()
            .all(|(index, (op, request))| {
                let kind = match op.stats {
                    FilesystemStats::Read { .. } => "read",
                    FilesystemStats::List { .. } => "list",
                    FilesystemStats::Search { .. } => "search",
                    FilesystemStats::Context { search, .. } => {
                        return search < index
                            && request["op"] == "context"
                            && op.path.is_none()
                            && request["from"] == requests[search]["id"]
                            && matches!(ops[search].stats, FilesystemStats::Search { .. });
                    }
                };
                request["op"] == kind
                    && op.path.as_deref().is_some_and(|path| {
                        report_path_matches(request["path"].as_str().unwrap_or("."), path)
                    })
            })
}

fn valid_edit(
    ops: &[crate::EditResult],
    files: &[crate::FileChange],
    failed_at: Option<usize>,
    requests: &[crate::JsonValue],
    error: bool,
) -> bool {
    ops.len() == requests.len()
        && error == failed_at.is_some()
        && failed_at.is_none_or(|i| {
            ops.get(i)
                .is_some_and(|op| op.status != CommitState::Committed)
        })
        && ops.iter().zip(requests).all(|(op, request)| {
            let kind = if request["content"].is_string() {
                if request["version"].is_string() {
                    crate::EditKind::Overwrite
                } else {
                    crate::EditKind::Create
                }
            } else if request["line"].is_number() {
                crate::EditKind::Anchor
            } else {
                crate::EditKind::Sequence
            };
            request["path"]
                .as_str()
                .is_some_and(|path| report_path_matches(path, &op.path))
                && op.op == kind
                && (error || op.status == CommitState::Committed)
                && ops
                    .iter()
                    .all(|other| other.path != op.path || other.status == op.status)
        })
        && files
            .iter()
            .map(|file| file.first_op)
            .eq(ops.iter().enumerate().filter_map(|(i, op)| {
                (op.status == CommitState::Committed
                    && !ops[..i].iter().any(|prev| prev.path == op.path))
                .then_some(i)
            }))
        && files
            .iter()
            .all(|file| file.diff.as_ref().is_none_or(|d| d.len() <= 32768))
        && files
            .iter()
            .filter_map(|f| f.diff.as_ref())
            .map(String::len)
            .sum::<usize>()
            <= 65536
}
