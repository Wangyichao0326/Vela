//! Built-in tool descriptors registered in `ToolRegistry` for `Context` and `Policy`
//! whose execution runs through `FilesystemPlan`, `OrchestratorBuiltin`, or `Internal` channels.

use serde_json::json;
use vela_protocol::contracts::tool::{READ_SKILL_PAGE, ToolDescriptorSummary, ToolExecutionMode};
use vela_protocol::{JsonSchema, ToolExposure, ToolRiskLevel, ToolSchema};

/// Returns all built-in non-Mode-A tool descriptors owned by `Tool`.
pub(crate) fn registrations() -> Vec<ToolDescriptorSummary> {
    let mut items = Vec::new();
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        items.push(ToolDescriptorSummary {
            registration_id: 0,
            schema: filesystem_schema(),
            risk_level: ToolRiskLevel::ReadOnly,
            exposure: ToolExposure::Core,
            mode: ToolExecutionMode::FilesystemPlan,
            main_session_only: false,
        });
        items.push(ToolDescriptorSummary {
            registration_id: 0,
            schema: edit_schema(),
            risk_level: ToolRiskLevel::Mutating,
            exposure: ToolExposure::Core,
            mode: ToolExecutionMode::FilesystemPlan,
            main_session_only: true,
        });
    }
    items.push(ToolDescriptorSummary {
        registration_id: 0,
        schema: ToolSchema {
            name: vela_protocol::contracts::tool::INVOKE_TOOL.into(),
            description: "Invoke one discovered extension by its exact name. Supply an arguments object matching its current schema. Built-ins are called directly.".into(),
            parameters_schema: JsonSchema::new(json!({
                "type":"object", "additionalProperties":false,
                "required":["name","arguments"],
                "properties":{"name":{"type":"string","minLength":1},"arguments":{"type":"object"}}
            })),
        },
        risk_level: ToolRiskLevel::Mutating,
        exposure: ToolExposure::Core,
        mode: ToolExecutionMode::OrchestratorBuiltin,
        main_session_only: false,
    });
    items.push(ToolDescriptorSummary {
        registration_id: 0,
        schema: delegate_task_schema(),
        risk_level: ToolRiskLevel::ReadOnly,
        exposure: ToolExposure::Core,
        mode: ToolExecutionMode::OrchestratorBuiltin,
        main_session_only: true,
    });
    items.push(ToolDescriptorSummary {
        registration_id: 0,
        schema: discover_skills_schema(),
        risk_level: ToolRiskLevel::ReadOnly,
        exposure: ToolExposure::Core,
        mode: ToolExecutionMode::OrchestratorBuiltin,
        main_session_only: false,
    });
    items.push(ToolDescriptorSummary {
        registration_id: 0,
        schema: activate_skill_schema(),
        risk_level: ToolRiskLevel::ReadOnly,
        exposure: ToolExposure::Core,
        mode: ToolExecutionMode::OrchestratorBuiltin,
        main_session_only: false,
    });
    items.push(ToolDescriptorSummary {
        registration_id: 0,
        schema: read_skill_page_schema(),
        risk_level: ToolRiskLevel::ReadOnly,
        exposure: ToolExposure::InternalOnly,
        mode: ToolExecutionMode::Internal,
        main_session_only: false,
    });
    items
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn edit_schema() -> ToolSchema {
    let positive = json!({"type":"integer","minimum":1});
    let workspace = json!({"type":"string","pattern":"^[a-zA-Z0-9_]{1,32}$"});
    let part = json!({"type":"object","additionalProperties":false,"required":["new_text"],"properties":{
        "old_text":{"type":"string","minLength":1},"new_text":{"type":"string"},
        "start_line":positive,"end_line":positive,"occurrence":positive,"ignore_trailing_whitespace":{"type":"boolean"}
    }});
    ToolSchema {
        name: "edit".into(),
        description: concat!(
            "Edit relative UTF-8 workspace files. Set workspace on an operation to use a previously approved named root. Use content alone to create with missing parents; that form needs a new path and never overwrites. Existing files ALWAYS require version, the [version=...] tag returned by files read and search matches in this run. ",
            "Choose content, start_line/end_line + new_text, unique old_text + new_text (optional occurrence), or edits for a sequence applied in order. Add line and Unicode column (default 1) for exact original anchors. ",
            "Repeat paths only for non-overlapping anchors with the same version. Indices start at 1. Empty new_text removes the matched text. Empty content leaves a zero-byte file and does not delete it. Max 64 KiB JSON. ",
            "All ops are checked before writing. Files commit separately in first-use order. ",
            "Returns a bounded diff preview for committed files. The id label is optional and generated when omitted. After interruption inspect affected files and rebuild remaining ops. Never replay the batch."
        ).into(),
        parameters_schema: JsonSchema::new(json!({
            "type":"object","additionalProperties":false,"required":["ops"],
            "properties":{"ops":{"type":"array","minItems":1,"maxItems":16,"items":{
                "type":"object","additionalProperties":false,
                "required":["path"],
                "properties":{
                    "id":{"type":"string","pattern":"^[a-zA-Z0-9_]{1,32}$"},
                    "workspace":workspace,
                    "path":{"type":"string","minLength":1,"maxLength":4096},
                    "version":{"type":"string","pattern":"^[a-f0-9]{32}$"},
                    "content":{"type":"string"},
                    "edits":{"type":"array","minItems":1,"maxItems":64,"items":part},
                    "occurrence":positive,"ignore_trailing_whitespace":{"type":"boolean"},
                    "start_line":positive,"end_line":positive,
                    "line":{"type":"integer","minimum":1},
                    "column":{"type":"integer","minimum":1,"default":1},
                    "old_text":{"type":"string","minLength":1},
                    "new_text":{"type":"string"}
                }
            }}}
        })),
    }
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
            "Set workspace on an operation to use a previously approved named root. ",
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
        name: "delegate_task".to_owned(),
        description: concat!(
            "Delegate a self-contained research or investigation task to a single-level sub-agent ",
            "(file editing and nested delegation are disabled, shell use must stay read-only, and it has no prior conversation history). ",
            "Use for broad multi-file exploration or parallel independent lookups; provide target paths, constraints, ",
            "and expected output format."
        )
        .to_owned(),
        parameters_schema: JsonSchema::new(json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "Self-contained read-only research instruction including target paths, scope/constraints, and expected summary format."
                }
            },
            "required": ["task"],
            "additionalProperties": false
        })),
    }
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
