//! The model-facing reply path over a real transport: the autonomous review
//! round and the conversational planner, which share one validator.
//!
//! The unit tests in `aish_shell::board_review` and `aish_shell::board_brain`
//! cover the policy: which rows are reviewable, what the budget spends, what the
//! prompt may contain, and how a reply shape is accepted or refused. What they
//! cannot cover is the join: a real HTTP request assembled from a real ticket
//! projection, the real reply parser, and the real supervisor commands a verdict
//! turns into. That join is where a "no tools" claim or an "idempotent" claim
//! would quietly stop being true.
//!
//! So this file runs the whole path against a loopback provider that answers with
//! canned JSON, exactly as a model would, and asserts what the shipped binary
//! would then do: ticket ids, dependency edges, released dependents, and the fact
//! that a second round on one card changes nothing.
//!
//! The provider is a plain `TcpListener` on 127.0.0.1 — no network, no key, no
//! model — and every request body is captured so the prompt itself is assertable.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use aish_llm::{ChatMessage, ContentBlock, MessageContent, ToolCall};
use aish_shell::board_review::{
    apply, review, Budget, ReviewEvent, ReviewKind, ReviewLedger, ReviewReply, ReviewSink,
};
use aish_supervisor::domain::{Actor, Report, ReportState, ThreadKey, Trigger, TriggerKind};
use aish_supervisor::stage::{PersonAction, Stage};
use aish_supervisor::{PlanStep, Supervisor};

/// A loopback provider that answers each request from a script.
///
/// Bodies are captured in order, so a test can assert both what the model was
/// asked and what the supervisor then did with the answer. The script never
/// rewinds: a request past its end answers 500, which is the honest response to
/// "we only agreed on two rounds" — an infinite loop would show up as a stalled
/// test rather than a silent pass.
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

    /// The request bodies the provider was handed, oldest first.
    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().clone()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

/// Read one HTTP request and return its body.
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

/// One OpenAI-shaped completion carrying `content`.
///
/// The reply is the model's whole answer: `content` is the JSON object a review
/// round has to parse, so a test can state a verdict as text instead of building
/// a `ReviewReply` itself.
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

/// One OpenAI-shaped completion whose assistant turn calls `name` with
/// `arguments` (a JSON object, stringified the way providers send it).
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
                    "function": {
                        "name": name,
                        "arguments": arguments.to_string(),
                    }
                }],
            },
            "finish_reason": "tool_calls",
        }],
        "usage": {"prompt_tokens": 40, "completion_tokens": 12, "total_tokens": 52},
    })
    .to_string()
}

fn session(provider: &Provider) -> aish_llm::LlmSession {
    aish_llm::LlmSession::new(&provider.base, "test-key", "mock-model", None, None)
}

fn trigger(id: &str, text: &str, thread: &str) -> Trigger {
    Trigger {
        id: id.to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: text.to_string(),
        thread: ThreadKey(thread.to_string()),
        acceptance: Vec::new(),
        at: 0,
    }
}

