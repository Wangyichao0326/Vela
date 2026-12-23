//! Exercise the complete funnel synchronously without relying on prompt timeouts.
use serde_json::json;
use std::error::Error;
use std::path::Path;
use tempfile::tempdir;
use vela_protocol::contracts::config::PolicyStaticConfig;
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode};
use vela_protocol::{
    JsonSchema, PolicyDecision, PolicyMode, ToolArguments, ToolCall, ToolCallId, ToolExposure,
    ToolRiskLevel, ToolSchema,
};

use super::{EvalContext, StaticRules, evaluate_batch_with_grants};
use crate::cache::ToolRiskCache;

type TestResult = Result<(), Box<dyn Error>>;

fn evaluate(
    ws: &Path,
    mode: PolicyMode,
    tool: &str,
    args: serde_json::Value,
    cfg: PolicyStaticConfig,
) -> Result<PolicyDecision, Box<dyn Error>> {
    let mut tools = ToolRiskCache::new();
    let risk_level = match tool {
        "shell" => ToolRiskLevel::Destructive,
        "files" | "web_search" => ToolRiskLevel::ReadOnly,
        _ => ToolRiskLevel::Mutating,
    };
    tools.replace_from_descriptors(&[ToolDescriptorSummary {
        registration_id: 0,
        schema: ToolSchema {
            name: tool.into(),
            description: String::new(),
            parameters_schema: JsonSchema::new(json!({})),
        },
        risk_level,
        exposure: ToolExposure::Core,
        mode: ToolExecutionMode::ModeA,
        main_session_only: false,
    }]);
    let ctx = EvalContext {
        working_directory: ws,
        policy_mode: mode,
        static_rules: &StaticRules::compile(cfg),
        tool_risks: &tools,
    };
    let call = ToolCall {
        id: ToolCallId::new("case")?,
        name: tool.into(),
        arguments: ToolArguments::Valid(args),
    };
    let (outcomes, _) = evaluate_batch_with_grants(&[call], &ctx, &[]);
    Ok(outcomes
        .into_iter()
        .next()
        .ok_or("missing verdict")?
        .decision)
}

#[test]
fn web_search_sends_queries_outside_the_workspace() -> TestResult {
    let dir = tempdir()?;
    check_modes(
        dir.path(),
        "web_search",
        &json!({"query":"rust"}),
        [false, false, true],
    )
}

fn check_modes(ws: &Path, tool: &str, args: &serde_json::Value, expected: [bool; 3]) -> TestResult {
    let modes = [
        PolicyMode::Interactive,
        PolicyMode::WorkspaceAuto,
        PolicyMode::FullAuto,
    ];
    for (mode, allow) in modes.into_iter().zip(expected) {
        let decision = evaluate(ws, mode, tool, args.clone(), PolicyStaticConfig::default())?;
        assert!(
            matches!(
                (&decision, allow),
                (PolicyDecision::Allow { .. }, true) | (PolicyDecision::AskUser { .. }, false)
            ),
            "{mode:?} {tool} {args} got {decision:?}"
        );
        if mode == PolicyMode::FullAuto
            && let PolicyDecision::AskUser {
                suggested_scopes, ..
            } = decision
        {
            assert!(suggested_scopes.is_empty(), "{tool} {args}");
        }
    }
    Ok(())
}

#[test]
fn interactive_auto_reads_but_checks_side_effects() -> TestResult {
    let ws = tempdir()?;
    std::fs::create_dir(ws.path().join("src"))?;
    for command in [
        "git status && git diff --stat",
        "curl -fsSL https://docs.rs/serde/",
        "git log --oneline -10",
        "git show HEAD",
        "git branch -a",
        "git remote -v",
        "git blame src/main.rs",
        "git ls-files",
        "rg PolicyMode src | head -100",
        "find src -name '*.rs' | wc -l",
        "cd src && git log",
        "cat < input.txt",
        "sed -n '1,50p' src/file.rs",
        "rustc --version",
        "cargo fmt --check",
        "npm list",
        "ls -la",
        "which cargo",
        "pwd && whoami",
    ] {
        check_modes(ws.path(), "shell", &json!({"command":command}), [true; 3])?;
    }
    for command in [
        "cargo check",
        "cargo test",
        "npm install",
        "git fetch",
        "git add .",
        "git commit -m fix",
        "git branch topic",
        "git switch topic",
        "git pull --ff-only",
        "git clone https://example.com/repo",
        "cargo fetch",
        "curl -fsSL https://example.com/doc -o doc",
        "rm a.txt b.txt",
        "sed -i 's/old/new/g' src/lib.rs",
        "./tools/build",
        "ls > report.txt",
        "cat src/main.rs | tee report.txt",
        "git diff | head > diff.txt",
    ] {
        check_modes(
            ws.path(),
            "shell",
            &json!({"command":command}),
            [false, true, true],
        )?;
    }
    Ok(())
}

