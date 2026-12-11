use aish_core::AishError;
use reqwest::Client;

use crate::api::{
    format_http_error, is_retryable_network_err, is_retryable_status, retry_backoff_delay,
    MAX_HTTP_RETRIES,
};
use crate::llm_stream::LlmStream;
use crate::model_id::resolve_model_for_api;
use crate::providers::opencode_go;
use crate::types::{ChatMessage, ToolSpec};

/// HTTP client for OpenAI-compatible chat completion APIs.
pub struct LlmClient {
    http: Client,
    /// Mutex-wrapped so a runtime `/model` switch can rebind the endpoint +
    /// credential on a client shared through an `Arc` (inline completion).
    api_base: parking_lot::Mutex<String>,
    api_key: parking_lot::Mutex<String>,
    model: parking_lot::Mutex<String>,
    /// Stable conversation id for OpenCode Go's `x-opencode-session` header.
    opencode_session_id: parking_lot::Mutex<Option<String>>,
    /// When true, send `Connection: close` so the server terminates the HTTP
    /// stream and closes first. One-shot probes use this to avoid leaving the
    /// upstream with a client-abort signature after the last SSE byte.
    close_connection: bool,
}

impl LlmClient {
    pub fn new(api_base: &str, api_key: &str, model: &str) -> Self {
        let model = resolve_model_for_api(model, api_base);
        Self {
            http: Client::new(),
            api_base: parking_lot::Mutex::new(api_base.trim_end_matches('/').into()),
            api_key: parking_lot::Mutex::new(api_key.into()),
            model: parking_lot::Mutex::new(model),
            opencode_session_id: parking_lot::Mutex::new(None),
            close_connection: false,
        }
    }

    /// Bind the stable conversation id used for OpenCode Go requests.
    pub fn with_opencode_session_id(mut self, session_id: Option<String>) -> Self {
        *self.opencode_session_id.get_mut() = session_id;
        self
    }

    /// Rebind the stable conversation id (e.g. after a shell session switch).
    pub fn set_opencode_session_id(&self, session_id: impl Into<String>) {
        *self.opencode_session_id.lock() = Some(session_id.into());
    }

    /// Make this client close each connection after one request/response
    /// cycle (server-side close via the `Connection: close` header).
    pub fn with_close_connection(mut self) -> Self {
        self.close_connection = true;
        self
    }

    /// Return the API base URL.
    pub fn api_base(&self) -> String {
        self.api_base.lock().clone()
    }

    /// Return the API key.
    pub fn api_key(&self) -> String {
        self.api_key.lock().clone()
    }

    /// Return the model name used for this client.
    pub fn model_name(&self) -> String {
        self.model.lock().clone()
    }

    /// Update the model name (used for runtime model switching).
    pub fn update_model(&self, model: &str) {
        *self.model.lock() = resolve_model_for_api(model, &self.api_base());
    }

    /// Update the API key (used for runtime endpoint switching).
    pub fn update_api_key(&self, api_key: &str) {
        *self.api_key.lock() = api_key.to_string();
    }

    /// Update the API base URL (used for runtime endpoint switching).
    pub fn update_api_base(&self, api_base: &str) {
        *self.api_base.lock() = api_base.trim_end_matches('/').to_string();
    }

    /// Provider-specific headers for an endpoint (OpenCode Go session id).
    fn provider_headers_for(&self, api_base: &str) -> reqwest::header::HeaderMap {
        let session_id = self.opencode_session_id.lock();
        opencode_go::provider_headers(api_base, session_id.as_deref())
    }

