use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::StreamExt;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;

use crate::cancel::CancelListener;
use crate::config::ServerSettings;
use crate::redact::{redact_url_for_log, sanitize_diagnostic_text};
use crate::sse::{SseDecoder, SseEvent};
use crate::types::{
    classify_frames, IncomingFrame, JsonRpcError, JsonRpcId, McpError, McpFailureClass,
    McpFailureStage, McpTransport, TransportEvent, TransportKind,
};

use super::wire::{
    answers, cancelled_payload, insert_header, is_event_stream, notification_payload,
    request_payload, response_payload, response_result, same_origin, wait_for_cancel,
    wait_for_deadline, ChainedError, TooManyRedirects,
};
use super::{
    CANCEL_NOTIFY_TIMEOUT, CLOSE_DELETE_TIMEOUT, MAX_REDIRECTS, MAX_RESPONSE_BYTES,
    PROTOCOL_VERSION_HEADER, SESSION_ID_HEADER,
};

pub fn create_http_transport(
    settings: &ServerSettings,
    events: UnboundedSender<TransportEvent>,
) -> Result<Arc<dyn McpTransport>, McpError> {
    let Some(url) = settings.url.clone() else {
        return Err(McpError::new(
            &settings.name,
            TransportKind::Http,
            McpFailureStage::Connect,
            McpFailureClass::Connect,
            false,
            "MCP HTTP server has no url configured",
        ));
    };
    let client = reqwest::Client::builder()
        // Per-request deadlines are enforced by the transport itself, so the
        // client must not impose a global timeout on long-poll shaped calls.
        // Redirects are restricted to the configured origin: reqwest strips only
        // a fixed set of credential headers on a cross-host hop, so every
        // configured header (an API key, the echoed session id) and - on a
        // 307/308 - the whole JSON-RPC body would be re-sent to whatever host
        // the server points at next. A cross-origin hop is refused instead.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > MAX_REDIRECTS {
                return attempt.error(TooManyRedirects);
            }
            match attempt.previous().first() {
                Some(origin) if same_origin(origin, attempt.url()) => attempt.follow(),
                _ => attempt.stop(),
            }
        }))
        .build()
        .map_err(|error| {
            McpError::transport_error(
                &settings.name,
                TransportKind::Http,
                McpFailureStage::Connect,
                &ChainedError::new(&error),
            )
        })?;
    // `MCP-Protocol-Version` belongs to the transport: a configured copy could
    // pin a revision the server never negotiated.
    let configured_headers = settings
        .headers
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case(PROTOCOL_VERSION_HEADER))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let (shutdown_tx, _) = watch::channel(false);
    Ok(Arc::new(HttpTransport {
        inner: Arc::new(Inner {
            server: settings.name.clone(),
            url,
            configured_headers,
            client,
            timeout: settings.effective_timeout(),
            events,
            session_id: parking_lot::Mutex::new(None),
            protocol_version: parking_lot::Mutex::new(None),
            connected: AtomicBool::new(true),
            next_request_id: AtomicU64::new(1),
            shutdown_tx,
        }),
    }))
}

/// Shared, internally cloned state of one HTTP transport.
struct Inner {
    server: String,
    url: String,
    /// Configured headers with `MCP-Protocol-Version` already stripped.
    configured_headers: Vec<(String, String)>,
    client: reqwest::Client,
    timeout: Option<Duration>,
    events: UnboundedSender<TransportEvent>,
    session_id: parking_lot::Mutex<Option<String>>,
    protocol_version: parking_lot::Mutex<Option<String>>,
    connected: AtomicBool,
    next_request_id: AtomicU64,
    /// Flipped once by `close()`; every bounded operation races it, which is
    /// how in-flight requests are abandoned.
    shutdown_tx: watch::Sender<bool>,
}

struct HttpTransport {
    inner: Arc<Inner>,
}

