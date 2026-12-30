use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::*;
use crate::cancel::CancelListener;
use crate::config::ServerSettings;
use crate::types::{
    JsonRpcId, McpFailureClass, McpFailureStage, McpTransport, SideEffects, TransportEvent,
    TransportKind, TrustLevel, DEFAULT_MAX_OUTPUT_BYTES,
};

// -----------------------------------------------------------------------
// Minimal HTTP/1.1 fake server
// -----------------------------------------------------------------------

/// One request as the fake server saw it on the wire.
#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json_body(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }

    /// `true` when a header with this name is present.
    fn has_header(&self, name: &str) -> bool {
        self.header(name).is_some()
    }
}

/// The canned response for one request. `pieces` are written as separate
/// HTTP chunks when `chunked`, which also forces the client to observe
/// several body reads instead of one coalesced buffer.
struct Reply {
    status: u16,
    reason: &'static str,
    content_type: String,
    headers: Vec<(String, String)>,
    pieces: Vec<Vec<u8>>,
    chunked: bool,
    piece_delay: Duration,
    delay: Duration,
}

impl Reply {
    fn new(status: u16, reason: &'static str, content_type: &str, pieces: Vec<String>) -> Self {
        Self {
            status,
            reason,
            content_type: content_type.to_string(),
            headers: Vec::new(),
            pieces: pieces.into_iter().map(String::into_bytes).collect(),
            chunked: false,
            piece_delay: Duration::ZERO,
            delay: Duration::ZERO,
        }
    }

    fn json(body: impl Into<String>) -> Self {
        Self::new(200, "OK", "application/json", vec![body.into()])
    }

    fn sse(pieces: Vec<String>) -> Self {
        let mut reply = Self::new(200, "OK", "text/event-stream", pieces);
        reply.chunked = true;
        reply.piece_delay = Duration::from_millis(20);
        reply
    }

