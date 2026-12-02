//! OpenAI ChatGPT Responses API dialect (Codex OAuth `/responses`).

use aish_core::{AishError, ReasoningEffort};

use crate::client::LlmResponse;
use crate::openai_sse_bridge::translate_codex_responses_sse_stream;
use crate::providers::codex::{
    convert_codex_response, create_codex_chat_completion, create_codex_http_response,
    load_codex_auth, CodexError,
};
use crate::types::{ChatMessage, ToolSpec};

use super::convert::{chat_messages_to_values, codex_error_to_aish, tools_to_values};
use super::{looks_like_reasoning_rejection, StreamContext};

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

    let auth_path = ctx.codex_auth_path.as_deref();
    let api_base = if ctx.api_base.is_empty() {
        None
    } else {
        Some(ctx.api_base.as_str())
    };

    if stream {
        let resp = match send_stream(
            ctx,
            &message_values,
            tool_refs,
            max_output,
            temperature,
            api_base,
            auth_path,
            reasoning,
        )
        .await
        {
            Ok(resp) => resp,
            Err(err) if should_retry_without_reasoning(reasoning, &err) => {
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
                    api_base,
                    auth_path,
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
        api_base,
        auth_path,
        reasoning,
    )
    .await
    {
        Ok(payload) => payload,
        Err(err) if should_retry_without_reasoning(reasoning, &err) => {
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
                api_base,
                auth_path,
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

#[allow(clippy::too_many_arguments)]
async fn send_stream(
    ctx: &StreamContext,
    messages: &[serde_json::Value],
    tools: Option<&[serde_json::Value]>,
    max_output: Option<u32>,
    temperature: Option<f64>,
    api_base: Option<&str>,
    auth_path: Option<&std::path::Path>,
    reasoning: ReasoningEffort,
) -> Result<reqwest::Response, CodexError> {
    create_codex_http_response(
        &ctx.model,
        messages,
        tools,
        "auto",
        max_output,
        temperature,
        api_base,
        auth_path,
        120,
        reasoning,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_json(
    ctx: &StreamContext,
    messages: &[serde_json::Value],
    tools: Option<&[serde_json::Value]>,
    max_output: Option<u32>,
    temperature: Option<f64>,
    api_base: Option<&str>,
    auth_path: Option<&std::path::Path>,
    reasoning: ReasoningEffort,
) -> Result<serde_json::Value, CodexError> {
    create_codex_chat_completion(
        &ctx.model,
        messages,
        tools,
        "auto",
        max_output,
        temperature,
        api_base,
        auth_path,
        120,
        reasoning,
    )
    .await
}

fn should_retry_without_reasoning(reasoning: ReasoningEffort, err: &CodexError) -> bool {
    !reasoning.is_auto() && looks_like_reasoning_rejection(&err.to_string())
}

pub async fn test_connection(ctx: &StreamContext) -> Result<(), String> {
    let auth_path = ctx.codex_auth_path.as_deref();
    load_codex_auth(auth_path).map_err(|e| e.to_string())?;

    let api_base = if ctx.api_base.is_empty() {
        None
    } else {
        Some(ctx.api_base.as_str())
    };
    let messages = [serde_json::json!({"role": "user", "content": "Hi"})];

    create_codex_chat_completion(
        &ctx.resolved_model(),
        &messages,
        None,
        "none",
        Some(16),
        None,
        api_base,
        auth_path,
        30,
        ReasoningEffort::Auto,
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::codex::build_codex_request;
    use crate::types::{FunctionSpec, ToolSpec};

    #[test]
    fn test_build_codex_request_from_chat_messages() {
        let messages = vec![ChatMessage::system("sys"), ChatMessage::user("hi")];
        let values = chat_messages_to_values(&messages).unwrap();
        let body = build_codex_request(
            "openai-codex/gpt-5.4",
            &values,
            None,
            "auto",
            None,
            None,
            ReasoningEffort::Auto,
        );
        assert_eq!(body["model"], "gpt-5.4");
        assert!(body["instructions"].as_str().unwrap().contains("sys"));
    }

    #[test]
    fn test_responses_payload_to_openai_json_roundtrip() {
        let raw = serde_json::json!({
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": "done"}]
            }],
            "usage": {"input_tokens": 3, "output_tokens": 1}
        });
        let openai = convert_codex_response(&raw);
        assert_eq!(openai["choices"][0]["message"]["content"], "done");
        assert_eq!(openai["usage"]["prompt_tokens"], 3);
    }

    #[test]
    fn test_tools_to_values() {
        let tools = vec![ToolSpec {
            r#type: "function".into(),
            function: FunctionSpec {
                name: "bash".into(),
                description: "run".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        }];
        let values = tools_to_values(&tools).unwrap();
        assert_eq!(values[0]["function"]["name"], "bash");
    }
}