impl Inner {
    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Headers every request starts from: configured entries plus the
    /// negotiated protocol revision.
    fn base_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &self.configured_headers {
            insert_header(&mut headers, name, value);
        }
        if let Some(version) = self.protocol_version.lock().clone() {
            insert_header(&mut headers, PROTOCOL_VERSION_HEADER, &version);
        }
        headers
    }

    /// Headers of a JSON-RPC POST. Generated values replace configured ones
    /// with the same case-insensitive name.
    fn post_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = self.base_headers();
        insert_header(&mut headers, "Content-Type", "application/json");
        insert_header(
            &mut headers,
            "Accept",
            "application/json, text/event-stream",
        );
        if let Some(session) = self.session_id.lock().clone() {
            insert_header(&mut headers, SESSION_ID_HEADER, &session);
        }
        headers
    }

    /// Remember an `Mcp-Session-Id` handed out by the server.
    fn remember_session(&self, response: &reqwest::Response) {
        let Some(value) = response.headers().get(SESSION_ID_HEADER) else {
            return;
        };
        let Ok(session) = value.to_str() else {
            return;
        };
        if session.is_empty() {
            return;
        }
        *self.session_id.lock() = Some(session.to_string());
    }

    /// Normalize an HTTP client, connection or body-read failure into the
    /// failure taxonomy, keeping the cause chain in the message.
    fn transport_failure(&self, stage: McpFailureStage, error: &dyn std::error::Error) -> McpError {
        McpError::transport_error(
            &self.server,
            TransportKind::Http,
            stage,
            &ChainedError::new(error),
        )
    }

    /// POST one payload, learning the session id and rejecting non-2xx statuses.
    async fn send_post(&self, payload: &str) -> Result<reqwest::Response, McpError> {
        let request = self
            .client
            .post(&self.url)
            .headers(self.post_headers())
            .body(payload.to_string());
        let response = request
            .send()
            .await
            .map_err(|error| self.transport_failure(McpFailureStage::Connect, &error))?;
        self.remember_session(&response);
        let status = response.status();
        if !status.is_success() {
            let body = self.read_body(response).await?;
            let code = status.as_u16();
            return Err(McpError::new(
                &self.server,
                TransportKind::Http,
                McpFailureStage::Receive,
                McpFailureClass::HttpStatus,
                matches!(code, 404 | 502 | 503),
                format!(
                    "HTTP {code}: {}",
                    sanitize_diagnostic_text(&String::from_utf8_lossy(&body))
                ),
            ));
        }
        Ok(response)
    }

    /// Read a response body, refusing one past [`MAX_RESPONSE_BYTES`].
    ///
    /// `Response::bytes()` would buffer whatever the server sends; a server
    /// that streams an endless answer must fail the request instead.
    async fn read_body(&self, mut response: reqwest::Response) -> Result<Vec<u8>, McpError> {
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(self.oversized_body());
        }
        let mut body: Vec<u8> = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|error| self.transport_failure(McpFailureStage::Receive, &error))?;
            let Some(chunk) = chunk else {
                return Ok(body);
            };
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(self.oversized_body());
            }
            body.extend_from_slice(&chunk);
        }
    }

    /// Failure reported for a response body past [`MAX_RESPONSE_BYTES`].
    fn oversized_body(&self) -> McpError {
        McpError::new(
            &self.server,
            TransportKind::Http,
            McpFailureStage::Receive,
            McpFailureClass::MalformedResponse,
            false,
            format!("HTTP response body exceeded the {MAX_RESPONSE_BYTES}-byte cap"),
        )
    }

    /// Failure for one SSE line that exceeded the decoder's cap.
    fn oversized_sse_line(&self) -> McpError {
        McpError::new(
            &self.server,
            TransportKind::Http,
            McpFailureStage::Receive,
            McpFailureClass::MalformedResponse,
            false,
            format!("SSE line exceeded {} bytes", crate::sse::MAX_SSE_LINE_BYTES),
        )
    }

    /// Send a request and resolve its JSON-RPC result.
    async fn post_request(&self, payload: &str, expected: u64) -> Result<Value, McpError> {
        let response = self.send_post(payload).await?;
        if is_event_stream(&response) {
            self.read_sse_response(response, expected).await
        } else {
            self.read_json_response(response, expected).await
        }
    }

    /// JSON response path: one POST carries one response envelope, which the
    /// reference implementation does not correlate against the request id.
    async fn read_json_response(
        &self,
        response: reqwest::Response,
        expected: u64,
    ) -> Result<Value, McpError> {
        let body = self.read_body(response).await?;
        let value: Value = serde_json::from_slice(&body).map_err(|error| {
            McpError::new(
                &self.server,
                TransportKind::Http,
                McpFailureStage::Decode,
                McpFailureClass::MalformedResponse,
                false,
                format!("Malformed JSON-RPC response: {error}"),
            )
        })?;
        let mut result = None;
        for frame in classify_frames(&value) {
            match frame {
                IncomingFrame::Response(frame) => {
                    if result.is_none() {
                        result = Some(response_result(&self.server, frame)?);
                    }
                }
                other => self.forward_frame(other),
            }
        }
        result.ok_or_else(|| {
            McpError::new(
                &self.server,
                TransportKind::Http,
                McpFailureStage::Decode,
                McpFailureClass::MalformedResponse,
                false,
                format!("Malformed JSON-RPC response for request ID {expected}"),
            )
        })
    }

    /// SSE response path: frames arrive until the one answering `expected`
    /// shows up; every other frame is forwarded to the owner.
    async fn read_sse_response(
        &self,
        response: reqwest::Response,
        expected: u64,
    ) -> Result<Value, McpError> {
        let mut decoder = SseDecoder::new();
        let mut stream = response.bytes_stream();
        let mut total = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|error| self.transport_failure(McpFailureStage::Receive, &error))?;
            total += chunk.len();
            if total > MAX_RESPONSE_BYTES {
                return Err(self.oversized_body());
            }
            let events = decoder.push(&chunk);
            if decoder.overflowed() {
                // One line exceeded the decoder's cap: report the real cause
                // instead of the generic "no response" below, *before*
                // consuming events from the same chunk — the decoder contract
                // is that an oversized line fails the response.
                return Err(self.oversized_sse_line());
            }
            for event in events {
                if let Some(result) = self.consume_event(&event, Some(expected))? {
                    return Ok(result);
                }
            }
        }
        for event in decoder.finish() {
            if let Some(result) = self.consume_event(&event, Some(expected))? {
                return Ok(result);
            }
        }
        // The server accepted the request and then closed the stream without
        // answering it; the request must not be replayed.
        Err(McpError::new(
            &self.server,
            TransportKind::Http,
            McpFailureStage::Receive,
            McpFailureClass::MalformedResponse,
            false,
            format!("No response received for request ID {expected}"),
        ))
    }

    /// Classify one SSE event. Returns the request result when the event
    /// carries the response being awaited.
    fn consume_event(
        &self,
        event: &SseEvent,
        expected: Option<u64>,
    ) -> Result<Option<Value>, McpError> {
        // Control frames (comments, `retry:`/`id:` bookkeeping) carry no data.
        if event.data.is_empty() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(&event.data).map_err(|error| {
            McpError::new(
                &self.server,
                TransportKind::Http,
                McpFailureStage::Decode,
                McpFailureClass::MalformedResponse,
                false,
                format!("Malformed SSE payload: {error}"),
            )
        })?;
        for frame in classify_frames(&value) {
            match frame {
                IncomingFrame::Response(frame) => {
                    if expected.is_some_and(|expected| answers(&frame.id, expected)) {
                        return response_result(&self.server, frame).map(Some);
                    }
                }
                other => self.forward_frame(other),
            }
        }
        Ok(None)
    }

    /// Hand a non-response frame to the transport owner. Responses with an
    /// unrelated id are dropped: only the request that awaits one can use it.
    fn forward_frame(&self, frame: IncomingFrame) {
        if !self.is_connected() {
            return;
        }
        let event = match frame {
            IncomingFrame::Notification { method, params } => {
                TransportEvent::Notification { method, params }
            }
            IncomingFrame::Request { id, method, params } => {
                TransportEvent::Request { id, method, params }
            }
            IncomingFrame::Response(_) => return,
        };
        let _ = self.events.send(event);
    }

    /// POST a notification or a server-request response. The server answers
    /// with 2xx (often 202) and no JSON-RPC frame of its own.
    async fn post_without_response(self: &Arc<Self>, payload: &str) -> Result<(), McpError> {
        let response = self.send_post(payload).await?;
        if is_event_stream(&response) {
            // The server may piggyback server-to-client traffic on this body;
            // its drain must not delay the caller.
            let inner = Arc::clone(self);
            tokio::spawn(async move { inner.drain_sse(response).await });
        }
        Ok(())
    }

    /// Drain a fire-and-forget SSE body until the server closes it or the
    /// transport shuts down, forwarding every frame it carries.
    async fn drain_sse(self: &Arc<Self>, response: reqwest::Response) {
        let mut decoder = SseDecoder::new();
        let mut stream = response.bytes_stream();
        let mut shutdown = self.shutdown_tx.subscribe();
        loop {
            let chunk = tokio::select! {
                _ = shutdown.changed() => return,
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = chunk else {
                break;
            };
            let Ok(chunk) = chunk else {
                return;
            };
            let events = decoder.push(&chunk);
            if decoder.overflowed() {
                // A peer that never terminates a line must not keep this
                // background drain alive: the stream is malformed, so stop
                // reading it without forwarding anything from this chunk.
                return;
            }
            for event in events {
                let _ = self.consume_event(&event, None);
            }
        }
        for event in decoder.finish() {
            let _ = self.consume_event(&event, None);
        }
    }

    /// Race `work` against the per-request deadline, caller cancellation and
    /// transport shutdown.
    async fn bounded<T, F>(
        &self,
        cancel: Option<Arc<CancelListener>>,
        work: F,
    ) -> Result<T, McpError>
    where
        F: Future<Output = Result<T, McpError>>,
    {
        let mut shutdown = self.shutdown_tx.subscribe();
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => result,
            _ = shutdown.changed() => Err(McpError::closed(&self.server, TransportKind::Http)),
            _ = wait_for_cancel(cancel) => {
                Err(McpError::cancelled(&self.server, TransportKind::Http))
            }
            limit = wait_for_deadline(self.timeout) => {
                Err(McpError::timeout(&self.server, TransportKind::Http, limit))
            }
        }
    }

    /// Best-effort `notifications/cancelled` for a request the client gave up on.
    ///
    /// A cancellation or a deadline only stopped *this* client from waiting; the
    /// server keeps working on the tool call until it is told otherwise. The
    /// POST runs on its own task so the cancel path never waits on the network,
    /// and it is bounded so the task cannot outlive the request by much.
    fn notify_cancelled(self: &Arc<Self>, id: u64, error: &McpError) {
        if !matches!(
            error.failure,
            McpFailureClass::Cancelled | McpFailureClass::Timeout
        ) || !self.is_connected()
        {
            return;
        }
        let payload = cancelled_payload(
            JsonRpcId::Number(id as i64),
            "the client gave up on the request",
        );
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let send = inner.post_without_response(&payload);
            let _ = tokio::time::timeout(CANCEL_NOTIFY_TIMEOUT, send).await;
        });
    }

    /// Mark the transport dead, abandon in-flight work, end the server session
    /// and announce the closure exactly once.
    async fn close(&self) {
        if !self.connected.swap(false, Ordering::SeqCst) {
            return;
        }
        self.shutdown_tx.send_replace(true);
        // Read the session out of the lock before awaiting: the guard is not
        // `Send` and must not live across the request below.
        let session = self.session_id.lock().clone();
        if let Some(session) = session {
            let mut headers = self.base_headers();
            insert_header(&mut headers, SESSION_ID_HEADER, &session);
            let request = self.client.delete(&self.url).headers(headers).send();
            let limit = self.timeout.unwrap_or(CLOSE_DELETE_TIMEOUT);
            // Session termination is best-effort: the server may already be gone.
            let _ = tokio::time::timeout(limit, request).await;
            *self.session_id.lock() = None;
        }
        let _ = self.events.send(TransportEvent::Closed { error: None });
    }
}

