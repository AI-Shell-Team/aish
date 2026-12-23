use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aish_agent::{
    AgentClient, AgentEventKind, ApprovalDecision, ApprovalRequest, ConfigUpdateParams,
    DaemonHandle, DaemonOptions, InteractionRequest, MappedLlmEvent, RequestState, SessionOwner,
    TurnContext, TurnExecutor, TurnFailure, TurnOutcome, TurnUsage,
};
use aish_llm::{ChatMessage, ToolCall};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{mpsc, Notify};

struct TestEnv {
    _tmp: tempfile::TempDir,
    socket: PathBuf,
    db: PathBuf,
    handle: Option<DaemonHandle>,
}

impl TestEnv {
    async fn start(executor: Arc<dyn TurnExecutor>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(tmp.path(), PermissionsExt::from_mode(0o700)).unwrap();
        }
        let socket = tmp.path().join("agent.sock");
        let db = tmp.path().join("agent.db");
        let options = DaemonOptions {
            socket_path: socket.clone(),
            db_path: db.clone(),
        };
        let handle = aish_agent::start_daemon(options, executor).await.unwrap();
        Self {
            _tmp: tmp,
            socket,
            db,
            handle: Some(handle),
        }
    }

    async fn client(&self) -> AgentClient {
        let client = AgentClient::connect(&self.socket).await.unwrap();
        client.initialize("test-client", "0.1").await.unwrap();
        client
    }

    async fn shutdown(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown().await;
        }
    }
}

async fn create_session(client: &AgentClient, cwd: &str) -> String {
    client.create_session(cwd).await.unwrap().id
}

async fn collect_until_kind(
    client: &mut AgentClient,
    kind: AgentEventKind,
) -> Vec<aish_agent::AgentEvent> {
    let mut events = Vec::new();
    let mut last_seq = 0;
    loop {
        let event = client
            .next_event(Duration::from_secs(5))
            .await
            .unwrap()
            .unwrap();
        assert!(
            event.event.seq > last_seq,
            "session {} event seq must increase: {} after {}",
            event.session_id,
            event.event.seq,
            last_seq
        );
        last_seq = event.event.seq;
        events.push(event.event);
        if events.last().is_some_and(|event| event.kind == kind) {
            return events;
        }
    }
}

struct EchoExecutor {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl TurnExecutor for EchoExecutor {
    fn model_name(&self) -> String {
        "test-echo".into()
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        self.calls.lock().unwrap().push(ctx.user_text.clone());
        let text = format!("echo: {}", ctx.user_text);
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::Delta {
                delta: text.clone(),
                accumulated: text.clone(),
            })
            .await;
        Ok(TurnOutcome {
            text,
            messages: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn two_clients_share_live_events_and_resume_does_not_run_model() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let env = TestEnv::start(Arc::new(EchoExecutor {
        calls: Arc::clone(&calls),
    }))
    .await;
    let mut a = env.client().await;
    let mut b = env.client().await;
    let session_id = create_session(&a, "/tmp").await;
    let mut a_resume = a.resume_session(&session_id, None).await.unwrap();
    let b_resume = b.resume_session(&session_id, None).await.unwrap();
    assert_eq!(a_resume.session.id, session_id);
    assert_eq!(b_resume.session.id, session_id);
    assert!(calls.lock().unwrap().is_empty());

    let result = a.prompt(&session_id, "u1", "hello", None).await.unwrap();
    assert_eq!(result.status.as_str(), "started");
    let a_events = collect_until_kind(&mut a, AgentEventKind::TurnCompleted).await;
    let b_events = collect_until_kind(&mut b, AgentEventKind::TurnCompleted).await;
    for events in [&a_events, &b_events] {
        let kinds: Vec<AgentEventKind> = events.iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            vec![
                AgentEventKind::UserMessage,
                AgentEventKind::TurnStarted,
                AgentEventKind::AssistantDelta,
                AgentEventKind::AssistantMessage,
                AgentEventKind::TurnCompleted
            ]
        );
    }
    assert_eq!(calls.lock().unwrap().as_slice(), &["hello".to_string()]);

    let c = env.client().await;
    let c_resume = c.resume_session(&session_id, None).await.unwrap();
    assert_eq!(c_resume.events.len(), a_resume.events.len() + 5);
    assert_eq!(c_resume.session.active_turn_id, None);
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "read-only resume must not run model"
    );
    a_resume = a.resume_session(&session_id, None).await.unwrap();
    assert_eq!(
        a_resume.events.last().unwrap().kind,
        AgentEventKind::TurnCompleted
    );
    drop((a, b, c));
    env.shutdown().await;
}

#[tokio::test]
async fn duplicate_input_is_idempotent_and_conflicting_reuse_is_rejected() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let env = TestEnv::start(Arc::new(EchoExecutor {
        calls: Arc::clone(&calls),
    }))
    .await;
    let mut client = env.client().await;
    let session_id = create_session(&client, "/tmp").await;
    client.resume_session(&session_id, None).await.unwrap();

