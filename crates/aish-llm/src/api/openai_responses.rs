//! OpenAI Platform `/v1/responses` dialect (API key auth).

use aish_core::{AishError, ReasoningEffort};

use crate::client::LlmResponse;
use crate::openai_sse_bridge::translate_codex_responses_sse_stream;
use crate::providers::codex::{
    convert_codex_response, create_openai_responses_http_response,
    create_openai_responses_with_api_key, CodexError,
};
use crate::types::{ChatMessage, ToolSpec};

use super::convert::{chat_messages_to_values, codex_error_to_aish, tools_to_values};
use super::{should_retry_without_reasoning, StreamContext};

pub async fn stream(
    ctx: &StreamContext,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    stream: bool,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    reasoning: ReasoningEffort,
) -> Result<LlmResponse, AishError> {
    let message_values = chat_messages_to_values(messages)?;
    let tool_values = tools.map(tools_to_values).transpose()?;
    let tool_refs = tool_values.as_deref();
    // `None`/`0` means "no cap": the codex request builder omits the field
    // (it filters non-positive values), so the model's own output limit
    // applies instead of a global constant that cannot fit every model.
    let max_output = max_tokens;

    if stream {
        let resp = match send_stream(
            ctx,
            &message_values,
            tool_refs,
            max_output,
            temperature,
            reasoning,
        )
        .await
        {
            Ok(resp) => resp,
            Err(err) if should_retry_without_reasoning(reasoning, &err.to_string()) => {
                tracing::warn!(
                    error = %err,
                    "endpoint rejected reasoning effort; retrying without it"
                );
                send_stream(
                    ctx,
                    &message_values,
                    tool_refs,
                    max_output,
                    temperature,
                    ReasoningEffort::Auto,
                )
                .await
                .map_err(codex_error_to_aish)?
            }
            Err(err) => return Err(codex_error_to_aish(err)),
        };
        return Ok(LlmResponse::Stream(translate_codex_responses_sse_stream(
            resp,
        )));
    }

    let payload = match send_json(
        ctx,
        &message_values,
        tool_refs,
        max_output,
        temperature,
        reasoning,
    )
    .await
    {
        Ok(payload) => payload,
        Err(err) if should_retry_without_reasoning(reasoning, &err.to_string()) => {
            tracing::warn!(
                error = %err,
                "endpoint rejected reasoning effort; retrying without it"
            );
            send_json(
                ctx,
                &message_values,
                tool_refs,
                max_output,
                temperature,
                ReasoningEffort::Auto,
            )
            .await
            .map_err(codex_error_to_aish)?
        }
        Err(err) => return Err(codex_error_to_aish(err)),
    };

    let openai_json = convert_codex_response(&payload);
    Ok(LlmResponse::Json(openai_json))
}

async fn send_stream(
    ctx: &StreamContext,
    messages: &[serde_json::Value],
    tools: Option<&[serde_json::Value]>,
    max_output: Option<u32>,
    temperature: Option<f64>,
    reasoning: ReasoningEffort,
) -> Result<reqwest::Response, CodexError> {
    create_openai_responses_http_response(
        &ctx.api_base,
        &ctx.api_key,
        &ctx.model,
        messages,
        tools,
        "auto",
        max_output,
        temperature,
        120,
        reasoning,
    )
    .await
}

async fn send_json(
    ctx: &StreamContext,
    messages: &[serde_json::Value],
    tools: Option<&[serde_json::Value]>,
    max_output: Option<u32>,
    temperature: Option<f64>,
    reasoning: ReasoningEffort,
) -> Result<serde_json::Value, CodexError> {
    create_openai_responses_with_api_key(
        &ctx.api_base,
        &ctx.api_key,
        &ctx.model,
        messages,
        tools,
        "auto",
        max_output,
        temperature,
        120,
        reasoning,
    )
    .await
}

pub async fn test_connection(ctx: &StreamContext) -> Result<(), String> {
    if ctx.api_key.trim().is_empty() {
        return Err("API key is required".to_string());
    }
    create_openai_responses_with_api_key(
        &ctx.api_base,
        &ctx.api_key,
        &ctx.resolved_model(),
        &[serde_json::json!({"role": "user", "content": "Hi"})],
        None,
        "auto",
        Some(16),
        None,
        30,
        ReasoningEffort::Auto,
    )
    .await
    .map_err(|e: CodexError| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChatMessage;

    const RESP: &str = r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":1,"output_tokens":1}}"#;

    async fn capture(reasoning: ReasoningEffort) -> serde_json::Value {
        let (addr, server) = crate::api::test_support::one_shot_server(RESP).await;
        let ctx = StreamContext::new(&format!("http://{addr}/v1"), "test-key", "gpt-5.1", None);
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
        serde_json::from_str(&server.await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn http_body_carries_responses_reasoning_effort() {
        let body = capture(ReasoningEffort::High).await;
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[tokio::test]
    async fn auto_omits_responses_reasoning() {
        let body = capture(ReasoningEffort::Auto).await;
        assert!(body.get("reasoning").is_none());
    }
}
