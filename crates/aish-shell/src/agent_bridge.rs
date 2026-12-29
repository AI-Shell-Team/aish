//! Shared-state bridge between an interactive shell session and the global
//! agent daemon.
//!
//! The shell still owns execution for its live session so the terminal
//! experience is unchanged. The bridge mirrors events to the daemon and also
//! receives daemon-forwarded owner commands (prompts, approvals, interrupts)
//! from other clients. Failures are silent and non-blocking on the shell thread.

use std::collections::{HashMap, VecDeque};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use aish_core::LlmEvent;
use serde_json::{json, Value};
use uuid::Uuid;

use aish_agent::{
    approval_request_payload, parse_owner_notification, AgentClient, AgentEventKind,
    ApprovalDecision, MappedLlmEvent, OwnerNotification,
};

const BRIDGE_QUEUE_CAPACITY: usize = 1024;

pub fn enabled_from_env() -> bool {
    std::env::var("AISH_AGENT_ENABLED").as_deref() == Ok("1")
}

pub fn socket_from_env() -> Option<PathBuf> {
    std::env::var("AISH_AGENT_SOCKET")
        .map(PathBuf::from)
        .ok()
        .or_else(|| aish_agent::default_socket_path().ok())
}

#[derive(Clone)]
struct Registration {
    session_id: String,
    cwd: String,
    model: String,
    api_base: String,
}

#[derive(Debug, Clone)]
struct PendingPrompt {
    session_id: String,
    turn_id: String,
    input_id: String,
    text: String,
}

