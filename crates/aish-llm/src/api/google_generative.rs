//! Google Gemini native API dialect (`:generateContent` / `:streamGenerateContent`).
//!
//! This module owns the wire-format translation between AISH's provider-neutral
//! message/stream types and the Gemini REST API. The rest of the app keeps
//! consuming the same `LlmResponse` / OpenAI-shaped SSE that the other dialects
//! produce.

use std::collections::HashMap;
use std::time::Duration;

use aish_core::{AishError, ReasoningEffort};
use reqwest::Client;
use serde_json::{json, Map, Value};

use crate::client::LlmResponse;
use crate::openai_sse_bridge::translate_google_sse_stream;
use crate::types::{ChatMessage, ContentBlock, MessageContent, ToolSpec};

use super::{
    body_mentions_reasoning_field, format_http_error, is_retryable_network_err,
    is_retryable_status, retry_backoff_delay, StreamContext, MAX_HTTP_RETRIES,
};

/// Resolve the native Gemini URL for a request.
///
/// `api_base` is accepted as the host root, with `/v1beta`, or with the
/// OpenAI-compatible `/v1beta/openai` suffix (which is normalised back to the
/// native base). Model prefixes (`google/`, `models/`) are stripped.
pub(crate) fn resolve_google_url(api_base: &str, model: &str, stream: bool) -> String {
    let mut base = api_base.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        base = "https://generativelanguage.googleapis.com".to_string();
    }
    if base.ends_with("/v1beta/openai") {
        base.truncate(base.len() - "/openai".len());
    }
    let base = if base.ends_with("/v1beta") {
        base
    } else {
        format!("{base}/v1beta")
    };
    let model = strip_google_model_prefix(model);
    let action = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    format!("{base}/models/{model}:{action}")
}

fn strip_google_model_prefix(model: &str) -> &str {
    let model = model.trim();
    let model = model.strip_prefix("google/").unwrap_or(model);
    model.strip_prefix("models/").unwrap_or(model)
}

/// OpenClaw-style compatibility flag: some non-Gemini models routed
/// through the Gemini API require a function-call id.
fn requires_google_tool_call_id(model: &str) -> bool {
    let model = strip_google_model_prefix(model);
    model.starts_with("claude-") || model.starts_with("gpt-oss-")
}

fn sanitize_google_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn google_tool_call_id(response_id: &str, index: usize) -> String {
    format!("google-{response_id}-{index}")
}

/// Build a non-streaming / streaming Gemini request body.
fn build_request_body(
    model: &str,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    reasoning: ReasoningEffort,
) -> Result<Value, AishError> {
    let include_ids = requires_google_tool_call_id(model);
    let (system, contents) = convert_messages(messages, include_ids);
    let mut body = json!({ "contents": contents });

    if let Some(system) = system {
        body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
    }

    if let Some(tools) = tools {
        if !tools.is_empty() {
            body["tools"] = convert_tools(tools);
        }
    }

    let mut generation = Map::new();
    if let Some(temp) = temperature {
        generation.insert("temperature".into(), json!(temp));
    }
    if let Some(max) = max_tokens.filter(|m| *m > 0) {
        generation.insert("maxOutputTokens".into(), json!(max));
    }
    if let Some(thinking) = google_thinking_config(model, reasoning) {
        generation.insert("thinkingConfig".into(), thinking);
    }
    if !generation.is_empty() {
        body["generationConfig"] = Value::Object(generation);
    }

    Ok(body)
}

fn convert_tools(tools: &[ToolSpec]) -> Value {
    let declarations: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.function.name,
                "description": tool.function.description,
                "parametersJsonSchema": tool.function.parameters,
            })
        })
        .collect();
    json!([{ "functionDeclarations": declarations }])
}

