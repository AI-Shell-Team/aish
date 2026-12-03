//! API dialect registry — dispatches LLM requests by protocol (OpenClaw-style).
//!
//! Each dialect (`openai-completions`, `openai-responses`, `anthropic-messages`,
//! `openai-chatgpt-responses`) has an independent HTTP implementation. Session code
//! calls [`stream_simple`] with a resolved [`ApiDialect`].

mod anthropic_messages;
mod convert;
pub(crate) mod google_generative;
mod openai_chatgpt_responses;
mod openai_completions;
mod openai_responses;
mod reasoning;

use std::path::PathBuf;

use aish_core::{AishError, ApiProtocol, ReasoningEffort};

use crate::client::LlmResponse;
use crate::providers::codex::is_codex_model;
use crate::types::{ChatMessage, ToolSpec};

pub use anthropic_messages::resolve_anthropic_messages_url;
pub use openai_completions::test_openai_completions_connection;

/// Resolve the native Gemini URL for a request. Public for setup verification,
/// which runs blocking HTTP outside the async adapter.
pub fn resolve_google_generative_url(api_base: &str, model: &str, stream: bool) -> String {
    google_generative::resolve_google_url(api_base, model, stream)
}

/// Protocol dialect for LLM HTTP APIs (maps to OpenClaw `model.api`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiDialect {
    OpenAiCompletions,
    OpenAiResponses,
    AnthropicMessages,
    OpenAiChatgptResponses,
    GoogleGenerative,
}

/// Runtime context shared by all dialect adapters.
#[derive(Debug, Clone)]
pub struct StreamContext {
    pub api_base: String,
    pub api_key: String,
    /// Explicit protocol selection; `Auto` preserves host/model inference.
    pub api: ApiProtocol,
    /// Model name as stored in config (used for dialect routing).
    pub config_model: String,
    /// Model name sent to the HTTP API (prefixes may be stripped).
    pub model: String,
    pub codex_auth_path: Option<PathBuf>,
    /// Stable conversation id sent to OpenCode Go as `x-opencode-session`.
    /// `None` lets the provider fall back to a process-wide id.
    pub opencode_session_id: Option<String>,
    /// Send `Connection: close` on one-shot probe requests so the server
    /// closes the stream first and upstream accounting does not record a
    /// client abort. Never enable for interactive sessions.
    pub close_connection: bool,
}

impl StreamContext {
    pub fn new(
        api_base: &str,
        api_key: &str,
        model: &str,
        codex_auth_path: Option<PathBuf>,
    ) -> Self {
        let api_base = api_base.trim_end_matches('/').to_string();
        let config_model = model.trim().to_string();
        let model = crate::model_id::resolve_model_for_api(model, &api_base);
        Self {
            api_base,
            api_key: api_key.to_string(),
            api: ApiProtocol::Auto,
            config_model,
            model,
            codex_auth_path,
            opencode_session_id: None,
            close_connection: false,
        }
    }

    /// Bind a stable conversation id for OpenCode Go routing / prompt cache.
    pub fn set_opencode_session_id(&mut self, session_id: impl Into<String>) {
        self.opencode_session_id = Some(session_id.into());
    }

    /// Set the explicit protocol selection for this context.
    pub fn set_api(&mut self, api: ApiProtocol) {
        self.api = api;
    }

    /// Resolve the dialect from this context's explicit selection and endpoint.
    pub fn resolve_dialect(&self) -> ApiDialect {
        resolve_api_dialect(self.api, &self.config_model, &self.api_base, &self.api_key)
    }

    pub fn resolved_model(&self) -> String {
        self.model.clone()
    }

    pub fn refresh_dialect(&mut self, model: &str, api_base: Option<&str>, api_key: Option<&str>) {
        if let Some(base) = api_base {
            self.api_base = base.trim_end_matches('/').to_string();
        }
        if let Some(key) = api_key {
            self.api_key = key.to_string();
        }
        self.config_model = model.trim().to_string();
        self.model = crate::model_id::resolve_model_for_api(model, &self.api_base);
    }
}