    fn plain(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self::new(status, reason, "text/plain", vec![body.into()])
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Wait before sending response headers, to exercise client deadlines.
    fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

type Handler = Box<dyn Fn(&RecordedRequest) -> Reply + Send + 'static>;

fn handler<F>(f: F) -> Handler
where
    F: Fn(&RecordedRequest) -> Reply + Send + 'static,
{
    Box::new(f)
}

/// A JSON-RPC response echoing the request id, which keeps the tests
/// independent of the transport's id allocation.
fn json_response(request: &RecordedRequest, result: Value) -> Reply {
    Reply::json(
        json!({ "jsonrpc": "2.0", "id": request.json_body()["id"].clone(), "result": result })
            .to_string(),
    )
}

struct FakeServer {
    url: String,
    requests: mpsc::UnboundedReceiver<RecordedRequest>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    /// Serve exactly one request per handler, in order, on random ports.
    async fn start(handlers: Vec<Handler>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, requests) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for handler in handlers {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let request = read_request(&mut socket).await;
                let reply = handler(&request);
                let _ = tx.send(request);
                write_reply(&mut socket, reply).await;
            }
        });
        Self {
            url: format!("http://{addr}/mcp"),
            requests,
            task,
        }
    }

    async fn next_request(&mut self) -> RecordedRequest {
        self.requests
            .recv()
            .await
            .expect("server recorded a request")
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(socket: &mut TcpStream) -> RecordedRequest {
    let mut buffer = Vec::new();
    let mut scratch = [0u8; 1024];
    let head_end = loop {
        let read = socket.read(&mut scratch).await.expect("read headers");
        assert!(read > 0, "connection closed before headers completed");
        buffer.extend_from_slice(&scratch[..read]);
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end..].to_vec();
    while body.len() < content_length {
        let read = socket.read(&mut scratch).await.expect("read body");
        if read == 0 {
            break;
        }
        body.extend_from_slice(&scratch[..read]);
    }
    RecordedRequest {
        method,
        path,
        headers,
        body,
    }
}

async fn write_reply(socket: &mut TcpStream, reply: Reply) {
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nConnection: close\r\n",
        reply.status, reply.reason, reply.content_type
    );
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if reply.chunked {
        head.push_str("Transfer-Encoding: chunked\r\n\r\n");
    } else {
        let length: usize = reply.pieces.iter().map(Vec::len).sum();
        head.push_str(&format!("Content-Length: {length}\r\n\r\n"));
    }
    if socket.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    for piece in &reply.pieces {
        if reply.chunked {
            let prefix = format!("{:x}\r\n", piece.len());
            if socket.write_all(prefix.as_bytes()).await.is_err() {
                return;
            }
        }
        if socket.write_all(piece).await.is_err() {
            return;
        }
        if reply.chunked && socket.write_all(b"\r\n").await.is_err() {
            return;
        }
        let _ = socket.flush().await;
        if !reply.piece_delay.is_zero() {
            tokio::time::sleep(reply.piece_delay).await;
        }
    }
    if reply.chunked {
        let _ = socket.write_all(b"0\r\n\r\n").await;
    }
    let _ = socket.flush().await;
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// -----------------------------------------------------------------------
// Transport fixtures
// -----------------------------------------------------------------------

fn settings(
    url: &str,
    headers: BTreeMap<String, String>,
    timeout: Option<Duration>,
) -> ServerSettings {
    ServerSettings {
        name: "test-server".to_string(),
        transport: TransportKind::Http,
        enabled: true,
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: None,
        url: Some(url.to_string()),
        headers,
        request_timeout: timeout,
        trust: TrustLevel::Ask,
        side_effects: SideEffects::Unknown,
        tool_trust: BTreeMap::new(),
        max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
    }
}

fn transport(
    url: &str,
    headers: BTreeMap<String, String>,
    timeout: Option<Duration>,
) -> (
    Arc<dyn McpTransport>,
    mpsc::UnboundedReceiver<TransportEvent>,
) {
    let (events, receiver) = mpsc::unbounded_channel();
    let transport = create_http_transport(&settings(url, headers, timeout), events)
        .expect("transport is created");
    (transport, receiver)
}

fn test_transport(
    server: &FakeServer,
) -> (
    Arc<dyn McpTransport>,
    mpsc::UnboundedReceiver<TransportEvent>,
) {
    transport(&server.url, BTreeMap::new(), Some(Duration::from_secs(5)))
}

// -----------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------

#[tokio::test]
async fn json_response_completes_the_request() {
    let mut server = FakeServer::start(vec![handler(|request| {
        json_response(request, json!({ "tools": [] })).header("Mcp-Session-Id", "sess-1")
    })])
    .await;
    let (transport, mut events) = test_transport(&server);

    let result = transport
        .request("tools/list", None, None)
        .await
        .expect("JSON response resolves the request");
    assert_eq!(result, json!({ "tools": [] }));

    let request = server.next_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/mcp");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(
        request.header("accept"),
        Some("application/json, text/event-stream")
    );
    assert!(!request.has_header("mcp-session-id"));
    assert!(!request.has_header("mcp-protocol-version"));
    assert_eq!(request.json_body()["jsonrpc"], json!("2.0"));
    assert_eq!(request.json_body()["method"], json!("tools/list"));
    assert_eq!(request.json_body()["params"], json!({}));
    assert!(events.try_recv().is_err(), "no spurious transport events");

    transport.close().await;
}

