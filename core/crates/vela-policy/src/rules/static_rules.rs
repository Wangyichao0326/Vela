//! Static rule compilation (`PolicyStaticConfig`) and Layer 1/Layer 2 rule matching.

use std::path::{Path, PathBuf};

use vela_protocol::contracts::config::PolicyStaticConfig;
use vela_protocol::contracts::filesystem::filesystem_path_key;
use vela_protocol::{JsonValue, ToolArguments, ToolCall};

use crate::rules::path::{canonicalize_best_effort, extract_tool_paths, match_protected_path};
use crate::rules::shell::{decompose_shell_command, strip_leading_env_assignments};

#[derive(Debug, Clone)]
enum CompiledRule {
    ToolName(String),
    McpServer(String),
    ToolOrShellCommand(String),
    ShellPrefix { raw: String, tokens: Vec<String> },
    PathPattern(PathBuf),
}

/// Compiled static `allow`, `deny`, and `protected_paths` rules from [`PolicyStaticConfig`].
#[derive(Debug, Clone)]
pub(crate) struct StaticRules {
    revision: u64,
    allow: Vec<CompiledRule>,
    deny: Vec<CompiledRule>,
    protected_paths: Vec<PathBuf>,
}

impl StaticRules {
    pub(crate) fn compile(cfg: PolicyStaticConfig) -> Self {
        let allow = cfg
            .allow
            .iter()
            .filter_map(|raw| compile_rule(raw, false))
            .collect();
        let deny = cfg
            .deny
            .iter()
            .filter_map(|raw| compile_rule(raw, true))
            .collect();
        Self {
            revision: cfg.revision,
            allow,
            deny,
            protected_paths: cfg.protected_paths,
        }
    }

    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn denied_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.deny
            .iter()
            .filter_map(|rule| match rule {
                CompiledRule::PathPattern(path) => Some(path),
                _ => None,
            })
            .chain(&self.protected_paths)
    }

    pub(crate) fn protected_paths(&self) -> &[PathBuf] {
        &self.protected_paths
    }
}

fn compile_rule(raw: &str, is_deny: bool) -> Option<CompiledRule> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(name) = trimmed.strip_prefix("mcp:") {
        let name = name.trim();
        return (!name.is_empty()
            && !name.contains("__")
            && !name.ends_with('_')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        .then(|| CompiledRule::McpServer(vela_protocol::contracts::mcp::tool_prefix(name)));
    }
    if let Some(tool) = trimmed.strip_prefix("tool:") {
        let name = tool.trim();
        return (!name.is_empty()).then(|| CompiledRule::ToolName(name.to_owned()));
    }
    if let Some(cmd) = trimmed.strip_prefix("shell:") {
        let tokens: Vec<String> = cmd.split_whitespace().map(str::to_owned).collect();
        return (!tokens.is_empty()).then(|| CompiledRule::ShellPrefix {
            raw: trimmed.to_owned(),
            tokens,
        });
    }
    if let Some(path) = trimmed.strip_prefix("path:") {
        let path_trim = path.trim();
        return (!path_trim.is_empty())
            .then(|| CompiledRule::PathPattern(PathBuf::from(path_trim)));
    }
    if trimmed.contains(char::is_whitespace) {
        let tokens: Vec<String> = trimmed.split_whitespace().map(str::to_owned).collect();
        return Some(CompiledRule::ShellPrefix {
            raw: trimmed.to_owned(),
            tokens,
        });
    }
    if is_deny {
        Some(CompiledRule::ToolOrShellCommand(trimmed.to_owned()))
    } else {
        Some(CompiledRule::ToolName(trimmed.to_owned()))
    }
}

/// Evaluates Layer 1 static deny rules (protected paths, catastrophic commands, and `deny` list).
pub(crate) fn check_layer1_deny(
    call: &ToolCall,
    canonical_ws: &Path,
    static_rules: &StaticRules,
) -> Option<String> {
    let ToolArguments::Valid(ref args) = call.arguments else {
        return None;
    };

    for target in extract_tool_paths(&call.name, args, canonical_ws) {
        if let Some(reason) =
            match_protected_path(&target, canonical_ws, &static_rules.protected_paths)
        {
            return Some(reason);
        }
    }

    for rule in &static_rules.deny {
        if let Some(label) = match_compiled_rule(rule, call, args, canonical_ws, true) {
            return Some(format!("denied by static rule `{label}`"));
        }
    }
    None
}