/// Convert an AISH image attachment into a native Gemini part.
///
/// The shell's screenshot path produces data URLs, which map directly to
/// `inlineData`. Remote HTTP(S) URLs are passed through as `fileData`; the
/// native API fetches those only when the URL is a File API / GCS resource.
fn google_image_part(url: &str) -> Option<Value> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        if data.is_empty() || !meta.contains(";base64") {
            return None;
        }
        let mime = meta
            .split(';')
            .next()
            .filter(|mime| mime.starts_with("image/"))
            .unwrap_or("image/png");
        return Some(json!({
            "inlineData": { "mimeType": mime, "data": data },
        }));
    }
    if url.starts_with("https://") || url.starts_with("http://") {
        let Some(mime) = image_mime_from_url(url) else {
            return Some(json!({
                "text": "[image omitted: could not determine image type]",
            }));
        };
        return Some(json!({
            "fileData": {
                "mimeType": mime,
                "fileUri": url,
            },
        }));
    }
    None
}

/// Canonical extension-to-MIME resolver for remote image URLs. Returns `None`
/// when the URL does not establish a supported media type; callers must not
/// silently assume JPEG.
fn image_mime_from_url(url: &str) -> Option<&'static str> {
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".png") {
        Some("image/png")
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if path.ends_with(".webp") {
        Some("image/webp")
    } else if path.ends_with(".gif") {
        Some("image/gif")
    } else if path.ends_with(".heic") {
        Some("image/heic")
    } else if path.ends_with(".heif") {
        Some("image/heif")
    } else {
        None
    }
}

