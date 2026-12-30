use super::*;
use aish_supervisor::stage::Stage;
use aish_supervisor::watch::{WatchItem, WatchKind, WatchOrigin};
use aish_supervisor::{TicketRow, View};

#[test]
fn control_plane_tool_arguments_normalize_one_string_layer() {
    let object = r#"{"message":"ok"}"#;
    assert_eq!(
        tool_arguments_object(&format!("  {object}\n")).unwrap(),
        object
    );

    // Some providers wrap the object in a second JSON string. Accept that
    // one unambiguous layer instead of rejecting a valid decision.
    let wrapped = serde_json::to_string(object).unwrap();
    assert_eq!(tool_arguments_object(&wrapped).unwrap(), object);

    assert!(tool_arguments_object("").unwrap_err().contains("empty"));
    assert!(tool_arguments_object("[]").unwrap_err().contains("array"));
    assert!(tool_arguments_object("\"plain\"")
        .unwrap_err()
        .contains("JSON string"));
    assert!(tool_arguments_object("{broken")
        .unwrap_err()
        .contains("not valid JSON"));
}

/// An archive that records what it was handed, or refuses to.
#[derive(Default)]
struct RecordingArchive {
    calls: parking_lot::Mutex<Vec<(String, Vec<(String, String)>)>>,
    fail: bool,
}

impl ArchiveSink for RecordingArchive {
    fn archive(&self, summary: &str, turns: &[(String, String)]) -> Result<(), String> {
        if self.fail {
            return Err("disk full".to_string());
        }
        self.calls
            .lock()
            .push((summary.to_string(), turns.to_vec()));
        Ok(())
    }
}

fn ticket(id: &str, title: &str, detail: &str) -> TicketRow {
    TicketRow {
        id: id.to_string(),
        title: title.to_string(),
        stage: Stage::Idle,
        retryable: false,
        detail: detail.to_string(),
        question: None,
        thread: String::new(),
        worker: String::new(),
        goal: String::new(),
        acceptance: Vec::new(),
        review_body: String::new(),
        priority: 0,
        started_at: 0,
        blocked_by: String::new(),
        dependency_held: false,
        waiting_on: Vec::new(),
        workdir: String::new(),
    }
}

