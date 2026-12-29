//! Shared helpers for `DeepSeek`'s Chat Completions and Responses protocols.

use std::collections::HashSet;

use serde_json::Value as JsonValue;
use vela_protocol::ThinkingEffort;
use vela_protocol::contracts::model::ModelGenerate;

use super::ParsedStreamChunk;

pub(super) const CHAT_WEB_SEARCH: &str = "deepseek_web_search";
const LOCAL_SEARCH: &str = "search";
const WORKSPACE_SEARCH_ALIAS: &str = "workspace_search";

pub(super) const fn reasoning_effort(effort: ThinkingEffort) -> &'static str {
    match effort {
        ThinkingEffort::Off => "none",
        ThinkingEffort::Minimal | ThinkingEffort::Low => "low",
        ThinkingEffort::Medium | ThinkingEffort::High => "high",
        ThinkingEffort::XHigh | ThinkingEffort::Max => "max",
    }
}

/// Keeps `DeepSeek`'s reserved `search` name out of local function declarations and history.
pub(super) struct WorkspaceSearchAlias(String);

impl WorkspaceSearchAlias {
    pub(super) fn for_request(req: &ModelGenerate) -> Option<Self> {
        let names: HashSet<_> = req
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .chain(
                req.messages
                    .iter()
                    .flat_map(|msg| msg.tool_calls.iter().map(|call| call.name.as_str())),
            )
            .collect();
        if !names.contains(LOCAL_SEARCH) {
            return None;
        }

        let mut alias = WORKSPACE_SEARCH_ALIAS.to_owned();
        let mut suffix = 1;
        while names.contains(alias.as_str()) {
            alias = format!("{WORKSPACE_SEARCH_ALIAS}_{suffix}");
            suffix += 1;
        }
        Some(Self(alias))
    }

    pub(super) fn encode(&self, body: &mut JsonValue) {
        for tool in array_items_mut(body, "tools") {
            if tool["type"] == "function" {
                if let Some(function) = tool.get_mut("function") {
                    self.rename(function);
                } else {
                    self.rename(tool);
                }
            }
        }
        for message in array_items_mut(body, "messages") {
            for function in
                array_items_mut(message, "tool_calls").filter_map(|call| call.get_mut("function"))
            {
                self.rename(function);
            }
        }
        for item in array_items_mut(body, "input") {
            if item["type"] == "function_call" {
                self.rename(item);
            }
        }
    }

    fn rename(&self, function: &mut JsonValue) {
        if let Some(JsonValue::String(name)) = function.get_mut("name")
            && name == LOCAL_SEARCH
        {
            name.clone_from(&self.0);
        }
    }

    pub(super) fn decode(&self, chunks: &mut [ParsedStreamChunk]) {
        for chunk in chunks {
            let name = match chunk {
                ParsedStreamChunk::ToolCallDelta(call)
                | ParsedStreamChunk::ToolCallSnapshot(call) => call.name.as_mut(),
                ParsedStreamChunk::ToolCall { name, .. } => Some(name),
                _ => None,
            };
            if let Some(name) = name
                && *name == self.0
            {
                LOCAL_SEARCH.clone_into(name);
            }
        }
    }
}

fn array_items_mut<'a>(
    value: &'a mut JsonValue,
    field: &str,
) -> impl Iterator<Item = &'a mut JsonValue> {
    value
        .get_mut(field)
        .and_then(JsonValue::as_array_mut)
        .into_iter()
        .flatten()
}

#[cfg(test)]
mod tests {
    use crate::adapter::web_search::RESPONSES_WEB_SEARCH;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use vela_protocol::contracts::config::{ModelProtocol, ProtocolDialect};
    use vela_protocol::{
        ConversationMessage, JsonSchema, ModelCapabilities, ModelOptions, ModelVisibility,
        ToolArguments, ToolCall, ToolCallId, ToolResult, ToolSchema,
    };

    use super::*;
    use crate::adapter::{AdapterRequestContext, ProviderAdapter, adapter_for_request};

    const RESPONSES_URL: &str = "https://api.deepseek.com/responses";

