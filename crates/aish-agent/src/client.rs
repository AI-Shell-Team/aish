use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::protocol::{
    parse_event_notification, AgentEventKind, ApprovalDecision, ApprovalReplyParams,
    ApprovalReplyResult, InitializeParams, InitializeResult, RpcError, RpcMessage,
    SessionCreateParams, SessionDeleteExternalParams, SessionEventNotification, SessionInfo,
    SessionInterruptParams, SessionInterruptResult, SessionListResult, SessionPromptParams,
    SessionPromptResult, SessionPublishEventParams, SessionRegisterParams, SessionResumeParams,
    SessionResumeResult, ERR_INTERNAL,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

pub struct AgentClient {
    next_id: AtomicU64,
    writer: Mutex<OwnedWriteHalf>,
    pending: Arc<StdMutex<HashMap<String, oneshot::Sender<RpcMessage>>>>,
    closed: Arc<AtomicBool>,
    notifications: mpsc::UnboundedReceiver<RpcMessage>,
    reader_task: tokio::task::JoinHandle<()>,
}

impl Drop for AgentClient {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

/// Removes a waiter on every exit path, including timeout and caller
/// cancellation of the request future.
struct PendingCleanup {
    pending: Arc<StdMutex<HashMap<String, oneshot::Sender<RpcMessage>>>>,
    id: String,
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

impl AgentClient {
    pub async fn connect(socket_path: &Path) -> Result<Self, RpcError> {
        let stream = UnixStream::connect(socket_path).await.map_err(|e| {
            RpcError::new(
                ERR_INTERNAL,
                format!("connect {}: {e}", socket_path.display()),
            )
        })?;
        let (reader, writer) = stream.into_split();
        let pending: Arc<StdMutex<HashMap<String, oneshot::Sender<RpcMessage>>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (notif_tx, notifications) = mpsc::unbounded_channel();
        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(message) = serde_json::from_str::<RpcMessage>(line) else {
                    continue;
                };
                if let Some(id) = message.id.clone() {
                    let waiter = reader_pending
                        .lock()
                        .ok()
                        .and_then(|mut pending| pending.remove(&id));
                    if let Some(tx) = waiter {
                        let _ = tx.send(message);
                    }
                } else if message.method.is_some() {
                    let _ = notif_tx.send(message);
                }
            }
            reader_closed.store(true, Ordering::SeqCst);
            if let Ok(mut pending) = reader_pending.lock() {
                pending.clear();
            }
        });
        Ok(Self {
            next_id: AtomicU64::new(1),
            writer: Mutex::new(writer),
            pending,
            closed,
            notifications,
            reader_task,
        })
    }

    /// Connect and perform the mandatory initialize handshake in one step.
    pub async fn connect_initialized(
        socket_path: &Path,
        client_name: &str,
        client_version: &str,
    ) -> Result<Self, RpcError> {
        let client = Self::connect(socket_path).await?;
        client.initialize(client_name, client_version).await?;
        Ok(client)
    }

    pub async fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<T, RpcError> {
        let value = self.request_value(method, params).await?;
        serde_json::from_value(value)
            .map_err(|e| RpcError::new(ERR_INTERNAL, format!("decode {method} result: {e}")))
    }

    async fn request_value(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<serde_json::Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let params = serde_json::to_value(params)
            .map_err(|e| RpcError::new(ERR_INTERNAL, format!("encode params: {e}")))?;
        let message = RpcMessage::request(id.clone(), method.to_string(), params);
        let mut line = serde_json::to_string(&message)
            .map_err(|e| RpcError::new(ERR_INTERNAL, format!("encode request: {e}")))?;
        line.push('\n');
        let (tx, rx) = oneshot::channel();
        if self.closed.load(Ordering::SeqCst) {
            return Err(RpcError::new(ERR_INTERNAL, "connection closed"));
        }
        {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| RpcError::new(ERR_INTERNAL, "pending map poisoned"))?;
            if self.closed.load(Ordering::SeqCst) {
                return Err(RpcError::new(ERR_INTERNAL, "connection closed"));
            }
            pending.insert(id.clone(), tx);
        }
        let _cleanup = PendingCleanup {
            pending: Arc::clone(&self.pending),
            id: id.clone(),
        };
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let write = async {
            let mut writer = self.writer.lock().await;
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await?;
            Ok::<(), std::io::Error>(())
        };
        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), write).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.closed.store(true, Ordering::SeqCst);
                return Err(RpcError::new(
                    ERR_INTERNAL,
                    format!("write request: {error}"),
                ));
            }
            Err(_) => {
                self.closed.store(true, Ordering::SeqCst);
                return Err(RpcError::timeout(format!("{method} write timed out")));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let response = tokio::time::timeout(remaining, rx)
            .await
            .map_err(|_| RpcError::timeout(format!("{method} timed out")))?;
        let response = response.map_err(|_| RpcError::new(ERR_INTERNAL, "connection closed"))?;
        if let Some(error) = response.error {
            return Err(error);
        }
        response
            .result
            .ok_or_else(|| RpcError::new(ERR_INTERNAL, "response missing result"))
    }

    pub async fn initialize(
        &self,
        client_name: &str,
        client_version: &str,
    ) -> Result<InitializeResult, RpcError> {
        self.request(
            "initialize",
            InitializeParams {
                client_name: client_name.to_string(),
                client_version: client_version.to_string(),
                experimental: false,
            },
        )
        .await
    }

    pub async fn create_session(&self, cwd: &str) -> Result<SessionInfo, RpcError> {
        self.request(
            "session/create",
            SessionCreateParams {
                cwd: cwd.to_string(),
                model: None,
            },
        )
        .await
    }

    pub async fn register_external_session(
        &self,
        session_id: Option<&str>,
        cwd: &str,
        model: &str,
        api_base: Option<&str>,
    ) -> Result<SessionInfo, RpcError> {
        self.request(
            "session/register",
            SessionRegisterParams {
                session_id: session_id.map(str::to_string),
                cwd: cwd.to_string(),
                model: model.to_string(),
                api_base: api_base.map(str::to_string),
            },
        )
        .await
    }

    pub async fn publish_event(
        &self,
        session_id: &str,
        kind: AgentEventKind,
        data: serde_json::Value,
    ) -> Result<crate::protocol::AgentEvent, RpcError> {
        self.request(
            "session/publish_event",
            SessionPublishEventParams {
                session_id: session_id.to_string(),
                kind,
                data,
            },
        )
        .await
    }

    pub async fn delete_external_session(&self, session_id: &str) -> Result<bool, RpcError> {
        self.request(
            "session/delete_external",
            SessionDeleteExternalParams {
                session_id: session_id.to_string(),
            },
        )
        .await
    }

    pub async fn list_sessions(&self) -> Result<SessionListResult, RpcError> {
        self.request("session/list", serde_json::json!({})).await
    }

    pub async fn resume_session(
        &self,
        session_id: &str,
        after_seq: Option<i64>,
    ) -> Result<SessionResumeResult, RpcError> {
        self.request(
            "session/resume",
            SessionResumeParams {
                session_id: session_id.to_string(),
                after_seq,
            },
        )
        .await
    }

    pub async fn prompt(
        &self,
        session_id: &str,
        input_id: &str,
        text: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<SessionPromptResult, RpcError> {
        self.request(
            "session/prompt",
            SessionPromptParams {
                session_id: session_id.to_string(),
                input_id: input_id.to_string(),
                text: text.to_string(),
                expected_turn_id: expected_turn_id.map(str::to_string),
            },
        )
        .await
    }

    pub async fn interrupt(
        &self,
        session_id: &str,
        turn_id: &str,
    ) -> Result<SessionInterruptResult, RpcError> {
        self.request(
            "session/interrupt",
            SessionInterruptParams {
                session_id: session_id.to_string(),
                turn_id: turn_id.to_string(),
            },
        )
        .await
    }

    pub async fn approval_reply(
        &self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<ApprovalReplyResult, RpcError> {
        self.request(
            "approval/reply",
            ApprovalReplyParams {
                session_id: session_id.to_string(),
                request_id: request_id.to_string(),
                decision,
            },
        )
        .await
    }

    pub async fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<SessionEventNotification>, RpcError> {
        loop {
            let message = tokio::time::timeout(timeout, self.notifications.recv())
                .await
                .map_err(|_| RpcError::timeout("timed out waiting for event"))?;
            let Some(message) = message else {
                return Ok(None);
            };
            if let Some(event) = parse_event_notification(&message) {
                return Ok(Some(event));
            }
        }
    }

    /// Receive the next server notification without filtering by kind.
    pub async fn next_notification(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<RpcMessage>, RpcError> {
        match tokio::time::timeout(timeout, self.notifications.recv()).await {
            Ok(Some(message)) => Ok(Some(message)),
            Ok(None) => Ok(None),
            Err(_) => Err(RpcError::timeout("timed out waiting for event")),
        }
    }
}

pub fn configured_socket_path() -> Result<PathBuf, RpcError> {
    crate::daemon::default_socket_path().map_err(|e| RpcError::new(ERR_INTERNAL, e))
}
