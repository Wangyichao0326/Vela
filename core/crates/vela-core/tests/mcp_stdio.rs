//! A harness-free test doubles as a local MCP server, keeping stdout JSON-only.

#[path = "mcp/everything.rs"]
mod everything;
#[path = "mcp/interop.rs"]
mod interop;

use serde_json::{Value, json};
use std::error::Error;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use vela_core::{MapEnv, SessionBackend, VelaCore, VelaOptions};
use vela_protocol::contracts::tool::{ToolExecute, ToolList};
use vela_protocol::{ModelErrorCode, ToolArguments, ToolCall, ToolCallId, ToolFilter, ToolOutcome};

const WAIT: Duration = Duration::from_secs(4);
const ECHO: &str = "mcp__local__echo";

fn lookup(params: &Value) -> Value {
    match params["arguments"]["case"].as_str() {
        Some("missing") => json!({"content":[]}),
        Some("wrong") => json!({"content":[],"structuredContent":{"found":"yes"}}),
        Some("error") => {
            json!({"isError":true,"content":[{"type":"text","text":"remote error"}]})
        }
        _ => json!({"content":[],"structuredContent":{"found":true}}),
    }
}

fn large_page(params: &Value) -> Value {
    let page = params["cursor"]
        .as_str()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let mut tools: Vec<_> = (page * 64..(page + 1) * 64)
        .map(|i| json!({"name":format!("item_{i}"),"inputSchema":{"type":"object"}}))
        .collect();
    if page == 0 {
        tools.push(json!({"name":"echo","description":"Repeat text",
            "inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}));
    }
    let mut result = json!({"tools":tools});
    if page < 7 {
        result["nextCursor"] = json!((page + 1).to_string());
    }
    result
}

fn serve() -> Result<(), Box<dyn Error>> {
    let mut extra = false;
    let mut bad_refresh = false;
    for line in io::stdin().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let params = &request["params"];
        let result = match request["method"].as_str() {
            Some("server/discover") => {
                writeln!(
                    io::stdout(),
                    "{}",
                    json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"unknown method"}})
                )?;
                continue;
            }
            Some("initialize") => {
                json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true},"resources":{},"prompts":{}},
                "serverInfo":{"name":"local","version":"1"}})
            }
            Some("resources/list") => json!({"resources":[{"name":"intro","uri":"docs://intro"}]}),
            Some("resources/read") => {
                json!({"contents":[{"uri":params["uri"],"text":"Read this document"}]})
            }
            Some("prompts/list") => {
                json!({"prompts":[{"name":"review","arguments":[{"name":"topic","required":true}]}]})
            }
            Some("prompts/get") => {
                json!({"messages":[{"role":"user","content":{"type":"text","text":params["arguments"]["topic"]}}]})
            }
            Some("tools/list") if std::mem::take(&mut bad_refresh) => {
                json!({"tools":[{"name":"invalid","inputSchema":{"type":"object","properties":{"bad":{"type":"wrong"}}}}]})
            }
            Some("tools/list") if extra && std::env::args().nth(2).as_deref() == Some("bulk") => {
                large_page(params)
            }
            Some("tools/list") if extra => {
                json!({"tools":[{"name":"echo","description":"Repeat text",
                "inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}},
                {"name":"docs.lookup","inputSchema":{"type":"object"},"outputSchema":{"type":"object","required":["found"],"properties":{"found":{"type":"boolean"}}}}]})
            }
            Some("tools/list") => json!({"tools":[{"name":"echo","description":"Repeat text",
                "inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}),
            Some("tools/call") if params["name"] == "docs.lookup" => lookup(params),
            Some("tools/call") => {
                assert_eq!(params["name"], "echo");
                let msg = &params["arguments"]["text"];
                match msg.as_str() {
                    Some("hang") => continue,
                    Some("exit") => break,
                    Some("refresh" | "bad-refresh") => {
                        bad_refresh = msg == "bad-refresh";
                        extra = !extra;
                        writeln!(
                            io::stdout(),
                            "{}",
                            json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"})
                        )?;
                    }
                    _ => {}
                }
                let text = if msg == "pid" {
                    json!(std::process::id().to_string())
                } else {
                    msg.clone()
                };
                json!({"content":[{"type":"text","text":text}],"isError":msg=="error"})
            }
            _ => continue,
        };
        writeln!(
            io::stdout(),
            "{}",
            json!({"jsonrpc":"2.0","id":request["id"],"result":result})
        )?;
    }
    Ok(())
}

fn invoke(core: &VelaCore, name: &str, args: Value) -> Result<ToolOutcome, Box<dyn Error>> {
    invoke_with(core, name, args, 1500, CancellationToken::new())
}

fn invoke_with(
    core: &VelaCore,
    name: &str,
    args: Value,
    timeout_ms: u64,
    cancellation: CancellationToken,
) -> Result<ToolOutcome, Box<dyn Error>> {
    Ok(core
        .request(
            ToolExecute {
                expected_extension: None,
                caller_model_id: None,
                tool_call: ToolCall {
                    id: ToolCallId::new("test-call")?,
                    name: name.to_owned(),
                    arguments: ToolArguments::Valid(args),
                },
                cancellation,
                timeout_override_ms: Some(timeout_ms),
                tool_allowlist: ToolFilter::All,
            },
            WAIT,
        )??
        .outcome)
}

fn wait_registered(core: &VelaCore, expected: bool) -> Result<(), Box<dyn Error>> {
    wait_tool(core, ECHO, expected)
}

fn wait_tool(core: &VelaCore, name: &str, expected: bool) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    while start.elapsed() < WAIT {
        let tools = core.request(ToolList::default(), WAIT)??;
        if tools.iter().any(|t| t.schema.name == name) == expected {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("expected MCP registration = {expected}").into())
}

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::args().nth(1).as_deref() == Some("--interop") {
        return interop::run();
    }
    if std::env::args().nth(1).as_deref() == Some("--everything") {
        return everything::run();
    }
    if std::env::args().nth(1).as_deref() == Some("--server") {
        return serve();
    }
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("core.toml");
    let exe = std::env::current_exe()?;
    std::fs::write(
        &config,
        format!(
            r#"
[extensions.mcp_servers.local]
command = '{}'
args = ["--server"]
enabled = true
"#,
            exe.display()
        ),
    )?;
    let boot = || {
        VelaCore::boot(
            VelaOptions::new()
                .with_working_directory(tmp.path())
                .with_user_config_path(&config)
                .with_session_backend(SessionBackend::InMemory)
                .with_env(Arc::new(MapEnv::new())),
        )
    };
    let core = boot()?;
    wait_registered(&core, true)?;
    let ToolOutcome::Success {
        content, metadata, ..
    } = invoke(&core, "discover_tools", json!({"query":"LOCAL repeat"}))?
    else {
        return Err("discovery failed".into());
    };
    assert_eq!(metadata, Some(json!({"tools":[ECHO]})));
    assert!(!content.contains("inputSchema"));
    let page: vela_protocol::contracts::tool::DiscoveryPage = serde_json::from_str(&content)?;
    assert_eq!(page.tools[0].name, ECHO);
    assert_eq!(
        page.tools[0].parameters_schema.as_value()["required"],
        json!(["text"])
    );
    assert!(matches!(
        invoke(&core, ECHO, json!({"text":"error"}))?,
        ToolOutcome::Error { .. }
    ));
    assert!(matches!(
        invoke(&core, ECHO, json!({}))?,
        ToolOutcome::Error { .. }
    ));
    assert!(
        matches!(invoke(&core,ECHO,json!({"text":"hello"}))?, ToolOutcome::Success {content,..} if content=="hello")
    );
    check_interruption(&core)?;
    dynamic_tools(&core)?;
    recover_catalog(&core)?;
    browse_content(&core)?;
    let _ = invoke(&core, ECHO, json!({"text":"exit"}))?;
    wait_registered(&core, false)?;
    retry_server(&core)?;
    assert_eq!(core.shutdown().timed_out.len(), 0);
    std::fs::write(&config, "")?;
    let connected = boot()?;
    check_reload(&connected, &config, &exe)?;
    assert_eq!(connected.mcp_servers().len(), 0);
    large_catalog(&connected, &config, &exe)?;
    modern_http(&connected, &config)?;
    assert_eq!(connected.shutdown().timed_out.len(), 0);
    Ok(())
}

fn check_interruption(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let pid = || -> Result<u32, Box<dyn Error>> {
        let ToolOutcome::Success { content, .. } = invoke(core, ECHO, json!({"text":"pid"}))?
        else {
            return Err("MCP process unavailable".into());
        };
        Ok(content.parse()?)
    };
    let initial = pid()?;
    let hang = |timeout, token| invoke_with(core, ECHO, json!({"text":"hang"}), timeout, token);
    assert!(matches!(
        hang(100, CancellationToken::new())?,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolTimedOut,
            ..
        }
    ));
    assert_eq!(pid()?, initial);
    let token = CancellationToken::new();
    let trigger = token.clone();
    let cancel = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        trigger.cancel();
    });
    let outcome = hang(1500, token)?;
    cancel.join().map_err(|_| "cancellation thread failed")?;
    assert!(matches!(
        outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled,
            ..
        }
    ));
    assert_eq!(pid()?, initial);
    Ok(())
}

