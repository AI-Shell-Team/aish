use super::*;
use crate::card::ResultCard;
use crate::domain::{
    Actor, Assignment, AssignmentState, Basis, Mandate, Report, ReportState, Strength, ThreadKey,
    Ticket, TicketInput, Trigger, TriggerKind,
};
use crate::engine::Effect;
use crate::stage::Stage;
use crate::Refusal;

fn ticket(id: &str) -> Ticket {
    Ticket {
        id: id.to_string(),
        title: "do the thing".to_string(),
        mandate: Mandate {
            strength: Strength::Explicit,
            basis: Basis::Direct,
            scope: "do the thing".to_string(),
        },
        thread: ThreadKey("t".to_string()),
        ended: false,
        prereqs: Vec::new(),
        priority: 0,
        acceptance: Vec::new(),
        last_progress_at: 0,
        started_at: crate::watchdog::now_secs(),
        attempts: 0,
        retry_at: 0,
        attention: None,
        assignments: Vec::new(),
        inputs: vec![TicketInput {
            trigger_id: format!("h-{id}"),
            text: "do the thing".to_string(),
            read: false,
        }],
        card: None,
        conversing: false,
        origin: None,
        direct_command_approved: false,
    }
}

fn reported(mut ticket: Ticket, state: ReportState) -> Ticket {
    ticket.assignments.push(Assignment {
        id: format!("{}-1", ticket.id),
        state: AssignmentState::Ended,
        report: Some(Report {
            state,
            summary: "did it".to_string(),
            question: None,
            reviewed: false,
        }),
        worker: "aish-exec".to_string(),
    });
    ticket
}

#[test]
fn a_queued_ticket_reads_as_idle_and_a_running_one_as_running() {
    let fresh = ticket("tk-1");
    assert_eq!(lifecycle_of(&fresh, &[]), SessionLifecycle::Idle);
    let mut running = ticket("tk-2");
    running.assignments.push(Assignment {
        id: "tk-2-1".to_string(),
        state: AssignmentState::Running,
        report: None,
        worker: String::new(),
    });
    assert_eq!(lifecycle_of(&running, &[]), SessionLifecycle::Running);
}

#[test]
fn a_waiting_question_is_waiting_and_an_unblocked_failure_is_failed() {
    let mut asked = ticket("tk-3");
    asked.attention = Some("which branch?".to_string());
    assert_eq!(lifecycle_of(&asked, &[]), SessionLifecycle::Waiting);

    let blocked = reported(ticket("tk-4"), ReportState::Blocked);
    assert_eq!(lifecycle_of(&blocked, &[]), SessionLifecycle::Failed);
}

#[test]
fn a_ready_report_is_waiting_for_review_not_running() {
    let ready = reported(ticket("tk-5"), ReportState::Ready);
    assert_eq!(lifecycle_of(&ready, &[]), SessionLifecycle::Waiting);
}

#[test]
fn an_accepted_session_is_done_and_still_resumable() {
    let mut done = reported(ticket("tk-6"), ReportState::Ready);
    done.ended = true;
    assert_eq!(lifecycle_of(&done, &[]), SessionLifecycle::Done);
    assert!(SessionLifecycle::Done.can_resume());
}

#[test]
fn an_ended_ticket_reads_failed_when_the_reason_it_ended_was_a_failure() {
    // The watchdog retires a ticket by setting `ended` and recording the
    // report that says why. Reading that as `done` told the board a stalled
    // session had finished.
    let mut stalled = reported(ticket("tk-7"), ReportState::Failed);
    stalled.ended = true;
    assert_eq!(lifecycle_of(&stalled, &[]), SessionLifecycle::Failed);
    assert!(SessionLifecycle::Failed.can_resume());

    // A stop the person asked for leaves the last report alone, so it is
    // still a `done` session.
    let mut stopped = reported(ticket("tk-8"), ReportState::Ready);
    stopped.ended = true;
    assert_eq!(lifecycle_of(&stopped, &[]), SessionLifecycle::Done);
}

/// The hub says *what* a waiting session waits on, so the board and the
/// resume refusal can tell finished work from a question inside a turn.
#[test]
fn a_waiting_session_names_what_it_waits_on() {
    let mut asked = ticket("tk-ask");
    asked.attention = Some("which branch?".to_string());
    assert_eq!(wait_of(&asked, &[]), Some(SessionWait::Answer));

    let ready = reported(ticket("tk-review"), ReportState::Ready);
    assert_eq!(wait_of(&ready, &[]), Some(SessionWait::Review));

    // Every other lifecycle asks nothing, so there is nothing to name.
    for state in [
        ReportState::Progress,
        ReportState::Waiting,
        ReportState::Dropped,
    ] {
        assert_eq!(wait_of(&reported(ticket("tk-q"), state), &[]), None);
    }
    assert_eq!(wait_of(&ticket("tk-fresh"), &[]), None);
}

