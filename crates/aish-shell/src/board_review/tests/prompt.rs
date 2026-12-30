use super::*;

fn hub_session(id: &str, title: &str, lifecycle: SessionLifecycle) -> HubSession {
    HubSession {
        id: id.to_string(),
        title: title.to_string(),
        lifecycle,
        wait: None,
        goal: format!("goal of {id}"),
        worker: "aish".to_string(),
        card: Some(ResultCard::from_turn("rotated the token", Vec::new(), None)),
        relays: 0,
        ctx_percent: 12,
        updated_at: 5,
    }
}

/// The transport form is `[system, ...history..., user]`, with each recorded
/// turn keeping its speaker and the summary remaining a system message.
#[test]
fn review_messages_keep_system_history_and_user_roles_separate() {
    let board = view(vec![completed("tk-1", "did it")]);
    let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
    let history = vec![
        ChatMessage::system("<rolling-summary version=\"1\">\nrotated earlier\n</rolling-summary>"),
        ChatMessage::user("rotate the token"),
        ChatMessage::assistant("done"),
    ];
    let messages = review_messages(&event, &history, &board, &[], &[], "");
    assert_eq!(messages.len(), 5, "system + three history turns + user");
    assert_eq!(messages[0].role, "system");
    assert_eq!(message_text(&messages[0]), REVIEW_SYSTEM);
    assert_eq!(messages[1].role, "system");
    assert!(message_text(&messages[1]).contains("version=\"1\""));
    assert_eq!(messages[2].role, "user");
    assert_eq!(message_text(&messages[2]), "rotate the token");
    assert_eq!(messages[3].role, "assistant");
    assert_eq!(message_text(&messages[3]), "done");
    assert_eq!(messages[4].role, "user");
    let last = message_text(&messages[4]);
    assert!(last.contains("<state>"), "{last}");
    assert!(last.contains("<review>"), "{last}");
    assert!(
        last.contains("Autonomous review of completed work"),
        "{last}"
    );
}