    let first = client
        .prompt(&session_id, "u1", "same text", None)
        .await
        .unwrap();
    collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    let retry = client
        .prompt(&session_id, "u1", "same text", None)
        .await
        .unwrap();
    assert_eq!(retry.admitted_seq, first.admitted_seq);
    assert_eq!(retry.turn_id, first.turn_id);
    assert_eq!(retry.status, first.status);
    let conflict = client
        .prompt(&session_id, "u1", "different text", None)
        .await
        .unwrap_err();
    assert_eq!(conflict.code, aish_agent::ERR_CONFLICT);
    assert_eq!(calls.lock().unwrap().len(), 1);
    let resume = client.resume_session(&session_id, None).await.unwrap();
    let user_messages = resume
        .events
        .iter()
        .filter(|event| event.kind == AgentEventKind::UserMessage)
        .count();
    assert_eq!(user_messages, 1);
    drop(client);
    env.shutdown().await;
}

struct GateExecutor {
    started: mpsc::UnboundedSender<String>,
    release: Arc<Notify>,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl TurnExecutor for GateExecutor {
    fn model_name(&self) -> String {
        "test-gate".into()
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        self.calls.lock().unwrap().push(ctx.user_text.clone());
        let _ = self.started.send(ctx.user_text.clone());
        tokio::select! {
            _ = self.release.notified() => {}
            _ = ctx.cancel.cancelled() => return Err(TurnFailure::cancelled("cancelled")),
        }
        Ok(TurnOutcome {
            text: format!("done: {}", ctx.user_text),
            messages: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn concurrent_prompt_queues_and_starts_after_previous_turn() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let env = TestEnv::start(Arc::new(GateExecutor {
        started: started_tx,
        release: Arc::clone(&release),
        calls: Arc::clone(&calls),
    }))
    .await;
    let mut client = env.client().await;
    let session_id = create_session(&client, "/tmp").await;
    client.resume_session(&session_id, None).await.unwrap();

    let first = client.prompt(&session_id, "u1", "one", None).await.unwrap();
    assert_eq!(first.status.as_str(), "started");
    let active_turn = first.turn_id.clone().unwrap();
    assert_eq!(started_rx.recv().await.unwrap(), "one");

    let second = client.prompt(&session_id, "u2", "two", None).await.unwrap();
    assert_eq!(second.status.as_str(), "queued");
    let conflict = client
        .prompt(&session_id, "u3", "three", Some("wrong-turn"))
        .await
        .unwrap_err();
    assert_eq!(conflict.code, aish_agent::ERR_CONFLICT);

    release.notify_one();
    let events = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    let first_completed = events.iter().any(|event| {
        event.kind == AgentEventKind::TurnCompleted && event.data["turn_id"] == active_turn
    });
    assert!(first_completed);
    assert_eq!(started_rx.recv().await.unwrap(), "two");

    release.notify_one();
    let events2 = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    assert!(events2
        .iter()
        .any(|event| event.kind == AgentEventKind::AssistantMessage
            && event.data["text"] == "done: two"));
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &["one".to_string(), "two".to_string()]
    );
    drop(client);
    env.shutdown().await;
}

struct StreamingGateExecutor {
    emitted: mpsc::UnboundedSender<String>,
    release: Arc<Notify>,
}

#[async_trait]
impl TurnExecutor for StreamingGateExecutor {
    fn model_name(&self) -> String {
        "test-stream".into()
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::Delta {
                delta: "part1".into(),
                accumulated: "part1".into(),
            })
            .await;
        let _ = self.emitted.send(ctx.user_text);
        tokio::select! {
            _ = self.release.notified() => {}
            _ = ctx.cancel.cancelled() => return Err(TurnFailure::cancelled("cancelled")),
        }
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::Delta {
                delta: "part2".into(),
                accumulated: "part1part2".into(),
            })
            .await;
        Ok(TurnOutcome {
            text: "part1part2".into(),
            messages: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn resume_mid_turn_replays_snapshot_then_live_events_without_gap() {
    let (emitted_tx, mut emitted_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let env = TestEnv::start(Arc::new(StreamingGateExecutor {
        emitted: emitted_tx,
        release: Arc::clone(&release),
    }))
    .await;
    let mut first = env.client().await;
    let session_id = create_session(&first, "/tmp").await;
    first.resume_session(&session_id, None).await.unwrap();
    let started = first
        .prompt(&session_id, "u1", "stream", None)
        .await
        .unwrap();
    let turn_id = started.turn_id.unwrap();
    assert_eq!(emitted_rx.recv().await.unwrap(), "stream");

    let before = collect_until_kind(&mut first, AgentEventKind::AssistantDelta).await;
    let last_before_seq = before.last().unwrap().seq;

    let mut late = env.client().await;
    let snapshot = late.resume_session(&session_id, None).await.unwrap();
    assert_eq!(
        snapshot.session.active_turn_id.as_deref(),
        Some(turn_id.as_str())
    );
    assert!(snapshot
        .events
        .iter()
        .any(|event| event.kind == AgentEventKind::AssistantDelta));
    let mut last_seq = snapshot.last_seq;
    let snapshot_seqs: Vec<i64> = snapshot.events.iter().map(|event| event.seq).collect();
    assert!(snapshot_seqs
        .windows(2)
        .all(|window| window[1] == window[0] + 1));
    assert!(last_seq >= last_before_seq);

    release.notify_one();
    let first_rest = collect_until_kind(&mut first, AgentEventKind::TurnCompleted).await;
    let late_rest = collect_until_kind(&mut late, AgentEventKind::TurnCompleted).await;
    let base_seq = last_seq;
    for events in [&first_rest, &late_rest] {
        let mut cursor = base_seq;
        for event in events {
            assert_eq!(
                event.seq,
                cursor + 1,
                "live events must continue immediately after snapshot seq"
            );
            cursor = event.seq;
        }
        assert_eq!(cursor, base_seq + events.len() as i64);
    }
    last_seq = base_seq + first_rest.len() as i64;
    assert!(first_rest
        .iter()
        .any(|event| event.kind == AgentEventKind::AssistantMessage
            && event.data["text"] == "part1part2"));

    let replayed = env.client().await;
    let tail = replayed
        .resume_session(&session_id, Some(last_seq - 2))
        .await
        .unwrap();
    assert_eq!(tail.events.len(), 2);
    assert_eq!(tail.events[0].seq, last_seq - 1);
    assert_eq!(tail.events[1].seq, last_seq);
    drop((first, late, replayed));
    env.shutdown().await;
}

struct ApprovalExecutor {
    decisions: Arc<Mutex<Vec<ApprovalDecision>>>,
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl TurnExecutor for ApprovalExecutor {
    fn model_name(&self) -> String {
        "test-approval".into()
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::Delta {
                delta: "need approval".into(),
                accumulated: "need approval".into(),
            })
            .await;
        let decision = ctx
            .sink
            .request_approval(ApprovalRequest {
                kind: "tool".into(),
                payload: json!({"tool": "bash", "command": "echo hi"}),
            })
            .await?;
        self.decisions.lock().unwrap().push(decision);
        if decision == ApprovalDecision::Approve {
            self.executions.fetch_add(1, Ordering::SeqCst);
        }
        Ok(TurnOutcome {
            text: format!("approved:{}", decision.as_str()),
            messages: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn approval_is_broadcast_and_only_first_reply_wins() {
    let decisions = Arc::new(Mutex::new(Vec::new()));
    let executions = Arc::new(AtomicUsize::new(0));
    let env = TestEnv::start(Arc::new(ApprovalExecutor {
        decisions: Arc::clone(&decisions),
        executions: Arc::clone(&executions),
    }))
    .await;
    let mut a = env.client().await;
    let mut b = env.client().await;
    let session_id = create_session(&a, "/tmp").await;
    a.resume_session(&session_id, None).await.unwrap();
    b.resume_session(&session_id, None).await.unwrap();

    a.prompt(&session_id, "u1", "run tool", None).await.unwrap();
    let a_events = collect_until_kind(&mut a, AgentEventKind::ApprovalRequested).await;
    let b_events = collect_until_kind(&mut b, AgentEventKind::ApprovalRequested).await;
    let request_a = a_events.last().unwrap();
    let request_b = b_events.last().unwrap();
    assert_eq!(
        request_a.data["request"]["id"],
        request_b.data["request"]["id"]
    );
    let request_id = request_a.data["request"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let observer = env.client().await;
    let observer_snapshot = observer.resume_session(&session_id, None).await.unwrap();
    assert_eq!(observer_snapshot.pending_requests.len(), 1);
    assert_eq!(observer_snapshot.pending_requests[0].id, request_id);
    assert_eq!(executions.load(Ordering::SeqCst), 0);

    let reply = a
        .approval_reply(&session_id, &request_id, ApprovalDecision::Approve)
        .await
        .unwrap();
    assert_eq!(reply.state, RequestState::Resolved);
    let second = b
        .approval_reply(&session_id, &request_id, ApprovalDecision::Deny)
        .await
        .unwrap_err();
    assert_eq!(second.code, aish_agent::ERR_CONFLICT);

    let a_rest = collect_until_kind(&mut a, AgentEventKind::TurnCompleted).await;
    let b_rest = collect_until_kind(&mut b, AgentEventKind::TurnCompleted).await;
    for events in [&a_rest, &b_rest] {
        let resolved = events
            .iter()
            .find(|event| event.kind == AgentEventKind::ApprovalResolved)
            .unwrap();
        assert_eq!(resolved.data["request_id"], request_id);
        assert_eq!(resolved.data["decision"], "approve");
        assert!(events
            .iter()
            .any(|event| event.kind == AgentEventKind::AssistantMessage
                && event.data["text"] == "approved:approve"));
    }
    assert_eq!(
        decisions.lock().unwrap().as_slice(),
        &[ApprovalDecision::Approve]
    );
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    drop((a, b, observer));
    env.shutdown().await;
}

#[tokio::test]
async fn external_shell_session_accepts_forwarded_prompts_approvals_and_interrupts() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let env = TestEnv::start(Arc::new(EchoExecutor {
        calls: Arc::clone(&calls),
    }))
    .await;
    let mut shell = env.client().await;
    let mut viewer = env.client().await;
    let registered = shell
        .register_external_session(
            Some("shell-session-1"),
            "/work",
            "test-echo",
            Some("http://localhost"),
        )
        .await
        .unwrap();
    assert_eq!(registered.id, "shell-session-1");
    assert_eq!(registered.owner, SessionOwner::External);
    let _ = viewer
        .resume_session("shell-session-1", None)
        .await
        .unwrap();

    let started = viewer
        .prompt("shell-session-1", "u1", "first", None)
        .await
        .unwrap();
    assert_eq!(started.status.as_str(), "started");
    let turn_id = started.turn_id.clone().unwrap();
    let aish_agent::OwnerNotification::Prompt(prompt) = next_owner_notification(&mut shell).await
    else {
        panic!("expected owner prompt notification");
    };
    assert_eq!(prompt.session_id, "shell-session-1");
    assert_eq!(prompt.turn_id, turn_id);
    assert_eq!(prompt.text, "first");
    let events = collect_until_kind(&mut viewer, AgentEventKind::TurnStarted).await;
    assert_eq!(events[0].kind, AgentEventKind::UserMessage);
    assert_eq!(events[0].data["text"], "first");

    let queued = viewer
        .prompt("shell-session-1", "u2", "second", None)
        .await
        .unwrap();
    assert_eq!(queued.status.as_str(), "queued");

    shell
        .publish_event(
            "shell-session-1",
            AgentEventKind::AssistantMessage,
            json!({"turn_id": turn_id, "text": "first answer"}),
        )
        .await
        .unwrap();
    shell
        .publish_event(
            "shell-session-1",
            AgentEventKind::TurnCompleted,
            json!({"turn_id": turn_id}),
        )
        .await
        .unwrap();
    let events = collect_until_kind(&mut viewer, AgentEventKind::TurnCompleted).await;
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::AssistantMessage
            && event.data["text"] == "first answer"));

    let aish_agent::OwnerNotification::Prompt(second) = next_owner_notification(&mut shell).await
    else {
        panic!("expected owner prompt notification");
    };
    assert_eq!(second.input_id, "u2");
    assert_eq!(second.text, "second");
    let events = collect_until_kind(&mut viewer, AgentEventKind::TurnStarted).await;
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::UserMessage && event.data["text"] == "second"));

    shell
        .publish_event(
            "shell-session-1",
            AgentEventKind::ApprovalRequested,
            json!({
                "request_id": "req-1",
                "turn_id": second.turn_id,
                "kind": "tool",
                "payload": {"tool": "bash", "command": "echo hi"},
            }),
        )
        .await
        .unwrap();
    let events = collect_until_kind(&mut viewer, AgentEventKind::ApprovalRequested).await;
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::ApprovalRequested));

    let reply = viewer
        .approval_reply("shell-session-1", "req-1", ApprovalDecision::Approve)
        .await
        .unwrap();
    assert_eq!(reply.decision, ApprovalDecision::Approve);
    let aish_agent::OwnerNotification::Approval(approval) =
        next_owner_notification(&mut shell).await
    else {
        panic!("expected owner approval notification");
    };
    assert_eq!(approval.request_id, "req-1");
    assert_eq!(approval.decision, ApprovalDecision::Approve);
    let events = collect_until_kind(&mut viewer, AgentEventKind::ApprovalResolved).await;
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::ApprovalResolved
            && event.data["request_id"] == "req-1"));

    let interrupt = viewer
        .interrupt("shell-session-1", &second.turn_id)
        .await
        .unwrap();
    assert!(interrupt.interrupted);
    let aish_agent::OwnerNotification::Interrupt(owner_interrupt) =
        next_owner_notification(&mut shell).await
    else {
        panic!("expected owner interrupt notification");
    };
    assert_eq!(owner_interrupt.turn_id, second.turn_id);

    shell
        .publish_event(
            "shell-session-1",
            AgentEventKind::TurnCancelled,
            json!({"turn_id": second.turn_id}),
        )
        .await
        .unwrap();
    let _ = collect_until_kind(&mut viewer, AgentEventKind::TurnCancelled).await;

    let daemon_session = create_session(&shell, "/tmp").await;
    let publish = shell
        .publish_event(
            &daemon_session,
            AgentEventKind::UserMessage,
            json!({"text": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(publish.code, aish_agent::ERR_CONFLICT);
    let claimed = shell
        .register_external_session(Some(&daemon_session), "/tmp", "test-echo", None)
        .await
        .unwrap();
    assert_eq!(claimed.owner, SessionOwner::External);
    shell
        .publish_event(
            &daemon_session,
            AgentEventKind::UserMessage,
            json!({"text": "claimed"}),
        )
        .await
        .unwrap();

    assert!(shell
        .delete_external_session("shell-session-1")
        .await
        .unwrap());
    assert!(viewer
        .resume_session("shell-session-1", None)
        .await
        .is_err());
    assert!(calls.lock().unwrap().is_empty());
    drop((shell, viewer));
    env.shutdown().await;
}

#[tokio::test]
async fn shell_cannot_claim_daemon_session_with_active_turn() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let env = TestEnv::start(Arc::new(GateExecutor {
        started: started_tx,
        release: Arc::clone(&release),
        calls,
    }))
    .await;
    let daemon = env.client().await;
    let shell = env.client().await;
    let session_id = create_session(&daemon, "/tmp").await;
    let started = daemon
        .prompt(&session_id, "u1", "busy", None)
        .await
        .unwrap();
    assert_eq!(started.status.as_str(), "started");
    assert_eq!(started_rx.recv().await.unwrap(), "busy");
    let conflict = shell
        .register_external_session(Some(&session_id), "/tmp", "test-gate", None)
        .await
        .unwrap_err();
    assert_eq!(conflict.code, aish_agent::ERR_CONFLICT);
    let turn_id = started.turn_id.unwrap();
    let _ = daemon.interrupt(&session_id, &turn_id).await.unwrap();
    release.notify_one();
    drop((daemon, shell));
    env.shutdown().await;
}

#[tokio::test]
async fn external_session_promotes_to_daemon_when_shell_owner_is_offline() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let env = TestEnv::start(Arc::new(EchoExecutor {
        calls: Arc::clone(&calls),
    }))
    .await;
    let shell = env.client().await;
    let mut viewer = env.client().await;
    shell
        .register_external_session(
            Some("shell-session-2"),
            "/work",
            "test-echo",
            Some("http://localhost"),
        )
        .await
        .unwrap();
    shell
        .publish_event(
            "shell-session-2",
            AgentEventKind::UserMessage,
            json!({"text": "old question", "turn_id": "old-turn"}),
        )
        .await
        .unwrap();
    shell
        .publish_event(
            "shell-session-2",
            AgentEventKind::AssistantMessage,
            json!({"text": "old answer", "turn_id": "old-turn"}),
        )
        .await
        .unwrap();
    shell
        .publish_event(
            "shell-session-2",
            AgentEventKind::TurnCompleted,
            json!({"turn_id": "old-turn"}),
        )
        .await
        .unwrap();
    let _ = viewer
        .resume_session("shell-session-2", None)
        .await
        .unwrap();
    drop(shell);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let result = viewer
        .prompt("shell-session-2", "u3", "continue offline", None)
        .await
        .unwrap();
    assert_eq!(result.status.as_str(), "started");
    let events = collect_until_kind(&mut viewer, AgentEventKind::TurnCompleted).await;
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::AssistantMessage
            && event.data["text"] == "echo: continue offline"));
    let snapshot = viewer
        .resume_session("shell-session-2", None)
        .await
        .unwrap();
    assert_eq!(snapshot.session.owner, SessionOwner::Daemon);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &["continue offline".to_string()]
    );
    drop(viewer);
    env.shutdown().await;
}

