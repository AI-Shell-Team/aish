use super::*;

#[test]
fn an_accepted_review_ends_the_ticket_and_releases_its_dependents() {
    let supervisor = Supervisor::new();
    // Two different threads: a second request on the same thread is a
    // follow-up on the same ticket, which is not what a dependency needs.
    supervisor.receive(&trigger("h1", "first", "th-1"));
    supervisor.receive(&trigger("h2", "second", "th-2"));
    let rows = supervisor.view().rows().to_vec();
    let (first, second) = (rows[0].id.clone(), rows[1].id.clone());
    supervisor.set_prereqs(&second, vec![first.clone()]);
    finish(&supervisor, &first, "did the first thing");

    let event = ReviewEvent::for_row(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == first)
            .expect("first is a row"),
        1,
        0,
    )
    .expect("it reported ready");
    assert_eq!(event.kind, ReviewKind::Completed);
    let mut ledger = ReviewLedger::new();
    let outcome = apply(
        &event,
        &accept_reply("done", Vec::new()),
        &supervisor,
        &mut ledger,
    );

    assert!(outcome.accepted, "lines: {:?}", outcome.lines);
    assert!(outcome.created.is_empty());
    let view = supervisor.view();
    assert!(
        view.rows()
            .iter()
            .find(|row| row.id == first)
            .expect("row")
            .stage
            == Stage::Ended,
        "an accepted ticket is over"
    );
    assert!(
        !view
            .rows()
            .iter()
            .find(|row| row.id == second)
            .expect("row")
            .waiting_on
            .contains(&first),
        "the dependent is released: {:?}",
        view.rows()
    );
}

#[test]
fn an_accepted_review_summarizes_criteria_without_a_notice_per_item() {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        acceptance: vec!["the parser test passes".to_string()],
        ..trigger("h1", "fix parser", "th-evidence")
    });
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(
        &supervisor,
        &ticket,
        "parser tests pass: 38 passed / 0 failed",
    );
    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("event");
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
        criteria: vec![
            CriterionVerdict {
                criterion: "the parser test passes".to_string(),
                met: true,
                evidence: "cargo test: 38 passed / 0 failed".to_string(),
            },
            CriterionVerdict {
                criterion: "the linter is clean".to_string(),
                met: true,
                evidence: "cargo clippy exit 0".to_string(),
            },
        ],
    };
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(outcome.accepted, "lines: {:?}", outcome.lines);
    assert!(
        outcome.lines.iter().any(|line| line == "· 验收 2/2 项通过"),
        "accepted review should summarize criteria once: {:?}",
        outcome.lines
    );
    assert!(
        !outcome
            .lines
            .iter()
            .any(|line| line.contains("cargo test: 38 passed")),
        "per-criterion evidence stays out of CHAT: {:?}",
        outcome.lines
    );
    assert_eq!(outcome.criteria, reply.criteria);
    let card = supervisor
        .sessions_overview()
        .into_iter()
        .find(|session| session.id == ticket)
        .and_then(|session| session.card)
        .expect("accepted ticket keeps its result card");
    assert!(
        card.acceptance
            .iter()
            .any(|line| line.contains("✓ the parser test passes")
                && line.contains("cargo test: 38 passed / 0 failed")),
        "card keeps criterion, met mark and evidence: {:?}",
        card.acceptance
    );
    assert!(
        card.acceptance
            .iter()
            .any(|line| line.contains("✓ the linter is clean")
                && line.contains("cargo clippy exit 0")),
        "every criterion verdict is retained: {:?}",
        card.acceptance
    );
}