fn watch(name: &str) -> WatchItem {
    WatchItem {
        id: format!("w-{name}"),
        name: name.to_string(),
        value: 42.0,
        unit: "%".to_string(),
        limit: 90.0,
        above_is_bad: true,
        history: vec![42.0],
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
fn context_keeps_latest_dialogue_and_excludes_worker_output() {
    let mut history = Conversation::default();
    for n in 0..90 {
        history.record("you", &format!("turn-{n}: {}", "答".repeat(380)));
    }
    history.record("worker", "private transcript");
    let recent = history.recent();
    assert!(recent.contains("turn-89:"));
    assert!(!recent.contains("turn-0:"));
    assert!(!recent.contains("private transcript"));
    assert!(
        recent.len() <= MAX_RECENT_TURNS + 8,
        "summary is empty here"
    );
}

/// The dialogue never shows a turn twice, and an archived turn is never
/// still in the prompt.
#[test]
fn a_compressed_turn_leaves_the_prompt_exactly_once() {
    let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut history = Conversation::with_archive(Some(sink));
    for n in 0..6 {
        history.record("you", &format!("unique-{n} {}", "x".repeat(2_000)));
    }
    while let Some(compression) = history.begin_compression() {
        let summary = format!("sum-{}", history.compression_rounds());
        history
            .commit_compression(&compression, &summary)
            .expect("archive accepts");
    }
    let recent = history.recent();
    for n in 0..6 {
        let marker = format!("unique-{n} ");
        let in_prompt = recent.matches(&marker).count();
        assert!(in_prompt <= 1, "{marker} appears {in_prompt} times");
    }
    assert!(!history.needs_compression(), "the loop reached the budget");
}

#[test]
fn percent_reads_the_shared_context_budget() {
    let mut history = Conversation::default();
    assert_eq!(history.percent(), 0);
    // A turn costs its text plus `"you: "` and the newline.
    let turn = 4_000;
    for _ in 0..2 {
        history.record("you", &"x".repeat(turn));
    }
    // 8012 of 16000 bytes: half full, below the trigger.
    assert_eq!(history.percent(), 50);
    assert!(!history.needs_compression());
    history.record("you", &"y".repeat(turn));
    // 12018 bytes: 75%, past the 60% trigger.
    assert_eq!(history.percent(), 75);
    assert!(history.needs_compression());
    // The bar never exceeds the budget's own scale.
    for _ in 0..10 {
        history.record("you", &"z".repeat(MAX_INPUT));
    }
    assert_eq!(history.percent(), 100);
}

#[test]
fn compression_archives_the_original_and_keeps_the_recent_turns() {
    let archive = Arc::new(RecordingArchive::default());
    let sink: Arc<dyn ArchiveSink> = archive.clone();
    let mut history = Conversation::with_archive(Some(sink));
    for n in 0..10 {
        history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
        history.record("sup", &format!("reply-{n} {}", "y".repeat(1_500)));
    }
    assert!(history.needs_compression());
    let before = history.turn_count();
    let compression = history.begin_compression().expect("due at 60%");
    let folded = compression.turns.len();
    let kept = before - folded;
    let folded_bytes: usize = compression
        .turns
        .iter()
        .map(|(speaker, text)| speaker.len() + text.len() + 3)
        .sum();
    assert!(
        folded > 0 && folded_bytes <= MAX_FOLD_BYTES,
        "one summary call's worth: {folded} turns / {folded_bytes} bytes"
    );
    assert!(kept > 0, "the newest turns stay verbatim");
    assert!(
        history.begin_compression().is_some(),
        "begin is a pure read"
    );
    history
        .commit_compression(&compression, "the person asked for ten things")
        .expect("archive accepts");
    assert_eq!(history.turn_count(), kept);
    assert_eq!(history.summary(), "the person asked for ten things");
    assert_eq!(history.compression_rounds(), 1);
    let recent = history.recent();
    assert!(recent.starts_with("summary: the person asked for ten things\n"));
    // The newest turn is always the last of the kept ones.
    assert!(recent.contains("reply-9 "), "the newest turn survives");
    assert!(
        !recent.contains("request-0 "),
        "the folded turn left context"
    );
    let calls = archive.calls.lock();
    assert_eq!(calls.len(), 1);
    let (summary, turns) = &calls[0];
    assert_eq!(summary, "the person asked for ten things");
    assert_eq!(turns.len(), folded, "every folded turn was archived");
    assert_eq!(turns[0].0, "you");
    assert!(turns[0].1.starts_with("request-0 "));
}

#[test]
fn compression_keeps_the_turns_when_the_archive_refuses() {
    let archive = Arc::new(RecordingArchive {
        fail: true,
        ..RecordingArchive::default()
    });
    let sink: Arc<dyn ArchiveSink> = archive;
    let mut history = Conversation::with_archive(Some(sink));
    for n in 0..10 {
        history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
    }
    let before = history.turn_count();
    let compression = history.begin_compression().expect("due at 60%");
    assert_eq!(
        history
            .commit_compression(&compression, "summary")
            .unwrap_err(),
        "disk full"
    );
    assert_eq!(history.turn_count(), before, "no turn is lost");
    assert!(history.summary().is_empty());
    assert!(
        history.needs_compression(),
        "still over budget, so the next round retries"
    );
}

#[test]
fn compression_requires_a_usable_summary() {
    let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut history = Conversation::with_archive(Some(sink));
    for n in 0..10 {
        history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
    }
    let compression = history.begin_compression().expect("due at 60%");
    assert!(history.commit_compression(&compression, "   ").is_err());
    assert!(history.commit_compression(&compression, "ok").is_ok());
}

#[test]
fn compression_needs_an_archive() {
    let mut history = Conversation::default();
    for n in 0..10 {
        history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
    }
    assert!(history.needs_compression(), "the budget is exceeded");
    assert!(
        history.begin_compression().is_none(),
        "no archive, so no round is worth a model call"
    );
    let before = history.turn_count();
    // A round handed in from elsewhere is still refused: the archive
    // write is the gate, not the caller's optimism.
    let compression = Compression {
        previous: String::new(),
        turns: vec![("you".to_string(), "request-0".to_string())],
    };
    assert!(history
        .commit_compression(&compression, "summary")
        .unwrap_err()
        .contains("no archive"));
    assert_eq!(history.turn_count(), before);
    assert!(history.summary().is_empty());
}

#[test]
fn commit_compression_survives_a_turn_arriving_mid_round() {
    let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut history = Conversation::with_archive(Some(sink));
    for n in 0..10 {
        history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
    }
    let compression = history.begin_compression().expect("due at 60%");
    let kept = history.turn_count() - compression.turns.len();
    // A reply lands while the summary round is on the reactor.
    history.record("sup", "late answer");
    history
        .commit_compression(&compression, "ten requests")
        .unwrap();
    let recent = history.recent();
    assert!(recent.contains("late answer"), "the new turn survived");
    assert_eq!(history.turn_count(), kept + 1);
}

#[test]
fn a_two_turn_dialogue_can_still_shrink() {
    let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut history = Conversation::with_archive(Some(sink));
    history.record("you", &"x".repeat(MAX_INPUT));
    history.record("sup", &"y".repeat(MAX_INPUT));
    assert!(history.needs_compression());
    let compression = history.begin_compression().expect("the oldest folds");
    // Two `MAX_INPUT` turns overflow one summary call's input, so this
    // round folds the oldest and keeps the newest.
    assert_eq!(compression.turns.len(), 1);
    assert_eq!(history.turn_count(), 2, "begin does not remove anything");
    history
        .commit_compression(&compression, "one exchange")
        .unwrap();
    assert_eq!(history.turn_count(), 1, "the newest turn survives");
    assert!(!history.needs_compression());
}

#[test]
fn a_reset_lets_the_dialogue_compress_again_after_a_session_switch() {
    // Regression for the trap a naive `*self = Self::default()` would set:
    // dropping the archive would leave the meter above the trigger with no
    // round able to move it, and `recent()` would then cut the oldest turns
    // without archiving them.
    let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut history = Conversation::with_archive(Some(sink));
    // `record` caps one turn at `MAX_INPUT`, so the trigger needs two.
    history.record("you", &"x".repeat(MAX_INPUT));
    history.record("sup", &"x".repeat(MAX_INPUT));
    assert!(history.needs_compression());
    history.reset();
    // New session, same archive: a dialogue that grows again can still be
    // folded, and nothing is left over from the previous session.
    history.record("you", &"y".repeat(MAX_INPUT));
    history.record("sup", &"y".repeat(MAX_INPUT));
    assert!(history.needs_compression());
    assert!(history.begin_compression().is_some());
}

#[test]
fn a_turn_too_large_for_one_summary_call_is_never_folded() {
    // Unreachable through `record` (which caps a turn at `MAX_INPUT`), so
    // the invariant is pinned at the queue level: a turn bigger than one
    // summary call's input stays in context instead of being archived by a
    // summary that never read it.
    let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut history = Conversation::with_archive(Some(sink));
    history
        .turns
        .push_back(("you".to_string(), "x".repeat(MAX_FOLD_BYTES + 1)));
    history.record("sup", "short reply");
    history.recount();
    assert!(history.needs_compression());
    assert!(
        history.begin_compression().is_none(),
        "nothing fits one call, so no round is worth a model call"
    );
}

#[test]
fn a_store_with_entries_adds_one_memory_section_between_dialogue_and_agenda() {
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
    let view = View::from_parts(Vec::new(), 0);
    let context = planner_context(
        "keep going",
        "you: older\n",
        &view,
        &[],
        &[],
        &[],
        "aish",
        &block,
    )
    .expect("context");

    assert!(context.contains("<supervisor-memory>"), "{context}");
    assert!(
        context.contains(aish_supervisor::memory::SECTION_HEADER),
        "{context}"
    );
    assert!(
        context.contains("[pref] (person) prefers short diffs"),
        "{context}"
    );
    // Exactly one section, and it sits between the dialogue and the agenda.
    assert_eq!(context.matches("<supervisor-memory>").count(), 1);
    let dialogue = context.find("Recent supervisor conversation").unwrap();
    let memory_at = context
        .find(aish_supervisor::memory::SECTION_HEADER)
        .unwrap();
    let agenda = context.find("Agenda and result summaries").unwrap();
    assert!(dialogue < memory_at && memory_at < agenda, "{context}");
}

#[test]
fn an_empty_memory_block_leaves_the_prompt_unchanged() {
    let view = View::from_parts(Vec::new(), 0);
    let with_empty = planner_context(
        "keep going",
        "you: older\n",
        &view,
        &[],
        &[],
        &[],
        "aish",
        "",
    )
    .expect("context");
    assert!(
        !with_empty.contains(aish_supervisor::memory::SECTION_HEADER),
        "{with_empty}"
    );
    assert!(!with_empty.contains("<supervisor-memory>"), "{with_empty}");
}

#[test]
fn a_reset_clears_the_dialogue_and_keeps_the_archive() {
    let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut history = Conversation::with_archive(Some(sink));
    history.record("you", "ALPHA-SECRET-BUDGET");
    history.record("sup", "noted");
    assert!(history.has_archive());

    history.reset();

    assert_eq!(history.turn_count(), 0);
    assert_eq!(history.bytes, 0);
    assert_eq!(history.compression_rounds(), 0);
    assert!(history.summary().is_empty());
    assert!(history.recent().is_empty(), "{}", history.recent());
    // The archive survives: without it the conversation could never
    // compress again, and the next `recent()` would truncate silently.
    assert!(history.has_archive());
}

#[test]
fn planner_context_names_the_request_once() {
    // `respond` builds this context; the assembly is what must not repeat
    // the request, so it is exercised directly.
    let mut history = Conversation::default();
    history.record("you", "older question");
    history.record("sup", "older answer");
    // The caller recorded the request before reading `recent`: the
    // context builder strips the duplicate.
    history.record("you", "rotate the token");
    let recent = history.recent();
    let view = View::from_parts(Vec::new(), 0);
    let context = planner_context(
        "rotate the token",
        &recent,
        &view,
        &[],
        &[],
        &[],
        "aish",
        "",
    )
    .unwrap();
    assert_eq!(context.matches("rotate the token").count(), 1);
    assert!(context.contains("older question"));

    // The documented order (read, then record) needs no stripping.
    let mut history = Conversation::default();
    history.record("you", "rotate the token");
    let without =
        planner_context("rotate the token", "", &view, &[], &[], &[], "aish", "").unwrap();
    assert_eq!(without.matches("rotate the token").count(), 1);
    assert_eq!(history.turn_count(), 1);
}

#[test]
fn history_messages_keep_real_roles_and_a_versioned_summary() {
    let archive: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
    let mut conversation = Conversation::with_archive(Some(archive));
    conversation.record("you", "first");
    conversation.record("sup", "one");

    let before = conversation.history_messages();
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].role, "user");
    assert_eq!(before[1].role, "assistant");

    // Install a summary exactly as a completed compression would.
    let folded = vec![("you".to_string(), "first".to_string())];
    conversation
        .commit_compression(
            &Compression {
                previous: String::new(),
                turns: folded.clone(),
            },
            "the person asked for first",
        )
        .expect("archive accepted the fold");

    assert_eq!(conversation.summary_version(), 1);
    let after = conversation.history_messages();
    assert_eq!(after[0].role, "system");
    let summary = after[0]
        .content
        .as_ref()
        .and_then(|content| content.to_text())
        .expect("summary text");
    assert!(
        summary.contains("<rolling-summary version=\"1\">"),
        "{summary}"
    );
    assert!(summary.contains("the person asked for first"), "{summary}");
    // The folded turn is gone; the surviving assistant turn keeps its role.
    assert_eq!(after.len(), 2);
    assert_eq!(after[1].role, "assistant");
}