#[tokio::test]
async fn session_id_and_protocol_version_are_echoed() {
    let mut server = FakeServer::start(vec![
        handler(|request| {
            json_response(request, json!({ "protocolVersion": "2025-11-25" }))
                .header("Mcp-Session-Id", "sess-42")
        }),
        handler(|request| json_response(request, json!({ "tools": [] }))),
    ])
    .await;
    // A configured protocol version header must never reach the wire: the
    // transport owns that header.
    let mut configured = BTreeMap::new();
    configured.insert("MCP-Protocol-Version".to_string(), "1999-01-01".to_string());
    configured.insert("X-Api-Key".to_string(), "secret".to_string());
    let (transport, _events) = transport(&server.url, configured, Some(Duration::from_secs(5)));

    transport
        .request(
            "initialize",
            Some(json!({ "protocolVersion": "2025-11-25" })),
            None,
        )
        .await
        .expect("initialize succeeds");
    transport.set_protocol_version("2025-11-25".to_string());
    transport
        .request("tools/list", None, None)
        .await
        .expect("second request succeeds");

    let first = server.next_request().await;
    assert!(!first.has_header("mcp-session-id"));
    assert_eq!(first.header("mcp-protocol-version"), None);
    assert_eq!(first.header("x-api-key"), Some("secret"));

    let second = server.next_request().await;
    assert_eq!(second.header("mcp-session-id"), Some("sess-42"));
    assert_eq!(second.header("mcp-protocol-version"), Some("2025-11-25"));

    transport.close().await;
}

#[tokio::test]
async fn sse_response_is_decoded_across_chunks() {
    let mut server = FakeServer::start(vec![handler(|request| {
            let id = request.json_body()["id"].to_string();
            Reply::sse(vec![
                // A server-initiated notification rides the same stream.
                "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n"
                    .to_string(),
                // The answering frame is split mid-line and mid-JSON.
                "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":".to_string(),
                id,
                ",\"result\":{\"ok\":true}}\n\n".to_string(),
            ])
        })])
        .await;
    let (transport, mut events) = test_transport(&server);

    let result = transport
        .request("tools/call", Some(json!({ "name": "echo" })), None)
        .await
        .expect("SSE response resolves the request");
    assert_eq!(result, json!({ "ok": true }));

    match events.recv().await.expect("notification forwarded") {
        TransportEvent::Notification { method, params } => {
            assert_eq!(method, "notifications/progress");
            assert_eq!(params, json!({ "progress": 1 }));
        }
        other => panic!("unexpected transport event: {other:?}"),
    }
    let request = server.next_request().await;
    assert_eq!(request.json_body()["method"], json!("tools/call"));

    transport.close().await;
}

#[tokio::test]
async fn an_oversized_sse_line_fails_the_request_before_its_response() {
    // The same chunk carries an over-long line *and* the answering frame:
    // the cap must fail the request instead of returning that answer.
    let server = FakeServer::start(vec![handler(|request| {
            let id = request.json_body()["id"].to_string();
            Reply::new(200, "OK", "text/event-stream", vec![format!(
                "data: {}\n\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"ok\":true}}}}\n\n",
                "x".repeat(crate::sse::MAX_SSE_LINE_BYTES + 1)
            )])
        })])
        .await;
    let (transport, _events) = test_transport(&server);

    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("an over-long SSE line must fail the request");
    assert_eq!(error.failure, McpFailureClass::MalformedResponse);
    assert_eq!(error.stage, McpFailureStage::Receive);
    assert!(
        error.message.contains("SSE line exceeded"),
        "unexpected message: {}",
        error.message
    );
    let _ = server;
}

#[tokio::test]
async fn sse_stream_without_matching_response_is_malformed() {
    let server = FakeServer::start(vec![handler(|_| {
        Reply::sse(vec![
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/ping\",\"params\":{}}\n\n"
                .to_string(),
        ])
    })])
    .await;
    let (transport, _events) = test_transport(&server);

    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("a stream that ends without the response must fail");
    assert_eq!(error.failure, McpFailureClass::MalformedResponse);
    assert_eq!(error.stage, McpFailureStage::Receive);
    assert!(!error.retryable);
    assert!(
        error
            .message
            .contains("No response received for request ID 1"),
        "unexpected message: {}",
        error.message
    );
}