async fn next_owner_notification(client: &mut AgentClient) -> aish_agent::OwnerNotification {
    loop {
        let message = client
            .next_notification(Duration::from_secs(5))
            .await
            .unwrap()
            .unwrap();
        if let Some(notification) = aish_agent::parse_owner_notification(&message) {
            return notification;
        }
    }
}

#[tokio::test]
async fn second_daemon_on_same_socket_is_rejected() {
    let executor: Arc<dyn TurnExecutor> = Arc::new(EchoExecutor {
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let env = TestEnv::start(Arc::clone(&executor)).await;
    let options = DaemonOptions {
        socket_path: env.socket.clone(),
        db_path: env.db.clone(),
    };
    let err = match aish_agent::start_daemon(options, executor).await {
        Ok(handle) => {
            handle.shutdown().await;
            panic!("second daemon must not start");
        }
        Err(err) => err,
    };
    assert!(err.contains("already running"), "unexpected error: {err}");
    let client = env.client().await;
    assert!(client.list_sessions().await.unwrap().sessions.is_empty());
    drop(client);
    env.shutdown().await;
}

#[tokio::test]
async fn next_event_timeout_uses_structured_error_code() {
    let env = TestEnv::start(Arc::new(EchoExecutor {
        calls: Arc::new(Mutex::new(Vec::new())),
    }))
    .await;
    let mut client = env.client().await;
    let error = client
        .next_event(Duration::from_millis(20))
        .await
        .unwrap_err();
    assert_eq!(error.code, aish_agent::ERR_TIMEOUT);
    drop(client);
    env.shutdown().await;
}

struct TrajectoryExecutor {
    histories: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl TurnExecutor for TrajectoryExecutor {
    fn model_name(&self) -> String {
        "test-trajectory".into()
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        self.histories.lock().unwrap().push(
            ctx.history
                .iter()
                .map(|message| message.role.clone())
                .collect(),
        );
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::ReasoningStart)
            .await;
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::ReasoningDelta {
                delta: "thinking".into(),
            })
            .await;
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::ReasoningEnd)
            .await;
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::ToolStarted {
                tool_call_id: Some("call-1".into()),
                tool: "bash".into(),
                args_preview: "{\"command\":\"pwd\"}".into(),
                args: json!({"command": "pwd"}),
            })
            .await;
        ctx.sink
            .emit_mapped_event(MappedLlmEvent::ToolCompleted {
                tool_call_id: Some("call-1".into()),
                tool: "bash".into(),
                ok: true,
                args: json!({"command": "pwd"}),
                output_preview: "/work".into(),
                output_full: Some("/work\n".into()),
                output_total_lines: Some(1),
                output_preview_truncated: false,
                output_offload_paths: Vec::new(),
                duration_ms: Some(12),
            })
            .await;
        let assistant_tool_call = ChatMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: "{\"command\":\"pwd\"}".into(),
                provider_metadata: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: Some("thinking".into()),
            cache_control: None,
        };
        Ok(TurnOutcome {
            text: format!("final: {}", ctx.user_text),
            messages: vec![
                assistant_tool_call,
                ChatMessage::tool_result("call-1", "/work\n"),
            ],
            usage: TurnUsage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: 1,
                requests: 1,
            },
        })
    }
}

