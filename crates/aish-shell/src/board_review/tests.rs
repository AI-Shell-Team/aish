use super::*;
use aish_llm::ToolCall;
use aish_supervisor::card::ResultCard;
use aish_supervisor::domain::{Actor, Report, ReportState, ThreadKey, Trigger, TriggerKind};
use aish_supervisor::hub::{HubSession, SessionLifecycle};
use aish_supervisor::watch::{WatchKind, WatchOrigin};
use aish_supervisor::Supervisor;

fn row(id: &str, stage: Stage, detail: &str) -> TicketRow {
    TicketRow {
        id: id.to_string(),
        title: format!("task {id}"),
        stage,
        retryable: false,
        detail: detail.to_string(),
        question: None,
        thread: "t-1".to_string(),
        worker: "aish".to_string(),
        goal: format!("goal of {id}"),
        acceptance: Vec::new(),
        review_body: detail.to_string(),
        priority: 0,
        started_at: 0,

        blocked_by: String::new(),
        dependency_held: false,
        waiting_on: Vec::new(),
        workdir: String::new(),
    }
}

fn view(rows: Vec<TicketRow>) -> View {
    View::from_parts(rows, 0)
}

/// A review allowance spent to exactly the cap, the way a session that
/// ran its rounds arrives at the exhaustion branch.
fn spent_ledger(rounds: u32) -> ReviewLedger {
    let mut ledger = ReviewLedger::new();
    for n in 0..rounds {
        // Each filler card is a new result (fresh detail, so a fresh
        // content-addressed key), so each round spends until the
        // allowance is gone.
        let board = view(vec![completed(
            "tk-fill",
            &format!("filler result {n} that nobody needs judged twice"),
        )]);
        ledger.set_budget(crate::board_review::Budget {
            enabled: true,
            max_rounds: rounds,
            max_per_ticket: u8::MAX,
            max_generation: u8::MAX,
        });
        assert!(
            ledger.next(&board, 1).is_some(),
            "round {n} must be spendable"
        );
    }
    ledger
}

#[test]
fn exhaustion_closes_budget_notices_but_keeps_real_results() {
    let ledger = spent_ledger(2);
    assert!(ledger.exhausted());

    let board = view(vec![
        // A card that says the worker ran out of turns: nothing to judge.
        completed(
            "tk-dead",
            "out of turn budget (the 60-turn budget): the work is incomplete",
        ),
        // A card with a real report: the person's call, whatever the budget.
        completed("tk-done", "rotated the token; 38/38 checks pass"),
    ]);
    let closable: Vec<String> = ledger
        .self_closable_on_exhaustion(&board)
        .iter()
        .map(|event| event.ticket.clone())
        .collect();
    assert_eq!(closable, vec!["tk-dead".to_string()], "{closable:?}");
}

#[test]
fn a_live_allowance_closes_nothing() {
    // The sweep only runs once the session's rounds are spent: with
    // budget left, closing anything would be the reviewer overriding the
    // policy it exists to serve.
    let ledger = ReviewLedger::new();
    let board = view(vec![completed(
        "tk-dead",
        "out of turn budget (the 60-turn budget): the work is incomplete",
    )]);
    assert!(ledger.self_closable_on_exhaustion(&board).is_empty());
}

#[test]
fn an_exhausted_ledger_closes_a_live_budget_notice_ticket() {
    // The real-supervisor shape: a worker burned its turns, the review
    // narrowed and re-ran it, and the card is another budget notice. The
    // sweep must name exactly that ticket so the caller can end it.
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "do the impossible", "th"));
    let live = supervisor.view().rows()[0].id.clone();
    supervisor
        .report(
            &live,
            Report {
                state: ReportState::Blocked,
                summary: "out of turn budget (the 60-turn budget): the work is incomplete"
                    .to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("blocked report accepted");

    let ledger = spent_ledger(2);
    let closable = ledger.self_closable_on_exhaustion(&supervisor.view());
    assert_eq!(
        closable
            .iter()
            .map(|e| e.ticket.as_str())
            .collect::<Vec<_>>(),
        vec![live.as_str()]
    );
}

fn completed(id: &str, detail: &str) -> TicketRow {
    row(id, Stage::Person(PersonAction::Review), detail)
}

fn failed(id: &str, detail: &str) -> TicketRow {
    row(id, Stage::Person(PersonAction::Failed), detail)
}

fn watch(name: &str, value: f64, limit: f64) -> WatchItem {
    WatchItem {
        id: format!("w-{name}"),
        name: name.to_string(),
        value,
        unit: "%".to_string(),
        limit,
        above_is_bad: true,
        history: vec![value],
        at: 1,
        origin: WatchOrigin::Default,
        kind: WatchKind::Disk,
        note: String::new(),
        command: String::new(),
        interval_secs: 0,
        priority: 0,
        failed: false,
    }
}

#[test]
fn a_finished_card_is_reviewed_and_a_question_is_not() {
    let board = view(vec![
        row("tk-ask", Stage::Person(PersonAction::Answer), "which file?"),
        completed("tk-done", "rotated the token"),
        row("tk-run", Stage::Working { queued: false }, "working"),
        row("tk-idle", Stage::Idle, "waiting"),
    ]);
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 10).expect("the finished card");
    assert_eq!(event.ticket, "tk-done");
    assert_eq!(event.kind, ReviewKind::Completed);
    assert_eq!(event.card, "rotated the token");
    assert_eq!(event.goal, "goal of tk-done");
    assert_eq!(event.generation, 0);
    assert!(ledger.next(&board, 10).is_none(), "one round per tick");
}

