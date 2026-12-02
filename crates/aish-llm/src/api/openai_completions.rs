//! OpenAI-compatible `/chat/completions` dialect.

use aish_core::{AishError, ReasoningEffort};

use crate::client::{LlmClient, LlmResponse};
use crate::types::{ChatMessage, ToolSpec};

use super::StreamContext;

pub async fn stream(
    ctx: &StreamContext,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    stream: bool,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    reasoning: ReasoningEffort,
) -> Result<LlmResponse, AishError> {
    let mut client = LlmClient::new(&ctx.api_base, &ctx.api_key, &ctx.model)
        .with_opencode_session_id(ctx.opencode_session_id.clone());
    if ctx.close_connection {
        client = client.with_close_connection();
    }

    // `Auto` is the pre-existing behavior: send exactly the same body as
    // before, with no reasoning fields.
    if reasoning.is_auto() {
        return client
            .chat_completion(messages, tools, stream, temperature, max_tokens)
            .await;
    }

    // The OpenAI-compatible family is not uniform: Qwen, GLM and Kimi use
    // vendor-specific toggles alongside (or instead of) `reasoning_effort`.
    let model_hint = format!("{} {}", ctx.config_model, ctx.model);
    let extras = super::reasoning::openai_compatible_extras(&model_hint, &ctx.api_base, reasoning);
    if extras.is_empty() {
        return client
            .chat_completion(messages, tools, stream, temperature, max_tokens)
            .await;
    }

    match client
        .chat_completion_with_extras(messages, tools, stream, temperature, max_tokens, extras)
        .await
    {
        Ok(resp) => Ok(resp),
        Err(err) if super::looks_like_reasoning_rejection(&err.to_string()) => {
            // Some older gateways reject unknown reasoning fields with 400.
            // Retry bare so the user still gets an answer (the effort level is
            // silently ignored for this endpoint).
            tracing::warn!(
                error = %err,
                "endpoint rejected reasoning_effort; retrying without it"
            );
            client
                .chat_completion(messages, tools, stream, temperature, max_tokens)
                .await
        }
        Err(err) => Err(err),
    }
}

pub async fn test_openai_completions_connection(ctx: &StreamContext) -> Result<(), String> {
    let client = LlmClient::new(&ctx.api_base, &ctx.api_key, &ctx.model)
        .with_opencode_session_id(ctx.opencode_session_id.clone());
    client.test_connection().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Spin up a one-shot HTTP server, run the OpenAI-compatible adapter, and
    /// return the JSON body the adapter put on the wire.
    async fn capture_body(
        model: &str,
        api_base_pattern: &str,
        reasoning: ReasoningEffort,
    ) -> serde_json::Value {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let api_base = api_base_pattern.replace("{addr}", &addr.to_string());

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut body_start = None;
            let mut content_len = 0usize;
            loop {
                let n = socket.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if body_start.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        body_start = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        content_len = head
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                if key.eq_ignore_ascii_case("content-length") {
                                    value.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                    }
                }
                if let Some(start) = body_start {
                    if buf.len() >= start + content_len {
                        break;
                    }
                }
            }

            let start = body_start.expect("request must contain a body");
            let body = String::from_utf8_lossy(&buf[start..start + content_len]).to_string();
            let resp_body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            body
        });

        let ctx = StreamContext::new(&api_base, "test-key", model, None);
        let response = stream(
            &ctx,
            &[ChatMessage::user("hi")],
            None,
            false,
            None,
            None,
            reasoning,
        )
        .await
        .unwrap();
        assert!(matches!(response, LlmResponse::Json(_)));

        serde_json::from_str(&server.await.unwrap()).expect("request body must be JSON")
    }

    #[tokio::test]
    async fn auto_sends_no_reasoning_fields() {
        let body = capture_body("gpt-5.1", "http://{addr}/v1", ReasoningEffort::Auto).await;
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("enable_thinking").is_none());
        assert!(body.get("thinking").is_none());
    }

    #[tokio::test]
    async fn openai_style_endpoint_sends_reasoning_effort() {
        let body = capture_body("gpt-5.1", "http://{addr}/v1", ReasoningEffort::Low).await;
        assert_eq!(body["reasoning_effort"], "low");
    }

    #[tokio::test]
    async fn qwen_endpoint_sends_template_toggle() {
        let body = capture_body("qwen3.5-plus", "http://{addr}/v1", ReasoningEffort::Off).await;
        assert_eq!(body["enable_thinking"], false);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert!(body.get("reasoning_effort").is_none());
    }

    #[tokio::test]
    async fn aggregator_uses_standard_field_only() {
        let body = capture_body(
            "opencode-go/glm-5.2",
            "http://{addr}/opencode.ai/v1",
            ReasoningEffort::Off,
        )
        .await;
        assert_eq!(body["reasoning_effort"], "none");
        assert!(body.get("thinking").is_none());
    }
}