/// Run `ticket` to `ready` with `summary`, draining queued effects first so the
/// state matches what the runtime leaves between turns.
fn finish(supervisor: &Supervisor, ticket: &str, summary: &str) {
    while supervisor.next_effect().is_some() {}
    assert!(
        supervisor.assignment_started(ticket, false),
        "a worker slot must be free for {ticket}"
    );
    supervisor
        .report(
            ticket,
            Report {
                state: ReportState::Ready,
                summary: summary.to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report accepted");
}

/// The review event the panel would build for `ticket` right now.
fn event_for(supervisor: &Supervisor, ticket: &str, generation: u8) -> ReviewEvent {
    let view = supervisor.view();
    let row = view
        .rows()
        .iter()
        .find(|row| row.id == ticket)
        .expect("ticket is on the board");
    ReviewEvent::for_row(row, 1, generation).expect("the row is reviewable")
}

fn step(id: &str, prompt: &str, depends_on: &[&str]) -> PlanStep {
    PlanStep {
        id: id.to_string(),
        title: format!("step {id}"),
        prompt: prompt.to_string(),
        depends_on: depends_on.iter().map(|dep| (*dep).to_string()).collect(),
        priority: 1,
        acceptance: Vec::new(),
    }
}

#[tokio::test]
async fn a_review_round_over_http_parses_a_dependency_plan_and_creates_it_once() {
    let plan = serde_json::json!({
        "message": "staging is rotaged; prod still needs the same, back up first",
        "accept": true,
        "steps": [
            {"id": "backup", "title": "back up prod secret", "prompt": "copy the prod secret to /tmp/bk",
             "depends_on": [], "priority": 2, "acceptance": []},
            {"id": "rotate", "title": "rotate prod token", "prompt": "rotate the prod token and restart the pod",
             "depends_on": ["backup"], "priority": 2, "acceptance": ["prod health endpoint answers 200"]},
        ],
    })
    .to_string();
    let provider = Provider::start(vec![completion(&plan)]);
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "rotate the staging token", "th-1"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(
        &supervisor,
        &ticket,
        "rotated the staging token and updated deploy.yaml",
    );

    let event = event_for(&supervisor, &ticket, 0);
    assert_eq!(event.kind, ReviewKind::Completed);
    assert_eq!(event.goal, "rotate the staging token");

    let view = supervisor.view();
    let watches: Vec<aish_supervisor::watch::WatchItem> = Vec::new();
    let sessions = supervisor.sessions_overview();
    let base = session(&provider);
    let history = vec![
        ChatMessage::user("rotate the staging token"),
        ChatMessage::assistant("on it"),
    ];
    let reply = review(&base, &event, &history, &view, &watches, &sessions, "")
        .await
        .expect("the mock provider answered");

    // What the model actually received: the card, the goal, the agenda row, the
    // session row — and nothing about the worker's execution.
    let captured = provider.bodies();
    let body = &captured[0];
    assert!(
        body.contains("Bounded worker final report"),
        "prompt has a card section"
    );
    assert!(
        body.contains("rotated the staging token and updated deploy.yaml"),
        "the card's own words reach the model"
    );
    assert!(
        body.contains("rotate the staging token"),
        "the goal arrives"
    );
    assert!(body.contains(&ticket), "the agenda names the ticket");
    assert!(
        body.contains("<state>"),
        "the live state is a distinct block"
    );
    assert!(
        body.contains("<review>"),
        "the review packet is a distinct block"
    );
    assert!(body.contains("Sessions (id, lifecycle, result card)"));
    assert!(
        body.contains("\"tools\"") && body.contains("review_reply"),
        "the reviewer declares its control-plane tool: {body}"
    );
    assert!(
        !body.contains("bash_exec"),
        "no execution reaches the reviewer: {body}"
    );

    // What the supervisor does with it.
    assert!(reply.accept);
    assert_eq!(reply.steps().len(), 2);
    assert_eq!(reply.steps()[1].depends_on, vec!["backup".to_string()]);

    let mut ledger = ReviewLedger::new();
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(outcome.accepted, "lines: {:?}", outcome.lines);
    assert_eq!(outcome.created.len(), 2);
    for id in &outcome.created {
        assert!(id.starts_with("tk-plan-"), "content-addressed id: {id}");
    }
    let view = supervisor.view();
    let reviewed = view
        .rows()
        .iter()
        .find(|row| row.id == ticket)
        .expect("row");
    assert_eq!(reviewed.stage, Stage::Ended, "acceptance ends the ticket");
    let rotate = view
        .rows()
        .iter()
        .find(|row| row.id == outcome.created[1])
        .expect("the dependent step is a ticket");
    assert_eq!(
        rotate.waiting_on,
        vec![outcome.created[0].clone()],
        "the edge survives the round trip: {:?}",
        view.rows()
    );

    // Replaying the same verdict — a restarted panel, a re-read card — creates
    // nothing: the plan ids are content-addressed and the ticket is already over.
    let replay = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(replay.created.is_empty(), "no second set of tickets");
    assert!(
        replay.lines.iter().any(|line| line.contains("已在板上")),
        "the replay says so instead of claiming new work: {:?}",
        replay.lines
    );
    assert_eq!(supervisor.view().rows().len(), 3, "ticket + two steps");
}

#[tokio::test]
async fn a_review_tool_call_is_parsed_over_http() {
    let provider = Provider::start(vec![tool_completion(
        "review_reply",
        serde_json::json!({
            "message": "the card evidences the goal",
            "accept": true,
            "acceptance": [],
            "steps": [],
        }),
    )]);
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "rotate the staging token", "th-1"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "rotated the staging token");
    let event = event_for(&supervisor, &ticket, 0);
    let view = supervisor.view();
    let sessions = supervisor.sessions_overview();
    let base = session(&provider);

    let reply = review(&base, &event, &[], &view, &[], &sessions, "")
        .await
        .expect("the review tool call is the verdict");

    assert!(reply.accept, "the tool payload carries the verdict");
    assert_eq!(reply.reply.message, "the card evidences the goal");
    assert_eq!(reply.criteria.len(), 0, "the ticket listed no criteria");
    let bodies = provider.bodies();
    assert_eq!(bodies.len(), 1, "one review call");
    assert!(
        bodies[0].contains("review_reply") && bodies[0].contains("\"tools\""),
        "the reviewer declared the control-plane tool"
    );
    assert!(
        bodies[0].contains("\"temperature\":0.2")
            && bodies[0].contains("\"max_completion_tokens\":8192"),
        "the review round runs cold and bounded: {}",
        bodies[0]
    );
}

#[tokio::test]
async fn two_rounds_over_http_reject_then_accept_with_a_follow_up() {
    // Round 1: the card does not meet the goal, so the session goes back.
    let rejected = serde_json::json!({
        "message": "a helper is not the test that was asked for; write the test",
        "accept": false,
        "steps": [],
    })
    .to_string();
    // Round 2: the new card is accepted and leaves one verification step.
    let accepted = serde_json::json!({
        "message": "the test is there; verify it against main before closing",
        "accept": true,
        "steps": [
            {"id": "verify", "title": "verify on main", "prompt": "run the new test on main",
             "depends_on": [], "priority": 1, "acceptance": []},
        ],
    })
    .to_string();
    let provider = Provider::start(vec![completion(&rejected), completion(&accepted)]);
    let base = session(&provider);

    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "write the parser test", "th-1"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "wrote a helper function");

    let mut ledger = ReviewLedger::new();
    let watches: Vec<aish_supervisor::watch::WatchItem> = Vec::new();

    // --- round 1: the panel's idle check picks the finished card -------------
    let first = ledger
        .next(&supervisor.view(), 10)
        .expect("an autonomous round is due");
    assert_eq!(first.ticket, ticket);
    assert_eq!(first.generation, 0);
    // A 2 Hz tick must not start a second round for the same card.
    assert!(ledger.next(&supervisor.view(), 11).is_none());
    assert_eq!(ledger.rounds(), 1);

    let view = supervisor.view();
    let sessions = supervisor.sessions_overview();
    let reply = review(&base, &first, &[], &view, &watches, &sessions, "")
        .await
        .expect("rejection round answered");
    assert!(!reply.accept);
    let outcome = apply(&first, &reply, &supervisor, &mut ledger);
    assert!(
        outcome.returned,
        "the session went back: {:?}",
        outcome.lines
    );
    assert!(outcome.created.is_empty());
    let row = supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.id == ticket)
        .expect("row")
        .clone();
    assert_ne!(row.stage, Stage::Ended, "rejected work stays open");
    // The card is still `ready`, so the board still shows it as awaiting review
    // until the worker reports again — the hand-back is a new input, not a
    // rewrite of the old result.
    assert_eq!(row.stage, Stage::Person(PersonAction::Review));
    assert!(
        supervisor.has_person_input(&ticket),
        "the instruction rides the reserved slot, like any typed message"
    );

    // --- the worker reports again, with new words ---------------------------
    // The runtime would drain the delivery first; `finish` does the same.
    finish(&supervisor, &ticket, "wrote the parser test and it passes");

    // --- round 2: a new card is a new event, and the cap still holds --------
    let second = ledger
        .next(&supervisor.view(), 20)
        .expect("the new card is due");
    assert_eq!(second.ticket, ticket);
    assert_ne!(
        second.key, first.key,
        "a different card is a different event"
    );
    assert_eq!(ledger.ticket_rounds(&ticket), 2);

    let view = supervisor.view();
    let sessions = supervisor.sessions_overview();
    let reply = review(&base, &second, &[], &view, &watches, &sessions, "")
        .await
        .expect("acceptance round answered");
    assert!(reply.accept);
    let outcome = apply(&second, &reply, &supervisor, &mut ledger);
    assert!(outcome.accepted);
    assert_eq!(outcome.created.len(), 1);
    assert_eq!(ledger.generation_of(&outcome.created[0]), 1);
    assert_eq!(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == ticket)
            .expect("row")
            .stage,
        Stage::Ended
    );

    // --- and no third round, ever, on this ticket ---------------------------
    finish(&supervisor, &outcome.created[0], "the test passes on main");
    assert!(
        ledger.next(&supervisor.view(), 30).is_some(),
        "the follow-up is reviewable like any other ticket"
    );
    assert!(
        ledger.next(&supervisor.view(), 31).is_none(),
        "and it is the only card left: one round per card, not two"
    );

    // Both requests carried the same session: the reviewer works on the
    // supervisor's own sub-session, so a second round is not a second shell.
    let bodies = provider.bodies();
    assert_eq!(bodies.len(), 2, "exactly two model calls");
    assert!(bodies[0].contains("wrote a helper function"));
    assert!(bodies[1].contains("wrote the parser test and it passes"));
}