#[test]
fn the_same_card_is_never_reviewed_twice() {
    let board = view(vec![completed("tk-1", "did the thing")]);
    let mut ledger = ReviewLedger::new();
    assert!(ledger.next(&board, 1).is_some());
    // Same board, later tick: the key is content-addressed, so nothing is
    // re-run even though the ticket still waits for review.
    assert!(ledger.next(&board, 2).is_none());
    assert_eq!(ledger.rounds(), 1);
    assert_eq!(ledger.ticket_rounds("tk-1"), 1);
}

#[test]
fn a_new_card_on_the_same_ticket_is_a_new_event() {
    let mut ledger = ReviewLedger::new();
    let first = view(vec![completed("tk-1", "wrote the file")]);
    let second = view(vec![completed("tk-1", "wrote the file and the test")]);
    assert!(ledger.next(&first, 1).is_some());
    let event = ledger.next(&second, 2).expect("second card differs");
    assert_eq!(event.ticket, "tk-1");
    assert_eq!(ledger.ticket_rounds("tk-1"), 2);
    // The per-ticket cap holds from here on, whatever the card says.
    let third = view(vec![completed("tk-1", "a third report")]);
    assert!(ledger.next(&third, 3).is_none(), "per-ticket cap");
}

#[test]
fn the_session_budget_bounds_the_whole_board() {
    let mut ledger = ReviewLedger::new();
    ledger.set_budget(Budget {
        max_rounds: 2,
        ..Budget::default()
    });
    for n in 0..5 {
        let board = view(vec![completed(&format!("tk-{n}"), "done")]);
        let allowed = ledger.next(&board, 1).is_some();
        assert_eq!(allowed, n < 2, "round {n}");
    }
    assert_eq!(ledger.rounds(), 2);
}

#[test]
fn a_recursive_chain_stops_at_the_generation_cap() {
    let mut ledger = ReviewLedger::new();
    // Generation 0: a person's own ask.
    assert!(ledger
        .next(&view(vec![completed("tk-root", "root done")]), 1)
        .is_some());
    // Its review creates one follow-up: generation 1.
    ledger.note_created("tk-root", &["tk-child".to_string()]);
    assert_eq!(ledger.generation_of("tk-child"), 1);
    assert!(ledger
        .next(&view(vec![completed("tk-child", "child done")]), 2)
        .is_some());
    // And that review creates generation 2, which is the last one that runs.
    ledger.note_created("tk-child", &["tk-grandchild".to_string()]);
    assert_eq!(ledger.generation_of("tk-grandchild"), 2);
    assert!(ledger
        .next(
            &view(vec![completed("tk-grandchild", "grandchild done")]),
            3
        )
        .is_some());
    // Generation 3 exists only if generation 2 produced it — which it cannot
    // review, so the chain has ended.
    ledger.note_created("tk-grandchild", &["tk-deep".to_string()]);
    assert!(ledger
        .next(&view(vec![completed("tk-deep", "deep done")]), 4)
        .is_none());
    assert_eq!(ledger.rounds(), 3);
}

#[test]
fn a_blocked_ticket_is_an_exception_not_a_completion() {
    let board = view(vec![failed("tk-1", "the deploy failed: no credentials")]);
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("an exception is reviewed");
    assert_eq!(event.kind, ReviewKind::Exception);
    assert!(event.card.contains("no credentials"));
    assert_eq!(event.key.len(), "rv-".len() + 12);
}

