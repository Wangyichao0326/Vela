//! Built-in tool descriptors registered in `ToolRegistry` for `Context` and `Policy`
//! whose execution runs through `FilesystemPlan`, `OrchestratorBuiltin`, or `Internal` channels.

use serde_json::json;
use vela_protocol::contracts::tool::{READ_SKILL_PAGE, ToolDescriptorSummary, ToolExecutionMode};
use vela_protocol::{JsonSchema, ToolExposure, ToolRiskLevel, ToolSchema};

fn core_descriptor(
    schema: ToolSchema,
    risk_level: ToolRiskLevel,
    mode: ToolExecutionMode,
    main_session_only: bool,
) -> ToolDescriptorSummary {
    ToolDescriptorSummary {
        registration_id: 0,
        schema,
        risk_level,
        exposure: ToolExposure::Core,
        mode,
        main_session_only,
    }
}

/// Returns all built-in non-Mode-A tool descriptors owned by `Tool`.
pub(crate) fn registrations() -> Vec<ToolDescriptorSummary> {
    let mut items = Vec::new();
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        items.push(core_descriptor(
            filesystem_schema(),
            ToolRiskLevel::ReadOnly,
            ToolExecutionMode::FilesystemPlan,
            false,
        ));
        items.push(core_descriptor(
            edit_schema(),
            ToolRiskLevel::Mutating,
            ToolExecutionMode::FilesystemPlan,
            true,
        ));
    }
    let invoke_schema = ToolSchema {
        name: vela_protocol::contracts::tool::INVOKE_TOOL.into(),
        description: "Invoke one discovered extension by its exact name. Supply an arguments object matching its current schema. Built-ins are called directly.".into(),
        parameters_schema: JsonSchema::new(json!({
            "type":"object", "additionalProperties":false,
            "required":["name","arguments"],
            "properties":{"name":{"type":"string","minLength":1},"arguments":{"type":"object"}}
        })),
    };
    items.extend([
        core_descriptor(
            invoke_schema,
            ToolRiskLevel::Mutating,
            ToolExecutionMode::OrchestratorBuiltin,
            false,
        ),
        core_descriptor(
            delegate_task_schema(),
            ToolRiskLevel::ReadOnly,
            ToolExecutionMode::OrchestratorBuiltin,
            true,
        ),
        core_descriptor(
            worker_schema(),
            ToolRiskLevel::Mutating,
            ToolExecutionMode::OrchestratorBuiltin,
            true,
        ),
        core_descriptor(
            discover_skills_schema(),
            ToolRiskLevel::ReadOnly,
            ToolExecutionMode::OrchestratorBuiltin,
            false,
        ),
        core_descriptor(
            activate_skill_schema(),
            ToolRiskLevel::ReadOnly,
            ToolExecutionMode::OrchestratorBuiltin,
            false,
        ),
        ToolDescriptorSummary {
            registration_id: 0,
            schema: read_skill_page_schema(),
            risk_level: ToolRiskLevel::ReadOnly,
            exposure: ToolExposure::InternalOnly,
            mode: ToolExecutionMode::Internal,
            main_session_only: false,
        },
    ]);
    items
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn edit_schema() -> ToolSchema {
    ToolSchema {
        name: "edit".into(),
        description: concat!(
            "Edit relative UTF-8 workspace files. Omit workspace for the default root; set op.workspace to a named root label added through the files workspace operation. Use content alone to create with missing parents; that form needs a new path and never overwrites. Existing files ALWAYS require version, the [version=...] tag returned by files read, search matches, or a committed edit. Valid tags can be reused across turns of the same session. On stale_version, re-read the affected file and revise the edit. ",
            "Each op chooses exactly one of: content (full overwrite), edits (ordered list of patches or line ranges), old_text + new_text (exact substring replacement; partial-line matches leave surrounding text in place, so include full lines when replacing whole lines; optional occurrence or exact line/column anchor), or start_line/end_line + new_text (line range replacement). ",
            "Repeat paths only for non-overlapping anchors with the same version. Indices start at 1. Empty new_text removes the matched text. Empty content leaves a zero-byte file and does not delete it. Max 64 KiB JSON. ",
            "All ops are checked before writing. Files commit separately in first-use order. ",
            "Returns a bounded diff preview and the new [version=...] of each committed file, so the next edit can chain without a re-read. The id label is optional and generated when omitted. After interruption inspect affected files and rebuild remaining ops. Never replay the batch."
        ).into(),
        parameters_schema: JsonSchema::new(edit_parameters()),
    }
}