fn check_reload(
    connected: &VelaCore,
    config: &std::path::Path,
    exe: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let settings = format!(
        "[extensions.mcp_servers.local]\ncommand='{}'\nargs=['--server']\n",
        exe.display()
    );
    std::fs::write(config, &settings)?;
    rt.block_on(connected.reload_config())?;
    wait_registered(connected, true)?;
    std::fs::write(
        config,
        format!(
            "{settings}\n[extensions.mcp_servers.broken]\ncommand='{}-missing'\n",
            exe.display()
        ),
    )?;
    rt.block_on(connected.reload_config())?;
    let start = Instant::now();
    while connected.mcp_diagnostics()["broken"].failure.is_none() {
        if start.elapsed() > WAIT {
            return Err("missing failure diagnostic".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(connected.mcp_diagnostics()["broken"].failure, Some("spawn"));
    assert!(matches!(
        invoke(connected, ECHO, json!({"text":"still online"}))?,
        ToolOutcome::Success { .. }
    ));
    assert!(connected.set_mcp_running("local", false));
    wait_registered(connected, false)?;
    rt.block_on(connected.reload_config())?;
    assert_eq!(
        connected.mcp_servers()["local"],
        vela_core::McpServerState::Disabled
    );
    assert!(connected.set_mcp_running("local", true));
    wait_registered(connected, true)?;
    std::fs::write(config, "[invalid")?;
    assert!(rt.block_on(connected.reload_config()).is_err());
    wait_registered(connected, true)?;
    let _ = invoke(connected, ECHO, json!({"text":"exit"}))?;
    wait_registered(connected, false)?;
    assert!(connected.mcp_diagnostics()["local"].retry_at.is_some());
    wait_registered(connected, true)?;
    std::fs::write(config, format!("{settings}enabled=false\n"))?;
    rt.block_on(connected.reload_config())?;
    wait_registered(connected, false)?;
    std::fs::write(config, "")?;
    rt.block_on(connected.reload_config())?;

    Ok(())
}

fn retry_server(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    while !core.retry_mcp("local") {
        if start.elapsed() > WAIT {
            return Err("MCP retry unavailable".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!core.retry_mcp("local"));
    wait_registered(core, true)?;
    assert!(
        matches!(invoke(core,ECHO,json!({"text":"retry"}))?, ToolOutcome::Success {content,..} if content=="retry")
    );

    Ok(())
}

fn modern_http(core: &VelaCore, config: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for bad in [
        "url='http://example.com/mcp'",
        "url='https://user:pass@example.org/mcp'",
        "url='https://example.com/mcp'\ncommand='local'",
    ] {
        std::fs::write(config, format!("[extensions.mcp_servers.local]\n{bad}"))?;
        assert!(rt.block_on(core.reload_config()).is_err());
    }
    let server = std::thread::spawn(move || -> io::Result<()> {
        for method in ["server/discover", "tools/list", "tools/call"] {
            let (socket, _) = listener.accept()?;
            http_reply(socket, method)?;
        }
        Ok(())
    });
    std::fs::write(
        config,
        format!("[extensions.mcp_servers.local]\nurl='http://{address}/mcp'"),
    )?;
    rt.block_on(core.reload_config())?;
    wait_registered(core, true)?;
    let result = invoke(core, ECHO, json!({}))?;
    assert!(matches!(result,ToolOutcome::Success{content,..} if content=="remote"));
    server.join().map_err(|_| "HTTP fixture failed")??;
    Ok(())
}

fn http_reply(mut socket: std::net::TcpStream, method: &str) -> io::Result<()> {
    use std::io::{BufRead, BufReader, Read};
    socket.set_read_timeout(Some(WAIT))?;
    let mut stream = BufReader::new(&socket);
    let mut len = 0;
    let mut version = false;
    for header in stream.by_ref().lines() {
        let line = header?.to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(size) = line.strip_prefix("content-length: ") {
            len = size.parse().map_err(io::Error::other)?;
        }
        version |= line == "mcp-protocol-version: 2026-07-28";
    }
    assert!(version);
    let mut request = vec![0; len];
    stream.read_exact(&mut request)?;
    let request: Value = serde_json::from_slice(&request)?;
    assert_eq!(request["method"], method);
    let result = match method {
        "server/discover" => {
            json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private","_meta":{"io.modelcontextprotocol/serverInfo":{"name":"remote","version":"1"}}})
        }
        "tools/list" => {
            json!({"resultType":"complete","tools":[{"name":"echo","inputSchema":{"type":"object"}}],"ttlMs":0,"cacheScope":"private"})
        }
        _ => json!({"resultType":"complete","content":[{"type":"text","text":"remote"}]}),
    };
    let response = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    )
}

fn dynamic_tools(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let alias = vela_protocol::contracts::mcp::tool_name("local", "docs.lookup");
    let _ = invoke(core, ECHO, json!({"text":"refresh"}))?;
    wait_tool(core, &alias, true)?;
    let ToolOutcome::Success {
        metadata: Some(meta),
        ..
    } = invoke(core, &alias, json!({}))?
    else {
        return Err("alias routing failed".into());
    };
    assert_eq!(meta["structuredContent"]["found"], true);
    for case in ["missing", "wrong", "error"] {
        let result = invoke(core, &alias, json!({"case":case}))?;
        let ToolOutcome::Error { message, .. } = result else {
            return Err("bad output accepted".into());
        };
        assert!(message.contains(if case == "error" {
            "remote error"
        } else {
            "outputSchema"
        }));
    }
    let _ = invoke(core, ECHO, json!({"text":"refresh"}))?;
    wait_tool(core, &alias, false)?;
    wait_registered(core, true)
}

fn browse_content(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    use vela_protocol::contracts::mcp::Browse;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let browse = |request| rt.block_on(core.browse_mcp(None, request));
    let resources = browse(Browse::Resources)?;
    assert_eq!(resources.items[0].key, "docs://intro");
    let response = invoke(
        core,
        "mcp__local__vela_read_resource",
        json!({"uri":"docs://intro"}),
    )?;
    assert!(matches!(response,ToolOutcome::Success{content,..} if content=="Read this document"));
    let prompts = browse(Browse::Prompts)?;
    assert!(prompts.items[0].arguments["topic"]);
    let prompt = |arguments| Browse::Render {
        server: "local".into(),
        name: "review".into(),
        arguments,
    };
    assert!(browse(prompt(std::collections::BTreeMap::new())).is_err());
    let expanded = browse(prompt([("topic".into(), "rust".into())].into()))?;
    assert_eq!(expanded.draft.as_deref(), Some("User: rust"));
    Ok(())
}

fn recover_catalog(core: &VelaCore) -> Result<(), Box<dyn Error>> {
    let alias = vela_protocol::contracts::mcp::tool_name("local", "docs.lookup");
    let pid = || -> Result<String, Box<dyn Error>> {
        let ToolOutcome::Success { content, .. } = invoke(core, ECHO, json!({"text":"pid"}))?
        else {
            return Err("echo missing".into());
        };
        Ok(content)
    };
    let original = pid()?;
    let _ = invoke(core, ECHO, json!({"text":"bad-refresh"}))?;
    let start = Instant::now();
    while core.mcp_diagnostics()["local"].failure.is_none() {
        if start.elapsed() > WAIT {
            return Err("missing catalog diagnostic".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = core.mcp_diagnostics()["local"].clone();
    assert_eq!(status.state, vela_core::McpServerState::Online);
    assert_eq!(status.failure, Some("tool registration"));
    assert!(status.retry_at.is_some());
    assert_eq!(pid()?, original);
    wait_tool(core, &alias, true)?;
    assert_eq!(pid()?, original);
    assert_eq!(core.mcp_diagnostics()["local"].failure, None);
    Ok(())
}

fn large_catalog(
    core: &VelaCore,
    config: &std::path::Path,
    exe: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::fs::write(
        config,
        format!(
            r"
[extensions.mcp_servers.local]
command='{exe}'
args=['--server']
[extensions.mcp_servers.bulk]
command='{exe}'
args=['--server','bulk']
",
            exe = exe.display()
        ),
    )?;
    rt.block_on(core.reload_config())?;
    wait_registered(core, true)?;
    wait_tool(core, "mcp__bulk__echo", true)?;
    for added in [true, false, true, false] {
        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let other = scope.spawn(|| {
                (0..16).all(|i| {
                    let text = i.to_string();
                    let response = invoke(core, ECHO, json!({"text":text}));
                    matches!(response, Ok(ToolOutcome::Success { content, .. }) if content == text)
                })
            });
            let result = invoke(core, "mcp__bulk__echo", json!({"text":"refresh"}))?;
            assert!(matches!(result, ToolOutcome::Success { .. }));
            wait_tool(core, "mcp__bulk__item_511", added)?;
            assert!(other.join().map_err(|_| "concurrent calls failed")?);
            Ok(())
        })?;
        let tools = core.request(ToolList::default(), WAIT)??;
        let count = tools
            .iter()
            .filter(|t| t.schema.name.starts_with("mcp__bulk__item_"))
            .count();
        assert_eq!(count, if added { 512 } else { 0 });
    }
    Ok(())
}