    /// Test connectivity by sending a lightweight request to the API.
    pub async fn test_connection(&self) -> Result<(), String> {
        let api_base = self.api_base();
        let url = format!("{}/models", api_base);
        let provider_headers = self.provider_headers_for(&api_base);
        let resp = self
            .http
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.api_key()))
            .headers(provider_headers)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if resp.status().is_success() {
            Ok(())
        } else {
            let status = resp.status().as_u16();
            // 401/403 means server is reachable but auth failed — still OK for connectivity check
            if status == 401 || status == 403 {
                Ok(())
            } else {
                Err(format!("Server returned status {}", status))
            }
        }
    }

    /// Create a new client with retry logic for transient failures.
    /// Retries up to `max_retries` times with exponential backoff.
    /// Returns a client even if all retries fail (it may work later when the network recovers).
    pub fn new_with_retry(api_base: &str, api_key: &str, model: &str, max_retries: u32) -> Self {
        let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        let client = Self::new(api_base, api_key, model);

        for attempt in 0..=max_retries {
            if attempt > 0 {
                let delay = std::time::Duration::from_millis(200 * 2u64.pow(attempt - 1));
                tracing::info!(
                    "Retrying LLM connectivity check (attempt {}/{}) after {:?}",
                    attempt + 1,
                    max_retries + 1,
                    delay
                );
                std::thread::sleep(delay);
            }

            match rt.block_on(client.test_connection()) {
                Ok(()) => {
                    if attempt > 0 {
                        tracing::info!(
                            "LLM connectivity check succeeded on attempt {}",
                            attempt + 1
                        );
                    }
                    return client;
                }
                Err(e) => {
                    tracing::warn!(
                        "LLM connectivity check attempt {} failed: {}",
                        attempt + 1,
                        e
                    );
                }
            }
        }

        tracing::warn!(
            "LLM connectivity check failed after {} retries, proceeding anyway",
            max_retries
        );
        client
    }

    /// Send a chat completion request with optional streaming.
    pub async fn chat_completion(
        &self,
        messages: &[ChatMessage],
        tools: Option<&[ToolSpec]>,
        stream: bool,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
    ) -> Result<LlmResponse, AishError> {
        self.chat_completion_with_extras(
            messages,
            tools,
            stream,
            temperature,
            max_tokens,
            serde_json::Map::new(),
        )
        .await
    }

    /// Like `chat_completion`, but merges provider-specific extra fields into
    /// the JSON request body. Used for vendor extensions such as
    /// `{"thinking": {"type": "disabled"}}` (Anthropic-style reasoning toggle)
    /// or `{"enable_thinking": false}` (DeepSeek/Qwen-style).
    pub async fn chat_completion_with_extras(
        &self,
        messages: &[ChatMessage],
        tools: Option<&[ToolSpec]>,
        stream: bool,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
        extras: serde_json::Map<String, serde_json::Value>,
    ) -> Result<LlmResponse, AishError> {
        let mut body = serde_json::json!({
            "model": self.model.lock().clone(),
            "messages": messages,
            "stream": stream,
        });

        // Request usage data in the final SSE chunk when streaming.
        // Most OpenAI-compatible APIs (OpenAI, Zhipu, DeepSeek, etc.) support
        // this; unknown fields are ignored by compliant servers.
        if stream {
            body["stream_options"] = serde_json::json!({"include_usage": true});
        }

        apply_temperature(&mut body, temperature);
        apply_max_token_fields(&mut body, max_tokens);
        if let Some(tools) = tools {
            body["tools"] = serde_json::json!(tools);
            body["tool_choice"] = serde_json::json!("auto");
        }
        if let serde_json::Value::Object(body_map) = &mut body {
            for (k, v) in extras {
                body_map.insert(k, v);
            }
        }

        let api_base = self.api_base();
        let url = format!("{}/chat/completions", api_base);
        let provider_headers = self.provider_headers_for(&api_base);

        // Retry transient failures (5xx, 429, connect/timeout errors) with
        // exponential backoff. Errors that signal a bug or auth issue are
        // surfaced immediately.
        let mut last_err: Option<AishError> = None;
        for attempt in 0..=MAX_HTTP_RETRIES {
            if attempt > 0 {
                let delay = retry_backoff_delay(attempt);
                tracing::warn!(
                    "Retrying chat completion (attempt {}/{}) after {:?}",
                    attempt + 1,
                    MAX_HTTP_RETRIES + 1,
                    delay
                );
                tokio::time::sleep(delay).await;
            }

            let mut req = self
                .http
                .post(&url)
                .header("Authorization", format!("Bearer {}", self.api_key()))
                .header("Content-Type", "application/json")
                .headers(provider_headers.clone())
                .timeout(std::time::Duration::from_secs(120));
            if self.close_connection {
                req = req.header("Connection", "close");
            }
            let resp = match req.json(&body).send().await {
                Ok(r) => r,
                Err(e) if is_retryable_network_err(&e) => {
                    last_err = Some(AishError::Llm(e.to_string()));
                    continue;
                }
                Err(e) => return Err(AishError::Llm(e.to_string())),
            };

            let status = resp.status();
            if status.is_success() {
                // A request that asked to stream is not a promise that the
                // provider streams: gateways in front of a model sometimes
                // answer with one JSON body anyway. Reading that body as SSE
                // produced an empty turn, which the loop reports as a truncated
                // reply and a failed ticket — observed when worker turns were
                // switched to streaming. So the content type decides, and an
                // unlabelled SSE body is recognised by its first frame.
                let labelled_sse = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
                if stream && labelled_sse {
                    return Ok(LlmResponse::Stream(LlmStream::from_http(resp)));
                }
                let text = resp
                    .text()
                    .await
                    .map_err(|e| AishError::Llm(e.to_string()))?;
                if stream && text.trim_start().starts_with("data:") {
                    let body = bytes::Bytes::from(text);
                    return Ok(LlmResponse::Stream(LlmStream::from_translated(Box::pin(
                        futures::stream::iter(vec![Ok::<_, AishError>(body)]),
                    ))));
                }
                let json: serde_json::Value = serde_json::from_str(&text)
                    .map_err(|e| AishError::Llm(format!("JSON parse error: {}", e)))?;
                return Ok(LlmResponse::Json(json));
            }

            let text = resp.text().await.unwrap_or_default();
            if is_retryable_status(status) && attempt < MAX_HTTP_RETRIES {
                last_err = Some(AishError::Llm(format_http_error(&api_base, status, &text)));
                continue;
            }
            return Err(AishError::Llm(format_http_error(&api_base, status, &text)));
        }

        Err(last_err.unwrap_or_else(|| AishError::Llm("Request failed after retries".into())))
    }
}

