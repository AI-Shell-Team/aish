use super::*;
use crate::domain::{Actor, ThreadKey, TriggerKind};
use crate::engine::Outcome;

fn ask(text: &str, thread: &str) -> Trigger {
    Trigger {
        id: format!("h-{text}"),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: text.to_string(),
        thread: ThreadKey(thread.to_string()),
        acceptance: Vec::new(),
        at: 0,
    }
}

#[test]
fn a_mid_turn_say_is_taken_once_and_not_repeated_by_the_next_turn() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("deploy the api", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    // The turn's starting prompt is taken before the worker runs; only what
    // arrives after that is mid-turn.
    let _ = supervisor.take_inputs(&id);

    supervisor.say(&id, "use the staging key").expect("said");
    let says = supervisor.take_mid_turn_says(&id);
    assert_eq!(says.len(), 1, "the correction reaches the running turn");
    assert_eq!(says[0].1, "use the staging key");
    assert!(
        says[0].0.starts_with(SAY_PREFIX),
        "the take reports the input id, so a lost write can be put back"
    );
    assert!(
        supervisor.take_mid_turn_says(&id).is_empty(),
        "one message is delivered to one step, not every step"
    );

    // A turn that ended before the child drained the message makes it
    // unread again, in place, and queues the dispatch that the ended turn
    // consumed with its effect.
    while supervisor.next_effect().is_some() {}
    supervisor.restore_mid_turn_says(&id, &[says[0].0.clone()]);
    let effect = supervisor.next_effect().expect("a deliver is queued");
    assert!(matches!(
        effect.effect,
        crate::engine::Effect::Deliver { .. }
    ));
    assert_eq!(
        supervisor.take_mid_turn_says(&id),
        vec![(says[0].0.clone(), "use the staging key".to_string())],
        "an undelivered correction is unread again"
    );
    assert!(
        supervisor.take_inputs(&id).is_empty(),
        "a message the running turn took must not start another turn"
    );
}

#[test]
fn a_ticket_with_unfinished_prereqs_cannot_take_a_slot() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("first", "dag"));
    supervisor.receive(&ask("second", "dag-2"));
    let view = supervisor.view();
    let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
    let (first, second) = (ids[0], ids[1]);
    // second waits on first.
    supervisor.set_prereqs(second, vec![first.to_string()]);
    assert_eq!(supervisor.open_prereqs(second), vec![first.to_string()]);
    // first has no prereqs and can start.
    assert!(supervisor.assignment_started(first, false));
    // second is blocked: no slot, no failure.
    assert!(!supervisor.assignment_started(second, false));
    assert!(!supervisor.open_prereqs(second).is_empty());
    // first delivers what second needs.
    supervisor
        .report(first, report(ReportState::Ready, None))
        .expect("first finished");
    assert!(supervisor.open_prereqs(second).is_empty());
    // The gate now lets second through.
    assert!(supervisor.assignment_started(second, false));
}

/// Build a ticket graph: `("a", &[], 0)` is a root, `("b", &["a"], 3)` a
/// step waiting on `a` with priority 3. Returns the ids in the given order.
fn graph(supervisor: &Supervisor, steps: &[(&str, &[&str], u8)]) -> Vec<String> {
    let id = |name: &str| format!("tk-h-{name}");
    for (name, _, priority) in steps {
        supervisor.receive(&ask(name, name));
        supervisor.set_priority(&id(name), *priority);
    }
    for (name, prereqs, _) in steps {
        let prereqs = prereqs.iter().map(|dep| id(dep)).collect();
        supervisor.set_prereqs(&id(name), prereqs);
    }
    steps.iter().map(|(name, _, _)| id(name)).collect()
}

/// Take the launch for `ticket` and start it, as a pass would.
fn graph_launch(supervisor: &Supervisor, ticket: &str) {
    assert_eq!(next_launch(supervisor).as_deref(), Some(ticket));
    assert!(supervisor.assignment_started(ticket, false));
}

fn next_launch(supervisor: &Supervisor) -> Option<String> {
    match supervisor.next_effect()?.effect {
        Effect::Launch { ticket_id } => Some(ticket_id),
        other => panic!("expected a launch, got {other:?}"),
    }
}

#[test]
fn a_higher_priority_launch_is_taken_first() {
    let supervisor = Supervisor::new();
    let ids = graph(
        &supervisor,
        &[("low", &[], 1), ("high", &[], 9), ("middle", &[], 5)],
    );
    // Queue order is creation order; dispatch order is urgency order.
    assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[1].as_str()));
    assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[2].as_str()));
    assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[0].as_str()));
    assert!(next_launch(&supervisor).is_none());
}

#[test]
fn equal_priority_launches_keep_creation_order() {
    let supervisor = Supervisor::new();
    let ids = graph(
        &supervisor,
        &[("first", &[], 4), ("second", &[], 4), ("third", &[], 4)],
    );
    assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[0].as_str()));
    assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[1].as_str()));
    assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[2].as_str()));
}

#[test]
fn raising_a_priority_reorders_a_launch_that_is_already_queued() {
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("old", &[], 0), ("new", &[], 1)]);
    supervisor.set_priority(&ids[0], 20);
    assert_eq!(
        next_launch(&supervisor).as_deref(),
        Some(ids[0].as_str()),
        "the queue is ranked when an effect is taken, not when enqueued"
    );
}

#[test]
fn a_launch_whose_prerequisite_succeeded_is_offered_and_runs() {
    // The pipeline's second half: after upstream delivers, the dependent
    // becomes runnable without anyone touching it.
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
    graph_launch(&supervisor, &ids[0]);
    supervisor
        .report(&ids[0], report(ReportState::Ready, None))
        .expect("upstream delivered");

    assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[1].as_str()));
    assert!(supervisor.assignment_started(&ids[1], false));
    let view = supervisor.view();
    let row = |id: &str| {
        view.rows()
            .iter()
            .find(|row| row.id == id)
            .expect("row")
            .clone()
    };
    assert!(row(&ids[1]).blocked_by.is_empty());
    assert_eq!(row(&ids[1]).stage, Stage::Working { queued: false });
}

#[test]
fn a_held_ticket_does_not_keep_its_deliver_queued() {
    // A message to a ticket whose dependency died would sit in the queue
    // forever; it is dropped instead, and the input stays unread for the
    // run that eventually happens.
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
    let (up, down) = (ids[0].clone(), ids[1].clone());
    graph_launch(&supervisor, &up);
    supervisor
        .report(&up, report(ReportState::Failed, None))
        .expect("failed");
    supervisor.say(&down, "keep going").expect("said");
    assert_eq!(
        supervisor.view().pending_effects(),
        0,
        "an effect that can never run must not stay queued"
    );
    assert!(supervisor.next_effect().is_none());
}

#[test]
fn a_deliver_is_not_preempted_by_a_newer_launch() {
    // A message to an existing worker must not wait behind fresh work.
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("work", &[], 0)]);
    let _ = supervisor.next_effect();
    supervisor.say(&ids[0], "keep going").expect("said");
    supervisor.receive(&ask("urgent", "urgent"));
    supervisor.set_priority("tk-h-urgent", 255);

    let effect = supervisor.next_effect().expect("queued");
    assert_eq!(
        effect.effect.kind(),
        "deliver",
        "the deliver was queued first and belongs to live work"
    );
}

#[test]
fn a_downstream_ticket_is_held_while_its_prereq_fails() {
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("up", &[], 5), ("down", &["up"], 5)]);
    let (up, down) = (ids[0].clone(), ids[1].clone());

    // The root's launch is handed out; the dependent's stays queued but is
    // never offered while its prerequisite is in flight, so it cannot hold
    // up a pass or starve work that is ready.
    assert_eq!(next_launch(&supervisor).as_deref(), Some(up.as_str()));
    assert!(supervisor.assignment_started(&up, false));
    assert_eq!(
        next_launch(&supervisor),
        None,
        "a launch whose prerequisite is in flight must not be offered"
    );
    assert_eq!(supervisor.running_count(), 1, "only the root holds a slot");
    supervisor
        .report(&up, report(ReportState::Failed, None))
        .expect("upstream failed");

    let view = supervisor.view();
    let row = view
        .rows()
        .iter()
        .find(|row| row.id == down)
        .expect("downstream row");
    assert_eq!(
        row.stage,
        Stage::Person(PersonAction::Blocked),
        "a failed prerequisite must show as blocked, not queued"
    );
    assert!(
        row.detail.contains(&up),
        "the blocker is named: {}",
        row.detail
    );
    assert!(!row.retryable, "retry belongs to the blocker");
    assert!(
        supervisor.next_effect().is_none(),
        "a launch that can never run must not stay queued"
    );
}

#[test]
fn retrying_a_failed_prereq_to_success_unblocks_the_downstream_ticket() {
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
    let (up, down) = (ids[0].clone(), ids[1].clone());
    while supervisor.next_effect().is_some() {}

    assert!(supervisor.assignment_started(&up, false));
    supervisor
        .report(&up, report(ReportState::Failed, None))
        .expect("upstream failed");
    assert_eq!(
        supervisor.retry(&down),
        Err(Refusal::NotApplicable("retry does not apply here")),
        "the downstream ticket cannot be retried past its blocker"
    );

    supervisor.retry(&up).expect("the blocker is retryable");
    // The retry queues a deliver for the blocker; run it, then report.
    while supervisor.next_effect().is_some() {}
    supervisor
        .report(&up, report(ReportState::Ready, None))
        .expect("upstream delivered");

    let view = supervisor.view();
    let row = view
        .rows()
        .iter()
        .find(|row| row.id == down)
        .expect("downstream row");
    assert_ne!(row.stage, Stage::Person(PersonAction::Blocked));
    let launch = next_launch(&supervisor).expect("downstream is launched");
    assert_eq!(launch, down);
}

#[test]
fn a_stopped_prereq_blocks_downstream_but_a_crashed_one_does_not() {
    // A stopped ticket will never deliver. An interrupted one is being
    // re-dispatched, so its dependent must keep waiting.
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
    let (up, down) = (ids[0].clone(), ids[1].clone());
    while supervisor.next_effect().is_some() {}

    let tickets = supervisor.state.lock().tickets.clone();
    let down_ticket = tickets.iter().find(|t| t.id == down).unwrap();
    assert_eq!(
        crate::stage::blocked_by(down_ticket, &tickets),
        None,
        "an unfinished prerequisite blocks nothing yet"
    );

    let mut interrupted = tickets.clone();
    for ticket in &mut interrupted {
        if ticket.id == up {
            ticket.assignments = vec![Assignment {
                id: "a-1".to_string(),
                state: AssignmentState::Interrupted,
                report: None,
                worker: "aish".to_string(),
            }];
        }
    }
    let down_ticket = interrupted.iter().find(|t| t.id == down).unwrap();
    assert_eq!(
        crate::stage::blocked_by(down_ticket, &interrupted),
        None,
        "a crash-interrupted upstream is still on its way"
    );

    supervisor.stop(&up).expect("stopped");
    let tickets = supervisor.state.lock().tickets.clone();
    let down_ticket = tickets.iter().find(|t| t.id == down).unwrap();
    assert_eq!(
        crate::stage::blocked_by(down_ticket, &tickets),
        Some(up.clone()),
        "a stopped upstream can never deliver"
    );
}

#[test]
fn a_dependency_cycle_reads_as_blocked_and_never_queues_forever() {
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("a", &[], 0), ("b", &["a"], 0)]);
    let (a, b) = (ids[0].clone(), ids[1].clone());
    while supervisor.next_effect().is_some() {}
    // Close the loop: a waits on b, which waits on a.
    supervisor.set_prereqs(&a, vec![b.clone()]);

    let view = supervisor.view();
    let row = |id: &str| {
        view.rows()
            .iter()
            .find(|row| row.id == id)
            .expect("row")
            .clone()
    };
    for id in [&a, &b] {
        let row = row(id);
        assert_eq!(
            row.stage,
            Stage::Person(PersonAction::Blocked),
            "{id} sits on a cycle and can never run"
        );
        assert!(
            row.detail.contains("cycle"),
            "the reason is named: {}",
            row.detail
        );
        assert!(!row.retryable, "a cycle is not a retryable failure");
    }
    // Neither ticket is dispatched: the effect is refused, not deferred.
    assert!(!supervisor.assignment_started(&a, false));
    assert!(!supervisor.assignment_started(&b, false));
    assert!(supervisor.running_count() == 0);
}

#[test]
fn a_long_dependency_chain_is_detected_without_recursion() {
    // The walk is iterative, so a chain deeper than the stack must still
    // terminate with an answer rather than overflowing.
    let supervisor = Supervisor::new();
    let names: Vec<String> = (0..500).map(|i| format!("n{i}")).collect();
    for name in &names {
        supervisor.receive(&ask(name, name));
    }
    let ids: Vec<String> = names.iter().map(|name| format!("tk-h-{name}")).collect();
    for window in ids.windows(2) {
        supervisor.set_prereqs(&window[1], vec![window[0].clone()]);
    }
    // Close the loop at the far end.
    supervisor.set_prereqs(&ids[0], vec![ids[ids.len() - 1].clone()]);

    let tickets = supervisor.state.lock().tickets.clone();
    for ticket in &tickets {
        assert!(
            crate::stage::dependency_cycle(ticket, &tickets).is_some(),
            "{} closes the cycle",
            ticket.id
        );
    }
    assert!(crate::stage::dependency_cycle(&tickets[0], &tickets).is_some());
}

#[test]
fn an_independent_ticket_is_never_held_by_another_ticket_s_failure() {
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("up", &[], 0), ("unrelated", &[], 0)]);
    while supervisor.next_effect().is_some() {}
    assert!(supervisor.assignment_started(&ids[0], false));
    supervisor
        .report(&ids[0], report(ReportState::Failed, None))
        .expect("failed");
    // The unrelated ticket was launched and is untouched by the failure.
    assert!(supervisor.assignment_started(&ids[1], false));
}

#[test]
fn redeclaring_prereqs_replaces_the_list() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("a", "t1"));
    supervisor.receive(&ask("b", "t2"));
    supervisor.receive(&ask("c", "t3"));
    let view = supervisor.view();
    let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    supervisor.set_prereqs(c, vec![a.to_string()]);
    supervisor.set_prereqs(c, vec![b.to_string()]);
    assert_eq!(supervisor.open_prereqs(c), vec![b.to_string()]);
}

#[test]
fn a_row_goal_is_the_ticket_creating_ask() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("rotate the tokens", "t1"));
    let view = supervisor.view();
    let row = &view.rows()[0];
    assert_eq!(row.goal, "rotate the tokens");
}

#[test]
fn prereqs_survive_a_store_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("t.db"))
        .open()
        .expect("store");
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("a", "t1"));
    supervisor.receive(&ask("b", "t2"));
    let view = supervisor.view();
    let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
    supervisor.set_prereqs(ids[1], vec![ids[0].to_string()]);
    store.save(&supervisor.export()).expect("saved");
    let restored = Supervisor::from_persisted(store.load());
    assert_eq!(restored.open_prereqs(ids[1]), vec![ids[0].to_string()]);
}

/// A save is snapshot-then-write, so two threads saving at once could land
/// the writes in the opposite order and leave the older snapshot on disk.
/// [`Supervisor::save`] serialises the pair: a save cannot finish while the
/// choke point is held, so snapshots land in the order they were taken.
#[test]
fn a_save_cannot_overtake_the_snapshot_writer_ahead_of_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("t.db"))
        .open()
        .expect("store");
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("persist me", "t1"));

    // Stand in for a save that already took its snapshot and is writing.
    let held = SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let saver = Arc::clone(&supervisor);
    let thread_store = store.clone();
    let handle = std::thread::spawn(move || {
        started_tx.send(()).expect("signal");
        let result = saver.save(&thread_store);
        done_tx.send(()).expect("signal");
        result
    });
    started_rx.recv().expect("thread started");
    assert!(
        done_rx.recv_timeout(Duration::from_millis(500)).is_err(),
        "a save must not overtake the one holding the choke point"
    );

    drop(held);
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("save finished once the lock was released");
    handle.join().expect("thread").expect("saved");
    let restored = Supervisor::from_persisted(store.load());
    assert_eq!(
        restored.view().rows().len(),
        1,
        "the write landed after the snapshot was taken"
    );
}

/// F7.12: a ticket keeps the second it was created across a store round
/// trip, so the elapsed line survives a daemon restart.
#[test]
fn started_at_survives_a_store_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("t.db"))
        .open()
        .expect("store");
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("work", "t1"));
    let started = supervisor.view().rows()[0].started_at;
    assert!(started > 0, "creation stamps the clock");
    store.save(&supervisor.export()).expect("saved");
    let restored = Supervisor::from_persisted(store.load());
    assert_eq!(restored.view().rows()[0].started_at, started);
}

/// A store written before `started_at` existed backfills from the
/// progress stamp instead of showing an epoch-wide elapsed line.
#[test]
fn a_ticket_without_a_started_at_backfills_from_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("t.db");
    let store = crate::store::Location::File(path.clone())
        .open()
        .expect("store");
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("old", "t1"));
    store.save(&supervisor.export()).expect("saved");
    // Simulate an older schema: wipe the column's values back to 0.
    let conn = rusqlite::Connection::open(&path).expect("reopen");
    conn.execute_batch("UPDATE ticket SET started_at = 0;")
        .expect("wipe");
    drop(conn);
    let store = crate::store::Location::File(path)
        .open()
        .expect("reopen store");
    let restored = Supervisor::from_persisted(store.load());
    let view = restored.view();
    let row = &view.rows()[0];
    // The backfilled started_at equals the progress stamp, not 0.
    assert!(
        row.started_at > 0,
        "a wiped started_at must backfill from last_progress_at"
    );
}

fn report(state: ReportState, question: Option<&str>) -> Report {
    Report {
        state,
        summary: "did things".to_string(),
        question: question.map(str::to_string),
        reviewed: false,
    }
}

#[test]
fn a_user_ask_creates_a_ticket_and_queues_a_launch() {
    let supervisor = Supervisor::new();
    let decision = supervisor.receive(&ask("fix the parser", "th1"));
    assert!(matches!(decision, Some(Decision::Accept(_))));

    let view = supervisor.view();
    assert_eq!(view.rows().len(), 1);
    assert_eq!(view.rows()[0].title, "fix the parser");
    assert_eq!(view.rows()[0].stage, Stage::Working { queued: true });

    let effect = supervisor.next_effect().expect("launch queued");
    assert_eq!(effect.effect.kind(), "launch");
}

#[test]
fn a_second_ask_on_the_same_thread_joins_the_open_ticket() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("first", "th1"));
    supervisor.receive(&ask("second", "th1"));
    assert_eq!(
        supervisor.view().rows().len(),
        1,
        "work on one thread belongs to one ticket"
    );
}