/// Resolve which API dialect to use for the given model, endpoint, and credentials.
///
/// Codex models follow OpenClaw-style routing:
/// - OAuth / subscription → `OpenAiChatgptResponses` (`chatgpt.com/backend-api/codex`)
/// - API key on OpenAI Platform → `OpenAiResponses` (`api.openai.com/v1/responses`)
pub fn resolve_api_dialect(
    api: ApiProtocol,
    model: &str,
    api_base: &str,
    api_key: &str,
) -> ApiDialect {
    match api {
        ApiProtocol::Auto => resolve_auto_api_dialect(model, api_base, api_key),
        ApiProtocol::OpenAiCompletions => ApiDialect::OpenAiCompletions,
        ApiProtocol::OpenAiResponses => ApiDialect::OpenAiResponses,
        ApiProtocol::AnthropicMessages => ApiDialect::AnthropicMessages,
        ApiProtocol::GoogleGenerativeAi => ApiDialect::GoogleGenerative,
    }
}

fn resolve_auto_api_dialect(model: &str, api_base: &str, api_key: &str) -> ApiDialect {
    if is_codex_endpoint(api_base) {
        return ApiDialect::OpenAiChatgptResponses;
    }
    if is_codex_model(model) {
        if has_usable_api_key(api_key) && is_openai_api_base(api_base) {
            return ApiDialect::OpenAiResponses;
        }
        if is_openai_api_base(api_base) && !has_usable_api_key(api_key) {
            return ApiDialect::OpenAiChatgptResponses;
        }
    }
    if is_anthropic_native_endpoint(api_base) {
        return ApiDialect::AnthropicMessages;
    }
    if is_google_generative_endpoint(api_base) {
        return ApiDialect::GoogleGenerative;
    }
    ApiDialect::OpenAiCompletions
}

/// Official Gemini native host, excluding the OpenAI-compatible `/openai`
/// suffix (which must keep using Chat Completions).
fn is_google_generative_endpoint(api_base: &str) -> bool {
    let base = api_base.trim().to_lowercase();
    normalize_host(&base).as_deref() == Some("generativelanguage.googleapis.com")
        && !base.contains("/openai")
}

fn has_usable_api_key(api_key: &str) -> bool {
    !api_key.trim().is_empty()
}

pub fn is_openai_api_base(api_base: &str) -> bool {
    normalize_host(api_base)
        .as_deref()
        .is_some_and(|host| host == "api.openai.com")
}

fn is_codex_endpoint(api_base: &str) -> bool {
    let base = api_base.trim().to_lowercase();
    base.contains("backend-api/codex")
        || (base.contains("chatgpt.com") && base.contains("codex"))
        || base.contains("chat.openai.com") && base.contains("codex")
}

fn is_anthropic_native_endpoint(api_base: &str) -> bool {
    normalize_host(api_base)
        .as_deref()
        .is_some_and(|host| host == "api.anthropic.com")
}

fn normalize_host(api_base: &str) -> Option<String> {
    let trimmed = api_base.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    without_scheme.split('/').next().map(|h| h.to_lowercase())
}

