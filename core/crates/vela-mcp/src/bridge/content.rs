//! User-driven browsing and profile-scoped resource tools.

use super::Servers;
use rmcp::{
    Peer, RoleClient,
    model::{GetPromptRequestParams, ReadResourceRequestParams, ResourceContents},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use vela_protocol::contracts::mcp::{Browse, Item, McpBrowse, Page, tool_prefix};
use vela_protocol::{JsonSchema, ModelFacingError, ToolOutcome, ToolSchema};

type Client = Peer<RoleClient>;
const LIMIT: usize = 32 * 1024;

#[derive(Clone)]
pub(crate) enum Target {
    Tool(String, Option<std::sync::Arc<jsonschema::Validator>>),
    List,
    Read,
}

pub(super) fn resource_tools(
    server: &str,
    names: &mut BTreeMap<String, Target>,
    next: &mut BTreeMap<String, ToolSchema>,
) {
    let prefix = tool_prefix(server);
    for (method, target, description, properties, required) in [
        (
            "vela_list_resources",
            Target::List,
            "List MCP resources without reading them",
            json!({}),
            json!([]),
        ),
        (
            "vela_read_resource",
            Target::Read,
            "Read a text resource from the MCP server by URI",
            json!({"uri":{"type":"string","minLength":1}}),
            json!(["uri"]),
        ),
    ] {
        let name = format!("{prefix}{method}");
        names.insert(name.clone(), target);
        let parameters_schema = JsonSchema::new(json!({
            "type":"object",
            "properties":properties,
            "required":required,
            "additionalProperties":false,
        }));
        next.insert(
            name.clone(),
            ToolSchema {
                name,
                description: format!("{description} ({server})"),
                parameters_schema,
            },
        );
    }
}

pub(super) async fn resource_call(
    peer: &Client,
    target: &Target,
    args: &serde_json::Map<String, Value>,
) -> ToolOutcome {
    let result = match target {
        Target::List => peer
            .list_all_resources_with_max_pages(32)
            .await
            .map(|list| {
                list.items
                    .into_iter()
                    .map(|r| {
                        json!({"name":r.name,"uri":r.uri,"description":r.description}).to_string()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
        Target::Read => {
            let Some(uri) = args.get("uri").and_then(Value::as_str) else {
                return ModelFacingError::invalid_tool_args("missing resource URI").into();
            };
            peer.read_resource(ReadResourceRequestParams::new(uri))
                .await
                .map(|r| {
                    r.contents
                        .into_iter()
                        .map(|part| match part {
                            ResourceContents::TextResourceContents { text, .. } => text,
                            _ => "[binary resource omitted]".into(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
        }
        Target::Tool(..) => {
            return ModelFacingError::tool_not_found("invalid resource operation").into();
        }
    };
    let Ok(mut content) = result else {
        return ModelFacingError::tool_exec_failed("MCP resource request failed", false).into();
    };
    if content.len() > LIMIT {
        content.truncate(content.floor_char_boundary(LIMIT));
        content.push_str("\n[truncated]");
    }
    ToolOutcome::Success {
        report: None,
        content,
        metadata: None,
    }
}

pub(crate) async fn browse(peers: &Servers, cmd: McpBrowse) -> Result<Page, &'static str> {
    let prompts = !matches!(cmd.request, Browse::Resources);
    let clients: Vec<_> = peers
        .read()
        .await
        .iter()
        .filter_map(|(server, c)| {
            let caps = &c.peer.peer_info()?.capabilities;
            let prefix = tool_prefix(server);
            let available = if prompts {
                caps.prompts.is_some() && cmd.filter.allows(&format!("{prefix}vela_get_prompt"))
            } else {
                caps.resources.is_some()
                    && cmd.filter.allows(&format!("{prefix}vela_read_resource"))
                    && cmd.filter.allows(&format!("{prefix}vela_list_resources"))
            };
            available.then(|| (server.clone(), c.peer.clone()))
        })
        .collect();
    if let Browse::Render {
        server,
        name,
        arguments,
    } = cmd.request
    {
        let (_, client) = clients
            .into_iter()
            .find(|(s, _)| s == &server)
            .ok_or("prompt service unavailable")?;
        let draft = render(&client, &name, arguments).await?;
        return Ok(Page {
            draft: Some(draft),
            ..Page::default()
        });
    }
    let mut tasks = tokio::task::JoinSet::new();
    for (server, client) in clients {
        tasks.spawn(async move {
            let result =
                tokio::time::timeout(Duration::from_secs(8), list(&client, &server, prompts)).await;
            (server, result)
        });
    }
    let mut page = Page::default();
    while let Some(result) = tasks.join_next().await {
        let (server, items) = result.map_err(|_| "MCP listing failed")?;
        if let Ok(Ok(items)) = items {
            page.items.extend(items);
        } else {
            page.failed.push(server);
        }
    }
    page.items
        .sort_by(|a, b| (&a.server, &a.key).cmp(&(&b.server, &b.key)));
    page.failed.sort();
    Ok(page)
}

async fn list(
    client: &Client,
    server: &str,
    prompts: bool,
) -> Result<Vec<Item>, rmcp::ServiceError> {
    if prompts {
        Ok(client
            .list_all_prompts_with_max_pages(32)
            .await?
            .items
            .into_iter()
            .map(|p| Item {
                server: server.into(),
                key: p.name,
                description: p.description.unwrap_or_default(),
                arguments: p
                    .arguments
                    .unwrap_or_default()
                    .into_iter()
                    .map(|a| (a.name, a.required.unwrap_or(false)))
                    .collect(),
            })
            .collect())
    } else {
        Ok(client
            .list_all_resources_with_max_pages(32)
            .await?
            .items
            .into_iter()
            .map(|r| Item {
                server: server.into(),
                key: r.uri,
                description: r.description.unwrap_or(r.name),
                arguments: BTreeMap::new(),
            })
            .collect())
    }
}

async fn render(
    client: &Client,
    name: &str,
    args: BTreeMap<String, String>,
) -> Result<String, &'static str> {
    let prompts = client
        .list_all_prompts_with_max_pages(32)
        .await
        .map_err(|_| "prompts/list failed")?;
    let prompt = prompts
        .items
        .into_iter()
        .find(|p| p.name == name)
        .ok_or("unknown prompt")?;
    let specs = prompt.arguments.unwrap_or_default();
    if specs
        .iter()
        .any(|a| a.required == Some(true) && args.get(&a.name).is_none_or(|s| s.trim().is_empty()))
        || args.keys().any(|key| !specs.iter().any(|a| &a.name == key))
    {
        return Err("missing required or unexpected prompt argument");
    }
    let params = GetPromptRequestParams::new(name).with_arguments(
        args.into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect(),
    );
    let response = client
        .get_prompt(params)
        .await
        .map_err(|_| "prompts/get failed")?;
    let mut draft = String::new();
    for msg in response.messages {
        let block = msg
            .content
            .as_text()
            .ok_or("only text prompts are supported")?;
        let role = match msg.role {
            rmcp::model::Role::User => "User",
            rmcp::model::Role::Assistant => "Assistant",
        };
        if !draft.is_empty() {
            draft.push_str("\n\n");
        }
        draft.push_str(role);
        draft.push_str(": ");
        draft.extend(
            block
                .text
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
        );
        if draft.len() > LIMIT {
            return Err("expanded prompt exceeds 32 KiB");
        }
    }
    if draft.is_empty() {
        return Err("empty prompt");
    }
    Ok(draft)
}