#[test]
fn a_background_task_without_a_ticket_starts_nothing() {
    let supervisor = Supervisor::new();
    let mut trigger = ask("done", "th9");
    trigger.kind = TriggerKind::TaskDone;
    trigger.actor = Actor::Task;
    let decision = supervisor.receive(&trigger);
    assert!(matches!(decision, Some(Decision::Ignore(_))));
    assert!(supervisor.view().rows().is_empty());
}

#[test]
fn slots_are_bounded_and_a_person_gets_an_extra_one() {
    let supervisor = Supervisor::new();
    for i in 0..MAX_WORKERS {
        supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
        assert!(
            supervisor.assignment_started(&format!("tk-h-t{i}"), false),
            "slot {i} should be free"
        );
    }
    supervisor.receive(&ask("overflow", "thx"));
    assert!(
        !supervisor.assignment_started("tk-h-overflow", false),
        "the normal slots are full"
    );
    assert!(
        supervisor.assignment_started("tk-h-overflow", true),
        "a person must never be blocked by queued work"
    );
}

#[test]
fn a_question_moves_the_ticket_to_awaiting_answer() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(&id, report(ReportState::Progress, Some("which file?")))
        .expect("report accepted");

    let view = supervisor.view();
    assert_eq!(view.rows()[0].stage, Stage::Person(PersonAction::Answer));
    assert_eq!(view.rows()[0].question.as_deref(), Some("which file?"));
    assert_eq!(view.waiting_count(), 1);
}

#[test]
fn answering_clears_the_question_and_requeues_the_worker() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(&id, report(ReportState::Progress, Some("which file?")))
        .unwrap();
    let _ = supervisor.next_effect();

    supervisor.answer(&id, "parser.rs").expect("answered");
    assert!(supervisor.view().rows()[0].question.is_none());
    let effect = supervisor.next_effect().expect("deliver queued");
    assert_eq!(effect.effect.kind(), "deliver");
}

#[test]
fn answering_without_a_question_is_refused() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    assert_eq!(
        supervisor.answer(&id, "x"),
        Err(Refusal::NotApplicable("no open question"))
    );
}

/// A worker that says it cannot continue is not running any more.
///
/// The regression this pins: `ends_turn` listed only the handing-back
/// reports, so `Failed` and `Blocked` left the assignment — and the worker
/// slot — marked running. Three such failures filled `MAX_WORKERS` with
/// tickets that hold nothing, no further work could be dispatched, and the
/// row's own detail said the worker had already reported. A restart made it
/// worse: `from_persisted` treats a persisted `Running` as a crash and
/// re-dispatches a ticket whose agent chose to stop.
#[test]
fn a_worker_that_stops_is_not_left_holding_its_slot() {
    for state in [ReportState::Failed, ReportState::Blocked] {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        assert_eq!(supervisor.running_count(), 1, "{state:?}: the turn began");

        supervisor
            .report(&id, report(state, None))
            .expect("report accepted");

        assert_eq!(
            supervisor.running_count(),
            0,
            "{state:?}: a worker that stopped must release its slot"
        );
        let assignment = &supervisor.state.lock().tickets[0].assignments[0];
        assert_eq!(
            assignment.state,
            AssignmentState::Ended,
            "{state:?}: the turn is over, not interrupted and not running"
        );
        assert_eq!(
            assignment.report.as_ref().map(|report| report.state),
            Some(state),
            "{state:?}: the report is still the record of how it ended"
        );
    }
}

/// A failure with retry budget left is re-dispatched, and the re-dispatch
/// keeps the slot accounting honest rather than stacking a second holder.
#[test]
fn an_auto_retried_failure_leaves_one_attempt_at_a_time() {
    let supervisor = Supervisor::new();
    // No backoff: this test is about slot accounting, and the delay has its
    // own test below.
    supervisor.set_retry_policy(RetryPolicy::new(2, 0));
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "the file was not created".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report accepted");

    assert_eq!(
        supervisor.running_count(),
        0,
        "the failed turn released its slot before the retry was queued"
    );
    let deliver = std::iter::from_fn(|| supervisor.next_effect())
        .find(|queued| queued.effect.kind() == "deliver")
        .expect("a reviewed failure is re-dispatched");
    assert!(matches!(
        deliver.effect,
        Effect::Deliver { ref ticket_id } if *ticket_id == id
    ));
    assert!(
        supervisor.assignment_started(&id, false),
        "the retry takes its slot as any other turn would"
    );
    assert_eq!(supervisor.running_count(), 1, "exactly one holder");
}

/// A failure's own words are the row's detail, and the card survives.
///
/// `report_by` builds a card for every turn that ended. Before `Failed`
/// counted as one, a failed ticket had no card, so a person resuming the
/// session was told "the previous turn produced no result card" even though
/// the worker had said exactly why it stopped.
#[test]
fn a_failed_turn_keeps_its_reason_as_detail_and_as_card() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("deploy it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "claude: not logged in".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report accepted");

    let view = supervisor.view();
    let row = &view.rows()[0];
    assert_eq!(row.stage, Stage::Person(PersonAction::Failed));
    assert_eq!(row.detail, "claude: not logged in");
    assert!(row.retryable, "a failed ticket is the one a person retries");

    let card = supervisor
        .session(&id)
        .and_then(|session| session.card)
        .expect("a failed turn leaves a card");
    assert!(
        card.did.iter().any(|line| line.contains("not logged in")),
        "the worker's own reason is what the card carries: {card:?}"
    );
    let resumed = crate::hub::resume_input(Some(&card));
    assert!(
        resumed.contains("not logged in"),
        "a resume hands the failure on instead of claiming silence: {resumed}"
    );
}

/// Blocked is the worker's other "I cannot continue", and it reads as a
/// person's problem without being rewritable into "finished".
#[test]
fn a_blocked_turn_reports_its_reason_and_stays_retryable() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("rotate the tokens", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Blocked,
                summary: "the staging credentials are missing".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report accepted");

    let view = supervisor.view();
    let row = &view.rows()[0];
    assert_eq!(row.stage, Stage::Person(PersonAction::Blocked));
    assert_eq!(row.detail, "the staging credentials are missing");
    assert!(row.retryable);
    assert_eq!(supervisor.running_count(), 0, "nothing is running any more");
}

/// The reserved slot belongs to the person, not to the supervisor's own
/// re-dispatch.
///
/// An auto-retry input is named `retry-auto-…`, which starts with the
/// `retry-` prefix a person's press produces. Counting it as a person's
/// message would let a repeatedly failing ticket occupy the one place that
/// exists so typed work cannot queue behind machine work.
#[test]
fn the_reserved_slot_is_not_granted_to_an_automatic_retry() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("do work", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "the file was not created".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report accepted");

    let retry = supervisor.state.lock().tickets[0]
        .inputs
        .last()
        .cloned()
        .expect("the retry input");
    assert_eq!(
        retry.trigger_id,
        format!("{AUTO_RETRY_PREFIX}{id}-2"),
        "the auto retry is the input under test"
    );
    assert!(!retry.read);
    assert!(
        !supervisor.has_person_input(&id),
        "machine work must not take the person's reserved slot"
    );

    // A person's own retry does get it, which is the behaviour the
    // reserved slot exists for.
    if let Some(ticket) = supervisor
        .state
        .lock()
        .tickets
        .iter_mut()
        .find(|ticket| ticket.id == id)
    {
        ticket.inputs.push(TicketInput {
            trigger_id: format!("retry-{}", ticket.inputs.len() + 1),
            text: "retry".to_string(),
            read: false,
        });
    }
    assert!(supervisor.has_person_input(&id));
}

#[test]
fn a_ready_report_waits_for_review_and_releases_the_slot() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    assert_eq!(supervisor.running_count(), 1);
    supervisor
        .report(&id, report(ReportState::Ready, None))
        .unwrap();
    assert_eq!(supervisor.running_count(), 0, "the turn ended");
    assert_eq!(
        supervisor.view().rows()[0].stage,
        Stage::Person(PersonAction::Review)
    );
}
#[test]
fn delivery_keeps_full_result_body_separate_from_board_summary() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report_delivery(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "Implemented parser fix".to_string(),
                question: None,
                reviewed: false,
            },
            "aish-exec",
            Some("Changed parser.rs. Tests: 18 passed.".to_string()),
        )
        .expect("delivery");

    let view = supervisor.view();
    let row = &view.rows()[0];
    assert_eq!(row.detail, "Implemented parser fix");
    assert_eq!(row.review_body, "Changed parser.rs. Tests: 18 passed.");
}

#[test]
fn a_review_turn_does_not_rename_the_worker_that_did_the_work() {
    // Observed live: a ticket omp completed showed `aish` because the
    // review's handback appended a second assignment whose worker was the
    // reviewer. The board then pointed a person at the wrong agent's output.
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("print hello with omp", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report_by(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "created and ran greet.sh".to_string(),
                question: None,
                reviewed: false,
            },
            "omp",
        )
        .expect("ready report");
    assert_eq!(
        supervisor.view().rows()[0].worker,
        "omp",
        "the report came from omp"
    );

    // The review hands the work back: a new turn starts with the reviewer's
    // own worker label, and it reports too.
    supervisor
        .say(&id, "quote the stdout line")
        .expect("handback");
    supervisor.assignment_started(&id, false);
    supervisor
        .report_by(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "quoted it".to_string(),
                question: None,
                reviewed: false,
            },
            "aish",
        )
        .expect("second report");
    assert_eq!(
        supervisor.view().rows()[0].worker,
        "aish",
        "the newest report wins: the follow-up turn really was aish"
    );
}

#[test]
fn a_failed_turn_says_why_in_chat() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("rotate the tokens", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report_by(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "worker ended with Fatal (category Some(\"llm\"))".to_string(),
                question: None,
                reviewed: false,
            },
            "aish",
        )
        .expect("failed report");

    // The row is `failed` and the card holds the reason, but neither is
    // CHAT: the supervisor's own line is what a person reads there.
    assert_eq!(
        supervisor.view().rows()[0].stage,
        Stage::Person(PersonAction::Failed)
    );
    let notices = supervisor.notices();
    assert_eq!(notices.len(), 1, "one line per ended turn: {notices:?}");
    assert_eq!(notices[0].ticket, id, "the line is about that ticket");
    assert!(
        notices[0].text.starts_with("✗ rotate the tokens 失败："),
        "{}",
        notices[0].text
    );
    assert!(
        notices[0].text.contains("category Some(\"llm\")"),
        "the executor's own diagnosis must survive: {}",
        notices[0].text
    );
}

#[test]
fn a_reviewed_failure_the_supervisor_retries_is_not_announced_as_failed() {
    // The retry runs inside the report, so by the time the line would be
    // posted the row already reads `queued`: `✗ … 失败` beside it would
    // contradict the board. Only the failure nobody picked up speaks.
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("make the tests pass", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "tests still red".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("failed report");
    assert_eq!(
        supervisor.view().rows()[0].stage,
        Stage::Working { queued: true },
        "the retry is already scheduled"
    );
    assert!(
        supervisor.notices().is_empty(),
        "a re-dispatched failure is not a failure the person must act on: {:?}",
        supervisor.notices()
    );
}

#[test]
fn a_working_report_says_nothing_in_chat() {
    // `Progress` is not news: posting one per streamed line would bury the
    // conversation the report is meant to inform.
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("long task", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(&id, report(ReportState::Progress, None))
        .unwrap();
    supervisor
        .report(&id, report(ReportState::Ready, None))
        .unwrap();
    assert!(
        supervisor.notices().is_empty(),
        "{:?}",
        supervisor.notices()
    );
}

#[test]
fn a_blocked_ticket_can_be_retried_but_a_ready_one_cannot() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(&id, report(ReportState::Blocked, None))
        .unwrap();

    assert!(supervisor.view().rows()[0].retryable);
    supervisor.retry(&id).expect("retry accepted");
    let _ = supervisor.next_effect();

    supervisor
        .report(&id, report(ReportState::Ready, None))
        .unwrap();
    assert!(!supervisor.view().rows()[0].retryable);
    assert!(matches!(
        supervisor.retry(&id),
        Err(Refusal::NotApplicable(_))
    ));
}

#[test]
fn stopping_ends_the_ticket_and_cancels_the_worker() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    let _ = supervisor.next_effect();

    supervisor.stop(&id).expect("stopped");
    assert_eq!(supervisor.view().rows()[0].stage, Stage::Ended);
    assert_eq!(supervisor.running_count(), 0);
    let effect = supervisor.next_effect().expect("cancel queued");
    assert_eq!(effect.effect.kind(), "cancel");
}

#[test]
fn an_ended_ticket_rejects_further_reports() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.stop(&id).unwrap();
    assert_eq!(
        supervisor.report(&id, report(ReportState::Ready, None)),
        Err(Refusal::AlreadyEnded(id.clone()))
    );
}

#[test]
fn rows_put_work_that_needs_a_person_first() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("a", "th1"));
    supervisor.receive(&ask("b", "th2"));
    let ids: Vec<String> = supervisor
        .view()
        .rows()
        .iter()
        .map(|r| r.id.clone())
        .collect();
    // "b" is blocked on a person, "a" is merely queued.
    supervisor.assignment_started(&ids[1], false);
    supervisor
        .report(&ids[1], report(ReportState::Ready, None))
        .unwrap();

    let view = supervisor.view();
    assert!(view.rows()[0].stage.needs_person());
    assert_eq!(view.rows()[0].title, "b");
}

#[test]
fn the_view_counts_only_open_work() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("a", "th1"));
    supervisor.receive(&ask("b", "th2"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.stop(&id).unwrap();

    let view = supervisor.view();
    assert_eq!(view.open_count(), 1);
    assert_eq!(view.rows().len(), 2);
}

#[test]
fn an_idle_supervisor_is_not_busy() {
    let supervisor = Supervisor::new();
    assert!(!supervisor.view().is_busy());
    let _ = supervisor.next_effect();
}

#[test]
fn titles_are_one_line_and_bounded() {
    let long = "x".repeat(200);
    let supervisor = Supervisor::new();
    supervisor.receive(&ask(&format!("{long}\nsecond line"), "th1"));
    let view = supervisor.view();
    let title = view.rows()[0].title.clone();
    assert!(!title.contains('\n'));
    assert!(title.chars().count() <= 73, "{title}");
}

#[test]
fn saying_something_reaches_the_existing_ticket_not_a_new_one() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();

    supervisor.say(&id, "also rename it").expect("said");
    assert_eq!(
        supervisor.view().rows().len(),
        1,
        "a message must not create a second ticket"
    );
    let effect = supervisor.next_effect().expect("deliver queued");
    assert_eq!(effect.effect.kind(), "deliver");
    assert!(matches!(
        effect.effect,
        crate::engine::Effect::Deliver { ref ticket_id } if *ticket_id == id
    ));
}

#[test]
fn saying_something_releases_a_blocked_ticket() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(&id, report(ReportState::Blocked, None))
        .unwrap();
    assert_eq!(
        supervisor.view().rows()[0].stage,
        Stage::Person(PersonAction::Blocked)
    );

    supervisor.say(&id, "here is the missing piece").unwrap();
    assert_ne!(
        supervisor.view().rows()[0].stage,
        Stage::Person(PersonAction::Blocked),
        "a person's message is what unblocks it"
    );
}

#[test]
fn a_hand_back_to_a_finished_ticket_carries_its_last_report() {
    // The reviewer's rejection arrives as `say` (`board_review::apply`), and
    // the next turn is a fresh conversation: without the previous report in
    // the prompt, "the report lacks a return code" can only be answered by
    // running the command again.
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("report the host facts", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    assert!(supervisor.assignment_started(&id, false));
    let first = supervisor.take_inputs(&id);
    assert_eq!(first, vec!["report the host facts".to_string()]);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "ran hostname and uptime successfully".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report");

    supervisor
        .say(&id, "the report does not show the uptime load average")
        .expect("hand-back accepted");
    let inputs = supervisor.take_inputs(&id);
    assert_eq!(inputs.len(), 2, "one follow-up, one brief: {inputs:?}");
    assert_eq!(
        inputs[0],
        "the report does not show the uptime load average"
    );
    let brief = &inputs[1];
    assert!(
        brief.contains("ran hostname and uptime successfully"),
        "the brief must carry the previous report: {brief}"
    );
    assert!(brief.contains("amend the report"), "{brief}");
    assert!(
        brief.contains("Run a command or check again only when"),
        "{brief}"
    );
}

#[test]
fn a_hand_back_lists_the_tickets_acceptance_criteria() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("rework-thread".to_string());
    let ids = supervisor.accept_plan(
        &thread,
        "goal",
        &[step("facts", "report the host facts", &[], 0)],
    );
    let id = ids[0].clone();
    let _ = supervisor.next_effect();
    assert!(supervisor.assignment_started(&id, false));
    let _ = supervisor.take_inputs(&id);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "collected facts".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report");

    supervisor.say(&id, "prove each line").expect("said");
    let inputs = supervisor.take_inputs(&id);
    assert!(
        inputs[1].contains("facts is checked"),
        "the brief names the contract the report is judged against: {inputs:?}"
    );
}

#[test]
fn a_retry_is_not_a_hand_back_and_carries_no_brief() {
    // A retry says the work fell short, so re-running it is the point: the
    // brief's "amend the report instead" instruction would be wrong there.
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("write the file", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    assert!(supervisor.assignment_started(&id, false));
    let _ = supervisor.take_inputs(&id);
    supervisor
        .report(&id, report(ReportState::Failed, None))
        .expect("failed report");

    supervisor.retry(&id).expect("retry accepted");
    let inputs = supervisor.take_inputs(&id);
    assert_eq!(inputs, vec!["retry".to_string()], "{inputs:?}");
}

#[test]
fn saying_something_to_an_ended_ticket_is_refused() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.stop(&id).unwrap();
    assert_eq!(
        supervisor.say(&id, "hello?"),
        Err(Refusal::AlreadyEnded(id))
    );
}

#[test]
fn inputs_are_taken_once() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let first = supervisor.take_inputs(&id);
    assert!(!first.is_empty(), "the creating ask is an input");
    let second = supervisor.take_inputs(&id);
    assert!(second.is_empty(), "inputs are consumed, not replayed");
}

#[test]
fn ticket_workdir_survives_consumed_inputs_and_later_overrides() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask(
        "调用 omp，工作目录：\"/tmp/my project\"，修复测试",
        "th-workdir",
    ));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.take_inputs(&id);
    assert_eq!(
        supervisor.ticket_workdir(&id),
        Some(std::path::PathBuf::from("/tmp/my project"))
    );

    supervisor
        .say(&id, "更正工作目录：/tmp/other")
        .expect("follow-up");
    assert_eq!(
        supervisor.ticket_workdir(&id),
        Some(std::path::PathBuf::from("/tmp/other")),
        "the newest explicit directory overrides the original"
    );
}

