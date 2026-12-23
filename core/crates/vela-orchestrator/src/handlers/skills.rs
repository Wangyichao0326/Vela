//! Prepare skills once after recording the original user message, before inference.

use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::skill::{PrepareSkills, SkillSelection};
use vela_protocol::{Envelope, RunId, SystemError};

use super::{settlement, step, tool_exec};
use crate::run::{phase::StepPhase, state::RunState};
use crate::service::{OrchestratorServiceState, ReplyTargetRoute};
use vela_protocol::{ModelFacingError, ToolArguments, ToolCall, ToolResult};

type Context = ModuleContext<OrchestratorServiceState>;

pub(super) fn register(bus: &BusHandle, table: &mut DispatchTable<Context>) {
    table.on_reply::<PrepareSkills>(
        bus.registry().reply_opcode::<PrepareSkills>(),
        |ctx, env| {
            let Some(ReplyTargetRoute::Run(id)) =
                ctx.state.take_reply_route(env.meta.correlation_id)
            else {
                return;
            };
            let Some(run) = ctx.state.runs.get_mut(&id) else {
                return;
            };
            let result = env
                .payload
                .map_err(SystemError::from)
                .and_then(std::convert::identity);
            if let StepPhase::ExecutingTools(exec) = &run.phase {
                let Some(slot) = exec.in_flight_normal else {
                    return;
                };
                let call = &exec.assistant_msg.tool_calls[slot];
                let outcome = match result {
                    Ok(skills) => {
                        run.working_state.skills = skills;
                        Ok(ToolResult::success(
                            call.id.clone(),
                            &call.name,
                            "Skill active for this run.",
                            None,
                        ))
                    }
                    Err(SystemError::SkillActivation(reason)) => Ok(ToolResult::from_error(
                        call.id.clone(),
                        &call.name,
                        ModelFacingError::tool_exec_failed(reason, false),
                    )),
                    Err(err) => Err(err),
                };
                tool_exec::finish_tool(ctx, &id, outcome);
                return;
            }
            if run.is_settling() {
                return;
            }
            match result {
                Ok(skills) => {
                    run.working_state.skills = skills;
                    step::enter_assembling_context(ctx, &id);
                }
                Err(err) => settlement::fail_run(ctx, &id, err),
            }
        },
    );
}

pub(super) fn prepare(ctx: &mut Context, id: &RunId, input: Option<String>) {
    let Some(run) = ctx.state.runs.get(id) else {
        return;
    };
    let request = request(run, SkillSelection::Initial(input));
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(run.trace_step(), request))
    {
        Ok(msg) => ctx
            .state
            .track_reply(msg, ReplyTargetRoute::Run(id.clone())),
        Err(err) => settlement::fail_run(ctx, id, err.into()),
    }
}

fn request(run: &RunState, selection: SkillSelection) -> PrepareSkills {
    PrepareSkills {
        selection,
        filter: run.profile.tool_allowlist.clone(),
        policy_mode: run.policy_mode,
        revision: run.profile.config_revision,
        workspace: run.working_directory.clone(),
        cancellation: run.cancellation.clone(),
    }
}

pub(super) fn activate(run: &RunState, name: String) -> PrepareSkills {
    request(
        run,
        SkillSelection::Activate {
            name,
            snapshot: run.working_state.skills.clone(),
        },
    )
}

fn skill_name(call: &ToolCall) -> Result<String, ModelFacingError> {
    if let ToolArguments::Valid(serde_json::Value::Object(args)) = &call.arguments
        && args.len() == 1
        && let Some(name) = args.get("name").and_then(|v| v.as_str())
        && (1..=64).contains(&name.chars().count())
    {
        return Ok(name.into());
    }
    Err(ModelFacingError::invalid_tool_args(
        "expected one skill name",
    ))
}

pub(super) enum SkillDispatch {
    Activate(String),
    Ready(ToolResult),
}

/// Resolve virtual skill tools locally against this run's catalog. Only activation does I/O.
pub(super) fn dispatch(
    call: &ToolCall,
    filter: &vela_protocol::ToolFilter,
    skills: &vela_protocol::contracts::skill::RunSkills,
) -> SkillDispatch {
    let result = if !filter.allows(&call.name)
        || !filter.allows(vela_protocol::contracts::tool::READ_SKILL_PAGE)
        || !filter.allows("activate_skill")
    {
        Err(ModelFacingError::policy_denied(
            "skill tools disabled by profile",
        ))
    } else if call.name == "discover_skills" {
        discover(call, skills).map_err(|()| {
            ModelFacingError::invalid_tool_args(
                "expected optional query string and nonnegative offset",
            )
        })
    } else {
        match skill_name(call) {
            Ok(name) => return SkillDispatch::Activate(name),
            Err(err) => Err(err),
        }
    };
    SkillDispatch::Ready(match result {
        Ok(content) => ToolResult::success(call.id.clone(), &call.name, content, None),
        Err(err) => ToolResult::from_error(call.id.clone(), &call.name, err),
    })
}

fn discover(
    call: &ToolCall,
    skills: &vela_protocol::contracts::skill::RunSkills,
) -> Result<String, ()> {
    let ToolArguments::Valid(serde_json::Value::Object(args)) = &call.arguments else {
        return Err(());
    };
    if args
        .keys()
        .any(|k| !matches!(k.as_str(), "query" | "offset"))
    {
        return Err(());
    }
    let query = args
        .get("query")
        .map_or(Some(""), serde_json::Value::as_str)
        .ok_or(())?;
    if query.chars().count() > 128 {
        return Err(());
    }
    let query = query.to_lowercase();
    let offset = usize::try_from(
        args.get("offset")
            .map_or(Some(0), serde_json::Value::as_u64)
            .ok_or(())?,
    )
    .map_err(|_| ())?;
    let mut matches = skills
        .catalog
        .iter()
        .filter(|s| {
            let search = format!("{} {}", s.name, s.description).to_lowercase();
            query.split_whitespace().all(|term| search.contains(term))
        })
        .skip(offset);
    let items: Vec<_> = matches
        .by_ref()
        .take(5)
        .map(|s| serde_json::json!({"name":s.name,"description":s.description}))
        .collect();
    let next = matches.next().map(|_| offset + items.len());
    Ok(serde_json::json!({"skills":items,"next_offset":next}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vela_protocol::contracts::skill::{RunSkills, SkillSummary};

    #[test]
    fn search_is_paged_and_never_returns_paths() -> Result<(), Box<dyn std::error::Error>> {
        let skills = RunSkills {
            catalog: (0..1000)
                .map(|i| SkillSummary {
                    name: format!("item-{i:04}"),
                    description: "Code review".into(),
                    path: "private".into(),
                })
                .collect(),
            ..RunSkills::default()
        };
        let mut call = ToolCall {
            id: vela_protocol::ToolCallId::new("find")?,
            name: "discover_skills".into(),
            arguments: ToolArguments::Valid(json!({"query":"REVIEW item-099"})),
        };
        let first = discover(&call, &skills).map_err(|()| "search failed")?;
        assert!(!first.contains("private"));
        let first: serde_json::Value = serde_json::from_str(&first)?;
        assert_eq!(first["next_offset"], 5);
        call.arguments = ToolArguments::Valid(json!({"query":"item-099","offset":5}));
        let end = discover(&call, &skills).map_err(|()| "page failed")?;
        assert!(end.contains("item-0999"));
        assert!(serde_json::from_str::<serde_json::Value>(&end)?["next_offset"].is_null());
        call.arguments = ToolArguments::Valid(json!({"offset":-1}));
        assert!(discover(&call, &skills).is_err());
        Ok(())
    }
}