/// `edit` carries no plan-level `workspace` operation: named roots come from `files`.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn edit_parameters() -> serde_json::Value {
    json!({
        "type":"object",
        "additionalProperties":false,
        "required":["ops"],
        "properties":{
            "ops":{"type":"array","minItems":1,"maxItems":16,"items":{"oneOf":edit_op_modes()}}
        }
    })
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const EDIT_MODE_FIELDS: &[&str] = &[
    "content",
    "edits",
    "old_text",
    "new_text",
    "start_line",
    "end_line",
    "line",
    "column",
    "occurrence",
    "ignore_trailing_whitespace",
];

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn edit_op_modes() -> Vec<serde_json::Value> {
    let positive = json!({"type":"integer","minimum":1});
    let part = edit_part_schema();
    let base = json!({
        "id":{"type":"string","pattern":"^[a-zA-Z0-9_]{1,32}$"},
        "workspace":{"type":"string","pattern":"^[a-zA-Z0-9_]{1,32}$"},
        "path":{"type":"string","minLength":1,"maxLength":4096},
        "version":{"type":"string","pattern":"^[a-f0-9]{32}$"}
    });
    let props = base.as_object().cloned().unwrap_or_default();
    [
        (
            json!({"content":{"type":"string"}}),
            &["content"][..],
            &["content"][..],
        ),
        (
            json!({"edits":{"type":"array","minItems":1,"maxItems":64,"items":part}}),
            &["edits"][..],
            &["edits"][..],
        ),
        (
            json!({
                "old_text":{"type":"string","minLength":1},"new_text":{"type":"string"},
                "occurrence":positive,"ignore_trailing_whitespace":{"type":"boolean"},
                "line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1,"default":1}
            }),
            &["old_text", "new_text"][..],
            &[
                "old_text",
                "new_text",
                "occurrence",
                "ignore_trailing_whitespace",
                "line",
                "column",
            ][..],
        ),
        (
            json!({"start_line":positive,"end_line":positive,"new_text":{"type":"string"}}),
            &["start_line", "new_text"][..],
            &["start_line", "end_line", "new_text"][..],
        ),
    ]
    .into_iter()
    .map(|(extra, mode, allowed)| {
        let mut properties = props.clone();
        for (key, value) in extra.as_object().into_iter().flat_map(|m| m.iter()) {
            properties.insert(key.clone(), value.clone());
        }
        let not_required: Vec<serde_json::Value> = EDIT_MODE_FIELDS
            .iter()
            .filter(|field| !allowed.contains(field))
            .map(|field| json!({"required":[field]}))
            .collect();
        let mut required = vec!["path"];
        required.extend(mode);
        json!({
            "type":"object",
            "additionalProperties":false,
            "properties":properties,
            "required":required,
            "not":{"anyOf":not_required}
        })
    })
    .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn edit_part_schema() -> serde_json::Value {
    let positive = json!({"type":"integer","minimum":1});
    json!({
        "type":"object","additionalProperties":false,"required":["new_text"],
        "properties":{
            "old_text":{"type":"string","minLength":1},"new_text":{"type":"string"},
            "start_line":positive,"end_line":positive,"occurrence":positive,"ignore_trailing_whitespace":{"type":"boolean"}
        },
        "oneOf":[
            {"required":["old_text"],"not":{"anyOf":[{"required":["start_line"]},{"required":["end_line"]}]}},
            {"required":["start_line"],"not":{"anyOf":[{"required":["old_text"]},{"required":["occurrence"]},{"required":["ignore_trailing_whitespace"]}]}}
        ]
    })
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn filesystem_schema() -> ToolSchema {
    let label = json!({"type":"string","pattern":"^[a-zA-Z0-9_]{1,32}$"});
    let path = json!({"type":"string","minLength":1,"maxLength":4096});
    let variant = |name: &str, fields: serde_json::Value| {
        let mut properties =
            json!({"op":{"type":"string","enum":[name]},"id":label,"workspace":label});
        if let Some(fields) = fields.as_object() {
            for (key, value) in fields {
                properties[key] = value.clone();
            }
        }
        let required = match name {
            "read" => vec!["op", "id", "path"],
            "context" => vec!["op", "id", "from"],
            _ => vec!["op", "id"],
        };
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    };
    let positive = json!({"type":"integer","minimum":1});
    let flag = json!({"type":"boolean"});
    let context = json!({"type":"integer","minimum":0,"maximum":100});
    let list = variant(
        "list",
        json!({"path":path,"max_depth":{"type":"integer","minimum":1,"maximum":48},"include_ignored":flag,"subtree_counts":flag}),
    );
    let search = variant(
        "search",
        json!({"path":path,"query":path,"glob":path,"regex":flag,"case_sensitive":flag,"multiline":flag,"include_ignored":flag,"output":{"type":"string","enum":["files","matches","count"]},"max_matches":positive,"context_before":context,"context_after":context}),
    );
    let read = variant(
        "read",
        json!({"path":path,"start_line":positive,"end_line":positive,"tail_lines":positive,"max_lines":positive,"max_bytes":positive,
        "ranges":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"array","minItems":2,"maxItems":2,"items":positive}}}),
    );
    let context_op = variant(
        "context",
        json!({"from":label,"context":{"type":"integer","minimum":0,"maximum":20}}),
    );
    ToolSchema {
        name: "files".into(),
        description: concat!(
            "Default tool for workspace file inspection. Use it instead of shell commands such as ls, find, grep, rg, cat, head, tail, sed, or awk to list directories, find files, search text, and read files. ",
            "Read-only access. Batch up to 16 ops. Use exact-case paths relative to the working ",
            "directory (default for list and search). Policy checks each path. ",
            "Omit workspace on an operation to use the default root (label \"workspace\"); set workspace on an operation to a named root label added via workspace={action:\"add\",id,...}. ",
            "To list Markdown files, use search with glob=\"*.md\" and omit query. ",
            "glob filters paths. query searches contents (literal smart case by default, ",
            "optional regex or multiline). With query, output=files lists only files containing ",
            "a match. matches (default with query) and count require query. ",
            "context_before/context_after require output=matches. ",
            "context reads around hits from an earlier search id. ",
            "read takes the whole file, start_line/end_line, tail_lines or inclusive 1-based ",
            "ranges. Combine ranges for one file in one read, e.g. [[1,3],[9,9]] (64 per batch). ",
            "max_bytes includes version headers and line labels. The [version=...] header on a ",
            "read or search match is the version edit needs. On capture_limit follow the ",
            "suggested start_line or retry the read alone with the suggested max_bytes. ",
            "Narrow incomplete scans. Use each returned resume handle once within this run. ",
            "To jump to one op pass {\"resume\":\"<handle>\",\"op\":\"<id>\"}. ",
            "Shell pages show captured output only and never run commands. To add another named workspace root, use workspace={action:\"add\",id,path,description}; path must be an existing directory, must not overlap an existing root, and requires approval in Interactive and WorkspaceAuto modes."
        )
        .into(),
        parameters_schema: JsonSchema::new(json!({"type":"object","properties":{"workspace":{"type":"object","additionalProperties":false,"required":["action","id","path"],"properties":{"action":{"const":"add"},"id":label,"path":path,"description":{"type":"string","maxLength":512}}},"ops":{
            "type":"array","minItems":1,"maxItems":16,"items":{"oneOf":[list,search,read,context_op]}
        },"resume":{"type":"string","pattern":"^[a-f0-9]{32}$"},"op":label},
        "oneOf":[
            {"required":["ops"],"not":{"anyOf":[{"required":["resume"]},{"required":["op"]},{"required":["workspace"]}]}},
            {"required":["workspace"],"not":{"anyOf":[{"required":["ops"]},{"required":["resume"]},{"required":["op"]}]}},
            {"required":["resume"],"not":{"required":["ops"]}}
        ],"additionalProperties":false})),
    }
}