/// The schema, not prose, owns the verdict's field names and caps.
#[test]
fn the_review_tool_schema_names_the_verdict_and_caps_steps() {
    let tool = review_tool();
    assert_eq!(tool.r#type, "function");
    assert_eq!(tool.function.name, REVIEW_TOOL);
    assert_eq!(tool.function.name, "review_reply");
    assert!(tool.function.description.contains("once"));
    let parameters = &tool.function.parameters;
    assert_eq!(parameters["required"], serde_json::json!(["accept"]));
    assert_eq!(parameters["properties"]["accept"]["type"], "boolean");
    assert!(
        parameters["properties"].get("sessions").is_none(),
        "a review manages no sessions"
    );
    let acceptance = &parameters["properties"]["acceptance"]["items"]["properties"];
    assert!(acceptance.get("criterion").is_some());
    assert!(acceptance.get("met").is_some());
    assert!(acceptance.get("evidence").is_some());
    assert_eq!(parameters["properties"]["steps"]["maxItems"], 16);
    let step = &parameters["properties"]["steps"]["items"];
    assert_eq!(
        step["required"],
        serde_json::json!(["id", "title", "prompt"])
    );
    assert!(step["properties"].get("depends_on").is_some());
    assert!(REVIEW_SYSTEM.contains("call it exactly once"));
}

/// A tool call's arguments go through the same validator as the text
/// fallback; the HTTP-level tool round belongs to the provider test.
#[test]
fn a_review_tool_call_payload_parses_through_the_shared_validator() {
    let call = ToolCall {
        id: "call-1".into(),
        name: REVIEW_TOOL.into(),
        arguments: serde_json::json!({
            "message": "done",
            "accept": true,
            "acceptance": [{
                "criterion": "rotated the token",
                "met": true,
                "evidence": "token rotated in the report"
            }],
            "steps": []
        })
        .to_string(),
        provider_metadata: None,
    };
    assert_eq!(call.name, REVIEW_TOOL);
    let reply = parse_review(&call.arguments).expect("valid verdict");
    assert!(reply.accept);
    assert_eq!(reply.reply.message, "done");
    assert_eq!(reply.criteria.len(), 1);
    assert!(reply.criteria[0].met);

    let broken = ToolCall {
        arguments: "{\"accept\":".into(),
        ..call
    };
    assert!(parse_review(&broken.arguments).is_err());
}

/// State degradation happens in a fixed order — monitors, sessions, then
/// Agenda detail — and never touches the review packet, which is a
/// separate text block.
#[test]
fn state_degradation_drops_monitors_before_the_review_packet() {
    let board = view(vec![completed("tk-1", "rotated the token")]);
    let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
    let agenda_body = format!("Agenda and result summaries:\n{}", agenda(&board));
    let sessions_body = format!(
        "Sessions (id, lifecycle, result card):\n{}\n",
        "s".repeat(1_000)
    );
    let monitors_body = format!("Active monitors:\n{}\n", "w".repeat(1_500));

    let state = degrade_review_state(
        &board,
        "m".repeat(8_000),
        agenda_body.clone(),
        sessions_body.clone(),
        monitors_body.clone(),
    );
    assert!(state.contains("Agenda and result summaries"), "{state}");
    assert!(
        state.contains("Sessions (id, lifecycle, result card)"),
        "{state}"
    );
    assert!(!state.contains("Active monitors"), "{state}");

    let state = degrade_review_state(
        &board,
        "m".repeat(9_000),
        agenda_body,
        sessions_body.clone(),
        monitors_body.clone(),
    );
    assert!(
        !state.contains("Sessions (id, lifecycle, result card)"),
        "{state}"
    );
    assert!(state.contains("Agenda and result summaries"), "{state}");

    let mut agenda_detail = String::from("Agenda and result summaries:\n");
    agenda_detail.push_str(&"d".repeat(2_000));
    let state = degrade_review_state(
        &board,
        "m".repeat(9_500),
        agenda_detail,
        sessions_body,
        monitors_body,
    );
    assert!(
        !state.contains(&"d".repeat(1_000)),
        "Agenda detail is dropped last: {state}"
    );
    assert!(state.contains("Agenda and result summaries"), "{state}");

    // The packet is a sibling block and survives every state cut.
    let messages = review_messages(&event, &[], &board, &[], &[], "");
    let packet = message_text(messages.last().expect("user"));
    assert!(packet.contains("<review>"), "{packet}");
    assert!(packet.contains("Bounded worker final report"), "{packet}");
}

#[test]
fn the_prompt_carries_the_card_agenda_monitors_and_session_cards() {
    let board = view(vec![
        completed("tk-1", "edited src/deploy.yaml and rotated the token"),
        row(
            "tk-2",
            Stage::Working { queued: false },
            "running the tests",
        ),
    ]);
    // Generation 0: a ticket the person asked for.
    let event = ReviewEvent::for_row(board.rows().first().expect("row"), 7, 0).expect("event");
    let watches = vec![watch("disk /", 95.0, 90.0), watch("load", 1.0, 8.0)];
    let sessions = vec![
        hub_session("tk-1", "rotate token", SessionLifecycle::Idle),
        hub_session("tk-2", "run tests", SessionLifecycle::Running),
    ];
    let history = vec![
        ChatMessage::user("rotate the token"),
        ChatMessage::assistant("on it"),
    ];
    let messages = review_messages(&event, &history, &board, &watches, &sessions, "");
    assert_eq!(messages.len(), 4, "system + two history turns + user");
    assert_eq!(messages[0].role, "system");
    assert_eq!(messages[1].role, "user");
    assert_eq!(message_text(&messages[1]), "rotate the token");
    assert_eq!(messages[2].role, "assistant");
    assert_eq!(message_text(&messages[2]), "on it");

    let prompt = message_text(messages.last().expect("user"));
    assert!(prompt.contains("edited src/deploy.yaml"), "{prompt}");
    assert!(prompt.contains("tk-2 [Working]"), "agenda: {prompt}");
    assert!(prompt.contains("disk / = 95% (over limit)"), "{prompt}");
    assert!(
        prompt.contains("tk-2 [running] run tests"),
        "sessions: {prompt}"
    );
    assert!(!prompt.contains("tool_calls"));
    assert!(!prompt.contains("bash_exec"));
    assert!(!prompt.contains("ctx_percent"));
}

#[test]
fn review_prompt_contains_full_report_and_each_acceptance_criterion() {
    let mut ticket = completed("tk-evidence", "short card");
    ticket.review_body = "summary line\nconclusion-table-marker: checks passed".into();
    ticket.acceptance = vec!["the conclusion table is present".into()];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    let prompt = review_text(&event, &[], &view(vec![ticket]), &[], &[], "");
    assert!(prompt.contains("conclusion-table-marker: checks passed"));
    assert!(prompt.contains("1. the conclusion table is present"));
    assert!(REVIEW_SYSTEM.contains("every listed acceptance criterion"));
    assert!(REVIEW_SYSTEM.contains("cannot see any worker's tool calls"));
}

#[test]
fn the_review_prompt_states_the_legal_depends_on_targets() {
    // The review path parses with the strict rule (`parse_review` has no
    // Agenda ids to offer), so the prompt may name **one** id space. An
    // advisory "reference its Agenda ticket id" is a retry trap: the model
    // follows it, the strict parser refuses the round, and the same advice
    // is read back until the retry budget is gone.
    assert!(
        REVIEW_SYSTEM
            .contains("Every depends_on entry must be the id of a step in this same reply"),
        "{REVIEW_SYSTEM}"
    );
    assert!(
        REVIEW_SYSTEM
            .contains("a ticket already on the Agenda is refused and the whole plan fails"),
        "{REVIEW_SYSTEM}"
    );
    // And the advice for "this must run after the reviewed work" is prose in
    // the prompt, which is the only ordering the strict path can honour.
    assert!(
        REVIEW_SYSTEM.contains("written as an instruction in its prompt instead"),
        "{REVIEW_SYSTEM}"
    );
    // The pre-existing rule stays: the reviewed ticket is not a target.
    assert!(
        REVIEW_SYSTEM.contains("never depend on the ticket being reviewed"),
        "{REVIEW_SYSTEM}"
    );
}

#[test]
fn a_review_prompt_carries_the_memory_section_only_when_it_has_one() {
    let board = view(vec![completed("tk-1", "edited src/deploy.yaml")]);
    let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
    let without = review_text(&event, &[], &board, &[], &[], "");
    assert!(
        !without.contains(aish_supervisor::memory::SECTION_HEADER),
        "{without}"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = aish_supervisor::memory::SupervisorMemory::at(
        dir.path()
            .join(aish_supervisor::memory::SUPERVISOR_MEMORY_FILE),
        aish_security::secret::SecretScanner::new(&[]),
    )
    .expect("store");
    memory
        .remember(
            aish_supervisor::memory::MemoryKind::Preference,
            "prefers short diffs",
            aish_supervisor::memory::MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    let block = memory.context_block(aish_supervisor::memory::CONTEXT_BLOCK_BYTES);
    let messages = review_messages(&event, &[], &board, &[], &[], &block);
    let last = messages.last().expect("user turn");
    let with = message_text(last);
    assert_eq!(with.matches("<supervisor-memory>").count(), 1, "{with}");
    let memory_at = with.find(aish_supervisor::memory::SECTION_HEADER).unwrap();
    let agenda = with.find("Agenda and result summaries").unwrap();
    let review = with.find("<review>").unwrap();
    assert!(memory_at < agenda && agenda < review, "{with}");
    let Some(MessageContent::Blocks(blocks)) = &last.content else {
        panic!("the final turn must carry separate state and review blocks");
    };
    assert_eq!(blocks.len(), 2);
    assert!(matches!(
        &blocks[0],
        ContentBlock::Text { text } if text.starts_with("<state>")
    ));
    assert!(matches!(
        &blocks[1],
        ContentBlock::Text { text } if text.starts_with("<review>")
    ));
}

#[test]
fn the_review_prompt_is_bounded() {
    let board = view(
        (0..40)
            .map(|n| {
                row(
                    &format!("tk-{n}"),
                    Stage::Person(PersonAction::Review),
                    &"long card ".repeat(400),
                )
            })
            .collect(),
    );
    let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
    let watches: Vec<_> = (0..40)
        .map(|_| watch(&"name ".repeat(40), 1.0, 2.0))
        .collect();
    let sessions: Vec<_> = (0..40)
        .map(|n| {
            hub_session(
                &format!("tk-{n}"),
                &"title ".repeat(40),
                SessionLifecycle::Idle,
            )
        })
        .collect();
    // The dialogue is role-separated and sent as its own turn; its size is
    // the conversation's own budget, not this round's.
    let history = vec![ChatMessage::user("x".repeat(20_000))];
    let messages = review_messages(&event, &history, &board, &watches, &sessions, "");
    assert_eq!(messages[1].role, "user", "history keeps its role");
    assert_eq!(message_text(&messages[1]).len(), 20_000);

    let text = message_text(messages.last().expect("user"));
    let state = text
        .split_once("<state>\n")
        .and_then(|(_, rest)| rest.split_once("\n</state>"))
        .map(|(state, _)| state)
        .expect("a state block");
    assert!(state.len() <= MAX_STATE, "state {} bytes", state.len());
    assert!(
        text.contains("Bounded worker final report"),
        "the packet survives the cut"
    );
    assert!(text.contains("Active monitors"));
    assert!(text.contains("<review>"));
}

#[test]
fn a_review_reply_keeps_plan_dependencies() {
    let raw = concat!(
        r#"{"message":"follow-up planned","accept":true,"steps":["#,
        r#"{"id":"a","title":"back up","prompt":"copy the token file","depends_on":[],"priority":1,"acceptance":[]},"#,
        r#"{"id":"b","title":"rotate","prompt":"rotate the token","depends_on":["a"],"priority":1,"acceptance":["staging healthy"]}"#,
        r#"]}"#
    );
    let reply = parse_review(raw).expect("valid reply");
    assert!(
        parse_review(&format!("Planned.\n```json\n{raw}\n```"))
            .unwrap()
            .accept
    );
    assert!(reply.accept);
    assert_eq!(reply.reply.message, "follow-up planned");
    assert_eq!(reply.steps().len(), 2);
    assert_eq!(reply.steps()[1].depends_on, vec!["a".to_string()]);
    assert_eq!(
        reply.steps()[1].acceptance,
        vec!["staging healthy".to_string()]
    );
}

#[test]
fn a_review_without_accept_is_not_an_acceptance() {
    let raw = r#"{"message":"let me think","steps":[]}"#;
    let reply = parse_review(raw).expect("valid reply");
    assert!(!reply.accept, "absent accept must not finish work");
}

/// A card that only reports a spent turn budget is not a result. The round
/// must not accept it, and the handback must narrow the task instead of
/// re-sending it: quote the criteria that remain, and never ask for the
/// whole ticket again.
#[test]
fn a_budget_exhausted_card_hands_back_a_narrowed_task() {
    let mut ticket = completed(
        "tk-budget",
        "out of turn budget (the 60-turn budget): the work is incomplete; last: analyzing crate 3",
    );
    ticket.acceptance = vec![
        "the parser test passes".to_string(),
        "the docs mention the new flag".to_string(),
    ];
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    assert!(event.card_is_budget_notice());

    // The model, seeing only a budget notice, says "not accepted" with no
    // per-criterion verdicts. That is a verdict about a report that does
    // not exist, so the check must still produce the narrowed list.
    let reply = ReviewReply {
        accept: false,
        reply: Reply {
            message: "the worker ran out of turns".to_string(),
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
    assert!(!check.accept, "a budget notice never ends a ticket");
    assert!(check.budget_exhausted);
    assert_eq!(check.gaps.len(), 2, "{:?}", check.gaps);
    assert!(
        check.gaps[0].contains("the parser test passes"),
        "{:?}",
        check.gaps
    );
    assert!(
        check.gaps[1].contains("the docs mention the new flag"),
        "{:?}",
        check.gaps
    );

    let brief = check.brief();
    // The brief quotes each criterion verbatim...
    assert!(brief.contains("the parser test passes"), "{brief}");
    assert!(brief.contains("the docs mention the new flag"), "{brief}");
    // ...and forbids replaying the whole ticket.
    assert!(brief.contains("不要从头重做"), "{brief}");
    assert!(brief.contains("只补"), "{brief}");
    assert!(
        !brief.contains("重新执行全部") && !brief.contains("重跑整个工单"),
        "the handback must not ask for a full rerun: {brief}"
    );

    // Against the real supervisor: the ticket stays open and the queued
    // input is the narrowed brief, not the model's sentence alone.
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "write the parser test", "th"));
    let live = supervisor.view().rows()[0].id.clone();
    supervisor
            .report(
                &live,
                Report {
                    state: ReportState::Blocked,
                    summary: "out of turn budget (the 60-turn budget): the work is incomplete; last: analyzing crate 3".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("blocked report accepted");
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
    assert!(live_event.card_is_budget_notice());
    let mut ledger = ReviewLedger::new();
    let outcome = apply(&live_event, &reply, &supervisor, &mut ledger);
    assert!(!outcome.accepted, "a spent budget is never accepted");
    assert!(outcome.returned, "lines: {:?}", outcome.lines);
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("轮次预算用尽")),
        "{:?}",
        outcome.lines
    );
    let queued = supervisor.take_inputs(&live).join("\n");
    assert!(queued.contains("the worker ran out of turns"), "{queued}");
    assert!(queued.contains("不要从头重做"), "{queued}");
    assert_ne!(
        supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == live)
            .expect("row")
            .stage,
        Stage::Ended,
        "the ticket stays open for the narrowed work"
    );
}

/// A ticket that listed no criteria is narrowed to its goal: the budget
/// notice is still not an acceptance, and the handback still says what to
/// produce.
#[test]
fn a_budget_exhausted_card_without_criteria_narrows_to_the_goal() {
    let ticket = completed(
        "tk-budget",
        "out of turn budget (the 60-turn budget): the work is incomplete",
    );
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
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
    let check = enforce_acceptance(&event, &reply);
    assert!(!check.accept, "a budget notice is never accepted");
    assert!(check.budget_exhausted);
    assert_eq!(check.gaps.len(), 1);
    assert!(
        check.gaps[0].contains("goal of tk-budget"),
        "{:?}",
        check.gaps
    );
    assert!(check.brief().contains("goal of tk-budget"));
}

/// An ordinary report that mentions an incomplete *feature* is a result,
/// not a budget notice: the degradation must not fire on the word alone.
#[test]
fn a_report_about_an_incomplete_feature_is_not_a_budget_notice() {
    let ticket = completed(
        "tk-feature",
        "implemented the retry path; the streaming feature is incomplete by design",
    );
    let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
    assert!(!event.card_is_budget_notice());
}

/// The review prompt carries the deferral clause only for a budget notice,
/// so an ordinary review is byte-identical to a build without it.
#[test]
fn the_budget_deferral_clause_is_added_only_for_a_budget_notice() {
    let ordinary = view(vec![completed("tk-1", "rotated the token")]);
    let event = ReviewEvent::for_row(&ordinary.rows()[0], 1, 0).expect("event");
    let prompt = review_text(&event, &[], &ordinary, &[], &[], "");
    assert!(!prompt.contains(BUDGET_DEFERRAL), "{prompt}");

    let spent = view(vec![completed(
        "tk-2",
        "out of turn budget (the 60-turn budget): the work is incomplete",
    )]);
    let event = ReviewEvent::for_row(&spent.rows()[0], 1, 0).expect("event");
    let prompt = review_text(&event, &[], &spent, &[], &[], "");
    assert!(prompt.contains(BUDGET_DEFERRAL), "{prompt}");
    assert!(prompt.contains("do not demand a rerun"), "{prompt}");
}

#[test]
fn the_shared_validator_still_applies_to_a_review() {
    // Unknown dependency: a plan the chat path would refuse must not be
    // dispatchable from an autonomous round either.
    let unknown = r#"{"message":"x","accept":true,"steps":[{"id":"a","title":"t","prompt":"p","depends_on":["nope"],"priority":0,"acceptance":[]}]}"#;
    let error = parse_review(unknown).unwrap_err();
    // The refusal names the offending edge, so the model reading it back can
    // repair the plan instead of repeating the reference.
    assert!(error.contains("depends on \"nope\""), "{error}");
    assert!(error.contains("Agenda"), "{error}");
    // A terse acceptance is an answer: the verdict is the content, and the
    // board writes its own completion line from the card.
    let terse = parse_review(r#"{"message":"","accept":true}"#).expect("a verdict alone counts");
    assert!(terse.accept);
    assert!(terse.reply.message.is_empty());
    // A round with no verdict, no words and nothing to do is not an answer.
    assert!(
        parse_review(r#"{"message":"","accept":false}"#).is_err(),
        "a rejection must say what to do instead"
    );
    // Not JSON at all. A review's answer is a decision, so prose — however
    // confident — carries none: a conversational turn may answer in words,
    // a review may not.
    let error = parse_review("I think it is done").unwrap_err();
    assert!(error.contains("no JSON object"), "{error}");
    assert!(parse_review("看起来完成了，可以接受。").is_err());
    // A `json` fence that holds prose has found a body and promised an
    // object, so it is a malformed review rather than a sentence: reading
    // it as a rejection would hand the worker words the model never gave.
    let fenced = parse_review("verdict\n```json\nlooks done to me\n```").unwrap_err();
    assert!(
        fenced.contains("invalid supervisor review object"),
        "{fenced}"
    );
    // A prose plan wrapped in a sentence is refused for the same reason the
    // conversational path refuses it: it is work the round did not submit.
    let wrapped = parse_review(
            r#"I would plan {"steps":[{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}]}"#,
        )
        .unwrap_err();
    assert!(wrapped.contains("embeds a JSON action"), "{wrapped}");
}

#[test]
fn a_review_that_asks_for_session_work_does_not_run_it_silently() {
    // The review shape is the conversational shape, so a model may emit
    // `sessions`. A review sink has no session command: the operations are
    // dropped, and the round says so instead of leaving a board where the
    // model believes it stopped — or worse, deleted — something. An
    // autonomous round must never be able to remove a session, which is
    // why a `delete` here is reported as not run rather than honoured.
    let raw = r#"{"message":"clean up","accept":true,"sessions":[
            {"action":"stop","id":"tk-s-old"},
            {"action":"delete","id":"tk-s-gone"}]}"#;
    let reply = parse_review(raw).expect("valid reply");
    assert_eq!(reply.reply.sessions.actions.len(), 2);
    let has_delete = reply
        .reply
        .sessions
        .actions
        .iter()
        .any(|action| action.verb() == "delete");
    assert!(has_delete, "a delete must reach the sink as a delete");

    let board = view(vec![completed("tk-1", "did the thing")]);
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("an event");
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "do it", "th"));
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("不执行会话操作")),
        "{:?}",
        outcome.lines
    );
    // The line names the verb, so a person can see the removal was ignored
    // and repeat it from the board, where every operation has a key.
    assert!(
        outcome.lines.iter().any(|line| line.contains("delete")),
        "{:?}",
        outcome.lines
    );
    // A delete gets an explicit "nothing was removed" clause: it is the one
    // operation no later action can undo on the person's behalf.
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("没有删除任何会话")),
        "{:?}",
        outcome.lines
    );
}

