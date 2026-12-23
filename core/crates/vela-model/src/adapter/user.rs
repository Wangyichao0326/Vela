//! Encode user turns without flattening interleaved text and image parts.

use serde_json::{Value, json};
use vela_protocol::{ContentPart, ConversationMessage, ImageInput};

#[derive(Clone, Copy)]
pub(super) enum Format {
    Chat,
    Responses,
    Anthropic,
    Gemini,
}

pub(super) fn openai_content(msg: &ConversationMessage, format: Format) -> Value {
    if msg.has_image() {
        Value::Array(blocks(msg, format))
    } else {
        Value::String(msg.plain_text())
    }
}

pub(super) fn blocks(msg: &ConversationMessage, format: Format) -> Vec<Value> {
    msg.parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Thinking { .. } => None,
            ContentPart::Text(text) if text.trim().is_empty() => None,
            ContentPart::Text(text) => Some(match format {
                Format::Chat | Format::Anthropic => json!({"type": "text", "text": text}),
                Format::Responses => json!({"type": "input_text", "text": text}),
                Format::Gemini => json!({"text": text}),
            }),
            ContentPart::Image(image) => Some(image_block(image, format)),
        })
        .collect()
}

fn image_block(image: &ImageInput, format: Format) -> Value {
    let mime = &image.media_type;
    let data = &image.data;
    match format {
        Format::Chat => json!({
            "type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}
        }),
        Format::Responses => json!({
            "type": "input_image", "image_url": format!("data:{mime};base64,{data}")
        }),
        Format::Anthropic => json!({
            "type": "image", "source": {"type": "base64", "media_type": mime, "data": data}
        }),
        Format::Gemini => json!({"inlineData": {"mimeType": mime, "data": data}}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{AdapterRequestContext, ProviderAdapter, adapter_for_request};
    use vela_protocol::contracts::{
        config::{ModelProtocol, ProtocolDialect},
        model::ModelGenerate,
    };
    use vela_protocol::{
        CancellationToken, Modality, ModelCapabilities, ModelOptions, ModelVisibility,
    };

    fn image_request() -> ModelGenerate {
        let image = ImageInput {
            media_type: "image/jpeg".into(),
            data: "YWJj".into(),
            width: 2,
            height: 1,
        };
        ModelGenerate {
            model_id: "vision".into(),
            expected_config_revision: 1,
            system_prompt: None,
            messages: vec![ConversationMessage::user_parts(vec![
                ContentPart::Text("before".into()),
                ContentPart::Image(image.clone()),
                ContentPart::Text(" ".into()),
                ContentPart::Image(image),
                ContentPart::Text("after".into()),
            ])],
            tools: vec![],
            cache_hints: None,
            allow_hosted_web_search: true,
            visibility: ModelVisibility::UserFacing,
            options: ModelOptions::default(),
            cancellation: CancellationToken::new(),
        }
    }

    #[test]
    fn interleaves_user_text_and_images_on_every_wire_format()
    -> Result<(), vela_protocol::SystemError> {
        let req = image_request();
        let ctx = AdapterRequestContext {
            provider_name: "mock",
            wire_model_id: "vision",
            base_url: "https://example.test",
            api_key: None,
            capabilities: &ModelCapabilities {
                input_modalities: vec![Modality::Text, Modality::Image],
                hosted_web_search: true,
                ..ModelCapabilities::default()
            },
        };
        let url = "data:image/jpeg;base64,YWJj";
        for (protocol, path, expected) in [
            (
                ModelProtocol::ChatCompletions,
                "/messages/0/content",
                json!({"type":"image_url","image_url":{"url":url}}),
            ),
            (
                ModelProtocol::Responses,
                "/input/0/content",
                json!({"type":"input_image","image_url":url}),
            ),
            (
                ModelProtocol::Messages,
                "/messages/0/content",
                json!({"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"YWJj"}}),
            ),
            (
                ModelProtocol::GenerateContent,
                "/contents/0/parts",
                json!({"inlineData":{"mimeType":"image/jpeg","data":"YWJj"}}),
            ),
        ] {
            let encoded = adapter_for_request(ProtocolDialect::Standard, protocol, &ctx, &req)
                .encode_request(&ctx, &req)?;
            assert!(!format!("{encoded:?}").contains("YWJj"));
            let parts = encoded.body.pointer(path).unwrap_or(&Value::Null);
            assert_eq!(parts[0]["text"], "before");
            assert_eq!(parts[1], expected);
            assert_eq!(parts[2], expected);
            assert_eq!(parts[3]["text"], "after");
        }
        let chat = AdapterRequestContext {
            provider_name: "deepseek",
            wire_model_id: "future-chat",
            base_url: "https://api.deepseek.com",
            ..ctx
        };
        let encoded = adapter_for_request(
            ProtocolDialect::DeepSeek,
            ModelProtocol::ChatCompletions,
            &chat,
            &req,
        )
        .encode_request(&chat, &req)?;
        assert_eq!(encoded.body["model"], "future-chat");
        // The official route prepends its hosted-search system message.
        let parts = &encoded.body["messages"][1]["content"];
        assert_eq!(parts[0]["text"], "before");
        assert_eq!(parts[1]["image_url"]["url"], url);
        assert_eq!(parts[2]["image_url"]["url"], url);
        assert_eq!(parts[3]["text"], "after");
        Ok(())
    }
}