#[test]
fn ticket_row_wire_carries_requested_workdir_and_defaults_when_absent() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask(
        "调用 omp，工作目录：\"/tmp/my project\"，修复测试",
        "th-workdir-wire",
    ));
    supervisor.receive(&ask("修复测试但不指定目录", "th-no-workdir"));
    let rows = supervisor.view().rows().to_vec();
    let with_hint = rows
        .iter()
        .find(|row| row.thread == "th-workdir-wire")
        .expect("row with workdir hint");
    let wire = crate::daemon::TicketRowWire::from(with_hint);
    assert_eq!(wire.workdir, "/tmp/my project");
    assert_eq!(
        supervisor.ticket_workdir(&with_hint.id),
        Some(std::path::PathBuf::from("/tmp/my project"))
    );

    // Old clients/daemons omit the field and decode to the empty string.
    let mut old = serde_json::to_value(&wire).expect("serialize row");
    old.as_object_mut().expect("row object").remove("workdir");
    let decoded: crate::daemon::TicketRowWire =
        serde_json::from_value(old).expect("deserialize old row");
    assert!(decoded.workdir.is_empty());

    let without_hint = rows
        .iter()
        .find(|row| row.thread == "th-no-workdir")
        .expect("row without workdir hint");
    assert!(without_hint.workdir.is_empty());
    assert_eq!(supervisor.ticket_workdir(&without_hint.id), None);
    assert!(crate::daemon::TicketRowWire::from(without_hint)
        .workdir
        .is_empty());
}

#[test]
fn rows_expose_the_thread_for_panel_conversations() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix it", "th-abc"));
    assert_eq!(supervisor.view().rows()[0].thread, "th-abc");
}

#[test]
fn each_ticket_gets_its_own_directory() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("a", "th1"));
    supervisor.receive(&ask("b", "th2"));
    let ids: Vec<String> = supervisor
        .view()
        .rows()
        .iter()
        .map(|r| r.id.clone())
        .collect();

    let first = supervisor.ticket_dir(&ids[0], dir.path()).unwrap();
    let second = supervisor.ticket_dir(&ids[1], dir.path()).unwrap();
    assert_ne!(first, second, "two tickets must not share a directory");
    assert!(first.exists() && second.exists());
}

#[test]
fn a_hostile_id_cannot_escape_the_work_root() {
    // Ticket ids derive from user text; one containing a path separator or
    // a parent reference must not write outside the root.
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    let evil = supervisor
        .ticket_dir("../../etc/passwd", dir.path())
        .unwrap();
    assert!(
        evil.starts_with(dir.path()),
        "escaped the work root: {}",
        evil.display()
    );
    assert!(!evil.to_string_lossy().contains(".."));
}

#[test]
fn an_effect_failing_transiently_stays_queued() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("a", "th1"));
    let effect = supervisor.next_effect().expect("launch");
    supervisor.settle_effect(effect, Outcome::Transient);
    assert_eq!(supervisor.view().pending_effects(), 1);
}

#[test]
fn a_person_action_is_reported_per_ticket() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("a", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    assert_eq!(
        supervisor.person_action(&id),
        None,
        "queued work needs nobody"
    );
    supervisor.assignment_started(&id, false);
    supervisor
        .report(&id, report(ReportState::Ready, None))
        .unwrap();
    assert_eq!(supervisor.person_action(&id), Some(PersonAction::Review));
    assert_eq!(supervisor.person_action("nope"), None);
}

fn trigger(id: &str, text: &str, thread: &str) -> Trigger {
    Trigger {
        id: id.to_string(),
        kind: crate::domain::TriggerKind::UserAsk,
        actor: crate::domain::Actor::User,
        text: text.to_string(),
        thread: ThreadKey(thread.to_string()),
        acceptance: Vec::new(),
        at: 0,
    }
}

#[test]
fn the_same_request_is_a_duplicate_only_while_its_ticket_is_open() {
    let supervisor = Supervisor::new();
    let first = trigger("delegate-aaa", "do the thing", "t");
    supervisor.receive(&first);
    assert!(
        supervisor.open_ticket_carries(&first.thread, &first.id),
        "an open ticket carries the request"
    );

    // A different request on the same thread is a follow-up, not a duplicate.
    assert!(!supervisor.open_ticket_carries(&first.thread, "delegate-bbb"));

    // Once the ticket ends, the same request may be made again.
    let ticket = &supervisor.view().rows()[0].id.clone();
    supervisor.stop(ticket).expect("stop");
    assert!(
        !supervisor.open_ticket_carries(&first.thread, &first.id),
        "an ended ticket no longer claims the request"
    );
    supervisor.receive(&first);
    assert_eq!(
        supervisor.view().rows().len(),
        2,
        "a repeated request after the first ended starts a new ticket"
    );
}

#[test]
fn a_fresh_trigger_reports_an_created_ticket() {
    let supervisor = Supervisor::new();
    let outcome = supervisor.receive_with_tickets(&trigger("delegate-aaa", "do it", "t"));
    assert_eq!(outcome.effect, IntakeEffect::Created);
    assert!(outcome.created());
    assert_eq!(outcome.tickets, vec!["tk-delegate-aaa".to_string()]);
    assert!(
        DelegateHandoff::from_outcome(&outcome).queued_work(),
        "a created ticket is work on the queue"
    );
    assert!(matches!(outcome.decision, Decision::Accept(_)));
}

#[test]
fn a_followup_reports_the_ticket_it_joined() {
    let supervisor = Supervisor::new();
    supervisor.receive_with_tickets(&trigger("delegate-aaa", "first", "t"));
    let outcome = supervisor.receive_with_tickets(&trigger("delegate-bbb", "second", "t"));
    assert_eq!(outcome.effect, IntakeEffect::Followup);
    assert!(!outcome.created());
    assert_eq!(outcome.tickets, vec!["tk-delegate-aaa".to_string()]);
    assert!(
        DelegateHandoff::from_outcome(&outcome).queued_work(),
        "a delivered turn is work on the queue"
    );
}

#[test]
fn the_same_text_under_a_new_id_reports_duplicate_without_queueing() {
    let supervisor = Supervisor::new();
    supervisor.receive_with_tickets(&trigger("delegate-aaa", "same words", "t"));
    let outcome = supervisor.receive_with_tickets(&trigger("delegate-bbb", "same words", "t"));
    assert_eq!(outcome.effect, IntakeEffect::Duplicate);
    assert!(!outcome.created());
    assert_eq!(outcome.tickets, vec!["tk-delegate-aaa".to_string()]);
    assert!(
        !DelegateHandoff::from_outcome(&outcome).queued_work(),
        "a duplicate queues nothing"
    );
    assert_eq!(supervisor.view().rows().len(), 1, "no second ticket");
}

#[test]
fn a_refused_trigger_reports_ignored_and_touches_nothing() {
    let supervisor = Supervisor::new();
    let mut done = trigger("done-1", "a task finished", "t");
    done.kind = crate::domain::TriggerKind::TaskDone;
    let outcome = supervisor.receive_with_tickets(&done);
    assert_eq!(outcome.effect, IntakeEffect::Ignored);
    assert!(!outcome.created());
    assert!(outcome.tickets.is_empty());
    assert!(matches!(outcome.decision, Decision::Ignore(_)));
}

#[test]
fn a_repeated_request_does_not_collide_with_the_finished_ticket_id() {
    let supervisor = Supervisor::new();
    let request = trigger("delegate-same", "same words", "t");
    supervisor.receive(&request);
    let first_id = supervisor.view().rows()[0].id.clone();
    supervisor.stop(&first_id).expect("stop");
    supervisor.receive(&request);
    let ids: Vec<String> = supervisor
        .view()
        .rows()
        .iter()
        .map(|r| r.id.clone())
        .collect();
    assert_eq!(ids.len(), 2, "both runs exist: {ids:?}");
    assert_ne!(ids[0], ids[1], "the second run needs its own id: {ids:?}");
}

/// A ticket whose *last* turn crashed before reporting is as unfinished as
/// one whose turn was still running: nothing was delivered, so the reload
/// must put its message back and relaunch it. Before this, such a ticket
/// kept `read == true` on its input and no stage claimed it, so it sat on
/// the board forever.
#[test]
fn an_unreported_interrupted_assignment_is_relaunched_on_reload() {
    use crate::domain::Assignment;

    let supervisor = Supervisor::new();
    let mut trigger = trigger("delegate-crash2", "finish the job", "t");
    trigger.id = "delegate-crash2".to_string();
    supervisor.receive(&trigger);
    let _ = supervisor.next_effect();
    let mut persisted = supervisor.export();
    persisted.effects.clear();
    for ticket in &mut persisted.tickets {
        // The turn that crashed had already consumed its message.
        for input in &mut ticket.inputs {
            input.read = true;
        }
        ticket.assignments = vec![Assignment {
            id: "a-1".to_string(),
            state: AssignmentState::Interrupted,
            report: None,
            worker: "aish".to_string(),
        }];
    }

    let restored = Supervisor::from_persisted(persisted);
    let view = restored.view();
    let row = &view.rows()[0];
    assert!(
        restored
            .take_inputs(&row.id)
            .iter()
            .any(|t| t == "finish the job"),
        "an interrupted turn that never reported must be deliverable again"
    );
}

/// The opposite case: a ticket a person stopped *after* it reported keeps
/// its result and is not re-run behind their back.
#[test]
fn a_reported_ticket_is_not_relaunched_on_reload() {
    use crate::domain::{Assignment, Report, ReportState};

    let supervisor = Supervisor::new();
    let mut trigger = trigger("delegate-done", "finish the job", "t");
    trigger.id = "delegate-done".to_string();
    supervisor.receive(&trigger);
    let _ = supervisor.next_effect();
    let mut persisted = supervisor.export();
    persisted.effects.clear();
    for ticket in &mut persisted.tickets {
        for input in &mut ticket.inputs {
            input.read = true;
        }
        ticket.assignments = vec![Assignment {
            id: "a-1".to_string(),
            state: AssignmentState::Interrupted,
            report: Some(Report {
                state: ReportState::Ready,
                summary: "did it".to_string(),
                question: None,
                reviewed: false,
            }),
            worker: "aish".to_string(),
        }];
    }

    let restored = Supervisor::from_persisted(persisted);
    let view = restored.view();
    let row = &view.rows()[0];
    assert_eq!(
        row.stage,
        Stage::Person(supervisor_person_review()),
        "a stopped-but-reported ticket stays where a person can judge it"
    );
    assert!(
        restored.take_inputs(&row.id).is_empty(),
        "finished work must not be re-run on reload"
    );
}

fn supervisor_person_review() -> crate::stage::PersonAction {
    crate::stage::PersonAction::Review
}

#[test]
fn a_running_assignment_restores_as_interrupted_and_is_relaunched() {
    use crate::domain::Assignment;

    let supervisor = Supervisor::new();
    let mut trigger = trigger("delegate-crash", "finish the job", "t");
    trigger.id = "delegate-crash".to_string();
    supervisor.receive(&trigger);
    // Take the launch so nothing else is queued, and pretend the worker
    // died with the process.
    let _ = supervisor.next_effect();
    let persisted = supervisor.export();
    let mut persisted = persisted;
    persisted.effects.clear();
    for ticket in &mut persisted.tickets {
        ticket.assignments = vec![Assignment {
            id: "a-1".to_string(),
            state: AssignmentState::Running,
            report: None,
            worker: "aish".to_string(),
        }];
    }

    let restored = Supervisor::from_persisted(persisted);
    let view = restored.view();
    let row = &view.rows()[0];
    assert_eq!(
        row.stage,
        Stage::Interrupted,
        "a dead worker must not read as working"
    );
    // The message is unread again, so the relaunch has something to run.
    assert!(
        restored
            .take_inputs(&row.id)
            .iter()
            .any(|t| t == "finish the job"),
        "the interrupted turn's input must be deliverable again"
    );
}

fn step(id: &str, prompt: &str, depends_on: &[&str], priority: u8) -> PlanStep {
    PlanStep {
        id: id.to_string(),
        title: format!("title of {id}"),
        prompt: prompt.to_string(),
        depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
        priority,
        acceptance: vec![format!("{id} is checked")],
    }
}

#[test]
fn accepting_a_plan_creates_one_ticket_per_step_with_its_edges() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("plan-thread".to_string());
    let steps = vec![
        step("scan", "scan the tree", &[], 2),
        step("fix", "fix what broke", &["scan"], 1),
        step("report", "write the report", &["fix"], 0),
    ];
    let ids = supervisor.accept_plan(&thread, "clean up the tree", &steps);
    assert_eq!(ids.len(), 3, "one ticket per step: {ids:?}");

    let view = supervisor.view();
    assert_eq!(view.rows().len(), 3);
    let row = |id: &str| view.rows().iter().find(|r| r.id == id).expect("row");
    assert_eq!(row(&ids[0]).title, "title of scan");
    assert_eq!(row(&ids[0]).goal, "scan the tree");
    assert_eq!(row(&ids[0]).thread, "plan-thread");
    // Edges point at the created ids of the declared dependencies.
    assert!(supervisor.open_prereqs(&ids[0]).is_empty());
    assert_eq!(supervisor.open_prereqs(&ids[1]), vec![ids[0].clone()]);
    assert_eq!(supervisor.open_prereqs(&ids[2]), vec![ids[1].clone()]);
}

#[test]
fn only_the_roots_of_a_plan_are_launched() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("plan-thread".to_string());
    let steps = vec![
        step("a", "first", &[], 0),
        step("b", "second", &[], 0),
        step("c", "third", &["a", "b"], 0),
    ];
    let ids = supervisor.accept_plan(&thread, "goal", &steps);
    let mut launched = Vec::new();
    while let Some(effect) = supervisor.next_effect() {
        assert_eq!(effect.effect.kind(), "launch");
        if let crate::engine::Effect::Launch { ticket_id } = effect.effect {
            launched.push(ticket_id);
        }
    }
    assert_eq!(launched.len(), 2, "only roots start: {launched:?}");
    assert!(launched.contains(&ids[0]));
    assert!(launched.contains(&ids[1]));
    assert!(!launched.contains(&ids[2]));
}

#[test]
fn a_plan_step_over_finished_work_is_launched_immediately() {
    // A prerequisite that already delivered its work is satisfied, so a
    // step depending on it is runnable the moment the plan is accepted. A
    // naive "launch only roots" would strand it with no effect at all.
    let supervisor = Supervisor::new();
    let thread = ThreadKey("plan-thread".to_string());
    let solo = vec![step("scan", "scan the tree", &[], 0)];
    let upstream = supervisor.accept_plan(&thread, "goal", &solo);
    while supervisor.next_effect().is_some() {}
    assert!(supervisor.assignment_started(&upstream[0], false));
    supervisor
        .report(&upstream[0], report(ReportState::Ready, None))
        .expect("upstream delivered");

    let follower = vec![step("fix", "fix what broke", &["scan"], 0)];
    let ids = supervisor.accept_plan(&thread, "goal", &follower);
    assert_eq!(ids.len(), 1, "the new step is created");
    let mut launched = Vec::new();
    while let Some(effect) = supervisor.next_effect() {
        if let crate::engine::Effect::Launch { ticket_id } = effect.effect {
            launched.push(ticket_id);
        }
    }
    assert_eq!(
        launched,
        vec![ids[0].clone()],
        "the step must be dispatched, not left stranded"
    );
    // And it really is not held: the slot is granted.
    assert!(supervisor.assignment_started(&ids[0], false));
}

#[test]
fn re_accepting_the_same_plan_creates_nothing_new() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("plan-thread".to_string());
    let steps = vec![step("a", "first", &[], 0), step("b", "second", &["a"], 0)];
    let first = supervisor.accept_plan(&thread, "goal", &steps);
    while supervisor.next_effect().is_some() {}
    let second = supervisor.accept_plan(&thread, "goal", &steps);
    assert!(second.is_empty(), "the plan is already applied: {second:?}");
    assert_eq!(supervisor.view().rows().len(), first.len());

    // A different prompt for the same step id is different work.
    let changed = vec![step("a", "first, but differently", &[], 0)];
    let third = supervisor.accept_plan(&thread, "goal", &changed);
    assert_eq!(third.len(), 1);
    assert_ne!(third[0], first[0]);
}

#[test]
fn a_plan_step_inherits_the_goals_delegation() {
    // The planner restates the goal as a bare task and drops who runs it;
    // the dispatcher reads the ticket text alone, so without the injection
    // "用 omp …" would run on the default rung and the instruction would be
    // silently lost.
    let supervisor = Supervisor::new();
    let thread = ThreadKey("delegated-plan".to_string());
    let steps = vec![step("fix", "修一下这个测试", &[], 0)];
    let ids = supervisor.accept_plan(&thread, "用 omp 修一下这个测试", &steps);
    assert_eq!(ids.len(), 1);

    let view = supervisor.view();
    let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
    assert_eq!(row.goal, "用 omp\n修一下这个测试");
    assert_eq!(
        crate::escalate::requested_agent(&row.goal),
        Some(Agent::Omp)
    );
    // The injection is part of the prompt that is hashed, and it happens
    // before the hash, so a second submission of the same plan is still the
    // same plan: nothing new is created.
    while supervisor.next_effect().is_some() {}
    let again = supervisor.accept_plan(&thread, "用 omp 修一下这个测试", &steps);
    assert!(again.is_empty(), "re-applied plan added {again:?}");
}

#[test]
fn a_step_that_names_its_own_agent_keeps_it() {
    // The planner may deliberately route one step elsewhere. Prepending the
    // goal's agent would put two names in one prompt and leave the
    // dispatcher picking the leftmost — the plan's own choice would lose.
    let supervisor = Supervisor::new();
    let thread = ThreadKey("split-plan".to_string());
    let steps = vec![
        step("fix", "use claude to fix the parser", &[], 0),
        step("test", "跑测试", &[], 0),
    ];
    let ids = supervisor.accept_plan(&thread, "用 omp 修解析器并跑测试", &steps);
    let view = supervisor.view();
    let goal = |id: &str| {
        view.rows()
            .iter()
            .find(|r| r.id == id)
            .expect("row")
            .goal
            .clone()
    };
    assert_eq!(goal(&ids[0]), "use claude to fix the parser");
    assert_eq!(
        crate::escalate::requested_agent(&goal(&ids[0])),
        Some(Agent::Claude)
    );
    // A step that names nobody still inherits the goal's instruction.
    assert_eq!(goal(&ids[1]), "用 omp\n跑测试");
}