#[test]
fn planner_messages_put_state_and_request_in_separate_parts() {
    let history = vec![
        ChatMessage::user("older question"),
        ChatMessage::assistant("older answer"),
    ];
    let user = planner_user_message("rotate the token", "Agenda:\ntk-1 [Idle]");
    let messages = planner_messages(&history, user);
    assert_eq!(messages.len(), 4, "system + history + current turn");
    assert_eq!(messages[0].role, "system");
    assert_eq!(messages[1].role, "user");
    assert_eq!(messages[2].role, "assistant");
    assert_eq!(messages[3].role, "user");

    let parts = match messages[3].content.as_ref().expect("current content") {
        MessageContent::Blocks(parts) => parts,
        other => panic!("expected state/request blocks, got {other:?}"),
    };
    assert_eq!(parts.len(), 2, "state and request are distinct parts");
    let state = match &parts[0] {
        ContentBlock::Text { text } => text,
        other => panic!("expected text state, got {other:?}"),
    };
    let request = match &parts[1] {
        ContentBlock::Text { text } => text,
        other => panic!("expected text request, got {other:?}"),
    };
    assert!(state.starts_with("<state>"), "{state}");
    assert!(state.contains("Agenda:"), "{state}");
    assert!(request.starts_with("<request>"), "{request}");
    assert!(request.contains("rotate the token"), "{request}");
    assert!(
        !request.contains("older question"),
        "history stays out of the request"
    );
}

