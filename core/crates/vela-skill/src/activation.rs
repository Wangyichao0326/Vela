//! Resolve explicit mentions against the entire snapshot and assemble approved skill pages.
use std::collections::VecDeque;

use vela_bus::ReplyHandle;
use vela_protocol::contracts::{
    policy::{PolicyCheck, PolicyCheckReply, ToolCallVerdict},
    skill::{PrepareSkills, RunSkills, SkillCatalog, SkillSelection, SkillSummary},
    skill::{ReadSkillPage, SkillPage},
};
use vela_protocol::{SystemError, ToolArguments, ToolCall, ToolCallId, TraceContext};

use crate::discovery::valid_name;

const MAX_BYTES: usize = 128 * 1024;

pub(crate) struct Activation {
    pub reply: ReplyHandle<Result<RunSkills, SystemError>>,
    pub trace: TraceContext,
    pub request: PrepareSkills,
    pub skills: RunSkills,
    queue: VecDeque<SkillSummary>,

    start: usize,
    content: String,
}

impl Activation {
    pub fn new(
        trace: TraceContext,
        mut request: PrepareSkills,
        catalog: &SkillCatalog,
        reply: ReplyHandle<Result<RunSkills, SystemError>>,
    ) -> Self {
        let skills = match &mut request.selection {
            SkillSelection::Initial(_) => RunSkills {
                catalog: catalog.skills.clone(),
                ..RunSkills::default()
            },
            SkillSelection::Activate { snapshot, .. } => std::mem::take(snapshot),
        };
        Self {
            trace,
            request,
            skills,
            reply,
            queue: VecDeque::new(),

            start: 1,
            content: String::new(),
        }
    }

    pub fn resolve(
        &mut self,
        catalog: &SkillCatalog,
        settings: &vela_protocol::contracts::skill::SkillSettings,
    ) -> Result<(), SystemError> {
        let mut seen = std::collections::HashSet::new();
        let mut queue = |name: &str, required: bool| -> Result<(), SystemError> {
            let Ok(index) = self
                .skills
                .catalog
                .binary_search_by(|s| s.name.as_str().cmp(name))
            else {
                if required {
                    return Err(SystemError::SkillActivation("unknown skill".into()));
                }
                return Ok(());
            };
            if !seen.insert(index) || self.skills.active.iter().any(|(s, _)| s.name == name) {
                return Ok(());
            }
            if !required && settings.disabled.contains(name) {
                return Err(SystemError::SkillActivation(format!("${name}: disabled")));
            }
            if !self
                .request
                .filter
                .allows(vela_protocol::contracts::tool::READ_SKILL_PAGE)
                || !self.request.filter.allows(&format!("skill:{name}"))
            {
                return Err(SystemError::SkillActivation(format!(
                    "${name}: disabled by profile"
                )));
            }
            self.queue.push_back(self.skills.catalog[index].clone());
            Ok(())
        };
        match &mut self.request.selection {
            SkillSelection::Initial(input) => {
                for name in mentions(&input.take().unwrap_or_default()) {
                    queue(name, false)?;
                }
            }
            SkillSelection::Activate { name, .. } => queue(name, true)?,
        }
        if matches!(self.request.selection, SkillSelection::Initial(_)) {
            // Resolve explicit mentions before restricting automatic discovery.
            let filter = &self.request.filter;
            self.skills.catalog = self
                .skills
                .catalog
                .iter()
                .filter(|s| {
                    filter.allows(vela_protocol::contracts::tool::READ_SKILL_PAGE)
                        && filter.allows("activate_skill")
                        && filter.allows(&format!("skill:{}", s.name))
                        && !settings.disabled.contains(&s.name)
                        && (settings.trust_project || !catalog.metadata[&s.name].project)
                })
                .cloned()
                .collect();
        }
        Ok(())
    }

    pub fn policy(&mut self) -> Result<Option<PolicyCheck>, SystemError> {
        let Some(skill) = self.queue.front() else {
            return Ok(None);
        };
        let id = ToolCallId::new(format!(
            "skill-{}-{}",
            vela_protocol::MessageId::next(),
            skill.name
        ))
        .map_err(|e| SystemError::SkillActivation(e.to_string()))?;
        let call = ToolCall {
            id,
            name: vela_protocol::contracts::tool::READ_SKILL_PAGE.into(),
            arguments: ToolArguments::Valid(
                serde_json::json!({"path":skill.path,"start_line":self.start}),
            ),
        };

        Ok(Some(PolicyCheck {
            policy_mode: self.request.policy_mode,
            expected_config_revision: self.request.revision,
            working_directory: self.request.workspace.clone(),
            tool_calls: vec![call],
            cancellation: self.request.cancellation.clone(),
        }))
    }

    pub fn approved(&mut self, result: &PolicyCheckReply) -> Result<ReadSkillPage, SystemError> {
        match result.verdicts.as_slice() {
            [ToolCallVerdict::Allow { .. }] => (),
            [ToolCallVerdict::Deny { reason }] => return Err(self.error(reason)),
            _ => return Err(self.error("invalid policy reply")),
        }
        Ok(ReadSkillPage {
            skill: self
                .queue
                .front()
                .ok_or_else(|| self.error("missing skill"))?
                .clone(),
            start: self.start,
            cancellation: self.request.cancellation.clone(),
        })
    }

    pub fn append(&mut self, page: &SkillPage) -> Result<(), SystemError> {
        self.skills.loaded_bytes += page.text.len();
        if self.skills.loaded_bytes > MAX_BYTES {
            return Err(self.error("combined instructions exceed 128 KiB"));
        }
        self.content.push_str(&page.text);
        if let Some(next) = page.next_start {
            if next <= self.start || next != self.start + page.text.lines().count() {
                return Err(self.error("incomplete skill page"));
            }
            self.start = next;
            return Ok(());
        }
        let skill = self
            .queue
            .pop_front()
            .ok_or_else(|| self.error("missing skill"))?;
        let body = crate::discovery::body(&self.content, &skill.name)
            .map_err(|reason| SystemError::SkillActivation(format!("${}: {reason}", skill.name)))?;
        self.skills.active.push((skill, body.into()));
        self.content.clear();
        self.start = 1;
        Ok(())
    }

    fn error(&self, reason: &str) -> SystemError {
        let name = self.queue.front().map_or("?", |skill| skill.name.as_str());
        SystemError::SkillActivation(format!("${name}: {reason}"))
    }
}

/// Explicit skill names borrowed from prompt text, excluding code and punctuation.
pub fn mentions(input: &str) -> impl Iterator<Item = &str> {
    let mut fence = None;
    input
        .lines()
        .flat_map(move |line| {
            let trimmed = line.trim_start();
            let marker = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m));
            let skip = fence.is_some() || marker.is_some();
            if marker.is_some() && (fence.is_none() || marker == fence) {
                fence = if fence.is_some() { None } else { marker };
            }
            let text = if skip { "" } else { line };
            text.split('`').step_by(2).flat_map(str::split_whitespace)
        })
        .filter_map(|token| {
            let name = token.strip_prefix('$')?.trim_end_matches([
                '，', '。', '！', '？', '：', '、', ',', '.', '!', '?', ':', ';', '；',
            ]);
            valid_name(name).then_some(name)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignores_code_examples_and_shell_syntax() {
        let input = "请使用 $review， `$ignored` \\$ignored $HOME $var/path\n```sh\necho $review\n```\n$lint!";
        assert_eq!(mentions(input).collect::<Vec<_>>(), ["review", "lint"]);
    }
}