#[tokio::test]
async fn the_prompt_stays_inside_every_budget_with_a_crowded_board() {
    let provider = Provider::start(vec![completion(
        r#"{"message":"nothing follows","accept":true,"steps":[]}"#,
    )]);
    let supervisor = Supervisor::new();
    // Forty tickets, each with a long goal: the agenda section must be capped,
    // not allowed to grow with the board.
    for n in 0..40 {
        supervisor.receive(&trigger(
            &format!("h{n}"),
            &format!("task {n} {}", "detail ".repeat(200)),
            &format!("th-{n}"),
        ));
    }
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(
        &supervisor,
        &ticket,
        &"the worker wrote a long report. ".repeat(800),
    );
    let event = event_for(&supervisor, &ticket, 0);
    // Real history messages: the conversation projection is bounded before it
    // reaches the reviewer, so this list cannot blow the prompt.
    let history = vec![
        ChatMessage::user("something"),
        ChatMessage::assistant("done"),
    ];

    let view = supervisor.view();
    let sessions = supervisor.sessions_overview();
    let watches: Vec<aish_supervisor::watch::WatchItem> = Vec::new();
    let base = session(&provider);
    let reply = review(&base, &event, &history, &view, &watches, &sessions, "")
        .await
        .expect("the round still runs under pressure");
    assert!(reply.accept);

    let captured = provider.bodies();
    let body = &captured[0];
    // The prompt builder refuses anything above its own hard limit, so a
    // successful round already proves the caps held. The captured body is the
    // whole request (system prompt + prompt, JSON-escaped), so it is slightly
    // larger than the prompt — but it must still be far below the raw dialogue
    // handed in (70 KB), which is what "each section has its own budget" means.
    assert!(
        body.len() < 34_000,
        "review prompt is bounded, got {} bytes",
        body.len()
    );
    assert!(
        body.contains("the worker wrote a long report"),
        "the card survives"
    );
    assert!(
        body.contains("Active monitors"),
        "the sections are all present"
    );
    // The card itself is bounded too, so one enormous report cannot dominate.
    // The report here is 800 repetitions; the card cap is what stops all of
    // them from reaching the prompt, and every other section that quotes the
    // result (agenda detail, session card) has its own budget.
    assert!(
        body.matches("the worker wrote a long report").count() < 800,
        "every section that quotes the result is cut to a budget"
    );
}