fn text_of(message: &ChatMessage) -> String {
    message
        .content
        .as_ref()
        .and_then(|content| content.to_text())
        .unwrap_or_default()
}

#[test]
fn history_keeps_the_canonical_trace_and_not_the_state() {
    let mut conversation = Conversation::default();
    conversation.record("you", "first");
    let call = ToolCall {
        id: "call-1".into(),
        name: SUPERVISOR_TOOL.into(),
        arguments: "{}".into(),
        provider_metadata: None,
    };
    let reply = Reply {
        message: "one".into(),
        steps: Vec::new(),
        watches: Vec::new(),
        remember: Vec::new(),
        sessions: Default::default(),
        schedule: None,
        unschedule: Vec::new(),
        unwatch: Vec::new(),
        refused: Vec::new(),
        ignored_deps: Vec::new(),
    };
    conversation.record_tool_messages(vec![
        assistant_tool_message(&call),
        tool_success_message(&call, &reply),
    ]);
    conversation.record("sup", "one");

    let history = conversation.history_messages();
    assert_eq!(
        history
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "assistant", "tool", "assistant"],
        "the canonical ReAct trace is replayed"
    );
    assert!(
        history
            .iter()
            .all(|message| !text_of(message).contains("<state>")),
        "the live state is not persisted into history"
    );

    let user2 = planner_user_message("second", "Agenda:\ntk-2 [Idle]");
    let turn2 = planner_messages(&history, user2);
    let current = turn2.last().expect("current turn");
    assert!(text_of(current).contains("tk-2"));
    assert!(text_of(current).contains("<request>"));
    assert!(
        turn2[..turn2.len() - 1]
            .iter()
            .all(|message| !text_of(message).contains("<state>")),
        "only the current turn carries an observation"
    );
}

#[test]
fn display_only_lines_stay_out_of_the_wire_history() {
    let mut conversation = Conversation::default();
    conversation.record("you", "question");
    conversation.record_display("sup", "human line");
    assert_eq!(conversation.turn_count(), 2);
    assert!(conversation.recent().contains("human line"));
    let history = conversation.history_messages();
    assert_eq!(
        history
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user"],
        "a host display line is not replayed to the model"
    );
}

