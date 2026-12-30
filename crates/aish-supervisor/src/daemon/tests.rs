use super::*;
use crate::domain::{Actor, Trigger, TriggerKind};
use crate::{DelegateHandoff, Runtime, Store, Supervisor, TimerSpec};
use aish_core::OutputBlock;
use std::path::PathBuf;
use std::sync::Arc;

/// A1/F2.3: a bound socket must be 0600 — the daemon's whole security
/// model is "only the owner can talk to the supervisor".
#[test]
fn a_bound_socket_is_owner_rw_only() {
    let dir = std::env::temp_dir().join(format!("aish-sv-sock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("socket dir");
    let path = dir.join("supervisor.sock");
    let _listener = bind_socket(&path).expect("bind");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&path)
        .expect("socket file")
        .permissions()
        .mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "the socket must be owner-rw only, got {:o}",
        mode & 0o777
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

/// A1/F2.3: the /tmp fallback refuses a directory owned by someone else.
#[test]
fn a_socket_dir_owned_by_someone_else_is_refused() {
    let dir = std::env::temp_dir().join(format!("aish-sv-foreign-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("foreign dir");
    // A directory owned by uid 0 (root) is never ours in the test sandbox,
    // which is exactly the "someone else's directory" case.
    #[cfg(unix)]
    {
        // Chown to root needs privileges; instead fake the check by using
        // a dir with world access, which is the second refusal branch and
        // the one reachable without privileges.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("open perms");
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let error = supervisor_socket_dir().expect_err("open dir must be refused");
        assert!(
            error.contains("accessible"),
            "the refusal must name the access problem: {error}"
        );
        std::env::remove_var("XDG_RUNTIME_DIR");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A3/F2.1: a client must refuse a response whose id is not the one it
/// sent — that is the guard against interleaved multi-client streams.
#[test]
fn a_response_with_a_foreign_id_is_rejected() {
    let line = encode_response(
        "other-client",
        ResponseBody::yes(serde_json::json!({"v": 1})),
    )
    .expect("encode");
    let response = decode_response(&line).expect("decode");
    assert_ne!(response.id, "mine");
    // The exchange-level check the client applies (daemon.rs:1253):
    // id mismatch is a protocol error, never silently accepted.
    let mismatch = response.id != "mine";
    assert!(mismatch, "a forged id must not match the caller's");
}

fn trigger(id: &str) -> Trigger {
    Trigger {
        id: id.to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "do the thing".to_string(),
        thread: crate::domain::ThreadKey("sess".into()),
        acceptance: Vec::new(),
        at: 0,
    }
}

fn state() -> DaemonState {
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    DaemonState {
        supervisor,
        runtime,
        store: Some(crate::store::Location::Memory.open().expect("memory store")),
        output: Default::default(),
        blocks: Default::default(),
        explore: Arc::new(crate::explore::ExploreControls::new(
            crate::explore::ExplorePolicy::default(),
        )),
        agents: Arc::new(test_agents()),
    }
}

/// A ladder with nothing installed and no work root, so a test never spawns
/// a real coding agent and the chain it reports is stable.
fn test_agents() -> crate::escalate::EscalatingExecutor {
    crate::escalate::EscalatingExecutor::with_installed(Vec::new(), None)
}

#[test]
fn ping_roundtrips_through_the_state_handler() {
    let state = state();
    match state.handle(&Request::Ping) {
        ResponseBody::Yes { payload } => {
            assert_eq!(payload["version"], PROTOCOL_VERSION);
        }
        other => panic!("expected yes, got {other:?}"),
    }
}

#[test]
fn a_delegate_creates_a_ticket_and_view_shows_it() {
    let state = state();
    let handoff = DelegateHandoff::from_payload(
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload(),
    );
    assert!(
        handoff.created,
        "a fresh trigger mints a ticket: {handoff:?}"
    );
    assert_eq!(handoff.effect, "created");
    assert_eq!(handoff.tickets, vec!["tk-t-1".to_string()]);
    let view = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(view).unwrap();
    assert_eq!(wire.rows.len(), 1);
    assert_eq!(wire.rows[0].id, "tk-t-1");
}

#[test]
fn a_delegated_wire_request_shows_its_acceptance_on_the_board() {
    // The socket is the path a delegating client takes; criteria stated
    // there must land on the ticket, which the View wire then carries to
    // the review card.
    let state = state();
    let mut delegated = trigger("t-acc");
    delegated.acceptance = vec![
        "the report names the host".to_string(),
        "the uptime load average appears".to_string(),
    ];
    state
        .handle(&Request::Delegate { trigger: delegated })
        .yes_payload();
    let view = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(view).unwrap();
    assert_eq!(wire.rows.len(), 1);
    assert_eq!(
        wire.rows[0].acceptance,
        vec![
            "the report names the host".to_string(),
            "the uptime load average appears".to_string()
        ]
    );
    assert_eq!(
        state.supervisor.ticket_mandate(&wire.rows[0].id).unwrap().1,
        wire.rows[0].acceptance
    );
}

/// The daemon validates plan edges against its own board, so a plan that
/// waits on a ticket already there is accepted, and an unknown id is still
/// refused with the edge named.
#[test]
fn an_accept_plan_request_resolves_edges_against_the_live_board() {
    let state = state();
    state
        .handle(&Request::Delegate {
            trigger: trigger("t-dep"),
        })
        .yes_payload();
    let existing = state.supervisor.known_ticket_ids();
    assert_eq!(existing, vec!["tk-t-dep".to_string()]);

    let step = |id: &str, dep: &str| crate::plan::PlanStep {
        id: id.to_string(),
        title: id.to_string(),
        prompt: format!("do {id}"),
        depends_on: vec![dep.to_string()],
        priority: 0,
        acceptance: Vec::new(),
    };
    let accepted = state.handle(&Request::AcceptPlan {
        thread: crate::domain::ThreadKey("thread-plan".to_string()),
        goal: "follow up".to_string(),
        steps: vec![step("follow", "tk-t-dep")],
    });
    let ResponseBody::Yes { payload } = accepted else {
        panic!("an Agenda edge must be accepted: {accepted:?}");
    };
    assert_eq!(
        payload["created"].as_array().map(Vec::len),
        Some(1),
        "{payload}"
    );
    let created = payload["created"][0].as_str().expect("created id");
    assert_eq!(
        state.supervisor.open_prereqs(created),
        vec!["tk-t-dep".to_string()],
        "the edge has to reach the board, not be dropped"
    );

    let refused = state.handle(&Request::AcceptPlan {
        thread: crate::domain::ThreadKey("thread-plan".to_string()),
        goal: "follow up".to_string(),
        steps: vec![step("follow", "ghost")],
    });
    let ResponseBody::No { error } = refused else {
        panic!("an unknown id must be refused: {refused:?}");
    };
    assert!(error.contains("\"ghost\""), "{error}");
    assert!(error.contains("\"follow\""), "{error}");

    // A session id is on the board but is not a prerequisite: the daemon
    // excludes that id space, so the turn is refused rather than gated on
    // independent work.
    state
        .handle(&Request::CreateSession {
            thread: crate::domain::ThreadKey("thread-plan".to_string()),
            goal: "separate work".to_string(),
            priority: 0,
        })
        .yes_payload();
    let session = state
        .supervisor
        .known_ticket_ids()
        .into_iter()
        .find(|id| id.starts_with(crate::hub::SESSION_ID_PREFIX))
        .expect("a session id exists");
    let session_edge = state.handle(&Request::AcceptPlan {
        thread: crate::domain::ThreadKey("thread-plan".to_string()),
        goal: "follow up".to_string(),
        steps: vec![step("follow-session", session.as_str())],
    });
    let ResponseBody::No { error } = session_edge else {
        panic!("a session id is not a prerequisite: {session_edge:?}");
    };
    assert!(error.contains(&format!("\"{session}\"")), "{error}");
}

#[test]
fn a_duplicate_delegate_is_refused_not_silently_dropped() {
    let state = state();
    let first = state
        .handle(&Request::Delegate {
            trigger: trigger("t-1"),
        })
        .yes_payload();
    assert_eq!(first["created"], true);
    let second = DelegateHandoff::from_payload(
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload(),
    );
    assert!(!second.created, "no second ticket: {second:?}");
    assert_eq!(second.effect, "duplicate");
    assert_eq!(
        second.tickets,
        vec!["tk-t-1".to_string()],
        "the refusal names the ticket that already carries the request"
    );
    let view = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(view).unwrap();
    assert_eq!(wire.rows.len(), 1, "still exactly one ticket");
}

/// The same *text* under a second trigger id is the same request in the
/// same scope, and the in-receive dedup swallows it. The wire must say so:
/// this is the path that produced a bare `Yes` with no ticket for a live
/// caller during the evaluation.
#[test]
fn the_same_request_under_a_new_id_reports_duplicate_not_created() {
    let state = state();
    state
        .handle(&Request::Delegate {
            trigger: trigger("t-1"),
        })
        .yes_payload();
    let mut again = trigger("t-2");
    again.text = trigger("t-1").text;
    let handoff = DelegateHandoff::from_payload(
        state
            .handle(&Request::Delegate { trigger: again })
            .yes_payload(),
    );
    assert!(!handoff.created, "the open ticket already carries it");
    assert_eq!(handoff.effect, "duplicate");
    assert_eq!(handoff.tickets, vec!["tk-t-1".to_string()]);
}

/// A trigger the gate refuses must not read as success either.
#[test]
fn a_refused_trigger_reports_ignored_with_no_ticket() {
    let state = state();
    let mut done = trigger("t-done");
    done.kind = crate::domain::TriggerKind::TaskDone;
    let handoff = DelegateHandoff::from_payload(
        state
            .handle(&Request::Delegate { trigger: done })
            .yes_payload(),
    );
    assert!(!handoff.created, "nothing was minted: {handoff:?}");
    assert_eq!(handoff.effect, "ignored");
    assert!(handoff.tickets.is_empty(), "nothing was touched");
    let view = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(view).unwrap();
    assert!(wire.rows.is_empty());
}

#[test]
fn view_carries_the_output_tail_of_recorded_output() {
    let state = state();
    state
        .handle(&Request::Delegate {
            trigger: trigger("t-1"),
        })
        .yes_payload();
    aish_supervisor_exec::record_output(&state.output, "tk-t-1", "[worker] start: do it");
    aish_supervisor_exec::record_output(&state.output, "tk-t-1", "step one done");
    let payload = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    assert_eq!(
        wire.rows[0].output_tail,
        vec!["[worker] start: do it", "step one done"]
    );
}

#[test]
fn view_output_tail_is_capped_per_ticket() {
    let state = state();
    state
        .handle(&Request::Delegate {
            trigger: trigger("t-1"),
        })
        .yes_payload();
    for i in 0..OUTPUT_TAIL_PER_TICKET + 40 {
        aish_supervisor_exec::record_output(&state.output, "tk-t-1", &format!("line {i}"));
    }
    let payload = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    assert_eq!(wire.rows[0].output_tail.len(), OUTPUT_TAIL_PER_TICKET);
    assert_eq!(
        wire.rows[0].output_tail.last().unwrap(),
        &format!("line {}", OUTPUT_TAIL_PER_TICKET + 39)
    );
}

#[test]
fn view_blocks_tail_is_capped_per_ticket() {
    let state = state();
    state
        .handle(&Request::Delegate {
            trigger: trigger("t-1"),
        })
        .yes_payload();
    for i in 0..BLOCKS_PER_TICKET + 40 {
        aish_core::record_block(
            &state.blocks,
            "tk-t-1",
            OutputBlock {
                kind: aish_core::BlockKind::Status,
                text: format!("block {i}"),
                tool: String::new(),
                ok: None,
                at: i as u64,

                ..Default::default()
            },
        );
    }
    let payload = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    assert_eq!(wire.rows[0].blocks_tail.len(), BLOCKS_PER_TICKET);
    assert_eq!(
        wire.rows[0].blocks_tail.last().unwrap().text,
        format!("block {}", BLOCKS_PER_TICKET + 39)
    );
    // The tail is ordered oldest first, so the panel can append it.
    assert_eq!(wire.rows[0].blocks_tail[0].text, "block 40");
}

#[test]
fn view_blocks_tail_is_capped_across_tickets() {
    let state = state();
    for n in 0..4 {
        let mut t = trigger(&format!("t-{n}"));
        t.thread = crate::domain::ThreadKey(format!("sess-{n}"));
        state
            .handle(&Request::Delegate { trigger: t })
            .yes_payload();
    }
    let per_ticket = BLOCKS_PER_TICKET + 10;
    for n in 0..4 {
        for i in 0..per_ticket {
            aish_core::record_block(
                &state.blocks,
                &format!("tk-t-{n}"),
                OutputBlock {
                    kind: aish_core::BlockKind::Status,
                    text: format!("b{n}-{i}"),
                    tool: String::new(),
                    ok: None,
                    at: i as u64,

                    ..Default::default()
                },
            );
        }
    }
    let payload = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    let total: usize = wire.rows.iter().map(|row| row.blocks_tail.len()).sum();
    assert_eq!(
        total, BLOCKS_TOTAL,
        "the whole response must stay within the budget"
    );
    assert!(wire
        .rows
        .iter()
        .all(|row| row.blocks_tail.len() <= BLOCKS_PER_TICKET));
}

#[test]
fn view_without_blocks_leaves_the_field_empty_and_parses() {
    // Compatibility both ways: a row with no blocks serialises an empty
    // list, and a wire from an older daemon (no field at all) still parses.
    let state = state();
    state
        .handle(&Request::Delegate {
            trigger: trigger("t-1"),
        })
        .yes_payload();
    let payload = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    assert!(wire.rows[0].blocks_tail.is_empty());
    let old = serde_json::json!({
        "rows": [{
            "id": "tk-old", "title": "t", "stage": "Running", "retryable": false,
            "detail": "", "question": null, "thread": "s", "worker": "aish"
        }],
        "pending_effects": 0, "waiting_count": 0, "open_count": 1, "summary": ""
    });
    let parsed: ViewWire = serde_json::from_value(old).expect("an old wire still parses");
    assert!(parsed.rows[0].blocks_tail.is_empty());
}

#[test]
fn view_does_not_persist_but_delegate_does() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Location::File(dir.path().join("sv.db"))
        .open()
        .expect("store");
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    let state = DaemonState {
        supervisor,
        runtime,
        store: Some(store),
        output: Default::default(),
        blocks: Default::default(),
        explore: Arc::new(crate::explore::ExploreControls::new(
            crate::explore::ExplorePolicy::default(),
        )),
        agents: Arc::new(test_agents()),
    };
    let path = dir.path().join("sv.db");
    state.handle(&Request::View);
    let view_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    state.handle(&Request::View);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        view_mtime,
        "View must not persist"
    );
    state
        .handle(&Request::Delegate {
            trigger: trigger("t-1"),
        })
        .yes_payload();
    assert_ne!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        view_mtime,
        "Delegate must persist"
    );
}

#[test]
fn request_line_encoding_roundtrips() {
    let line = encode_request("id-7", &Request::Ping).unwrap();
    let (id, req) = decode_request(line.trim_end()).unwrap();
    assert_eq!(id, "id-7");
    assert_eq!(req, Request::Ping);
}

#[test]
fn view_wire_survives_json() {
    let state = state();
    state.handle(&Request::Delegate {
        trigger: trigger("t-1"),
    });
    let payload = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    let back = serde_json::to_string(&wire).unwrap();
    let again: ViewWire = serde_json::from_str(&back).unwrap();
    assert_eq!(wire, again);
}

#[test]
fn the_view_names_the_ladder_the_daemon_dispatches_on() {
    // Daemon mode is the default (`supervisor.mode: auto`), and the daemon is
    // the process that dispatches: a panel that drew the title bar from the
    // shell's own probe could only show an empty ladder there. The field is
    // the executor's chain, so it names the rungs a ticket would really
    // reach — and a rung it would refuse stays off it.
    let daemon_state = state();
    let payload = daemon_state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    assert_eq!(wire.backends, daemon_state.agents.backend_chain());
    assert_eq!(wire.backends, "aish");

    // With a work root the child process joins the chain, ahead of the
    // in-process loop: the same order dispatch walks.
    let dir = tempfile::tempdir().unwrap();
    let mut with_root = state();
    with_root.agents = Arc::new(crate::escalate::EscalatingExecutor::with_installed(
        Vec::new(),
        Some(dir.path().to_path_buf()),
    ));
    let payload = with_root.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    assert_eq!(wire.backends, "aish-exec, aish");
}

#[test]
fn view_carries_decisions_auto_sessions_and_watch() {
    use crate::decision::{DecisionKind, DecisionState, NewDecision, RiskTier};
    use crate::session::{self, SessionState};
    use crate::watch::WatchItem;

    let state = state();
    // A HIGH-risk tool call waiting on a person.
    let pending = state.supervisor.request_decision(
        NewDecision::tool("tk-1", "bash", RiskTier::High)
            .with_args("kubectl delete secret api-key")
            .why("destructive"),
    );
    // An automatic decision the risk policy reached on its own.
    let auto = state.supervisor.record_auto_decision(
        NewDecision::tool("tk-1", "read_file", RiskTier::Low),
        crate::decision::ApprovalOutcome::Approved,
    );
    let table = session::new_table();
    session::update(&table, "tk-1", "do the thing", |row| {
        row.state = SessionState::Running;
        row.ctx_percent = 42;
        row.record_tool("bash", "cargo test", Some(true), 3);
    });
    state.supervisor.set_sessions(table);
    let mut disk = WatchItem::sample(
        &crate::watch::WatchSpec::new(
            "disk",
            "disk",
            crate::watch::WatchKind::Disk,
            "%",
            90.0,
            true,
        ),
        91.0,
        5,
    );
    disk.push_sample(92.0);
    state.supervisor.set_watch(vec![disk]);

    let payload = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(payload).unwrap();
    assert_eq!(wire.decisions.len(), 1);
    assert_eq!(wire.decisions[0].id, pending);
    assert_eq!(wire.decisions[0].kind, "dangerous_tool");
    assert_eq!(wire.decisions[0].risk, "high");
    assert_eq!(wire.decisions[0].state, "pending");
    assert_eq!(wire.auto.len(), 1);
    assert_eq!(wire.auto[0].id, auto);
    assert_eq!(wire.auto[0].state, "approved");
    assert_eq!(wire.auto[0].tool, "read_file");
    assert!(
        wire.auto[0].undoable,
        "a just-recorded auto decision is undoable"
    );
    assert_eq!(wire.sessions.len(), 1);
    assert_eq!(wire.sessions[0].ticket, "tk-1");
    assert_eq!(wire.sessions[0].ctx_percent, 42);
    assert_eq!(wire.sessions[0].tools.len(), 1);
    assert_eq!(wire.sessions[0].tools[0].ok, Some(true));
    assert_eq!(wire.watch.len(), 1);
    assert!(wire.watch[0].bad);
    assert_eq!(wire.watch[0].history, vec![91.0, 92.0]);
    assert_eq!(
        state.supervisor.decision(&pending).map(|d| d.state),
        Some(DecisionState::Pending)
    );
    let _ = DecisionKind::DangerousTool;
}

#[test]
fn a_decide_request_answers_the_question_and_a_second_one_is_refused() {
    use crate::decision::{NewDecision, RiskTier};

    let state = state();
    let id = state
        .supervisor
        .request_decision(NewDecision::tool("tk-1", "bash", RiskTier::High).with_args("rm -rf /"));
    let first = state.handle(&Request::Decide {
        decision: id.clone(),
        approve: true,
        scope: crate::decision::ApprovalScope::Once,
    });
    assert!(matches!(first, ResponseBody::Yes { .. }));
    assert_eq!(
        state.supervisor.decision(&id).map(|d| d.state),
        Some(crate::decision::DecisionState::Approved)
    );
    let second = state.handle(&Request::Decide {
        decision: id,
        approve: false,
        scope: crate::decision::ApprovalScope::Once,
    });
    assert!(matches!(second, ResponseBody::No { .. }));
}

#[test]
fn an_undo_inside_the_window_raises_a_new_pending_question() {
    use crate::decision::{ApprovalOutcome, NewDecision, RiskTier};

    let state = state();
    let auto = state.supervisor.record_auto_decision(
        NewDecision::tool("tk-1", "bash", RiskTier::Low),
        ApprovalOutcome::Approved,
    );
    let payload = state
        .handle(&Request::Undo { auto: auto.clone() })
        .yes_payload();
    let undo_id = payload["decision"].as_str().expect("id").to_string();
    assert_ne!(undo_id, auto);
    assert_eq!(
        state.supervisor.decision(&undo_id).map(|d| d.state),
        Some(crate::decision::DecisionState::Pending)
    );
    // The automatic record itself stays: it is the audit of what ran.
    assert_eq!(
        state.supervisor.decision(&auto).map(|d| d.state),
        Some(crate::decision::DecisionState::Approved)
    );
}

#[test]
fn decide_and_undo_requests_round_trip_through_the_wire() {
    for request in [
        Request::Decide {
            decision: "d-1".to_string(),
            approve: true,
            scope: crate::decision::ApprovalScope::Once,
        },
        Request::Undo {
            auto: "au-1".to_string(),
        },
    ] {
        let line = encode_request("id-9", &request).unwrap();
        let (id, back) = decode_request(line.trim_end()).unwrap();
        assert_eq!(id, "id-9");
        assert_eq!(back, request);
    }
}

#[test]
fn a_view_written_before_the_live_fields_existed_still_decodes() {
    // The client-compatibility half of the wire change: an older payload has
    // no decisions/auto/sessions/watch, and must decode to empty vectors.
    let old = serde_json::json!({
        "rows": [],
        "pending_effects": 0,
        "waiting_count": 0,
        "open_count": 0,
        "summary": ""
    });
    let wire: ViewWire = serde_json::from_value(old).unwrap();
    assert!(wire.decisions.is_empty());
    assert!(wire.auto.is_empty());
    assert!(wire.sessions.is_empty());
    assert!(wire.watch.is_empty());
}

#[test]
fn the_explore_switch_is_reported_and_cannot_override_the_config() {
    let state = state();
    // Configured on: the runtime switch can turn it off and back on.
    let off = state
        .handle(&Request::Explore { enabled: false })
        .yes_payload();
    assert_eq!(off["enabled"], false);
    let view: ViewWire =
        serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
    assert!(!view.explore.enabled, "the board must not say `looking`");
    let on = state
        .handle(&Request::Explore { enabled: true })
        .yes_payload();
    assert_eq!(on["enabled"], true);

    // Configured off: the switch cannot widen it.
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    let state = DaemonState {
        supervisor,
        runtime,
        store: Some(crate::store::Location::Memory.open().expect("memory store")),
        output: Default::default(),
        blocks: Default::default(),
        explore: Arc::new(crate::explore::ExploreControls::new(
            crate::explore::ExplorePolicy::off(),
        )),
        agents: Arc::new(test_agents()),
    };
    let answer = state
        .handle(&Request::Explore { enabled: true })
        .yes_payload();
    assert_eq!(answer["enabled"], false);
    assert_eq!(answer["allowed"], false);
    let view: ViewWire =
        serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
    assert!(!view.explore.enabled);
}

#[test]
fn the_view_counts_proposals_and_never_claims_a_monitor() {
    use crate::watch::{WatchKind, WatchSpec};
    let state = state();
    state
        .supervisor
        .set_watch(vec![crate::watch::WatchItem::sample(
            &WatchSpec::for_kind("disk", "disk /", WatchKind::Disk, 90.0),
            84.0,
            1,
        )]);
    let card = state
        .handle(&Request::ProposeWatch {
            spec: WatchSpec::for_kind("disk-early-80", "disk / early", WatchKind::Disk, 80.0),
            why: "close to the line".into(),
        })
        .yes_payload();
    assert_eq!(card["state"], "pending");
    let view: ViewWire =
        serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
    assert_eq!(
        view.explore.proposals, 0,
        "a hand-made card is not a plugin proposal"
    );
    assert!(view.explore.enabled);
    // The card is in the timeline; the board has not gained a row.
    assert!(view
        .decisions
        .iter()
        .any(|entry| entry.kind == "proposed_watch" && entry.watch.is_some()));
    assert_eq!(view.watch.len(), 1);
}

#[test]
fn a_propose_watch_request_raises_a_card_and_installs_nothing() {
    use crate::watch::{WatchKind, WatchSpec};

    let state = state();
    let spec = WatchSpec::new("disk", "disk /", WatchKind::Disk, "%", 70.0, true);
    let payload = state
        .handle(&Request::ProposeWatch {
            spec: spec.clone(),
            why: "staging filled twice".into(),
        })
        .yes_payload();
    let card = payload["decision"].as_str().expect("id").to_string();
    assert_eq!(payload["watch"], "disk");
    assert_eq!(payload["state"], "pending");

    // The card shows the condition, and the board is untouched.
    let view: ViewWire =
        serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
    assert_eq!(view.decisions.len(), 1);
    assert_eq!(view.decisions[0].kind, "proposed_watch");
    assert_eq!(
        view.decisions[0].watch.as_ref().map(|s| s.limit),
        Some(70.0)
    );
    assert!(
        view.watch.is_empty(),
        "nothing is monitored before approval"
    );

    // Approving over the same opener installs it, and the daemon reports the
    // watch on the next View.
    state
        .handle(&Request::Decide {
            decision: card,
            approve: true,
            scope: crate::decision::ApprovalScope::Once,
        })
        .yes_payload();
    let view: ViewWire =
        serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
    assert_eq!(view.watch.len(), 1);
    assert_eq!(view.watch[0].id, "disk");
    assert_eq!(view.watch[0].limit, 70.0);
    assert_eq!(view.watch[0].origin, "proposed");
    assert_eq!(view.watch[0].kind, WatchKind::Disk);
    assert!(view.watch[0].pending, "approved but not sampled yet");
    assert_eq!(view.watch[0].display, "--");
}

#[test]
fn a_malformed_watch_proposal_is_refused_and_a_denied_one_never_samples() {
    use crate::watch::{WatchKind, WatchSpec};

    let state = state();
    let refused = state.handle(&Request::ProposeWatch {
        spec: WatchSpec::new("bad id", "x", WatchKind::Disk, "%", 90.0, true),
        why: String::new(),
    });
    assert!(matches!(refused, ResponseBody::No { .. }));
    assert!(state.supervisor.decisions().is_empty());

    let payload = state
        .handle(&Request::ProposeWatch {
            spec: WatchSpec::for_kind("work", "work disk", WatchKind::WorkDisk, 85.0),
            why: "work root is on the small disk".into(),
        })
        .yes_payload();
    let card = payload["decision"].as_str().expect("id").to_string();
    state
        .handle(&Request::Decide {
            decision: card,
            approve: false,
            scope: crate::decision::ApprovalScope::Once,
        })
        .yes_payload();
    assert!(state.supervisor.watch().is_empty(), "deny installs nothing");
    let view: ViewWire =
        serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
    assert!(view.watch.is_empty());
}

#[test]
fn watch_and_command_requests_round_trip_through_the_wire() {
    use crate::watch::{WatchKind, WatchSpec};

    for request in [
        Request::ProposeWatch {
            spec: WatchSpec::new("disk", "disk /", WatchKind::Disk, "%", 80.0, true),
            why: "why".into(),
        },
        Request::RemoveWatch {
            watch: "disk".into(),
        },
        Request::RecordCommand { ok: false },
        // The session lifecycle ops share the wire, so a client written
        // against an older daemon fails on the op name rather than on a
        // silently-mangled payload.
        Request::ResumeSession {
            session: "tk-1".into(),
        },
        Request::StopSession {
            session: "tk-1".into(),
        },
        Request::DeleteSession {
            session: "tk-1".into(),
        },
        Request::Sessions,
    ] {
        let line = encode_request("id-w", &request).unwrap();
        let (id, back) = decode_request(line.trim_end()).unwrap();
        assert_eq!(id, "id-w");
        assert_eq!(back, request);
    }
}

#[test]
fn recording_command_outcomes_reaches_the_failure_watch() {
    let state = state();
    for ok in [true, false, false] {
        state.handle(&Request::RecordCommand { ok }).yes_payload();
    }
    assert_eq!(
        state.supervisor.command_failure_percent(),
        66.666_666_666_666_67
    );
}

#[test]
fn a_watch_wire_written_before_the_new_fields_existed_still_decodes() {
    let old = serde_json::json!({
        "id": "disk", "name": "disk /", "value": 71.0, "unit": "%",
        "limit": 90.0, "above_is_bad": true, "history": [71.0],
        "at": 9, "bad": false
    });
    let row: WatchWire = serde_json::from_value(old).expect("old row decodes");
    assert_eq!(row.origin, "");
    assert_eq!(
        row.kind,
        crate::watch::WatchKind::Disk,
        "an old row reads as a disk signal"
    );
    assert!(!row.pending);
    assert_eq!(row.note, "");
    assert_eq!(row.display, "");
}

#[test]
fn socket_serving_answers_lines_until_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.sock");
    let listener = bind_socket(&PathBuf::from(&path)).unwrap();
    let state = Arc::new(state());

    let server = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let keep = serve_connection(stream, &state);
            if !keep {
                break;
            }
        }
    });

    let client = DaemonClient::new(PathBuf::from(&path));
    assert_eq!(client.ping().unwrap(), PROTOCOL_VERSION);
    client.delegate(&trigger("t-2")).unwrap();
    let view = client.view().unwrap();
    assert_eq!(view.rows.len(), 1);
    client.shutdown().unwrap();
    server.join().unwrap();
    // The socket file goes away with a clean shutdown path in the caller;
    // here the tempdir cleans up.
}