/// A plain-text status answer is a conversational answer, and it dispatches
/// nothing.
///
/// The planner used to demand a JSON object for every turn, so "三个会话在跑"
/// came back as `规划失败：supervisor response has no JSON object` — a turn with
/// nothing to plan was reported as a broken one. The path asserted here is the
/// shipped one: a real request, the real reply parser, and the guarantee that a
/// prose turn carries no step, no session operation, no watch and no timer.
#[tokio::test]
async fn a_plain_text_planner_answer_over_http_plans_nothing() {
    let answer = "三个会话在跑：s1 已完成等你确认，s2 在等审批，s3 空闲。";
    // The second answer mixes prose with a `yaml` fence: that is still prose, so
    // a reply that quotes configuration is an answer rather than a defect.
    let quoted = "配置如下：\n```yaml\nsteps: []\n```\n需要我改吗？";
    // The third is a *broken* object: structure was promised, so it is an error
    // rather than prose that happens to look like JSON.
    let broken = r#"{"message":"ok","steps":["#;
    // The fourth wraps a real plan in a sentence: refused with the fix named,
    // because showing it would put a plan in CHAT the board never ran.
    let wrapped = r#"Here is the plan: {"steps":[{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}]}"#;
    let provider = Provider::start(vec![
        completion(answer),
        completion(quoted),
        completion(broken),
        completion(wrapped),
    ]);
    let base = session(&provider);
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "what is running?", "th-1"));
    let view = supervisor.view();
    let sessions = supervisor.sessions_overview();
    let watches: Vec<aish_supervisor::watch::WatchItem> = Vec::new();

    let reply = aish_shell::board_brain::respond(
        &base,
        "what is running?",
        &[],
        &view,
        &watches,
        &sessions,
        &[],
        "aish",
        "",
    )
    .await
    .expect("a status question has a sentence for an answer");
    assert_eq!(reply.message, answer);
    assert!(reply.steps.is_empty(), "prose cannot plan");
    assert!(reply.sessions.is_empty(), "prose cannot touch a session");
    assert!(reply.watches.is_empty(), "prose cannot propose a watch");
    assert!(reply.remember.is_empty(), "prose cannot write memory");
    assert!(reply.schedule.is_none(), "prose cannot register a timer");
    assert!(reply.refused.is_empty());

    // The model was asked with the planner prompt, so the answer's shape is the
    // one the prompt documents — not a second prompt for the prose path.
    let captured = provider.bodies();
    assert_eq!(captured.len(), 1, "one planner call");
    assert!(captured[0].contains("<request>"));
    assert!(captured[0].contains("<state>"));
    assert!(captured[0].contains("what is running?"));
    assert!(
        captured[0].contains("\"tools\"") && captured[0].contains("supervisor_reply"),
        "the planner declares its control-plane tool"
    );

    let quoted_reply = aish_shell::board_brain::respond(
        &base,
        "is the config fine?",
        &[],
        &view,
        &watches,
        &sessions,
        &[],
        "aish",
        "",
    )
    .await
    .expect("a yaml fence is prose");
    assert_eq!(quoted_reply.message, quoted);
    assert!(quoted_reply.steps.is_empty());

    let error = aish_shell::board_brain::respond(
        &base,
        "plan something",
        &[],
        &view,
        &watches,
        &sessions,
        &[],
        "aish",
        "",
    )
    .await
    .unwrap_err();
    assert!(error.contains("invalid supervisor object"), "{error}");

    let embedded = aish_shell::board_brain::respond(
        &base,
        "plan something else",
        &[],
        &view,
        &watches,
        &sessions,
        &[],
        "aish",
        "",
    )
    .await
    .unwrap_err();
    assert!(embedded.contains("embeds a JSON action"), "{embedded}");
    // Nothing was dispatched by any of the four turns: the supervisor only ever
    // saw the one ticket the person's own request created.
    assert_eq!(supervisor.view().rows().len(), 1);
}

