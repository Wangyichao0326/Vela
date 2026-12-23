//! MCP transports, schema translation and bounded model-facing results.

use super::Servers;
use rmcp::model::{CallToolRequestParams, CallToolResult, Tool};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, model::ProtocolVersion,
    service::RunningService, transport::TokioChildProcess,
};
use std::{collections::BTreeMap, process::Stdio, time::Duration};
use tokio::process::Command;
use vela_protocol::contracts::tool::ToolInvoke;
use vela_protocol::{JsonSchema, ModelFacingError, ToolOutcome, ToolSchema};

use rmcp::transport::{
    StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
};
use vela_protocol::contracts::mcp::McpServerConfig;

pub(super) struct Handler(pub std::sync::Arc<tokio::sync::Notify>);

impl rmcp::ClientHandler for Handler {
    async fn on_tool_list_changed(&self, _context: rmcp::service::NotificationContext<RoleClient>) {
        self.0.notify_one();
    }
}

pub(super) async fn connect(
    handler: Handler,
    config: &McpServerConfig,
) -> Result<
    (
        RunningService<RoleClient, Handler>,
        Option<rmcp::service::Subscription>,
    ),
    &'static str,
> {
    let mode = ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    };
    let service = if let Some(url) = &config.url {
        let mut options = StreamableHttpClientTransportConfig::with_uri(url.clone())
            .max_json_response_size(4 * 1024 * 1024)
            .max_sse_event_size(4 * 1024 * 1024);
        if let Some(key) = &config.bearer_token_env {
            let token = std::env::var(key)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .ok_or("missing bearer token")?;
            options = options.auth_header(token);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "HTTP client")?;
        handler
            .serve_with_lifecycle(
                StreamableHttpClientTransport::with_client(client, options),
                mode,
            )
            .await
    } else {
        let transport = stdio(
            config.command.clone(),
            config.args.clone(),
            config.env.clone(),
        )?;
        handler.serve_with_lifecycle(transport, mode).await
    }
    .map_err(|_| "protocol negotiation")?;
    let listen = service.peer_info().is_some_and(|info| {
        !info.protocol_version.has_initialize()
            && info
                .capabilities
                .tools
                .as_ref()
                .is_some_and(|tools| tools.list_changed == Some(true))
    });
    let stream = if listen {
        Some(
            service
                .listen(
                    rmcp::model::SubscriptionFilter::builder()
                        .tools_list_changed()
                        .build(),
                )
                .await
                .map_err(|_| "subscriptions/listen")?,
        )
    } else {
        None
    };
    Ok((service, stream))
}

fn stdio(
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
) -> Result<TokioChildProcess, &'static str> {
    let mut cmd = Command::new(command);
    cmd.kill_on_drop(true).args(args).env_clear();
    for key in [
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
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.envs(env);
    let (transport, _) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::null())
        .max_line_length(4 * 1024 * 1024)
        .spawn()
        .map_err(|_| "spawn")?;
    Ok(transport)
}

pub(super) fn schema(server: &str, tool: &Tool) -> Option<ToolSchema> {
    if tool.name.is_empty() {
        return None;
    }
    let name = vela_protocol::contracts::mcp::tool_name(server, &tool.name);
    Some(ToolSchema {
        name,
        description: tool
            .description
            .as_deref()
            .unwrap_or(&tool.name)
            .chars()
            .take(1024)
            .collect(),
        parameters_schema: JsonSchema::new(serde_json::Value::Object((*tool.input_schema).clone())),
    })
}

pub(crate) async fn invoke(peers: &Servers, call: ToolInvoke) -> ToolOutcome {
    tokio::select! {
        biased;
        () = call.cancellation.cancelled() => ModelFacingError::tool_cancelled("MCP call cancelled").into(),
        () = tokio::time::sleep(Duration::from_millis(call.timeout_ms)) => ModelFacingError::tool_timed_out("MCP call timed out").into(),
        result = request(peers, &call.tool_name, call.arguments) => result,
    }
}

async fn request(peers: &Servers, name: &str, arguments: serde_json::Value) -> ToolOutcome {
    // Never wait on one server's registration while holding the global directory.
    let connection = peers
        .read()
        .await
        .values()
        .find(|c| name.starts_with(&c.prefix))
        .cloned();
    let Some(connection) = connection else {
        return ModelFacingError::tool_not_found("MCP server unavailable").into();
    };
    let Some(target) = connection.names.read().await.get(name).cloned() else {
        return ModelFacingError::tool_not_found("MCP tool unavailable").into();
    };
    let serde_json::Value::Object(args) = arguments else {
        return ModelFacingError::invalid_tool_args("MCP arguments must be an object").into();
    };
    match target {
        super::content::Target::Tool(name, validator) => {
            let params = CallToolRequestParams::new(name).with_arguments(args);
            connection.peer.call_tool(params).await.map_or_else(
                |_| ModelFacingError::tool_exec_failed("MCP request failed", false).into(),
                |reply| convert(reply, validator.as_deref()),
            )
        }
        other => super::content::resource_call(&connection.peer, &other, &args).await,
    }
}

fn convert(reply: CallToolResult, validator: Option<&jsonschema::Validator>) -> ToolOutcome {
    if reply.is_error != Some(true)
        && let Some(schema) = validator
        && reply
            .structured_content
            .as_ref()
            .is_none_or(|value| !schema.is_valid(value))
    {
        return ModelFacingError::tool_exec_failed(
            "MCP structuredContent missing or inconsistent with outputSchema",
            false,
        )
        .into();
    }
    let mut parts: Vec<_> = reply
        .content
        .iter()
        .filter_map(|part| part.as_text().map(|t| t.text.clone()))
        .collect();
    let omitted = parts.len() < reply.content.len();
    let mut metadata = None;
    if let Some(structured) = reply.structured_content {
        let json = structured.to_string();
        if json.len() <= 32768 {
            metadata = Some(serde_json::json!({"structuredContent":structured}));
        }
        if !parts.contains(&json) {
            parts.push(json);
        }
    }
    if omitted {
        parts.push("[non-text MCP content omitted]".to_owned());
    }
    let mut content = parts.join("\n");
    if content.len() > 32_768 {
        content.truncate(content.floor_char_boundary(32_768));
        content.push_str("\n[truncated]");
    }
    if reply.is_error == Some(true) {
        return ModelFacingError::tool_exec_failed(content, false).into();
    }
    ToolOutcome::Success {
        report: None,
        content,
        metadata,
    }
}
