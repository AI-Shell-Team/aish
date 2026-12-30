use super::*;

#[test]
fn a_reply_parses_session_actions_alongside_a_plan() {
    let raw = r#"{"message":"ok","steps":[],"sessions":[
            {"action":"resume","id":"tk-s-abc"},
            {"action":"create","goal":"write the changelog"},
            {"action":"stop","id":"tk-s-old"},
            {"action":"delete","id":"tk-s-gone"}]}"#;
    let reply = parse_reply(raw).expect("parsed");
    assert_eq!(reply.sessions.actions.len(), 4);
    assert!(reply.sessions.refusal.is_none());
    assert!(reply.refused.is_empty());
    assert!(matches!(
        reply.sessions.actions[0],
        aish_supervisor::hub::SessionAction::Resume { .. }
    ));
    assert!(matches!(
        reply.sessions.actions[1],
        aish_supervisor::hub::SessionAction::Create { .. }
    ));
    assert!(matches!(
        reply.sessions.actions[2],
        aish_supervisor::hub::SessionAction::Stop { .. }
    ));
    // A delete travels the same batch as the rest, with the same id check:
    // the model may remove a session the board showed it, and nothing else.
    assert_eq!(
        reply.sessions.actions[3],
        aish_supervisor::hub::SessionAction::Delete {
            id: "tk-s-gone".into()
        }
    );
}