#[test]
fn a_handback_carries_the_goals_delegation_clause() {
    // Live regression: the person said `用 omp …`; the review handed the
    // work back with only its own words, the dispatcher found no agent in
    // them, and the retry started at the top of the ladder — codex failed on
    // a missing API key before omp got the follow-up.
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "用 omp 在 /tmp/x 写 hi.sh", "th"));
    let live = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    supervisor
        .report(
            &live,
            Report {
                state: ReportState::Ready,
                summary: "created hi.sh".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report");

    let board = supervisor.view();
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("an event");
    assert_eq!(event.goal, "用 omp 在 /tmp/x 写 hi.sh");
    let reply = parse_review(
        r#"{"message":"缺 stdout 原文，请补上","accept":false,"acceptance":[],"steps":[]}"#,
    )
    .expect("valid reply");
    apply(&event, &reply, &supervisor, &mut ledger);

    // The instruction the next turn will receive must still name omp.
    let queued = supervisor.take_inputs(&live);
    assert!(
        queued.iter().any(|text| text.contains("用 omp")),
        "the handback must keep the goal's delegation: {queued:?}"
    );
}

#[test]
fn a_handback_does_not_also_plan_the_same_gaps() {
    // Observed live: one round answered `↶ 已交代继续` and `→ 新增 1 项后续
    // 议程`, so the missing sentence was handed back to the ticket *and*
    // queued as a fresh ticket that re-read the same report. Three such
    // levels ran on one `hello` task.
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "print hello", "th"));
    let live = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    supervisor
        .report(
            &live,
            Report {
                state: ReportState::Ready,
                summary: "printed hello; see report.md".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report accepted");

    let board = supervisor.view();
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("an event");
    let reply = parse_review(
            r#"{"message":"quote the time line beside the path","accept":false,"acceptance":[],"steps":[{"id":"s1","title":"quote it","prompt":"quote the time line","depends_on":[],"priority":0,"acceptance":[]}]}"#,
        )
        .expect("valid reply");
    let before = supervisor.view().rows().len();
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);

    assert!(outcome.returned, "the ticket takes the work back");
    assert!(
        outcome.created.is_empty(),
        "a handback must not also create tickets: {:?}",
        outcome.created
    );
    assert_eq!(
        supervisor.view().rows().len(),
        before,
        "no new ticket may appear when the same round hands the work back"
    );
    // The dropped steps are still accounted for, so the reply's prose is
    // never the only record of what happened.
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("已并入本轮交代")),
        "{:?}",
        outcome.lines
    );
}