fn convert_messages(messages: &[ChatMessage], include_ids: bool) -> (Option<String>, Vec<Value>) {
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for msg in messages {
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                tool_names.insert(call.id.clone(), call.name.clone());
            }
        }
    }

    let mut system_parts: Vec<String> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut i = 0;

    while i < messages.len() {
        let msg = &messages[i];
        match msg.role.as_str() {
            "system" => {
                if let Some(text) = msg.content.as_ref().and_then(|c| c.to_text()) {
                    if !text.trim().is_empty() {
                        system_parts.push(text.to_string());
                    }
                }
                i += 1;
            }
            "user" => {
                let mut parts: Vec<Value> = Vec::new();
                match msg.content.as_ref() {
                    Some(MessageContent::Text(text)) if !text.trim().is_empty() => {
                        parts.push(json!({ "text": text }));
                    }
                    Some(MessageContent::Blocks(blocks)) => {
                        for block in blocks {
                            match block {
                                ContentBlock::Text { text } => {
                                    if !text.trim().is_empty() {
                                        parts.push(json!({ "text": text }));
                                    }
                                }
                                ContentBlock::ImageUrl { image_url } => {
                                    if let Some(part) = google_image_part(&image_url.url) {
                                        parts.push(part);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if parts.is_empty() {
                    parts.push(json!({ "text": " " }));
                }
                contents.push(json!({
                    "role": "user",
                    "parts": parts,
                }));
                i += 1;
            }
            "assistant" => {
                let mut parts: Vec<Value> = Vec::new();
                if let Some(text) = msg.content.as_ref().and_then(|c| c.to_text()) {
                    if !text.trim().is_empty() {
                        parts.push(json!({ "text": text }));
                    }
                }
                // Do not replay reasoning text: Gemini thought parts need a
                // provider signature, which AISH does not retain yet. The
                // response path still surfaces thinking as `reasoning_content`.
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        let args: Value =
                            serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                        let mut function_call = json!({
                            "name": call.name,
                            "args": args,
                        });
                        if include_ids {
                            function_call["id"] = json!(sanitize_google_tool_call_id(&call.id));
                        }
                        let signature = call
                            .provider_metadata
                            .as_ref()
                            .and_then(|metadata| metadata.get("google"))
                            .and_then(|google| google.get("thoughtSignature"))
                            .and_then(|signature| signature.as_str());
                        let mut part = json!({ "functionCall": function_call });
                        if let Some(signature) = signature {
                            part["thoughtSignature"] = json!(signature);
                        }
                        parts.push(part);
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
                i += 1;
            }
            "tool" => {
                let mut parts: Vec<Value> = Vec::new();
                while i < messages.len() && messages[i].role == "tool" {
                    let tool_msg = &messages[i];
                    let text = tool_msg
                        .content
                        .as_ref()
                        .and_then(|c| c.to_text())
                        .unwrap_or_default();
                    let name = tool_msg
                        .tool_call_id
                        .as_ref()
                        .and_then(|id| tool_names.get(id))
                        .cloned()
                        .or_else(|| tool_msg.name.clone())
                        .unwrap_or_else(|| "unknown".to_string());
                    let mut function_response = json!({
                        "name": name,
                        "response": { "output": text },
                    });
                    if include_ids {
                        if let Some(id) = tool_msg.tool_call_id.as_deref() {
                            function_response["id"] = json!(sanitize_google_tool_call_id(id));
                        }
                    }
                    parts.push(json!({ "functionResponse": function_response }));
                    i += 1;
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "user", "parts": parts }));
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };
    (system, contents)
}

fn google_thinking_config(model: &str, reasoning: ReasoningEffort) -> Option<Value> {
    if reasoning.is_auto() {
        return None;
    }
    let model = strip_google_model_prefix(model);
    if model.contains("gemini-3") {
        let level = match reasoning {
            ReasoningEffort::Auto => return None,
            ReasoningEffort::Off | ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => "high",
        };
        return Some(json!({ "thinkingLevel": level }));
    }
    let budget = match reasoning {
        ReasoningEffort::Auto => return None,
        ReasoningEffort::Off => 0,
        ReasoningEffort::Minimal => 1024,
        ReasoningEffort::Low => 2048,
        ReasoningEffort::Medium => 4096,
        ReasoningEffort::High => 8192,
        ReasoningEffort::XHigh => 16384,
        ReasoningEffort::Max => 24576,
    };
    Some(json!({ "thinkingBudget": budget }))
}

pub(crate) fn map_google_finish_reason(reason: &str) -> &'static str {
    match reason {
        "MAX_TOKENS" | "CONTINUATION" => "length",
        "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION"
        | "IMAGE_OTHER"
        | "LANGUAGE"
        | "MALFORMED_FUNCTION_CALL"
        | "TOO_MANY_TOOL_CALLS"
        | "UNEXPECTED_TOOL_CALL" => "content_filter",
        "STOP" | "" => "stop",
        _ => "stop",
    }
}

fn google_usage(response: &Value) -> Option<Value> {
    let usage = response.get("usageMetadata")?;
    let prompt_tokens = usage
        .get("promptTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let completion_tokens = usage
        .get("candidatesTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        + usage
            .get("thoughtsTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
    let cached_tokens = usage
        .get("cachedContentTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if prompt_tokens == 0 && completion_tokens == 0 {
        return None;
    }
    let mut out = json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
    });
    if cached_tokens > 0 {
        out["prompt_tokens_details"] = json!({ "cached_tokens": cached_tokens });
    }
    Some(out)
}

fn parse_google_parts(response: &Value) -> (String, Option<String>, Vec<Value>) {
    let response_id = uuid::Uuid::new_v4().to_string();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    let parts = response
        .get("candidates")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array());

    if let Some(parts) = parts {
        for part in parts {
            if let Some(chunk) = part.get("text").and_then(|t| t.as_str()) {
                if part
                    .get("thought")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    reasoning.push_str(chunk);
                } else {
                    text.push_str(chunk);
                }
            }
            if let Some(call) = part.get("functionCall") {
                if let Some(name) = call.get("name").and_then(|n| n.as_str()) {
                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                    let arguments = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                    let provided = call.get("id").and_then(|id| id.as_str()).unwrap_or("");
                    let id = if provided.is_empty() {
                        google_tool_call_id(&response_id, tool_calls.len())
                    } else {
                        provided.to_string()
                    };
                    let mut tool_call = json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments,
                        },
                    });
                    if let Some(signature) = part.get("thoughtSignature").and_then(|s| s.as_str()) {
                        tool_call["provider_metadata"] =
                            json!({ "google": { "thoughtSignature": signature } });
                    }
                    tool_calls.push(tool_call);
                }
            }
        }
    }

    let reasoning = if reasoning.is_empty() {
        None
    } else {
        Some(reasoning)
    };
    (text, reasoning, tool_calls)
}