/// A row a prerequisite holds is `Blocked` on the board, but it is not an
/// exception: no worker ran, so there is no report to judge and a send-back
/// would queue a message the next effect drops. Reviewing it would spend the
/// budget on a question the prerequisite's own ticket has to answer.
#[test]
fn a_dependency_held_row_is_not_an_exception_to_review() {
    let mut held = row(
        "tk-held",
        Stage::Person(PersonAction::Blocked),
        "tk-up did not finish",
    );
    held.blocked_by = "tk-up".to_string();
    held.dependency_held = true;
    // The dependency's own ticket still reads as a reviewable exception.
    let upstream = failed("tk-up", "the deploy failed");
    let board = view(vec![held, upstream]);

    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("the real exception");
    assert_eq!(event.ticket, "tk-up");
    assert!(
        ledger.next(&board, 2).is_none(),
        "the dependency-held row must never buy a round"
    );
    assert_eq!(ledger.ticket_rounds("tk-held"), 0);
    // Even with the budget raised, the held row stays out of reach: the
    // decision is structural, not a consequence of running out.
    let mut ledger = ReviewLedger::new();
    ledger.set_budget(Budget {
        max_rounds: u32::MAX,
        max_per_ticket: u8::MAX,
        ..Budget::default()
    });
    assert!(ledger.next(&board, 3).is_some(), "the upstream card");
    assert!(ledger.next(&board, 4).is_none(), "and nothing else");
}

/// Failures can retry, but only within the original budget.
#[test]
fn a_failed_review_may_retry_only_within_the_original_budget() {
    let board = view(vec![completed("tk-1", "did it")]);
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("the card");
    assert_eq!(ledger.rounds(), 1);
    ledger.refund(&event);
    assert_eq!(ledger.rounds(), 1);
    assert!(!ledger.has_seen(&event.key), "the card is open again");
    let retry = ledger.next(&board, 2).expect("the same card comes back");
    assert_eq!(retry.key, event.key);
    ledger.refund(&retry);
    assert_eq!(ledger.rounds(), 2);
    assert!(ledger.next(&board, 3).is_none());
}

#[test]
fn a_refund_never_reopens_an_older_verdict() {
    let mut ledger = ReviewLedger::new();
    let first = ledger
        .next(&view(vec![completed("tk-1", "done")]), 1)
        .unwrap();
    let second = ledger
        .next(&view(vec![completed("tk-2", "done")]), 2)
        .expect("second card");
    assert_ne!(first.key, second.key);
    // Refunding the older event is a no-op: the newer round is the only one
    // that could have failed, and `poll_review` only ever refunds that one.
    ledger.refund(&first);
    assert_eq!(ledger.rounds(), 2);
    assert!(ledger.has_seen(&first.key));
    ledger.refund(&second);
    assert_eq!(ledger.rounds(), 2);
}

/// The allowance running out is a fact the person has to be told, and only
/// while cards are still waiting: an exhausted ledger on an empty board is
/// not news.
#[test]
fn exhaustion_is_reported_only_while_a_card_is_pending() {
    let mut ledger = ReviewLedger::new();
    ledger.set_budget(Budget {
        max_rounds: 1,
        ..Budget::default()
    });
    let board = view(vec![
        completed("tk-1", "done"),
        completed("tk-2", "also done"),
    ]);
    assert!(!ledger.exhausted(), "nothing spent yet");
    assert!(ledger.next(&board, 1).is_some());
    assert!(ledger.exhausted());
    assert!(ledger.has_pending(&board), "tk-2 is still waiting");
    // With a board that has no reviewable rows left, the switch is quiet.
    let quiet = view(vec![row(
        "tk-run",
        Stage::Working { queued: false },
        "working",
    )]);
    assert!(!ledger.has_pending(&quiet));
}