#[test]
fn the_applications_outcome_replaces_the_generic_tool_ack() {
    let mut conversation = Conversation::default();
    conversation.record("you", "run it");
    let call = ToolCall {
        id: "call-1".into(),
        name: SUPERVISOR_TOOL.into(),
        arguments: r#"{"message":"on it","steps":[]}"#.into(),
        provider_metadata: None,
    };
    let reply = Reply {
        message: "on it".into(),
        steps: Vec::new(),
        watches: Vec::new(),
        remember: Vec::new(),
        sessions: Default::default(),
        schedule: None,
        unschedule: Vec::new(),
        unwatch: Vec::new(),
        refused: Vec::new(),
        ignored_deps: Vec::new(),
    };
    let mut transcript = vec![
        assistant_tool_message(&call),
        tool_success_message(&call, &reply),
    ];
    let actual = planner_tool_result(&reply, &["新增 1 项议程".into()], &["tk-1".into()], 0, &[]);
    transcript.last_mut().expect("tool result").content = Some(MessageContent::Text(actual));
    conversation.record_tool_messages(transcript);
    conversation.record_display("sup", &reply.message);

    let history = conversation.history_messages();
    assert_eq!(
        history
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "assistant", "tool"],
        "the human line lives in the tool call, not a second assistant message"
    );
    let tool_result = text_of(history.last().expect("tool result"));
    assert!(tool_result.contains("\"ok\":true"), "{tool_result}");
    assert!(
        tool_result.contains("\"created\":[\"tk-1\"]"),
        "{tool_result}"
    );
    assert!(conversation.recent().contains("on it"));
}