#[test]
fn a_plan_step_inherits_the_goals_working_directory() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("workdir-plan".to_string());
    let steps = vec![step("fix", "修复测试", &[], 0)];
    let ids = supervisor.accept_plan(
        &thread,
        "调用 omp，工作目录 /tmp/aish-project，修复测试",
        &steps,
    );
    assert_eq!(ids.len(), 1);
    let view = supervisor.view();
    let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
    assert!(
        row.goal.contains("工作目录：\"/tmp/aish-project\""),
        "the plan step must carry the quoted project directory: {}",
        row.goal
    );
    // Steps that already name a working directory are not duplicated.
    let explicit = vec![step("fix", "调用 omp\n工作目录：\"/tmp/other\"", &[], 0)];
    let ids = supervisor.accept_plan(&thread, "调用 omp，工作目录 /tmp/aish-project", &explicit);
    let view = supervisor.view();
    let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
    assert!(
        !row.goal.contains("工作目录：\"/tmp/aish-project\""),
        "{}",
        row.goal
    );
}

#[test]
fn a_goal_without_a_delegation_leaves_prompts_untouched() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("plain-plan".to_string());
    let steps = vec![step("scan", "scan the tree", &[], 0)];
    let ids = supervisor.accept_plan(&thread, "clean up the tree", &steps);
    let view = supervisor.view();
    let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
    assert_eq!(row.goal, "scan the tree");
    // A mention is not an instruction, so nothing is injected either.
    let ids = supervisor.accept_plan(
        &ThreadKey("mention-plan".to_string()),
        "the omp config is stale",
        &[step("scan", "scan the tree", &[], 0)],
    );
    let view = supervisor.view();
    let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
    assert_eq!(row.goal, "scan the tree");
}

#[test]
fn a_plan_step_may_depend_on_a_ticket_already_on_the_board() {
    // The planner is allowed to order new work behind existing Agenda
    // items, and those ids are not steps of this plan. Dropping the edge
    // would run the step before its prerequisite without a word.
    let supervisor = Supervisor::new();
    let upstream = supervisor.receive_with_tickets(&ask("seed", "seed-thread"));
    let existing = upstream.tickets[0].clone();
    assert!(supervisor.known_ticket_ids().contains(&existing));
    while supervisor.next_effect().is_some() {}

    let thread = ThreadKey("agenda-plan".to_string());
    let steps = vec![step("follow", "follow up", &[existing.as_str()], 0)];
    let ids = supervisor.accept_plan(&thread, "goal", &steps);
    assert_eq!(ids.len(), 1);
    assert_eq!(
        supervisor.open_prereqs(&ids[0]),
        vec![existing.clone()],
        "the Agenda edge must be kept"
    );
    // An edge naming nothing at all is still discarded, never invented.
    let steps = vec![step("orphan", "do it", &["tk-missing"], 0)];
    let ids = supervisor.accept_plan(&thread, "goal", &steps);
    assert_eq!(ids.len(), 1);
    assert!(supervisor.open_prereqs(&ids[0]).is_empty());
}

#[test]
fn plan_priority_and_acceptance_survive_a_store_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("t.db"))
        .open()
        .expect("store");
    let supervisor = Supervisor::new();
    let thread = ThreadKey("plan-thread".to_string());
    let steps = vec![step("a", "first", &[], 7), step("b", "second", &["a"], 3)];
    let ids = supervisor.accept_plan(&thread, "goal", &steps);
    store.save(&supervisor.export()).expect("saved");

    let restored = Supervisor::from_persisted(store.load());
    let persisted = restored.export();
    let by_id = |id: &str| {
        persisted
            .tickets
            .iter()
            .find(|ticket| ticket.id == id)
            .expect("ticket kept")
    };
    assert_eq!(by_id(&ids[0]).priority, 7);
    assert_eq!(by_id(&ids[0]).acceptance, vec!["a is checked".to_string()]);
    assert_eq!(by_id(&ids[1]).priority, 3);
    assert_eq!(by_id(&ids[1]).prereqs, vec![ids[0].clone()]);
}

#[test]
fn accepting_finished_work_ends_the_ticket_and_releases_its_dependents() {
    use crate::plan::PlanStep;

    let supervisor = Supervisor::new();
    let thread = ThreadKey("plan-thread".to_string());
    supervisor.accept_plan(
        &thread,
        "ship it",
        &[
            PlanStep {
                id: "a".to_string(),
                title: "first".to_string(),
                prompt: "do the first thing".to_string(),
                depends_on: Vec::new(),
                priority: 0,
                acceptance: Vec::new(),
            },
            PlanStep {
                id: "b".to_string(),
                title: "second".to_string(),
                prompt: "do the second thing".to_string(),
                depends_on: vec!["a".to_string()],
                priority: 0,
                acceptance: Vec::new(),
            },
        ],
    );
    let ids: Vec<String> = supervisor
        .view()
        .rows()
        .iter()
        .map(|r| r.id.clone())
        .collect();
    assert_eq!(ids.len(), 2);
    // The root runs; the dependent is queued behind it.
    let launch = supervisor.next_effect().expect("a root launch");
    let root = match &launch.effect {
        crate::engine::Effect::Launch { ticket_id } => ticket_id.clone(),
        other => panic!("expected a launch, got {other:?}"),
    };
    supervisor
        .report(
            &root,
            Report {
                state: ReportState::Ready,
                summary: "done".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report accepted");
    assert_eq!(
        supervisor.person_action(&root),
        Some(PersonAction::Review),
        "ready work waits for a person"
    );

    // Accepting ends it, and the dependent becomes launchable.
    supervisor.accept(&root).expect("accept");
    assert!(supervisor
        .view()
        .rows()
        .iter()
        .any(|r| r.id == root && r.stage == Stage::Ended));
    let mut launched = Vec::new();
    while let Some(effect) = supervisor.next_effect() {
        if let crate::engine::Effect::Launch { ticket_id } = effect.effect {
            launched.push(ticket_id);
        }
    }
    assert!(
        launched.iter().any(|id| id != &root),
        "the dependent must be launched after the root is accepted: {launched:?}"
    );
}

#[test]
fn accepting_unfinished_work_is_refused() {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        id: "d-1".to_string(),
        kind: crate::domain::TriggerKind::UserAsk,
        actor: crate::domain::Actor::User,
        text: "work".to_string(),
        thread: ThreadKey("t".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    let id = supervisor.view().rows()[0].id.clone();
    assert!(
        supervisor.accept(&id).is_err(),
        "there is nothing to review yet"
    );
}

#[test]
fn first_downstream_dispatch_receives_a_bounded_prerequisite_result_card() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("handoff-thread".to_string());
    let steps = vec![
        step("source", "inspect", &[], 0),
        step("consumer", "use findings", &["source"], 0),
    ];
    let ids = supervisor.accept_plan(&thread, "goal", &steps);
    assert!(supervisor.assignment_started(&ids[0], false));
    supervisor.take_inputs(&ids[0]);
    supervisor
        .report(
            &ids[0],
            Report {
                state: ReportState::Ready,
                summary: "verified finding".into(),
                question: None,
                reviewed: false,
            },
        )
        .expect("upstream report");
    assert!(supervisor.assignment_started(&ids[1], false));
    let inputs = supervisor.take_inputs(&ids[1]);
    assert!(inputs[0].contains("[dependency result: title of source]"));
    assert!(inputs[0].contains("verified finding"));
    assert!(inputs.iter().any(|input| input == "use findings"));
    assert_eq!(supervisor.take_inputs(&ids[1]), Vec::<String>::new());
}

#[test]
fn a_reviewed_failure_is_retried_with_the_reason_and_then_left_to_a_person() {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        id: "r-1".to_string(),
        kind: crate::domain::TriggerKind::UserAsk,
        actor: crate::domain::Actor::User,
        text: "do work".to_string(),
        thread: ThreadKey("r".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();

    // A rejected review: the work ran and fell short.
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "the file was not created".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report");
    let effects: Vec<String> = std::iter::from_fn(|| supervisor.next_effect())
        .map(|queued| format!("{:?}", queued.effect))
        .collect();
    assert!(
        effects.iter().any(|e| e.contains("Deliver")),
        "a reviewed failure must be re-dispatched instead of parked: {effects:?}"
    );
    let inputs = supervisor.take_inputs(&id);
    assert!(
        inputs
            .iter()
            .any(|text| text.contains("the file was not created")),
        "the retry must carry the reviewer's reason: {inputs:?}"
    );

    // The budget is finite: after DEFAULT_MAX_ATTEMPTS retries a reviewed
    // failure reaches a person instead of looping forever.
    let mut retried = 1;
    loop {
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "still wrong".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        let further: Vec<String> = std::iter::from_fn(|| supervisor.next_effect())
            .map(|queued| format!("{:?}", queued.effect))
            .collect();
        if !further.iter().any(|e| e.contains("Deliver")) {
            break;
        }
        retried += 1;
        assert!(
            retried <= i32::from(DEFAULT_MAX_ATTEMPTS),
            "the retry budget must run out: {retried} retries"
        );
    }
    assert_eq!(
        retried,
        i32::from(DEFAULT_MAX_ATTEMPTS),
        "the ticket gets exactly its configured retries"
    );
    assert_eq!(
        supervisor.person_action(&id),
        Some(PersonAction::Failed),
        "after the budget the ticket needs a person"
    );
}

/// A job that keeps failing stops firing instead of painting the board red
/// every period.
///
/// Five periods is the limit: the failed turn is one, and every fire that
/// could not run behind it is another. The timer is paused with one line
/// saying so, and registering the schedule again is what un-pauses it.
#[test]
fn a_timer_fire_carries_its_acceptance_criteria_to_the_ticket() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-accept".to_string(),
        task: "check the deploy".to_string(),
        every_seconds: 60,
        thread: "th-accept".to_string(),
        next_due: 60,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: vec!["the deploy check exits 0".to_string()],
    });
    assert_eq!(supervisor.fire_due_timers(60), 1);
    let view = supervisor.view();
    let row = &view.rows()[0];
    assert_eq!(row.acceptance, vec!["the deploy check exits 0".to_string()]);
}

#[test]
fn a_later_trigger_merges_criteria_into_an_open_ticket_without_loosening_it() {
    let supervisor = Supervisor::new();
    let mut first = ask("check the deploy", "th-accept");
    first.acceptance = vec!["the deploy check exits 0".to_string()];
    supervisor.receive(&first);
    let id = supervisor.view().rows()[0].id.clone();

    let mut follow = ask("re-check the deploy after the config change", "th-accept");
    follow.id = "timer-merge-1".to_string();
    follow.kind = crate::domain::TriggerKind::Timer;
    follow.acceptance = vec!["the config diff is shown".to_string()];
    let outcome = supervisor.receive_with_tickets(&follow);
    assert_eq!(outcome.effect, IntakeEffect::Followup, "{outcome:?}");
    assert_eq!(outcome.tickets, vec![id.clone()]);

    let view = supervisor.view();
    let row = view.rows().iter().find(|row| row.id == id).expect("row");
    assert_eq!(
        row.acceptance,
        vec![
            "the deploy check exits 0".to_string(),
            "the config diff is shown".to_string()
        ],
        "existing criteria stay and new ones are appended: {:?}",
        row.acceptance
    );
}

#[test]
fn a_timer_that_keeps_failing_is_paused_once() {
    let supervisor = Supervisor::new();
    let timer = || TimerSpec {
        id: "tm-nightly".to_string(),
        task: "run the nightly build".to_string(),
        every_seconds: 60,
        thread: "th-nightly".to_string(),
        next_due: 0,
        kind: crate::store::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    };
    supervisor.schedule(timer());
    assert_eq!(supervisor.fire_due_timers(60), 1, "the first fire runs");
    let id = supervisor.view().rows()[0].id.clone();
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "build broke".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);

    // Four more fires cannot run behind the failed ticket; each is a
    // failed fire.
    let mut now = 60;
    for _ in 0..4 {
        now += 60;
        supervisor.fire_due_timers(now);
    }
    let paused: Vec<String> = supervisor
        .notices()
        .into_iter()
        .map(|notice| notice.text)
        .filter(|text| text.contains("已暂停"))
        .collect();
    assert_eq!(paused.len(), 1, "one line, not one per period: {paused:?}");
    assert!(paused[0].contains("nightly build"), "{}", paused[0]);

    // Paused means not fired, even when it is due.
    assert_eq!(supervisor.fire_due_timers(now + 60), 0);

    // Registering the same schedule again is the resume switch.
    let mut resumed = timer();
    resumed.next_due = now + 120;
    supervisor.schedule(resumed);
    assert!(
        !supervisor
            .state
            .lock()
            .timer_health
            .contains_key("tm-nightly"),
        "registering again clears the pause"
    );
    assert_eq!(supervisor.fire_due_timers(now + 120), 1);
}

/// A turn that worked clears the streak, so a timer that failed once and
/// then succeeded is not one failure closer to being paused.
#[test]
fn a_working_timer_turn_resets_its_failure_streak() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-1".to_string(),
        task: "collect the numbers".to_string(),
        every_seconds: 60,
        thread: "th-1".to_string(),
        next_due: 0,
        kind: crate::store::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    supervisor.fire_due_timers(60);
    let id = supervisor.view().rows()[0].id.clone();
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "temporary".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert_eq!(supervisor.state.lock().timer_health["tm-1"].failures, 1);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "done".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert_eq!(supervisor.state.lock().timer_health["tm-1"].failures, 0);
}

#[test]
fn a_direct_command_does_not_complete_over_an_unread_followup() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-cmd".to_string(),
        task: "echo ok".to_string(),
        every_seconds: 60,
        thread: "th-cmd".to_string(),
        next_due: 0,
        kind: crate::TimerKind::Command,
        once: true,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(1), 1);
    let id = supervisor.view().rows()[0].id.clone();
    let (_, direct) = supervisor.take_turn_inputs(&id).expect("turn inputs");
    assert!(
        direct.is_some(),
        "the initial turn runs the literal command"
    );
    supervisor.say(&id, "also check the logs").expect("say");
    supervisor
        .report_delivery_from(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "ok".to_string(),
                question: None,
                reviewed: false,
            },
            "shell",
            None,
            true,
        )
        .expect("report");
    let state = supervisor.state.lock();
    let ticket = state.tickets.iter().find(|t| t.id == id).expect("ticket");
    assert!(
        !ticket.ended,
        "an unread follow-up keeps the ticket open so its delivery is not dropped"
    );
}

#[test]
fn a_retry_turn_keeps_the_timers_health_attribution() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-retry".to_string(),
        task: "run the check".to_string(),
        every_seconds: 60,
        thread: "th-retry".to_string(),
        next_due: 0,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(1), 1);
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "first try failed".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert_eq!(supervisor.state.lock().timer_health["tm-retry"].failures, 1);

    supervisor.retry(&id).expect("retry queued");
    assert!(
        supervisor
            .take_inputs(&id)
            .iter()
            .any(|text| text.contains("retry") || text.contains("run the check")),
        "the retry input is consumed"
    );
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "retry worked".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert_eq!(
        supervisor.state.lock().timer_health["tm-retry"].failures,
        0,
        "a successful retry clears the timer's failure streak"
    );
}

#[test]
fn a_retry_does_not_inherit_a_timer_through_an_intervening_person_turn() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-middle".to_string(),
        task: "check the timer work".to_string(),
        every_seconds: 60,
        thread: "th-middle".to_string(),
        next_due: 0,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(1), 1);
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_turn_inputs(&id);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "timer failed".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert_eq!(
        supervisor.state.lock().timer_health["tm-middle"].failures,
        1
    );

    // A person's unrelated instruction fails on the same ticket.
    supervisor.say(&id, "do something unrelated").expect("say");
    let _ = supervisor.take_turn_inputs(&id);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "person turn failed".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);

    // Retrying that person turn must not clear the timer's streak.
    supervisor.retry(&id).expect("retry queued");
    let _ = supervisor.take_turn_inputs(&id);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "retry worked".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert_eq!(
        supervisor.state.lock().timer_health["tm-middle"].failures,
        1
    );
}