#[tokio::test]
async fn session_control_history_and_full_trajectory_persist() {
    let histories = Arc::new(Mutex::new(Vec::new()));
    let env = TestEnv::start(Arc::new(TrajectoryExecutor {
        histories: Arc::clone(&histories),
    }))
    .await;
    let mut client = env.client().await;
    let session = client
        .create_session_with(
            "/work",
            Some("alt-model"),
            Some("http://alt"),
            Some("Draft"),
        )
        .await
        .unwrap();
    assert_eq!(session.title.as_deref(), Some("Draft"));
    assert_eq!(session.model, "alt-model");
    client.resume_session(&session.id, None).await.unwrap();

    let started = client
        .prompt(&session.id, "u1", "first", None)
        .await
        .unwrap();
    assert_eq!(started.status.as_str(), "started");
    let events = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::ReasoningStart));
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::ReasoningDelta));
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::ReasoningEnd));
    let tool_completed = events
        .iter()
        .find(|event| event.kind == AgentEventKind::ToolCompleted)
        .expect("tool completed event");
    assert_eq!(tool_completed.data["tool_call_id"], "call-1");
    assert_eq!(tool_completed.data["output_full"], "/work\n");
    assert_eq!(tool_completed.data["duration_ms"], 12);
    let completed = events.last().expect("terminal event");
    assert_eq!(completed.data["usage"]["input_tokens"], 10);
    assert_eq!(completed.data["usage"]["output_tokens"], 5);

    let started = client
        .prompt(&session.id, "u2", "second", None)
        .await
        .unwrap();
    assert_eq!(started.status.as_str(), "started");
    let _ = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    {
        let captured = histories.lock().unwrap();
        assert!(captured[0].is_empty());
        assert_eq!(captured[1], vec!["user", "assistant", "tool", "assistant"]);
    }

    let history = client.history(&session.id, None, Some(50)).await.unwrap();
    let before_undo_seq = history.last_seq;
    assert_eq!(history.messages.len(), 8);
    assert_eq!(history.messages[0].role, "user");
    assert_eq!(history.messages[1].role, "assistant");
    assert_eq!(history.messages[1].tool_calls[0].id, "call-1");
    assert_eq!(history.messages[2].role, "tool");
    assert_eq!(history.messages[2].tool_call_id.as_deref(), Some("call-1"));
    assert_eq!(history.messages[3].role, "assistant");

    let updated = client
        .update_session(
            &session.id,
            Some("Renamed"),
            Some("summary"),
            Some("/other"),
            Some("new-model"),
            Some("http://new"),
        )
        .await
        .unwrap();
    assert_eq!(updated.title.as_deref(), Some("Renamed"));
    assert_eq!(updated.summary.as_deref(), Some("summary"));
    assert_eq!(updated.cwd, "/other");
    assert_eq!(updated.model, "new-model");
    assert_eq!(updated.api_base.as_deref(), Some("http://new"));

    let undo = client.undo(&session.id, 4).await.unwrap();
    assert_eq!(undo.removed_messages, 4);
    assert!(undo.last_seq > before_undo_seq);
    let replayed = client
        .resume_session(&session.id, Some(before_undo_seq))
        .await
        .unwrap();
    assert!(replayed
        .events
        .iter()
        .any(|event| event.kind == AgentEventKind::SessionRewound));
    let history = client.history(&session.id, None, Some(50)).await.unwrap();
    assert_eq!(history.messages.len(), 4);
    assert_eq!(history.total, 4);
    assert!(
        client
            .history(&session.id, Some(2), Some(1))
            .await
            .unwrap()
            .messages[0]
            .seq
            == 1
    );

    assert!(client.delete_session(&session.id).await.unwrap());
    assert!(client.list_sessions().await.unwrap().sessions.is_empty());
    drop(client);
    env.shutdown().await;
}