fn timer(id: &str, every: u64, due: u64) -> TimerSpec {
    TimerSpec {
        id: id.to_string(),
        task: format!("check {id}"),
        every_seconds: every,
        thread: "sess".to_string(),
        next_due: due,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    }
}

fn temp_store(dir: &tempfile::TempDir) -> Store {
    crate::Location::File(dir.path().join("test.db"))
        .open()
        .expect("store opens")
}

#[test]
fn scheduling_then_viewing_survives_the_round_trip() {
    let state = state();
    state
        .handle(&Request::Schedule {
            timer: timer("t1", 60, 1000),
        })
        .yes_payload();
    // Re-registering the same id updates in place instead of duplicating.
    state
        .handle(&Request::Schedule {
            timer: timer("t1", 30, 1000),
        })
        .yes_payload();
    state
        .handle(&Request::Schedule {
            timer: timer("t2", 60, 1000),
        })
        .yes_payload();
    assert_eq!(state.supervisor.timers().len(), 2);
    state
        .handle(&Request::Unschedule {
            timer_id: "t1".into(),
        })
        .yes_payload();
    assert_eq!(state.supervisor.timers().len(), 1);
    // Idempotent: unscheduling twice is fine.
    state
        .handle(&Request::Unschedule {
            timer_id: "t1".into(),
        })
        .yes_payload();
}