enum TurnFinish<'a> {
    Success(&'a str),
    Failed { error: &'a str, cancelled: bool },
}

struct AdoptedTurn {
    session_id: String,
    turn_id: String,
}

struct BridgeShared {
    prompt_idle: AtomicBool,
    /// True while the bridge worker holds a live agent-daemon connection.
    connected: AtomicBool,
    pending_prompts: parking_lot::Mutex<VecDeque<PendingPrompt>>,
    adopted_next: parking_lot::Mutex<Option<AdoptedTurn>>,
    current_approval_request: parking_lot::Mutex<Option<String>>,
    /// A remote decision paired with the request id it answers. The id is part
    /// of the value so a delayed answer for a superseded request can never
    /// authorize the current one.
    external_approval: parking_lot::Mutex<Option<(String, ApprovalDecision)>>,
}

impl BridgeShared {
    fn take_external_approval(&self, request_id: &str) -> Option<ApprovalDecision> {
        let mut slot = self.external_approval.lock();
        match slot.as_ref() {
            Some((id, _)) if id == request_id => slot.take().map(|(_, decision)| decision),
            Some(_) => {
                // Stale decision for another request: drop it.
                slot.take();
                None
            }
            None => None,
        }
    }
}

enum BridgeCommand {
    Delete {
        session_id: String,
        ack: Option<SyncSender<()>>,
    },
    AssistantDelta {
        session_id: String,
        turn_id: String,
        delta: String,
        accumulated: String,
    },
    Publish {
        session_id: String,
        kind: AgentEventKind,
        data: Value,
    },
}

pub struct AgentBridge {
    current_session_id: Arc<parking_lot::Mutex<String>>,
    current_turn_id: Arc<parking_lot::Mutex<Option<String>>>,
    pending_registration: Arc<parking_lot::Mutex<Option<Registration>>>,
    shared: Arc<BridgeShared>,
    tx: SyncSender<BridgeCommand>,
}

impl AgentBridge {
    /// Non-blocking best-effort admission: when the daemon lags behind, drop
    /// the command rather than stalling the shell thread. Streaming deltas
    /// carry accumulated text, so later deltas still show the latest state.
    fn enqueue(&self, command: BridgeCommand) {
        let _ = self.tx.try_send(command);
    }

    /// Create the bridge when the CLI opted this shell into agent mirroring.
    /// Without `AISH_AGENT_ENABLED=1` (tests, embedded uses, one-off tool
    /// invocations) construction is skipped and behavior is byte-for-byte the
    /// old shell.
    pub fn from_env() -> Option<std::sync::Arc<Self>> {
        if !enabled_from_env() {
            return None;
        }
        let socket = socket_from_env()?;
        Some(Self::start(socket))
    }

    fn start(socket: PathBuf) -> std::sync::Arc<Self> {
        let (tx, rx) = mpsc::sync_channel(BRIDGE_QUEUE_CAPACITY);
        let pending_registration = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let current_session_id = Arc::new(parking_lot::Mutex::new(String::new()));
        let current_turn_id = Arc::new(parking_lot::Mutex::new(None));
        let shared = Arc::new(BridgeShared {
            prompt_idle: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            pending_prompts: parking_lot::Mutex::new(VecDeque::new()),
            adopted_next: parking_lot::Mutex::new(None),
            current_approval_request: parking_lot::Mutex::new(None),
            external_approval: parking_lot::Mutex::new(None),
        });
        let bridge = std::sync::Arc::new(Self {
            current_session_id: Arc::clone(&current_session_id),
            current_turn_id: Arc::clone(&current_turn_id),
            pending_registration: Arc::clone(&pending_registration),
            shared: Arc::clone(&shared),
            tx,
        });
        let _ = thread::Builder::new()
            .name("aish-agent-bridge".to_string())
            .spawn(move || {
                worker_loop(
                    socket,
                    rx,
                    pending_registration,
                    current_session_id,
                    current_turn_id,
                    shared,
                )
            });
        bridge
    }

    /// Tell the bridge whether the main REPL is currently blocked reading input.
    pub fn set_prompt_idle(&self, idle: bool) {
        self.shared.prompt_idle.store(idle, Ordering::SeqCst);
    }

    /// Consume an approval decision resolved by another connected client for
    /// this exact request. A decision for another request is discarded.
    pub fn take_external_approval_decision(&self, request_id: &str) -> Option<ApprovalDecision> {
        self.shared.take_external_approval(request_id)
    }

    /// Whether the bridge currently has a live daemon connection.
    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::SeqCst)
    }

    /// Whether a remote client can currently answer an approval request for
    /// this shell session.
    pub fn can_receive_approvals(&self) -> bool {
        self.is_connected() && !self.current_session_id.lock().is_empty()
    }

    pub fn set_session(&self, session_id: &str, cwd: &str, model: &str, api_base: &str) {
        *self.current_session_id.lock() = session_id.to_string();
        *self.current_turn_id.lock() = None;
        *self.shared.adopted_next.lock() = None;
        self.shared.pending_prompts.lock().clear();
        // Registration is kept outside the droppable event queue so a full
        // queue can never strand the bridge on a stale session id.
        *self.pending_registration.lock() = Some(Registration {
            session_id: session_id.to_string(),
            cwd: cwd.to_string(),
            model: model.to_string(),
            api_base: api_base.to_string(),
        });
    }

    /// Remove a transient external session (for example the empty session
    /// created just before a standalone `/resume` switches to its target).
    pub fn delete_session(&self, session_id: &str) {
        self.enqueue(BridgeCommand::Delete {
            session_id: session_id.to_string(),
            ack: None,
        });
    }

    /// Remove a transient external session and wait a bounded time for the
    /// worker to finish the daemon call before the caller exits.
    pub fn delete_session_and_wait(&self, session_id: &str, timeout: Duration) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .try_send(BridgeCommand::Delete {
                session_id: session_id.to_string(),
                ack: Some(tx),
            })
            .is_ok()
        {
            let _ = rx.recv_timeout(timeout);
        }
    }

    pub fn request_approval(&self, ctx: &aish_llm::PreflightSecurityContext) -> String {
        let request_id = Uuid::new_v4().to_string();
        *self.shared.external_approval.lock() = None;
        let session_id = self.current_session_id.lock().clone();
        if session_id.is_empty() {
            return request_id;
        }
        *self.shared.current_approval_request.lock() = Some(request_id.clone());
        let turn_id = self.current_turn_id.lock().clone();
        let cwd = std::env::current_dir().ok();
        let payload = approval_request_payload(ctx, cwd.as_deref());
        let mut data = json!({
            "request_id": request_id,
            "kind": "tool",
            "payload": payload,
        });
        if let Some(turn_id) = turn_id {
            data["turn_id"] = json!(turn_id);
        }
        self.enqueue(BridgeCommand::Publish {
            session_id,
            kind: AgentEventKind::ApprovalRequested,
            data,
        });
        request_id
    }

    pub fn resolve_approval(&self, request_id: &str, decision: ApprovalDecision) {
        {
            let mut current = self.shared.current_approval_request.lock();
            if current.as_deref() == Some(request_id) {
                *current = None;
            }
        }
        let session_id = self.current_session_id.lock().clone();
        if session_id.is_empty() {
            return;
        }
        let mut data = json!({"request_id": request_id, "decision": decision.as_str()});
        if let Some(turn_id) = self.current_turn_id.lock().clone() {
            data["turn_id"] = json!(turn_id);
        }
        self.enqueue(BridgeCommand::Publish {
            session_id,
            kind: AgentEventKind::ApprovalResolved,
            data,
        });
    }

    pub fn begin_turn(&self, text: &str) -> String {
        let session_id = self.current_session_id.lock().clone();
        if let Some(adopted) = self.shared.adopted_next.lock().take() {
            if !session_id.is_empty() && adopted.session_id == session_id {
                *self.current_turn_id.lock() = Some(adopted.turn_id.clone());
                return adopted.turn_id;
            }
        }
        let turn_id = Uuid::new_v4().to_string();
        *self.current_turn_id.lock() = Some(turn_id.clone());
        if !session_id.is_empty() {
            self.enqueue(BridgeCommand::Publish {
                session_id: session_id.clone(),
                kind: AgentEventKind::UserMessage,
                data: json!({"text": text, "turn_id": turn_id}),
            });
            self.enqueue(BridgeCommand::Publish {
                session_id,
                kind: AgentEventKind::TurnStarted,
                data: json!({"turn_id": turn_id}),
            });
        }
        turn_id
    }

    pub fn finish_turn_success(&self, turn_id: &str, text: &str) {
        self.finish_turn(turn_id, TurnFinish::Success(text));
    }

    pub fn finish_turn_failed(&self, turn_id: &str, error: &str, cancelled: bool) {
        self.finish_turn(turn_id, TurnFinish::Failed { error, cancelled });
    }

    fn finish_turn(&self, turn_id: &str, finish: TurnFinish<'_>) {
        let mut current = self.current_turn_id.lock();
        if current.as_deref() == Some(turn_id) {
            *current = None;
        }
        drop(current);
        let session_id = self.current_session_id.lock().clone();
        if session_id.is_empty() {
            return;
        }
        let send = |kind: AgentEventKind, data: Value| {
            self.enqueue(BridgeCommand::Publish {
                session_id: session_id.clone(),
                kind,
                data,
            });
        };
        match finish {
            TurnFinish::Success(text) => {
                send(
                    AgentEventKind::AssistantMessage,
                    json!({"turn_id": turn_id, "text": text}),
                );
                send(AgentEventKind::TurnCompleted, json!({"turn_id": turn_id}));
            }
            TurnFinish::Failed {
                error,
                cancelled: true,
            } => {
                send(
                    AgentEventKind::TurnCancelled,
                    json!({"turn_id": turn_id, "error": error}),
                );
            }
            TurnFinish::Failed {
                error,
                cancelled: false,
            } => {
                send(
                    AgentEventKind::TurnFailed,
                    json!({"turn_id": turn_id, "error": error}),
                );
            }
        }
    }

    /// Mirror one LLM event into the shared daemon. Called on the shell thread
    /// before the terminal-only early return, so headless executions are
    /// mirrored too.
    pub fn on_llm_event(&self, event: &LlmEvent) {
        let Some(turn_id) = self.current_turn_id.lock().clone() else {
            return;
        };
        let session_id = self.current_session_id.lock().clone();
        if session_id.is_empty() {
            return;
        }
        let Some(mapped) = MappedLlmEvent::from_llm_event(event) else {
            return;
        };
        let command = match mapped {
            MappedLlmEvent::Delta { delta, accumulated } => BridgeCommand::AssistantDelta {
                session_id,
                turn_id,
                delta,
                accumulated,
            },
            mapped => {
                let (kind, data) = mapped.into_wire(&turn_id);
                BridgeCommand::Publish {
                    session_id,
                    kind,
                    data,
                }
            }
        };
        self.enqueue(command);
    }
}