/// A planner reply may order new work behind a ticket already on the Agenda.
///
/// The id is not a step of the reply, so the strict parser alone would refuse
/// the plan; the planner path supplies the board's ids. The edge has to survive
/// all the way into the supervisor, or the follow-up work would start before
/// the work it was told to wait for.
#[tokio::test]
async fn a_planner_reply_may_depend_on_an_agenda_ticket_over_http() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "migrate the schema", "th-1"));
    let existing = supervisor.view().rows()[0].id.clone();

    let plan = serde_json::json!({
        "message": "migration first, then the follow-up",
        "steps": [{
            "id": "follow",
            "title": "clean up the old column",
            "prompt": "drop the old column now that the migration ran",
            "depends_on": [existing],
            "priority": 1,
            "acceptance": [],
        }],
    })
    .to_string();
    let provider = Provider::start(vec![completion(&plan)]);
    let base = session(&provider);
    let view = supervisor.view();
    let watches: Vec<aish_supervisor::watch::WatchItem> = Vec::new();
    let sessions = supervisor.sessions_overview();

    let reply = aish_shell::board_brain::respond(
        &base,
        "migrate then clean up",
        &[],
        &view,
        &watches,
        &sessions,
        &[],
        "aish",
        "",
    )
    .await
    .expect("an Agenda id is a legal prerequisite");
    assert_eq!(reply.steps[0].depends_on, vec![existing.clone()]);
    assert!(
        reply.ignored_deps.is_empty(),
        "an Agenda edge is not an ignored one: {:?}",
        reply.ignored_deps
    );

    let thread = ThreadKey("th-1".to_string());
    let created = supervisor.accept_plan(&thread, "migrate then clean up", &reply.steps);
    assert_eq!(created.len(), 1);
    assert_eq!(
        supervisor.open_prereqs(&created[0]),
        vec![existing],
        "the follow-up waits for the Agenda ticket"
    );
}