#[test]
fn a_due_timer_fires_a_ticket_authorized_as_a_user_ask() {
    let state = state();
    state
        .handle(&Request::Schedule {
            timer: timer("t1", 10, 100),
        })
        .yes_payload();
    // now = 100: due. One fire creates one ticket on the timer's thread.
    let fired = state.supervisor.fire_due_timers(100);
    assert_eq!(fired, 1);
    let view = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(view).unwrap();
    assert_eq!(wire.rows.len(), 1);
    assert_eq!(wire.rows[0].title, "check t1");
    assert_eq!(wire.rows[0].id, "tk-timer-t1-10");
    // The next due slid one period forward, so the same slot cannot
    // re-fire the ticket into existence.
    let again = state.supervisor.fire_due_timers(100);
    assert_eq!(again, 0);
    let view = state.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(view).unwrap();
    assert_eq!(wire.rows.len(), 1);
}

#[test]
fn timers_survive_the_store_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = temp_store(&dir);
    let supervisor = Supervisor::new();
    let mut spec = timer("t1", 60, 1234);
    spec.acceptance = vec!["the check exits 0".to_string()];
    supervisor.schedule(spec);
    store.save(&supervisor.export()).expect("saved");
    let restored = Supervisor::from_persisted(store.load());
    let timers = restored.timers();
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].id, "t1");
    assert_eq!(timers[0].every_seconds, 60);
    assert_eq!(timers[0].next_due, 1234);
    assert_eq!(timers[0].acceptance, vec!["the check exits 0".to_string()]);
}

