//! The proactive planner over a real HTTP transport.
//!
//! Asserts the request shape the agent-context contract requires: tool-less
//! control plane, `<state>`/`<signal>` only in the final user turn, no
//! execution tools, and real repair messages when the control-plane tool
//! payload is invalid.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use aish_llm::{ChatMessage, LlmSession};
use aish_shell::board_proactive::{parse_reply, plan, ProactiveHostContext, PROACTIVE_TOOL};
use aish_supervisor::domain::{Actor, ThreadKey, Trigger, TriggerKind};
use aish_supervisor::proactive::{
    CategoryPolicy, ProactiveCategory, ProactiveDecision, ProactiveDepth, ProactiveFeedback,
    ProactiveFeedbackKind, ProactiveLogEntry, ProactiveMode, ProactiveOutcome, ProactivePolicy,
    ProactiveSignal, ProactiveState, ProactiveVerdict, SlowJudgePolicy,
};
use aish_supervisor::watch::{WatchBreach, WatchItem, WatchKind, WatchSpec};
use aish_supervisor::Supervisor;

struct Provider {
    base: String,
    bodies: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
}

impl Provider {
    fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback provider");
        let port = listener.local_addr().expect("provider address").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let captured = Arc::clone(&bodies);
        let stop = Arc::clone(&shutdown);
        std::thread::spawn(move || {
            let mut queue = responses.into_iter();
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let body = read_request_body(&mut stream);
                        captured.lock().push(body);
                        let (status, payload) = match queue.next() {
                            Some(reply) => (200u16, reply),
                            None => (
                                500,
                                "{\"error\":{\"message\":\"no scripted reply left\"}}".to_string(),
                            ),
                        };
                        let http = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(http.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}/v1"),
            bodies,
            shutdown,
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().clone()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

fn read_request_body(stream: &mut std::net::TcpStream) -> String {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return String::new();
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body);
    String::from_utf8_lossy(&body).to_string()
}

fn completion(content: &str) -> String {
    serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 40, "completion_tokens": 12, "total_tokens": 52},
    })
    .to_string()
}

fn tool_completion(name: &str, arguments: serde_json::Value) -> String {
    serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call-1",
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()},
                }],
            },
            "finish_reason": "tool_calls",
        }],
        "usage": {"prompt_tokens": 40, "completion_tokens": 12, "total_tokens": 52},
    })
    .to_string()
}

fn session(provider: &Provider) -> LlmSession {
    LlmSession::new(&provider.base, "test-key", "mock-model", None, None)
}

fn host_context() -> ProactiveHostContext {
    ProactiveHostContext {
        now: 100,
        ..Default::default()
    }
}

fn populated_context(signal: &ProactiveSignal) -> ProactiveHostContext {
    let mut state = ProactiveState::default();
    state.feedback.push(ProactiveFeedback {
        signal_id: "ps-old".into(),
        category: ProactiveCategory::Watch,
        subject: "old subject".into(),
        kind: ProactiveFeedbackKind::NotNow,
        at: 80,
    });
    let decision = ProactiveDecision {
        signal_id: "ps-old".into(),
        category: ProactiveCategory::Watch,
        verdict: ProactiveVerdict::Silent,
        depth: ProactiveDepth::Notify,
        reason: "earlier reason".into(),
        evidence: Vec::new(),
        dedupe_key: "watch:old".into(),
        suppressed_by: None,
        evaluated_at: 80,
        next_check_at: 0,
        expires_at: 0,
    };
    let mut recent_log = vec![ProactiveLogEntry {
        seq: 1,
        signal_id: "ps-old".into(),
        category: ProactiveCategory::Watch,
        decision,
        action: None,
        outcome: ProactiveOutcome::Logged,
        created_at: 80,
    }];
    recent_log.push(ProactiveLogEntry {
        seq: 2,
        signal_id: signal.id.clone(),
        category: ProactiveCategory::Watch,
        decision: ProactiveDecision {
            signal_id: signal.id.clone(),
            category: ProactiveCategory::Watch,
            verdict: ProactiveVerdict::Act,
            depth: ProactiveDepth::Notify,
            reason: "policy allows".into(),
            evidence: signal.evidence.summary(),
            dedupe_key: signal.dedupe_key(),
            suppressed_by: None,
            evaluated_at: signal.observed_at,
            next_check_at: 0,
            expires_at: 0,
        },
        action: None,
        outcome: ProactiveOutcome::Queued,
        created_at: signal.observed_at,
    });
    ProactiveHostContext {
        state,
        recent_log,
        now: signal.observed_at + 50,
    }
}

