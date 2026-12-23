//! Conversion between persisted `SessionMessage` rows and provider messages.

use aish_llm::{ChatMessage, ContentBlock, ImageUrlContent, MessageContent, ToolCall};

use crate::image::image_data_url;
use crate::protocol::{MessagePart, SessionMessage, SessionToolCall};

pub fn user_message_parts(text: &str, images: &[String]) -> Vec<MessagePart> {
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(MessagePart::Text {
            text: text.to_string(),
        });
    }
    for path in images {
        parts.push(MessagePart::Image { path: path.clone() });
    }
    parts
}

/// Convert a provider message produced during a turn into a persisted row.
/// The caller/store assigns the per-session sequence.
pub fn wire_from_chat(
    message: &ChatMessage,
    turn_id: Option<String>,
    created_at: String,
) -> SessionMessage {
    let content = message
        .content
        .as_ref()
        .map(content_to_parts)
        .unwrap_or_default();
    let tool_calls = message
        .tool_calls
        .as_ref()
        .map(|calls| {
            calls
                .iter()
                .map(|call| SessionToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    SessionMessage {
        seq: 0,
        turn_id,
        role: message.role.clone(),
        content,
        tool_calls,
        tool_call_id: message.tool_call_id.clone(),
        name: message.name.clone(),
        reasoning_content: message.reasoning_content.clone(),
        created_at,
    }
}

pub fn chat_from_wire(message: &SessionMessage) -> Result<ChatMessage, String> {
    match message.role.as_str() {
        "user" | "system" => {
            let content = parts_to_content(&message.content, message.role == "system")?;
            Ok(ChatMessage {
                role: message.role.clone(),
                content,
                tool_calls: None,
                tool_call_id: None,
                name: message.name.clone(),
                reasoning_content: None,
                cache_control: None,
            })
        }
        "assistant" => {
            let content = if message.content.is_empty() {
                None
            } else {
                parts_to_content(&message.content, true)?
            };
            let tool_calls = if message.tool_calls.is_empty() {
                None
            } else {
                Some(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                            provider_metadata: None,
                        })
                        .collect(),
                )
            };
            Ok(ChatMessage {
                role: "assistant".to_string(),
                content,
                tool_calls,
                tool_call_id: None,
                name: message.name.clone(),
                reasoning_content: message.reasoning_content.clone(),
                cache_control: None,
            })
        }
        "tool" => {
            let text = message
                .content
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Text { text } => Some(text.as_str()),
                    MessagePart::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let tool_call_id = message.tool_call_id.clone().unwrap_or_default();
            Ok(ChatMessage::tool_result(tool_call_id, text))
        }
        other => Err(format!("unsupported message role: {other}")),
    }
}

pub fn history_from_wire(messages: &[SessionMessage]) -> Result<Vec<ChatMessage>, String> {
    messages.iter().map(chat_from_wire).collect()
}

fn content_to_parts(content: &MessageContent) -> Vec<MessagePart> {
    match content {
        MessageContent::Text(text) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![MessagePart::Text { text: text.clone() }]
            }
        }
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(MessagePart::Text { text: text.clone() }),
                ContentBlock::ImageUrl { image_url } => Some(MessagePart::Image {
                    path: image_url.url.clone(),
                }),
            })
            .collect(),
    }
}

fn parts_to_content(
    parts: &[MessagePart],
    no_images: bool,
) -> Result<Option<MessageContent>, String> {
    if parts.is_empty() {
        return Ok(None);
    }
    let has_image = !no_images
        && parts
            .iter()
            .any(|part| matches!(part, MessagePart::Image { .. }));
    if !has_image {
        let text = parts
            .iter()
            .filter_map(|part| match part {
                MessagePart::Text { text } => Some(text.as_str()),
                MessagePart::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(Some(MessageContent::Text(text)));
    }
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            MessagePart::Text { text } => {
                if !text.is_empty() {
                    blocks.push(ContentBlock::Text { text: text.clone() });
                }
            }
            MessagePart::Image { path } => {
                blocks.push(ContentBlock::ImageUrl {
                    image_url: ImageUrlContent {
                        url: image_data_url(path)?,
                    },
                });
            }
        }
    }
    Ok(Some(MessageContent::Blocks(blocks)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_images_roundtrip_as_content_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shot.png");
        std::fs::write(&path, b"png-bytes").unwrap();
        let msg = SessionMessage {
            seq: 1,
            turn_id: Some("t1".into()),
            role: "user".into(),
            content: user_message_parts("look", &[path.to_string_lossy().into_owned()]),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
            reasoning_content: None,
            created_at: "now".into(),
        };
        let chat = chat_from_wire(&msg).unwrap();
        assert!(chat.has_images());
        let wire = wire_from_chat(&chat, Some("t1".into()), "now".into());
        assert!(wire.content.iter().any(
            |part| matches!(part, MessagePart::Image { path } if path.starts_with("data:image/png"))
        ));
    }

    #[test]
    fn tool_calls_and_results_roundtrip_with_ids() {
        let assistant = ChatMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: "{\"command\":\"pwd\"}".into(),
                provider_metadata: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: Some("thinking".into()),
            cache_control: None,
        };
        let wire = wire_from_chat(&assistant, Some("t1".into()), "now".into());
        let back = chat_from_wire(&wire).unwrap();
        assert_eq!(back.tool_calls.unwrap()[0].id, "call-1");
        assert_eq!(back.reasoning_content.as_deref(), Some("thinking"));

        let result = ChatMessage::tool_result("call-1", "output");
        let wire = wire_from_chat(&result, Some("t1".into()), "now".into());
        let back = chat_from_wire(&wire).unwrap();
        assert_eq!(back.role, "tool");
        assert_eq!(back.tool_call_id.as_deref(), Some("call-1"));
    }
}