#[test]
fn a_delete_is_its_own_verb_and_still_subject_to_the_id_check() {
    // `stop` is the resumable one, so an explicit `delete` must not be
    // silently read as a stop, and an id the model invented is refused
    // before anything irreversible runs.
    let reply =
        parse_reply(r#"{"sessions":[{"action":"delete","id":"tk-s-gone"}]}"#).expect("parsed");
    assert_eq!(reply.sessions.actions.len(), 1);
    assert_eq!(
        reply.sessions.actions[0],
        aish_supervisor::hub::SessionAction::Delete {
            id: "tk-s-gone".into()
        }
    );

    let bad = r#"{"message":"removed","sessions":[{"action":"delete","id":"../etc"}]}"#;
    let reply = parse_reply(bad).expect("the turn survives");
    assert!(reply.sessions.actions.is_empty(), "nothing may run");
    assert!(reply.sessions.refusal.is_some());
}

#[test]
fn accepts_one_complete_json_fence_after_prose_and_rejects_ambiguous_text() {
    let wrapped = "准备好了。\n\n```json\n{\"message\":\"ok\",\"steps\":[]}\n```";
    assert_eq!(parse_reply(wrapped).unwrap().message, "ok");
    assert!(parse_reply("说明\n```json\n{}\n```").is_err());
    assert!(parse_reply("说明\n```json\n{\"message\":\"ok\",\"steps\":[]}\n").is_err());
    assert_eq!(
        parse_reply(&format!("{wrapped}\n已完成")).unwrap().message,
        "ok"
    );
}

#[test]
fn a_plain_text_status_answer_is_a_message_and_nothing_else() {
    // A status question ("what is running?") has a sentence for an answer.
    // This used to be a parse error, so the panel printed "规划失败" for a
    // turn that had nothing to plan.
    let reply = parse_reply("三个会话在跑：s1 已完成，s2 在等审批，s3 空闲。")
        .expect("prose answers a conversational turn");
    assert_eq!(
        reply.message,
        "三个会话在跑：s1 已完成，s2 在等审批，s3 空闲。"
    );
    // Prose carries no structure, so it can execute nothing: no step, no
    // session operation, no watch, no timer.
    assert!(reply.steps.is_empty());
    assert!(reply.sessions.is_empty());
    assert!(reply.watches.is_empty());
    assert!(reply.schedule.is_none());
    assert!(reply.refused.is_empty());

    // Leading and trailing whitespace is not part of the answer.
    assert_eq!(
        parse_reply("\n  all quiet  \n").unwrap().message,
        "all quiet"
    );
    // A sentence that merely *starts* with a bracket is prose: no leading
    // `[` is structure, only a leading `{` or a `json` fence.
    let progress = "[1/3] s1 done, s2 waiting";
    assert_eq!(parse_reply(progress).unwrap().message, progress);
    // A long prose answer is clipped, not refused, exactly like a JSON one.
    let long = "说".repeat(MAX_MESSAGE + 10);
    assert_eq!(
        parse_reply(&long).unwrap().message.chars().count(),
        MAX_MESSAGE
    );
}

#[test]
fn prose_cannot_smuggle_structure_past_the_validator() {
    // An action object wrapped in a sentence is refused rather than shown
    // as chat words: reading it as prose would display a plan the board
    // never ran, and extracting it would be guessing structure from text.
    let step =
        r#"{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}"#;
    let raw = format!("I could plan this: {{\"steps\":[{step}]}}");
    let error = parse_reply(&raw).unwrap_err();
    assert!(error.contains("embeds a JSON action"), "{error}");
    assert!(error.contains("```json"), "the fix is named: {error}");

    // A fence that is not labelled `json` is prose when it holds no action:
    // a reply that quotes configuration must not lose its answer.
    let quoted = "配置如下：\n```yaml\nsteps: []\n```\n需要我改吗？";
    let reply = parse_reply(quoted).expect("a yaml fence is prose");
    assert_eq!(reply.message, quoted);
    assert!(reply.steps.is_empty());

    // Unrelated JSON in a sentence stays prose too: only the four action
    // keys make an object an action.
    let menu = r#"the build prints {"status":"ok","files":12} when it passes"#;
    let reply = parse_reply(menu).expect("ordinary JSON is words");
    assert_eq!(reply.message, menu);
    assert!(reply.steps.is_empty());
    assert!(reply.sessions.is_empty());

    // A brace inside a JSON string must not cut the object short, so the
    // scan cannot be a naive depth count.
    let inner = r#"I would run {"steps":[{"id":"a","title":"t","prompt":"print {x} and }","depends_on":[],"priority":0,"acceptance":[]}]} now"#;
    let error = parse_reply(inner).unwrap_err();
    assert!(error.contains("embeds a JSON action"), "{error}");

    // An action object that never closes is a sentence fragment, not a
    // plan: it has no closing brace to parse, so it stays words.
    let fragment = "the plan starts {\"steps\": [ and then I stopped";
    let reply = parse_reply(fragment).expect("a fragment is not a plan");
    assert_eq!(reply.message, fragment);
    assert!(reply.steps.is_empty());

    // The legacy singular watch key is an action key too: wrapping it in a
    // sentence must not smuggle a monitor proposal through as prose.
    let watch_wrapped = r#"I would add {"watch":[{"spec":{"id":"http","name":"api","kind":"disk","limit":90},"why":"x"}]} now"#;
    let error = parse_reply(watch_wrapped).unwrap_err();
    assert!(error.contains("embeds a JSON action"), "{error}");
    assert!(embeds_action(r#"{"watch":[]}"#));
    assert!(embeds_action(r#"{"watches":[]}"#));
}

#[test]
fn a_malformed_object_is_still_an_error_not_prose() {
    // Structure is never guessed at: a reply that opens an object has
    // promised one, so a broken one is a defect rather than a sentence.
    let truncated = r#"{"message":"ok","steps":["#;
    let error = parse_reply(truncated).unwrap_err();
    assert!(error.contains("invalid supervisor object"), "{error}");
    // A schema the validator rejects stays rejected — prose is not a
    // fallback for a plan that failed its checks. The reason names the
    // edge, so a model reading it back can repair the plan.
    let unknown_dep = r#"{"message":"x","steps":[{"id":"a","title":"t","prompt":"p","depends_on":["nope"],"priority":0,"acceptance":[]}]}"#;
    let error = parse_reply(unknown_dep).unwrap_err();
    assert!(error.contains("depends on \"nope\""), "{error}");
    assert!(error.contains("\"a\""), "{error}");
    // A reply that is a JSON array is not the wire shape, and its elements
    // name action keys, so the embedded-action rule reports it instead of
    // letting a plan through as words.
    assert!(parse_reply(r#"[{"steps":[]}]"#)
        .unwrap_err()
        .contains("embeds a JSON action"));
    // An empty reply is still not an answer, prose or not.
    assert!(parse_reply("   ").unwrap_err().contains("no message"));
}

#[test]
fn a_plan_may_wait_on_a_ticket_already_on_the_agenda() {
    // A planner that splits a request into follow-up work routinely orders
    // it behind something already on the board. The planner path knows the
    // Agenda ids, so that edge is kept instead of failing the whole plan.
    let existing = ticket("tk-plan-abc", "migrate the schema", "");
    let view = View::from_parts(vec![existing], 0);
    let raw = r#"{"message":"then","steps":[
            {"id":"b","title":"t","prompt":"p","depends_on":["tk-plan-abc"],"priority":0,"acceptance":[]}]}"#;
    let reply = parse_reply_with_board(raw, &view, &[]).expect("an Agenda edge is legal");
    assert_eq!(reply.steps[0].depends_on, vec!["tk-plan-abc"]);
    assert!(reply.ignored_deps.is_empty());

    // The same reply through the strict parser is still refused: without a
    // board, an id outside the reply is indistinguishable from a
    // hallucination, and a review must not apply a shortened plan.
    let strict = parse_reply(raw).unwrap_err();
    assert!(strict.contains("depends on \"tk-plan-abc\""), "{strict}");
}

#[test]
fn an_unknown_dependency_is_dropped_and_reported_instead_of_refusing_the_plan() {
    // One bad edge used to refuse the whole plan with a message that named
    // nothing, leaving the model no way to repair it. It is now dropped and
    // reported: the step keeps its good edges and still runs.
    let view = View::from_parts(vec![ticket("tk-plan-good", "backup", "")], 0);
    let raw = r#"{"message":"then","steps":[
            {"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]},
            {"id":"b","title":"u","prompt":"q","depends_on":["a","ghost"],"priority":0,"acceptance":[]}]}"#;
    let reply = parse_reply_with_board(raw, &view, &[]).expect("the good part runs");
    assert_eq!(reply.steps.len(), 2);
    assert_eq!(reply.steps[1].depends_on, vec!["a"]);
    assert_eq!(reply.ignored_deps, vec!["step \"b\" → \"ghost\""]);

    // The `prereqs` alias is the same edge under another name.
    let alias = r#"{"message":"then","steps":[
            {"id":"a","title":"t","prompt":"p","prereqs":["ghost"],"priority":0,"acceptance":[]}]}"#;
    let reply = parse_reply_with_board(alias, &view, &[]).expect("parsed");
    assert!(reply.steps[0].depends_on.is_empty());
    assert_eq!(reply.ignored_deps, vec!["step \"a\" → \"ghost\""]);
}

#[test]
fn a_session_id_is_never_a_plan_prerequisite() {
    // Sessions share the ticket id space, but one is independent work, not
    // a prerequisite: a step waiting on a session was never asked for, and
    // the prompt lists sessions only for lifecycle operations.
    let view = View::from_parts(
        vec![
            ticket("tk-plan-abc", "real work", ""),
            ticket("tk-s-0123456789ab", "a session", ""),
        ],
        0,
    );
    let raw = r#"{"message":"then","steps":[
            {"id":"b","title":"t","prompt":"p","depends_on":["tk-plan-abc","tk-s-0123456789ab"],"priority":0,"acceptance":[]}]}"#;
    let reply = parse_reply_with_board(raw, &view, &[]).expect("parsed");
    assert_eq!(reply.steps[0].depends_on, vec!["tk-plan-abc"]);
    assert_eq!(
        reply.ignored_deps,
        vec!["step \"b\" → \"tk-s-0123456789ab\""]
    );
}