/// The reviewer AI owns acceptance: its `accept=true` ends the ticket even
/// when the per-criterion checklist is incomplete, and its `accept=false`
/// hands the work back to the same ticket instead of ending it.
#[test]
fn ai_accept_is_authoritative_over_per_criterion_checklist() {
    let mut ticket = completed("tk-1", "wrote the test and it passes");
    ticket.acceptance = vec![
        "the test file exists".to_string(),
        "the test passes in CI".to_string(),
    ];
    ticket.review_body = "created tests/parser.rs and ran it locally".to_string();
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");

    let reply_accept = ReviewReply {
        accept: true,
        reply: Reply {
            message: "done — Deployment remains unverified".to_string(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: vec![CriterionVerdict {
            criterion: "the test file exists".to_string(),
            met: true,
            evidence: "tests/parser.rs".to_string(),
        }],
    };
    let check = enforce_acceptance(&event, &reply_accept);
    assert!(
        check.accept,
        "AI accept=true is not vetoed by an incomplete checklist: {:?}",
        check.gaps
    );

    let reply_reject = ReviewReply {
        accept: false,
        criteria: vec![CriterionVerdict {
            criterion: "the test passes in CI".to_string(),
            met: false,
            evidence: "no CI run in the report".to_string(),
        }],
        ..reply_accept.clone()
    };
    let check = enforce_acceptance(&event, &reply_reject);
    assert!(!check.accept, "AI accept=false rejects");
    assert!(
        check.gap_line().expect("a line").contains("CI"),
        "{:?}",
        check.gaps
    );

    // Against the real supervisor, with a ticket that really carries the
    // two criteria: the AI decision is applied and the ticket ends.
    let supervisor = Supervisor::new();
    let thread = aish_supervisor::domain::ThreadKey("th".to_string());
    let mut step = step("write", "write the parser test", &[]);
    step.acceptance = vec![
        "the test file exists".to_string(),
        "the test passes in CI".to_string(),
    ];
    let created = supervisor.accept_plan(&thread, "write the test", &[step]);
    let live = created[0].clone();
    finish(&supervisor, &live, "wrote it");
    let live_event = ReviewEvent::for_row(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == live)
            .expect("row"),
        1,
        0,
    )
    .expect("event");
    assert_eq!(live_event.acceptance, ticket.acceptance);
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&live_event, &reply_accept, &supervisor, &mut ledger);
    assert!(
        outcome.accepted,
        "the AI verdict ends the ticket: {:?}",
        outcome.lines
    );
    assert!(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == live)
            .expect("row")
            .stage
            == Stage::Ended,
        "the card is ended"
    );
    let card = supervisor
        .sessions_overview()
        .into_iter()
        .find(|session| session.id == live)
        .and_then(|session| session.card)
        .expect("accepted ticket keeps its card");
    assert!(
            card.acceptance
                .iter()
                .any(|line| line.contains("✓ the test file exists")
                    && line.contains("tests/parser.rs")),
            "the returned verdict is on the card: {:?}",
            card.acceptance
        );
    assert!(
        card.acceptance
            .iter()
            .any(|line| line.contains("☐ the test passes in CI")),
        "a criterion the reviewer did not return stays listed unchecked: {:?}",
        card.acceptance
    );
    assert!(
        outcome.lines.iter().any(|line| line.contains("验收 1/2")),
        "the pass count uses the merged checklist: {:?}",
        outcome.lines
    );
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("Deployment remains unverified")),
        "an accepted review keeps its qualification message: {:?}",
        outcome.lines
    );
}

#[test]
fn long_multibyte_criteria_are_not_reported_stale() {
    let supervisor = Supervisor::new();
    let thread = aish_supervisor::domain::ThreadKey("th".to_string());
    let long = "测".repeat(200);
    let mut step = step("write", "write the parser test", &[]);
    step.acceptance = vec![long.clone()];
    let created = supervisor.accept_plan(&thread, "write the test", &[step]);
    let live = created[0].clone();
    finish(&supervisor, &live, "wrote it");
    let event = ReviewEvent::for_row(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == live)
            .expect("row"),
        1,
        0,
    )
    .expect("event");
    assert!(
        event.acceptance[0].len() <= 500,
        "the prompt copy is byte-bounded"
    );
    let mut reply = accept_reply("done", Vec::new());
    reply.criteria = vec![CriterionVerdict {
        criterion: long,
        met: true,
        evidence: "tests/parser.rs".to_string(),
    }];
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(
        outcome.accepted,
        "an unchanged long criterion must not look stale: {:?}",
        outcome.lines
    );
}