fn google_finish_reason(response: &Value, has_tool_calls: bool) -> &'static str {
    let blocked = response
        .get("promptFeedback")
        .and_then(|p| p.get("blockReason"))
        .and_then(|b| b.as_str())
        .is_some_and(|reason| !reason.is_empty());
    if blocked
        && response
            .get("candidates")
            .and_then(|c| c.as_array())
            .is_none_or(|candidates| candidates.is_empty())
    {
        return "content_filter";
    }
    let reason = response
        .get("candidates")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .and_then(|c| c.get("finishReason"))
        .and_then(|r| r.as_str())
        .unwrap_or("");
    let mapped = map_google_finish_reason(reason);
    if has_tool_calls && mapped == "stop" {
        "tool_calls"
    } else {
        mapped
    }
}

fn google_response_to_openai_json(response: &Value) -> Value {
    let (content, reasoning, tool_calls) = parse_google_parts(response);
    let finish_reason = google_finish_reason(response, !tool_calls.is_empty());

    let mut message = json!({ "role": "assistant" });
    if !content.is_empty() {
        message["content"] = json!(content);
    }
    if let Some(reasoning) = reasoning {
        message["reasoning_content"] = json!(reasoning);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }

    let mut out = json!({
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }]
    });
    if let Some(usage) = google_usage(response) {
        out["usage"] = usage;
    }
    out
}

pub async fn stream(
    ctx: &StreamContext,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    stream: bool,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    reasoning: ReasoningEffort,
) -> Result<LlmResponse, AishError> {
    let model = ctx.resolved_model();
    let mut body = build_request_body(&model, messages, tools, temperature, max_tokens, reasoning)?;
    let url = resolve_google_url(&ctx.api_base, &model, stream);
    let http = Client::new();
    let mut last_err: Option<AishError> = None;

    for attempt in 0..=MAX_HTTP_RETRIES {
        if attempt > 0 {
            let delay = retry_backoff_delay(attempt);
            tracing::warn!(
                "Retrying Google Gemini request (attempt {}/{}) after {:?}",
                attempt + 1,
                MAX_HTTP_RETRIES + 1,
                delay
            );
            tokio::time::sleep(delay).await;
        }

        let mut request = http
            .post(&url)
            .header("x-goog-api-key", &ctx.api_key)
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(120));
        if stream {
            request = request.header("Accept", "text/event-stream");
        }

        let resp = match request.json(&body).send().await {
            Ok(resp) => resp,
            Err(err) if is_retryable_network_err(&err) => {
                last_err = Some(AishError::Llm(err.to_string()));
                continue;
            }
            Err(err) => return Err(AishError::Llm(err.to_string())),
        };

        let status = resp.status();
        if status.is_success() {
            if stream {
                return Ok(LlmResponse::Stream(translate_google_sse_stream(resp)));
            }
            let json_body: Value = resp
                .json()
                .await
                .map_err(|e| AishError::Llm(e.to_string()))?;
            return Ok(LlmResponse::Json(google_response_to_openai_json(
                &json_body,
            )));
        }

        let text = resp.text().await.unwrap_or_default();
        if status.as_u16() == 400
            && !reasoning.is_auto()
            && attempt < MAX_HTTP_RETRIES
            && body_mentions_reasoning_field(&text)
        {
            if let Some(generation) = body
                .get_mut("generationConfig")
                .and_then(|g| g.as_object_mut())
            {
                if generation.remove("thinkingConfig").is_some() {
                    tracing::warn!(
                        error = %text.trim(),
                        "Google Gemini rejected thinking settings; retrying without them"
                    );
                    continue;
                }
            }
        }
        if is_retryable_status(status) && attempt < MAX_HTTP_RETRIES {
            last_err = Some(AishError::Llm(format_http_error(
                &ctx.api_base,
                status,
                &text,
            )));
            continue;
        }
        return Err(AishError::Llm(format_http_error(
            &ctx.api_base,
            status,
            &text,
        )));
    }

    Err(last_err.unwrap_or_else(|| AishError::Llm("Request failed after retries".into())))
}