#[test]
fn a_rejected_review_with_steps_creates_no_new_ticket_or_session() {
    // Regression: rejection used to create a fresh ticket (and its session
    // row) whenever the model included steps or omitted message text, so a
    // card that kept failing produced an endless chain of session/agenda
    // pairs. Rejection must stay on the same ticket.
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "print hello", "th"));
    let live = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    supervisor
        .report(
            &live,
            Report {
                state: ReportState::Ready,
                summary: "printed hello".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report accepted");

    let board = supervisor.view();
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("an event");
    let reply = parse_review(
            r#"{"message":"","accept":false,"acceptance":[],"steps":[{"id":"s1","title":"follow up","prompt":"do more","depends_on":[],"priority":0,"acceptance":[]}]}"#,
        )
        .expect("valid reply");
    let before = supervisor.view().rows().len();
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);

    assert!(!outcome.accepted, "rejection is not acceptance");
    assert!(
        outcome.returned,
        "the same ticket receives the handback: {:?}",
        outcome.lines
    );
    assert!(
        outcome.created.is_empty(),
        "a rejected review must not create tickets/sessions: {:?}",
        outcome.created
    );
    assert_eq!(
        supervisor.view().rows().len(),
        before,
        "no new agenda/session row appears on rejection"
    );
    let queued = supervisor.take_inputs(&live).join("\n");
    assert!(
        queued.contains("print hello"),
        "the handback names the goal even with an empty model message: {queued}"
    );
}

