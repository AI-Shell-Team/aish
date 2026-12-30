use super::super::*;
use super::{ask, temp_store};
use crate::domain::{AssignmentState, Basis, Report, ReportState, Strength, ThreadKey};
use crate::Supervisor;

#[test]
fn a_memory_store_is_durable_silently() {
    let store = Location::Memory.open().expect("memory opens");
    assert!(!store.is_durable());
    store.save(&Persisted::default()).expect("save is a no-op");
    assert!(store.load().tickets.is_empty());
    // A memory store has nothing to read, which is not a read failure: the
    // production entry point must not refuse to start on it.
    let loaded = store.try_load().expect("nothing to read is not a failure");
    assert!(loaded.tickets.is_empty());
}

#[test]
fn a_store_without_the_worker_column_is_migrated_on_open() {
    // Regression: stores written before worker attribution lack the
    // `worker` column; opening them must ALTER it in, not fail every save.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ticket (
                 id TEXT PRIMARY KEY, title TEXT NOT NULL, thread TEXT NOT NULL,
                 strength TEXT NOT NULL, basis TEXT NOT NULL, scope TEXT NOT NULL,
                 ended INTEGER NOT NULL, attention TEXT,
                 next_assignment INTEGER NOT NULL DEFAULT 0,
                 next_input INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE assignment (
                 ticket_id TEXT NOT NULL, seq INTEGER NOT NULL, state TEXT NOT NULL,
                 report_state TEXT, report_summary TEXT, report_question TEXT,
                 PRIMARY KEY (ticket_id, seq));
             CREATE TABLE input (
                 ticket_id TEXT NOT NULL, seq INTEGER NOT NULL, trigger_id TEXT,
                 text TEXT NOT NULL, read INTEGER NOT NULL,
                 PRIMARY KEY (ticket_id, seq));
             CREATE TABLE effect (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT, ticket_id TEXT);",
        )
        .unwrap();
    }
    // Opening an old store migrates it in place.
    let store = Location::File(path.clone())
        .open()
        .expect("old store opens");
    // And the save that used to fail now works.
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix the parser", "th1"));
    store
        .save(&supervisor.export())
        .expect("save after migration");
    assert_eq!(store.load().tickets.len(), 1);
}

#[test]
fn tickets_survive_a_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix the parser", "th1"));

    let store = temp_store(&dir);
    store.save(&supervisor.export()).expect("saved");
    let loaded = store.load();

    assert_eq!(loaded.tickets.len(), 1);
    assert_eq!(loaded.tickets[0].title, "fix the parser");
    assert_eq!(loaded.tickets[0].mandate.strength, Strength::Explicit);
    assert_eq!(loaded.tickets[0].mandate.basis, Basis::Direct);
    assert_eq!(loaded.tickets[0].inputs.len(), 1);
    assert_eq!(loaded.tickets[0].inputs[0].text, "fix the parser");
}

#[test]
fn watchdog_progress_and_attempts_survive_a_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("slow work", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    assert!(supervisor.assignment_started(&id, false));
    // One stall: the reaper stamps the clock and spends an attempt.
    let last = supervisor
        .export()
        .tickets
        .iter()
        .find(|ticket| ticket.id == id)
        .expect("ticket exported")
        .last_progress_at;
    assert!(last > 0, "a dispatch stamps progress");
    assert_eq!(
        supervisor.reap_stalled(last + 10, std::time::Duration::from_secs(5), 2),
        vec![id.clone()]
    );

    let store = temp_store(&dir);
    store.save(&supervisor.export()).expect("saved");
    let loaded = store.load();
    let ticket = &loaded.tickets[0];
    assert_eq!(ticket.attempts, 1, "the retry budget is durable");
    assert!(ticket.last_progress_at > 0);
    assert!(
        ticket
            .latest_report()
            .is_some_and(|report| report.summary.contains("stalled")),
        "the stall report is durable too"
    );
}

#[test]
fn reports_and_attention_survive() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Progress,
                summary: "halfway".to_string(),
                question: Some("which file?".to_string()),
                reviewed: false,
            },
        )
        .unwrap();

    let store = temp_store(&dir);
    store.save(&supervisor.export()).unwrap();
    let loaded = store.load();

    let ticket = &loaded.tickets[0];
    assert_eq!(ticket.attention.as_deref(), Some("which file?"));
    let report = ticket.latest_report().expect("report kept");
    assert_eq!(report.summary, "halfway");
    assert_eq!(report.question.as_deref(), Some("which file?"));
}

#[test]
fn a_queued_effect_survives_so_work_is_not_lost() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));

    let store = temp_store(&dir);
    store.save(&supervisor.export()).unwrap();
    let loaded = store.load();

    assert_eq!(
        loaded.effects.len(),
        1,
        "the launch decision must outlive the process"
    );
    assert_eq!(loaded.effects[0].0, "launch");
}

