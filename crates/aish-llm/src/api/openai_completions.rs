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

    // Reasoning models reject sampling overrides while thinking is on. Keep
    // the configured temperature for non-thinking (`Off`) requests only; the
    // `Auto` path already returned above with its original value. The plain
    // fallback below restores the original value after every reasoning field
    // is removed.
    let plain_temperature = temperature;
    let temperature = if matches!(reasoning, ReasoningEffort::Off) {
        temperature
    } else {
        None
    };

    // The OpenAI-compatible family is not uniform: Qwen, GLM and Kimi use
    // vendor-specific toggles alongside (or instead of) `reasoning_effort`.
    let model_hint = format!("{} {}", ctx.config_model, ctx.model);
    let extras = super::reasoning::openai_compatible_extras(&model_hint, &ctx.api_base, reasoning);
    if extras.is_empty() {
        return client
            .chat_completion(messages, tools, stream, temperature, max_tokens)
            .await;
    }

    let standard = super::reasoning::openai_standard_extras(reasoning);
    let vendor_specific = extras != standard;

    match client
        .chat_completion_with_extras(messages, tools, stream, temperature, max_tokens, extras)
        .await
    {
        Ok(resp) => Ok(resp),
        Err(err) if super::looks_like_reasoning_rejection(&err.to_string()) => {
            // Some gateways reject a vendor toggle (`enable_thinking`,
            // `chat_template_kwargs`, `thinking`) but still understand the
            // standard OpenAI field. Try that before dropping reasoning.
            if vendor_specific && !standard.is_empty() {
                tracing::warn!(
                    error = %err,
                    "endpoint rejected vendor reasoning fields; retrying with reasoning_effort"
                );
                match client
                    .chat_completion_with_extras(
                        messages,
                        tools,
                        stream,
                        temperature,
                        max_tokens,
                        standard,
                    )
                    .await
                {
                    Ok(resp) => return Ok(resp),
                    Err(err) if super::looks_like_reasoning_rejection(&err.to_string()) => {
                        tracing::warn!(
                            error = %err,
                            "endpoint rejected reasoning_effort; retrying without it"
                        );
                    }
                    Err(err) => return Err(err),
                }
            } else {
                tracing::warn!(
                    error = %err,
                    "endpoint rejected reasoning_effort; retrying without it"
                );
            }
            client
                .chat_completion(messages, tools, stream, plain_temperature, max_tokens)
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
    use crate::api::test_support::one_shot_server;

    const RESP: &str =
        r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;

    /// Run the OpenAI-compatible adapter against a one-shot server and return
    /// the JSON body it put on the wire.
    async fn capture_body(
        model: &str,
        api_base_pattern: &str,
        reasoning: ReasoningEffort,
        temperature: Option<f64>,
    ) -> serde_json::Value {
        let (addr, server) = one_shot_server(RESP).await;
        let api_base = api_base_pattern.replace("{addr}", &addr.to_string());
        let ctx = StreamContext::new(&api_base, "test-key", model, None);
        let response = stream(
            &ctx,
            &[ChatMessage::user("hi")],
            None,
            false,
            temperature,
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
        let body = capture_body("gpt-5.1", "http://{addr}/v1", ReasoningEffort::Auto, None).await;
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("enable_thinking").is_none());
        assert!(body.get("thinking").is_none());
    }

    #[tokio::test]
    async fn openai_style_endpoint_sends_reasoning_effort() {
        let body = capture_body("gpt-5.1", "http://{addr}/v1", ReasoningEffort::Low, None).await;
        assert_eq!(body["reasoning_effort"], "low");
    }

    #[tokio::test]
    async fn qwen_endpoint_sends_template_toggle() {
        let body = capture_body(
            "qwen3.5-plus",
            "http://{addr}/v1",
            ReasoningEffort::Off,
            None,
        )
        .await;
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
            None,
        )
        .await;
        assert_eq!(body["reasoning_effort"], "none");
        assert!(body.get("thinking").is_none());
    }

    #[tokio::test]
    async fn vendor_field_rejection_retries_with_standard_effort() {
        use crate::api::test_support::{read_request, write_response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                bodies.push(read_request(&mut socket).await);
                if attempt == 0 {
                    write_response(
                        &mut socket,
                        "400 Bad Request",
                        r#"{"error":{"message":"unknown field enable_thinking"}}"#,
                    )
                    .await;
                } else {
                    write_response(&mut socket, "200 OK", RESP).await;
                }
            }
            bodies
        });

        let ctx = StreamContext::new(
            &format!("http://{addr}/v1"),
            "test-key",
            "qwen3.5-plus",
            None,
        );
        let response = stream(
            &ctx,
            &[ChatMessage::user("hi")],
            None,
            false,
            None,
            None,
            ReasoningEffort::Off,
        )
        .await
        .unwrap();
        assert!(matches!(response, LlmResponse::Json(_)));

        let bodies = server.await.unwrap();
        assert_eq!(bodies.len(), 2, "expected vendor attempt + standard retry");
        let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(first["enable_thinking"], false);
        assert_eq!(second["reasoning_effort"], "none");
        assert!(second.get("enable_thinking").is_none());
        assert!(second.get("chat_template_kwargs").is_none());
    }

    #[tokio::test]
    async fn auto_keeps_temperature() {
        let body = capture_body(
            "gpt-5.1",
            "http://{addr}/v1",
            ReasoningEffort::Auto,
            Some(0.3),
        )
        .await;
        assert_eq!(body["temperature"], 0.3);
        assert!(body.get("reasoning_effort").is_none());
    }

    #[tokio::test]
    async fn reasoning_drops_temperature() {
        let body = capture_body(
            "gpt-5.1",
            "http://{addr}/v1",
            ReasoningEffort::High,
            Some(0.3),
        )
        .await;
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.get("temperature").is_none());
    }

    #[tokio::test]
    async fn off_keeps_temperature() {
        let body = capture_body(
            "qwen3.5-plus",
            "http://{addr}/v1",
            ReasoningEffort::Off,
            Some(0.3),
        )
        .await;
        assert_eq!(body["temperature"], 0.3);
        assert_eq!(body["enable_thinking"], false);
    }

    #[tokio::test]
    async fn plain_fallback_restores_the_configured_temperature() {
        use crate::api::test_support::{read_request, write_response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                bodies.push(read_request(&mut socket).await);
                if attempt == 0 {
                    write_response(
                        &mut socket,
                        "400 Bad Request",
                        r#"{"error":{"message":"unsupported reasoning effort"}}"#,
                    )
                    .await;
                } else {
                    write_response(&mut socket, "200 OK", RESP).await;
                }
            }
            bodies
        });

        let ctx = StreamContext::new(&format!("http://{addr}/v1"), "test-key", "gpt-5.1", None);
        let response = stream(
            &ctx,
            &[ChatMessage::user("hi")],
            None,
            false,
            Some(0.3),
            None,
            ReasoningEffort::High,
        )
        .await
        .unwrap();
        assert!(matches!(response, LlmResponse::Json(_)));

        let bodies = server.await.unwrap();
        let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(first["reasoning_effort"], "high");
        assert!(first.get("temperature").is_none());
        assert!(second.get("reasoning_effort").is_none());
        assert_eq!(second["temperature"], 0.3);
    }
}