#[test]
fn an_accepting_round_may_still_plan_follow_up_work() {
    // The other half of the rule: a plan is not forbidden, only made
    // exclusive with a handback. Work the result genuinely justifies still
    // reaches the board.
    let supervisor = Supervisor::new();
    supervisor.receive(&trigger("h1", "print hello", "th"));
    let live = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.next_effect();
    supervisor
        .report(
            &live,
            Report {
                state: ReportState::Ready,
                summary: "printed hello".to_string(),
                question: None,
                reviewed: false,
            },
        )
        .expect("ready report accepted");

    let board = supervisor.view();
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("an event");
    let reply = parse_review(
            r#"{"message":"done","accept":true,"acceptance":[],"steps":[{"id":"s1","title":"now a real follow-up","prompt":"write the README","depends_on":[],"priority":0,"acceptance":[]}]}"#,
        )
        .expect("valid reply");
    let outcome = apply(&event, &reply, &supervisor, &mut ledger);
    assert!(outcome.accepted, "the finished work is accepted");
    assert_eq!(outcome.created.len(), 1, "{:?}", outcome.lines);
}

#[test]
fn a_review_reports_a_schedule_it_did_not_register() {
    let raw = r#"{"message":"check the CI","accept":true,"schedule":{"every":"30m","task":"check the CI"}}"#;
    let reply = parse_review(raw).expect("valid reply");
    assert!(reply.reply.schedule.is_none());
    assert_eq!(reply.reply.refused.len(), 1);
    let board = view(vec![completed("tk-1", "did it")]);
    let mut ledger = ReviewLedger::new();
    let event = ledger.next(&board, 1).expect("an event");
    let outcome = apply(&event, &reply, &Supervisor::new(), &mut ledger);
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line.contains("未注册定时任务")),
        "{:?}",
        outcome.lines
    );
}