#[test]
fn a_report_that_ends_the_turn_is_persisted_as_ended() {
    // The panel showed "running" forever because the assignment row kept
    // its pre-report state.
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);

    let store = temp_store(&dir);
    store.save(&supervisor.export()).unwrap();
    // A save before the report must show a running assignment.
    assert_eq!(
        store.load().tickets[0].assignments[0].state,
        AssignmentState::Running
    );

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
        .unwrap();
    store.save(&supervisor.export()).unwrap();

    let loaded = store.load();
    let assignment = &loaded.tickets[0].assignments[0];
    assert_eq!(assignment.state, AssignmentState::Ended);
    assert_eq!(
        assignment.report.as_ref().map(|r| r.state),
        Some(ReportState::Ready)
    );
    assert_eq!(assignment.report.as_ref().unwrap().summary, "done");
}

#[test]
fn a_restored_supervisor_keeps_its_stage() {
    // The point of persistence: a restart must not resurrect finished work
    // as if it were queued again, nor lose a blocked ticket's state.
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.assignment_started(&id, false);
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Ready,
                summary: "all done".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .unwrap();

    let store = temp_store(&dir);
    store.save(&supervisor.export()).unwrap();

    let restored = Supervisor::from_persisted(store.load());
    let view = restored.view();
    assert_eq!(view.rows()[0].stage.label(), "Awaiting review");
    assert_eq!(view.rows()[0].detail, "all done");
}

#[test]
fn saving_twice_does_not_duplicate_rows() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix", "th1"));

    let store = temp_store(&dir);
    store.save(&supervisor.export()).unwrap();
    store.save(&supervisor.export()).unwrap();

    assert_eq!(store.load().tickets.len(), 1);
}

#[test]
fn the_database_file_is_created_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/supervisor.db");
    let store = Location::File(path.clone()).open().expect("opens");
    assert!(store.is_durable());
    assert_eq!(store.path(), Some(path.as_path()));
    assert!(path.exists(), "the file must exist after opening");
}

#[test]
fn an_interrupted_assignment_survives_a_round_trip() {
    use crate::domain::{Assignment, AssignmentState};

    let supervisor = crate::Supervisor::new();
    let trigger = crate::Trigger {
        id: "delegate-crash".to_string(),
        kind: crate::domain::TriggerKind::UserAsk,
        actor: crate::domain::Actor::User,
        text: "finish the job".to_string(),
        thread: crate::domain::ThreadKey("t".to_string()),
        acceptance: Vec::new(),
        at: 0,
    };
    supervisor.receive(&trigger);
    let _ = supervisor.next_effect();
    let mut persisted = supervisor.export();
    persisted.effects.clear();
    for ticket in &mut persisted.tickets {
        ticket.assignments = vec![Assignment {
            id: "a-1".to_string(),
            state: AssignmentState::Interrupted,
            report: None,
            worker: "aish".to_string(),
        }];
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let store = Location::File(dir.path().join("supervisor.db"))
        .open()
        .expect("file store");
    store.save(&persisted).expect("save");
    let loaded = store.load();
    let assignment = &loaded.tickets[0].assignments[0];
    assert_eq!(
        assignment.state,
        AssignmentState::Interrupted,
        "the interrupted state must not decay into running on reload"
    );
}

#[test]
fn decisions_and_watch_survive_the_store_round_trip() {
    use crate::decision::{Decision, DecisionKind, DecisionState, RiskTier};
    use crate::watch::WatchItem;

    let dir = tempfile::tempdir().unwrap();
    let store = temp_store(&dir);
    let supervisor = Supervisor::new();
    let mut persisted = supervisor.export();
    persisted.decisions = vec![Decision {
        id: "d-1".to_string(),
        kind: DecisionKind::DangerousTool,
        ticket: "tk-1".to_string(),
        tool: "bash".to_string(),
        args_summary: "rm -rf /tmp/x".to_string(),
        target: "rm -rf /tmp/x".to_string(),
        risk: RiskTier::High,
        why: "destructive".to_string(),
        state: DecisionState::Pending,
        at: 7,
        spec: None,
        scope: crate::decision::ApprovalScope::Once,
        action: None,
        requires_explicit_confirmation: false,
    }];
    let mut watch = WatchItem::sample(
        &crate::watch::WatchSpec::new(
            "disk",
            "disk",
            crate::watch::WatchKind::Disk,
            "%",
            90.0,
            true,
        ),
        91.0,
        9,
    );
    watch.push_sample(93.0);
    persisted.watch = vec![watch];
    persisted.notices = vec![crate::notice::Notice::board("n-1", "disk 越界", 10)];
    persisted.timer_health.insert(
        "tm-1".to_string(),
        TimerHealth {
            failures: 4,
            muted: false,
        },
    );
    persisted.grants = vec![crate::decision::ApprovalGrant {
        ticket: "tk-1".to_string(),
        tool: "bash".to_string(),
        target: "cargo test --all".to_string(),
        at: 11,
    }];

    store.save(&persisted).expect("saved");
    let loaded = store.load();
    assert_eq!(loaded.decisions, persisted.decisions);
    assert_eq!(loaded.watch, persisted.watch);
    assert!(loaded.watch[0].is_bad());
    assert_eq!(loaded.watch[0].history, vec![91.0, 93.0]);
    assert_eq!(
        loaded.notices, persisted.notices,
        "the conversation survives"
    );
    assert_eq!(
        loaded.timer_health, persisted.timer_health,
        "a failure streak survives a restart"
    );
    assert_eq!(
        loaded.grants, persisted.grants,
        "a standing approval survives a restart"
    );
}

#[test]
fn a_document_written_before_decisions_existed_still_loads() {
    // The upgrade path: `Persisted` gained `decisions` and `watch`, and a
    // JSON document from the previous build has neither. Loading must keep
    // the tickets and default the new fields, not refuse the file.
    let old = r#"{
        "tickets": [{
            "id": "tk-old",
            "title": "old work",
            "mandate": {"strength": "Explicit", "basis": "Direct", "scope": "old work"},
            "thread": "th-1",
            "ended": false,
            "prereqs": [],
            "priority": 0,
            "acceptance": [],
            "last_progress_at": 0,
            "attempts": 0,
            "attention": null,
            "assignments": [],
            "inputs": []
        }],
        "effects": [["launch", "tk-old"]],
        "timers": []
    }"#;
    let loaded: Persisted = serde_json::from_str(old).expect("old document loads");
    assert_eq!(loaded.tickets.len(), 1);
    assert_eq!(loaded.tickets[0].id, "tk-old");
    assert_eq!(
        loaded.effects,
        vec![("launch".to_string(), "tk-old".to_string())]
    );
    assert!(loaded.decisions.is_empty());
    assert!(loaded.watch.is_empty());
    // The result card defaults to "no card yet", which is the honest
    // reading of a document written before it existed.
    assert!(loaded.tickets[0].card.is_none());
}