#[test]
fn a_user_turn_ignores_an_unread_timer_input_until_its_own_turn_consumes_it() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-attr".to_string(),
        task: "check the deploy".to_string(),
        every_seconds: 60,
        thread: "th-attr".to_string(),
        next_due: 0,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    supervisor.receive(&ask("do the user work", "th-attr"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    // The timer fires while the person's turn is still running; its input
    // sits unread behind that turn.
    assert_eq!(supervisor.fire_due_timers(1), 1);
    assert_eq!(supervisor.view().rows().len(), 1);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "user work done".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert!(
        !supervisor.state.lock().timer_health.contains_key("tm-attr"),
        "the user's turn must not count the unread timer input"
    );

    assert!(
        supervisor
            .take_inputs(&id)
            .iter()
            .any(|text| text.contains("check the deploy")),
        "the timer input is consumed by the next turn"
    );
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "timer work failed".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    assert_eq!(supervisor.state.lock().timer_health["tm-attr"].failures, 1);
}

/// A timer fire skipped behind a waiting ticket is a scheduled-task
/// failure too: it must enter the proactive plane with the task text.
#[test]
fn a_skipped_timer_fire_emits_a_proactive_signal_with_its_task() {
    let supervisor = Supervisor::new();
    let mut categories = std::collections::BTreeMap::new();
    categories.insert(
        crate::proactive::ProactiveCategory::Timer,
        crate::proactive::CategoryPolicy {
            enabled: true,
            max_depth: crate::proactive::ProactiveDepth::Notify,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(crate::proactive::ProactivePolicy {
        mode: crate::proactive::ProactiveMode::Active,
        categories,
        quiet_hours: None,
        max_open_cards: 1,
        slow_judge: crate::proactive::SlowJudgePolicy {
            enabled: false,
            ..Default::default()
        },
        digest_window_secs: 0,
        digest_max_items: 8,
    });
    supervisor.schedule(TimerSpec {
        id: "tm-clean".to_string(),
        task: "clean old dumps".to_string(),
        every_seconds: 60,
        thread: "th-clean".to_string(),
        next_due: 60,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(60), 1);
    let id = supervisor.view().rows()[0].id.clone();
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "disk full".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    // The open failed ticket makes the next scheduled fire skip; that skip
    // must still reach the proactive plane with the task attached.
    assert_eq!(supervisor.fire_due_timers(120), 1);
    let entry = supervisor
        .proactive_log()
        .into_iter()
        .rev()
        .find(|entry| entry.category == crate::proactive::ProactiveCategory::Timer)
        .expect("timer proactive entry");
    assert!(
        entry
            .decision
            .evidence
            .iter()
            .any(|line| line.contains("clean old dumps")),
        "evidence must carry the timer task: {:?}",
        entry.decision.evidence
    );
    assert!(
        matches!(entry.outcome, crate::proactive::ProactiveOutcome::Notice(_)),
        "the timer notice should be posted through the proactive plane: {:?}",
        entry.outcome
    );
    assert!(
        supervisor
            .notices()
            .iter()
            .any(|notice| notice.id.starts_with("n-proactive-")
                && notice.text.contains("clean old dumps")),
        "the proactive notice must name the scheduled task: {:?}",
        supervisor.notices()
    );
}

/// A one-shot timer is removed when it fires, but its failed outcome must
/// still reach the proactive plane with the task read from the ticket.
#[test]
fn a_one_shot_timer_failure_still_emits_a_proactive_signal() {
    let supervisor = Supervisor::new();
    let mut categories = std::collections::BTreeMap::new();
    categories.insert(
        crate::proactive::ProactiveCategory::Timer,
        crate::proactive::CategoryPolicy {
            enabled: true,
            max_depth: crate::proactive::ProactiveDepth::Notify,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(crate::proactive::ProactivePolicy {
        mode: crate::proactive::ProactiveMode::Active,
        categories,
        quiet_hours: None,
        max_open_cards: 1,
        slow_judge: crate::proactive::SlowJudgePolicy {
            enabled: false,
            ..Default::default()
        },
        digest_window_secs: 0,
        digest_max_items: 8,
    });
    supervisor.schedule(TimerSpec {
        id: "tm-once".to_string(),
        task: "rotate the daily token".to_string(),
        every_seconds: 0,
        thread: "th-once".to_string(),
        next_due: 60,
        kind: crate::TimerKind::Goal,
        once: true,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(60), 1);
    assert!(supervisor.timers().is_empty(), "one-shot is spent");
    let id = supervisor.view().rows()[0].id.clone();
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "token endpoint refused".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    let entry = supervisor
        .proactive_log()
        .into_iter()
        .rev()
        .find(|entry| entry.category == crate::proactive::ProactiveCategory::Timer)
        .expect("timer proactive entry");
    assert!(
        entry
            .decision
            .evidence
            .iter()
            .any(|line| line.contains("rotate the daily token")),
        "one-shot failure must carry the task: {:?}",
        entry.decision.evidence
    );
    assert!(
        matches!(entry.outcome, crate::proactive::ProactiveOutcome::Notice(_)),
        "one-shot failure should post a proactive notice: {:?}",
        entry.outcome
    );
}

/// A one-shot is spent by firing: it must not stay on the board promising
/// a fire that will never come, and its past `next_due` must not make the
/// next tick fire it again.
#[test]
fn a_one_shot_timer_fires_once_and_leaves_the_board() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "at-1".to_string(),
        task: "analyze /home/xzx/app/test".to_string(),
        every_seconds: 0,
        thread: "th".to_string(),
        next_due: 1_000,
        kind: crate::TimerKind::Goal,
        once: true,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(999), 0, "not due yet");
    assert_eq!(
        supervisor.fire_due_timers(1_000),
        1,
        "fires at its due time"
    );
    assert!(
        supervisor.timers().is_empty(),
        "the row is gone after firing"
    );
    assert_eq!(
        supervisor.fire_due_timers(1_001),
        0,
        "and never fires again"
    );
    assert_eq!(
        supervisor.fire_due_timers(9_999),
        0,
        "however late the tick"
    );
}

/// A tick that slept past the due time still creates exactly one ticket:
/// the trigger id is anchored to the due slot, not to the tick.
#[test]
fn a_late_tick_still_makes_one_ticket_for_a_one_shot() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "at-2".to_string(),
        task: "one look".to_string(),
        every_seconds: 0,
        thread: "th".to_string(),
        next_due: 500,
        kind: crate::TimerKind::Goal,
        once: true,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(9_000), 1);
    let ids: Vec<String> = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .map(|ticket| ticket.id.clone())
        .collect();
    assert_eq!(ids.len(), 1, "one ticket, not one per missed slot: {ids:?}");
    assert!(ids[0].contains("at-2"), "{ids:?}");
}

/// A periodic timer still behaves as it did: it advances instead of going
/// away.
#[test]
fn a_periodic_timer_survives_its_fire() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "ev-1".to_string(),
        task: "check".to_string(),
        every_seconds: 60,
        thread: "th".to_string(),
        next_due: 60,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(60), 1);
    let timers = supervisor.timers();
    assert_eq!(timers.len(), 1, "a periodic timer stays");
    assert_eq!(timers[0].next_due, 120, "and moves to its next slot");
}

/// A timer fire must not stack work behind a ticket that is waiting on a
/// person.
///
/// The audit found the loop this pins: a blocked ticket's timer kept
/// firing, each fire appended an input and a `deliver`, and the turn that
/// started found nothing to run and reported "no input". The skip consumes
/// the slot (the schedule still advances) and is announced once per
/// waiting streak rather than every period.
#[test]
fn a_timer_skips_a_ticket_that_is_waiting_on_a_person() {
    let supervisor = Supervisor::new();
    supervisor.set_retry_policy(RetryPolicy::new(2, 0));
    supervisor.receive(&ask("rotate the token", "th"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    assert!(supervisor.assignment_started(&id, false));

    // Spend the retry budget: every reviewed failure is re-dispatched until
    // `max_attempts`, and the last one leaves the ticket waiting.
    for _ in 0..3 {
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "the file was not created".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
    }
    let ticket = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .find(|ticket| ticket.id == id)
        .cloned()
        .expect("ticket");
    assert!(
        ticket.waits_for_person(),
        "the failure is handed to a person"
    );
    assert_eq!(
        ticket.attempts, 2,
        "the re-dispatch budget is spent before the timer fires"
    );
    let inputs_before = ticket.inputs.len();
    let assignments_before = ticket.assignments.len();
    // Drain whatever the retries queued so the assertion below sees only
    // what the timer decides.
    while supervisor.next_effect().is_some() {}

    supervisor.schedule(TimerSpec {
        id: "t1".to_string(),
        task: "check t1".to_string(),
        every_seconds: 10,
        thread: "th".to_string(),
        next_due: 100,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(100), 1, "the slot is consumed");

    let ticket = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .find(|ticket| ticket.id == id)
        .cloned()
        .expect("ticket");
    assert_eq!(
        ticket.inputs.len(),
        inputs_before,
        "a skipped fire appends no input"
    );
    assert_eq!(
        ticket.assignments.len(),
        assignments_before,
        "a skipped fire starts no turn"
    );
    assert!(
        supervisor.next_effect().is_none(),
        "a skipped fire queues no deliver"
    );
    let notices: Vec<crate::notice::Notice> = supervisor
        .notices()
        .into_iter()
        .filter(|notice| notice.id.starts_with("n-timer-skip-"))
        .collect();
    assert_eq!(notices.len(), 1, "the skip is visible in CHAT: {notices:?}");
    assert!(
        notices[0].text.contains("跳过") && notices[0].text.contains("等待中"),
        "the line names the skip and the wait: {}",
        notices[0].text
    );

    // The same slot cannot speak twice: the id is the trigger's, and the
    // fire above used slot 10 (`100 / every_seconds`).
    supervisor.receive(&Trigger {
        id: "timer-t1-10".to_string(),
        kind: crate::domain::TriggerKind::Timer,
        actor: crate::domain::Actor::User,
        text: "check t1".to_string(),
        thread: ThreadKey("th".to_string()),
        acceptance: Vec::new(),
        at: 100,
    });
    assert_eq!(
        supervisor
            .notices()
            .iter()
            .filter(|notice| notice.id.starts_with("n-timer-skip-"))
            .count(),
        1,
        "a re-delivered slot is the same notice"
    );

    // A person's own message is what unblocks the ticket, so it must always
    // go through — the skip is scoped to timer fires.
    supervisor
        .say(&id, "try again with the new token")
        .expect("a person's message is accepted");
    assert!(
        supervisor.next_effect().is_some(),
        "the person's message queues the turn the timer could not"
    );
}

/// A blocked ticket's timer may skip many periods, but the same skip line
/// must not repeat each time; the pause line carries the escalation.
#[test]
fn repeated_timer_skips_post_one_notice_until_paused() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("rotate the token", "th"));
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Blocked,
                summary: "needs the vault password".to_string(),
                question: Some("what is the vault password?".to_string()),
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.schedule(TimerSpec {
        id: "t-skip".to_string(),
        task: "check the rotation".to_string(),
        every_seconds: 10,
        thread: "th".to_string(),
        next_due: 100,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    for step in 0..6 {
        let now = 100 + step * 10;
        if step < 5 {
            assert_eq!(supervisor.fire_due_timers(now), 1, "step {step}");
        } else {
            assert_eq!(
                supervisor.fire_due_timers(now),
                0,
                "the fifth failure pauses the timer"
            );
        }
    }
    let notices = supervisor.notices();
    let skips = notices
        .iter()
        .filter(|notice| notice.id.starts_with("n-timer-skip-"))
        .count();
    assert_eq!(skips, 1, "one skip line per waiting streak: {notices:?}");
    let paused = notices
        .iter()
        .filter(|notice| notice.text.contains("已暂停"))
        .count();
    assert_eq!(paused, 1, "the pause still escalates once: {notices:?}");
}

/// A worker that reports `blocked` leaves the ticket waiting on a person
/// without ever scheduling a retry, so the budget check alone would not
/// catch it: `waits_for_person` is the condition that matters.
#[test]
fn a_timer_skips_a_ticket_whose_worker_reported_blocked() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("deploy the service", "deploy-th"));
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}
    assert!(supervisor.assignment_started(&id, false));
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Blocked,
                summary: "needs the vault password".to_string(),
                question: Some("what is the vault password?".to_string()),
                reviewed: false,
            },
        )
        .expect("report");
    assert_eq!(supervisor.person_action(&id), Some(PersonAction::Answer));

    let inputs_before = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .find(|ticket| ticket.id == id)
        .map(|ticket| ticket.inputs.len())
        .expect("ticket");
    supervisor.schedule(TimerSpec {
        id: "t-deploy".to_string(),
        task: "check the deploy".to_string(),
        every_seconds: 30,
        thread: "deploy-th".to_string(),
        next_due: 90,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(90), 1);
    let inputs_after = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .find(|ticket| ticket.id == id)
        .map(|ticket| ticket.inputs.len())
        .expect("ticket");
    assert_eq!(
        inputs_after, inputs_before,
        "a blocked ticket gets no timer input"
    );
    assert!(
        supervisor
            .notices()
            .iter()
            .any(|notice| notice.id == "n-timer-skip-timer-t-deploy-3"),
        "the skip names the slot that fired at 90s: {:?}",
        supervisor.notices()
    );
    // The schedule advanced: a skipped slot is not a paused timer.
    let timers = supervisor.timers();
    assert_eq!(timers[0].next_due, 120);
}

/// Dropping a dead effect must not swallow the unread work behind it.
///
/// A downstream ticket whose prerequisite failed can never run its queued
/// launch, so `next_effect` drops it. The input the launch would have run
/// stays on the ticket; without a line the person sees work vanish with no
/// explanation.
#[test]
fn dropping_dead_queued_work_says_so_in_chat() {
    let supervisor = Supervisor::new();
    let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
    let (up, down) = (ids[0].clone(), ids[1].clone());
    // `up` runs and fails for a reason nobody retries: `down` is doomed.
    assert_eq!(next_launch(&supervisor).as_deref(), Some(up.as_str()));
    assert!(supervisor.assignment_started(&up, false));
    supervisor
        .report(&up, report(ReportState::Failed, None))
        .expect("failed");

    let down_ticket = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .find(|ticket| ticket.id == down)
        .cloned()
        .expect("downstream ticket");
    assert!(
        down_ticket.inputs.iter().any(|input| !input.read),
        "the downstream ticket still holds its creating ask"
    );

    // The queue holds `down`'s launch; taking the next effect purges it.
    while supervisor.next_effect().is_some() {}

    let notices = supervisor.notices();
    let dropped: Vec<&crate::notice::Notice> = notices
        .iter()
        .filter(|notice| notice.ticket == down)
        .collect();
    assert_eq!(
        dropped.len(),
        1,
        "the dropped work is reported once: {notices:?}"
    );
    assert!(
        dropped[0].text.contains("丢弃") && dropped[0].text.contains("不会运行"),
        "the line says the work was dropped and will not run: {}",
        dropped[0].text
    );
    assert!(
        dropped[0].text.contains("1 条"),
        "the line counts the unread inputs: {}",
        dropped[0].text
    );

    // A second purge of the same state is the same notice: enqueue another
    // dead effect for the same ticket and the line must not repeat.
    {
        let mut state = supervisor.state.lock();
        state.queue.enqueue(Effect::Deliver {
            ticket_id: down.clone(),
        });
    }
    while supervisor.next_effect().is_some() {}
    let again = supervisor
        .notices()
        .iter()
        .filter(|notice| notice.ticket == down)
        .count();
    assert_eq!(
        again, 1,
        "the notice id is the ticket and first unread input"
    );
}