    #[test]
    fn official_deepseek_workspace_search_alias_round_trips_without_collisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let model = "future-model";
        for (mode, schema_path, history_path, hosted_tool) in [
            (
                ModelProtocol::ChatCompletions,
                "/tools/0/function/name",
                "/messages/2/tool_calls/0/function/name",
                "deepseek_web_search",
            ),
            (
                ModelProtocol::Responses,
                "/tools/0/name",
                "/input/1/name",
                "web_search",
            ),
        ] {
            let req = workspace_search_request(model)?;
            let ctx = AdapterRequestContext {
                provider_name: "deepseek",
                wire_model_id: model,
                base_url: "https://api.deepseek.com",
                api_key: None,
                capabilities: &ModelCapabilities {
                    hosted_web_search: true,
                    ..ModelCapabilities::default()
                },
            };
            let adapter = adapter_for_request(ProtocolDialect::DeepSeek, mode, &ctx, &req);
            let body = adapter.encode_request(&ctx, &req)?.body;
            let alias = "workspace_search_1";
            assert_eq!(
                body.pointer(schema_path).and_then(JsonValue::as_str),
                Some(alias)
            );
            assert_eq!(
                body.pointer(history_path).and_then(JsonValue::as_str),
                Some(alias)
            );
            assert_eq!(body["tools"][2]["type"], hosted_tool);

            let (sse, response) = search_call_responses(mode, alias);
            for chunks in [
                adapter.decode_sse_frame(
                    None,
                    &sse.to_string(),
                    &mut crate::StreamDecodeState::default(),
                )?,
                adapter.decode_non_streaming(&response, 1)?.chunks,
            ] {
                assert!(chunks.iter().any(|chunk| matches!(chunk,
                    ParsedStreamChunk::ToolCallDelta(call) | ParsedStreamChunk::ToolCallSnapshot(call)
                    if call.name.as_deref() == Some("search"))));
            }

            let gateway = AdapterRequestContext {
                base_url: "https://gateway.example.com",
                ..ctx
            };
            let gateway = adapter_for_request(ProtocolDialect::DeepSeek, mode, &gateway, &req)
                .encode_request(&gateway, &req)?
                .body;
            assert_eq!(gateway.pointer(schema_path), Some(&json!("search")));
            assert_eq!(gateway["tools"].as_array().map(Vec::len), Some(2));
        }
        Ok(())
    }

    #[test]
    fn historical_alias_leaves_composed_schema_and_operation_unchanged()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut req = workspace_search_request("future-model")?;
        req.tools.truncate(1);
        req.tools[0].name = "files".into();
        req.tools[0].parameters_schema =
            JsonSchema::new(json!({"type":"object","properties":{"op":{"enum":["search"]}}}));
        let args = json!({"ops":[{"op":"search","id":"q","query":"search","path":"."}]});
        let id = ToolCallId::new("batch")?;
        req.messages.push(ConversationMessage::assistant(
            vec![],
            vec![ToolCall {
                id: id.clone(),
                name: "files".into(),
                arguments: ToolArguments::Valid(args.clone()),
            }],
        ));
        req.messages.push(ConversationMessage::tool_results(vec![
            ToolResult::success(id, "files", "ok", None),
        ]));
        let ctx = AdapterRequestContext {
            provider_name: "deepseek",
            wire_model_id: "future-model",
            base_url: "https://api.deepseek.com",
            api_key: None,
            capabilities: &ModelCapabilities {
                hosted_web_search: true,
                ..ModelCapabilities::default()
            },
        };
        for (mode, schema, history, old) in [
            (
                ModelProtocol::ChatCompletions,
                "/tools/0/function",
                "/messages/4/tool_calls/0/function",
                "/messages/2/tool_calls/0/function/name",
            ),
            (
                ModelProtocol::Responses,
                "/tools/0",
                "/input/3",
                "/input/1/name",
            ),
        ] {
            let adapter = adapter_for_request(ProtocolDialect::DeepSeek, mode, &ctx, &req);
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body.pointer(old), Some(&json!("workspace_search")));
            let schema = body.pointer(schema).ok_or("missing schema")?;
            assert_eq!(schema["name"], "files");
            assert_eq!(
                schema["parameters"]["properties"]["op"]["enum"][0],
                "search"
            );
            let call = body.pointer(history).ok_or("missing call")?;
            assert_eq!(call["name"], "files");
            assert_eq!(
                serde_json::from_str::<JsonValue>(call["arguments"].as_str().ok_or("args")?)?,
                args
            );
        }
        Ok(())
    }

    #[test]
    fn hosted_search_leaves_the_question_and_tool_choice_to_the_model()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut req = workspace_search_request("future-model")?;
        req.tools[1].name = "shell".into();
        req.tools[1].description = "Run a local command".into();
        for (mode, tool, field) in [
            (ModelProtocol::ChatCompletions, CHAT_WEB_SEARCH, "messages"),
            (ModelProtocol::Responses, RESPONSES_WEB_SEARCH, "input"),
        ] {
            let ctx = AdapterRequestContext {
                provider_name: "work",
                wire_model_id: "future-model",
                base_url: "https://api.deepseek.com",
                api_key: None,
                capabilities: &ModelCapabilities {
                    hosted_web_search: true,
                    ..ModelCapabilities::default()
                },
            };
            for question in [
                "我修改了联网搜索相关的实现，触发一次 告诉我最近有什么值得关注的新闻",
                "帮我重构联网搜索模块",
                "不要联网，只看本地文件",
            ] {
                req.messages = vec![ConversationMessage::user_text(question)];
                let adapter = adapter_for_request(ProtocolDialect::DeepSeek, mode, &ctx, &req);
                let body = adapter.encode_request(&ctx, &req)?.body;
                let messages = body[field].as_array().ok_or("missing messages")?;
                let user = messages.last().ok_or("missing question")?;
                assert_eq!(user["role"], "user");
                assert_eq!(user["content"], question);
                let tools = body["tools"].as_array().ok_or("missing tools")?;
                let name = |index: usize| {
                    let func = tools[index].get("function").unwrap_or(&tools[index]);
                    func["name"].as_str()
                };
                assert_eq!(tools.len(), 3);
                assert_eq!(name(0), Some(WORKSPACE_SEARCH_ALIAS));
                assert_eq!(name(1), Some("shell"));
                assert_eq!(tools[2], json!({"type": tool}));
                let prompt = body.get("instructions").unwrap_or(&messages[0]["content"]);
                let prompt = prompt.as_str().ok_or("missing system prompt")?;
                assert!(prompt.contains("Hosted web search"));
                assert!(!prompt.contains(tool));
                assert!(body.get("tool_choice").is_none());
                assert!(body.get("thinking").is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn request_policy_is_independent_of_protocol_and_local_tools()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut req = workspace_search_request("future-model")?;
        let caps = ModelCapabilities {
            hosted_web_search: true,
            ..ModelCapabilities::default()
        };
        for (dialect, protocol, base_url, path) in [
            (
                ProtocolDialect::DeepSeek,
                ModelProtocol::ChatCompletions,
                "https://api.deepseek.com",
                "/chat/completions",
            ),
            (
                ProtocolDialect::DeepSeek,
                ModelProtocol::Responses,
                "https://api.deepseek.com",
                "/responses",
            ),
            (
                ProtocolDialect::Standard,
                ModelProtocol::Responses,
                "https://api.openai.com/v1",
                "/responses",
            ),
        ] {
            let ctx = AdapterRequestContext {
                provider_name: "work",
                wire_model_id: "future-model",
                base_url,
                api_key: None,
                capabilities: &caps,
            };
            for (visibility, allowed, expected) in [
                (ModelVisibility::UserFacing, true, true),
                (ModelVisibility::UserFacing, false, false),
                (ModelVisibility::InternalSilent, true, false),
                (ModelVisibility::ConnectivityProbe, true, false),
            ] {
                req.visibility = visibility;
                req.allow_hosted_web_search = allowed;
                let adapter = adapter_for_request(dialect, protocol, &ctx, &req);
                let encoded = adapter.encode_request(&ctx, &req)?;
                assert_eq!(encoded.url, format!("{base_url}{path}"));
                let body = encoded.body;
                let tools = body["tools"].as_array().ok_or("missing local tools")?;
                assert_eq!(tools.len(), if expected { 3 } else { 2 });
                if expected {
                    let tool = if protocol == ModelProtocol::Responses {
                        "web_search"
                    } else {
                        "deepseek_web_search"
                    };
                    assert_eq!(tools[2]["type"], tool);
                } else {
                    assert!(!body.to_string().contains("Hosted web search"));
                }
                if dialect != ProtocolDialect::DeepSeek {
                    assert_eq!(tools[0]["name"], "search");
                }
                assert!(body.get("tool_choice").is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn unapproved_search_leaves_local_tools_unchanged() -> Result<(), Box<dyn std::error::Error>> {
        let req = workspace_search_request("any-model")?;
        for mode in [ModelProtocol::ChatCompletions, ModelProtocol::Responses] {
            let ctx = AdapterRequestContext {
                provider_name: "work",
                wire_model_id: &req.model_id,
                base_url: "https://api.deepseek.com",
                api_key: None,
                capabilities: &ModelCapabilities {
                    hosted_web_search: true,
                    ..ModelCapabilities::default()
                },
            };
            let disabled = AdapterRequestContext {
                capabilities: &ModelCapabilities::default(),
                ..ctx
            };
            for (dialect, request) in [
                (ProtocolDialect::Standard, &ctx),
                (ProtocolDialect::DeepSeek, &disabled),
            ] {
                let adapter = adapter_for_request(dialect, mode, request, &req);
                assert!(adapter.workspace_search_alias.is_none());
                let body = adapter.encode_request(request, &req)?.body;
                assert!(
                    body["tools"][0]["function"]["name"] == "search"
                        || body["tools"][0]["name"] == "search"
                );
                assert_eq!(body["tools"].as_array().map(Vec::len), Some(2));
            }
            for base_url in [
                "https://api.deepseek.com.example.org",
                "https://proxy.example.org/v1",
                "https://api.deepseek.com:8443",
                "https://user:pass@api.deepseek.com",
                "http://api.deepseek.com",
                "https://api.deepseek.com/v1?key=secret",
                "https://api.deepseek.com/#fragment",
                "https://api.deepseek.com/unlisted",
            ] {
                let request = AdapterRequestContext { base_url, ..ctx };
                let adapter = adapter_for_request(ProtocolDialect::DeepSeek, mode, &request, &req);
                assert!(adapter.workspace_search_alias.is_none());
                let encoded = adapter.encode_request(&request, &req)?;
                assert_ne!(encoded.url, RESPONSES_URL);
                let field = if mode == ModelProtocol::Responses {
                    "input"
                } else {
                    "messages"
                };
                assert_eq!(encoded.body[field][0]["role"], "user");
                assert_eq!(encoded.body["tools"].as_array().map(Vec::len), Some(2));
            }
            let responses = AdapterRequestContext {
                base_url: RESPONSES_URL,
                ..ctx
            };
            let route = adapter_for_request(ProtocolDialect::DeepSeek, mode, &responses, &req);
            assert_eq!(
                route.encode_request(&responses, &req)?.url == RESPONSES_URL,
                mode == ModelProtocol::Responses
            );
        }
        Ok(())
    }

    fn workspace_search_request(model: &str) -> Result<ModelGenerate, Box<dyn std::error::Error>> {
        let id = ToolCallId::new("call_previous")?;
        Ok(ModelGenerate {
            model_id: model.to_owned(),
            expected_config_revision: 1,
            system_prompt: None,
            messages: vec![
                ConversationMessage::user_text("Search the workspace"),
                ConversationMessage::assistant(
                    vec![],
                    vec![ToolCall {
                        id: id.clone(),
                        name: "search".to_owned(),
                        arguments: ToolArguments::Valid(json!({"query": "previous"})),
                    }],
                ),
                ConversationMessage::tool_results(vec![ToolResult::success(
                    id, "search", "results", None,
                )]),
            ],
            tools: ["search", "workspace_search"]
                .into_iter()
                .map(|name| ToolSchema {
                    name: name.to_owned(),
                    description: "Search workspace files".to_owned(),
                    parameters_schema: JsonSchema::new(json!({"type": "object"})),
                })
                .collect(),
            cache_hints: None,
            options: ModelOptions::default(),
            allow_hosted_web_search: true,
            visibility: ModelVisibility::UserFacing,
            cancellation: CancellationToken::new(),
        })
    }

    fn search_call_responses(mode: ModelProtocol, alias: &str) -> (JsonValue, JsonValue) {
        if mode == ModelProtocol::ChatCompletions {
            let function = json!({"name": alias, "arguments": "{}"});
            (
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_new", "function": function}]}}]}),
                json!({"choices": [{"message": {"tool_calls": [{"id": "call_new", "function": function}]}}]}),
            )
        } else {
            let response = json!({"status": "completed", "output": [{"type": "function_call", "call_id": "call_new", "name": alias, "arguments": "{}"}]});
            (
                json!({"type": "response.completed", "response": response}),
                response,
            )
        }
    }
}