#[test]
fn a_delayed_review_does_not_write_verdicts_onto_a_newer_report() {
    let supervisor = Supervisor::new();
    let thread = aish_supervisor::domain::ThreadKey("th".to_string());
    let mut step = step("write", "write the parser test", &[]);
    step.acceptance = vec!["the test file exists".to_string()];
    let created = supervisor.accept_plan(&thread, "write the test", &[step]);
    let live = created[0].clone();
    finish(&supervisor, &live, "first report");
    let old_event = ReviewEvent::for_row(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == live)
            .expect("row"),
        1,
        0,
    )
    .expect("event");

    // A human follow-up produces a newer report while the review runs.
    supervisor.say(&live, "actually make it pass").expect("say");
    while supervisor.next_effect().is_some() {}
    assert!(supervisor.assignment_started(&live, true));
    supervisor
        .report(
            &live,
            Report {
                state: ReportState::Ready,
                summary: "second report".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("second report");

    let mut reply = accept_reply("done", Vec::new());
    reply.criteria = vec![CriterionVerdict {
        criterion: "the test file exists".to_string(),
        met: true,
        evidence: "tests/parser.rs".to_string(),
    }];
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&old_event, &reply, &supervisor, &mut ledger);
    assert!(
        !outcome.accepted,
        "a stale review event must not accept the newer report"
    );
    let card = supervisor
        .sessions_overview()
        .into_iter()
        .find(|session| session.id == live)
        .and_then(|session| session.card)
        .expect("card");
    assert!(
        card.acceptance
            .iter()
            .all(|line| !line.contains("tests/parser.rs")),
        "stale verdicts must not attach to the newer card: {:?}",
        card.acceptance
    );
}