/// Dispatch a chat completion to the adapter for `dialect`.
pub async fn stream_simple(
    dialect: ApiDialect,
    ctx: &StreamContext,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    stream: bool,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    reasoning: ReasoningEffort,
) -> Result<LlmResponse, AishError> {
    match dialect {
        ApiDialect::OpenAiCompletions => {
            openai_completions::stream(
                ctx,
                messages,
                tools,
                stream,
                temperature,
                max_tokens,
                reasoning,
            )
            .await
        }
        ApiDialect::OpenAiResponses => {
            openai_responses::stream(
                ctx,
                messages,
                tools,
                stream,
                temperature,
                max_tokens,
                reasoning,
            )
            .await
        }
        ApiDialect::AnthropicMessages => {
            anthropic_messages::stream(
                ctx,
                messages,
                tools,
                stream,
                temperature,
                max_tokens,
                reasoning,
            )
            .await
        }
        ApiDialect::OpenAiChatgptResponses => {
            openai_chatgpt_responses::stream(
                ctx,
                messages,
                tools,
                stream,
                temperature,
                max_tokens,
                reasoning,
            )
            .await
        }
        ApiDialect::GoogleGenerative => {
            google_generative::stream(
                ctx,
                messages,
                tools,
                stream,
                temperature,
                max_tokens,
                reasoning,
            )
            .await
        }
    }
}

/// Test connectivity for the given dialect.
pub async fn test_connection(dialect: ApiDialect, ctx: &StreamContext) -> Result<(), String> {
    match dialect {
        ApiDialect::OpenAiCompletions => test_openai_completions_connection(ctx).await,
        ApiDialect::OpenAiResponses => openai_responses::test_connection(ctx).await,
        ApiDialect::AnthropicMessages => anthropic_messages::test_connection(ctx).await,
        ApiDialect::OpenAiChatgptResponses => openai_chatgpt_responses::test_connection(ctx).await,
        ApiDialect::GoogleGenerative => google_generative::test_connection(ctx).await,
    }
}

/// Heuristic: does this error look like the endpoint rejected a reasoning /
/// thinking request field (typically HTTP 400 "unknown/unrecognized field"
/// or "unsupported reasoning effort")?
///
/// Used to retry once without the field so a provider that predates
/// reasoning controls does not break the whole turn.
pub(crate) fn looks_like_reasoning_rejection(message: &str) -> bool {
    let lower = message.to_lowercase();
    let bad_request =
        lower.contains("400") || lower.contains("422") || lower.contains("bad request");
    bad_request && body_mentions_reasoning_field(message)
}

/// Does the error body name an actual reasoning field?
///
/// Callers that already know the HTTP status (e.g. the Anthropic adapter's
/// 400 branch) should use this directly: the raw response body need not
/// contain the numeric status.
pub(crate) fn body_mentions_reasoning_field(message: &str) -> bool {
    let lower = message.to_lowercase();
    // A generic "unknown tool" / "invalid content" error must not trigger a
    // retry that just repeats the same invalid request.
    lower.contains("reasoning")
        || lower.contains("thinking")
        || lower.contains("enable_thinking")
        || lower.contains("chat_template_kwargs")
        || lower.contains("output_config")
        || lower.contains("effort")
}

/// Should a request be retried with the reasoning field removed?
///
/// Only when the caller actually asked for a non-`Auto` level and the error
/// looks like a field rejection.
pub(crate) fn should_retry_without_reasoning(reasoning: ReasoningEffort, error: &str) -> bool {
    !reasoning.is_auto() && looks_like_reasoning_rejection(error)
}

pub(crate) fn format_http_error(api_base: &str, status: reqwest::StatusCode, body: &str) -> String {
    if let Some(hint) = crate::providers::opencode_go::error_hint(api_base, body) {
        return format!("API error {}: {}\n{}", status, body.trim(), hint);
    }

    let hint = match status.as_u16() {
        401 | 403 => "Authentication failed. Please check your API key.".to_string(),
        404 => {
            "Model not found. The model name may be incorrect or the API endpoint may not support it."
                .to_string()
        }
        429 => "Rate limited. Please wait a moment and try again.".to_string(),
        500..=599 => "Server error. The API provider may be experiencing issues.".to_string(),
        _ => String::new(),
    };

    if hint.is_empty() {
        format!("API error {}: {}", status, body.trim())
    } else {
        format!("API error {}: {}\n{}", status, body.trim(), hint)
    }
}

// ---------------------------------------------------------------------------
// HTTP retry helpers — shared across all dialect adapters.
// ---------------------------------------------------------------------------