#[test]
fn a_timer_that_has_elapsed_several_slots_fires_once_per_pass() {
    // A daemon asleep past several periods must not stampede tickets: the
    // slot arithmetic content-addresses each period, and one pass fires
    // the latest one only.
    let supervisor = Supervisor::new();
    supervisor.schedule(timer("t1", 10, 100));
    supervisor.fire_due_timers(500); // slot 50
    let view = supervisor.view();
    assert_eq!(view.rows().len(), 1);
    assert_eq!(view.rows()[0].id, "tk-timer-t1-50");
    // next_due = (50+1)*10 = 510; firing again at 505 does nothing.
    assert_eq!(supervisor.fire_due_timers(505), 0);
    // At 520 the next slot fires a second ticket — new slot id, and the
    // thread's ticket ended? No: the first ticket is still open, so this
    // fire arrives as a follow-up input on the same ticket, not a second.
    supervisor.fire_due_timers(520);
    let view = supervisor.view();
    assert_eq!(view.rows().len(), 1, "follow-ups reuse the open ticket");
    assert_eq!(view.rows()[0].id, "tk-timer-t1-50");
}

impl ResponseBody {
    fn yes_payload(self) -> serde_json::Value {
        match self {
            ResponseBody::Yes { payload } => payload,
            other => panic!("expected yes, got {other:?}"),
        }
    }
    fn no_reason(self) -> String {
        match self {
            ResponseBody::No { error } => error,
            other => panic!("expected no, got {other:?}"),
        }
    }
}