/// A review and a question must not produce the same refusal: only one of
/// them can be continued by typing.
#[test]
fn resuming_a_review_is_refused_for_its_own_reason() {
    let supervisor = crate::Supervisor::new();
    supervisor.receive(&Trigger {
        id: "h1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "do the thing".to_string(),
        thread: ThreadKey("th".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}
    supervisor
        .assignment_started(&id, false)
        .then_some(())
        .expect("a slot");
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "did it".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report");

    let refusal = supervisor.resume_session(&id).unwrap_err();
    let text = refusal.to_string();
    assert!(
        text.contains("acceptance"),
        "a review names acceptance, not an answer: {text}"
    );

    // And a question names the answer, so the two messages stay distinct.
    let other = crate::Supervisor::new();
    other.receive(&Trigger {
        id: "h2".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "solve it".to_string(),
        thread: ThreadKey("th-2".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    let qid = other.view().rows()[0].id.clone();
    while other.next_effect().is_some() {}
    other.assignment_started(&qid, false);
    other
        .report(
            &qid,
            Report {
                state: ReportState::Waiting,
                summary: "which branch?".to_string(),
                question: Some("which branch?".to_string()),
                reviewed: false,
            },
        )
        .expect("waiting report");
    let asked = other.resume_session(&qid).unwrap_err().to_string();
    assert!(asked.contains("answer"), "{asked}");
    assert_ne!(asked, text);
}

#[test]
fn only_settled_sessions_may_be_resumed() {
    // A running turn is already happening and a waiting one is parked on a
    // question a silent restart would throw away; both are refused.
    assert!(!SessionLifecycle::Running.can_resume());
    assert!(!SessionLifecycle::Waiting.can_resume());
}

#[test]
fn the_json_form_of_a_lifecycle_is_its_as_str_name() {
    // The IPC payload and the panel's parser share one vocabulary: serde's
    // lowercase rename and `as_str` must never disagree, or a daemon would
    // send "Idle" to a shell that compares against "idle".
    for state in [
        SessionLifecycle::Running,
        SessionLifecycle::Waiting,
        SessionLifecycle::Idle,
        SessionLifecycle::Done,
        SessionLifecycle::Failed,
    ] {
        let json = serde_json::to_value(state).unwrap();
        assert_eq!(json, serde_json::json!(state.as_str()));
        assert_eq!(
            serde_json::from_value::<SessionLifecycle>(json).unwrap(),
            state
        );
    }
}

#[test]
fn lifecycles_round_trip_through_their_wire_names() {
    for state in [
        SessionLifecycle::Running,
        SessionLifecycle::Waiting,
        SessionLifecycle::Idle,
        SessionLifecycle::Done,
        SessionLifecycle::Failed,
    ] {
        assert_eq!(SessionLifecycle::parse(state.as_str()), Some(state));
        assert_eq!(state.as_str().parse::<SessionLifecycle>(), Ok(state));
    }
    assert_eq!(SessionLifecycle::parse("sleeping"), None);
}

#[test]
fn the_same_goal_in_the_same_thread_hashes_to_one_id() {
    let thread = ThreadKey("sess-1".to_string());
    assert_eq!(
        session_base_id(&thread, "fix the parser"),
        session_base_id(&thread, "  fix the parser  ")
    );
    assert_ne!(
        session_base_id(&thread, "fix the parser"),
        session_base_id(&ThreadKey("sess-2".to_string()), "fix the parser")
    );
}

#[test]
fn actions_parse_for_every_verb_and_reject_the_rest() {
    let values = serde_json::json!([
        {"action": "create", "goal": "do it"},
        {"action": "Resume", "id": "tk-1"},
        {"action": "stop", "id": "tk-2"},
        {"action": "query", "id": "tk-3"},
        {"action": "Delete", "id": "tk-4"}
    ]);
    let values = values.as_array().unwrap().clone();
    let batch = parse_session_actions(&values);
    assert_eq!(batch.refusal, None);
    let actions = batch.actions;
    assert_eq!(
        actions[0],
        SessionAction::Create {
            goal: "do it".into()
        }
    );
    assert_eq!(actions[1], SessionAction::Resume { id: "tk-1".into() });
    assert_eq!(actions[2], SessionAction::Stop { id: "tk-2".into() });
    assert_eq!(actions[3], SessionAction::Query { id: "tk-3".into() });
    // `delete` is a verb of its own, not a stop: the irreversibility is the
    // model's explicit choice, and the verb name is the wire form a person
    // reads back in the CHAT line.
    assert_eq!(actions[4], SessionAction::Delete { id: "tk-4".into() });
    assert_eq!(actions[4].verb(), "delete");

    // Every defect refuses the batch whole: the readable half of a list
    // must never run while the rest is dropped, because the person cannot
    // tell which operations took effect from the line they are shown.
    for broken in [
        serde_json::json!({"action": "explode", "id": "tk-1"}),
        serde_json::json!({"action": "resume"}),
        serde_json::json!({"action": "delete"}),
        serde_json::json!({"action": "delete", "id": "tk 1; rm -rf /"}),
        serde_json::json!({"action": "create", "goal": ""}),
        serde_json::json!({"action": "stop", "id": "tk 1; rm -rf /"}),
        serde_json::json!("resume tk-1"),
    ] {
        let batch = parse_session_actions(std::slice::from_ref(&broken));
        assert!(batch.actions.is_empty(), "nothing runs for {broken}");
        assert!(
            matches!(batch.refusal, Some(SessionRefusal::Malformed(_))),
            "{broken}"
        );
    }
    // A refused batch still names a reason in one CHAT line.
    let detail = parse_session_actions(&[serde_json::json!({"action": "explode"})])
        .refusal
        .expect("refused")
        .detail();
    assert!(detail.contains("unreadable"), "{detail}");
}

#[test]
fn an_over_budget_batch_is_refused_whole_and_reported() {
    let too_many: Vec<_> = (0..MAX_ACTIONS + 1)
        .map(|_| serde_json::json!({"action": "query", "id": "tk-1"}))
        .collect();
    let batch = parse_session_actions(&too_many);
    assert!(
        batch.actions.is_empty(),
        "a truncated clean-up would leave a board nobody asked for"
    );
    assert_eq!(
        batch.refusal,
        Some(SessionRefusal::TooMany {
            requested: MAX_ACTIONS + 1,
            limit: MAX_ACTIONS
        })
    );
    assert!(!batch.is_empty(), "the refusal must reach CHAT");
    let detail = batch.refusal.unwrap().detail();
    assert!(detail.contains(&MAX_ACTIONS.to_string()), "{detail}");
    assert!(detail.contains("exceed"), "{detail}");
    // Exactly at the cap is still accepted.
    let at_cap: Vec<_> = (0..MAX_ACTIONS)
        .map(|_| serde_json::json!({"action": "query", "id": "tk-1"}))
        .collect();
    let batch = parse_session_actions(&at_cap);
    assert_eq!(batch.actions.len(), MAX_ACTIONS);
    assert_eq!(batch.refusal, None);
}

#[test]
fn a_create_goal_is_bounded_in_characters_not_bytes() {
    // A Chinese goal is three bytes per character: a byte budget would
    // refuse it at a third of the length an English goal gets, which is a
    // refusal the person cannot explain from what they typed.
    let cjk = "修".repeat(MAX_ACTION_GOAL);
    assert_eq!(cjk.chars().count(), MAX_ACTION_GOAL);
    assert!(
        cjk.len() > MAX_ACTION_GOAL * 2,
        "the bytes really do differ"
    );
    let batch = parse_session_actions(&[serde_json::json!({
        "action": "create",
        "goal": cjk,
    })]);
    assert_eq!(batch.refusal, None, "at the character limit is allowed");
    assert_eq!(batch.actions.len(), 1);

    let over = "修".repeat(MAX_ACTION_GOAL + 1);
    let batch = parse_session_actions(&[serde_json::json!({
        "action": "create",
        "goal": over,
    })]);
    assert!(batch.actions.is_empty());
    assert!(
        matches!(&batch.refusal, Some(SessionRefusal::Malformed(why)) if why.contains("too long")),
        "{:?}",
        batch.refusal
    );
}

#[test]
fn a_resume_prompt_carries_the_card_and_never_the_raw_summary() {
    let card = ResultCard {
        body: "changed the parser".to_string(),
        acceptance: Vec::new(),
        did: vec!["changed the parser".to_string()],
        artifacts: vec!["src/parse.rs".to_string()],
        open_questions: vec!["keep the old AST?".to_string()],
    };
    let prompt = resume_input(Some(&card));
    assert!(prompt.contains("changed the parser"), "{prompt}");
    assert!(prompt.contains("keep the old AST?"), "{prompt}");
    assert!(prompt.contains("do not redo work"), "{prompt}");
    assert!(crate::card::fits_tokens(
        &prompt,
        crate::card::card_token_budget()
    ));
}

#[test]
fn a_resume_without_a_card_says_so_instead_of_inviting_a_restart() {
    let prompt = resume_input(None);
    assert!(prompt.contains("produced no result card"), "{prompt}");
    assert!(crate::card::fits_tokens(
        &prompt,
        crate::card::card_token_budget()
    ));
}

// --- supervisor commands ------------------------------------------------

use crate::domain::ReportState as HubReportState;

fn supervisor() -> crate::Supervisor {
    crate::Supervisor::new()
}

fn thread() -> ThreadKey {
    ThreadKey("sess".to_string())
}

#[test]
fn creating_a_session_makes_one_ticket_with_a_stable_id_and_a_launch() {
    let supervisor = supervisor();
    let id = supervisor
        .create_session(&thread(), "fix the parser", 0)
        .expect("created");
    // Content-addressed: the same goal in the same thread is the same
    // session, so a repeated planner turn attaches instead of duplicating.
    assert_eq!(
        id,
        supervisor
            .create_session(&thread(), "fix the parser", 0)
            .unwrap()
    );
    assert_eq!(supervisor.sessions_overview().len(), 1);
    let session = supervisor.session(&id).expect("listed");
    assert_eq!(session.title, "fix the parser");
    assert_eq!(session.lifecycle, SessionLifecycle::Idle);
    assert_eq!(session.goal, "fix the parser");
    // A launch is queued: creating a session starts it, it does not wait
    // for another command.
    assert_eq!(supervisor.view().pending_effects(), 1);
}

#[test]
fn a_session_goal_cannot_be_empty() {
    let supervisor = supervisor();
    assert!(supervisor.create_session(&thread(), "   ", 0).is_err());
}

#[test]
fn a_finished_session_leaves_a_card_that_a_resume_hands_to_the_next_turn() {
    let supervisor = supervisor();
    let id = supervisor.create_session(&thread(), "fix it", 0).unwrap();
    assert!(supervisor.assignment_started(&id, false));
    supervisor
        .report(
            &id,
            Report {
                state: HubReportState::Ready,
                summary: "edited src/parse.rs and added a test".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("reported");

    let card = supervisor.session(&id).and_then(|s| s.card).expect("card");
    assert!(card.did.iter().any(|line| line.contains("src/parse.rs")));
    assert!(crate::card::fits_tokens(
        &card.one_line(),
        crate::card::card_token_budget()
    ));

    // Review the finished work, then resume it: the new turn's input is the
    // card, never the transcript.
    supervisor.accept(&id).expect("accepted");
    let resumed = supervisor.resume_session(&id).expect("resumed");
    assert_eq!(resumed, id);
    let inputs = supervisor.take_inputs(&id);
    let joined = inputs.join("\n");
    assert!(joined.contains("edited src/parse.rs"), "{joined}");
    assert!(joined.contains("do not redo work"), "{joined}");
    assert_eq!(
        supervisor.session(&id).unwrap().lifecycle,
        SessionLifecycle::Idle
    );
}

#[test]
fn resuming_a_running_or_waiting_session_is_refused() {
    let supervisor = supervisor();
    let running = supervisor.create_session(&thread(), "run it", 0).unwrap();
    assert!(supervisor.assignment_started(&running, false));
    supervisor
        .report(
            &running,
            Report {
                state: HubReportState::Progress,
                summary: "still going".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .unwrap();
    match supervisor.resume_session(&running) {
        Err(Refusal::NotApplicable(reason)) => assert!(reason.contains("running")),
        other => panic!("expected a refusal, got {other:?}"),
    }

    let waiting = supervisor
        .create_session(&thread(), "ask something", 0)
        .unwrap();
    assert!(supervisor.assignment_started(&waiting, false));
    supervisor
        .report(
            &waiting,
            Report {
                state: HubReportState::Blocked,
                summary: "which branch".to_string(),
                question: Some("which branch?".to_string()),
                reviewed: false,
            },
        )
        .unwrap();
    match supervisor.resume_session(&waiting) {
        Err(Refusal::NotApplicable(reason)) => {
            assert!(reason.contains("waiting"), "{reason}")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_late_tool_event_after_stop_cannot_bring_the_row_back() {
    // The stop generation gap: a worker that was told to stop can still
    // emit one last tool event. Writing it must not resurrect the row the
    // stop dropped, and the *resumed* turn must be the one that publishes
    // the next row — not the stopped turn.
    let supervisor = supervisor();
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
    assert!(supervisor.assignment_started(&id, false));

    // The turn that was running when the person pressed stop.
    let stopped_turn = supervisor.turn_token(&id);
    stopped_turn.edit("long job", |row| {
        row.state = crate::session::SessionState::Running
    });
    assert_eq!(supervisor.session_rows().len(), 1);

    supervisor.stop_session(&id).expect("stopped");
    // The row stays (the session is resumable) but reads as idle: no
    // spinner, no parked approval.
    let row = supervisor.session_rows().into_iter().next().expect("row");
    assert_eq!(row.state, crate::session::SessionState::Idle);
    assert!(row.approval.is_none());

    // The cancelled worker's last event arrives after the stop.
    stopped_turn.edit("", |row| {
        row.state = crate::session::SessionState::Running;
        row.record_tool("bash", "rm -rf build", None, 9);
    });
    let row = supervisor.session_rows().into_iter().next().expect("row");
    assert_eq!(
        row.state,
        crate::session::SessionState::Idle,
        "a stopped turn must not publish a running row"
    );
    assert!(row.tools.is_empty(), "nor a tool call it never finished");

    // A legal resume opens a fresh turn, which may publish again.
    supervisor.resume_session(&id).expect("resumed");
    let resumed_turn = supervisor.turn_token(&id);
    assert!(resumed_turn.is_live(), "a resumed turn can write");
    resumed_turn.edit("", |row| row.state = crate::session::SessionState::Running);
    assert_eq!(
        supervisor.session_rows()[0].state,
        crate::session::SessionState::Running
    );
    // And the stopped turn is still fenced out of it.
    stopped_turn.edit("", |row| row.state = crate::session::SessionState::Waiting);
    assert_eq!(
        supervisor.session_rows()[0].state,
        crate::session::SessionState::Running
    );
}

#[test]
fn accepting_a_session_retires_its_row_for_good() {
    let supervisor = supervisor();
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    let id = supervisor
        .create_session(&thread(), "review me", 0)
        .unwrap();
    assert!(supervisor.assignment_started(&id, false));
    let turn = supervisor.turn_token(&id);
    turn.edit("review me", |row| {
        row.state = crate::session::SessionState::Running
    });
    supervisor
        .report(
            &id,
            Report {
                state: HubReportState::Ready,
                summary: "did it".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("reported");

    supervisor.accept(&id).expect("accepted");
    assert!(
        supervisor.session_rows().is_empty(),
        "an accepted ticket keeps no session row"
    );
    // A tool event that was in flight when the accept landed is stale.
    turn.edit("", |row| {
        row.state = crate::session::SessionState::Running;
        row.record_tool("bash", "ls", None, 1);
    });
    assert!(
        supervisor.session_rows().is_empty(),
        "a late event must not resurrect an accepted session"
    );
}

#[test]
fn stopping_a_session_cancels_its_worker_and_keeps_it_resumable() {
    let supervisor = supervisor();
    let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
    assert!(supervisor.assignment_started(&id, false));
    supervisor
        .report(
            &id,
            Report {
                state: HubReportState::Progress,
                summary: "working".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .unwrap();
    // A follow-up queued behind the live turn must not survive the stop: it
    // was meant for a turn nobody wants any more.
    supervisor.say(&id, "also rename the module").expect("said");

    supervisor.stop_session(&id).expect("stopped");
    // The session is not over: it is idle and a resume is allowed.
    assert_eq!(
        supervisor.session(&id).unwrap().lifecycle,
        SessionLifecycle::Idle
    );
    let view = supervisor.view();
    let row = view.rows().iter().find(|row| row.id == id).expect("row");
    assert!(!matches!(row.stage, Stage::Ended), "{:?}", row.stage);
    // And a resume works.
    assert!(supervisor.resume_session(&id).is_ok());
}

#[test]
fn a_session_the_watchdog_failed_reads_failed_and_refuses_a_stop() {
    // The watchdog ends a ticket by setting `ended` itself and recording a
    // `failed` report. That must read `failed` (not `done`), must stay
    // resumable, and must refuse a stop because there is no live turn left
    // — the guard is the ticket's `ended` flag, not the derived lifecycle.
    let supervisor = std::sync::Arc::new(supervisor());
    let id = supervisor
        .create_session(&thread(), "never answers", 0)
        .unwrap();
    assert!(supervisor.assignment_started(&id, false));
    {
        let mut state = supervisor.state.lock();
        let ticket = state.tickets.iter_mut().find(|t| t.id == id).unwrap();
        ticket.ended = true;
        let assignment = ticket.assignments.last_mut().unwrap();
        assignment.state = AssignmentState::Ended;
        assignment.report = Some(Report {
            state: ReportState::Failed,
            summary: "stalled: no worker output for 301s; failed after 1 attempts".to_string(),
            question: None,
            reviewed: false,
        });
        // A retired ticket's slot is released, as `reap_stalled` does.
        state.running.retain(|running| running != &id);
    }
    assert_eq!(
        supervisor.session(&id).unwrap().lifecycle,
        SessionLifecycle::Failed
    );
    assert!(matches!(
        supervisor.stop_session(&id),
        Err(Refusal::AlreadyEnded(_))
    ));
    assert!(supervisor.resume_session(&id).is_ok());
}

#[test]
fn a_stop_reaches_a_worker_parked_on_an_approval() {
    // The defect this covers: a worker blocked in an approval waits on a
    // condvar, so a stop that only marked the ticket left it sitting out
    // the whole stall timeout while the panel said "stopped". The stop must
    // wake the waiter and answer `Denied`.
    let supervisor = std::sync::Arc::new(supervisor());
    let id = supervisor
        .create_session(&thread(), "risky job", 0)
        .unwrap();
    assert!(supervisor.assignment_started(&id, false));
    // The turn registers its stop switch the way the runtime does.
    let cancel = crate::runtime::CancelToken::new();
    supervisor.register_cancel(&id, cancel.clone());
    let decision = supervisor.request_decision(
        crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::High)
            .with_args("rm -rf /tmp/x")
            .why("destructive"),
    );
    let waiter = {
        let supervisor = std::sync::Arc::clone(&supervisor);
        let decision = decision.clone();
        std::thread::spawn(move || {
            supervisor.await_decision(&decision, std::time::Duration::from_secs(300))
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        supervisor
            .decision(&decision)
            .is_some_and(|d| d.state.is_pending()),
        "the approval must still be open before the stop"
    );

    supervisor.stop_session(&id).expect("stopped");
    // Denied, not the 300 s timeout: the waiter was woken by the stop.
    assert_eq!(
        waiter.join().expect("waiter"),
        crate::decision::DecisionState::Denied
    );
    assert!(
        cancel.is_cancelled(),
        "the turn's own token must be signalled too"
    );

    // A released turn drops its switch; a later stop has nothing to signal.
    supervisor.release_cancel(&id, &cancel);
    assert!(!supervisor.state.lock().cancels.contains_key(&id));
}

/// A session stop runs the turn's listeners, not only the flag.
///
/// The flag is what a polling loop sees; the listener is what an executor
/// registers to cancel a session token or kill a child. A stop that only
/// set the flag left a worker inside a blocking call untouched — the exact
/// "shows stopped, still working" defect — so this pins that the listener
/// has already run by the time `stop_session` returns.
#[test]
fn a_session_stop_runs_the_turns_cancel_listeners() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let supervisor = supervisor();
    let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
    assert!(supervisor.assignment_started(&id, false));
    let cancel = crate::runtime::CancelToken::new();
    let fired = std::sync::Arc::new(AtomicUsize::new(0));
    {
        let fired = std::sync::Arc::clone(&fired);
        cancel.on_cancel(std::sync::Arc::new(move || {
            fired.fetch_add(1, Ordering::SeqCst);
        }));
    }
    supervisor.register_cancel(&id, cancel.clone());

    supervisor.stop_session(&id).expect("stopped");

    assert_eq!(
        fired.load(Ordering::SeqCst),
        1,
        "the listener must run as part of the stop, not at the next poll"
    );
    assert!(cancel.is_cancelled(), "the flag is set as well");
}

#[test]
fn releasing_a_cancel_does_not_erase_a_newer_turns_switch() {
    // A watchdog relaunch can register a new token for the same ticket
    // before the old turn returns; the old turn's release must not remove
    // the switch the new turn depends on.
    let supervisor = supervisor();
    let id = supervisor
        .create_session(&thread(), "relaunched", 0)
        .unwrap();
    let old = crate::runtime::CancelToken::new();
    let new = crate::runtime::CancelToken::new();
    supervisor.register_cancel(&id, old.clone());
    supervisor.register_cancel(&id, new.clone());
    supervisor.release_cancel(&id, &old);
    assert!(
        supervisor.state.lock().cancels.contains_key(&id),
        "the newer turn's switch must survive the old turn's release"
    );
    supervisor.release_cancel(&id, &new);
    assert!(!supervisor.state.lock().cancels.contains_key(&id));
}

#[test]
fn a_query_lists_every_session_and_unknown_ids_are_absent() {
    let supervisor = supervisor();
    let id = supervisor.create_session(&thread(), "visible", 0).unwrap();
    let listed = supervisor.sessions_overview();
    assert!(listed.iter().any(|s| s.id == id));
    assert!(supervisor.session("tk-none").is_none());
}

#[test]
fn the_same_goal_after_a_stop_attaches_to_the_same_session() {
    // A stopped session keeps its id: re-planning the same request must
    // hand back the session that already carries it, not mint a duplicate.
    let supervisor = supervisor();
    let id = supervisor
        .create_session(&thread(), "throwaway work", 0)
        .unwrap();
    assert!(supervisor.assignment_started(&id, false));
    supervisor.stop_session(&id).expect("stopped");
    let again = supervisor
        .create_session(&thread(), "throwaway work", 0)
        .expect("attached");
    assert_eq!(again, id);
    assert_eq!(
        supervisor.session(&again).unwrap().lifecycle,
        SessionLifecycle::Idle
    );
}

#[test]
fn record_card_does_not_overwrite_a_real_card_with_an_empty_one() {
    let supervisor = supervisor();
    let id = supervisor.create_session(&thread(), "carded", 0).unwrap();
    supervisor.record_card(&id, ResultCard::default());
    assert!(supervisor.session(&id).unwrap().card.is_none());
    supervisor.record_card(
        &id,
        ResultCard {
            body: "did it".to_string(),
            acceptance: Vec::new(),
            did: vec!["did it".to_string()],
            artifacts: Vec::new(),
            open_questions: Vec::new(),
        },
    );
    assert!(supervisor.session(&id).unwrap().card.is_some());
}

#[test]
fn deleting_a_session_removes_it_for_good() {
    // The whole point of a hard delete: nothing of the session is left to
    // come back, and the id is unknown rather than revived.
    let supervisor = supervisor();
    let keep = supervisor.create_session(&thread(), "keep me", 0).unwrap();
    let gone = supervisor
        .create_session(&thread(), "throw me away", 0)
        .unwrap();

    supervisor.delete_session(&gone).expect("deleted");

    let listed = supervisor.sessions_overview();
    assert_eq!(listed.len(), 1, "only the untouched session is left");
    assert_eq!(listed[0].id, keep, "an unrelated session is not touched");
    assert!(supervisor.session(&gone).is_none());
    // Not resumable, and deleting twice is the same refusal: the id is
    // gone, not marked.
    assert_eq!(
        supervisor.resume_session(&gone),
        Err(Refusal::UnknownTicket(gone.clone()))
    );
    assert_eq!(
        supervisor.delete_session(&gone),
        Err(Refusal::UnknownTicket(gone.clone()))
    );
    // No effect of that ticket survives the delete.
    let queues = supervisor.state.lock();
    assert!(
        !queues.queue.iter().any(|queued| match &queued.effect {
            Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => {
                ticket_id == &gone
            }
            Effect::Cancel { .. } => false,
        }),
        "the deleted session's queued work is dropped"
    );
}

#[test]
fn deleting_an_unknown_session_is_a_refusal() {
    let supervisor = supervisor();
    assert_eq!(
        supervisor.delete_session("tk-nope"),
        Err(Refusal::UnknownTicket("tk-nope".to_string()))
    );
}

#[test]
fn deleting_a_running_session_cancels_its_worker_first() {
    // A delete must stop the work before it forgets the session: a worker
    // that kept running would be writing into a ticket that no longer
    // exists, and its slot would never be released.
    let supervisor = supervisor();
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
    assert!(supervisor.assignment_started(&id, false));
    let turn = supervisor.turn_token(&id);
    turn.edit("long job", |row| {
        row.state = crate::session::SessionState::Running
    });
    let cancel = crate::runtime::CancelToken::new();
    supervisor.register_cancel(&id, cancel.clone());

    supervisor.delete_session(&id).expect("deleted");

    assert!(cancel.is_cancelled(), "the running turn was signalled");
    assert!(
        !supervisor.state.lock().cancels.contains_key(&id),
        "and its stop switch went with the ticket"
    );
    assert!(
        !supervisor.state.lock().queue.iter().any(|queued| {
            matches!(&queued.effect, Effect::Cancel { ticket_id } if ticket_id == &id)
        }),
        "a signalled turn needs no queued cancel: that is why the id can go"
    );
    assert!(
        supervisor.session_rows().is_empty(),
        "the live row is gone with the session"
    );
    assert!(!supervisor.state.lock().running.contains(&id));

    // The cancelled turn's last event cannot bring the row back.
    turn.edit("", |row| {
        row.state = crate::session::SessionState::Running;
        row.record_tool("bash", "rm -rf build", None, 9);
    });
    assert!(
        supervisor.session_rows().is_empty(),
        "a deleted session's late event publishes nothing"
    );
}

#[test]
fn deleting_a_dispatched_session_without_its_switch_queues_a_cancel() {
    // The dispatch window: the slot is taken but the turn has not
    // registered its stop switch yet. Only the queued `Cancel` reaches it,
    // so the delete has to leave one behind.
    let supervisor = supervisor();
    let id = supervisor
        .create_session(&thread(), "just dispatched", 0)
        .unwrap();
    assert!(supervisor.assignment_started(&id, false));
    assert!(
        !supervisor.state.lock().cancels.contains_key(&id),
        "no turn has registered a switch yet"
    );

    supervisor.delete_session(&id).expect("deleted");

    assert!(
        supervisor.state.lock().queue.iter().any(|queued| {
            matches!(&queued.effect, Effect::Cancel { ticket_id } if ticket_id == &id)
        }),
        "the worker that has not polled a token is stopped through the queue"
    );
    // And that effect is never persisted: it names an id the board no
    // longer has.
    assert!(!supervisor
        .export()
        .effects
        .iter()
        .any(|(_, ticket)| ticket == &id));
}

#[test]
fn a_deleted_session_stays_deleted_after_a_restart() {
    // No tombstone means the durable row is simply gone: a restart must not
    // resurrect it from a marker, and the sessions around it must survive.
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("supervisor.db"))
        .open()
        .expect("store opens");
    let supervisor = supervisor();
    let keep = supervisor.create_session(&thread(), "keep me", 0).unwrap();
    let gone = supervisor
        .create_session(&thread(), "throw me away", 0)
        .unwrap();
    assert!(supervisor.assignment_started(&gone, false));
    supervisor.delete_session(&gone).expect("deleted");
    store.save(&supervisor.export()).expect("saved");

    let restored = crate::Supervisor::from_persisted(store.load());
    assert!(
        restored.session(&gone).is_none(),
        "not back after a restart"
    );
    assert!(restored.session(&keep).is_some(), "its neighbour survived");
    assert_eq!(
        restored.resume_session(&gone),
        Err(Refusal::UnknownTicket(gone.clone()))
    );
    // Nothing durable names the deleted id — not even the cancel the delete
    // queued for the running process, which does not survive a restart.
    let queued = supervisor.export().effects;
    assert!(
        !queued.iter().any(|(_, ticket)| ticket == &gone),
        "no effect of the deleted session is persisted: {queued:?}"
    );
}

#[test]
fn deleting_a_prerequisite_releases_its_dependents() {
    // A prerequisite id that resolves to nothing is `Pending` forever, so a
    // dependent would sit on the board with nothing that could release it.
    let supervisor = supervisor();
    let upstream = supervisor.create_session(&thread(), "first", 0).unwrap();
    let downstream = supervisor.create_session(&thread(), "second", 0).unwrap();
    supervisor.set_prereqs(&downstream, vec![upstream.clone()]);

    supervisor.delete_session(&upstream).expect("deleted");

    assert!(
        supervisor.open_prereqs(&downstream).is_empty(),
        "the dangling edge was dropped"
    );
    {
        let state = supervisor.state.lock();
        assert!(
            !state
                .tickets
                .iter()
                .find(|ticket| ticket.id == downstream)
                .expect("dependent still there")
                .prereqs
                .contains(&upstream),
            "the dependent no longer names the deleted session"
        );
    }
    // And it is dispatchable: the gate it was waiting on is gone rather
    // than permanently pending.
    assert!(
        supervisor.assignment_started(&downstream, false),
        "the released dependent can run"
    );
}

#[test]
fn deleting_a_session_drops_its_open_approval_but_keeps_the_audit() {
    // A pending card asks a person to authorize work in a session that no
    // longer exists; an answered one is the record of a gate that really
    // happened and stays.
    let supervisor = supervisor();
    let id = supervisor
        .create_session(&thread(), "risky job", 0)
        .unwrap();
    let pending = supervisor.request_decision(
        crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::High)
            .with_args("rm -rf /tmp/x")
            .why("destructive"),
    );
    let answered = supervisor.request_decision(
        crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::Medium)
            .with_args("make clean")
            .why("bounded"),
    );
    supervisor.decide(&answered, true).expect("answered");
    assert_eq!(supervisor.pending_decisions().len(), 1);

    supervisor.delete_session(&id).expect("deleted");

    assert!(
        supervisor.decision(&pending).is_none(),
        "the unanswerable card left with its session"
    );
    assert!(
        supervisor
            .decision(&answered)
            .is_some_and(|decision| !decision.is_pending()),
        "the audit of an answered gate is kept"
    );
    assert!(supervisor.pending_decisions().is_empty());
}

#[test]
fn deleting_a_session_forgets_its_bookkeeping() {
    // Three caches keyed by ticket id: the prerequisite-card budget and the
    // two output watermarks (line ring and block ring). All are small, but
    // a content-addressed id is re-minted by the same request, so a leftover
    // entry would make the new session skip its prerequisite cards and its
    // first progress stamp.
    let supervisor = supervisor();
    let id = supervisor.create_session(&thread(), "bookkept", 0).unwrap();
    supervisor.dependency_cards.lock().insert(id.clone());
    supervisor
        .output_marks
        .lock()
        .insert(id.clone(), crate::watchdog::OutputMark::default());
    supervisor
        .block_marks
        .lock()
        .insert(id.clone(), crate::watchdog::BlockMark::default());

    supervisor.delete_session(&id).expect("deleted");

    assert!(!supervisor.dependency_cards.lock().contains(&id));
    assert!(!supervisor.output_marks.lock().contains_key(&id));
    assert!(!supervisor.block_marks.lock().contains_key(&id));
}

#[test]
fn an_idle_session_is_deleted_without_a_cancel() {
    // A session nobody is running has nothing to stop. Queueing a cancel
    // anyway would leave the board counting one pending effect for an id
    // that no longer exists.
    let supervisor = supervisor();
    let id = supervisor
        .create_session(&thread(), "never started", 0)
        .unwrap();
    // Drain the create's launch so only the delete's own effects remain.
    let _ = supervisor.next_effect();
    assert!(supervisor.state.lock().queue.iter().next().is_none());

    supervisor.delete_session(&id).expect("deleted");

    assert!(
        supervisor.state.lock().queue.iter().next().is_none(),
        "an idle delete queues nothing"
    );
    assert_eq!(supervisor.view().pending_effects(), 0);
}

#[test]
fn the_same_request_after_a_delete_mints_a_fresh_session_under_the_same_id() {
    // The documented price of a hard delete: ids are content-addressed, so
    // the next identical request is the same id again — a new session with
    // no memory of the deleted one, and one that may publish a row (the
    // delete retired the id, so a plain mint would stay permanently fenced).
    let supervisor = supervisor();
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    let id = supervisor.create_session(&thread(), "same job", 0).unwrap();
    assert!(supervisor.assignment_started(&id, false));
    let turn = supervisor.turn_token(&id);
    turn.edit("same job", |row| {
        row.state = crate::session::SessionState::Running
    });
    supervisor.delete_session(&id).expect("deleted");
    assert!(supervisor.session_rows().is_empty());

    let again = supervisor
        .create_session(&thread(), "same job", 0)
        .expect("minted again");
    assert_eq!(
        again, id,
        "content-addressed: the same request, the same id"
    );
    // The new session starts from nothing: no card, no assignment history.
    let session = supervisor.session(&again).expect("listed again");
    assert!(session.card.is_none(), "the deleted session's card is gone");
    assert_eq!(session.lifecycle, SessionLifecycle::Idle);
    assert!(supervisor.assignment_started(&again, false));

    // Its turn can publish a row: the delete's retirement did not outlive
    // the id being minted again.
    let fresh = supervisor.turn_token(&again);
    fresh.edit("same job", |row| {
        row.state = crate::session::SessionState::Running
    });
    assert_eq!(
        supervisor.session_rows().len(),
        1,
        "the new session's turn owns a row"
    );
    // The deleted session's old turn is still fenced out of it.
    turn.edit("", |row| row.state = crate::session::SessionState::Waiting);
    assert_eq!(
        supervisor.session_rows()[0].state,
        crate::session::SessionState::Running
    );
}
