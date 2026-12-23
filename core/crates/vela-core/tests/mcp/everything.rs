//! Optional conformance run against the official `server-everything` reference server.
//!
//! Needs `npx` and network access on the first run; enabled by `--everything`.
use super::{WAIT, invoke, invoke_with};
use serde_json::json;
use std::{
    collections::BTreeMap,
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use vela_core::{MapEnv, SessionBackend, VelaCore, VelaOptions};
use vela_protocol::{
    ModelErrorCode, ToolOutcome,
    contracts::{mcp::Browse, tool::ToolList},
};

const PREFIX: &str = "mcp__everything__";
const PACKAGE: &str = "@modelcontextprotocol/server-everything@2.4.1";
const MARK: &str = "VELA_PROBE_MARK";
/// Tools listed by the pinned server across protocol versions; newer negotiations add more.
const CORE: [&str; 14] = [
    "echo",
    "get-annotated-message",
    "get-env",
    "get-header-params",
    "get-resource-links",
    "get-resource-reference",
    "get-structured-content",
    "get-sum",
    "get-tiny-image",
    "gzip-file-as-resource",
    "trigger-list-changed",
    "trigger-log-messages",
    "trigger-long-running-operation",
    "trigger-resource-update",
];
/// Variables the stdio transport passes through, per `vela-mcp/src/client.rs`.
const ALLOWED: [&str; 10] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "APPDATA",
    "LOCALAPPDATA",
    "PATHEXT",
];

fn tool(name: &str) -> String {
    format!("{PREFIX}{name}")
}

fn describe(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Success { .. } => "Success".to_owned(),
        ToolOutcome::Error { code, .. } => format!("{code:?}"),
    }
}

pub(super) fn run() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("core.toml");
    std::fs::write(
        &config,
        format!(
            r"
[extensions.mcp_servers.everything]
command = 'npx'
args = ['-y', '{PACKAGE}']
env = {{ {MARK} = 'probe-42' }}
enabled = true
"
        ),
    )?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    wait(&core, &tool("echo"))?;
    let registered = catalog(&core)?;
    content(&core)?;
    interruption(&core)?;
    environment(&core)?;
    resources(&core)?;
    prompts(&core)?;
    notifications(&core)?;
    reverse_requests(&core, &registered)?;
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

fn wait(core: &VelaCore, name: &str) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(180) {
        if core
            .request(ToolList::default(), WAIT)??
            .iter()
            .any(|t| t.schema.name == name)
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("missing {name}: {:?}", core.mcp_diagnostics()).into())
}

fn catalog(core: &VelaCore) -> Result<Vec<String>, Box<dyn Error>> {
    let tools = core.request(ToolList::default(), WAIT)??;
    let names: Vec<String> = tools.iter().map(|t| t.schema.name.clone()).collect();
    let remote: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| n.starts_with(PREFIX))
        .collect();
    for name in CORE {
        let full = tool(name);
        assert!(
            remote.contains(&full.as_str()),
            "missing {full} in {remote:?}"
        );
    }
    for local in ["vela_list_resources", "vela_read_resource"] {
        let full = tool(local);
        assert!(remote.contains(&full.as_str()), "missing {full}");
    }
    assert!(!remote.iter().any(|n| n.contains("vmap_")), "alias mapping");
    eprintln!(
        "catalog: {} tools registered, no aliases: {remote:?}",
        remote.len()
    );
    Ok(remote.into_iter().map(str::to_owned).collect())
}

fn content(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        invoke(core, &tool("echo"), json!({"message":"hello"}))?,
        ToolOutcome::Success { content, .. } if content.contains("hello")
    ));
    assert!(matches!(
        invoke(core, &tool("get-sum"), json!({"a":2,"b":3}))?,
        ToolOutcome::Success { content, .. } if content.contains('5')
    ));
    let ToolOutcome::Success {
        content, metadata, ..
    } = invoke(
        core,
        &tool("get-structured-content"),
        json!({"location":"New York"}),
    )?
    else {
        return Err("structured content rejected".into());
    };
    let Some(structured) = metadata.map(|meta| meta["structuredContent"].clone()) else {
        return Err("missing structuredContent metadata".into());
    };
    assert!(structured["temperature"].is_number(), "{structured}");
    assert!(content.contains("\"conditions\""), "{content}");
    assert!(matches!(
        invoke(core, &tool("get-tiny-image"), json!({}))?,
        ToolOutcome::Success { content, .. } if content.ends_with("[non-text MCP content omitted]")
    ));
    eprintln!("content: text, outputSchema-checked structured output, non-text marker");
    Ok(())
}

fn interruption(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let long = tool("trigger-long-running-operation");
    let request = json!({"duration":5,"steps":5});

    let token = CancellationToken::new();
    let trigger = token.clone();
    let cancel = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        trigger.cancel();
    });
    let cancelled = invoke_with(core, &long, request.clone(), 5000, token)?;
    cancel.join().map_err(|_| "cancellation thread failed")?;
    assert!(
        matches!(
            cancelled,
            ToolOutcome::Error {
                code: ModelErrorCode::ToolCancelled,
                ..
            }
        ),
        "{cancelled:?}"
    );

    // The deadline outranks the plugin's own cancel reply, so the code is deterministic.
    let start = Instant::now();
    let expired = invoke_with(core, &long, request, 300, CancellationToken::new())?;
    let elapsed = start.elapsed();
    match &expired {
        ToolOutcome::Error {
            code: ModelErrorCode::ToolTimedOut,
            ..
        } => {}
        other => return Err(format!("unexpected deadline outcome: {other:?}").into()),
    }
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    assert!(matches!(
        invoke(core, &tool("get-sum"), json!({"a":1,"b":1}))?,
        ToolOutcome::Success { .. }
    ));
    eprintln!(
        "interruption: cancel -> ToolCancelled, deadline -> {} after {elapsed:?}, connection reused",
        describe(&expired)
    );
    Ok(())
}