fn delegate_task_schema() -> ToolSchema {
    ToolSchema {
        name: vela_protocol::contracts::tool::DELEGATE_TASK.to_owned(),
        description: concat!(
            "Delegate a self-contained research or investigation task to a single-level sub-agent ",
            "(file editing and nested delegation are disabled, shell use must stay read-only, and it has no prior conversation history). ",
            "Use for broad multi-file exploration or parallel independent lookups; provide target paths, constraints, ",
            "and expected output format."
        )
        .to_owned(),
        parameters_schema: delegate_task_parameters(
            "Self-contained read-only research instruction including target paths, scope/constraints, and expected summary format.",
            false,
        ),
    }
}

fn worker_schema() -> ToolSchema {
    ToolSchema {
        name: vela_protocol::contracts::tool::WORKER_TOOL.to_owned(),
        description: concat!(
            "Default delegation tool in hybrid mode (Manager -> Worker). ",
            "Assign a self-contained task to a Worker sub-session: use mode=\"write\" directly when scope is clear ",
            "so the same worker reads, edits, and verifies without redundant re-reads; ",
            "use mode=\"read_only\" (default) for parallel independent surveys. ",
            "A successful result contains the exact agent_id in [agent_id=...] for later reuse. ",
            "Omit resume to create a new worker (`null` and placeholder strings such as `none` are also treated as omitted); to continue one, pass only the exact agent_id from a prior worker result in this conversation (never invent or guess an agent_id). ",
            "Unknown or foreign agent_ids fail and no worker is started. ",
            "mode defaults to read_only on every call including resume, so set mode=\"write\" on every call that needs changes. Nested delegation is disabled."
        )
        .to_owned(),
        parameters_schema: worker_parameters(),
    }
}