#[tokio::test]
async fn a_planner_tool_call_is_parsed_and_applied_over_http() {
    let provider = Provider::start(vec![tool_completion(
        "supervisor_reply",
        serde_json::json!({
            "message": "one step",
            "steps": [{
                "id": "s1",
                "title": "do it",
                "prompt": "run the check",
                "depends_on": [],
                "priority": 1,
                "acceptance": ["the check exits 0"],
            }],
        }),
    )]);
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "run the check", "th-1"));
    let view = supervisor.view();
    let sessions = supervisor.sessions_overview();
    let base = session(&provider);

    let reply = aish_shell::board_brain::respond(
        &base,
        "run the check",
        &[],
        &view,
        &[],
        &sessions,
        &[],
        "aish",
        "",
    )
    .await
    .expect("the tool call is the answer");

    assert_eq!(reply.message, "one step");
    assert_eq!(reply.steps.len(), 1);
    assert_eq!(reply.steps[0].id, "s1");
    assert_eq!(reply.steps[0].acceptance, vec!["the check exits 0"]);
    let bodies = provider.bodies();
    assert_eq!(bodies.len(), 1, "one planner call");
    assert!(
        bodies[0].contains("\"temperature\":0.2")
            && bodies[0].contains("\"max_completion_tokens\":8192"),
        "the control plane runs cold and bounded: {}",
        bodies[0]
    );
}

#[tokio::test]
async fn the_planner_request_is_a_canonical_react_trace() {
    let provider = Provider::start(vec![tool_completion(
        "supervisor_reply",
        serde_json::json!({"message": "ok", "steps": []}),
    )]);
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "current", "th-1"));
    let view = supervisor.view();
    let base = session(&provider);

    // A previous turn: the person's request, the assistant's tool call, its
    // tool result, and the assistant's final line.
    let mut conversation = aish_shell::board_brain::Conversation::default();
    conversation.record("you", "older request");
    let call = ToolCall {
        id: "call-1".into(),
        name: "supervisor_reply".into(),
        arguments: "{}".into(),
        provider_metadata: None,
    };
    let mut assistant = ChatMessage::assistant("");
    assistant.content = None;
    assistant.tool_calls = Some(vec![call]);
    conversation.record_tool_messages(vec![
        assistant,
        ChatMessage::tool_result("call-1", "{\"ok\":true}"),
    ]);
    conversation.record("sup", "older answer");
    let history = conversation.history_messages();
    assert_eq!(
        history
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "assistant", "tool", "assistant"]
    );

    let user = ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: "<state>\nAgenda:\ntk-h1\n</state>".into(),
            },
            ContentBlock::Text {
                text: "<request>\ncurrent\n</request>".into(),
            },
        ])),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    };
    let planned = aish_shell::board_brain::respond_messages(&base, user, &history, &view, &[])
        .await
        .expect("the tool call is the answer");
    assert_eq!(planned.reply.message, "ok");
    assert!(
        planned.tool_call.is_some(),
        "the successful call is exposed"
    );
    assert_eq!(
        planned
            .transcript
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["assistant", "tool"],
        "the host records the call and its acknowledgement"
    );

    let bodies = provider.bodies();
    let body: serde_json::Value = serde_json::from_str(&bodies[0]).expect("JSON request body");
    let roles: Vec<&str> = body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .map(|message| message["role"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        roles,
        vec!["system", "user", "assistant", "tool", "assistant", "user"],
        "system + canonical trace + current observation/request"
    );
    assert_eq!(
        body["messages"][1]["content"], "older request",
        "historical user turns keep the request only"
    );
    assert!(
        !body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("<state>"),
        "the live state is not replayed into history"
    );
    let current = body["messages"][5]["content"].as_array().expect("parts");
    assert!(current[0]["text"].as_str().unwrap().contains("<state>"));
    assert!(current[1]["text"].as_str().unwrap().contains("<request>"));
}