/// Evaluates Layer 2 static allow rules.
pub(crate) fn check_layer2_allow(
    call: &ToolCall,
    canonical_ws: &Path,
    static_rules: &StaticRules,
) -> Option<String> {
    let ToolArguments::Valid(ref args) = call.arguments else {
        return None;
    };
    for rule in &static_rules.allow {
        if let Some(label) = match_compiled_rule(rule, call, args, canonical_ws, false) {
            return Some(format!("static_allow:{label}"));
        }
    }
    None
}

fn match_compiled_rule(
    rule: &CompiledRule,
    call: &ToolCall,
    args: &JsonValue,
    canonical_ws: &Path,
    is_deny: bool,
) -> Option<String> {
    match rule {
        CompiledRule::McpServer(prefix) => call.name.starts_with(prefix).then(|| prefix.clone()),
        CompiledRule::ToolName(name) => (call.name == *name).then(|| name.clone()),
        CompiledRule::ToolOrShellCommand(name) => {
            if call.name == *name {
                return Some(name.clone());
            }
            if call.name == "shell"
                && let Some(cmd) = args.get("command").and_then(JsonValue::as_str)
                && shell_has_executable(cmd, name)
            {
                return Some(name.clone());
            }
            None
        }
        CompiledRule::ShellPrefix { raw, tokens } => {
            if call.name != "shell" {
                return None;
            }
            let cmd = args.get("command").and_then(JsonValue::as_str)?;
            if is_deny {
                shell_any_segment_matches_prefix(cmd, tokens).then(|| raw.clone())
            } else {
                shell_all_segments_match_prefix(cmd, tokens).then(|| raw.clone())
            }
        }
        CompiledRule::PathPattern(pat) => {
            let resolved_pat = if pat.is_absolute() {
                canonicalize_best_effort(pat)
            } else {
                canonicalize_best_effort(&canonical_ws.join(pat))
            };
            let targets = extract_tool_paths(&call.name, args, canonical_ws);
            if is_deny {
                targets
                    .iter()
                    .any(|t| filesystem_path_key(t).starts_with(filesystem_path_key(&resolved_pat)))
                    .then(|| pat.display().to_string())
            } else {
                (!targets.is_empty() && targets.iter().all(|t| t.starts_with(&resolved_pat)))
                    .then(|| pat.display().to_string())
            }
        }
    }
}

fn shell_has_executable(command: &str, exe: &str) -> bool {
    if let Ok(segs) = decompose_shell_command(command) {
        return segs.iter().any(|seg| {
            let stripped = strip_leading_env_assignments(&seg.tokens);
            stripped
                .first()
                .and_then(|t| Path::new(t).file_name().and_then(|s| s.to_str()))
                .is_some_and(|name| name == exe)
        });
    }
    command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&'))
        .any(|tok| tok == exe)
}

fn shell_any_segment_matches_prefix(command: &str, prefix: &[String]) -> bool {
    if let Ok(segs) = decompose_shell_command(command) {
        return segs.iter().any(|seg| {
            let stripped = strip_leading_env_assignments(&seg.tokens);
            stripped.starts_with(prefix)
        });
    }
    let raw_tokens: Vec<&str> = command.split_whitespace().collect();
    let prefix_strs: Vec<&str> = prefix.iter().map(String::as_str).collect();
    raw_tokens
        .windows(prefix_strs.len())
        .any(|w| w == prefix_strs)
}

fn shell_all_segments_match_prefix(command: &str, prefix: &[String]) -> bool {
    let Ok(segs) = decompose_shell_command(command) else {
        return false;
    };
    !segs.is_empty()
        && segs.iter().all(|seg| {
            let stripped = strip_leading_env_assignments(&seg.tokens);
            stripped.starts_with(prefix)
        })
}

pub(super) fn dangerous_segment(stripped: &[String]) -> Option<String> {
    let cmd = stripped.first()?;
    let base = Path::new(cmd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd);
    if matches!(base, "shutdown" | "reboot" | "halt" | "poweroff") || base.starts_with("mkfs") {
        return Some(format!("catastrophic system command `{base}` is denied"));
    }
    if base == "dd" && stripped.iter().any(|t| t.starts_with("of=/dev/")) {
        return Some("raw block-device write via `dd` is denied".to_owned());
    }
    if base == "rm" && is_catastrophic_rm(&stripped[1..]) {
        return Some("catastrophic `rm` targeting root or home is denied".to_owned());
    }
    None
}

fn is_catastrophic_rm(args: &[String]) -> bool {
    let has_recursive = args.iter().any(|a| {
        a == "--recursive"
            || (a.starts_with('-') && !a.starts_with("--") && (a.contains('r') || a.contains('R')))
    });
    if !has_recursive {
        return false;
    }
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "/" | "/*" | "~" | "~/" | "~/*" | "$HOME" | "${HOME}"
        )
    })
}