#[test]
fn a_worker_that_never_ran_is_not_retried_automatically() {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        id: "w-1".to_string(),
        kind: crate::domain::TriggerKind::UserAsk,
        actor: crate::domain::Actor::User,
        text: "do work".to_string(),
        thread: ThreadKey("w".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "every agent refused".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("report");
    let effects: Vec<String> = std::iter::from_fn(|| supervisor.next_effect())
        .map(|queued| format!("{:?}", queued.effect))
        .collect();
    assert!(
        !effects.iter().any(|e| e.contains("Deliver")),
        "a worker that never ran has told the person something actionable: {effects:?}"
    );
    assert_eq!(
        supervisor.person_action(&id),
        Some(PersonAction::Failed),
        "the person decides what to do about a worker that could not start"
    );
}

use std::sync::Arc;

fn high_risk(ticket: &str) -> NewDecision {
    crate::decision::NewDecision::tool(ticket, "bash", crate::decision::RiskTier::High)
        .with_args("kubectl delete secret api-key -n stg")
        .why("destructive")
}

#[test]
fn explicit_decision_never_creates_a_standing_grant() {
    let supervisor = Supervisor::new();
    let make = || {
        crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
            .with_args("sudo id")
            .why("sudo confirmation")
            .with_explicit_confirmation(true)
    };
    let decision = supervisor.request_decision(make());
    supervisor
        .decide_with_scope(&decision, true, crate::decision::ApprovalScope::Ticket)
        .expect("approve");
    let stored = supervisor.decision(&decision).expect("decision");
    assert_eq!(stored.scope, crate::decision::ApprovalScope::Once);
    assert!(
        !supervisor.approval_granted("tk-1", "bash", "sudo id"),
        "an explicit sudo confirmation must not become reusable"
    );

    let repeat = supervisor.request_decision(make());
    assert_ne!(repeat, decision, "a repeated request needs a fresh card");
    assert_eq!(
        supervisor.decision(&repeat).map(|d| d.state),
        Some(DecisionState::Pending)
    );
}

#[test]
fn a_standing_grant_keys_on_the_lossless_target() {
    let supervisor = Supervisor::new();
    let decision = supervisor.request_decision(
        crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
            .with_args("touch 'a b'")
            .with_target("touch 'a  b'")
            .why("writes a file"),
    );
    supervisor
        .decide_with_scope(&decision, true, crate::decision::ApprovalScope::Ticket)
        .expect("approve");

    assert!(supervisor.approval_granted("tk-1", "bash", "touch 'a  b'"));
    assert!(
        !supervisor.approval_granted("tk-1", "bash", "touch 'a b'"),
        "a different command with the same display summary must ask again"
    );
}

#[test]
fn explicit_decisions_distinguish_commands_with_the_same_summary() {
    let supervisor = Supervisor::new();
    let summary = "sudo echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa…";
    let make = |target: String| {
        crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
            .with_args(summary)
            .with_target(target)
            .why("sudo confirmation")
            .with_explicit_confirmation(true)
    };

    let first =
        supervisor.request_decision(make(format!("sudo echo {} tail-one", "a".repeat(130))));
    let second =
        supervisor.request_decision(make(format!("sudo echo {} tail-two", "a".repeat(130))));

    assert_ne!(
        first, second,
        "different full targets must not share an explicit card"
    );
    assert_eq!(supervisor.pending_decisions().len(), 2);
}

/// A ticket-scoped answer covers the same call and nothing else.
#[test]
fn a_ticket_scoped_approval_covers_only_that_call() {
    let supervisor = Supervisor::new();
    let decision = supervisor.request_decision(
        crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
            .with_args("cargo test --all")
            .why("runs a command"),
    );
    supervisor
        .decide_with_scope(&decision, true, crate::decision::ApprovalScope::Ticket)
        .expect("approve");
    assert!(supervisor.approval_granted("tk-1", "bash", "cargo test --all"));
    assert!(
        !supervisor.approval_granted("tk-2", "bash", "cargo test --all"),
        "another ticket asks again"
    );
    assert!(
        !supervisor.approval_granted("tk-1", "bash", "rm -rf /"),
        "another target asks again"
    );
    assert!(
        !supervisor.approval_granted("tk-1", "write_file", "cargo test --all"),
        "another tool asks again"
    );

    // A one-shot answer leaves no standing grant behind.
    let once = supervisor.request_decision(
        crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
            .with_args("ls")
            .why("lists files"),
    );
    supervisor.decide(&once, true).expect("approve");
    assert!(!supervisor.approval_granted("tk-1", "bash", "ls"));
}

#[test]
fn a_decision_is_raised_pending_and_answered_once() {
    let supervisor = Supervisor::new();
    let id = supervisor.request_decision(high_risk("tk-1"));
    let decision = supervisor.decision(&id).expect("raised");
    assert_eq!(decision.state, DecisionState::Pending);
    assert_eq!(decision.tool, "bash");
    assert_eq!(decision.risk, crate::decision::RiskTier::High);
    assert_eq!(supervisor.pending_decisions().len(), 1);

    supervisor.decide(&id, true).expect("approve");
    assert_eq!(
        supervisor.decision(&id).map(|d| d.state),
        Some(DecisionState::Approved)
    );
    assert!(supervisor.pending_decisions().is_empty());
    // A second answer is refused rather than overwriting the first.
    assert!(supervisor.decide(&id, false).is_err());
    assert!(supervisor.decide("d-unknown", true).is_err());
}

#[test]
fn an_answered_question_asked_again_is_a_new_decision() {
    let supervisor = Supervisor::new();
    let first = supervisor.request_decision(high_risk("tk-1"));
    supervisor.decide(&first, true).expect("approve");
    let second = supervisor.request_decision(high_risk("tk-1"));
    assert_ne!(
        first, second,
        "a verdict answers the call it was asked for, not the next one"
    );
    assert_eq!(
        supervisor.decision(&second).map(|d| d.state),
        Some(DecisionState::Pending),
        "the second call asks again instead of replaying the approval"
    );
    assert_eq!(supervisor.pending_decisions().len(), 1);
}

#[test]
fn a_pending_occurrence_is_joined_not_multipled() {
    let supervisor = Supervisor::new();
    let first = supervisor.request_decision(high_risk("tk-1"));
    supervisor.decide(&first, false).expect("deny");
    let second = supervisor.request_decision(high_risk("tk-1"));
    assert_ne!(first, second, "a answered id is not reused");
    // The second question is still open: a third identical request joins
    // it instead of stacking `-2`.
    let third = supervisor.request_decision(high_risk("tk-1"));
    assert_eq!(second, third);
    assert_eq!(supervisor.pending_decisions().len(), 1);
}

#[test]
fn approving_a_question_restarts_the_stall_clock() {
    let supervisor = Supervisor::new();
    supervisor.receive(&crate::domain::Trigger {
        id: "h-1".to_string(),
        kind: crate::domain::TriggerKind::UserAsk,
        actor: crate::domain::Actor::User,
        text: "rotate the token".to_string(),
        thread: crate::domain::ThreadKey("th-1".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    let ticket = supervisor.view().rows()[0].id.clone();
    assert!(supervisor.assignment_started(&ticket, false));
    let before = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .find(|t| t.id == ticket)
        .map(|t| t.last_progress_at)
        .expect("ticket");
    let id = supervisor.request_decision(high_risk(&ticket));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    supervisor.decide(&id, true).expect("approve");
    let after = supervisor
        .state
        .lock()
        .tickets
        .iter()
        .find(|t| t.id == ticket)
        .map(|t| t.last_progress_at)
        .expect("ticket");
    assert!(
        after > before,
        "the wait ends where the stall clock must restart: {before} -> {after}"
    );
}

#[test]
fn every_automatic_verdict_gets_its_own_audit_row() {
    let supervisor = Supervisor::new();
    let same = || {
        crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
            .with_args("ls -la")
    };
    let first = supervisor.record_auto_decision(same(), crate::decision::ApprovalOutcome::Approved);
    let second =
        supervisor.record_auto_decision(same(), crate::decision::ApprovalOutcome::Approved);
    assert_ne!(first, second, "a repeat approval is its own row");
    assert_eq!(
        supervisor.decisions().len(),
        2,
        "the AUTO column keeps both, with their own undo windows"
    );
}

#[test]
fn the_same_question_asked_twice_is_one_decision() {
    let supervisor = Supervisor::new();
    let first = supervisor.request_decision(high_risk("tk-1"));
    let second = supervisor.request_decision(high_risk("tk-1"));
    assert_eq!(first, second);
    assert_eq!(supervisor.decisions().len(), 1);
    // A different ticket asking the same question is its own decision.
    let other = supervisor.request_decision(high_risk("tk-2"));
    assert_ne!(first, other);
    assert_eq!(supervisor.decisions().len(), 2);
}

#[test]
fn awaiting_an_approved_decision_returns_when_it_is_answered() {
    let supervisor = Arc::new(Supervisor::new());
    let id = supervisor.request_decision(high_risk("tk-1"));
    let waiter = {
        let supervisor = Arc::clone(&supervisor);
        let id = id.clone();
        std::thread::spawn(move || supervisor.await_decision(&id, Duration::from_secs(5)))
    };
    std::thread::sleep(Duration::from_millis(20));
    supervisor.decide(&id, true).expect("approve");
    assert_eq!(waiter.join().expect("waiter"), DecisionState::Approved);
}

#[test]
fn awaiting_a_denied_decision_reports_the_denial() {
    let supervisor = Arc::new(Supervisor::new());
    let id = supervisor.request_decision(high_risk("tk-1"));
    let waiter = {
        let supervisor = Arc::clone(&supervisor);
        let id = id.clone();
        std::thread::spawn(move || supervisor.await_decision(&id, Duration::from_secs(5)))
    };
    std::thread::sleep(Duration::from_millis(20));
    supervisor.decide(&id, false).expect("deny");
    assert_eq!(waiter.join().expect("waiter"), DecisionState::Denied);
}

#[test]
fn awaiting_past_the_timeout_answers_denied() {
    let supervisor = Supervisor::new();
    let id = supervisor.request_decision(high_risk("tk-1"));
    let started = Instant::now();
    let state = supervisor.await_decision(&id, Duration::from_millis(50));
    assert_eq!(state, DecisionState::Denied);
    assert!(started.elapsed() >= Duration::from_millis(50));
    // The question itself is still open: a timeout answers the *worker*,
    // it does not fabricate a person's answer in the record.
    assert_eq!(
        supervisor.decision(&id).map(|d| d.state),
        Some(DecisionState::Pending)
    );
    // An unknown id is a refusal as well, never an accidental approval.
    assert_eq!(
        supervisor.await_decision("d-unknown", Duration::from_millis(1)),
        DecisionState::Denied
    );
}

#[test]
fn an_auto_decision_is_undoable_only_inside_its_window() {
    let supervisor = Supervisor::new();
    let id = supervisor.record_auto_decision(
        high_risk("tk-1"),
        crate::decision::ApprovalOutcome::Approved,
    );
    assert!(id.starts_with(AUTO_ID_PREFIX));
    let raised = supervisor.decision(&id).expect("recorded").at;
    assert!(supervisor.auto_undoable(&id, raised + AUTO_UNDO_WINDOW_SECS));
    assert!(!supervisor.auto_undoable(&id, raised + AUTO_UNDO_WINDOW_SECS + 1));

    // A human-answered decision is not an automatic one.
    let manual = supervisor.request_decision(high_risk("tk-2"));
    supervisor.decide(&manual, true).expect("approve");
    assert!(!supervisor.auto_undoable(&manual, now_secs()));
    assert!(supervisor.undo_auto(&manual, now_secs()).is_err());
    assert!(supervisor
        .undo_auto(&id, raised + AUTO_UNDO_WINDOW_SECS + 1)
        .is_err());
    let undo = supervisor
        .undo_auto(&id, raised + 5)
        .expect("inside the window");
    assert_eq!(
        supervisor.decision(&undo).map(|d| d.state),
        Some(DecisionState::Pending)
    );
}

#[test]
fn watch_values_and_decisions_survive_a_store_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("t.db"))
        .open()
        .expect("store");
    let supervisor = Supervisor::new();
    let id = supervisor.request_decision(high_risk("tk-1"));
    supervisor.decide(&id, true).expect("approve");
    supervisor.record_auto_decision(
        crate::decision::NewDecision::tool("tk-1", "read_file", crate::decision::RiskTier::Low),
        crate::decision::ApprovalOutcome::Approved,
    );
    supervisor.set_watch(vec![crate::watch::WatchItem::sample(
        &crate::watch::WatchSpec::new(
            "disk",
            "disk",
            crate::watch::WatchKind::Disk,
            "%",
            90.0,
            true,
        ),
        50.0,
        5,
    )]);

    store.save(&supervisor.export()).expect("saved");
    let restored = Supervisor::from_persisted(store.load());
    let decisions = restored.decisions();
    assert_eq!(decisions.len(), 2);
    assert_eq!(
        decisions.iter().find(|d| d.id == id).map(|d| d.state),
        Some(DecisionState::Approved)
    );
    let watch = restored.watch();
    assert_eq!(watch.len(), 1);
    assert_eq!(watch[0].id, "disk");
    assert_eq!(watch[0].limit, 90.0);
    assert!(!watch[0].is_bad());
}

#[test]
fn the_session_table_is_shared_through_the_supervisor() {
    let supervisor = Supervisor::new();
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    crate::session::update(&table, "tk-1", "task", |row| {
        row.state = crate::session::SessionState::Running;
        row.ctx_percent = 17;
    });
    let rows = supervisor.session_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ctx_percent, 17);
    // The handle the caller kept and the one the supervisor hands out are
    // the same table, so a writer on the executor side is visible here.
    let shared = supervisor.sessions();
    crate::session::update(&shared, "tk-1", "task", |row| row.ctx_percent = 33);
    assert_eq!(supervisor.session_rows()[0].ctx_percent, 33);
}

#[test]
fn a_relay_queues_the_handoff_as_the_next_turn_and_spends_budget() {
    let supervisor = Arc::new(Supervisor::new());
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    supervisor.receive(&ask("rotate the token", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    // The first turn is in flight, then hands off.
    assert!(supervisor.assignment_started(&id, false));
    let _ = supervisor.take_inputs(&id);

    supervisor
        .relay(&id, "step 1 done; step 2 needs the new secret")
        .expect("relay accepted");
    let texts = supervisor.take_inputs(&id);
    assert_eq!(texts.len(), 1);
    assert!(texts[0].contains("step 1 done; step 2 needs the new secret"));
    assert!(texts[0].contains("Do not repeat work"));
    // The handoff spends one from the budget and is recorded on the row
    // the board reads.
    let row = supervisor.session_rows().into_iter().next().expect("row");
    assert_eq!(row.relays, 1);
    assert!(row.handoff.is_some());
}

#[test]
fn a_relay_past_the_budget_is_refused_not_looped() {
    let supervisor = Arc::new(Supervisor::new());
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    // The first turn already took its prompt, so only a relay could queue
    // anything afterwards.
    assert!(supervisor.assignment_started(&id, false));
    let _ = supervisor.take_inputs(&id);
    crate::session::update(&table, &id, "fix it", |row| {
        row.relays = crate::card::MAX_RELAYS_PER_TICKET;
    });
    match supervisor.relay(&id, "still going") {
        Err(Refusal::NotApplicable(reason)) => {
            assert!(reason.contains("relay budget"), "{reason}")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(
        supervisor.take_inputs(&id).is_empty(),
        "a refused relay must not queue a turn"
    );
}

#[test]
fn a_relay_to_an_ended_ticket_is_refused() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.stop(&id).expect("stopped");
    assert_eq!(
        supervisor.relay(&id, "handoff"),
        Err(Refusal::AlreadyEnded(id.clone()))
    );
    assert_eq!(
        supervisor.relay("tk-missing", "handoff"),
        Err(Refusal::UnknownTicket("tk-missing".to_string()))
    );
}

#[test]
fn an_ended_ticket_forgets_its_session_row() {
    // The SESSIONS column must not show a finished ticket forever. The row
    // existed for a turn, and the ticket has none left.
    let supervisor = Supervisor::new();
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    crate::session::update(&table, &id, "fix it", |row| {
        row.state = crate::session::SessionState::Running
    });
    assert_eq!(supervisor.session_rows().len(), 1);
    supervisor.stop(&id).expect("stopped");
    assert!(
        supervisor.session_rows().is_empty(),
        "a stopped ticket keeps no session row"
    );
}

#[test]
fn an_accepted_ticket_forgets_its_session_row() {
    let supervisor = Supervisor::new();
    let table = crate::session::new_table();
    supervisor.set_sessions(std::sync::Arc::clone(&table));
    supervisor.receive(&ask("fix it", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor
        .report(&id, report(ReportState::Ready, None))
        .expect("report");
    crate::session::update(&table, &id, "fix it", |row| row.ctx_percent = 91);
    supervisor.accept(&id).expect("accepted");
    assert!(supervisor.session_rows().is_empty());
}

#[test]
fn a_refusal_reads_as_a_sentence() {
    // The daemon sends the IPC error with `Display`; a debug shape there is
    // what a person saw as `NotApplicable("relay budget …")`.
    assert_eq!(
        Refusal::NotApplicable("relay budget spent; this task needs a person").to_string(),
        "relay budget spent; this task needs a person"
    );
    assert_eq!(
        Refusal::UnknownTicket("tk-1".to_string()).to_string(),
        "no such ticket: tk-1"
    );
    assert_eq!(
        Refusal::AlreadyEnded("tk-1".to_string()).to_string(),
        "ticket tk-1 is already over"
    );
}

fn disk_spec(limit: f64) -> WatchSpec {
    WatchSpec::new(
        "disk",
        "disk /",
        crate::watch::WatchKind::Disk,
        "%",
        limit,
        true,
    )
}

fn reading(value: f64, at: u64) -> WatchItem {
    WatchItem::sample(&disk_spec(90.0), value, at)
}

#[test]
fn a_proposed_watch_installs_nothing_until_it_is_approved() {
    let supervisor = Supervisor::new();
    let id = supervisor
        .propose_watch(disk_spec(70.0), "staging filled up twice this week")
        .expect("proposed");

    // The card exists and asks about the condition, with the spec attached.
    let card = supervisor.decision(&id).expect("card");
    assert_eq!(card.kind, crate::decision::DecisionKind::ProposedWatch);
    assert_eq!(card.state, DecisionState::Pending);
    assert_eq!(
        card.spec.as_ref().map(|spec| spec.limit),
        Some(70.0),
        "the card carries exactly what approval would install"
    );
    assert_eq!(card.tool, "disk /");
    // Pending is not installed: the board is still empty.
    assert!(
        supervisor.watch().is_empty(),
        "a proposal must not sample anything before approval"
    );

    // Denying leaves the board as it was.
    supervisor.decide(&id, false).expect("deny");
    assert!(supervisor.watch().is_empty(), "a denied watch never exists");
    assert_eq!(
        supervisor.decision(&id).map(|d| d.state),
        Some(DecisionState::Denied)
    );
}

#[test]
fn approving_a_proposed_watch_is_what_installs_it() {
    let supervisor = Supervisor::new();
    let id = supervisor
        .propose_watch(disk_spec(70.0), "why not")
        .expect("proposed");
    supervisor.decide(&id, true).expect("approve");

    let watch = supervisor.watch();
    assert_eq!(watch.len(), 1);
    assert_eq!(watch[0].id, "disk");
    assert_eq!(
        watch[0].limit, 70.0,
        "the approved threshold is the one stored"
    );
    assert_eq!(watch[0].origin, WatchOrigin::Proposed);
    assert!(watch[0].is_pending(), "approved but not sampled yet");
    assert_eq!(watch[0].display_value(), "--");
}

#[test]
fn a_proposal_that_cannot_be_sampled_is_refused_rather_than_shown() {
    let supervisor = Supervisor::new();
    let bad = WatchSpec::new(
        "has space",
        "x",
        crate::watch::WatchKind::Disk,
        "%",
        90.0,
        true,
    );
    assert!(supervisor.propose_watch(bad, "why").is_err());
    assert!(
        supervisor.decisions().is_empty(),
        "no card for a bad definition"
    );

    // The same id twice is one watch, not two rows.
    supervisor
        .propose_watch(disk_spec(70.0), "first")
        .expect("proposed");
    supervisor
        .decide(&supervisor.decisions()[0].id, true)
        .expect("approve");
    assert!(supervisor.propose_watch(disk_spec(80.0), "again").is_err());
    assert_eq!(supervisor.watch().len(), 1);
}

#[test]
fn a_person_asking_to_watch_installs_it_without_a_card() {
    let supervisor = Supervisor::new();
    let item = supervisor
        .enable_watch(disk_spec(85.0), WatchOrigin::User)
        .expect("enabled");
    assert_eq!(item.origin, WatchOrigin::User);
    assert_eq!(supervisor.watch()[0].limit, 85.0);

    // Re-enabling tightens the definition and keeps nothing stale.
    supervisor
        .enable_watch(disk_spec(95.0), WatchOrigin::User)
        .expect("tightened");
    assert_eq!(supervisor.watch().len(), 1);
    assert_eq!(supervisor.watch()[0].limit, 95.0);

    // A caller cannot claim the sampler's own origin.
    assert!(supervisor
        .enable_watch(disk_spec(1.0), WatchOrigin::Default)
        .is_err());
}

#[test]
fn sampling_folds_into_the_trend_ring_and_an_approved_watch_survives() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(vec![reading(40.0, 1)]);
    supervisor.set_watch(vec![reading(41.0, 2)]);
    let watch = supervisor.watch();
    assert_eq!(watch[0].history, vec![40.0, 41.0]);
    assert_eq!(watch[0].value, 41.0);

    // A watch a person enabled is not erased by a pass that did not read it.
    supervisor
        .enable_watch(
            WatchSpec::for_kind("work", "work disk", crate::watch::WatchKind::WorkDisk, 85.0),
            WatchOrigin::User,
        )
        .expect("enabled");
    supervisor.set_watch(vec![reading(42.0, 3)]);
    let ids: Vec<String> = supervisor.watch().iter().map(|i| i.id.clone()).collect();
    assert_eq!(ids, ["disk", "work"]);

    // A default watch the sampler stopped reading disappears.
    supervisor.set_watch(Vec::new());
    let ids: Vec<String> = supervisor.watch().iter().map(|i| i.id.clone()).collect();
    assert_eq!(ids, ["work"]);
}

#[test]
fn a_breach_is_reported_once_and_stamped_on_its_row() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(vec![reading(50.0, 1)]);

    // Crossing the line posts a line and marks the row.
    let breaches = supervisor.apply_watch_samples(vec![reading(95.0, 2)]);
    assert_eq!(breaches.len(), 1);
    assert_eq!(breaches[0].id, "disk");
    supervisor.note_board(breaches[0].message());
    supervisor.note_watch(&breaches[0].id, "已提醒");
    assert_eq!(supervisor.watch()[0].note, "已提醒");
    let notices = supervisor.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].text, "▲ disk / 超过 95%，阈值 90%");
    assert_eq!(notices[0].ticket, "", "a monitor line is about the board");

    // Still out of range: the second pass says nothing new.
    let breaches = supervisor.apply_watch_samples(vec![reading(96.0, 3)]);
    assert!(breaches.is_empty(), "a standing alarm is not repeated");
    assert_eq!(supervisor.notices().len(), 1);
}

#[test]
fn the_command_window_feeds_the_failure_watch() {
    let supervisor = Supervisor::new();
    assert_eq!(supervisor.command_failure_percent(), 0.0);
    for ok in [true, false, false, false] {
        supervisor.record_command_outcome(ok);
    }
    assert_eq!(supervisor.command_failure_percent(), 75.0);
}

#[test]
fn removing_a_watch_reports_whether_it_existed() {
    let supervisor = Supervisor::new();
    supervisor
        .enable_watch(disk_spec(70.0), WatchOrigin::User)
        .expect("enabled");
    assert!(supervisor.remove_watch("disk"));
    assert!(supervisor.watch().is_empty());
    assert!(!supervisor.remove_watch("disk"), "nothing left to remove");
}

#[test]
fn the_conversation_survives_a_store_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("t.db"))
        .open()
        .expect("store");
    let supervisor = Supervisor::new();
    supervisor.note_board("▲ disk 越界");
    supervisor.note_ticket("tk-1", "✓ s1 完成");
    store.save(&supervisor.export()).expect("saved");

    let restored = Supervisor::from_persisted(store.load());
    let texts: Vec<String> = restored
        .notices()
        .iter()
        .map(|notice| notice.text.clone())
        .collect();
    assert_eq!(texts, ["▲ disk 越界", "✓ s1 完成"]);
}