fn worker_parameters() -> JsonSchema {
    JsonSchema::new(json!({
        "type": "object",
        "properties": {
            "task": {
                "type": "string",
                "description": "Self-contained brief: objective, exact target paths/scope, constraints, expected evidence (for read_only), or verification command(s) and required 4-item report (for write). When resuming, reference the earlier context directly instead of repeating files."
            },
            "mode": {
                "type": "string",
                "enum": ["read_only", "write"],
                "description": "Optional (omit for read_only). Defaults to read_only on every call, including resume. Only write permits edits and mcp__ tools within policy. Read-only calls (fresh or resumed) run in parallel with each other; mode=\"write\" calls run serially."
            },
            "resume": {
                "type": ["string", "null"],
                "minLength": 1,
                "description": "Optional. Omit (or pass null / placeholder values such as none or initial) to create a new worker. To continue, pass ONLY the exact non-whitespace-padded agent_id returned in [agent_id=...] of a prior worker result in this conversation. Unknown or foreign IDs fail and start no worker. Permissions come from this call's mode."
            },
            "thinking_effort": {
                "type": "string",
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                "description": "Optional reasoning effort on both create and resume (omit for provider default). Explicit values: off, minimal, low, medium, high, xhigh, max. Clamped if the worker model supports a narrower set."
            }
        },
        "required": ["task"],
        "additionalProperties": false
    }))
}

fn delegate_task_parameters(task_description: &str, dynamic_effort: bool) -> JsonSchema {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "task".to_owned(),
        json!({
            "type": "string",
            "description": task_description
        }),
    );
    if dynamic_effort {
        properties.insert(
            "thinking_effort".to_owned(),
            json!({
                "type": "string",
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                "description": "Optional reasoning effort for this delegated call (use off/low for quick scans or trivial edits, medium/high for harder reasoning, or omit for auto/default). Automatically clamped if the target model supports a narrower set."
            }),
        );
    }
    JsonSchema::new(json!({
        "type": "object",
        "properties": properties,
        "required": ["task"],
        "additionalProperties": false
    }))
}

fn discover_skills_schema() -> ToolSchema {
    ToolSchema {
        name: "discover_skills".into(),
        description: "Search all available skill names and descriptions. Use next_offset to page through matches.".into(),
        parameters_schema: JsonSchema::new(json!({
            "type":"object",
            "properties":{"query":{"type":"string","maxLength":128},"offset":{"type":"integer","minimum":0}},
            "additionalProperties":false
        })),
    }
}

fn activate_skill_schema() -> ToolSchema {
    ToolSchema {
        name: "activate_skill".into(),
        description: "Activate one skill by exact name for this run. Instructions are attached automatically.".into(),
        parameters_schema: JsonSchema::new(json!({
            "type":"object",
            "properties":{"name":{"type":"string","minLength":1,"maxLength":64}},
            "required":["name"],
            "additionalProperties":false
        })),
    }
}