#[test]
fn an_accepted_review_keeps_unmet_criterion_evidence_on_the_card() {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        acceptance: vec![
            "the parser test passes".to_string(),
            "the linter is clean".to_string(),
        ],
        ..trigger("h1", "fix parser", "th-evidence")
    });
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(
        &supervisor,
        &ticket,
        "parser tests pass: 38 passed / 0 failed",
    );
    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("event");
    let reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: "accepted".to_string(),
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
        criteria: vec![
            CriterionVerdict {
                criterion: "the parser test passes".to_string(),
                met: true,
                evidence: "cargo test: 38 passed / 0 failed".to_string(),
            },
            CriterionVerdict {
                criterion: "the linter is clean".to_string(),
                met: false,
                evidence: "no clippy run in the report".to_string(),
            },
        ],
    };
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(outcome.accepted, "lines: {:?}", outcome.lines);
    let card = supervisor
        .sessions_overview()
        .into_iter()
        .find(|session| session.id == ticket)
        .and_then(|session| session.card)
        .expect("accepted ticket keeps its result card");
    assert!(
        card.acceptance
            .iter()
            .any(|line| line.contains("✗ the linter is clean")
                && line.contains("no clippy run in the report")),
        "an unmet criterion keeps its mark and evidence too: {:?}",
        card.acceptance
    );
}

#[test]
fn a_rejected_review_returns_the_session_and_keeps_the_ticket_open() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "write the test", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "wrote a helper instead of the test");

    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "the ask was a test, not a helper".to_string(),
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
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(!outcome.accepted);
    assert!(outcome.returned, "lines: {:?}", outcome.lines);
    let row = supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.id == ticket)
        .expect("row")
        .clone();
    assert_ne!(row.stage, Stage::Ended);
    // `say` delivered the instruction: the effect is queued and the input
    // is there, which is what "back to a worker" means.
    assert!(
        supervisor.next_effect().is_some(),
        "a delivery must be queued for the hand-back"
    );
    assert!(outcome.lines.iter().any(|line| line.starts_with('↶')));
}

#[test]
fn a_follow_up_plan_keeps_its_dependencies_and_records_its_generation() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "rotate the token", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "rotated staging only");

    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
    let steps = vec![
        step("backup", "copy the token file", &[]),
        step("rotate", "rotate the token", &["backup"]),
    ];
    let mut ledger = ReviewLedger::new();
    let outcome = apply(
        &event,
        &accept_reply("staging done, prod left", steps),
        &supervisor,
        &mut ledger,
    );

    assert!(outcome.accepted);
    assert_eq!(outcome.created.len(), 2, "both steps are new tickets");
    let view = supervisor.view();
    let rotate = view
        .rows()
        .iter()
        .find(|row| row.title == "step rotate" || row.id == outcome.created[1])
        .expect("the dependent step exists");
    assert_eq!(
        rotate.waiting_on,
        vec![outcome.created[0].clone()],
        "the edge survived"
    );
    // Generation: the new tickets are one hop from the reviewed one.
    assert_eq!(ledger.generation_of(&outcome.created[0]), 1);
    assert_eq!(ledger.generation_of(&outcome.created[1]), 1);
}

#[test]
fn replaying_one_review_creates_no_second_ticket() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "rotate the token", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "rotated staging");

    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
    let steps = vec![step("verify", "check the health endpoint", &[])];
    let reply = accept_reply("now verify", steps.clone());
    let mut ledger = ReviewLedger::new();
    let first = apply(&event, &reply, &supervisor, &mut ledger);
    assert_eq!(first.created.len(), 1);

    // The same review again — a replayed round, a restarted panel: the ids
    // are content-addressed, so nothing new appears.
    let second = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(second.created.is_empty(), "replayed plan creates nothing");
    assert!(second.lines.iter().any(|line| line.contains("已在板上")));
    assert_eq!(supervisor.view().rows().len(), 2, "ticket + one follow-up");
}