/// Resolve the effective output cap for an OpenAI-compatible request.
///
/// Unset (`None`) or `0` means "no cap": the field is omitted from the request
/// so the provider applies the model's own output limit. This is the default
/// because a single global number cannot fit both a 16k-output model and a
/// 128k-output one — a value large enough for the latter is rejected by the
/// former, and a value accepted by both truncates the bigger models.
fn effective_max_tokens(max_tokens: Option<u32>) -> Option<u32> {
    match max_tokens {
        None | Some(0) => None,
        Some(n) => Some(n),
    }
}

fn apply_temperature(body: &mut serde_json::Value, temperature: Option<f64>) {
    if let Some(temperature) = temperature {
        body["temperature"] = serde_json::json!(temperature);
    }
}

/// Newer OpenAI-compatible models reject `max_tokens` and require
/// `max_completion_tokens >= 1`. `None`/`0` omits the field entirely so the
/// model's own output limit applies; gateways that fill it with 0 are mapped
/// to "unset".
fn apply_max_token_fields(body: &mut serde_json::Value, max_tokens: Option<u32>) {
    if let Some(n) = effective_max_tokens(max_tokens) {
        body["max_completion_tokens"] = serde_json::json!(n);
    }
}

/// Response from the LLM API, either a complete JSON body or a streaming response.
pub enum LlmResponse {
    Json(serde_json::Value),
    Stream(LlmStream),
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENERIC_BASE: &str = "https://api.openai.com/v1";

    #[test]
    fn test_new_client_fields() {
        let client = LlmClient::new("https://api.openai.com/v1", "sk-test-key", "gpt-4o");
        assert_eq!(client.model_name(), "gpt-4o");
        assert_eq!(client.api_base(), "https://api.openai.com/v1");
        assert_eq!(client.api_key(), "sk-test-key");
    }