// -----------------------------------------------------------------------
// Autonomous exploration
// -----------------------------------------------------------------------

/// A board with one disk signal carrying `history` as its trend.
fn board_with(history: &[f64]) -> Vec<WatchItem> {
    let spec = WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0);
    let mut item = WatchItem::sample(&spec, history[0], 1);
    for value in &history[1..] {
        item.push_sample(*value);
    }
    vec![item]
}

/// A board whose disk signal sits just short of its line.
fn board_with_approach(times: usize) -> Vec<WatchItem> {
    let mut history = vec![84.0];
    history.extend(vec![86.0; times.saturating_sub(1)]);
    board_with(&history)
}

#[test]
fn the_plugin_raises_one_card_and_installs_nothing() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let policy = crate::explore::ExplorePolicy {
        recurrences: 2,
        interval_secs: 0,
        ..crate::explore::ExplorePolicy::default()
    };
    let decision = supervisor.explore(&policy, 100).expect("a card");
    let pending = supervisor.pending_decisions();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, decision);
    assert_eq!(
        pending[0].kind,
        crate::decision::DecisionKind::ProposedWatch
    );
    assert_eq!(pending[0].spec.as_ref().map(|s| s.limit), Some(86.0));
    // Nothing was installed: the board still holds only the default row.
    let ids: Vec<String> = supervisor.watch().into_iter().map(|w| w.id).collect();
    assert_eq!(ids, ["disk"], "a proposal is a card, never a monitor");
}

#[test]
fn approving_the_card_installs_it_and_denying_it_does_not() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let policy = crate::explore::ExplorePolicy {
        recurrences: 2,
        interval_secs: 0,
        ..crate::explore::ExplorePolicy::default()
    };
    let approved = supervisor.explore(&policy, 100).expect("a card");
    supervisor.decide(&approved, true).expect("approve");
    let item = supervisor.watch_item("disk-early-86").expect("installed");
    assert_eq!(item.origin, WatchOrigin::Proposed);
    assert_eq!(item.limit, 86.0);
    assert!(item.is_pending(), "not sampled yet");

    // The other direction: a fresh supervisor, a denied card, no row.
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let denied = supervisor.explore(&policy, 100).expect("a card");
    supervisor.decide(&denied, false).expect("deny");
    assert!(supervisor.watch_item("disk-early-86").is_none());
    assert!(supervisor.explore_memory().blocks(&WatchSpec::for_kind(
        "disk-early-86",
        "disk early",
        crate::watch::WatchKind::Disk,
        86.0
    )));
}

#[test]
fn watch_rows_order_by_planner_priority() {
    let supervisor = Supervisor::new();
    let mut low = WatchSpec::for_kind("low", "low", crate::watch::WatchKind::Disk, 90.0);
    low.priority = -2;
    let mut high = WatchSpec::for_kind("high", "high", crate::watch::WatchKind::Memory, 10.0);
    high.priority = 7;
    let normal = WatchSpec::for_kind("normal", "normal", crate::watch::WatchKind::Load, 8.0);
    supervisor
        .enable_watch(low, WatchOrigin::User)
        .expect("low watch");
    supervisor
        .enable_watch(normal, WatchOrigin::User)
        .expect("normal watch");
    supervisor
        .enable_watch(high, WatchOrigin::User)
        .expect("high watch");
    let ids: Vec<String> = supervisor.watch().into_iter().map(|item| item.id).collect();
    assert_eq!(ids, ["high", "normal", "low"]);
}

#[test]
fn a_denied_proposal_is_not_raised_again_but_a_stricter_line_still_is() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let policy = crate::explore::ExplorePolicy {
        recurrences: 2,
        interval_secs: 0,
        ..crate::explore::ExplorePolicy::default()
    };
    let denied = supervisor.explore(&policy, 100).expect("a card");
    assert_eq!(
        supervisor
            .decision(&denied)
            .and_then(|decision| decision.spec)
            .map(|spec| spec.limit),
        Some(86.0)
    );
    supervisor.decide(&denied, false).expect("deny");

    // Same evidence, next tick: nothing to say.
    assert!(supervisor.explore(&policy, 200).is_none());

    // A stricter line is a different question and may be asked: 82 alerts
    // earlier than the 86 the person turned down. Replacing the row (rather
    // than folding a sample into it) is what makes the window exact.
    assert!(supervisor.remove_watch("disk"));
    supervisor.set_watch(board_with(&[80.0, 82.0]));
    let stricter = supervisor.explore(&policy, 300).expect("a stricter line");
    assert_eq!(
        supervisor
            .decision(&stricter)
            .and_then(|decision| decision.spec)
            .map(|spec| spec.limit),
        Some(82.0)
    );
}

#[test]
fn the_disabled_plugin_never_proposes() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let policy = crate::explore::ExplorePolicy {
        enabled: false,
        recurrences: 2,
        interval_secs: 0,
        ..crate::explore::ExplorePolicy::default()
    };
    assert!(supervisor.explore(&policy, 100).is_none());
    assert!(supervisor.pending_decisions().is_empty());
}

#[test]
fn an_unanswered_card_exhausts_the_pending_budget() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let policy = crate::explore::ExplorePolicy {
        recurrences: 2,
        interval_secs: 0,
        max_pending: 1,
        ..crate::explore::ExplorePolicy::default()
    };
    assert!(supervisor.explore(&policy, 1_000).is_some());
    assert!(
        supervisor.explore(&policy, 1_001).is_none(),
        "one question at a time"
    );
}

#[test]
fn the_interval_rate_limits_a_second_proposal_after_the_first_is_answered() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let policy = crate::explore::ExplorePolicy {
        recurrences: 2,
        interval_secs: 600,
        max_pending: 4,
        // The refusal memory is off, so only the clock can explain silence.
        remember_refusals: false,
        ..crate::explore::ExplorePolicy::default()
    };
    let first = supervisor.explore(&policy, 1_000).expect("a card");
    supervisor.decide(&first, false).expect("deny");
    // New evidence, a line that has never been asked about: only the clock
    // can explain silence now. The row is dropped first because
    // `set_watch` folds a reading into the trend it already has, and this
    // window has to be exactly what the test says it is.
    assert!(supervisor.remove_watch("disk"));
    supervisor.set_watch(board_with(&[85.0, 87.0]));
    assert!(
        supervisor.explore(&policy, 1_100).is_none(),
        "too soon after the last proposal"
    );
    let second = supervisor.explore(&policy, 1_600).expect("a card");
    assert_eq!(
        supervisor
            .decision(&second)
            .and_then(|decision| decision.spec)
            .map(|spec| spec.limit),
        Some(87.0)
    );
}

#[test]
fn a_ticket_waiting_on_a_person_silences_the_plugin() {
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    supervisor.receive(&ask("please fix the build", "t"));
    // Make the ticket `Waiting` with a question, i.e. person/answer.
    let id = supervisor.view().rows()[0].id.clone();
    supervisor
        .report_by(
            &id,
            crate::domain::Report {
                state: crate::domain::ReportState::Waiting,
                summary: String::new(),
                question: Some("which branch?".to_string()),
                reviewed: false,
            },
            "scripted",
        )
        .expect("report");
    assert_eq!(supervisor.person_action(&id), Some(PersonAction::Answer));
    let policy = crate::explore::ExplorePolicy {
        recurrences: 2,
        interval_secs: 0,
        ..crate::explore::ExplorePolicy::default()
    };
    assert!(
        supervisor.explore(&policy, 100).is_none(),
        "the board's attention belongs to the person's question"
    );
}

#[test]
fn a_removed_default_is_never_reseeded() {
    let supervisor = Supervisor::new();
    let plan = || crate::watch::WatchPlan {
        specs: vec![
            WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
            WatchSpec::for_kind("load", "load 1m", crate::watch::WatchKind::Load, 8.0),
        ],
        ..crate::watch::WatchPlan::default()
    };
    assert_eq!(supervisor.seed_default_watches(&plan()), 2);
    assert_eq!(
        supervisor.seed_default_watches(&plan()),
        0,
        "seeding is idempotent"
    );

    assert!(supervisor.remove_watch("disk"));
    assert!(supervisor.explore_memory().was_removed("disk"));
    assert_eq!(supervisor.seed_default_watches(&plan()), 0);
    assert!(supervisor.watch_item("disk").is_none());

    // The other signal is still there, and a manual enable overrules the
    // removal.
    assert!(supervisor.watch_item("load").is_some());
    supervisor
        .enable_watch(
            WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
            WatchOrigin::User,
        )
        .expect("enable");
    assert!(!supervisor.explore_memory().was_removed("disk"));
}

#[test]
fn a_config_threshold_replaces_the_persisted_default_and_keeps_its_history() {
    // A daemon restarted with a new `supervisor.watch` entry must apply the
    // new line to the row it already has: reseeding only when the board is
    // empty would leave the old threshold in the store forever.
    let supervisor = Supervisor::new();
    let plan = |limit: f64| crate::watch::WatchPlan {
        specs: vec![WatchSpec::for_kind(
            "disk",
            "disk /",
            crate::watch::WatchKind::Disk,
            limit,
        )],
        ..crate::watch::WatchPlan::default()
    };
    assert_eq!(supervisor.seed_default_watches(&plan(90.0)), 1);
    supervisor.set_watch(vec![WatchItem::sample(
        &WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
        40.0,
        1,
    )]);

    assert_eq!(
        supervisor.seed_default_watches(&plan(95.0)),
        0,
        "an existing row is updated, not added"
    );
    let item = supervisor.watch_item("disk").expect("row");
    assert_eq!(item.limit, 95.0, "the config's line wins");
    assert_eq!(item.history, vec![40.0], "the trend survives the edit");
}

#[test]
fn a_config_entry_switches_a_shipped_signal_off_without_remembering_it() {
    // `enabled: false` is the config's way to delete a default. Unlike a
    // row removed from the board, it is not a permanent refusal: dropping
    // the entry brings the signal back on the next start.
    let supervisor = Supervisor::new();
    let shipped = || {
        vec![
            WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
            WatchSpec::for_kind("load", "load 1m", crate::watch::WatchKind::Load, 8.0),
        ]
    };
    assert_eq!(
        supervisor.seed_default_watches(&crate::watch::WatchPlan {
            specs: shipped(),
            ..crate::watch::WatchPlan::default()
        }),
        2
    );

    let off = crate::watch::WatchPlan {
        specs: vec![shipped()[1].clone()],
        disabled: vec!["disk".to_string()],
        explicit: vec!["disk".to_string()],
        problems: Vec::new(),
    };
    supervisor.seed_default_watches(&off);
    assert!(supervisor.watch_item("disk").is_none(), "switched off");
    assert!(!supervisor.explore_memory().was_removed("disk"));

    // The entry is gone from the config: the shipped signal returns.
    assert_eq!(
        supervisor.seed_default_watches(&crate::watch::WatchPlan {
            specs: shipped(),
            ..crate::watch::WatchPlan::default()
        }),
        1
    );
    assert!(supervisor.watch_item("disk").is_some());
}

#[test]
fn seeding_refreshes_command_interval_and_priority_of_default_rows() {
    let supervisor = Supervisor::new();
    let mut spec = WatchSpec::for_kind("probe", "probe", crate::watch::WatchKind::Command, 10.0);
    spec.command = "printf 1".to_string();
    spec.interval_secs = 12;
    spec.priority = 3;
    let plan = crate::watch::WatchPlan {
        specs: vec![spec.clone()],
        ..crate::watch::WatchPlan::default()
    };
    assert_eq!(supervisor.seed_default_watches(&plan), 1);
    let item = supervisor.watch_item("probe").expect("seeded");
    assert_eq!(item.command, "printf 1");
    assert_eq!(item.interval_secs, 12);
    assert_eq!(item.priority, 3);

    spec.command = "printf 2".to_string();
    spec.interval_secs = 30;
    spec.priority = 9;
    supervisor.seed_default_watches(&crate::watch::WatchPlan {
        specs: vec![spec],
        ..crate::watch::WatchPlan::default()
    });
    let item = supervisor.watch_item("probe").expect("refreshed");
    assert_eq!(item.command, "printf 2");
    assert_eq!(item.interval_secs, 30);
    assert_eq!(item.priority, 9);
}

#[test]
fn a_config_entry_overrules_a_row_deleted_from_the_board() {
    // Deleting the row is a decision made in the panel; naming the id in
    // the config is a later one, so the config wins.
    let supervisor = Supervisor::new();
    let plan = crate::watch::WatchPlan {
        specs: vec![WatchSpec::for_kind(
            "disk",
            "disk /",
            crate::watch::WatchKind::Disk,
            90.0,
        )],
        ..crate::watch::WatchPlan::default()
    };
    supervisor.seed_default_watches(&plan);
    assert!(supervisor.remove_watch("disk"));
    assert!(supervisor.explore_memory().was_removed("disk"));

    let explicit = crate::watch::WatchPlan {
        explicit: vec!["disk".to_string()],
        ..plan
    };
    assert_eq!(supervisor.seed_default_watches(&explicit), 1);
    assert!(supervisor.watch_item("disk").is_some());
    assert!(!supervisor.explore_memory().was_removed("disk"));
}

#[test]
fn removing_an_approved_monitor_is_a_refusal_the_plugin_hears() {
    let supervisor = Supervisor::new();
    supervisor
        .enable_watch(
            WatchSpec::for_kind(
                "disk-early-86",
                "disk early",
                crate::watch::WatchKind::Disk,
                86.0,
            ),
            WatchOrigin::Proposed,
        )
        .expect("install");
    assert!(supervisor.remove_watch("disk-early-86"));
    assert!(supervisor.explore_memory().blocks(&WatchSpec::for_kind(
        "disk-early-86",
        "disk early",
        crate::watch::WatchKind::Disk,
        86.0
    )));
    assert!(!supervisor.explore_memory().was_removed("disk-early-86"));
}

#[test]
fn the_explore_memory_survives_a_store_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Location::File(dir.path().join("t.db"))
        .open()
        .expect("store");
    let supervisor = Supervisor::new();
    supervisor.set_watch(board_with_approach(3));
    let policy = crate::explore::ExplorePolicy {
        recurrences: 2,
        interval_secs: 0,
        ..crate::explore::ExplorePolicy::default()
    };
    let card = supervisor.explore(&policy, 1_000).expect("a card");
    supervisor.decide(&card, false).expect("deny");
    supervisor.remove_watch("disk");
    store.save(&supervisor.export()).expect("saved");

    let restored = Supervisor::from_persisted(store.load());
    let memory = restored.explore_memory();
    assert_eq!(memory.last_at, 1_000);
    assert_eq!(memory.proposals.len(), 1);
    assert_eq!(memory.refusals.len(), 1);
    assert!(memory.was_removed("disk"));
    assert!(restored.watch().is_empty(), "the removal survived too");
}

// --- in-flight dedupe (one request, one turn) --------------------------

/// The same request arriving twice on one thread is one delivery.
///
/// A timer that fires the words a person already typed, a panel composer
/// re-submitting a line: the second arrival used to push a second input and
/// a second `deliver`, so the same work could run again the moment the
/// first turn ended.
#[test]
fn the_same_request_on_one_thread_is_carried_once() {
    let supervisor = Supervisor::new();
    let thread = "delegate-sess";
    supervisor.receive(&ask("rotate the token", thread));
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}

    // Same words, a different trigger id: a timer slot, a re-submitted line.
    let mut again = ask("rotate the token", thread);
    again.id = "timer-t-17".to_string();
    supervisor.receive(&again);

    let state = supervisor.state.lock();
    let ticket = state.tickets.iter().find(|t| t.id == id).expect("ticket");
    assert_eq!(
        ticket.inputs.len(),
        1,
        "the repeated request must not become a second input: {:?}",
        ticket.inputs
    );
    assert_eq!(
        state.queue.len(),
        0,
        "nothing to hand over: the request is already the open ticket's input"
    );
}

/// Equal text on a *different* thread is separate work and stays separate.
///
/// The scope of "the same request" is one conversation: another thread is a
/// different workspace with its own owner, and merging the two would
/// silently swallow a task the person asked for elsewhere.
#[test]
fn the_same_words_on_another_thread_stay_separate_work() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("run the migration", "sess-a"));
    supervisor.receive(&ask("run the migration", "sess-b"));

    let view = supervisor.view();
    assert_eq!(
        view.rows().len(),
        2,
        "two conversations, two tickets: {:?}",
        view.rows().iter().map(|r| &r.id).collect::<Vec<_>>()
    );
    assert!(view.rows().iter().all(|row| !row.id.is_empty()));
}

/// Two hand-offs queued for one ticket collapse into one turn.
///
/// A turn takes every unread input at once, so a second `deliver` beside an
/// undelivered one would start a turn with nothing left to run and report
/// "no input" — a result the board shows as real work.
#[test]
fn a_ticket_never_queues_two_hand_offs() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix the parser", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}

    supervisor.say(&id, "one more thing").expect("said");
    supervisor.say(&id, "and another").expect("said");
    let state = supervisor.state.lock();
    assert_eq!(
        state
            .queue
            .iter()
            .filter(|q| q.effect.kind() == "deliver")
            .count(),
        1,
        "one pending hand-off carries both messages"
    );
    assert_eq!(
        state.tickets[0].inputs.len(),
        3,
        "both messages are kept for the turn"
    );
}