fn environment(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let ToolOutcome::Success { content, .. } = invoke(core, &tool("get-env"), json!({}))? else {
        return Err("get-env failed".into());
    };
    let seen: BTreeMap<String, String> = serde_json::from_str(&content)?;
    assert_eq!(seen.get(MARK).map(String::as_str), Some("probe-42"));
    assert!(seen.contains_key("PATH"), "PATH missing");
    let mut checked = 0;
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if ALLOWED.contains(&name.as_str())
            || name == MARK
            || name.starts_with("npm_")
            || ![
                "CARGO_HOME",
                "RUSTUP_HOME",
                "SHELL",
                "LANG",
                "LOGNAME",
                "TERM",
            ]
            .contains(&name.as_str())
        {
            continue;
        }
        assert!(!seen.contains_key(&name), "leaked {name} to the server");
        checked += 1;
    }
    eprintln!("environment: declared env passed, {checked} undeclared variables withheld");
    Ok(())
}

fn resources(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let page = rt.block_on(core.browse_mcp(None, Browse::Resources))?;
    let uri = "demo://resource/static/document/architecture.md";
    let keys: Vec<_> = page.items.iter().map(|i| i.key.as_str()).collect();
    assert!(keys.len() >= 7, "{keys:?}");
    assert!(keys.contains(&uri), "{keys:?}");
    assert!(matches!(
        invoke(core, &tool("vela_read_resource"), json!({"uri":uri}))?,
        ToolOutcome::Success { content, .. } if content.len() > 100
    ));
    assert!(matches!(
        invoke(core, &tool("vela_list_resources"), json!({}))?,
        ToolOutcome::Success { content, .. } if content.contains(uri)
    ));
    eprintln!(
        "resources: {} listed through the browser, one read",
        page.items.len()
    );
    Ok(())
}

fn prompts(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let page = rt.block_on(core.browse_mcp(None, Browse::Prompts))?;
    let args_prompt = page
        .items
        .iter()
        .find(|i| i.key == "args-prompt")
        .ok_or("missing args-prompt")?;
    assert_eq!(args_prompt.arguments.get("city"), Some(&true));
    assert_eq!(args_prompt.arguments.get("state"), Some(&false));
    let render = |name: &str, arguments: BTreeMap<String, String>| {
        rt.block_on(core.browse_mcp(
            None,
            Browse::Render {
                server: "everything".into(),
                name: name.into(),
                arguments,
            },
        ))
    };
    assert!(
        render("args-prompt", BTreeMap::new()).is_err(),
        "missing required argument accepted"
    );
    let draft = render(
        "args-prompt",
        [("city".to_owned(), "Paris".to_owned())].into(),
    )?
    .draft
    .ok_or("missing draft")?;
    assert!(draft.starts_with("User: "), "{draft}");
    assert!(
        render(
            "resource-prompt",
            [
                ("resourceType".to_owned(), "text".to_owned()),
                ("resourceId".to_owned(), "1".to_owned())
            ]
            .into()
        )
        .is_err(),
        "non-text prompt expanded"
    );
    eprintln!(
        "prompts: {} templates, argument checks, non-text rejection",
        page.items.len()
    );
    Ok(())
}

fn reverse_requests(core: &VelaCore, registered: &[String]) -> Result<(), Box<dyn Error>> {
    // Vela implements no sampling, elicitation or roots handler, so server-initiated
    // requests must fail fast instead of stalling the tool call.
    let mut checked = 0;
    for name in [
        "trigger-elicitation-request",
        "trigger-sampling-request",
        "trigger-url-elicitation",
        "get-roots-list",
    ] {
        if !registered.iter().any(|r| r == &tool(name)) {
            continue;
        }
        let args = if name.contains("sampling") {
            json!({"prompt":"ping","maxTokens":16})
        } else {
            json!({})
        };
        match invoke(core, &tool(name), args)? {
            ToolOutcome::Error { code, .. } => eprintln!("reverse: {name} -> {code:?}"),
            ToolOutcome::Success { content, .. } => {
                return Err(format!("{name} unexpectedly succeeded: {content}").into());
            }
        }
        checked += 1;
    }
    assert!(matches!(
        invoke(core, &tool("get-sum"), json!({"a":1,"b":1}))?,
        ToolOutcome::Success { .. }
    ));
    eprintln!("reverse: {checked} server-initiated request tools degraded without hanging");
    Ok(())
}

fn notifications(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    for (name, args) in [
        ("trigger-log-messages", json!({})),
        ("trigger-list-changed", json!({"list":"tools"})),
        (
            "trigger-resource-update",
            json!({"uri":"demo://resource/dynamic/text/1"}),
        ),
    ] {
        let outcome = invoke(core, &tool(name), args)?;
        assert!(
            matches!(outcome, ToolOutcome::Success { .. }),
            "{name}: {outcome:?}"
        );
    }
    std::thread::sleep(Duration::from_millis(500));
    let tools = core.request(ToolList::default(), WAIT)??;
    let names: Vec<_> = tools
        .iter()
        .filter(|t| t.schema.name.starts_with(PREFIX))
        .map(|t| t.schema.name.as_str())
        .collect();
    assert!(names.contains(&tool("echo").as_str()), "{names:?}");
    assert!(names.len() >= CORE.len(), "{names:?}");
    eprintln!(
        "notifications: logging, list_changed and resource_update tolerated, catalog intact ({})",
        names.len()
    );
    Ok(())
}