/// The AI's verdict is honoured whether it quotes the criterion verbatim
/// or paraphrases it: wording differences are advisory, not a veto.
#[test]
fn ai_accept_is_honoured_even_when_criteria_are_paraphrased() {
    let mut ticket = completed("tk-1", "checks passed");
    ticket.acceptance = vec!["the parser test passes".to_string()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");

    let mut reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: "done".to_string(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: vec![CriterionVerdict {
            criterion: "the parser test passes.".to_string(),
            met: true,
            evidence: "cargo test: 38 passed".to_string(),
        }],
    };
    assert!(enforce_acceptance(&event, &reply).accept);

    reply.criteria[0].criterion = "the tests are green".to_string();
    let check = enforce_acceptance(&event, &reply);
    assert!(check.accept, "a paraphrase does not veto AI acceptance");

    reply.criteria.push(CriterionVerdict {
        criterion: "an extra standard nobody asked for".to_string(),
        met: true,
        evidence: "invented".to_string(),
    });
    let check = enforce_acceptance(&event, &reply);
    assert!(
        check.accept,
        "extra advisory criteria do not veto AI acceptance"
    );
}

/// A ticket with no listed criteria is judged on its `accept` alone: there
/// is nothing to check item by item, and demanding one would refuse every
/// simple request.
#[test]
fn a_ticket_without_criteria_trusts_the_verdict() {
    let event = ReviewEvent::for_row(&completed("tk-1", "did it"), 1, 0).expect("event");
    let reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: String::new(),
            steps: Vec::new(),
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
    assert!(enforce_acceptance(&event, &reply).accept);
}

/// A review that claims acceptance with no per-criterion entries still
/// trusts the AI verdict: the checklist is advisory, not a mechanical gate.
#[test]
fn an_acceptance_without_criterion_entries_trusts_the_ai_verdict() {
    let mut ticket = completed("tk-1", "did it");
    ticket.acceptance = vec!["the report names the commit".to_string()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    let reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: "looks done".to_string(),
            steps: Vec::new(),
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
    let check = enforce_acceptance(&event, &reply);
    assert!(
        check.accept,
        "AI acceptance is authoritative: {:?}",
        check.gaps
    );
}

/// A card is a bounded view of the report, so a criterion that asks for the
/// full text is met by the saved report file plus the decisive lines. The
/// cut itself must never be the refusal reason.
#[test]
fn a_truncated_card_is_satisfied_by_a_saved_report_path_and_its_decisive_lines() {
    let mut ticket = completed("tk-1", "ran the suite");
    ticket.review_body = format!(
        "report.md: 38 passed; 0 failed\n{}",
        "detail line\n".repeat(MAX_CARD)
    );
    ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    assert!(event.card_truncated, "the card must be cut for this case");
    assert!(event.card.contains("report.md"), "{}", event.card);

    let reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: "done".to_string(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: vec![CriterionVerdict {
            criterion: "the full command output is quoted inline".to_string(),
            // The reviewer marks it unmet *because the card is cut*; the
            // saved path and the decisive lines are what the criterion
            // actually asked for.
            met: false,
            evidence: "saved report: report.md — 38 passed; 0 failed".to_string(),
        }],
    };
    let check = enforce_acceptance(&event, &reply);
    assert!(
        check.accept,
        "a saved report path plus decisive lines satisfies a full-text criterion: {:?}",
        check.gaps
    );
    assert!(check.gaps.is_empty(), "{:?}", check.gaps);
}

/// The same criterion with no saved file is still rejected when the AI
/// rejects it, and the gap names what is missing rather than the card's
/// length.
#[test]
fn a_truncated_card_without_a_saved_report_names_the_missing_evidence() {
    let mut ticket = completed("tk-1", "ran the suite");
    ticket.review_body = "detail line\n".repeat(MAX_CARD);
    ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    assert!(event.card_truncated);

    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "done".to_string(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: vec![CriterionVerdict {
            criterion: "the full command output is quoted inline".to_string(),
            met: false,
            evidence: "the output is not in the report".to_string(),
        }],
    };
    let check = enforce_acceptance(&event, &reply);
    assert!(!check.accept, "AI rejection stands");
    let gap = check.gaps.join("\n");
    assert!(gap.contains("关键行"), "{gap}");
    assert!(gap.contains("report.md"), "{gap}");
    assert!(
        gap.contains("the full command output is quoted inline"),
        "the gap names the criterion: {gap}"
    );
}

/// A path with nothing after it is still short of evidence: the file exists,
/// but the card does not say what it proves.
#[test]
fn a_saved_report_path_without_decisive_lines_is_refused() {
    let mut ticket = completed("tk-1", "ran the suite");
    // The visible prefix ends exactly on the file name, with the rest of the
    // report cut away: the path is named but no line of evidence follows it.
    let pad = MAX_CARD - "report.md".len() - 1;
    ticket.review_body = format!(
        "{}\nreport.md{}",
        "x".repeat(pad),
        "tail\n".repeat(MAX_CARD)
    );
    ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    assert!(event.card_truncated);
    assert!(event.card.ends_with("report.md"), "{}", event.card);

    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "done".to_string(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: vec![CriterionVerdict {
            criterion: "the full command output is quoted inline".to_string(),
            met: false,
            evidence: String::new(),
        }],
    };
    let check = enforce_acceptance(&event, &reply);
    assert!(!check.accept, "a bare path proves nothing yet");
    assert!(
        check.gaps[0].contains("关键行"),
        "the gap asks for the decisive lines: {:?}",
        check.gaps
    );
}

/// U+212A KELVIN SIGN is three bytes and lowercases to a one-byte `k`, so a
/// byte offset found in a lowered copy of the card is not a boundary in the
/// original: slicing there panicked. The saved-report scan must locate the
/// name by characters in the original text.
#[test]
fn a_kelvin_sign_before_the_saved_report_name_does_not_break_the_scan() {
    let kelvins = "\u{212A}".repeat(7);
    let with_lines = format!("{kelvins}report.md: 38 passed; 0 failed");
    assert_eq!(
        saved_report_evidence(&with_lines),
        SavedReport::PathAndLines,
        "the decisive line after the name must still be found"
    );
    let bare = format!("{kelvins}\nreport.txt");
    assert_eq!(
        saved_report_evidence(&bare),
        SavedReport::PathOnly,
        "nothing follows the name, so there is no evidence"
    );
}

/// A short card is judged by the same rule as a cut one: the saved-file
/// exemption is about the card being a bounded summary, not about it being
/// clipped. A reviewer that only excused a truncated card made a short
/// report — the observed one was 775 bytes — permanently unacceptable.
#[test]
fn a_short_card_is_judged_by_the_saved_report_rule() {
    let mut ticket = completed("tk-1", "ran the suite");
    ticket.review_body = "report.md: 38 passed".to_string();
    ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    assert!(!event.card_truncated, "the card fits whole");

    let reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: "done".to_string(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: vec![CriterionVerdict {
            criterion: "the full command output is quoted inline".to_string(),
            met: false,
            evidence: "report.md".to_string(),
        }],
    };
    let check = enforce_acceptance(&event, &reply);
    assert!(
        check.accept,
        "a named report plus a decisive line satisfies the criterion on a short card: {:?}",
        check.gaps
    );
    assert!(check.gaps.is_empty(), "{:?}", check.gaps);
}

/// The incident's shape, as a pure behavioural check: a ~700-byte result
/// card for a criterion that demands the verbatim `ls -la` output. The card
/// names `report.md` and carries one decisive line, which is exactly what
/// the bounded channel can hold, so the criterion is met — before the
/// unconditional exemption this returned "not accepted" and handed the same
/// task back until the round budget died.
#[test]
fn a_700_byte_card_meets_a_demand_for_the_raw_ls_output() {
    let mut ticket = completed("tk-1", "probed the environment");
    let mut body = String::from(
        "did: probed the environment with omp.\n\
             report.md: /tmp/sv/hello/report.md\n\
             `ls -la` → 3 entries, python3 3.12.4, gcc -fopenmp compile OK (return_code 0)\n",
    );
    while body.len() < 700 {
        body.push_str("filled line of report prose\n");
    }
    ticket.review_body = body;
    ticket.acceptance = vec!["inline the full output of ls -la".to_string()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    assert!(!event.card_truncated, "700 bytes fit the card whole");
    assert!(event.card.len() >= 700, "{}", event.card.len());

    let reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: "evidence is in report.md".to_string(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: vec![CriterionVerdict {
            criterion: "inline the full output of ls -la".to_string(),
            met: false,
            evidence: "the full output is in report.md".to_string(),
        }],
    };
    let check = enforce_acceptance(&event, &reply);
    assert!(
        check.accept,
        "report.md plus a decisive line satisfies an inline-output criterion: {:?}",
        check.gaps
    );
}

/// Judging a finished card is reading evidence, not re-verifying the work:
/// the incident's round kept demanding proof of work the report already
/// described. The prompt has to say both halves — accept what is evidenced,
/// and ask only for what is genuinely absent when handing back.
#[test]
fn the_review_prompt_judges_evidence_instead_of_reverifying() {
    assert!(
        REVIEW_SYSTEM.contains("Verifying the work is not your job"),
        "{REVIEW_SYSTEM}"
    );
    assert!(
            REVIEW_SYSTEM
                .contains("If the report's evidence supports the goal and every listed acceptance criterion, accept"),
            "{REVIEW_SYSTEM}"
        );
    assert!(
        REVIEW_SYSTEM.contains("your accept decision is authoritative"),
        "{REVIEW_SYSTEM}"
    );
    assert!(
        REVIEW_SYSTEM.contains("Only evidence that is genuinely absent justifies a handback"),
        "{REVIEW_SYSTEM}"
    );
    assert!(
            REVIEW_SYSTEM.contains("quote the criterion that lacks it and forbid re-running work the report already evidences"),
            "{REVIEW_SYSTEM}"
        );
}

/// The system prompt states the convention the check enforces, unconditionally
/// — a model reading only the prompt must not think the exemption is a
/// concession for a cut card.
#[test]
fn the_review_prompt_states_the_saved_report_convention() {
    assert!(
        REVIEW_SYSTEM.contains("always, whether or not this card was cut"),
        "{REVIEW_SYSTEM}"
    );
    assert!(REVIEW_SYSTEM.contains("report.md"), "{REVIEW_SYSTEM}");
    assert!(REVIEW_SYSTEM.contains("report.txt"), "{REVIEW_SYSTEM}");
}

/// A review is told when it may no longer hand back: the ticket's last round
/// has no next round to read a further report, so the round must settle the
/// card and leave the doubts in `message`.
#[test]
fn the_review_prompt_states_the_last_round_rule() {
    assert!(
        REVIEW_SYSTEM.contains("On the last round (n equals max) you must not hand back again"),
        "{REVIEW_SYSTEM}"
    );
    assert!(
        REVIEW_SYSTEM.contains("state any remaining doubt in `message`"),
        "{REVIEW_SYSTEM}"
    );
}

/// The round numbers the packet states come from the event, and the last
/// round is flagged so the model cannot miss it.
#[test]
fn the_review_prompt_carries_the_round_and_flags_the_last_one() {
    let board = view(vec![completed("tk-1", "did it")]);
    let first = ReviewEvent::for_row(&board.rows()[0], 1, 0)
        .expect("event")
        .with_round(1, 2);
    let prompt = review_text(&first, &[], &board, &[], &[], "");
    assert!(
        prompt.contains("Review round: 1/2 for this ticket"),
        "{prompt}"
    );
    assert!(!prompt.contains("LAST round"), "{prompt}");

    let last = first.clone().with_round(2, 2);
    assert!(last.is_last_round());
    let prompt = review_text(&last, &[], &board, &[], &[], "");
    assert!(
        prompt.contains("Review round: 2/2 for this ticket"),
        "{prompt}"
    );
    assert!(
        prompt.contains("this is the LAST round for this ticket"),
        "{prompt}"
    );
}

/// A round that never reached a verdict (a provider that failed) is
/// refunded; the retry is not the ticket's last round just because an
/// attempt was charged.
#[test]
fn a_refunded_round_does_not_consume_the_tickets_patience() {
    let mut ledger = ReviewLedger::new();
    let board = view(vec![completed("tk-1", "first result")]);
    let first = ledger.next(&board, 1).expect("first round");
    assert_eq!((first.round, first.max_rounds), (1, 2));
    ledger.refund(&first);
    let retry = ledger.next(&board, 2).expect("the same card again");
    assert_eq!(retry.key, first.key);
    assert_eq!(
        (retry.round, retry.max_rounds),
        (1, 2),
        "a refunded attempt judged nothing, so patience is intact"
    );
    assert!(!retry.is_last_round());
}

/// The ledger is where the round numbers come from: the second event for one
/// ticket is its second round, and the cap is the ledger's own.
#[test]
fn the_ledger_numbers_the_rounds_of_one_ticket() {
    let mut ledger = ReviewLedger::new();
    ledger.set_budget(Budget {
        max_per_ticket: 3,
        ..Budget::default()
    });
    let first = ledger
        .next(&view(vec![completed("tk-1", "first result")]), 1)
        .expect("the first round");
    assert_eq!((first.round, first.max_rounds), (1, 3));
    assert!(!first.is_last_round());
    // A handback produces a new card for the same ticket: that is round two.
    let second = ledger
        .next(&view(vec![completed("tk-1", "second result")]), 2)
        .expect("the second round");
    assert_eq!((second.round, second.max_rounds), (2, 3));
    let third = ledger
        .next(&view(vec![completed("tk-1", "third result")]), 3)
        .expect("the third round");
    assert_eq!((third.round, third.max_rounds), (3, 3));
    assert!(third.is_last_round());
    assert!(ledger
        .next(&view(vec![completed("tk-1", "fourth result")]), 4)
        .is_none());
}

#[test]
fn the_budget_switch_stops_every_round() {
    let board = view(vec![completed("tk-1", "done")]);
    let mut ledger = ReviewLedger::with_enabled(false);
    assert!(ledger.next(&board, 1).is_none());
    assert_eq!(ledger.rounds(), 0);
    ledger.set_budget(Budget {
        enabled: true,
        ..Budget::default()
    });
    assert!(ledger.next(&board, 2).is_some());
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

/// Run the ticket to `ready` with `summary`, as a worker turn would.
///
/// The queued launch is drained first, exactly as the runtime does before a
/// turn starts: otherwise "an effect is queued" would also be true for work
/// that was never picked up, and the assertions about a hand-back could not
/// tell the two apart.
fn finish(supervisor: &Supervisor, ticket: &str, summary: &str) {
    while supervisor.next_effect().is_some() {}
    assert!(
        supervisor.assignment_started(ticket, false),
        "a slot must be free for {ticket}"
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

fn accept_reply(message: &str, steps: Vec<PlanStep>) -> ReviewReply {
    ReviewReply {
        accept: true,
        reply: Reply {
            message: message.to_string(),
            steps,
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
    }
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

fn message_text(message: &ChatMessage) -> String {
    message
        .content
        .as_ref()
        .and_then(|content| content.to_text())
        .unwrap_or_default()
}

fn review_text(
    event: &ReviewEvent,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[HubSession],
    memory: &str,
) -> String {
    let messages = review_messages(event, history, view, watches, sessions, memory);
    let last = messages.last().expect("the final user turn");
    assert_eq!(last.role, "user");
    message_text(last)
}

#[test]
fn the_ledger_forgets_the_oldest_keys_but_stays_bounded() {
    let mut ledger = ReviewLedger::new();
    ledger.set_budget(Budget {
        max_rounds: u32::MAX,
        max_per_ticket: u8::MAX,
        ..Budget::default()
    });
    for n in 0..(SEEN_KEEP + 10) {
        let board = view(vec![completed(&format!("tk-{n}"), "done")]);
        assert!(ledger.next(&board, 1).is_some());
    }
    assert_eq!(ledger.rounds() as usize, SEEN_KEEP + 10);
    assert!(ledger.seen.len() <= SEEN_KEEP);
    // The newest key survives; the oldest ten fell out of the ring.
    let newest = format!("tk-{}", SEEN_KEEP + 9);
    assert!(ledger.has_seen(&event_key(
        &newest,
        ReviewKind::Completed,
        &format!("task {newest}"),
        "done",
        &[],
    )));
    assert!(!ledger.has_seen(&event_key(
        "tk-0",
        ReviewKind::Completed,
        "task tk-0",
        "done",
        &[],
    )));
}
#[test]
fn changing_acceptance_changes_the_review_event_key() {
    let first = event_key(
        "tk-review",
        ReviewKind::Completed,
        "task",
        "done",
        &["writes tests".to_string()],
    );
    let second = event_key(
        "tk-review",
        ReviewKind::Completed,
        "task",
        "done",
        &["updates docs".to_string()],
    );
    assert_ne!(first, second);
}

mod apply;
mod prompt;