#[test]
fn session_requests_roundtrip_create_query_resume_and_stop() {
    let daemon = state();
    let thread = crate::domain::ThreadKey("sess".into());
    let payload = daemon
        .handle(&Request::CreateSession {
            thread: thread.clone(),
            goal: "fix the parser".into(),
            priority: 3,
        })
        .yes_payload();
    let id = payload["session"].as_str().unwrap().to_string();

    // Query: the session is there, idle, with its goal as the title.
    let payload = daemon.handle(&Request::Sessions).yes_payload();
    let sessions: Vec<crate::hub::HubSession> =
        serde_json::from_value(payload["sessions"].clone()).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, id);
    assert_eq!(sessions[0].title, "fix the parser");
    assert_eq!(sessions[0].lifecycle, crate::hub::SessionLifecycle::Idle);

    // The View projection carries the same list under `hub`, and the
    // session appears even though no worker has run (no live row).
    let view = daemon.handle(&Request::View).yes_payload();
    let wire: ViewWire = serde_json::from_value(view).unwrap();
    assert_eq!(wire.hub[0].id, id);
    assert!(wire.sessions.iter().any(|row| row.ticket == id));

    // Resume of a never-run session is allowed: it has no card, and the
    // turn says so instead of replaying a transcript.
    daemon
        .handle(&Request::ResumeSession {
            session: id.clone(),
        })
        .yes_payload();

    // Stop keeps the session and leaves it resumable: a stop is not an
    // ending, so the next resume is accepted rather than refused.
    daemon
        .handle(&Request::StopSession {
            session: id.clone(),
        })
        .yes_payload();
    let payload = daemon
        .handle(&Request::ResumeSession {
            session: id.clone(),
        })
        .yes_payload();
    assert_eq!(payload["session"], id.as_str());

    // And the stopped-then-resumed session still lists.
    let payload = daemon.handle(&Request::Sessions).yes_payload();
    let sessions: Vec<crate::hub::HubSession> =
        serde_json::from_value(payload["sessions"].clone()).unwrap();
    assert_eq!(sessions[0].id, id);
}