#[tokio::test]
async fn an_invalid_planner_tool_call_is_repaired_once_over_http() {
    let duplicate = serde_json::json!({
        "message": "bad plan",
        "steps": [
            {"id": "a", "title": "first", "prompt": "p", "depends_on": [], "priority": 0, "acceptance": []},
            {"id": "a", "title": "second", "prompt": "p", "depends_on": [], "priority": 0, "acceptance": []},
        ],
    });
    let valid = serde_json::json!({
        "message": "repaired",
        "steps": [{"id": "a", "title": "only", "prompt": "p", "depends_on": [], "priority": 0, "acceptance": []}],
    });
    let provider = Provider::start(vec![
        tool_completion("supervisor_reply", duplicate),
        tool_completion("supervisor_reply", valid),
    ]);
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "plan it", "th-1"));
    let view = supervisor.view();
    let sessions = supervisor.sessions_overview();
    let base = session(&provider);

    let reply = aish_shell::board_brain::respond(
        &base,
        "plan it",
        &[],
        &view,
        &[],
        &sessions,
        &[],
        "aish",
        "",
    )
    .await
    .expect("the repaired call is accepted");
    assert_eq!(reply.message, "repaired");
    assert_eq!(reply.steps.len(), 1);

    let bodies = provider.bodies();
    assert_eq!(bodies.len(), 2, "one repair round");
    assert!(
        bodies[1].contains("\"role\":\"tool\"")
            && bodies[1].contains("\\\"ok\\\":false")
            && bodies[1].contains("tool_call_id"),
        "the repair request carries a structured tool error: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("share an id"),
        "the error names the defect: {}",
        bodies[1]
    );
}

/// A sink that records the commands instead of applying them.
///
/// Used to prove the orchestration *order* without a supervisor: acceptance has
/// to precede planning, because accepting is what releases a dependent step.
#[derive(Default)]
struct RecordingSink {
    calls: Mutex<Vec<String>>,
    fail_plan: bool,
}

impl ReviewSink for RecordingSink {
    fn accept(&self, ticket: &str) -> Result<(), String> {
        self.calls.lock().push(format!("accept:{ticket}"));
        Ok(())
    }

    fn send_back(&self, ticket: &str, text: &str) -> Result<(), String> {
        self.calls.lock().push(format!("say:{ticket}:{text}"));
        Ok(())
    }

    fn plan(&self, thread: &str, goal: &str, steps: &[PlanStep]) -> Result<Vec<String>, String> {
        self.calls
            .lock()
            .push(format!("plan:{thread}:{goal}:{}", steps.len()));
        if self.fail_plan {
            return Err("plan rejected".to_string());
        }
        Ok(steps
            .iter()
            .map(|step| format!("tk-plan-{}", step.id))
            .collect())
    }
}