impl McpTransport for HttpTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Http
    }

    fn endpoint_label(&self) -> String {
        redact_url_for_log(&self.inner.url)
    }

    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
        cancel: Option<Arc<CancelListener>>,
    ) -> BoxFuture<'a, Result<Value, McpError>> {
        Box::pin(async move {
            let inner = &self.inner;
            if !inner.is_connected() {
                return Err(McpError::closed(&inner.server, TransportKind::Http));
            }
            let id = inner.next_request_id.fetch_add(1, Ordering::Relaxed);
            let payload = request_payload(id, method, params);
            match inner
                .bounded(cancel, inner.post_request(&payload, id))
                .await
            {
                Ok(value) => Ok(value),
                Err(error) => {
                    inner.notify_cancelled(id, &error);
                    Err(error)
                }
            }
        })
    }

    fn notify<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            let inner = &self.inner;
            if !inner.is_connected() {
                return Err(McpError::closed(&inner.server, TransportKind::Http));
            }
            let payload = notification_payload(method, params);
            inner
                .bounded(None, inner.post_without_response(&payload))
                .await
        })
    }

    fn respond<'a>(
        &'a self,
        id: JsonRpcId,
        result: Result<Value, JsonRpcError>,
    ) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            let inner = &self.inner;
            if !inner.is_connected() {
                return Err(McpError::closed(&inner.server, TransportKind::Http));
            }
            let payload = response_payload(&id, result);
            inner
                .bounded(None, inner.post_without_response(&payload))
                .await
        })
    }

    fn set_protocol_version(&self, version: String) {
        *self.inner.protocol_version.lock() = Some(version);
    }

    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move { self.inner.close().await })
    }
}