#[test]
fn a_result_card_survives_a_save_and_load() {
    let dir = tempfile::tempdir().unwrap();
    let store = temp_store(&dir);
    let supervisor = Supervisor::new();
    let thread = ThreadKey("sess".to_string());
    let id = supervisor.create_session(&thread, "ship it", 0).unwrap();
    supervisor.record_card(
        &id,
        crate::card::ResultCard {
            body: "wrote the parser".to_string(),
            acceptance: Vec::new(),
            did: vec!["wrote the parser".to_string()],
            artifacts: vec!["src/parse.rs".to_string()],
            open_questions: Vec::new(),
        },
    );
    store.save(&supervisor.export()).expect("saved");

    let restored = Supervisor::from_persisted(store.load());
    let session = restored.session(&id).expect("still listed");
    let card = session.card.expect("card kept");
    assert_eq!(card.artifacts, vec!["src/parse.rs".to_string()]);
    assert_eq!(
        session.lifecycle,
        crate::hub::SessionLifecycle::Idle,
        "a session with no live turn reads as idle"
    );
}

#[test]
fn a_store_written_before_the_card_columns_is_migrated_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old-lifecycle.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ticket (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 thread TEXT NOT NULL,
                 strength TEXT NOT NULL,
                 basis TEXT NOT NULL,
                 scope TEXT NOT NULL,
                 ended INTEGER NOT NULL,
                 attention TEXT,
                 next_assignment INTEGER NOT NULL DEFAULT 0,
                 next_input INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
    }
    let store = Location::File(path).open().expect("migrated");
    let persisted = store.load();
    assert!(persisted.tickets.is_empty());
    // The new column exists, so a ticket with a card can be written into
    // the upgraded file.
    let supervisor = Supervisor::new();
    let thread = ThreadKey("sess".to_string());
    let id = supervisor.create_session(&thread, "migrated", 0).unwrap();
    supervisor.record_card(
        &id,
        crate::card::ResultCard {
            body: "migrated".to_string(),
            acceptance: Vec::new(),
            did: vec!["migrated".to_string()],
            artifacts: Vec::new(),
            open_questions: Vec::new(),
        },
    );
    store
        .save(&supervisor.export())
        .expect("saved into the upgraded store");
    let restored = Supervisor::from_persisted(store.load());
    assert!(restored.session(&id).unwrap().card.is_some());
}