#[test]
fn a_verdict_runs_accept_before_plan_and_reports_each_failure() {
    let reply = ReviewReply {
        accept: true,
        reply: aish_shell::board_brain::Reply {
            message: "done, verify".to_string(),
            steps: vec![step("verify", "check it", &[])],
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: Vec::new(),
    };
    let row = aish_supervisor::TicketRow {
        id: "tk-1".to_string(),
        title: "rotate the token".to_string(),
        stage: Stage::Person(PersonAction::Review),
        retryable: false,
        detail: "rotated staging".to_string(),
        question: None,
        thread: "th-1".to_string(),
        worker: "aish".to_string(),
        goal: "rotate the token".to_string(),
        acceptance: Vec::new(),
        review_body: "rotated staging".to_string(),
        priority: 0,
        started_at: 0,

        blocked_by: String::new(),
        dependency_held: false,
        waiting_on: Vec::new(),
        workdir: String::new(),
    };
    let event = ReviewEvent::for_row(&row, 1, 0).expect("reviewable");

    let sink = RecordingSink::default();
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&event, &reply, &sink, &mut ledger);
    assert!(outcome.accepted);
    assert_eq!(
        sink.calls.lock().clone(),
        vec![
            "accept:tk-1".to_string(),
            "plan:th-1:rotate the token:1".to_string()
        ],
        "acceptance precedes planning: {:?}",
        sink.calls
    );
    assert_eq!(outcome.created, vec!["tk-plan-verify".to_string()]);
    assert_eq!(ledger.generation_of("tk-plan-verify"), 1);

    // A refused plan is its own line, and the acceptance is not undone.
    let sink = RecordingSink {
        fail_plan: true,
        ..RecordingSink::default()
    };
    let outcome = apply(&event, &reply, &sink, &mut ledger);
    assert!(outcome.accepted);
    assert!(outcome.created.is_empty());
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("后续议程未提交") && line.contains("plan rejected")),
        "a refused plan is reported: {:?}",
        outcome.lines
    );
}

/// The budget is a property of the ledger, so it is asserted here too: the module
/// under test decides it, this file only proves the wiring spends it.
#[test]
fn a_session_with_no_budget_left_starts_nothing() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "one thing", "th-1"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "done");

    let mut ledger = ReviewLedger::new();
    ledger.set_budget(Budget {
        max_rounds: 0,
        ..Budget::default()
    });
    assert!(ledger.next(&supervisor.view(), 1).is_none());
    assert_eq!(ledger.rounds(), 0);

    ledger.set_budget(Budget::default());
    assert!(ledger.next(&supervisor.view(), 2).is_some());
}

#[tokio::test]
async fn an_unknown_planner_tool_call_is_repaired_without_no_answer() {
    let provider = Provider::start(vec![
        tool_completion("remove_watch", serde_json::json!({"watch": "workdisk"})),
        tool_completion(
            "supervisor_reply",
            serde_json::json!({"message": "已移除", "unwatch": ["workdisk"]}),
        ),
    ]);
    let base = session(&provider);
    let view = Supervisor::new().view();
    let user = ChatMessage::user("删掉 workdisk 监控");
    let planned = aish_shell::board_brain::respond_messages(&base, user, &[], &view, &[])
        .await
        .expect("the repair round succeeds");
    assert_eq!(planned.reply.unwatch, vec!["workdisk".to_string()]);
    let bodies = provider.bodies();
    assert_eq!(bodies.len(), 2, "one repair round: {}", bodies.len());
    assert!(
        bodies[1].contains("unknown tool `remove_watch`") && bodies[1].contains("supervisor_reply"),
        "the model is told which tool to call: {}",
        bodies[1]
    );
}

#[tokio::test]
async fn an_empty_planner_reply_is_retried_once() {
    let provider = Provider::start(vec![
        completion(""),
        completion(r#"{"message":"好的，监控已处理"}"#),
    ]);
    let base = session(&provider);
    let view = Supervisor::new().view();
    let user = ChatMessage::user("监控");
    let planned = aish_shell::board_brain::respond_messages(&base, user, &[], &view, &[])
        .await
        .expect("the second answer is used");
    assert_eq!(planned.reply.message, "好的，监控已处理");
    assert_eq!(provider.bodies().len(), 2, "empty answer retried once");
}