#[test]
fn planner_tool_result_reports_application_outcome() {
    let reply = Reply {
        message: "one".into(),
        steps: Vec::new(),
        watches: Vec::new(),
        remember: Vec::new(),
        sessions: Default::default(),
        schedule: None,
        unschedule: Vec::new(),
        unwatch: Vec::new(),
        refused: Vec::new(),
        ignored_deps: Vec::new(),
    };
    let ok = planner_tool_result(&reply, &["新增 1 项议程".into()], &["tk-1".into()], 0, &[]);
    let value: serde_json::Value = serde_json::from_str(&ok).expect("result JSON");
    assert_eq!(value["ok"], true);
    assert_eq!(value["created"][0], "tk-1");
    assert_eq!(value["results"][0], "新增 1 项议程");

    let failed = planner_tool_result(&reply, &["提交失败：x".into()], &[], 0, &[]);
    let value: serde_json::Value = serde_json::from_str(&failed).expect("result JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["results"][0], "提交失败：x");
}

#[test]
fn planner_tool_result_counts_saved_remember_entries_and_surfaces_errors() {
    let reply = Reply {
        message: "noted".into(),
        steps: Vec::new(),
        watches: Vec::new(),
        remember: vec![
            aish_supervisor::memory::MemoryDraft {
                kind: aish_supervisor::memory::MemoryKind::Focus,
                text: "watch api on prod".into(),
            },
            aish_supervisor::memory::MemoryDraft {
                kind: aish_supervisor::memory::MemoryKind::Preference,
                text: "prefer short diffs".into(),
            },
        ],
        sessions: Default::default(),
        schedule: None,
        unschedule: Vec::new(),
        unwatch: Vec::new(),
        refused: Vec::new(),
        ignored_deps: Vec::new(),
    };
    let saved = planner_tool_result(&reply, &[], &[], 1, &[]);
    let value: serde_json::Value = serde_json::from_str(&saved).expect("result JSON");
    assert_eq!(value["ok"], true);
    assert_eq!(
        value["remember"], 1,
        "the count is saved entries, not input drafts"
    );
    assert_eq!(value["errors"].as_array().map(Vec::len), Some(0));

    let failed = planner_tool_result(
        &reply,
        &["记忆保存失败：disk full".into()],
        &[],
        1,
        &["disk full".into()],
    );
    let value: serde_json::Value = serde_json::from_str(&failed).expect("result JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["remember"], 1);
    assert_eq!(value["errors"][0], "disk full");
}

#[test]
fn large_tool_results_count_toward_the_context_budget() {
    let mut conversation = Conversation::default();
    for n in 0..6 {
        conversation.record("you", &format!("ask {n}"));
        conversation
            .record_tool_messages(vec![ChatMessage::tool_result("call-1", "s".repeat(2_000))]);
        conversation.record("sup", "ok");
    }
    // The raw dialogue is a few hundred bytes, but the tool results are
    // what fill the model window.
    assert!(
        conversation.needs_compression(),
        "wire tool results must count toward the context budget"
    );
    assert!(conversation.percent() >= COMPRESS_AT_PERCENT as u8);
}

#[test]
fn supervisor_tool_schema_carries_the_decision_contract() {
    let tool = supervisor_tool();
    assert_eq!(tool.function.name, SUPERVISOR_TOOL);
    let properties = &tool.function.parameters["properties"];
    assert_eq!(properties["steps"]["maxItems"], MAX_STEPS);
    assert_eq!(properties["sessions"]["maxItems"], 8);
    let kinds = properties["watches"]["items"]["properties"]["spec"]["properties"]["kind"]["enum"]
        .as_array()
        .expect("watch kind enum");
    for kind in [
        "disk",
        "load",
        "memory",
        "failed_units",
        "command_failures",
        "work_disk",
        "command",
    ] {
        assert!(kinds.iter().any(|value| value == kind), "missing {kind}");
    }
    assert_eq!(
        properties["watches"]["items"]["properties"]["spec"]["properties"]["interval_secs"]
            ["minimum"],
        5
    );
    assert_eq!(
        properties["remember"]["items"]["properties"]["kind"]["enum"][2],
        "focus"
    );
    let step = &properties["steps"]["items"];
    assert!(step["required"]
        .as_array()
        .is_some_and(|required| required.iter().any(|key| key == "prompt")));
}

#[test]
fn only_a_bad_request_that_names_tools_counts_as_a_tool_rejection() {
    assert!(is_tool_rejection("API error 400: unknown field `tools`"));
    assert!(is_tool_rejection(
        "API error 422: tool_choice not permitted"
    ));
    assert!(is_tool_rejection(
        "API error 400: function calling is not supported"
    ));
    assert!(!is_tool_rejection("API error 500: server error"));
    assert!(!is_tool_rejection("API error 400: context length exceeded"));
}

#[test]
fn state_budget_drops_low_priority_sections_first() {
    let sections = vec![
        ("Agenda", "a".repeat(9_000), 5u8),
        ("Active monitors", "m".repeat(2_000), 2u8),
    ];
    let keep = fit_sections(&sections, MAX_STATE);
    assert!(keep[0], "the agenda survives");
    assert!(!keep[1], "monitors are dropped to fit the budget");

    let sections = vec![
        ("Supervisor memory", String::new(), 5u8),
        ("Active monitors", "m".repeat(20_000), 2u8),
    ];
    let keep = fit_sections(&sections, MAX_STATE);
    assert!(keep[0], "an empty section costs nothing");
    assert!(!keep[1], "an oversized monitor block is dropped");
}

#[test]
fn planner_agenda_includes_existing_acceptance_criteria() {
    let mut row = ticket("tk-criteria", "verify", "done");
    row.acceptance = vec!["all rows are present".into()];
    let agenda = agenda(&View::from_parts(vec![row], 0));
    assert!(agenda.contains("acceptance: all rows are present"));
}
#[test]
fn agenda_and_monitors_have_independent_budgets() {
    let rows: Vec<_> = (0..40)
        .map(|n| {
            ticket(
                &format!("t{n}"),
                &"title ".repeat(40),
                &"detail ".repeat(80),
            )
        })
        .collect();
    let view = View::from_parts(rows, 0);
    let rendered = agenda(&view);
    assert!(rendered.len() <= MAX_AGENDA);
    assert!(!rendered.is_empty());

    let watches: Vec<_> = (0..40).map(|_| watch(&"name ".repeat(30))).collect();
    let rendered = monitor_list(&watches);
    assert!(rendered.len() <= MAX_WATCH);
    assert!(!rendered.is_empty());
}

#[test]
fn a_planner_reply_accepts_ordered_watches_and_focus_memory() {
    let raw = r#"{
            "message":"I will watch the service and host",
            "watches":[
                {"spec":{"id":"http","name":"api http","kind":"command","command":"printf 200","limit":500,"priority":5},"why":"watch api status"},
                {"spec":{"id":"disk","name":"disk /","kind":"disk","limit":90,"priority":1},"why":"disk fills"}
            ],
            "remember":[
                {"kind":"focus","text":"watch project api on prod host"},
                {"kind":"environment","text":"prod api listens on port 8443"}
            ]
        }"#;
    let reply = parse_reply(raw).expect("parsed");
    assert_eq!(reply.watches.len(), 2);
    assert_eq!(reply.watches[0].spec.kind, WatchKind::Command);
    assert_eq!(reply.watches[0].spec.priority, 5);
    assert_eq!(reply.watches[1].spec.id, "disk");
    assert_eq!(reply.remember.len(), 2);
    assert_eq!(
        reply.remember[0].kind,
        aish_supervisor::memory::MemoryKind::Focus
    );

    // Older replies used the singular `watch` key. It must still parse
    // into the same proposals instead of being silently dropped as an
    // unknown field.
    let legacy = raw.replace("\"watches\":", "\"watch\":");
    let legacy_reply = parse_reply(&legacy).expect("legacy watch key still parses");
    assert_eq!(legacy_reply.watches.len(), 2);
    assert_eq!(legacy_reply.watches[0].spec.id, "http");
    let legacy_object = r#"{
            "message":"watch one",
            "watch":{"spec":{"id":"disk","name":"disk /","kind":"disk","limit":90},"why":"disk fills"}
        }"#;
    let parsed = parse_reply(legacy_object).expect("legacy single watch object parses");
    assert_eq!(parsed.watches.len(), 1);
    assert_eq!(parsed.watches[0].spec.id, "disk");
    let no_watch = parse_reply(r#"{"message":"ok","watch":null}"#)
        .expect("legacy null watch parses as no proposal");
    assert!(no_watch.watches.is_empty());

    // Too many watches or non-model-writable memory kinds fail the turn cleanly.
    let too_many = format!(
        r#"{{"message":"x","watches":[{}]}}"#,
        (0..=MAX_WATCH_PROPOSALS)
            .map(|n| format!(
                r#"{{"spec":{{"id":"w{n}","name":"w","kind":"disk","limit":90}},"why":"x"}}"#
            ))
            .collect::<Vec<_>>()
            .join(",")
    );
    assert!(parse_reply(&too_many).is_err());
    let invalid_memory =
        r#"{"message":"x","remember":[{"kind":"task","text":"claiming a finished task"}]}"#;
    assert!(parse_reply(invalid_memory).is_err());
}

#[test]
fn the_prompt_example_parses_as_a_watch_proposal() {
    use std::str::FromStr as _;

    // The example is read back out of the prompt itself, so a doc example
    // that stops parsing fails here rather than in a model's reply.
    let example = SYSTEM
        .split("with the spec shaped like ")
        .nth(1)
        .and_then(|rest| rest.split(". Supported kinds").next())
        .expect("the prompt documents a watch example");
    let proposal: WatchProposal = serde_json::from_str(example).unwrap();
    proposal.spec.validate().unwrap();
    assert_eq!(proposal.spec.kind, WatchKind::Disk);
    assert_eq!(proposal.spec.limit, 90.0);
    assert!(!proposal.why.trim().is_empty());

    // Every advertised kind is on the wire as a unit variant, including
    // the work-root disk.
    for kind in WatchKind::ALL {
        assert!(SYSTEM.contains(kind.as_str()), "{kind} is advertised");
        let json = format!(
            r#"{{"spec":{{"id":"id","name":"name","kind":"{}","limit":1}},"why":"why"}}"#,
            kind.as_str()
        );
        let parsed: WatchProposal = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.spec.kind, kind);
    }
    // An invented probe never deserializes into a spec.
    assert!(serde_json::from_str::<WatchProposal>(
        r#"{"spec":{"id":"x","name":"x","kind":"http_probe","limit":1},"why":"why"}"#
    )
    .is_err());
    assert!(WatchKind::from_str("work_disk").is_ok());
}