pub async fn test_connection(ctx: &StreamContext) -> Result<(), String> {
    if ctx.api_key.trim().is_empty() {
        return Err("API key is required".to_string());
    }
    let model = ctx.resolved_model();
    let body = build_request_body(
        &model,
        &[ChatMessage::user("Hi")],
        None,
        None,
        Some(16),
        ReasoningEffort::Auto,
    )
    .map_err(|e| e.to_string())?;
    let url = resolve_google_url(&ctx.api_base, &model, false);
    let resp = Client::new()
        .post(&url)
        .header("x-goog-api-key", &ctx.api_key)
        .header("Content-Type", "application/json")
        .timeout(Duration::from_secs(30))
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(format_http_error(&ctx.api_base, status, &text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FunctionSpec, ToolCall, ToolSpec};

    fn tool(name: &str) -> ToolSpec {
        ToolSpec {
            r#type: "function".into(),
            function: FunctionSpec {
                name: name.into(),
                description: format!("{name} tool"),
                parameters: json!({"type": "object", "properties": {}}),
            },
        }
    }

    #[test]
    fn url_accepts_host_v1beta_and_openai_compat_suffixes() {
        assert_eq!(
            resolve_google_url("https://generativelanguage.googleapis.com", "gemini-2.5-pro", false),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
        );
        assert_eq!(
            resolve_google_url("https://generativelanguage.googleapis.com/v1beta", "gemini-2.5-pro", true),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            resolve_google_url("https://generativelanguage.googleapis.com/v1beta/openai", "google/gemini-2.5-pro", false),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
        );
    }

    #[test]
    fn request_maps_system_tools_and_tool_results() {
        let messages = vec![
            ChatMessage::system("be brief"),
            ChatMessage::user("list files"),
            ChatMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                    provider_metadata: None,
                }]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
                cache_control: None,
            },
            ChatMessage::tool_result("call_1", "file.txt"),
        ];
        let body = build_request_body(
            "gemini-2.5-pro",
            &messages,
            Some(&[tool("bash")]),
            Some(0.2),
            Some(128),
            ReasoningEffort::Auto,
        )
        .unwrap();

        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            "bash"
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["args"]["command"],
            "ls"
        );
        assert!(body["contents"][1]["parts"][0]["functionCall"]
            .get("id")
            .is_none());
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "bash"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
            "file.txt"
        );
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "bash");
        assert_eq!(body["generationConfig"]["temperature"], 0.2);
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 128);
    }

    #[test]
    fn non_gemini_route_ids_are_included_and_sanitized() {
        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call/1!".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                provider_metadata: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
            cache_control: None,
        }];
        let body = build_request_body(
            "claude-3-5-sonnet",
            &messages,
            None,
            None,
            None,
            ReasoningEffort::Auto,
        )
        .unwrap();
        assert_eq!(
            body["contents"][0]["parts"][0]["functionCall"]["id"],
            "call_1_"
        );
    }

    #[test]
    fn response_maps_text_tool_calls_finish_and_usage() {
        let response = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"text": "hello"},
                        {"functionCall": {"name": "bash", "args": {"command": "ls"}}}
                    ]
                },
                "finishReason": "MAX_TOKENS"
            }],
            "usageMetadata": {
                "promptTokenCount": 10,
                "candidatesTokenCount": 5,
                "thoughtsTokenCount": 100,
                "cachedContentTokenCount": 3
            }
        });
        let openai = google_response_to_openai_json(&response);
        assert_eq!(openai["choices"][0]["message"]["content"], "hello");
        assert_eq!(openai["choices"][0]["finish_reason"], "length");
        let call = &openai["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(call["function"]["name"], "bash");
        assert_eq!(call["function"]["arguments"], r#"{"command":"ls"}"#);
        assert!(call["id"].as_str().unwrap().starts_with("google-"));
        assert_eq!(openai["usage"]["prompt_tokens"], 10);
        assert_eq!(openai["usage"]["completion_tokens"], 105);
        assert_eq!(openai["usage"]["prompt_tokens_details"]["cached_tokens"], 3);
    }

    #[test]
    fn duplicate_supplied_call_ids_are_preserved() {
        let response = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        {"functionCall": {"id": "same", "name": "a", "args": {}}},
                        {"functionCall": {"id": "same", "name": "b", "args": {}}}
                    ]
                },
                "finishReason": "STOP"
            }]
        });
        let openai = google_response_to_openai_json(&response);
        let calls = openai["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(calls[0]["id"], "same");
        assert_eq!(calls[1]["id"], "same");
        assert_eq!(openai["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn thinking_maps_to_budget_or_level() {
        assert!(google_thinking_config("gemini-2.5-pro", ReasoningEffort::Auto).is_none());
        assert_eq!(
            google_thinking_config("gemini-2.5-pro", ReasoningEffort::High).unwrap()
                ["thinkingBudget"],
            8192
        );
        assert_eq!(
            google_thinking_config("gemini-3-pro", ReasoningEffort::High).unwrap()["thinkingLevel"],
            "high"
        );
    }
    #[tokio::test]
    async fn streaming_uses_sse_path_and_translates_events() {
        use crate::api::test_support::one_shot_server_raw;
        use crate::streaming::{SseEvent, StreamParser};

        let body = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n\
                    data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2}}\n\n";
        let (addr, server) = one_shot_server_raw(body).await;
        let ctx = StreamContext::new(&format!("http://{addr}"), "key", "gemini-2.5-pro", None);
        let response = stream(
            &ctx,
            &[ChatMessage::user("hi")],
            None,
            true,
            None,
            None,
            ReasoningEffort::Auto,
        )
        .await
        .unwrap();
        let LlmResponse::Stream(mut stream) = response else {
            panic!("expected a streaming response");
        };
        let mut events = Vec::new();
        while let Some(chunk) = stream.chunk().await.unwrap() {
            let text = String::from_utf8_lossy(&chunk);
            for line in text.lines() {
                let (parsed, _) = StreamParser::parse_sse_chunk(line);
                events.extend(parsed);
            }
        }
        assert!(events
            .iter()
            .any(|event| matches!(event, SseEvent::ContentDelta(text) if text == "hi")));
        assert!(events.iter().any(|event| matches!(event, SseEvent::Done)));

        let raw = server.await.unwrap().to_lowercase();
        assert!(
            raw.starts_with("post /v1beta/models/gemini-2.5-pro:streamgeneratecontent?alt=sse "),
            "request was: {raw}"
        );
        assert!(raw.contains("x-goog-api-key: key"));
    }
    #[test]
    fn user_images_map_to_inline_data_parts() {
        let message = ChatMessage::user_with_images(
            "describe this".into(),
            vec!["data:image/png;base64,abc".into()],
        );
        let body = build_request_body(
            "gemini-2.5-pro",
            &[message],
            None,
            None,
            None,
            ReasoningEffort::Auto,
        )
        .unwrap();
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "describe this");
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["inlineData"]["data"], "abc");
    }
    #[test]
    fn response_preserves_thought_signature_and_request_replays_it() {
        let response = json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "functionCall": {"name": "bash", "args": {"command": "ls"}},
                        "thoughtSignature": "opaque-signature"
                    }]
                },
                "finishReason": "STOP"
            }]
        });
        let openai = google_response_to_openai_json(&response);
        let call = &openai["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(
            call["provider_metadata"]["google"]["thoughtSignature"],
            "opaque-signature"
        );

        let assistant = ChatMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"ls"}"#.into(),
                provider_metadata: Some(
                    json!({"google": {"thoughtSignature": "opaque-signature"}}),
                ),
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
            cache_control: None,
        };
        let body = build_request_body(
            "gemini-3.8-flash",
            &[assistant],
            None,
            None,
            None,
            ReasoningEffort::Auto,
        )
        .unwrap();
        assert_eq!(
            body["contents"][0]["parts"][0]["thoughtSignature"],
            "opaque-signature"
        );
    }
    #[test]
    fn image_mime_resolves_heif_and_rejects_unknown() {
        let heif = google_image_part("https://example.com/a.heif").unwrap();
        assert_eq!(heif["fileData"]["mimeType"], "image/heif");

        for url in [
            "https://example.com/a.unknown",
            "https://example.com/a.avif",
            "https://example.com/a.bmp",
            "https://example.com/a.tiff",
        ] {
            let omitted = google_image_part(url).unwrap();
            assert!(
                omitted.get("fileData").is_none(),
                "unexpected fileData for {url}"
            );
            assert!(
                omitted.get("text").is_some(),
                "missing omission notice for {url}"
            );
        }
    }
}