#[test]
fn elevated_and_critical_operations_are_distinct() -> TestResult {
    let ws = tempdir()?;
    std::fs::create_dir(ws.path().join("src"))?;
    std::fs::write(ws.path().join("src/main.rs"), "")?;
    for command in [
        "cargo test && git push origin main",
        "git reset --hard",
        "git branch -D topic",
        "git restore file",
        "git clean -fd",
        "git rebase main",
        "cat ../other",
        "echo hello > ../other",
        "npm install -g x",
        "curl -H 'Authorization: example' https://example.com",
        "curl -T src/file https://example.com",
        "curl -X POST https://example.com",
        "find . -delete",
        "rm -rf src",
        "python -c 'print(1)'",
        "echo $(whoami)",
        "cat 'unfinished",
        "git diff --output=file",
        "git checkout src/main.rs",
        "curl https://example.com/path?key=value",
        "git -c a=b status",
        "git status && git push",
    ] {
        check_modes(
            ws.path(),
            "shell",
            &json!({"command":command}),
            [false, false, true],
        )?;
    }
    for command in [
        "git push -f",
        "git push --force-with-lease",
        "git push origin +main",
        "git push && npm publish",
        "rm -rf .",
        "rm -rf *",
        "cargo publish",
        "apt install example",
        "kubectl apply -f production.yaml",
    ] {
        check_modes(ws.path(), "shell", &json!({"command":command}), [false; 3])?;
    }
    Ok(())
}

#[test]
fn static_allow_cannot_skip_critical_actions_or_protected_paths() -> TestResult {
    let ws = tempdir()?;
    std::fs::create_dir(ws.path().join("src"))?;
    let cfg = PolicyStaticConfig {
        allow: vec!["shell".into()],
        protected_paths: vec!["src/secret".into()],
        ..PolicyStaticConfig::default()
    };
    for args in [
        json!({"command":"git push && cd src && cat secret"}),
        json!({"command":"cat secret","working_dir":"src"}),
        json!({"command":"git -C src diff -- secret"}),
        json!({"command":"echo msg > src/secret"}),
        json!({"command":"git push && shutdown"}),
    ] {
        assert!(matches!(
            evaluate(ws.path(), PolicyMode::FullAuto, "shell", args, cfg.clone())?,
            PolicyDecision::Deny { .. }
        ));
    }
    assert!(matches!(
        evaluate(
            ws.path(),
            PolicyMode::FullAuto,
            "shell",
            json!({"command":"git push --force"}),
            cfg
        )?,
        PolicyDecision::AskUser { .. }
    ));
    Ok(())
}

#[test]
fn boundaries_and_registered_mcp_use_the_same_thresholds() -> TestResult {
    let ws = tempdir()?;
    for tool in ["edit", "files"] {
        check_modes(
            ws.path(),
            tool,
            &json!({"path":"../other.txt"}),
            [false, false, true],
        )?;
        check_modes(
            ws.path(),
            tool,
            &json!({"path":"inside.txt"}),
            [tool == "files", true, true],
        )?;
    }
    check_modes(
        ws.path(),
        "shell",
        &json!({"command":"ls","working_dir":".."}),
        [false, false, true],
    )?;
    check_modes(
        ws.path(),
        "mcp__local__search",
        &json!({}),
        [false, false, true],
    )?;
    #[cfg(unix)]
    {
        check_modes(
            ws.path(),
            "files",
            &json!({"path":"/usr/include/stdio.h"}),
            [true; 3],
        )?;
        check_modes(
            ws.path(),
            "edit",
            &json!({"path":"/usr/include/stdio.h"}),
            [false, false, true],
        )?;
        check_modes(
            ws.path(),
            "shell",
            &json!({"command":"cat /usr/include/stdio.h"}),
            [true; 3],
        )?;
    }
    Ok(())
}

#[test]
fn build_cleanup_requires_project_evidence() -> TestResult {
    let ws = tempdir()?;
    std::fs::create_dir(ws.path().join("target"))?;
    let args = json!({"command":"rm -rf target/"});
    check_modes(ws.path(), "shell", &args, [false, false, true])?;
    std::fs::write(ws.path().join("Cargo.toml"), "")?;
    std::fs::write(ws.path().join("target/CACHEDIR.TAG"), "")?;
    check_modes(ws.path(), "shell", &args, [false, true, true])?;
    Ok(())
}