#[test]
fn a_finished_ticket_is_reviewed_once_per_card_across_ticks() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "do the thing", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "did the thing");

    let mut ledger = ReviewLedger::new();
    let first = ledger.next(&supervisor.view(), 10).expect("a round is due");
    assert_eq!(first.ticket, ticket);
    // The panel ticks at 2 Hz; every later tick sees the same card.
    for at in 11..20 {
        assert!(
            ledger.next(&supervisor.view(), at).is_none(),
            "tick {at} must not start a second round"
        );
    }
    assert_eq!(ledger.rounds(), 1);
}

#[test]
fn a_second_report_on_the_same_ticket_earns_its_own_round_within_the_cap() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "do the thing", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "did the thing");
    let mut ledger = ReviewLedger::new();
    let first = ledger.next(&supervisor.view(), 1).expect("first card");
    assert_eq!(first.kind, ReviewKind::Completed);

    // Rejected and handed back; the worker reports again with new words.
    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "not enough".to_string(),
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
    apply(&first, &reply, &supervisor, &mut ledger);
    let _ = supervisor.next_effect();
    finish(&supervisor, &ticket, "did the thing and the test");

    let second = ledger
        .next(&supervisor.view(), 2)
        .expect("a new card is a new round");
    assert_eq!(second.ticket, ticket);
    assert_ne!(second.key, first.key);
    // The cap holds: a third card on this ticket is a person's problem.
    assert_eq!(ledger.ticket_rounds(&ticket), 2);
    // The second card is the ticket's LAST round: a further report would
    // have no round left to judge it, so the round neither hands back nor
    // pretends to accept — it reports the unevidenced work in CHAT, where
    // the person can act on a ticket with no rounds left.
    assert!(second.is_last_round());
    let settled = apply(&second, &reply, &supervisor, &mut ledger);
    assert!(
        !settled.accepted,
        "no criteria were evidenced: {:?}",
        settled.lines
    );
    assert!(!settled.returned, "lines: {:?}", settled.lines);
    assert!(
        settled.lines.iter().any(|line| line.contains("最后一轮")),
        "the person is told the rounds are gone: {:?}",
        settled.lines
    );
    assert_ne!(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == ticket)
            .expect("row")
            .stage,
        Stage::Ended,
        "un-accepted work is not ended on a last-round doubt"
    );
    assert!(
        ledger.next(&supervisor.view(), 3).is_none(),
        "per-ticket cap stops a further review"
    );
}

/// A last round with an AI rejection leaves the card for the person: the
/// AI verdict is authoritative, and there is no further round in which to
/// change the answer.
#[test]
fn a_last_round_does_not_override_ai_rejection() {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        acceptance: vec!["the token file is rewritten".to_string()],
        ..trigger("h1", "rotate the token", "th")
    });
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(
        &supervisor,
        &ticket,
        "src/deploy.yaml now carries the new token",
    );

    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "I am not fully sure".to_string(),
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
            criterion: "the token file is rewritten".to_string(),
            met: true,
            evidence: "src/deploy.yaml now carries the new token".to_string(),
        }],
    };
    let mut ledger = ReviewLedger::new();
    let live = ledger.next(&supervisor.view(), 1).expect("first round");
    assert!(!live.is_last_round());
    assert_eq!(
        live.acceptance,
        vec!["the token file is rewritten".to_string()]
    );
    let outcome = apply(&live, &reply, &supervisor, &mut ledger);
    assert!(!outcome.accepted, "{:?}", outcome.lines);
    assert!(outcome.returned, "lines: {:?}", outcome.lines);
    let _ = supervisor.next_effect();

    // The worker reports again — a new card, since the content-addressed
    // key covers the report text — with the same evidence; the ticket's
    // last round leaves the doubt to the person instead of handing it back.
    finish(
        &supervisor,
        &ticket,
        "confirmation: src/deploy.yaml now carries the new token",
    );
    let last = ledger.next(&supervisor.view(), 2).expect("last round");
    assert!(last.is_last_round());
    let settled = apply(&last, &reply, &supervisor, &mut ledger);
    assert!(
        !settled.accepted,
        "AI rejection is not overridden: {:?}",
        settled.lines
    );
    assert!(
        !settled.returned,
        "no handback on the last round: {:?}",
        settled.lines
    );
    assert!(
        settled.lines.iter().any(|line| line.contains("最后一轮")),
        "the person is told the rounds are gone: {:?}",
        settled.lines
    );
}