fn worker_loop(
    socket: PathBuf,
    rx: Receiver<BridgeCommand>,
    pending_registration: std::sync::Arc<parking_lot::Mutex<Option<Registration>>>,
    current_session_id: Arc<parking_lot::Mutex<String>>,
    current_turn_id: Arc<parking_lot::Mutex<Option<String>>>,
    shared: Arc<BridgeShared>,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let mut worker = Worker {
        rt,
        socket,
        client: None,
        registered_session: None,
        registrations: HashMap::new(),
        shared,
        current_session_id,
        current_turn_id,
        inject_backoff_until: None,
    };
    // Streaming deltas can arrive per token. Coalesce unchanged stream text for
    // the current (session, turn) and flush it at most every 50ms (or
    // immediately before another event), so mirroring never becomes a token-
    // paced RPC/disk load in the shell.
    let mut pending_delta: Option<PendingDelta> = None;
    let mut pending_since: Option<Instant> = None;

    loop {
        let wait = if pending_delta.is_some() {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(20)
        };
        let command = match rx.recv_timeout(wait) {
            Ok(command) => Some(command),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Apply the latest registration before any queued event so a session
        // change (including one that raced with `recv_timeout`) never drops
        // events against a stale registration filter. Release the lock before
        // daemon RPCs so `set_session` on the shell thread cannot stall.
        let pending = pending_registration.lock().take();
        if let Some(registration) = pending {
            flush_delta(&mut worker, &mut pending_delta);
            pending_since = None;
            worker.register(registration);
        }
        if let Some(command) = command {
            match command {
                BridgeCommand::Delete { session_id, ack } => {
                    flush_delta(&mut worker, &mut pending_delta);
                    pending_since = None;
                    worker.delete(&session_id);
                    if let Some(ack) = ack {
                        let _ = ack.send(());
                    }
                }
                BridgeCommand::Publish {
                    session_id,
                    kind,
                    data,
                } => {
                    flush_delta(&mut worker, &mut pending_delta);
                    pending_since = None;
                    worker.publish(&session_id, kind, data);
                }
                BridgeCommand::AssistantDelta {
                    session_id,
                    turn_id,
                    delta,
                    accumulated,
                } => {
                    if pending_delta.as_ref().is_some_and(|pending| {
                        pending.session_id == session_id && pending.turn_id == turn_id
                    }) {
                        let pending = pending_delta.as_mut().unwrap();
                        pending.delta.push_str(&delta);
                        pending.accumulated = accumulated;
                    } else {
                        flush_delta(&mut worker, &mut pending_delta);
                        pending_since = Some(Instant::now());
                        pending_delta = Some(PendingDelta {
                            session_id,
                            turn_id,
                            delta,
                            accumulated,
                        });
                    }
                }
            }
        }
        worker.poll_notifications();
        deliver_pending_prompt(&mut worker);
        if pending_delta.is_some()
            && pending_since.is_some_and(|since| since.elapsed() >= Duration::from_millis(50))
        {
            flush_delta(&mut worker, &mut pending_delta);
            pending_since = None;
        }
    }
    flush_delta(&mut worker, &mut pending_delta);
}

struct PendingDelta {
    session_id: String,
    turn_id: String,
    delta: String,
    accumulated: String,
}

fn flush_delta(worker: &mut Worker, pending_delta: &mut Option<PendingDelta>) {
    if let Some(pending) = pending_delta.take() {
        worker.publish(
            &pending.session_id,
            AgentEventKind::AssistantDelta,
            json!({
                "turn_id": pending.turn_id,
                "delta": pending.delta,
                "accumulated": pending.accumulated,
            }),
        );
    }
}

struct Worker {
    rt: tokio::runtime::Runtime,
    socket: PathBuf,
    client: Option<AgentClient>,
    registered_session: Option<String>,
    registrations: HashMap<String, Registration>,
    shared: Arc<BridgeShared>,
    current_session_id: Arc<parking_lot::Mutex<String>>,
    current_turn_id: Arc<parking_lot::Mutex<Option<String>>>,
    inject_backoff_until: Option<Instant>,
}

impl Worker {
    fn poll_notifications(&mut self) {
        for _ in 0..32 {
            let notification = {
                let Worker {
                    rt,
                    client: client_slot,
                    registered_session,
                    shared,
                    ..
                } = self;
                let Some(client) = client_slot.as_mut() else {
                    return;
                };
                match rt.block_on(client.next_notification(Duration::from_millis(1))) {
                    Ok(Some(message)) => Some(parse_owner_notification(&message)),
                    Ok(None) => {
                        *client_slot = None;
                        *registered_session = None;
                        shared.connected.store(false, Ordering::SeqCst);
                        return;
                    }
                    Err(_) => None,
                }
            };
            let Some(Some(notification)) = notification else {
                return;
            };
            match notification {
                OwnerNotification::Prompt(prompt) => {
                    let mut queue = self.shared.pending_prompts.lock();
                    if !queue.iter().any(|pending| {
                        pending.session_id == prompt.session_id
                            && pending.input_id == prompt.input_id
                    }) {
                        queue.push_back(PendingPrompt {
                            session_id: prompt.session_id,
                            turn_id: prompt.turn_id,
                            input_id: prompt.input_id,
                            text: prompt.text,
                        });
                    }
                }
                OwnerNotification::Approval(approval) => {
                    let current_session = self.current_session_id.lock().clone();
                    if approval.session_id != current_session {
                        continue;
                    }
                    let current_request = self.shared.current_approval_request.lock().clone();
                    if current_request.as_deref() == Some(approval.request_id.as_str()) {
                        *self.shared.external_approval.lock() =
                            Some((approval.request_id, approval.decision));
                    }
                }
                OwnerNotification::Interaction(_) => {}
                OwnerNotification::Interrupt(interrupt) => {
                    let current_session = self.current_session_id.lock().clone();
                    let current_turn = self.current_turn_id.lock().clone();
                    if interrupt.session_id == current_session
                        && current_turn.as_deref() == Some(interrupt.turn_id.as_str())
                    {
                        // The AI path installed the SIGINT handler before
                        // `begin_turn` exposed this turn id.
                        unsafe {
                            libc::kill(libc::getpid(), libc::SIGINT);
                        }
                    }
                }
            }
        }
    }
}

fn deliver_pending_prompt(worker: &mut Worker) {
    if !worker.shared.prompt_idle.load(Ordering::SeqCst) {
        return;
    }
    if worker
        .inject_backoff_until
        .is_some_and(|until| Instant::now() < until)
    {
        return;
    }
    if worker.current_turn_id.lock().is_some() {
        return;
    }
    if worker.shared.adopted_next.lock().is_some() {
        return;
    }
    let current_session = worker.current_session_id.lock().clone();
    if current_session.is_empty() {
        return;
    }
    let mut queue = worker.shared.pending_prompts.lock();
    let Some(index) = queue
        .iter()
        .position(|pending| pending.session_id == current_session)
    else {
        return;
    };
    let prompt = queue.remove(index).unwrap();
    drop(queue);
    let line = prompt.text.replace(['\r', '\n'], " ");
    if inject_tty_line(&line) {
        worker.inject_backoff_until = None;
        *worker.shared.adopted_next.lock() = Some(AdoptedTurn {
            session_id: prompt.session_id.clone(),
            turn_id: prompt.turn_id.clone(),
        });
    } else {
        worker.inject_backoff_until = Some(Instant::now() + Duration::from_secs(1));
        worker.shared.pending_prompts.lock().push_front(prompt);
    }
}

fn inject_tty_line(line: &str) -> bool {
    use std::io::Write;
    let Ok(mut tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return false;
    };
    let bytes = format!("\x15;{line}\r");
    for byte in bytes.bytes() {
        let ch = byte as libc::c_char;
        let rc = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSTI, &ch) };
        if rc != 0 {
            return false;
        }
    }
    let _ = tty.flush();
    true
}