    #[test]
    fn test_update_model() {
        let client = LlmClient::new("https://api.example.com/v1", "sk-test", "gpt-4");
        assert_eq!(client.model_name(), "gpt-4");
        client.update_model("gpt-4o");
        assert_eq!(client.model_name(), "gpt-4o");
    }

    #[test]
    fn test_new_client_strips_provider_prefix() {
        let client = LlmClient::new("https://api.openai.com/v1", "sk-test", "openai/gpt-4o");
        assert_eq!(client.model_name(), "gpt-4o");
    }

    #[test]
    fn test_new_client_preserves_prefix_for_non_openai() {
        let client = LlmClient::new(
            "https://gateway.example.com/v1",
            "sk-test",
            "provider/model-name",
        );
        assert_eq!(client.model_name(), "provider/model-name");
    }

    #[test]
    fn test_new_client_strips_openai_prefix_for_custom_gateway() {
        let client = LlmClient::new(
            "http://www.aishell.ai:8080/aitest/v1",
            "sk-test",
            "openai/gpt-5.1",
        );
        assert_eq!(client.model_name(), "gpt-5.1");
    }

    #[test]
    fn test_new_client_preserves_prefix_for_openrouter() {
        let client = LlmClient::new("https://openrouter.ai/api/v1", "sk-test", "openai/gpt-4o");
        assert_eq!(client.model_name(), "openai/gpt-4o");
    }

    #[test]
    fn test_update_model_preserves_prefix_for_non_openai() {
        let client = LlmClient::new("https://gateway.example.com/v1", "sk-test", "gpt-4");
        client.update_model("provider/model-name");
        assert_eq!(client.model_name(), "provider/model-name");
    }

    #[test]
    fn test_new_with_retry_returns_client() {
        // Even with unreachable server, should return a client
        let client = LlmClient::new_with_retry("http://127.0.0.1:1/v1", "sk-test", "gpt-4o", 1);
        assert_eq!(client.model_name(), "gpt-4o");
    }

    #[test]
    fn test_llm_client_api_base_trimming() {
        let client = LlmClient::new("https://api.openai.com/v1/", "sk-test", "gpt-4o");
        assert_eq!(client.api_base(), "https://api.openai.com/v1");
    }

    #[test]
    fn test_provider_prefix_stripping() {
        let client1 = LlmClient::new("https://api.openai.com/v1", "sk-test", "openai/gpt-4o");
        assert_eq!(client1.model_name(), "gpt-4o");

        let client2 = LlmClient::new(
            "https://api.openai.com/v1",
            "sk-test",
            "anthropic/claude-3-opus",
        );
        assert_eq!(client2.model_name(), "claude-3-opus");

        let client3 = LlmClient::new("https://api.openai.com/v1", "sk-test", "google/gemini-pro");
        assert_eq!(client3.model_name(), "gemini-pro");

        let client4 = LlmClient::new(
            "https://api.openai.com/v1",
            "sk-test",
            "deepseek/deepseek-coder",
        );
        assert_eq!(client4.model_name(), "deepseek-coder");
    }

    #[test]
    fn test_format_http_error_404() {
        let msg = format_http_error(
            GENERIC_BASE,
            reqwest::StatusCode::NOT_FOUND,
            "Sorry, Page Not Found",
        );
        assert!(msg.contains("404"));
        assert!(msg.contains("Model not found"));
    }

    #[test]
    fn test_format_http_error_401() {
        let msg = format_http_error(
            GENERIC_BASE,
            reqwest::StatusCode::UNAUTHORIZED,
            "Invalid API key",
        );
        assert!(msg.contains("401"));
        assert!(msg.contains("Authentication failed"));
    }

    #[test]
    fn test_format_http_error_429() {
        let msg = format_http_error(
            GENERIC_BASE,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "Rate limit exceeded",
        );
        assert!(msg.contains("429"));
        assert!(msg.contains("Rate limited"));
    }