#[test]
fn the_review_prompt_states_the_rules_the_validator_enforces() {
    // The prompt and the code have to agree: a review that asked for
    // `sessions` would be reported as ignored (the sink has no command for
    // one), so the prompt tells the model not to send them.
    assert!(
        REVIEW_SYSTEM.contains("Do not include a `sessions` array"),
        "{REVIEW_SYSTEM}"
    );
    // A review must also be told the irreversible verb is never its call,
    // because the parser accepts `delete` syntactically and only the sink
    // refuses it: prompt and sink have to agree.
    let delete_clause = "including `delete`, which is never performed without the person";
    assert!(REVIEW_SYSTEM.contains(delete_clause), "{REVIEW_SYSTEM}");
    assert!(
        REVIEW_SYSTEM.contains("may leave it empty"),
        "{REVIEW_SYSTEM}"
    );
}

#[test]
fn the_review_prompt_requires_cross_evidence_consistency() {
    // A report can be internally contradictory (a memory usage larger than
    // total memory, a percentage over 100) and still read as evidence for a
    // single criterion. The prompt has to say that such a value is not
    // evidence, otherwise a review accepts work the person would reject.
    assert!(
        REVIEW_SYSTEM.contains("Cross-check the report's numbers against each other"),
        "{REVIEW_SYSTEM}"
    );
    assert!(
        REVIEW_SYSTEM.contains("is not evidence, and accepting it fails the review"),
        "{REVIEW_SYSTEM}"
    );
    assert!(
        REVIEW_SYSTEM.contains("State the contradiction when rejecting"),
        "{REVIEW_SYSTEM}"
    );
}