/// A criterion that stays unevidenced is handed back while rounds remain,
/// and settled with its gaps named in CHAT on the ticket's last round: a
/// handback there would ask for a report nobody would read.
#[test]
fn a_last_round_names_the_gaps_in_chat_instead_of_handing_back() {
    let supervisor = Supervisor::new();
    supervisor.receive(&Trigger {
        acceptance: vec!["the report states the return code".to_string()],
        ..trigger("h1", "probe the toolchain", "th")
    });
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(
        &supervisor,
        &ticket,
        "probed the toolchain and saved the log",
    );

    let mut ledger = ReviewLedger::new();
    let first = ledger.next(&supervisor.view(), 1).expect("first round");
    assert!(!first.is_last_round(), "two rounds per ticket by default");
    assert_eq!(
        first.acceptance,
        vec!["the report states the return code".to_string()],
        "the ticket's own criterion reaches the round"
    );
    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "no return code in the report".to_string(),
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
            criterion: "the report states the return code".to_string(),
            met: false,
            evidence: "the report names the log but no return code".to_string(),
        }],
    };
    // While a round remains, the same verdict still reaches the worker.
    let first_outcome = apply(&first, &reply, &supervisor, &mut ledger);
    assert!(first_outcome.returned, "lines: {:?}", first_outcome.lines);
    let _ = supervisor.next_effect();

    // The worker reports again without the missing evidence.
    finish(&supervisor, &ticket, "probed the toolchain again");
    let last = ledger.next(&supervisor.view(), 2).expect("last round");
    assert!(last.is_last_round());
    let outcome = apply(&last, &reply, &supervisor, &mut ledger);
    assert!(!outcome.returned, "lines: {:?}", outcome.lines);
    assert!(
        outcome.lines.iter().any(|line| line.contains("最后一轮")),
        "the person is told why it settled: {:?}",
        outcome.lines
    );
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("return code")),
        "and which criterion stayed unevidenced: {:?}",
        outcome.lines
    );
}

#[test]
fn a_blocked_ticket_is_never_accepted_by_a_review() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "deploy it", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    assert!(supervisor.assignment_started(&ticket, false));
    supervisor
        .report(
            &ticket,
            Report {
                state: ReportState::Failed,
                summary: "no credentials".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("failed report accepted");

    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("exception");
    assert_eq!(event.kind, ReviewKind::Exception);
    let mut ledger = ReviewLedger::new();
    // Even a reply that says `accept` cannot finish stuck work: an exception
    // is a person's to close, and `accept` on it would be refused anyway.
    let outcome = apply(
        &event,
        &accept_reply("looks fine", Vec::new()),
        &supervisor,
        &mut ledger,
    );
    assert!(!outcome.accepted);
    assert!(
        supervisor
            .view()
            .rows()
            .iter()
            .all(|row| row.stage != Stage::Ended),
        "nothing ended"
    );
}

/// Settling is for finished work whose criteria are all evidenced. Stuck
/// work on its last round is not accepted: ending a failure would hide it,
/// so the doubt goes to CHAT like any other last-round uncertainty.
#[test]
fn a_last_round_does_not_accept_stuck_work() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "deploy it", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    assert!(supervisor.assignment_started(&ticket, false));
    supervisor
        .report(
            &ticket,
            Report {
                state: ReportState::Failed,
                summary: "no credentials".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("failed report accepted");

    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0)
        .expect("exception")
        .with_round(2, 2);
    assert!(event.is_last_round());
    let mut ledger = ReviewLedger::new();
    let outcome = apply(
        &event,
        &accept_reply("looks fine", Vec::new()),
        &supervisor,
        &mut ledger,
    );
    assert!(!outcome.accepted, "lines: {:?}", outcome.lines);
    assert!(!outcome.returned, "lines: {:?}", outcome.lines);
    assert!(
        outcome.lines.iter().any(|line| line.contains("最后一轮")),
        "the person is told the rounds are gone: {:?}",
        outcome.lines
    );
    assert!(
        supervisor
            .view()
            .rows()
            .iter()
            .all(|row| row.stage != Stage::Ended),
        "nothing ended"
    );
}

/// A ticket with no listed criteria is judged on the model's goal reading
/// alone, so a last round cannot settle it: the person is the only other one
/// who knows what the goal meant.
#[test]
fn a_last_round_does_not_settle_a_ticket_without_criteria() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "do the thing", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "did something");
    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0)
        .expect("ready")
        .with_round(2, 2);
    assert!(event.acceptance.is_empty());
    let mut ledger = ReviewLedger::new();
    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "this is not what was asked".to_string(),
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
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(!outcome.accepted, "lines: {:?}", outcome.lines);
    assert!(!outcome.returned, "lines: {:?}", outcome.lines);
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("not what was asked")),
        "the doubt survives in CHAT: {:?}",
        outcome.lines
    );
}