    #[test]
    fn test_format_http_error_500() {
        let msg = format_http_error(
            GENERIC_BASE,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "Internal error",
        );
        assert!(msg.contains("500"));
        assert!(msg.contains("Server error"));
    }

    #[test]
    fn test_effective_max_tokens() {
        // Unset or 0 means "no cap" — the provider's model limit applies.
        assert_eq!(effective_max_tokens(None), None);
        assert_eq!(effective_max_tokens(Some(0)), None);
        assert_eq!(effective_max_tokens(Some(1000)), Some(1000));
    }

    #[test]
    fn test_apply_max_token_fields_sends_completion_tokens_only() {
        // Unset: the field is omitted so the model's own limit applies.
        let mut body = serde_json::json!({});
        apply_max_token_fields(&mut body, None);
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("max_tokens").is_none());

        // 0 (gateway placeholder) is treated as unset too.
        let mut body = serde_json::json!({});
        apply_max_token_fields(&mut body, Some(0));
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("max_tokens").is_none());

        // An explicit cap is forwarded under the modern field name.
        let mut body = serde_json::json!({});
        apply_max_token_fields(&mut body, Some(1000));
        assert_eq!(body["max_completion_tokens"], 1000);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn test_apply_temperature_preserves_decimal_precision() {
        let mut body = serde_json::json!({});
        apply_temperature(&mut body, Some(0.3));
        assert_eq!(body.to_string(), r#"{"temperature":0.3}"#);

        let mut body = serde_json::json!({});
        apply_temperature(&mut body, None);
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn test_format_http_error_other() {
        let msg = format_http_error(
            GENERIC_BASE,
            reqwest::StatusCode::BAD_REQUEST,
            "Bad request",
        );
        assert!(msg.contains("400"));
        assert!(msg.contains("Bad request"));
        assert!(!msg.contains("Authentication"));
    }

    #[test]
    fn test_opencode_go_headers_are_wired_from_client() {
        let base = "https://opencode.ai/inference/go/openai/v1";
        let client = LlmClient::new(base, "oc_sk_test", "opencode-go/kimi-k3")
            .with_opencode_session_id(Some("ses_test".to_string()));

        assert_eq!(client.model_name(), "kimi-k3");
        let headers = client.provider_headers_for(base);
        assert_eq!(
            headers.get("x-opencode-session").unwrap().to_str().unwrap(),
            "ses_test"
        );
        assert!(headers
            .get(reqwest::header::USER_AGENT)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("aish/"));
    }

    #[tokio::test]
    async fn a_json_body_answers_a_stream_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            request
        });

        // A gateway that ignores `stream` answers one JSON body. Reading it as
        // SSE produced an empty turn, so this pins the content-type decision.
        let client = LlmClient::new(&format!("http://{addr}/v1"), "sk-test", "test-model");
        let response = client
            .chat_completion(&[ChatMessage::user("hi")], None, true, None, None)
            .await
            .unwrap();
        assert!(matches!(response, LlmResponse::Json(_)));

        let request = server.await.unwrap().to_ascii_lowercase();
        assert!(request.contains(r#""stream":true"#), "{request}");
    }

    #[tokio::test]
    async fn test_plain_endpoint_does_not_send_opencode_go_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            request
        });

        // A lookalike path on another host must not trigger Go headers.
        let api_base = format!("http://{addr}/opencode.ai/inference/go/openai/v1");
        let client = LlmClient::new(&api_base, "oc_sk_test", "kimi-k3")
            .with_opencode_session_id(Some("ses_test".to_string()));

        let messages = vec![ChatMessage::user("hi")];
        client
            .chat_completion(&messages, None, false, None, None)
            .await
            .unwrap();

        let request = server.await.unwrap().to_ascii_lowercase();
        assert!(!request.contains("x-opencode-session"));
        assert!(request.contains(r#""model":"kimi-k3""#));
    }
}