/// Maximum number of retry attempts for transient HTTP failures.
/// Total attempts = MAX_HTTP_RETRIES + 1 (initial attempt + retries).
pub(crate) const MAX_HTTP_RETRIES: u32 = 3;

/// HTTP status codes that indicate a transient failure worth retrying:
/// rate limiting (429) and common server-side errors (500/502/503/504).
/// Excludes 501 (Not Implemented) and 5xx codes that signal bugs.
pub(crate) fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

/// Network-layer errors (connection, timeout, connection reset) that are
/// typically transient and safe to retry.
pub(crate) fn is_retryable_network_err(e: &reqwest::Error) -> bool {
    e.is_connect() || e.is_timeout()
}

/// Exponential backoff delay for a retry attempt (0-indexed).
/// Returns 0 for the first attempt (no delay before initial request).
/// Sequence: attempt 0 = 0ms, 1 = 500ms, 2 = 1000ms, 3 = 2000ms.
pub(crate) fn retry_backoff_delay(attempt: u32) -> std::time::Duration {
    match attempt {
        0 => std::time::Duration::ZERO,
        n => std::time::Duration::from_millis(500u64 << (n - 1).min(4)),
    }
}

/// `max_tokens` sent to Anthropic-compatible endpoints when the config leaves
/// it unset. The Anthropic Messages API requires the field, so an explicit
/// "unset" must still carry a number. 64k is the lowest output ceiling among
/// current Claude models (Haiku 4.5 = 64k, Sonnet 4.5 = 64k, Opus 4.6 = 128k);
/// a larger value would be rejected with a 400 by the lower-ceiling models.
pub(crate) const ANTHROPIC_FALLBACK_MAX_TOKENS: u32 = 64_000;
/// Resolve the output cap for a request.
///
/// Unset (`None`) or `0` means "no cap". OpenAI-compatible endpoints omit the
/// field entirely; Anthropic requires it and gets [`ANTHROPIC_FALLBACK_MAX_TOKENS`].
pub(crate) fn effective_max_tokens(max_tokens: Option<u32>) -> u32 {
    match max_tokens {
        None | Some(0) => ANTHROPIC_FALLBACK_MAX_TOKENS,
        Some(n) => n,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Read one HTTP request and return its body.
    pub(crate) async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
        let raw = read_request_raw(socket).await;
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let content_len = head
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
        body[..content_len.min(body.len())].to_string()
    }

    /// Read one HTTP request and return the raw request line, headers, and body.
    pub(crate) async fn read_request_raw(socket: &mut tokio::net::TcpStream) -> String {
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
        String::from_utf8_lossy(&buf).to_string()
    }

    /// Write one HTTP response and close the connection.
    pub(crate) async fn write_response(
        socket: &mut tokio::net::TcpStream,
        status: &str,
        body: &str,
    ) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }

    /// Start a one-shot HTTP server that returns `response_body` with 200 and
    /// captures the JSON request body.
    ///
    /// Returns the bound address and a task yielding the request body. The
    /// caller formats the API base from `addr` so the adapter appends its own
    /// path (`/v1/messages`, `/responses`, `/chat/completions`, ...).
    pub(crate) async fn one_shot_server(
        response_body: &'static str,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = read_request(&mut socket).await;
            write_response(&mut socket, "200 OK", response_body).await;
            body
        });
        (addr, handle)
    }

    /// Like [`one_shot_server`], but yields the raw request line, headers, and body.
    pub(crate) async fn one_shot_server_raw(
        response_body: &'static str,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let raw = read_request_raw(&mut socket).await;
            write_response(&mut socket, "200 OK", response_body).await;
            raw
        });
        (addr, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::codex::CODEX_DEFAULT_BASE_URL;

    #[test]
    fn reasoning_rejection_requires_a_reasoning_field_name() {
        assert!(looks_like_reasoning_rejection(
            "API error 400: Unknown field reasoning_effort"
        ));
        assert!(looks_like_reasoning_rejection(
            "API error 400: unsupported thinking type"
        ));
        assert!(looks_like_reasoning_rejection(
            "HTTP error: 400 unexpected keyword argument 'enable_thinking'"
        ));
        assert!(!looks_like_reasoning_rejection(
            "API error 400: Unknown tool 'foo'"
        ));
        assert!(!looks_like_reasoning_rejection(
            "API error 400: invalid message content"
        ));
        assert!(!looks_like_reasoning_rejection(
            "API error 401: unauthorized"
        ));
        // Raw bodies checked by a caller that already knows the status.
        assert!(body_mentions_reasoning_field(
            r#"{"error":{"message":"unsupported thinking type"}}"#
        ));
        assert!(!body_mentions_reasoning_field(
            r#"{"error":{"message":"Unknown tool 'foo'"}}"#
        ));
    }

    #[test]
    fn test_resolve_api_dialect_openrouter_claude() {
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "anthropic/claude-3-opus",
                "https://openrouter.ai/api/v1",
                "sk-test"
            ),
            ApiDialect::OpenAiCompletions
        );
    }

    #[test]
    fn test_resolve_api_dialect_anthropic_native() {
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "claude-3-opus",
                "https://api.anthropic.com",
                "sk-ant"
            ),
            ApiDialect::AnthropicMessages
        );
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "claude-3-opus",
                "https://api.anthropic.com/v1",
                "sk-ant"
            ),
            ApiDialect::AnthropicMessages
        );
    }

    #[test]
    fn test_resolve_api_dialect_codex_model_api_key() {
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "openai-codex/gpt-5.4",
                "https://api.openai.com/v1",
                "sk-test"
            ),
            ApiDialect::OpenAiResponses
        );
    }

    #[test]
    fn test_resolve_api_dialect_codex_model_oauth() {
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "openai-codex/gpt-5.4",
                "https://api.openai.com/v1",
                ""
            ),
            ApiDialect::OpenAiChatgptResponses
        );
    }

    #[test]
    fn test_resolve_api_dialect_codex_endpoint() {
        assert_eq!(
            resolve_api_dialect(ApiProtocol::Auto, "gpt-5.4", CODEX_DEFAULT_BASE_URL, ""),
            ApiDialect::OpenAiChatgptResponses
        );
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "gpt-5.4",
                CODEX_DEFAULT_BASE_URL,
                "sk-test"
            ),
            ApiDialect::OpenAiChatgptResponses
        );
    }

    #[test]
    fn test_resolve_api_dialect_codex_model_on_openrouter() {
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "openai-codex/gpt-5.4",
                "https://openrouter.ai/api/v1",
                "sk-or-test"
            ),
            ApiDialect::OpenAiCompletions
        );
    }

    #[test]
    fn test_is_openai_api_base() {
        assert!(is_openai_api_base("https://api.openai.com/v1"));
        assert!(is_openai_api_base("https://api.openai.com"));
        assert!(!is_openai_api_base("https://chatgpt.com/backend-api/codex"));
    }

    #[test]
    fn test_is_anthropic_native_endpoint() {
        assert!(is_anthropic_native_endpoint("https://api.anthropic.com"));
        assert!(is_anthropic_native_endpoint("https://api.anthropic.com/v1"));
        assert!(!is_anthropic_native_endpoint(
            "https://openrouter.ai/api/v1"
        ));
    }
    #[test]
    fn auto_detects_native_google_but_not_openai_compat_endpoint() {
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "gemini-2.5-pro",
                "https://generativelanguage.googleapis.com",
                "key"
            ),
            ApiDialect::GoogleGenerative
        );
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "gemini-2.5-pro",
                "https://generativelanguage.googleapis.com/v1beta",
                "key"
            ),
            ApiDialect::GoogleGenerative
        );
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::Auto,
                "gemini-2.5-pro",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "key"
            ),
            ApiDialect::OpenAiCompletions
        );
    }

    #[test]
    fn explicit_protocol_overrides_auto_inference() {
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::OpenAiResponses,
                "claude-3-opus",
                "https://api.anthropic.com",
                "sk-ant"
            ),
            ApiDialect::OpenAiResponses
        );
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::AnthropicMessages,
                "gpt-4o",
                "https://api.openai.com/v1",
                "sk-test"
            ),
            ApiDialect::AnthropicMessages
        );
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::OpenAiCompletions,
                "openai-codex/gpt-5.4",
                "https://api.openai.com/v1",
                "sk-test"
            ),
            ApiDialect::OpenAiCompletions
        );
        assert_eq!(
            resolve_api_dialect(
                ApiProtocol::GoogleGenerativeAi,
                "gemini-2.5-pro",
                "https://generativelanguage.googleapis.com",
                "key"
            ),
            ApiDialect::GoogleGenerative
        );
    }

    #[test]
    fn stream_context_defaults_to_auto_and_preserves_explicit_protocol() {
        let mut ctx = StreamContext::new("https://api.anthropic.com", "k", "claude-3", None);
        assert_eq!(ctx.api, ApiProtocol::Auto);
        assert_eq!(ctx.resolve_dialect(), ApiDialect::AnthropicMessages);

        ctx.set_api(ApiProtocol::OpenAiResponses);
        ctx.refresh_dialect("gpt-4o", Some("https://api.openai.com/v1"), Some("sk"));
        assert_eq!(ctx.api, ApiProtocol::OpenAiResponses);
        assert_eq!(ctx.resolve_dialect(), ApiDialect::OpenAiResponses);
    }

    #[tokio::test]
    async fn explicit_dialects_send_their_own_paths() {
        use super::test_support;

        let (addr, server) = test_support::one_shot_server_raw(
            r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let ctx = StreamContext::new(&format!("http://{addr}/v1"), "sk", "gpt-4o", None);
        stream_simple(
            ApiDialect::OpenAiCompletions,
            &ctx,
            &[ChatMessage::user("hi")],
            None,
            false,
            None,
            None,
            ReasoningEffort::Auto,
        )
        .await
        .unwrap();
        let raw = server.await.unwrap().to_lowercase();
        assert!(
            raw.starts_with("post /v1/chat/completions "),
            "request was: {raw}"
        );
        assert!(raw.contains("authorization: bearer sk"));

        let (addr, server) = test_support::one_shot_server_raw("{}").await;
        let ctx = StreamContext::new(&format!("http://{addr}/v1"), "sk", "gpt-5", None);
        test_connection(ApiDialect::OpenAiResponses, &ctx)
            .await
            .unwrap();
        let raw = server.await.unwrap().to_lowercase();
        assert!(raw.starts_with("post /v1/responses "), "request was: {raw}");

        let (addr, server) = test_support::one_shot_server_raw("{}").await;
        let ctx = StreamContext::new(&format!("http://{addr}"), "sk-ant", "claude-3", None);
        test_connection(ApiDialect::AnthropicMessages, &ctx)
            .await
            .unwrap();
        let raw = server.await.unwrap().to_lowercase();
        assert!(raw.starts_with("post /v1/messages "), "request was: {raw}");
        assert!(raw.contains("x-api-key: sk-ant"));

        let (addr, server) = test_support::one_shot_server_raw("{}").await;
        let ctx = StreamContext::new(&format!("http://{addr}"), "g-key", "gemini-2.5-pro", None);
        test_connection(ApiDialect::GoogleGenerative, &ctx)
            .await
            .unwrap();
        let raw = server.await.unwrap().to_lowercase();
        assert!(
            raw.starts_with("post /v1beta/models/gemini-2.5-pro:generatecontent "),
            "request was: {raw}"
        );
        assert!(raw.contains("x-goog-api-key: g-key"));
    }
}