#[tokio::test]
async fn non_success_status_becomes_http_status_error() {
    let server = FakeServer::start(vec![handler(|_| {
        Reply::plain(500, "Internal Server Error", "boom")
    })])
    .await;
    let (transport, _events) = test_transport(&server);
    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("500 is an error");
    assert_eq!(error.failure, McpFailureClass::HttpStatus);
    assert_eq!(error.stage, McpFailureStage::Receive);
    assert!(!error.retryable, "500 is not retryable");
    assert!(
        error.message.contains("HTTP 500: boom"),
        "{}",
        error.message
    );

    let retryable_server = FakeServer::start(vec![handler(|_| {
        Reply::plain(503, "Service Unavailable", "later")
    })])
    .await;
    let (retryable_transport, _events) = test_transport(&retryable_server);
    let error = retryable_transport
        .request("tools/list", None, None)
        .await
        .expect_err("503 is an error");
    assert_eq!(error.failure, McpFailureClass::HttpStatus);
    assert!(error.retryable, "503 is retryable");
    assert!(
        error.message.contains("HTTP 503: later"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn refused_connection_is_a_connect_error() {
    // Bind a port, then release it: nothing listens there any more.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);

    let (transport, _events) = transport(
        &format!("http://{addr}/mcp"),
        BTreeMap::new(),
        Some(Duration::from_secs(5)),
    );
    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("nothing is listening");
    assert_eq!(error.failure, McpFailureClass::Connect);
    assert_eq!(error.stage, McpFailureStage::Connect);
    assert!(error.retryable);
}

#[tokio::test]
async fn close_sends_delete_with_the_session_id() {
    let mut server = FakeServer::start(vec![
        handler(|request| {
            json_response(request, json!({ "protocolVersion": "2025-11-25" }))
                .header("Mcp-Session-Id", "sess-9")
        }),
        handler(|_| Reply::plain(200, "OK", "")),
    ])
    .await;
    let (transport, mut events) = test_transport(&server);

    transport
        .request("initialize", None, None)
        .await
        .expect("initialize succeeds");
    assert!(transport.is_connected());
    let _ = server.next_request().await;

    transport.close().await;
    assert!(!transport.is_connected());

    let delete = server.next_request().await;
    assert_eq!(delete.method, "DELETE");
    assert_eq!(delete.path, "/mcp");
    assert_eq!(delete.header("mcp-session-id"), Some("sess-9"));
    assert!(delete.body.is_empty());

    match events.recv().await.expect("closure announced") {
        TransportEvent::Closed { error } => assert!(error.is_none()),
        other => panic!("unexpected transport event: {other:?}"),
    }
    // Closing twice announces nothing more and sends nothing more.
    transport.close().await;
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn notify_posts_without_id_and_accepts_202() {
    let mut server = FakeServer::start(vec![handler(|_| Reply::plain(202, "Accepted", ""))]).await;
    let (transport, _events) = test_transport(&server);

    transport
        .notify("notifications/initialized", None)
        .await
        .expect("202 Accepted is success for notifications");

    let request = server.next_request().await;
    assert_eq!(request.method, "POST");
    let body = request.json_body();
    assert_eq!(body["jsonrpc"], json!("2.0"));
    assert_eq!(body["method"], json!("notifications/initialized"));
    assert!(
        body.get("id").is_none(),
        "notifications carry no id: {body}"
    );

    transport.close().await;
}

#[tokio::test]
async fn respond_posts_the_answer_frame() {
    let mut server = FakeServer::start(vec![handler(|_| Reply::plain(202, "Accepted", ""))]).await;
    let (transport, _events) = test_transport(&server);

    transport
        .respond(JsonRpcId::Number(7), Ok(json!({ "roots": [] })))
        .await
        .expect("the answer is accepted");

    let body = server.next_request().await.json_body();
    assert_eq!(body["id"], json!(7));
    assert_eq!(body["result"], json!({ "roots": [] }));
    assert!(body.get("method").is_none());

    transport.close().await;
}

#[tokio::test]
async fn request_deadline_is_enforced() {
    let server = FakeServer::start(vec![handler(|request| {
        json_response(request, json!({})).after(Duration::from_millis(500))
    })])
    .await;
    let (transport, _events) = transport(
        &server.url,
        BTreeMap::new(),
        Some(Duration::from_millis(50)),
    );

    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("a silent server must hit the deadline");
    assert_eq!(error.failure, McpFailureClass::Timeout);
    assert!(!error.retryable);
    assert!(
        error.message.contains("request timeout"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn cancellation_interrupts_an_in_flight_request() {
    let server = FakeServer::start(vec![handler(|request| {
        json_response(request, json!({})).after(Duration::from_secs(30))
    })])
    .await;
    let (transport, _events) = transport(&server.url, BTreeMap::new(), None);

    let token = Arc::new(aish_llm::CancellationToken::new());
    let listener = CancelListener::new(Arc::clone(&token));
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
    });

    let error = transport
        .request("tools/list", None, Some(listener))
        .await
        .expect_err("cancellation must abort the request");
    assert_eq!(error.failure, McpFailureClass::Cancelled);
    assert!(!error.retryable);
    canceller.await.expect("canceller ran");
}

#[tokio::test]
async fn requests_after_close_report_closed() {
    let (transport, _events) = transport(
        "http://127.0.0.1:1/mcp",
        BTreeMap::new(),
        Some(Duration::from_millis(100)),
    );
    transport.close().await;

    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("a closed transport refuses work");
    assert_eq!(error.failure, McpFailureClass::Closed);
    assert_eq!(error.stage, McpFailureStage::Send);
}

#[test]
fn endpoint_label_is_redacted() {
    let (events, _receiver) = mpsc::unbounded_channel();
    let transport = create_http_transport(
        &settings(
            "https://user:pass@example.com/mcp?access_token=abc",
            BTreeMap::new(),
            None,
        ),
        events,
    )
    .expect("transport is created");
    assert_eq!(transport.kind(), TransportKind::Http);
    let label = transport.endpoint_label();
    assert!(!label.contains("pass"), "credentials leaked: {label}");
    assert!(!label.contains("abc"), "credentials leaked: {label}");
}

/// Wait until `check` produces a value.
async fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the fixture"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn an_oversized_body_fails_the_request() {
    // A well-formed answer whose body is one byte past the cap.
    let body = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"blob\":\"{}\"}}}}",
        "x".repeat(MAX_RESPONSE_BYTES)
    );
    let server = FakeServer::start(vec![handler(move |_| Reply::json(body.clone()))]).await;
    let (transport, _events) = test_transport(&server);

    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("a body past the cap must fail the request");
    assert_eq!(error.failure, McpFailureClass::MalformedResponse);
    assert_eq!(error.stage, McpFailureStage::Receive);
    assert!(!error.retryable);
    assert!(
        error.message.contains("cap"),
        "unexpected message: {}",
        error.message
    );
    // The body was too big, not the server dead.
    assert!(transport.is_connected());

    transport.close().await;
}

#[tokio::test]
async fn a_cross_origin_redirect_is_refused() {
    // The other origin the redirect points at: had the client followed it,
    // the connection would show up in this listener's backlog.
    let other = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let other_port = other.local_addr().expect("addr").port();
    let target = format!("http://127.0.0.1:{other_port}/mcp");
    let server = FakeServer::start(vec![handler(move |_| {
        Reply::plain(307, "Temporary Redirect", "").header("Location", &target)
    })])
    .await;
    let (transport, _events) = test_transport(&server);

    let error = transport
        .request(
            "tools/call",
            Some(json!({ "name": "write", "arguments": {} })),
            None,
        )
        .await
        .expect_err("a cross-origin redirect must not be followed");
    assert_eq!(error.failure, McpFailureClass::HttpStatus);
    assert!(
        error.message.contains("307"),
        "unexpected message: {}",
        error.message
    );

    // Neither the JSON-RPC body nor any configured header reached the
    // redirect target.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), other.accept())
            .await
            .is_err(),
        "the redirect target must never be contacted"
    );

    transport.close().await;
}

#[tokio::test]
async fn a_same_origin_redirect_is_followed() {
    let port = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let redirect_port = Arc::clone(&port);
    let mut server = FakeServer::start(vec![
        handler(move |_| {
            let location = format!(
                "http://127.0.0.1:{}/moved",
                redirect_port.load(std::sync::atomic::Ordering::SeqCst)
            );
            Reply::plain(307, "Temporary Redirect", "").header("Location", &location)
        }),
        handler(|request| json_response(request, json!({ "ok": true }))),
    ])
    .await;
    port.store(
        reqwest::Url::parse(&server.url)
            .expect("the fake URL is valid")
            .port()
            .expect("the fake URL has a port"),
        std::sync::atomic::Ordering::SeqCst,
    );
    let (transport, _events) = test_transport(&server);

    let result = transport
        .request("tools/list", Some(json!({ "page": 2 })), None)
        .await
        .expect("a same-origin redirect is followed");
    assert_eq!(result, json!({ "ok": true }));

    let first = server.next_request().await;
    assert_eq!(first.path, "/mcp");
    let second = server.next_request().await;
    assert_eq!(second.path, "/moved");
    assert_eq!(
        second.json_body()["params"],
        json!({ "page": 2 }),
        "the redirected request must carry the body"
    );

    transport.close().await;
}

#[tokio::test]
async fn giving_up_notifies_the_server() {
    // The first POST is held past the client deadline; the second is the
    // cancellation notice the client sends once it gives up.
    let mut server = FakeServer::start(vec![
        handler(|request| json_response(request, json!({})).after(Duration::from_millis(200))),
        handler(|_| Reply::plain(202, "Accepted", "")),
    ])
    .await;
    let (transport, _events) = transport(
        &server.url,
        BTreeMap::new(),
        Some(Duration::from_millis(50)),
    );

    let error = transport
        .request("tools/list", None, None)
        .await
        .expect_err("a silent server must hit the deadline");
    assert_eq!(error.failure, McpFailureClass::Timeout);

    let abandoned = server.next_request().await;
    assert_eq!(abandoned.json_body()["method"], json!("tools/list"));
    let notice = server.next_request().await;
    let body = notice.json_body();
    assert_eq!(body["method"], json!("notifications/cancelled"));
    assert_eq!(body["params"]["requestId"], json!(1));
    assert!(
        body.get("id").is_none(),
        "notifications carry no id: {body}"
    );
    assert!(
        body["params"]["reason"].is_string(),
        "the notice must carry a reason: {body}"
    );

    transport.close().await;
}

#[tokio::test]
async fn a_lost_http_server_is_marked_failed() {
    // initialize, the `notifications/initialized` POST, then `tools/list`.
    let server = FakeServer::start(vec![
        handler(|request| {
            json_response(
                request,
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "serverInfo": { "name": "fake", "version": "1.0.0" },
                }),
            )
        }),
        handler(|_| Reply::plain(202, "Accepted", "")),
        handler(|request| json_response(request, json!({ "tools": [{ "name": "echo" }] }))),
    ])
    .await;
    let manager = crate::manager::McpManager::new(crate::config::McpSettings {
        enabled: true,
        request_timeout: Some(Duration::from_secs(5)),
        max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        servers: vec![settings(
            &server.url,
            BTreeMap::new(),
            Some(Duration::from_secs(5)),
        )],
    });
    manager.start(&tokio::runtime::Handle::current());
    wait_for(|| {
        matches!(
            manager.snapshots()[0].status,
            crate::types::ServerStatus::Connected { .. }
        )
        .then_some(())
    })
    .await;

    // The server goes away without telling the client: an HTTP transport has
    // no read loop, so only a call can discover it.
    drop(server);

    let error = manager
        .call("test-server", "echo", &json!({ "text": "hi" }), None)
        .await
        .expect_err("a call to a dead server must fail");
    assert!(error.is_connection_loss(), "unexpected error: {error:?}");

    // The status must stop claiming `Connected`.
    wait_for(|| {
        matches!(
            manager.snapshots()[0].status,
            crate::types::ServerStatus::Failed { .. }
        )
        .then_some(())
    })
    .await;

    // The driver now owns the teardown, so shutting down stays prompt.
    manager.shutdown().await;
}