#[test]
fn an_unreadable_session_operation_refuses_the_batch_but_keeps_the_turn() {
    // The reply's own words and plan are fine; only one operation is not.
    // Refusing the whole *reply* would read as the supervisor answering
    // nothing, and running the readable half would leave a board nobody
    // asked for.
    let bad = r#"{"message":"cleaned up","steps":[],"sessions":[
            {"action":"resume","id":"tk-1"},
            {"action":"reboot","id":"tk-2"}]}"#;
    let reply = parse_reply(bad).expect("the turn still parses");
    assert_eq!(reply.message, "cleaned up");
    assert!(reply.sessions.actions.is_empty(), "nothing may run");
    let line = session_refusal_line(&reply.sessions.refusal.expect("refused"));
    assert!(line.contains("reboot"), "{line}");
    assert!(line.contains("没有执行"), "{line}");
}

#[test]
fn an_over_budget_session_batch_is_reported_and_does_not_eat_the_plan() {
    let values: Vec<String> = (0..9)
        .map(|n| format!(r#"{{"action":"query","id":"tk-{n}"}}"#))
        .collect();
    let raw = format!(
        r#"{{"message":"清理一轮","steps":[{{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}}],"sessions":[{}]}}"#,
        values.join(",")
    );
    let reply = parse_reply(&raw).expect("the plan is still usable");
    assert_eq!(reply.steps.len(), 1);
    assert_eq!(reply.message, "清理一轮");
    assert!(reply.sessions.actions.is_empty(), "no operation runs");
    let refusal = reply.sessions.refusal.expect("refused");
    assert_eq!(
        refusal,
        aish_supervisor::hub::SessionRefusal::TooMany {
            requested: 9,
            limit: 8
        }
    );
    // The batch's own reporting path is what the panel prints, so assert on
    // the line the person reads rather than on the enum.
    let line = session_refusal_line(&refusal);
    assert!(line.contains("9"), "{line}");

    // The cap is not bypassed by the irreversible verb: a clean-up that
    // lists nine deletes is refused whole exactly like nine queries, so a
    // model cannot turn an over-budget turn into a mass removal by naming
    // the operation differently.
    let deletes: Vec<String> = (0..9)
        .map(|n| format!(r#"{{"action":"delete","id":"tk-{n}"}}"#))
        .collect();
    let raw = format!(
        r#"{{"message":"purge","sessions":[{}]}}"#,
        deletes.join(",")
    );
    let reply = parse_reply(&raw).expect("the turn still parses");
    assert!(reply.sessions.actions.is_empty(), "no delete may run");
    assert_eq!(
        reply.sessions.refusal,
        Some(aish_supervisor::hub::SessionRefusal::TooMany {
            requested: 9,
            limit: 8
        })
    );
}

#[test]
fn a_reply_without_sessions_still_parses_and_an_unknown_verb_is_refused() {
    let reply = parse_reply(r#"{"message":"hi","steps":[]}"#).expect("parsed");
    assert!(reply.sessions.is_empty());
    let bad = r#"{"message":"hi","steps":[],"sessions":[{"action":"reboot","id":"tk-1"}]}"#;
    // The turn survives; the operation does not run and is reported.
    let reply = parse_reply(bad).expect("parsed");
    assert!(reply.sessions.actions.is_empty());
    assert!(reply.sessions.refusal.is_some());
}

#[test]
fn a_long_message_is_clipped_in_characters_not_refused() {
    // A Chinese reply is three bytes per character: clipping by bytes would
    // cut it at a third the length, and refusing it would throw away the
    // plan beside it.
    let long = "说".repeat(MAX_MESSAGE + 500);
    let raw = format!(
        r#"{{"message":"{long}","steps":[{{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}}]}}"#
    );
    let reply = parse_reply(&raw).expect("clipped, not refused");
    assert_eq!(reply.message.chars().count(), MAX_MESSAGE);
    assert!(reply.message.ends_with('…'), "the cut is marked");
    assert_eq!(reply.steps.len(), 1, "the plan still dispatches");
    // A message at the limit is left exactly as written.
    let at_limit = "说".repeat(MAX_MESSAGE);
    let raw = format!(r#"{{"message":"{at_limit}","steps":[]}}"#);
    assert_eq!(
        parse_reply(&raw).unwrap().message.chars().count(),
        MAX_MESSAGE
    );
}

#[test]
fn a_structural_reply_may_omit_its_narration_but_an_empty_one_may_not() {
    // A model that listed work and wrote no prose has still answered; a
    // model that sent nothing at all has not.
    let step =
        r#"{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}"#;
    let reply = parse_reply(&format!(r#"{{"steps":[{step}]}}"#))
        .expect("a plan with no narration is a valid answer");
    assert!(reply.message.is_empty());
    assert_eq!(reply.steps.len(), 1);

    let reply = parse_reply(r#"{"sessions":[{"action":"query","id":"tk-1"}]}"#)
        .expect("an operation with no narration is a valid answer");
    assert!(reply.message.is_empty());
    assert_eq!(reply.sessions.actions.len(), 1);

    // Nothing to say and nothing to do: that is a failed turn.
    let error = parse_reply(r#"{"message":"   ","steps":[]}"#).unwrap_err();
    assert!(error.contains("no message"), "{error}");
}

#[test]
fn a_schedule_carries_its_acceptance_criteria() {
    let raw = r#"{"message":"每小时检查一次","schedule":{"every":"1h","task":"检查部署","acceptance":["exit 0 reported","report.md exists"]}}"#;
    let reply = parse_reply(raw).expect("parsed");
    let schedule = reply.schedule.expect("schedule");
    assert_eq!(
        schedule.acceptance,
        vec![
            "exit 0 reported".to_string(),
            "report.md exists".to_string()
        ]
    );

    // Over-limit criteria refuse the timer but keep the turn's words, like
    // every other schedule validation failure.
    let many = (0..17)
        .map(|i| format!("\"c{i}\""))
        .collect::<Vec<_>>()
        .join(",");
    let raw = format!(
        r#"{{"message":"每小时检查一次","schedule":{{"every":"1h","task":"x","acceptance":[{many}]}}}}"#
    );
    let reply = parse_reply(&raw).expect("turn parsed");
    assert!(reply.schedule.is_none());
    assert!(
        reply
            .refused
            .iter()
            .any(|line| line.contains("too many acceptance criteria")),
        "{:?}",
        reply.refused
    );
}

#[test]
fn a_refused_schedule_is_reported_and_keeps_the_turn() {
    // The guard's job is to not register the timer. It must not also eat
    // the message and steps of the turn that asked for it.
    let raw = r#"{"message":"check the CI","steps":[{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}],"schedule":{"every":"30m","task":"check the CI"}}"#;
    let reply = parse_reply(raw).expect("the turn parses");
    assert!(reply.schedule.is_none(), "no timer without intent");
    assert_eq!(reply.steps.len(), 1);
    assert_eq!(reply.refused.len(), 1);
    assert!(
        reply.refused[0].contains("recurring"),
        "{:?}",
        reply.refused
    );
}

#[test]
fn a_reply_that_names_a_live_timer_cancels_it() {
    use crate::supervisor_client::SupervisorClient as _;

    // The id list is the only safe handle: a live id survives to the
    // client call, and the reply line names both the id and the task so
    // the person can tell which row is gone. The call itself is the same
    // `unschedule` the panel's `x` reaches.
    let supervisor = std::sync::Arc::new(aish_supervisor::Supervisor::new());
    supervisor.schedule(aish_supervisor::TimerSpec {
        id: "tm-1".to_string(),
        task: "check the CI".to_string(),
        every_seconds: 600,
        thread: "s3".to_string(),
        next_due: 0,
        kind: aish_supervisor::TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    let client = crate::supervisor_client::InProcessClient::new(
        std::sync::Arc::clone(&supervisor),
        std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
    );
    let timers = vec![timer_row("tm-1", "check the CI")];
    let view = View::from_parts(Vec::new(), 0);
    let raw = r#"{"message":"已经取消","unschedule":["tm-1","tm-1"]}"#;
    let reply = parse_reply_with_board(raw, &view, &timers).expect("parsed");
    assert_eq!(reply.unschedule, vec!["tm-1".to_string()], "deduped");
    assert!(reply.refused.is_empty(), "{:?}", reply.refused);
    let mut lines = Vec::new();
    for id in &reply.unschedule {
        assert!(client.unschedule(id).unwrap(), "the timer was there");
        lines.push(unschedule_line(id, "check the CI"));
    }
    assert!(supervisor.timers().is_empty(), "the timer is gone");
    assert_eq!(lines, vec!["◷ 已取消 tm-1 check the CI".to_string()]);
}

#[test]
fn a_reply_that_names_live_watches_removes_them() {
    use crate::supervisor_client::SupervisorClient as _;

    let supervisor = std::sync::Arc::new(aish_supervisor::Supervisor::new());
    let mut workdisk = watch("work disk");
    workdisk.id = "workdisk".to_string();
    let mut work_a = watch("工作盘占用(a-watch 所在盘)");
    work_a.id = "work-disk-a-watch".to_string();
    supervisor.set_watch(vec![workdisk, work_a]);
    let client = crate::supervisor_client::InProcessClient::new(
        std::sync::Arc::clone(&supervisor),
        std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
    );
    let view = View::from_parts(Vec::new(), 0);
    let raw =
        r#"{"message":"移除这两个监控","unwatch":["work-disk-a-watch","workdisk","workdisk"]}"#;
    let reply = parse_reply_with_board(raw, &view, &[]).expect("parsed");
    assert_eq!(
        reply.unwatch,
        vec!["work-disk-a-watch".to_string(), "workdisk".to_string()],
        "deduped while preserving order"
    );
    assert!(reply.refused.is_empty(), "{:?}", reply.refused);
    let names: std::collections::HashMap<_, _> = supervisor
        .watch()
        .into_iter()
        .map(|watch| (watch.id, watch.name))
        .collect();
    let mut lines = Vec::new();
    for id in &reply.unwatch {
        client.remove_watch(id).expect("live watch is removed");
        let name = names.get(id).map(String::as_str).unwrap_or("");
        lines.push(unwatch_line(id, name));
    }
    assert!(supervisor.watch().is_empty(), "all named monitors are gone");
    assert!(
        lines[0].contains("已移除监控") && lines[0].contains("工作盘占用"),
        "{lines:?}"
    );
    assert!(
        lines[1].contains("已移除监控") && lines[1].contains("work disk"),
        "{lines:?}"
    );

    // An invented id is refused by the same live-set authority rather
    // than printed as removed.
    let error = client.remove_watch("work-disk-ghost").unwrap_err();
    assert!(
        error.to_string().contains("unknown watch"),
        "unknown monitor must be reported: {error}"
    );
}

#[test]
fn the_monitor_list_exposes_ids_for_removal() {
    let mut item = watch("work disk");
    item.id = "workdisk".to_string();
    let rendered = monitor_list(&[item]);
    assert!(
        rendered.contains("workdisk (work disk) = 42%"),
        "the planner needs the id it can name in unwatch: {rendered}"
    );
}

#[test]
fn the_planner_prompt_lists_the_unwatch_action() {
    assert!(
        SYSTEM.contains("unwatch: [\"<watch id>\"]"),
        "planner must know how to remove monitors: {SYSTEM}"
    );
    assert!(
        SYSTEM.contains("never resume, stop, create or message a session to remove one"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("never resume a running, waiting or conversing session"),
        "{SYSTEM}"
    );
}

#[test]
fn an_unknown_timer_id_is_reported_and_leaves_the_schedule_intact() {
    // A hallucinated id must not fail the turn, cancel anything, or pass
    // silently: the live timers stay as they were and CHAT says which id
    // was unknown.
    let view = View::from_parts(Vec::new(), 0);
    let timers = vec![
        timer_row("tm-1", "check the CI"),
        timer_row("tm-2", "rotate the token"),
    ];
    let raw = r#"{"message":"取消","unschedule":["tm-ghost","tm-1","tm-ghost"]}"#;
    let reply = parse_reply_with_board(raw, &view, &timers).expect("parsed");
    assert_eq!(reply.unschedule, vec!["tm-1".to_string()]);
    assert_eq!(
        reply.refused,
        vec!["· 没有 tm-ghost 这个定时任务（现有 2 个）".to_string()]
    );
    assert_eq!(timers.len(), 2, "the live schedule is untouched");
}

#[test]
fn planner_context_lists_every_scheduled_task() {
    // The model can only cancel an id it was shown, so both ids and the
    // person's words have to be in the prompt, between the sessions and
    // the monitors.
    let timers = vec![
        timer_row("tm-1", "check the CI"),
        timer_row("tm-2", "rotate the token"),
    ];
    let view = View::from_parts(Vec::new(), 0);
    let context = planner_context(
        "取消这两个定时任务",
        "",
        &view,
        &[],
        &[],
        &timers,
        "aish",
        "",
    )
    .expect("context");
    assert!(
        context.contains("Scheduled tasks (id · every period · task):"),
        "{context}"
    );
    assert!(
        context.contains("tm-1 · every 10m · check the CI"),
        "{context}"
    );
    assert!(
        context.contains("tm-2 · every 10m · rotate the token"),
        "{context}"
    );
    let sessions = context
        .find("Sessions (id, lifecycle, result card):")
        .unwrap();
    let schedule = context.find("Scheduled tasks").unwrap();
    let monitors = context.find("Active monitors:").unwrap();
    let request = context.find("User request:").unwrap();
    assert!(sessions < schedule && schedule < monitors, "{context}");
    assert!(monitors < request, "{context}");
}

#[test]
fn an_empty_schedule_leaves_the_prompt_without_a_section() {
    // A heading over no rows reads as a failed load, and a board with no
    // timers must not spend a line on an empty list.
    let view = View::from_parts(Vec::new(), 0);
    let context = planner_context("hello", "", &view, &[], &[], &[], "aish", "").expect("context");
    assert!(!context.contains("Scheduled tasks"), "{context}");
    assert!(context.ends_with("User request:\nhello"), "{context}");
}

#[test]
fn a_session_created_with_a_chinese_goal_passes_the_character_budget() {
    // Three bytes per character: a byte budget would refuse a goal the
    // person could legitimately write.
    let goal = "修".repeat(3_000);
    let raw = format!(r#"{{"sessions":[{{"action":"create","goal":"{goal}"}}]}}"#);
    let reply = parse_reply(&raw).expect("parsed");
    assert!(reply.sessions.refusal.is_none(), "{:?}", reply.sessions);
    assert_eq!(reply.sessions.actions.len(), 1);
}

#[test]
fn a_chinese_plan_step_passes_the_character_budget() {
    // The same rule for the other side of a turn: a step prompt and a
    // schedule task are the worker's instructions and the person's words,
    // so they are measured in characters too.
    let prompt = "改".repeat(3_500);
    let raw = format!(
        r#"{{"steps":[{{"id":"a","title":"{title}","prompt":"{prompt}","depends_on":[],"priority":0,"acceptance":["{accept}"]}}]}}"#,
        title = "题".repeat(150),
        accept = "过".repeat(400),
    );
    let reply = parse_reply(&raw).expect("parsed");
    assert_eq!(reply.steps.len(), 1);
    assert_eq!(reply.steps[0].prompt.chars().count(), 3_500);

    // A Chinese schedule task is bounded in characters as well.
    let task = "查".repeat(1_800);
    let raw =
        format!(r#"{{"message":"每小时检查一次","schedule":{{"every":"1h","task":"{task}"}}}}"#);
    let reply = parse_reply(&raw).expect("parsed");
    assert!(reply.schedule.is_some(), "{:?}", reply.refused);
    assert_eq!(reply.schedule.unwrap().task.chars().count(), 1_800);
}

#[test]
fn the_planner_prompt_lists_the_dispatch_ladder() {
    // The model can only route work by naming an agent in a step prompt,
    // and `requested_agent` only honours a name from the real ladder. A
    // prompt that omitted it let the model name `omp` on a machine with no
    // `omp` installed.
    let view = View::from_parts(Vec::new(), 0);
    let context = planner_context(
        "use omp to fix it",
        "",
        &view,
        &[],
        &[],
        &[],
        "claude, omp, aish-exec",
        "",
    )
    .expect("context");
    assert!(
        context.contains(
            "Coding agents available for dispatch (name them in step prompts to route work):"
        ),
        "{context}"
    );
    assert!(context.contains("claude, omp, aish-exec"), "{context}");
    // It sits after the monitors and before the request, so the request is
    // still the last thing the model reads.
    let monitors = context.find("Active monitors:").unwrap();
    let backends = context
        .find("Coding agents available for dispatch")
        .unwrap();
    let request = context.find("User request:").unwrap();
    assert!(monitors < backends && backends < request, "{context}");
}

#[test]
fn an_empty_dispatch_ladder_says_none_explicitly() {
    let view = View::from_parts(Vec::new(), 0);
    let context =
        planner_context("just fix it", "", &view, &[], &[], &[], "", "").expect("context");
    // A blank list would read as "anything goes"; the empty case names the
    // only worker that exists.
    assert!(
        context.contains("(none — use the built-in worker)"),
        "{context}"
    );
    // Whitespace-only is the same case.
    let padded =
        planner_context("just fix it", "", &view, &[], &[], &[], "   ", "").expect("context");
    assert!(
        padded.contains("(none — use the built-in worker)"),
        "{padded}"
    );
}

#[test]
fn the_planner_prompt_lists_sessions_and_the_action_shape() {
    // The prompt names the only actions a model may emit and the wire shape
    // it must use, so a reply that invents a verb is a parse error rather
    // than a silently dropped command.
    assert!(SYSTEM.contains("\"action\":\"resume|stop|delete|query\""));
    // A delete is irreversible, so the prompt has to draw the line the
    // parser and the CHAT line draw: stop is the resumable one, and the
    // model may not turn "cancel that" into a removal.
    assert!(SYSTEM.contains("`delete` removes it for good"), "{SYSTEM}");
    assert!(
        SYSTEM.contains("a request to stop, cancel or pause is a `stop`"),
        "{SYSTEM}"
    );
    assert!(SYSTEM.contains("using only ids listed under Sessions"));
    // It also documents the batch cap the parser enforces and the fact that
    // an over-budget list runs nothing, so a model that needs ten clean-ups
    // splits them instead of losing all ten to a refusal.
    assert!(
        SYSTEM.contains("At most 8 session operations per reply"),
        "{SYSTEM}"
    );
    assert!(SYSTEM.contains("refused whole"), "{SYSTEM}");
    // And the narration rule the validator implements: no prose is required
    // when the reply carries structure, but nothing at all is not an answer.
    assert!(SYSTEM.contains("may leave `message` empty"), "{SYSTEM}");
    assert!(SYSTEM.contains("never send an empty reply"), "{SYSTEM}");
    // The numbers in the prompt are literals (`concat!` only folds
    // literals), so they are tied back to the constants here: a raised cap
    // with a stale prompt would have the model write batches the parser
    // refuses.
    assert!(
        SYSTEM.contains(&format!(
            "At most {} session operations",
            aish_supervisor::hub::MAX_ACTIONS
        )),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains(&format!("At most {MAX_STEPS} steps")),
        "{SYSTEM}"
    );
    // The dependency rule the shipped planner path implements: a reference
    // outside the reply's own steps and the Agenda is dropped and reported
    // rather than failing the plan, so the prompt must name the two legal
    // id spaces *and* say what happens to anything else.
    assert!(
            SYSTEM.contains(
                "Every depends_on entry must be the id of a step in this same reply, or the id of a ticket already on the Agenda"
            ),
            "{SYSTEM}"
        );
    assert!(
        SYSTEM.contains("a reference to anything else is dropped and reported"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("name an Agenda ticket id to run after existing work"),
        "{SYSTEM}"
    );
    // A session id is the mistake the old prompt invited: resumable session
    // ids are visible under Sessions, so the model reached for the one id
    // space that is never a plan node.
    assert!(
        SYSTEM.contains("A session id is never a prerequisite"),
        "{SYSTEM}"
    );
    // The tool names are CLIs, not the OpenMP library: the observed bug was
    // a plan that split "omp" work into OpenMP-parallel steps.
    assert!(
        SYSTEM.contains(
            "Bare omp, codex or claude means that CLI tool — never OpenMP and never a library"
        ),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("put that instruction verbatim as the first line of the step prompt"),
        "{SYSTEM}"
    );
    // The two worker families and their capabilities: the model has to know
    // that the built-in worker is a full agent so it does not reach for an
    // external CLI, and that an external CLI is only named on request.
    assert!(
            SYSTEM.contains("aish is the built-in worker: a full agent with bash, read, write, edit, grep, python and web access")
        );
    assert!(
            SYSTEM.contains("external coding-agent CLIs: full multi-turn coding agents that read, edit and run code themselves")
        );
    assert!(SYSTEM.contains("Name one only when the person named it"));
    let context = planner_context(
        "clean up",
        "",
        &View::from_parts(Vec::new(), 0),
        &[],
        &[aish_supervisor::hub::HubSession {
            id: "tk-s-abc".to_string(),
            title: "fix the parser".to_string(),
            lifecycle: aish_supervisor::hub::SessionLifecycle::Done,
            wait: None,
            goal: "fix the parser".to_string(),
            worker: "aish-exec".to_string(),
            card: None,
            relays: 0,
            ctx_percent: 0,
            updated_at: 0,
        }],
        &[],
        "aish",
        "",
    )
    .expect("context");
    assert!(
        context.contains("tk-s-abc [done] fix the parser"),
        "{context}"
    );
}

#[test]
fn the_session_section_has_its_own_budget() {
    let sessions: Vec<_> = (0..60)
        .map(|n| aish_supervisor::hub::HubSession {
            id: format!("tk-s-{n}"),
            title: "title ".repeat(40),
            lifecycle: aish_supervisor::hub::SessionLifecycle::Idle,
            wait: None,
            goal: String::new(),
            worker: String::new(),
            card: None,
            relays: 0,
            ctx_percent: 0,
            updated_at: 0,
        })
        .collect();
    let rendered = session_list(&sessions);
    assert!(rendered.len() <= MAX_SESSIONS, "{}", rendered.len());
    assert!(!rendered.is_empty());
}