impl Worker {
    fn ensure_client(&mut self) -> bool {
        if self.client.is_some() {
            return true;
        }
        for _ in 0..20 {
            let connected = self.rt.block_on(AgentClient::connect_initialized(
                &self.socket,
                "aish-shell",
                env!("CARGO_PKG_VERSION"),
            ));
            if let Ok(client) = connected {
                self.client = Some(client);
                self.shared.connected.store(true, Ordering::SeqCst);
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        false
    }

    fn ensure_registered(&mut self, session_id: &str) -> bool {
        if self.registered_session.as_deref() == Some(session_id) {
            return true;
        }
        if !self.ensure_client() {
            return false;
        }
        let Some(registration) = self.registrations.get(session_id).cloned() else {
            return false;
        };
        let Some(client) = self.client.as_ref() else {
            return false;
        };
        if self
            .rt
            .block_on(client.register_external_session(
                Some(&registration.session_id),
                &registration.cwd,
                &registration.model,
                Some(&registration.api_base),
            ))
            .is_err()
        {
            self.client = None;
            self.registered_session = None;
            self.shared.connected.store(false, Ordering::SeqCst);
            return false;
        }
        self.registered_session = Some(session_id.to_string());
        true
    }

    fn register(&mut self, registration: Registration) {
        let session_id = registration.session_id.clone();
        self.registrations.insert(session_id.clone(), registration);
        let _ = self.ensure_registered(&session_id);
    }

    fn delete(&mut self, session_id: &str) {
        if !self.ensure_client() {
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        if self
            .rt
            .block_on(client.delete_external_session(session_id))
            .is_err()
        {
            self.client = None;
            self.registered_session = None;
            self.shared.connected.store(false, Ordering::SeqCst);
        } else {
            self.registrations.remove(session_id);
            if self.registered_session.as_deref() == Some(session_id) {
                self.registered_session = None;
            }
        }
    }

    fn publish(&mut self, session_id: &str, kind: AgentEventKind, data: Value) {
        if !self.ensure_registered(session_id) {
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        if self
            .rt
            .block_on(client.publish_event(session_id, kind, data))
            .is_err()
        {
            self.client = None;
            self.registered_session = None;
            self.shared.connected.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_agent::{DaemonOptions, TurnContext, TurnExecutor, TurnFailure, TurnOutcome};

    struct NoopExecutor;

    #[async_trait::async_trait]
    impl TurnExecutor for NoopExecutor {
        fn model_name(&self) -> String {
            "test".into()
        }

        async fn run(&self, _ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
            Ok(TurnOutcome {
                text: String::new(),
                messages: Vec::new(),
                usage: Default::default(),
            })
        }
    }

    #[tokio::test]
    async fn bridge_mirrors_session_turn_and_events() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(tmp.path(), PermissionsExt::from_mode(0o700)).unwrap();
        }
        let socket = tmp.path().join("agent.sock");
        let db = tmp.path().join("agent.db");
        let handle = aish_agent::start_daemon(
            DaemonOptions {
                socket_path: socket.clone(),
                db_path: db,
            },
            std::sync::Arc::new(NoopExecutor),
        )
        .await
        .unwrap();
        let bridge = AgentBridge::start(socket.clone());
        bridge.set_session("bridge-session", "/work", "test", "http://localhost");
        let turn_id = bridge.begin_turn("hello");
        bridge.on_llm_event(&LlmEvent {
            event_type: aish_core::LlmEventType::ContentDelta,
            data: json!({"delta": "hi", "accumulated": "hi"}),
            timestamp: 0.0,
            metadata: None,
        });
        bridge.finish_turn_success(&turn_id, "hi");

        let mut seen = Vec::new();
        let mut last_resume = None;
        for _ in 0..200 {
            let Ok(client) = AgentClient::connect(&socket).await else {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            };
            let _ = client.initialize("bridge-test", "0.1").await;
            match client.resume_session("bridge-session", None).await {
                Ok(snapshot) => {
                    seen = snapshot.events.iter().map(|event| event.kind).collect();
                    if seen.contains(&AgentEventKind::TurnCompleted) {
                        break;
                    }
                }
                Err(error) => last_resume = Some(error.message),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            seen.contains(&AgentEventKind::UserMessage),
            "seen={seen:?} last_resume={last_resume:?}"
        );
        assert!(seen.contains(&AgentEventKind::TurnStarted));
        assert!(seen.contains(&AgentEventKind::AssistantMessage));
        assert!(seen.contains(&AgentEventKind::TurnCompleted));
        drop(bridge);
        handle.shutdown().await;
    }

    #[test]
    fn external_approval_is_bound_to_its_request_id() {
        let shared = BridgeShared {
            prompt_idle: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            pending_prompts: parking_lot::Mutex::new(VecDeque::new()),
            adopted_next: parking_lot::Mutex::new(None),
            current_approval_request: parking_lot::Mutex::new(Some("req-b".to_string())),
            external_approval: parking_lot::Mutex::new(Some((
                "req-b".to_string(),
                ApprovalDecision::Approve,
            ))),
        };

        // A delayed decision for an older request must not answer B.
        assert!(shared.take_external_approval("req-a").is_none());
        assert!(
            shared.external_approval.lock().is_none(),
            "the stale decision is discarded"
        );

        // Simulate A's answer landing after B has already started waiting.
        *shared.external_approval.lock() = Some(("req-a".to_string(), ApprovalDecision::Approve));
        assert!(shared.take_external_approval("req-b").is_none());

        // The matching request consumes its own decision.
        *shared.external_approval.lock() = Some(("req-b".to_string(), ApprovalDecision::Approve));
        assert_eq!(
            shared.take_external_approval("req-b"),
            Some(ApprovalDecision::Approve)
        );
    }

    #[tokio::test]
    async fn bridge_receives_owner_prompt_and_adopts_turn() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(tmp.path(), PermissionsExt::from_mode(0o700)).unwrap();
        }
        let socket = tmp.path().join("agent.sock");
        let db = tmp.path().join("agent.db");
        let handle = aish_agent::start_daemon(
            DaemonOptions {
                socket_path: socket.clone(),
                db_path: db,
            },
            std::sync::Arc::new(NoopExecutor),
        )
        .await
        .unwrap();
        let bridge = AgentBridge::start(socket.clone());
        bridge.set_session("bridge-forward", "/work", "test", "http://localhost");

        // Wait until the bridge has registered its shell-owned session.
        let mut client = None;
        for _ in 0..200 {
            if let Ok(connected) = AgentClient::connect(&socket).await {
                let _ = connected.initialize("forward-test", "0.1").await;
                if connected
                    .resume_session("bridge-forward", None)
                    .await
                    .is_ok()
                {
                    client = Some(connected);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let client = client.expect("bridge registered session");
        let queued = client
            .prompt("bridge-forward", "external-1", "from another client", None)
            .await
            .unwrap();
        assert_eq!(queued.status.as_str(), "started");
        let turn_id = queued.turn_id.clone().expect("started turn id");

        let mut received = None;
        for _ in 0..200 {
            if let Some(prompt) = bridge.shared.pending_prompts.lock().front().cloned() {
                received = Some(prompt);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let received = received.expect("owner prompt notification");
        assert_eq!(received.session_id, "bridge-forward");
        assert_eq!(received.turn_id, turn_id);
        assert_eq!(received.input_id, "external-1");
        assert_eq!(received.text, "from another client");

        *bridge.shared.adopted_next.lock() = Some(AdoptedTurn {
            session_id: "bridge-forward".into(),
            turn_id: turn_id.clone(),
        });
        assert_eq!(bridge.begin_turn("from another client"), turn_id);
        drop((bridge, client));
        handle.shutdown().await;
    }
}