#[test]
fn checked_summary_bounds_the_round() {
    assert_eq!(checked_summary("  ok  ").unwrap(), "ok");
    assert!(checked_summary("").is_err());
    assert!(checked_summary(&"x".repeat(MAX_SUMMARY + 1)).is_err());
    assert_eq!(
        checked_summary(&"x".repeat(MAX_SUMMARY)).unwrap().len(),
        MAX_SUMMARY
    );
}

#[test]
fn compression_transcript_is_bounded() {
    let compression = Compression {
        previous: String::new(),
        turns: (0..20)
            .map(|n| ("you".to_string(), format!("{n}: {}", "x".repeat(1_000))))
            .collect(),
    };
    let transcript = compression.transcript();
    assert!(transcript.len() <= MAX_RECENT_TURNS);
    assert!(transcript.starts_with("you: 0: "));
}

fn schedule(every: &str, kind: Option<&str>, task: &str) -> ModelSchedule {
    ModelSchedule {
        every: every.to_string(),
        at: String::new(),
        kind: kind.map(str::to_string),
        task: task.to_string(),
        acceptance: Vec::new(),
    }
}

fn timer_row(id: &str, task: &str) -> ScheduledRow {
    ScheduledRow {
        id: id.to_string(),
        task: task.to_string(),
        kind: aish_supervisor::TimerKind::Goal,
        period: "10m".to_string(),
        due_in: 42,
        thread: "s3".to_string(),
        once: false,
        runs: 0,
        last_run: String::new(),
    }
}

#[test]
fn a_schedule_without_recurring_intent_is_refused() {
    // The person said "check the CI", not "check it every 30 minutes". A
    // model that schedules anyway would bill forever from one sentence.
    let refused = parse_schedule_request(&schedule("30m", None, "check the CI"), "check the CI");
    assert!(refused.is_err(), "{refused:?}");
    assert!(refused.unwrap_err().contains("recurring"));
}

#[test]
fn an_explicit_recurring_request_is_accepted() {
    let request = parse_schedule_request(
        &schedule("30m", Some("goal"), "check the CI"),
        "every 30 minutes check the CI",
    )
    .expect("explicit intent");
    assert_eq!(request.cadence, Cadence::Every { seconds: 1_800 });
    assert_eq!(request.kind, aish_supervisor::TimerKind::Goal);
    assert_eq!(request.task, "check the CI");
}