fn read_skill_page_schema() -> ToolSchema {
    ToolSchema {
        name: READ_SKILL_PAGE.into(),
        description: "Internal skill page reader for policy evaluation.".into(),
        parameters_schema: JsonSchema::new(json!({
            "type":"object",
            "properties":{"path":{"type":"string"},"start_line":{"type":"integer","minimum":1}},
            "required":["path"],
            "additionalProperties":false
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit_validator() -> Result<jsonschema::Validator, Box<dyn std::error::Error>> {
        Ok(jsonschema::validator_for(
            edit_schema().parameters_schema.as_value(),
        )?)
    }

    #[test]
    fn edit_schema_enforces_one_mutually_exclusive_mode_per_op()
    -> Result<(), Box<dyn std::error::Error>> {
        let validator = edit_validator()?;
        for valid in [
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","content":"x"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","old_text":"a","new_text":"b"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","old_text":"a","new_text":"b","line":3,"column":1}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","start_line":1,"end_line":3,"new_text":"b"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","edits":[{"old_text":"a","new_text":"b"}]}]}),
            serde_json::json!({"ops":[{"path":"a.rs","content":"x"}]}),
        ] {
            assert!(validator.is_valid(&valid), "expected valid: {valid}");
        }
        for invalid in [
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","old_text":"x"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","old_text":"x","start_line":1,"new_text":"b"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","content":"x","old_text":"a","new_text":"b"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","start_line":1,"new_text":"b","occurrence":2}]}),
        ] {
            assert!(!validator.is_valid(&invalid), "expected invalid: {invalid}");
        }
        Ok(())
    }

    #[test]
    fn edit_schema_requires_a_path_and_rejects_unknown_or_plan_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let validator = edit_validator()?;
        for invalid in [
            serde_json::json!({"ops":[{"content":"x"}]}),
            serde_json::json!({"ops":[{"path":"a.rs","version":"0123456789abcdef0123456789abcdef","content":"x","bogus":1}]}),
            serde_json::json!({"ops":[{"path":"a.rs","content":"x"}],"workspace":{"action":"add","id":"w","path":"/tmp/w"}}),
            serde_json::json!({"ops":[{"path":"a.rs","content":"x","edits":[{"new_text":"y"}]}]}),
        ] {
            assert!(!validator.is_valid(&invalid), "expected invalid: {invalid}");
        }
        Ok(())
    }

    #[test]
    fn worker_schema_supports_mode_resume_and_dynamic_effort()
    -> Result<(), Box<dyn std::error::Error>> {
        let task_only = serde_json::json!({"task": "scan"});
        let with_effort = serde_json::json!({"task": "scan", "thinking_effort": "low"});
        let with_resume = serde_json::json!({
            "task": "apply patch",
            "mode": "write",
            "resume": "child-1",
            "thinking_effort": "high"
        });
        let resume_no_effort = serde_json::json!({"task": "review", "resume": "child-1"});
        let create_explicit_effort = serde_json::json!({"task": "scan", "thinking_effort": "off"});
        let standard =
            jsonschema::validator_for(delegate_task_schema().parameters_schema.as_value())?;
        assert!(standard.is_valid(&task_only));
        assert!(!standard.is_valid(&with_effort));
        let worker = jsonschema::validator_for(worker_schema().parameters_schema.as_value())?;
        assert!(worker.is_valid(&task_only));
        assert!(worker.is_valid(&with_effort));
        assert!(worker.is_valid(&create_explicit_effort));
        assert!(worker.is_valid(&with_resume));
        assert!(worker.is_valid(&resume_no_effort));
        for placeholder_resume in [
            serde_json::json!(null),
            serde_json::json!("none"),
            serde_json::json!(" Initial "),
            serde_json::json!("null"),
        ] {
            let call = serde_json::json!({"task": "scan", "resume": placeholder_resume});
            assert!(worker.is_valid(&call), "expected valid: {call}");
        }
        for invalid in [
            serde_json::json!({"task": "x", "mode": "invalid"}),
            serde_json::json!({"task": "x", "resume": ""}),
            serde_json::json!({"task": "x", "mode": null}),
            serde_json::json!({"task": "x", "thinking_effort": null}),
            serde_json::json!({"task": "x", "action": "create"}),
        ] {
            assert!(!worker.is_valid(&invalid), "expected invalid: {invalid}");
        }
        Ok(())
    }
}