fn policy() -> ProactivePolicy {
    let mut categories = BTreeMap::new();
    categories.insert(
        ProactiveCategory::Watch,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Notify,
            cooldown_secs: 300,
            hourly_cap: 4,
            daily_cap: 20,
            allow_auto_ticket: false,
        },
    );
    ProactivePolicy {
        mode: ProactiveMode::Active,
        categories,
        quiet_hours: None,
        max_open_cards: 1,
        slow_judge: SlowJudgePolicy {
            enabled: true,
            budget_per_hour: 10,
            temperature: 0.2,
            max_tokens: 4096,
        },
        digest_window_secs: 0,
        digest_max_items: 8,
    }
}

fn signal() -> ProactiveSignal {
    let breach = WatchBreach {
        id: "disk".to_string(),
        name: "disk usage".to_string(),
        value: "95%".to_string(),
        limit: "90%".to_string(),
        above: true,
    };
    ProactiveSignal::watch_breach(&breach, 100)
}

fn board() -> (
    aish_supervisor::View,
    Vec<WatchItem>,
    Vec<aish_supervisor::hub::HubSession>,
) {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        id: "h1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "rotate the staging token".to_string(),
        thread: ThreadKey("th-1".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    let spec = WatchSpec::new("disk", "disk usage", WatchKind::Disk, "%", 90.0, true);
    let watches = vec![WatchItem::sample(&spec, 95.0, 100)];
    (supervisor.view(), watches, supervisor.sessions_overview())
}

#[tokio::test]
async fn the_proactive_request_is_tool_less_and_state_is_in_the_tail() {
    let provider = Provider::start(vec![tool_completion(
        PROACTIVE_TOOL,
        serde_json::json!({
            "decision": "act",
            "depth": "notify",
            "rationale": "disk is above its line",
            "evidence": ["watch disk (disk usage): 95% >= 90%"],
            "message": "disk is at 95%"
        }),
    )]);
    let base = session(&provider);
    let (view, watches, sessions) = board();
    let history = vec![
        ChatMessage::user("earlier user line"),
        ChatMessage::assistant("earlier answer"),
    ];
    let reply = plan(
        &base,
        &signal(),
        &policy(),
        &populated_context(&signal()),
        &history,
        &view,
        &watches,
        &sessions,
        "Preference: never disturb during meetings.",
    )
    .await
    .expect("mock provider answered");

    assert_eq!(reply.verdict, ProactiveVerdict::Act);
    assert_eq!(reply.depth, ProactiveDepth::Notify);
    assert_eq!(reply.message, "disk is at 95%");

    let captured = provider.bodies();
    let body = &captured[0];
    let parsed: serde_json::Value = serde_json::from_str(body).expect("request JSON");
    let messages = parsed["messages"].as_array().expect("messages");
    assert_eq!(messages[0]["role"], "system");
    assert!(
        messages[1]["content"]
            .as_str()
            .is_some_and(|text| text == "earlier user line"),
        "history user is only the user's line"
    );
    assert!(
        !messages[1]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("<state>"),
        "history user must not carry observations"
    );
    let last = messages.last().expect("current turn");
    assert_eq!(last["role"], "user");
    let blocks = last["content"].as_array().expect("content blocks");
    assert_eq!(blocks.len(), 2);
    let state = blocks[0]["text"].as_str().expect("state text");
    let signal = blocks[1]["text"].as_str().expect("signal text");
    assert!(state.starts_with("<state>") && state.contains("Proactive policy:"));
    assert!(state.contains("never disturb during meetings"));
    assert!(
        state.contains("Recent proactive decisions")
            && state.contains("earlier reason")
            && state.contains("User feedback summary")
            && state.contains("old subject")
            && state.contains("not_now"),
        "host state must carry recent decisions and feedback: {state}"
    );
    assert!(
        !state.contains("outcome=Queued") && !state.contains("policy allows"),
        "the slow judge must not see its own queued request as a prior decision: {state}"
    );
    assert!(
        state.contains("current local time") && state.contains("quiet hours"),
        "host state must carry local time and quiet hours: {state}"
    );
    assert!(signal.starts_with("<signal>") && signal.contains("Signal id: ps-"));
    assert!(signal.contains("Dedupe key: watch:"));

    let tools = parsed["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 1, "only the control-plane tool is declared");
    assert_eq!(tools[0]["function"]["name"], PROACTIVE_TOOL);
    assert!(!body.contains("bash_exec"), "no execution tool: {body}");
    assert!(!body.contains("read_file"), "no execution tool: {body}");
    assert!(
        body.contains("\"max_completion_tokens\"") || body.contains("\"max_tokens\""),
        "a bounded output budget is sent"
    );
}

#[tokio::test]
async fn configured_slow_judge_sampling_reaches_the_provider_request() {
    let provider = Provider::start(vec![tool_completion(
        PROACTIVE_TOOL,
        serde_json::json!({
            "decision": "silent",
            "depth": "observe",
            "rationale": "nothing worth interrupting for",
            "evidence": []
        }),
    )]);
    let base = session(&provider);
    let (view, watches, sessions) = board();
    let mut configured = policy();
    configured.slow_judge.temperature = 0.7;
    configured.slow_judge.max_tokens = 1024;
    let reply = plan(
        &base,
        &signal(),
        &configured,
        &host_context(),
        &[],
        &view,
        &watches,
        &sessions,
        "",
    )
    .await
    .expect("mock provider answered");
    assert_eq!(reply.verdict, ProactiveVerdict::Silent);

    let captured = provider.bodies();
    let parsed: serde_json::Value = serde_json::from_str(&captured[0]).expect("request JSON");
    assert_eq!(
        parsed["temperature"],
        serde_json::json!(0.7),
        "configured slow_judge temperature is sent"
    );
    assert_eq!(
        parsed["max_completion_tokens"],
        serde_json::json!(1024),
        "configured slow_judge max_tokens is sent"
    );
}

#[tokio::test]
async fn an_invalid_tool_reply_is_repaired_with_a_paired_tool_result() {
    let provider = Provider::start(vec![
        tool_completion(
            PROACTIVE_TOOL,
            serde_json::json!({
                "decision": "act",
                "depth": "ask",
                "rationale": "disk is filling",
                "evidence": []
            }),
        ),
        tool_completion(
            PROACTIVE_TOOL,
            serde_json::json!({
                "decision": "act",
                "depth": "ask",
                "rationale": "disk is filling",
                "evidence": ["watch disk (disk usage): 95% >= 90%"],
                "task": "clean old build artifacts",
                "acceptance": ["disk usage is below 80%"]
            }),
        ),
    ]);
    let base = session(&provider);
    let (view, watches, sessions) = board();
    let reply = plan(
        &base,
        &signal(),
        &policy(),
        &host_context(),
        &[],
        &view,
        &watches,
        &sessions,
        "",
    )
    .await
    .expect("repaired reply parses");
    assert_eq!(reply.depth, ProactiveDepth::Ask);
    assert_eq!(reply.task.as_deref(), Some("clean old build artifacts"));

    let captured = provider.bodies();
    assert_eq!(captured.len(), 2, "one repair round");
    let second: serde_json::Value = serde_json::from_str(&captured[1]).expect("second body");
    let messages = second["messages"].as_array().expect("messages");
    let assistant = messages
        .iter()
        .find(|message| message["role"] == "assistant" && message.get("tool_calls").is_some())
        .expect("assistant tool call replayed");
    let call_id = assistant["tool_calls"][0]["id"].as_str().expect("call id");
    let tool = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool error result");
    assert_eq!(
        tool["tool_call_id"], call_id,
        "tool result id pairs the call"
    );
    let content = tool["content"].as_str().expect("tool result content");
    let result: serde_json::Value = serde_json::from_str(content).expect("tool result JSON");
    assert_eq!(
        result["ok"], false,
        "the repair result reports the real failure"
    );
}

#[tokio::test]
async fn a_plain_json_reply_is_accepted_when_tools_are_unavailable() {
    let provider = Provider::start(vec![completion(
        r#"{"decision":"silent","depth":"observe","rationale":"nothing worth interrupting for","evidence":[]}"#,
    )]);
    let base = session(&provider);
    let (view, watches, sessions) = board();
    let reply = plan(
        &base,
        &signal(),
        &policy(),
        &host_context(),
        &[],
        &view,
        &watches,
        &sessions,
        "",
    )
    .await
    .expect("JSON fallback parses");
    assert_eq!(reply.verdict, ProactiveVerdict::Silent);
    assert!(parse_reply("prose is not a decision").is_err());
}