#[test]
fn a_period_outside_the_allowed_range_is_refused() {
    // One second would fire on every pass; a year would never fire.
    assert!(parse_schedule_request(&schedule("1s", None, "x"), "every 1s x").is_err());
    assert!(parse_schedule_request(&schedule("365d", None, "x"), "every year x").is_err());
    // The floor and ceiling themselves are accepted.
    assert!(parse_schedule_request(&schedule("30s", None, "x"), "every 30s x").is_ok());
}

#[test]
fn schedule_periods_parse_with_and_without_units() {
    assert_eq!(parse_schedule_period("30s"), Some(30));
    assert_eq!(parse_schedule_period("30"), Some(30));
    assert_eq!(parse_schedule_period("5m"), Some(300));
    assert_eq!(parse_schedule_period("2h"), Some(7_200));
    assert_eq!(parse_schedule_period("1d"), Some(86_400));
    assert_eq!(parse_schedule_period(""), None);
    assert_eq!(parse_schedule_period("xm"), None);
}

#[test]
fn an_unknown_schedule_kind_is_refused() {
    let refused = parse_schedule_request(
        &schedule("30m", Some("explode"), "check"),
        "every 30m check",
    );
    assert!(refused.is_err());
}

#[test]
fn the_planner_prompt_documents_the_schedule_field() {
    // The example must be the wire shape the parser reads, or the model
    // writes a field that is silently dropped.
    assert!(SYSTEM.contains(r#"schedule: {"every":"30m""#), "{SYSTEM}");
}

/// The supervisor is a dispatcher, not a worker. Without this the planner
/// planned its own probes and verification steps: the person's three-line
/// request became "probe OpenMP, write the file, verify it", and the probe
/// ticket then froze the two behind it.
#[test]
fn the_planner_prompt_states_the_dispatcher_identity() {
    assert!(
            SYSTEM.contains("You are the user's supervisor in an AI shell: a dispatcher and a reviewer, never an executor."),
            "{SYSTEM}"
        );
    assert!(
        SYSTEM.contains("You have no shell, no file access and no way to probe a machine"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains(
            "the only way any work happens is a step you hand to a worker or to an external agent"
        ),
        "{SYSTEM}"
    );
    assert!(
            SYSTEM.contains("You decide who does the work, in what order it runs, and whether the result that comes back is acceptable"),
            "{SYSTEM}"
        );
}

/// One agent, one turn, one step. The split into probe/write/verify steps is
/// what turned a trivial hello task into three chained tickets.
#[test]
fn the_planner_prompt_requires_the_fewest_steps() {
    assert!(
            SYSTEM.contains("Use the fewest steps that get the work done: a task one agent finishes in one turn is exactly ONE step."),
            "{SYSTEM}"
        );
    assert!(
        SYSTEM.contains("Split only for genuinely different owners or workspaces"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("Naming a coding tool and a small task means exactly one step"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("never split one agent's small job into probe, write and verify steps"),
        "{SYSTEM}"
    );
}

/// A worker gets no conversation and no sibling step, so a prompt that says
/// "依 据上游探测结论" cannot be carried out. The prompt has to say so, and to
/// restate what a step needs.
#[test]
fn the_planner_prompt_requires_self_contained_step_prompts() {
    assert!(
        SYSTEM.contains("Every step prompt must be self-contained"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("the worker sees no conversation, no sibling step and no other ticket"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("Never write \"based on the previous conclusion\", \"continue the plan\""),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("restate every fact and path the step needs"),
        "{SYSTEM}"
    );
}

/// Acceptance criteria must be satisfiable from a bounded card. The incident
/// demanded "report.md 内联了 mkdir/ls … 每组注明 return_code", which a 775-byte
/// card can never satisfy; the prompt now forbids exactly that shape.
#[test]
fn the_planner_prompt_requires_outcome_only_acceptance() {
    assert!(
            SYSTEM.contains("Write each acceptance criterion as a verifiable OUTCOME about the work in the workspace"),
            "{SYSTEM}"
        );
    assert!(
        SYSTEM.contains("not merely a statement that the result card says so"),
        "{SYSTEM}"
    );
    assert!(
        SYSTEM.contains("Do not start a workspace-outcome criterion with 'the result card says'"),
        "{SYSTEM}"
    );
    assert!(
            SYSTEM.contains("a concrete result value, the path of a saved artifact, a test command with its numeric pass/fail outcome"),
            "{SYSTEM}"
        );
    assert!(
            SYSTEM.contains("never require the inline raw output of a command, a file's full contents or a verbatim quote in the report"),
            "{SYSTEM}"
        );
    assert!(
            SYSTEM.contains(
                "A criterion that cannot be judged from the result card plus the files and commands it names is badly written"
            ),
            "{SYSTEM}"
        );
}

#[test]
fn the_planner_prompt_preserves_the_working_directory_for_the_dispatcher() {
    assert!(SYSTEM.contains("工作目录：\"<absolute path>\""), "{SYSTEM}");
    assert!(
        SYSTEM.contains("the dispatcher reads that line to set the worker's current directory"),
        "{SYSTEM}"
    );
}

mod parse;