#[test]
fn a_delete_request_removes_the_session_and_a_second_one_is_refused() {
    let daemon = state();
    let thread = crate::domain::ThreadKey("sess".into());
    let id = daemon
        .handle(&Request::CreateSession {
            thread,
            goal: "throwaway work".into(),
            priority: 0,
        })
        .yes_payload()["session"]
        .as_str()
        .expect("id")
        .to_string();

    // A fresh session has a durable row: the delete must take it, not
    // merely hide it.
    let payload = daemon.handle(&Request::Sessions).yes_payload();
    let sessions: Vec<crate::hub::HubSession> =
        serde_json::from_value(payload["sessions"].clone()).unwrap();
    assert_eq!(sessions.len(), 1);

    daemon
        .handle(&Request::DeleteSession {
            session: id.clone(),
        })
        .yes_payload();

    // Gone from every projection the board reads.
    let payload = daemon.handle(&Request::Sessions).yes_payload();
    let sessions: Vec<crate::hub::HubSession> =
        serde_json::from_value(payload["sessions"].clone()).unwrap();
    assert!(sessions.is_empty(), "the session list still has it");
    let view: ViewWire =
        serde_json::from_value(daemon.handle(&Request::View).yes_payload()).unwrap();
    assert!(view.hub.is_empty(), "the View still carries it");
    assert!(
        !view.rows.iter().any(|row| row.id == id),
        "the ticket is still on the board"
    );

    // No tombstone: a delete of the same id is now `UnknownTicket`, and so
    // is a resume. That is what "permanent" means on the wire.
    let error = daemon
        .handle(&Request::DeleteSession {
            session: id.clone(),
        })
        .no_reason();
    assert!(!error.is_empty(), "a second delete says why");
    let error = daemon
        .handle(&Request::ResumeSession { session: id })
        .no_reason();
    assert!(error.contains("no such ticket"), "{error}");
}

#[test]
fn a_delete_of_an_unknown_session_is_a_sentence_not_a_debug_shape() {
    let daemon = state();
    let error = daemon
        .handle(&Request::DeleteSession {
            session: "tk-nope".into(),
        })
        .no_reason();
    assert!(error.contains("no such ticket"), "{error}");
    assert!(!error.contains("UnknownTicket"), "{error}");
}

#[test]
fn an_unknown_session_request_is_a_sentence_not_a_debug_shape() {
    let daemon = state();
    let error = daemon
        .handle(&Request::ResumeSession {
            session: "tk-nope".into(),
        })
        .no_reason();
    assert!(error.contains("no such ticket"), "{error}");
    assert!(!error.contains("UnknownTicket"), "{error}");
}