#[test]
fn the_ledger_bounds_a_chain_that_keeps_creating_work() {
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "root task", "th"));
    let root = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &root, "root done");

    let mut ledger = ReviewLedger::new();
    ledger.set_budget(Budget {
        max_rounds: u32::MAX,
        max_per_ticket: u8::MAX,
        max_generation: 1,
        ..Budget::default()
    });
    // Generation 0 reviews and adds one step.
    let event = ledger.next(&supervisor.view(), 1).expect("root is due");
    assert_eq!(event.generation, 0);
    let created = apply(
        &event,
        &accept_reply("one more", vec![step("a", "do a", &[])]),
        &supervisor,
        &mut ledger,
    )
    .created;
    assert_eq!(created.len(), 1);

    // Generation 1 is reviewed and adds another: generation 2.
    let child = created[0].clone();
    finish(&supervisor, &child, "a done");
    let event = ledger.next(&supervisor.view(), 2).expect("child is due");
    assert_eq!(event.generation, 1);
    let created = apply(
        &event,
        &accept_reply("and more", vec![step("b", "do b", &[])]),
        &supervisor,
        &mut ledger,
    )
    .created;
    assert_eq!(created.len(), 1);

    // Generation 2 is past `max_generation`, so it waits for a person: the
    // chain has a fixed depth instead of inventing work forever.
    let grandchild = created[0].clone();
    finish(&supervisor, &grandchild, "b done");
    assert!(
        ledger.next(&supervisor.view(), 3).is_none(),
        "generation 2 is over the cap"
    );
    assert_eq!(ledger.generation_of(&grandchild), 2);
}

#[test]
fn the_mandate_of_a_follow_up_is_the_reviewed_goal() {
    // A step created by a review belongs to the same request: its mandate
    // scope is the reviewed ticket's goal, so the approval policy judges it
    // against what the person actually asked for rather than against the
    // reviewer's prompt.
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "rotate the staging token", "th"));
    let ticket = supervisor.view().rows()[0].id.clone();
    finish(&supervisor, &ticket, "rotated staging");
    let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
    assert_eq!(event.goal, "rotate the staging token");
    let mut ledger = ReviewLedger::new();
    let outcome = apply(
        &event,
        &accept_reply("verify", vec![step("verify", "check health", &[])]),
        &supervisor,
        &mut ledger,
    );
    assert_eq!(outcome.created.len(), 1);
    let follow_up = supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.id == outcome.created[0])
        .expect("the follow-up row")
        .clone();
    assert_eq!(follow_up.goal, "check health");
    assert_eq!(follow_up.thread, "th", "same thread as the reviewed work");
}