struct ImageExecutor {
    images: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl TurnExecutor for ImageExecutor {
    fn model_name(&self) -> String {
        "test-image".into()
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        self.images.lock().unwrap().push(ctx.images.clone());
        Ok(TurnOutcome {
            text: "seen".into(),
            messages: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn prompt_images_are_validated_stored_and_replayed() {
    let images = Arc::new(Mutex::new(Vec::new()));
    let env = TestEnv::start(Arc::new(ImageExecutor {
        images: Arc::clone(&images),
    }))
    .await;
    let mut client = env.client().await;
    let session = create_session(&client, "/work").await;
    client.resume_session(&session, None).await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let image = tmp.path().join("shot.png");
    std::fs::write(&image, b"png-bytes").unwrap();
    let image_path = image.to_string_lossy().into_owned();

    let result = client
        .prompt_with_images(&session, "u1", "look", None, vec![image_path.clone()])
        .await
        .unwrap();
    assert_eq!(result.status.as_str(), "started");
    let events = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    let user_event = events
        .iter()
        .find(|event| event.kind == AgentEventKind::UserMessage)
        .expect("user message");
    assert_eq!(user_event.data["images"][0], image_path);
    assert_eq!(
        images.lock().unwrap().as_slice(),
        &[vec![image_path.clone()]]
    );

    let history = client.history(&session, None, Some(20)).await.unwrap();
    let user_message = &history.messages[0];
    assert!(user_message.content.iter().any(
        |part| matches!(part, aish_agent::MessagePart::Image { path } if path == &image_path)
    ));
    let bad = client
        .prompt_with_images(&session, "u2", "bad", None, vec!["/missing.png".into()])
        .await
        .unwrap_err();
    assert_eq!(bad.code, aish_agent::ERR_INVALID_PARAMS);
    drop(client);
    env.shutdown().await;
}

struct InteractionExecutor;

#[async_trait]
impl TurnExecutor for InteractionExecutor {
    fn model_name(&self) -> String {
        "test-interaction".into()
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        let response = ctx
            .sink
            .request_interaction(InteractionRequest {
                kind: "ask_user".into(),
                payload: json!({
                    "kind": "ask_user",
                    "prompt": "pick one",
                    "options": [{"value": "a", "label": "A"}],
                }),
            })
            .await?;
        Ok(TurnOutcome {
            text: response["selected"]["value"]
                .as_str()
                .unwrap_or("cancelled")
                .to_string(),
            messages: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn interaction_reply_is_broadcast_and_single_winner() {
    let env = TestEnv::start(Arc::new(InteractionExecutor)).await;
    let mut client = env.client().await;
    let session = create_session(&client, "/work").await;
    client.resume_session(&session, None).await.unwrap();
    let _ = client.prompt(&session, "u1", "ask me", None).await.unwrap();
    let events = collect_until_kind(&mut client, AgentEventKind::InteractionRequested).await;
    let request = events
        .iter()
        .find(|event| event.kind == AgentEventKind::InteractionRequested)
        .unwrap()
        .data["request"]
        .clone();
    let request_id = request["id"].as_str().unwrap().to_string();
    assert_eq!(request["kind"], "question");
    let pending = client.resume_session(&session, None).await.unwrap();
    assert!(pending
        .pending_requests
        .iter()
        .any(|request| request.id == request_id));

    let wrong = client
        .approval_reply(&session, &request_id, ApprovalDecision::Approve)
        .await
        .unwrap_err();
    assert_eq!(wrong.code, aish_agent::ERR_INVALID_PARAMS);

    let reply = client
        .interaction_reply(
            &session,
            &request_id,
            json!({"selected": {"value": "a", "label": "A"}}),
        )
        .await
        .unwrap();
    assert_eq!(reply.state, RequestState::Resolved);
    assert_eq!(reply.response["selected"]["value"], "a");
    let conflict = client
        .interaction_reply(&session, &request_id, json!({"text": "late"}))
        .await
        .unwrap_err();
    assert_eq!(conflict.code, aish_agent::ERR_CONFLICT);
    let events = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    assert!(events.iter().any(|event| {
        event.kind == AgentEventKind::AssistantMessage && event.data["text"] == "a"
    }));
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::InteractionResolved));
    drop(client);
    env.shutdown().await;
}

#[tokio::test]
async fn external_session_owner_is_connection_bound_and_queue_is_manageable() {
    let env = TestEnv::start(Arc::new(EchoExecutor {
        calls: Arc::new(Mutex::new(Vec::new())),
    }))
    .await;
    let owner = env.client().await;
    let other = env.client().await;
    owner
        .register_external_session(Some("owned"), "/work", "test-echo", None)
        .await
        .unwrap();
    let conflict = other
        .register_external_session(Some("owned"), "/work", "test-echo", None)
        .await
        .unwrap_err();
    assert_eq!(conflict.code, aish_agent::ERR_CONFLICT);
    let unauthorized = other
        .publish_event(
            "owned",
            AgentEventKind::UserMessage,
            json!({"text": "hijack"}),
        )
        .await
        .unwrap_err();
    assert_eq!(unauthorized.code, aish_agent::ERR_UNAUTHORIZED);
    let unauthorized = other.delete_session("owned").await.unwrap_err();
    assert_eq!(unauthorized.code, aish_agent::ERR_UNAUTHORIZED);
    let unauthorized = other
        .update_session("owned", Some("hijack"), None, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(unauthorized.code, aish_agent::ERR_UNAUTHORIZED);
    let unauthorized = other.cancel_input("owned", "queued").await.unwrap_err();
    assert_eq!(unauthorized.code, aish_agent::ERR_UNAUTHORIZED);
    let tmp = tempfile::tempdir().unwrap();
    let image = tmp.path().join("shot.png");
    std::fs::write(&image, b"png").unwrap();
    let invalid = owner
        .prompt_with_images(
            "owned",
            "img",
            "look",
            None,
            vec![image.to_string_lossy().into_owned()],
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.code, aish_agent::ERR_INVALID_PARAMS);
    assert!(owner.delete_session("owned").await.unwrap());
    drop((owner, other));
    env.shutdown().await;
}

#[tokio::test]
async fn queued_inputs_can_be_listed_cancelled_and_promoted_in_order() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let env = TestEnv::start(Arc::new(GateExecutor {
        started: started_tx,
        release: Arc::clone(&release),
        calls: Arc::clone(&calls),
    }))
    .await;
    let mut client = env.client().await;
    let session = create_session(&client, "/work").await;
    client.resume_session(&session, None).await.unwrap();
    let first = client.prompt(&session, "u1", "first", None).await.unwrap();
    assert_eq!(first.status.as_str(), "started");
    assert_eq!(started_rx.recv().await.unwrap(), "first");

    let second = client
        .prompt(&session, "u2", "cancelled", None)
        .await
        .unwrap();
    assert_eq!(second.status.as_str(), "queued");
    let third = client.prompt(&session, "u3", "third", None).await.unwrap();
    assert_eq!(third.status.as_str(), "queued");
    let inputs = client.inputs(&session).await.unwrap().inputs;
    assert_eq!(inputs.len(), 3);
    assert!(inputs
        .iter()
        .any(|input| input.input_id == "u1" && input.state == aish_agent::InputState::Running));
    assert!(inputs
        .iter()
        .any(|input| input.input_id == "u2" && input.state == aish_agent::InputState::Queued));

    assert!(client.cancel_input(&session, "u2").await.unwrap().cancelled);
    assert!(!client.cancel_input(&session, "u2").await.unwrap().cancelled);
    let inputs = client.inputs(&session).await.unwrap().inputs;
    assert!(inputs
        .iter()
        .any(|input| input.input_id == "u2" && input.state == aish_agent::InputState::Cancelled));

    release.notify_one();
    let events = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    assert!(events
        .iter()
        .any(|event| event.kind == AgentEventKind::InputCancelled));
    assert_eq!(started_rx.recv().await.unwrap(), "third");
    release.notify_one();
    let _ = collect_until_kind(&mut client, AgentEventKind::TurnCompleted).await;
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &["first".to_string(), "third".to_string()]
    );
    drop(client);
    env.shutdown().await;
}

struct ConfigPathExecutor {
    config_path: PathBuf,
}

#[async_trait]
impl TurnExecutor for ConfigPathExecutor {
    fn model_name(&self) -> String {
        "configured-model".into()
    }

    fn config_path(&self) -> Option<PathBuf> {
        Some(self.config_path.clone())
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome {
            text: format!("echo: {}", ctx.user_text),
            messages: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn control_apis_read_update_and_sanitize_config() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.yaml");
    std::fs::write(
        &config_path,
        "model: old-model\napi_base: http://old.example\ntemperature: 0.7\n",
    )
    .unwrap();
    let env = TestEnv::start(Arc::new(ConfigPathExecutor {
        config_path: config_path.clone(),
    }))
    .await;
    let client = env.client().await;

    let info = client.config_get().await.unwrap();
    assert_eq!(info.model, "old-model");
    assert_eq!(info.api_base, "http://old.example");
    assert!(!info.api_key_set);
    assert_eq!(info.api, "auto");

    let updated = client
        .config_update(ConfigUpdateParams {
            model: Some("new-model".into()),
            api_base: Some("http://new.example".into()),
            api_key: Some("secret-key".into()),
            api: Some("openai-completions".into()),
            temperature: Some(0.2),
            max_tokens: Some(32768),
            max_tokens_clear: false,
        })
        .await
        .unwrap();
    assert_eq!(updated.model, "new-model");
    assert_eq!(updated.api_base, "http://new.example");
    assert!(updated.api_key_set);
    assert_eq!(updated.api, "openai-completions");
    assert_eq!(updated.temperature, 0.2);
    assert_eq!(updated.max_tokens, Some(32768));
    let raw = std::fs::read_to_string(&config_path).unwrap();
    assert!(raw.contains("new-model"));
    assert!(raw.contains("secret-key"));

    let cleared = client
        .config_update(ConfigUpdateParams {
            max_tokens_clear: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(cleared.max_tokens, None);
    let invalid = client
        .config_update(ConfigUpdateParams {
            api: Some("not-a-protocol".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(invalid.code, aish_agent::ERR_INVALID_PARAMS);

    let skills = client.list_skills().await.unwrap();
    for skill in skills.skills {
        assert!(!skill.name.is_empty());
    }
    let mcp = client.list_mcp().await.unwrap();
    assert!(mcp.enabled);
    assert!(mcp.servers.is_empty());
    let policy = client.policy_get().await.unwrap();
    assert!(policy.get("rules").is_some_and(|rules| rules.is_array()));

    drop(client);
    env.shutdown().await;
}

#[tokio::test]
async fn external_tool_events_persist_canonical_history() {
    let env = TestEnv::start(Arc::new(EchoExecutor {
        calls: Arc::new(Mutex::new(Vec::new())),
    }))
    .await;
    let owner = env.client().await;
    let session = owner
        .register_external_session(None, "/work", "test-echo", None)
        .await
        .unwrap();
    owner
        .publish_event(
            &session.id,
            AgentEventKind::UserMessage,
            json!({"text": "run pwd"}),
        )
        .await
        .unwrap();
    owner
        .publish_event(
            &session.id,
            AgentEventKind::ToolStarted,
            json!({
                "turn_id": "t1",
                "tool_call_id": "call-1",
                "tool": "bash",
                "args": {"command": "pwd"},
            }),
        )
        .await
        .unwrap();
    owner
        .publish_event(
            &session.id,
            AgentEventKind::ToolCompleted,
            json!({
                "turn_id": "t1",
                "tool_call_id": "call-1",
                "tool": "bash",
                "ok": true,
                "output_full": "/work",
            }),
        )
        .await
        .unwrap();
    owner
        .publish_event(
            &session.id,
            AgentEventKind::AssistantMessage,
            json!({"turn_id": "t1", "text": "done"}),
        )
        .await
        .unwrap();
    let history = owner.history(&session.id, None, Some(20)).await.unwrap();
    let roles: Vec<_> = history.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    assert_eq!(history.messages[1].tool_calls[0].id, "call-1");
    assert_eq!(
        history.messages[1].tool_calls[0].arguments,
        "{\"command\":\"pwd\"}"
    );
    assert_eq!(history.messages[2].tool_call_id.as_deref(), Some("call-1"));
    assert!(matches!(
        history.messages[2].content.first(),
        Some(aish_agent::MessagePart::Text { text }) if text == "/work"
    ));
    drop(owner);
    env.shutdown().await;
}