/// A plan step that names work already in flight on its thread reuses it.
///
/// The step's prompt is the request; if a ticket on this plan's thread is
/// already running that very line, starting a second worker on it would run
/// the work twice in the same directory.
#[test]
fn a_plan_step_reuses_a_ticket_already_running_the_same_request() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("plan-thread".to_string());
    supervisor.receive(&ask("scan the tree", "plan-thread"));
    let delegated = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}

    let mut plan_step = step("scan", "scan the tree", &[], 0);
    plan_step.acceptance.clear();
    let ids = supervisor.accept_plan(&thread, "clean up the tree", &[plan_step]);
    assert_eq!(
        ids,
        vec![delegated.clone()],
        "the step resolves to the ticket already doing it"
    );
    assert_eq!(
        supervisor.view().rows().len(),
        1,
        "no second ticket for the same request"
    );
    // The dispatch gate may queue one launch for it (it has no report yet),
    // but never two: one ticket, one worker.
    assert!(
            supervisor
                .state
                .lock()
                .queue
                .iter()
                .filter(|queued| {
                    queued.effect.kind() == "launch"
                        && matches!(&queued.effect, Effect::Launch { ticket_id } if *ticket_id == delegated)
                })
                .count()
                <= 1,
            "one launch per ticket"
        );
}
#[test]
fn plan_steps_with_different_acceptance_contracts_are_not_merged() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("criteria-thread".into());
    let mut first = step("scan-a", "scan the tree", &[], 0);
    first.acceptance = vec!["include hidden files".into()];
    let mut second = step("scan-b", "scan the tree", &[], 0);
    second.acceptance = vec!["include generated files".into()];
    let ids = supervisor.accept_plan(&thread, "scan", &[first, second]);
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(supervisor.view().rows().len(), 2);
}
#[test]
fn plan_steps_with_the_same_acceptance_contract_are_reused() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("same-criteria-thread".into());
    let mut first = step("scan-a", "scan the tree", &[], 0);
    first.acceptance = vec!["include hidden files".into()];
    let mut second = step("scan-b", "scan the tree", &[], 0);
    second.acceptance = vec![" include   hidden files ".into()];
    let ids = supervisor.accept_plan(&thread, "scan", &[first, second]);
    assert_eq!(ids.len(), 1);
    assert_eq!(supervisor.view().rows().len(), 1);
}
#[test]
fn plan_ticket_id_changes_when_acceptance_changes() {
    let thread = ThreadKey("criteria-id-thread".into());
    let mut first = step("same", "scan the tree", &[], 0);
    first.acceptance = vec!["include hidden files".into()];
    let mut second = first.clone();
    second.acceptance = vec!["include generated files".into()];
    assert_ne!(
        plan_ticket_id(&thread, &first),
        plan_ticket_id(&thread, &second)
    );
}

/// A plan step for another thread does not borrow this thread's ticket.
#[test]
fn a_plan_step_does_not_reuse_work_from_another_thread() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("scan the tree", "other-thread"));
    while supervisor.next_effect().is_some() {}

    let thread = ThreadKey("plan-thread".to_string());
    let ids = supervisor.accept_plan(&thread, "goal", &[step("scan", "scan the tree", &[], 0)]);
    assert_eq!(ids.len(), 1);
    assert_ne!(
        ids[0],
        supervisor.view().rows()[0].id,
        "another conversation's ticket is not this plan's step"
    );
    assert_eq!(supervisor.view().rows().len(), 2);
}

/// A session created for a goal already running on the thread attaches.
#[test]
fn a_session_for_a_goal_already_running_attaches_to_it() {
    let supervisor = Supervisor::new();
    let thread = ThreadKey("sess".to_string());
    supervisor.receive(&ask("audit the config", "sess"));
    let delegated = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}

    let id = supervisor
        .create_session(&thread, "audit the config", 0)
        .expect("created");
    assert_eq!(
        id, delegated,
        "one request in one conversation is one session"
    );
    assert_eq!(supervisor.view().rows().len(), 1);
}

// --- retry budget and backoff ------------------------------------------

/// The reviewed-failure retry spends the *configured* budget.
///
/// The old code read a compiled-in constant, so `max_attempts: 5` in the
/// file still stopped after two retries and the person was asked earlier
/// than their configuration said.
#[test]
fn the_reviewed_retry_uses_the_configured_attempt_budget() {
    let supervisor = Supervisor::new();
    supervisor.set_retry_policy(RetryPolicy::new(5, 0));
    supervisor.receive(&ask("do work", "r"));
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}

    let mut retries = 0;
    loop {
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "still wrong".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        let queued = std::iter::from_fn(|| supervisor.next_effect())
            .filter(|q| q.effect.kind() == "deliver")
            .count();
        if queued == 0 {
            break;
        }
        retries += 1;
        assert!(retries <= 5, "the configured budget is the ceiling");
    }
    assert_eq!(retries, 5, "five retries, as configured");
    assert_eq!(supervisor.person_action(&id), Some(PersonAction::Failed));
}

/// A zero backoff keeps the old behaviour: the retry is ready at once.
#[test]
fn a_zero_backoff_leaves_the_retry_immediately_ready() {
    let supervisor = Supervisor::new();
    supervisor.set_retry_policy(RetryPolicy::new(2, 0));
    supervisor.receive(&ask("do work", "b"));
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}

    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "fell short".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report");
    assert!(
        supervisor.assignment_started(&id, false),
        "with no backoff the retry takes its slot on the next dispatch"
    );
}

/// A backoff refuses dispatch until its moment, then lets it through.
#[test]
fn a_backoff_delays_the_retry_until_it_is_due() {
    let supervisor = Supervisor::new();
    // A long backoff so the test does not race the wall clock.
    supervisor.set_retry_policy(RetryPolicy::new(3, 600));
    supervisor.receive(&ask("do work", "d"));
    let id = supervisor.view().rows()[0].id.clone();
    while supervisor.next_effect().is_some() {}

    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "fell short".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report");
    assert!(
        !supervisor.assignment_started(&id, false),
        "a turn inside its backoff must not be dispatched"
    );
    // The person's own action outranks the automatic delay.
    supervisor
        .say(&id, "try again now")
        .expect("a person's words are due now");
    assert!(
        supervisor.assignment_started(&id, false),
        "typing clears the automatic backoff"
    );
}

/// The doubling is bounded and never overflows, whatever the config says.
#[test]
fn the_backoff_doubles_and_saturates_at_the_ceiling() {
    let policy = RetryPolicy::new(2, 5);
    assert_eq!(policy.delay_for(0), std::time::Duration::ZERO);
    assert_eq!(policy.delay_for(1), std::time::Duration::from_secs(5));
    assert_eq!(policy.delay_for(2), std::time::Duration::from_secs(10));
    assert_eq!(policy.delay_for(3), std::time::Duration::from_secs(20));
    assert_eq!(
        policy.delay_for(u8::MAX),
        std::time::Duration::from_secs(MAX_RETRY_BACKOFF_SECS),
        "255 attempts asks for a factor no u64 holds; the ceiling answers"
    );
    assert_eq!(
        RetryPolicy::new(2, 0).delay_for(3),
        std::time::Duration::ZERO,
        "a switched-off backoff never delays"
    );
}

#[test]
fn a_delegated_ask_keeps_the_acceptance_criteria_it_carried() {
    // The judge and the review card check work against the ticket's
    // acceptance. A requester who states criteria in the ask must have them
    // arrive on the ticket, not on the floor.
    let supervisor = Supervisor::new();
    let trigger = Trigger {
        id: "acceptance-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "report the disk usage".to_string(),
        thread: ThreadKey("accept-th".to_string()),
        acceptance: vec![
            "every mount is listed".to_string(),
            "the output is a table".to_string(),
        ],
        at: 0,
    };
    assert!(supervisor.receive(&trigger).is_some());
    let id = supervisor.view().rows()[0].id.clone();
    assert_eq!(
        supervisor.view().rows()[0].acceptance,
        vec![
            "every mount is listed".to_string(),
            "the output is a table".to_string()
        ],
        "the board shows the contract"
    );
    let (scope, acceptance) = supervisor.ticket_mandate(&id).expect("ticket known");
    assert!(scope.contains("report the disk usage"), "{scope}");
    assert_eq!(
        acceptance,
        vec![
            "every mount is listed".to_string(),
            "the output is a table".to_string()
        ],
        "the judge receives the requester's own criteria"
    );
}

#[test]
fn a_plain_ask_leaves_acceptance_empty() {
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("just do it", "plain-th"));
    let id = supervisor.view().rows()[0].id.clone();
    assert!(supervisor.view().rows()[0].acceptance.is_empty());
    let (_, acceptance) = supervisor.ticket_mandate(&id).expect("ticket known");
    assert!(acceptance.is_empty(), "an ask with no criteria states none");
}

#[test]
fn a_follow_up_sharpening_the_criteria_reaches_the_judge() {
    // The first ask named no criteria; the person then states them on the
    // same thread. The open ticket adopts them so the judge and the review
    // card see the sharpened contract for the rest of the run.
    let supervisor = Supervisor::new();
    let first = Trigger {
        id: "criteria-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "report the disk usage".to_string(),
        thread: ThreadKey("criteria-th".to_string()),
        acceptance: Vec::new(),
        at: 0,
    };
    supervisor.receive(&first);
    let id = supervisor.view().rows()[0].id.clone();
    assert!(supervisor.ticket_mandate(&id).unwrap().1.is_empty());

    let follow_up = Trigger {
        id: "criteria-2".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "and show the inode count per mount".to_string(),
        thread: ThreadKey("criteria-th".to_string()),
        acceptance: vec!["each mount shows its inode count".to_string()],
        at: 1,
    };
    supervisor.receive(&follow_up);
    assert_eq!(
        supervisor.view().rows().len(),
        1,
        "a follow-up stays on the open ticket"
    );
    assert_eq!(
        supervisor.ticket_mandate(&id).unwrap().1,
        vec!["each mount shows its inode count".to_string()]
    );

    // Criteria already stated are never replaced by a later message; new
    // criteria are appended so the original promise cannot be loosened.
    let third = Trigger {
        id: "criteria-3".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "also print a summary line".to_string(),
        thread: ThreadKey("criteria-th".to_string()),
        acceptance: vec!["something else entirely".to_string()],
        at: 2,
    };
    supervisor.receive(&third);
    assert_eq!(
        supervisor.ticket_mandate(&id).unwrap().1,
        vec![
            "each mount shows its inode count".to_string(),
            "something else entirely".to_string()
        ]
    );
}

#[test]
fn approving_a_proactive_action_appends_the_applied_outcome() {
    use crate::proactive::{
        CategoryPolicy, ProactiveAction, ProactiveCategory, ProactiveDepth, ProactiveMode,
        ProactiveOutcome, ProactivePolicy, ProactiveSignal, ProactiveVerdict, SlowJudgePolicy,
    };
    use crate::watch::WatchBreach;

    let mut categories = std::collections::BTreeMap::new();
    categories.insert(
        ProactiveCategory::Watch,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Ask,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 20,
            allow_auto_ticket: false,
        },
    );
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(ProactivePolicy {
        mode: ProactiveMode::Active,
        categories,
        quiet_hours: None,
        max_open_cards: 4,
        slow_judge: SlowJudgePolicy::default(),
        digest_window_secs: 0,
        digest_max_items: 8,
    });

    let breach = WatchBreach {
        id: "disk".to_string(),
        name: "disk usage".to_string(),
        value: "95%".to_string(),
        limit: "90%".to_string(),
        above: true,
    };
    let signal = ProactiveSignal::watch_breach(&breach, 1_700_000_000);
    let signal_id = signal.id.clone();
    let original = supervisor
        .observe_proactive_signal(signal)
        .expect("evaluated");
    assert_eq!(original.verdict, ProactiveVerdict::Act);
    assert_eq!(supervisor.proactive_log().len(), 1);

    let action = ProactiveAction::OpenTicket {
        signal_id: signal_id.clone(),
        category: ProactiveCategory::Watch,
        subject: "disk".to_string(),
        task: "clean cache".to_string(),
        acceptance: Vec::new(),
        chain_depth: 0,
        direct_command: false,
    };
    let card = supervisor.request_decision(NewDecision::proactive_action(
        action.clone(),
        "disk is full",
    ));
    supervisor.decide(&card, true).expect("approved");

    let log = supervisor.proactive_log();
    assert_eq!(log.len(), 2, "history stays append-only");
    assert!(
        matches!(&log[0].outcome, ProactiveOutcome::Notice(_)),
        "the initial observation is kept as its own row"
    );
    let latest = log.last().expect("approval row");
    assert_eq!(latest.signal_id, signal_id);
    assert_eq!(latest.category, ProactiveCategory::Watch);
    assert_eq!(latest.decision, original, "the original decision is kept");
    assert_eq!(latest.action, Some(action));
    assert!(
        matches!(&latest.outcome, ProactiveOutcome::Ticket(id) if id.starts_with("tk-")),
        "latest outcome records the opened ticket: {:?}",
        latest.outcome
    );
}

#[test]
fn denying_a_proactive_action_leaves_the_log_unchanged() {
    use crate::proactive::{ProactiveAction, ProactiveCategory};

    let supervisor = Supervisor::new();
    let action = ProactiveAction::OpenTicket {
        signal_id: "ps-denied".to_string(),
        category: ProactiveCategory::Watch,
        subject: "disk".to_string(),
        task: "delete old logs".to_string(),
        acceptance: Vec::new(),
        chain_depth: 0,
        direct_command: false,
    };
    let card = supervisor.request_decision(NewDecision::proactive_action(action, "disk is full"));
    supervisor.decide(&card, false).expect("denied");
    assert!(supervisor.proactive_log().is_empty());
}

#[test]
fn ending_a_timer_ticket_prunes_it_into_timer_history() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-history".to_string(),
        task: "check deploy".to_string(),
        every_seconds: 60,
        thread: "th-history".to_string(),
        next_due: 60,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(60), 1);
    while supervisor.next_effect().is_some() {}
    let (ticket_id, started_at) = {
        let mut state = supervisor.state.lock();
        let ticket = state.tickets.first_mut().expect("timer ticket");
        ticket.ended = true;
        let card = crate::card::ResultCard {
            body: "deploy finished\nmore detail".to_string(),
            ..Default::default()
        };
        ticket.card = Some(card);
        (ticket.id.clone(), ticket.started_at)
    };

    assert_eq!(supervisor.prune_history(1_234), 1);
    assert!(supervisor.view().rows().is_empty(), "ticket row is pruned");
    assert!(
        supervisor.sessions_overview().is_empty(),
        "session is pruned"
    );
    let runs = supervisor.timer_runs("tm-history");
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.ticket_id, ticket_id);
    assert_eq!(run.title, "check deploy");
    assert_eq!(run.started_at, started_at);
    assert_eq!(run.ended_at, 1_234);
    assert_eq!(run.outcome, "done");
    assert_eq!(run.detail, "deploy finished");

    let exported = supervisor.export();
    assert_eq!(
        exported
            .timer_runs
            .get("tm-history")
            .cloned()
            .unwrap_or_default(),
        runs
    );
    let restored = Supervisor::from_persisted(exported);
    assert_eq!(restored.timer_runs("tm-history"), runs);
}

#[test]
fn ended_non_timer_tickets_are_capped_by_retention_limit() {
    let supervisor = Supervisor::new();
    for index in 0..(TICKET_HISTORY_KEEP + 5) {
        supervisor.receive(&ask(&format!("task {index}"), &format!("th-load-{index}")));
    }
    {
        let mut state = supervisor.state.lock();
        state.queue.clear();
        for ticket in &mut state.tickets {
            ticket.ended = true;
        }
    }

    assert_eq!(supervisor.prune_history(1_000), 5);
    let state = supervisor.state.lock();
    assert_eq!(state.tickets.len(), TICKET_HISTORY_KEEP);
    let titles: Vec<&str> = state.tickets.iter().map(|t| t.title.as_str()).collect();
    assert!(titles.contains(&"task 5"), "newest kept: {titles:?}");
    assert!(!titles.contains(&"task 0"), "oldest dropped: {titles:?}");
    assert!(!titles.contains(&"task 4"), "oldest dropped: {titles:?}");
    assert!(titles.contains(&"task 104"));
}

#[test]
fn timer_runs_per_timer_are_capped() {
    let supervisor = Supervisor::new();
    supervisor.schedule(TimerSpec {
        id: "tm-cap".to_string(),
        task: "periodic check".to_string(),
        every_seconds: 60,
        thread: "th-cap".to_string(),
        next_due: 60,
        kind: crate::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    for step in 0..(TIMER_RUN_KEEP + 5) {
        let now = 60 * (step as u64 + 1);
        assert_eq!(supervisor.fire_due_timers(now), 1, "step {step}");
        while supervisor.next_effect().is_some() {}
        {
            let mut state = supervisor.state.lock();
            for ticket in &mut state.tickets {
                ticket.ended = true;
            }
        }
        assert_eq!(supervisor.prune_history(now + 30), 1, "step {step}");
    }

    let runs = supervisor.timer_runs("tm-cap");
    assert_eq!(runs.len(), TIMER_RUN_KEEP);
    assert_eq!(runs.first().map(|run| run.ended_at), Some(60 * 6 + 30));
    assert_eq!(runs.last().map(|run| run.ended_at), Some(60 * 55 + 30));
}

#[test]
fn ended_tickets_with_live_references_are_not_pruned() {
    let supervisor = Supervisor::new();
    for thread in ["t-prereq", "t-running", "t-queued", "t-free", "t-dependent"] {
        supervisor.receive(&ask(&format!("work {thread}"), thread));
    }
    while supervisor.next_effect().is_some() {}
    let ids: Vec<String> = {
        let state = supervisor.state.lock();
        state.tickets.iter().map(|t| t.id.clone()).collect()
    };
    let (prereq_id, running_id, queued_id, free_id, dependent_id) = (
        ids[0].clone(),
        ids[1].clone(),
        ids[2].clone(),
        ids[3].clone(),
        ids[4].clone(),
    );
    {
        let mut state = supervisor.state.lock();
        for ticket in &mut state.tickets {
            if ticket.id != dependent_id {
                ticket.ended = true;
            }
        }
        let dependent = state
            .tickets
            .iter_mut()
            .find(|ticket| ticket.id == dependent_id)
            .expect("dependent ticket");
        dependent.prereqs = vec![prereq_id.clone()];
        state.running.push(running_id.clone());
        state.queue.enqueue(crate::engine::Effect::Deliver {
            ticket_id: queued_id.clone(),
        });
        for id in [&prereq_id, &running_id, &queued_id, &free_id] {
            let ticket = state
                .tickets
                .iter_mut()
                .find(|ticket| &ticket.id == id)
                .expect("timer ticket");
            ticket.inputs[0].trigger_id = "timer-tm-protect-1".to_string();
        }
    }

    assert_eq!(supervisor.prune_history(500), 1);
    let runs = supervisor.timer_runs("tm-protect");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].ticket_id, free_id);
    let state = supervisor.state.lock();
    let remaining: std::collections::HashSet<&str> = state
        .tickets
        .iter()
        .map(|ticket| ticket.id.as_str())
        .collect();
    assert!(!remaining.contains(free_id.as_str()));
    assert!(remaining.contains(prereq_id.as_str()));
    assert!(remaining.contains(running_id.as_str()));
    assert!(remaining.contains(queued_id.as_str()));
    assert!(remaining.contains(dependent_id.as_str()));
}
