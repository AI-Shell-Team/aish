use super::*;

/// Upper bound on one CHAT line naming a delivered card.
///
/// A card is bounded at 12 KiB, which is right for a report and far too long
/// for a notice: the line is cut here so the ring stays readable and one
/// report's opening paragraph cannot push everything else off the screen.
pub const DELIVERED_LINE_MAX_BYTES: usize = 600;

/// How much of a card's first line one CHAT line may spend.
pub(super) const DELIVERED_SUMMARY_MAX_BYTES: usize = 200;

/// The CHAT line for a card the review allowance could not judge.
///
/// Both front ends post this — the panel (`Hooks::maybe_review`) and the
/// resident daemon (`DaemonReview::report_exhaustion`) — because the two must
/// word the same fact the same way: the work is delivered, nobody reviewed
/// it, and this is what it produced. A second copy of the format would drift
/// the moment one side gained a field.
pub fn delivered_line(title: &str, card: &str, artifacts: &[String]) -> String {
    let summary =
        aish_supervisor::card::ResultCard::chat_headline(card, DELIVERED_SUMMARY_MAX_BYTES);
    let summary = if summary.is_empty() {
        // A card with no text still delivered *something*; saying so beats a
        // line that ends on a colon and reads as truncated.
        "无文字摘要".to_string()
    } else {
        summary
    };
    let prefix = format!("✓ {} 已交付（未复核）：", title.trim());
    let clause = artifact_clause(artifacts);
    // The summary is cut, not the paths: a line that lost its artifacts would
    // hide exactly what the person needs to open.
    let room = DELIVERED_LINE_MAX_BYTES
        .saturating_sub(prefix.len() + clause.len())
        .min(DELIVERED_SUMMARY_MAX_BYTES);
    let line = format!("{prefix}{}{clause}", clip_bytes(&summary, room));
    clip_bytes(&line, DELIVERED_LINE_MAX_BYTES)
}

/// The cards a spent allowance should settle, in display order.
///
/// [`ReviewLedger::pending_events`] answers "what would a review act on"; this
/// narrows it to the cards the ledger would still have reviewed *if it had
/// budget*. A ticket past its per-ticket cap, or a generation deep enough that
/// nobody but the person reviews it, was never going to buy a round — settling
/// it here would end work the policy deliberately left open, which is not what
/// "the allowance ran out" means.
pub fn deliverable_on_exhaustion(
    ledger: &crate::board_review::ReviewLedger,
    view: &aish_supervisor::View,
) -> Vec<crate::board_review::ReviewEvent> {
    if !ledger.exhausted() {
        return Vec::new();
    }
    let budget = ledger.budget();
    ledger
        .pending_events(view)
        .filter(|event| event.generation <= budget.max_generation)
        .filter(|event| ledger.ticket_rounds(&event.ticket) < budget.max_per_ticket)
        .collect()
}

/// The one line that closes a delivery pass, so the count is visible without
/// reading every card above it.
pub fn delivered_summary_line(delivered: usize) -> String {
    format!("✓ 已交付 {delivered} 项（未复核），卡片已收尾")
}

/// A one-shot report latch for the spent review allowance.
///
/// The first sweep that settles cards says so in CHAT; later ticks still run
/// the actions (a transient failure recovers on its own) but stay silent, so a
/// lasting failure cannot post the same line twice a second.
#[derive(Debug, Default)]
pub(super) struct ReportOnce(bool);

impl ReportOnce {
    /// `true` for the first caller, `false` for every caller after it.
    pub(super) fn claim(&mut self) -> bool {
        let first = !self.0;
        self.0 = true;
        first
    }
}

/// The side effects one spent-allowance sweep performs.
///
/// A trait rather than closures so a test can drive the sweep with a fake and
/// see the one thing that matters to the board: whether a ticket changed and
/// the save ran exactly once.
pub(super) trait DeliverySink {
    fn stop(&mut self, ticket: &str) -> Result<(), String>;
    fn accept(&mut self, ticket: &str) -> Result<(), String>;
    fn note(&mut self, line: String);
    /// Save the state the sweep just changed.
    fn persist(&mut self);
}

/// Settle the cards a spent allowance left behind.
///
/// `report` is false once the sweep has already said its piece: the actions
/// still run, but the CHAT lines are not repeated. A pass that changed a
/// ticket persists once, after the whole sweep, so a multi-card pass rewrites
/// the store once instead of once per card.
pub(super) fn settle_deliverables(
    pending: &[crate::board_review::ReviewEvent],
    artifacts: &std::collections::HashMap<String, Vec<String>>,
    report: bool,
    sink: &mut dyn DeliverySink,
) {
    let mut delivered = 0usize;
    let mut changed = false;
    for event in pending {
        if event.card_is_budget_notice() {
            match sink.stop(&event.ticket) {
                Ok(()) => {
                    delivered += 1;
                    changed = true;
                    if report {
                        sink.note(format!(
                            "✗ {} 在轮次预算内两次未达成验收标准，已自动结束（卡片仍在，可复核后重开）",
                            event.title
                        ));
                    }
                }
                Err(error) => {
                    if report {
                        sink.note(format!("▲ {} 自动结束失败：{}", event.title, error));
                    }
                }
            }
            continue;
        }
        // A real result: accept it. A card that is not in the review stage (a
        // failure handed to a person) cannot be accepted, so it is stopped
        // instead — either way the board stops asking and the line carries the
        // content.
        let outcome = match sink.accept(&event.ticket) {
            Ok(()) => Ok(()),
            Err(_) => sink.stop(&event.ticket),
        };
        match outcome {
            Ok(()) => {
                delivered += 1;
                changed = true;
                if report {
                    let paths = artifacts.get(&event.ticket).cloned().unwrap_or_default();
                    sink.note(delivered_line(&event.title, &event.card, &paths));
                }
            }
            Err(error) => {
                if report {
                    sink.note(format!("▲ {} 自动收尾失败：{}", event.title, error));
                }
            }
        }
    }
    if report && delivered > 0 {
        sink.note(delivered_summary_line(delivered));
    }
    if changed {
        sink.persist();
    }
}

/// One scheduled task, as the AUTO column shows it.
///
/// A timer's thread is a thread key, not a board session: minting a label for
/// it would be pruned by the next snapshot (no session row keeps it alive) and
/// handed out again under a new number, so the row would renumber on every
/// frame. Timers therefore show no session at all.
pub(super) fn schedule_row(
    timer: &crate::supervisor_client::ScheduledRow,
) -> aish_tui::ScheduleRow {
    aish_tui::ScheduleRow {
        id: timer.id.clone(),
        // The task text is the person's own words; the row truncates it for
        // width, never rewrites it.
        task: timer.task.clone(),
        kind: match timer.kind {
            aish_supervisor::TimerKind::Command => aish_tui::ScheduleKind::Command,
            aish_supervisor::TimerKind::Goal => aish_tui::ScheduleKind::Goal,
        },
        // A one-shot's clock is local and the daemon keeps no timezone: the
        // wire carries "seconds until it fires", and the panel — which knows
        // the zone the person is reading in — turns that into the clock time
        // the row shows.
        period: if timer.once {
            chrono::DateTime::from_timestamp((aish_supervisor::now_secs() + timer.due_in) as i64, 0)
                .map(|utc| {
                    utc.with_timezone(&chrono::Local)
                        .format("%H:%M")
                        .to_string()
                })
                .unwrap_or_else(|| timer.period.clone())
        } else {
            timer.period.clone()
        },
        once: timer.once,
        due_in: timer.due_in,
        session: String::new(),
    }
}

/// One review round's CHAT lines, with the card's artifact paths added to the
/// acceptance line.
///
/// `board_review::apply` words the verdict (`✓ {title} 完成：{summary}`) but
/// only sees the bounded card text, so the paths its tools named are added
/// here, where the session projection that carries them is available. The
/// verdict is the first line `apply` pushes when it accepts, which is the only
/// line this touches.
pub fn review_lines(mut lines: Vec<String>, accepted: bool, artifacts: &[String]) -> Vec<String> {
    if accepted {
        if let Some(verdict) = lines.first_mut() {
            *verdict = clip_bytes(
                &format!("{}{}", verdict.trim_end(), artifact_clause(artifacts)),
                DELIVERED_LINE_MAX_BYTES,
            );
        }
    }
    lines
}

/// The artifact clause a CHAT line appends, empty when the card named none.
pub(super) fn artifact_clause(artifacts: &[String]) -> String {
    /// Full paths a line shows before it counts the rest.
    ///
    /// Three is one wrapped row at a normal terminal width. A turn that writes
    /// eight files would otherwise push the verdict off screen — the failure
    /// this whole line exists to avoid — while the count still tells the person
    /// there is more to open.
    const SHOWN: usize = 3;
    let mut seen: Vec<&str> = Vec::new();
    for path in artifacts {
        let path = path.trim();
        if path.is_empty() || seen.contains(&path) || is_report_evidence_path(path) {
            continue;
        }
        seen.push(path);
    }
    if seen.is_empty() {
        return String::new();
    }
    let shown = seen.len().min(SHOWN);
    let mut clause = format!(" · 产物: {}", seen[..shown].join(", "));
    if seen.len() > shown {
        clause.push_str(&format!(" 等 {} 项", seen.len()));
    }
    clause
}

/// Report files are evidence for the reviewer/detail overlay, not a useful
/// CHAT deliverable; keep them out of the one-line artifact clause.
pub(super) fn is_report_evidence_path(path: &str) -> bool {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .trim()
        .to_ascii_lowercase();
    matches!(name.as_str(), "report.md" | "report.txt")
}

/// Cut `text` to `max` bytes without splitting a character.
pub(super) fn clip_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Format prompt + command as displayed after Enter (without trailing newline).
pub(super) fn format_user_submitted_line(prompt: &str, command: &str) -> String {
    format!("{prompt}{command}")
}

/// Upper bound on file content retained for the inline diff preview.
pub(super) const DIFF_PREVIEW_MAX_BYTES: usize = 64 * 1024;

/// Read a file for the inline diff preview, bounded by
/// [`DIFF_PREVIEW_MAX_BYTES`].
///
/// Reading the whole file before checking its size made `write_file` /
/// `edit_file` on a huge existing file allocate that file's size in the UI
/// layer — enough to OOM under a tight memory limit (issue #724). We read at
/// most one byte past the budget instead; that extra byte is enough to know
/// the file is too large and skip the preview.
///
/// `Ok(None)` means "not previewable" (too large or not valid UTF-8), which
/// matches the old `read_to_string` failure behavior. `Err` is propagated so
/// callers can still distinguish `NotFound` (new file) from other failures.
pub(super) fn read_diff_preview(path: &Path) -> io::Result<Option<String>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(DIFF_PREVIEW_MAX_BYTES + 1);
    file.take((DIFF_PREVIEW_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > DIFF_PREVIEW_MAX_BYTES {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

pub(super) fn redact_plan_review_feedback(
    vault: &mut aish_security::secret::SecretVault,
    scanner: &aish_security::secret::SecretScanner,
    feedback: &str,
) -> (String, usize) {
    let matches = scanner.scan(feedback);
    let detected_count = matches.len();
    let redacted = vault.redact(&matches, feedback);
    let (redacted, known_count) = vault.redact_output(&redacted);
    (redacted, detected_count + known_count)
}

pub(super) fn apply_plan_change_request(
    state: &mut aish_core::PlanModeState,
    previous: &aish_core::PlanModeState,
    feedback: &str,
) {
    state.approval_status = aish_core::PlanApprovalStatus::ChangesRequested;
    state.approval_feedback_summary = if feedback.is_empty() {
        None
    } else {
        Some(feedback.to_string())
    };
    state.summary = previous.summary.clone();
    state.draft_revision = previous.draft_revision;
    aish_core::plan::bump_draft_revision(state);
    state.artifact_path = previous.artifact_path.clone();
    state.plan_id = previous.plan_id.clone();
}
#[cfg(test)]
mod delivered_line_tests {
    use super::{delivered_line, review_lines, DELIVERED_LINE_MAX_BYTES};

    #[test]
    fn the_delivered_line_carries_the_summary_and_the_artifacts() {
        let line = delivered_line(
            "rewrite the parser",
            "rewrote src/parse.rs\nsecond line nobody reads",
            &["src/parse.rs".to_string(), "tests/parse.rs".to_string()],
        );
        assert!(
            line.contains("rewrite the parser"),
            "the line names the ticket: {line}"
        );
        assert!(
            line.contains("rewrote src/parse.rs"),
            "the line carries the card's first line: {line}"
        );
        assert!(
            !line.contains("second line"),
            "only the first line is a summary: {line}"
        );
        assert!(
            line.contains("src/parse.rs") && line.contains("tests/parse.rs"),
            "the line names every artifact: {line}"
        );
    }

    #[test]
    fn a_summary_line_skips_tool_chatter_for_the_result() {
        // Live: a completed SUMMARY.md task was summarised as a remark about a
        // background job handle, telling the person nothing about the file.
        let card = "`bg_1` 只是先前那条 grep 的收尾结果，无新信息\n\
                    SUMMARY.md 已在 /tmp/sv-d 创建，268 字节";
        let line = delivered_line("建 SUMMARY.md", card, &[]);
        assert!(
            line.contains("SUMMARY.md 已在"),
            "the result line wins over tool chatter: {line}"
        );
        assert!(!line.contains("bg_1"), "chatter is dropped: {line}");
    }

    #[test]
    fn a_card_that_is_only_chatter_still_yields_a_line() {
        // Nothing substantive to prefer: the first line is better than an empty
        // summary, which would read as a delivery with no result.
        let line = delivered_line("do it", "[worker] dispatch: omp\n", &[]);
        assert!(
            line.contains("[worker] dispatch: omp"),
            "an all-chatter card still says something: {line}"
        );
    }

    #[test]
    fn a_card_with_no_artifacts_has_no_empty_clause() {
        let line = delivered_line("do the thing", "did the thing", &[]);
        assert!(!line.contains("产物"), "no artifacts, no clause: {line}");
        assert!(
            line.ends_with("did the thing"),
            "the line ends on the summary: {line}"
        );
    }

    #[test]
    fn a_long_card_stays_under_the_line_bound() {
        let card = "验收".repeat(4_000);
        let artifacts: Vec<String> = (0..8).map(|n| format!("src/file-{n}.rs")).collect();
        let line = delivered_line("a very long report", &card, &artifacts);
        assert!(
            line.len() <= DELIVERED_LINE_MAX_BYTES,
            "the line is bounded: {} bytes",
            line.len()
        );
        assert!(
            line.contains("… · 产物"),
            "a cut summary says so before the artifact clause: {line}"
        );
        assert!(
            std::str::from_utf8(line.as_bytes()).is_ok(),
            "the cut lands on a character boundary: {line}"
        );
    }

    #[test]
    fn the_acceptance_line_gains_the_paths_and_other_lines_do_not() {
        let lines = vec![
            "✓ rewrite the parser 完成：rewrote src/parse.rs".to_string(),
            "→ rewrite the parser 新增 1 项后续议程".to_string(),
        ];
        let with_paths = review_lines(lines.clone(), true, &["src/parse.rs".to_string()]);
        assert!(
            with_paths[0].contains("src/parse.rs") && with_paths[0].contains("产物"),
            "the acceptance line names the artifact: {with_paths:?}"
        );
        assert_eq!(
            with_paths[1], lines[1],
            "a follow-up line is not the verdict"
        );

        let returned = review_lines(lines.clone(), false, &["src/parse.rs".to_string()]);
        assert_eq!(
            returned, lines,
            "a hand-back is not an acceptance, so it gains nothing"
        );
    }

    /// A board row in the shape the delivery sweep reads.
    fn pending_row(id: &str, detail: &str) -> aish_supervisor::TicketRow {
        aish_supervisor::TicketRow {
            id: id.to_string(),
            title: format!("task {id}"),
            stage: aish_supervisor::stage::Stage::Person(
                aish_supervisor::stage::PersonAction::Review,
            ),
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

    /// A ledger whose session allowance is spent, with `max_per_ticket` left
    /// wide so a card is not also at its own cap.
    fn spent_ledger(rounds: u32, max_per_ticket: u8) -> crate::board_review::ReviewLedger {
        let mut ledger = crate::board_review::ReviewLedger::new();
        ledger.set_budget(crate::board_review::Budget {
            enabled: true,
            max_rounds: rounds,
            max_per_ticket,
            max_generation: u8::MAX,
        });
        for n in 0..rounds {
            // Each filler card is a fresh result, so each round spends until
            // the allowance is gone.
            let board = aish_supervisor::View::from_parts(
                vec![pending_row("tk-fill", &format!("filler result {n}"))],
                0,
            );
            assert!(ledger.next(&board, 0).is_some(), "the allowance must spend");
        }
        ledger
    }

    #[test]
    fn a_spent_allowance_delivers_both_kinds_of_card() {
        // The delivery sweep takes every card the ledger would have reviewed
        // with budget: a budget notice (nothing to deliver) and a real result
        // (delivered unreviewed). The two are settled differently by the
        // caller, so both must be named here.
        let ledger = spent_ledger(2, u8::MAX);
        let board = aish_supervisor::View::from_parts(
            vec![
                pending_row(
                    "tk-dead",
                    "out of turn budget (the 60-turn budget): the work is incomplete",
                ),
                pending_row("tk-done", "rotated the token; 38/38 checks pass"),
            ],
            0,
        );
        let deliverable: Vec<String> = super::deliverable_on_exhaustion(&ledger, &board)
            .iter()
            .map(|event| event.ticket.clone())
            .collect();
        assert_eq!(
            deliverable,
            vec!["tk-dead".to_string(), "tk-done".to_string()],
            "{deliverable:?}"
        );
    }

    #[test]
    fn a_ticket_past_its_own_cap_is_not_delivered() {
        // The per-ticket cap is a deliberate "a person decides this one", so
        // the sweep must not end it just because the session allowance is gone.
        let ledger = spent_ledger(1, 1);
        let board =
            aish_supervisor::View::from_parts(vec![pending_row("tk-fill", "rotated the token")], 0);
        assert!(ledger.exhausted(), "the session allowance is spent");
        assert!(
            super::deliverable_on_exhaustion(&ledger, &board).is_empty(),
            "a ticket at its own cap is the person's call"
        );
    }

    #[test]
    fn a_live_allowance_delivers_nothing() {
        let ledger = crate::board_review::ReviewLedger::new();
        let board =
            aish_supervisor::View::from_parts(vec![pending_row("tk-done", "rotated the token")], 0);
        assert!(
            super::deliverable_on_exhaustion(&ledger, &board).is_empty(),
            "with budget left the round runs instead of settling the card"
        );
    }
}

#[cfg(test)]
mod delivery_sweep_tests {
    use super::{settle_deliverables, DeliverySink, ReportOnce};
    use crate::board_review::{ReviewEvent, ReviewKind};
    use std::collections::HashMap;

    fn event(ticket: &str, card: &str) -> ReviewEvent {
        ReviewEvent {
            key: format!("{ticket}:{card}"),
            kind: ReviewKind::Completed,
            ticket: ticket.to_string(),
            title: format!("task {ticket}"),
            goal: String::new(),
            thread: "t-1".to_string(),
            card: card.to_string(),
            card_truncated: false,
            acceptance: Vec::new(),
            generation: 0,
            round: 1,
            max_rounds: 1,
            at: 0,
        }
    }

    struct FakeSink {
        stop_ok: bool,
        accept_ok: bool,
        notes: Vec<String>,
        persisted: usize,
    }

    impl FakeSink {
        fn ok() -> Self {
            Self {
                stop_ok: true,
                accept_ok: true,
                notes: Vec::new(),
                persisted: 0,
            }
        }

        fn failing() -> Self {
            Self {
                stop_ok: false,
                accept_ok: false,
                ..Self::ok()
            }
        }
    }

    impl DeliverySink for FakeSink {
        fn stop(&mut self, _ticket: &str) -> Result<(), String> {
            if self.stop_ok {
                Ok(())
            } else {
                Err("refused".into())
            }
        }

        fn accept(&mut self, _ticket: &str) -> Result<(), String> {
            if self.accept_ok {
                Ok(())
            } else {
                Err("refused".into())
            }
        }

        fn note(&mut self, line: String) {
            self.notes.push(line);
        }

        fn persist(&mut self) {
            self.persisted += 1;
        }
    }

    #[test]
    fn a_delivered_card_persists_once_and_reports() {
        let cards = [event("tk-done", "rotated the token; 38/38 checks pass")];
        let mut sink = FakeSink::ok();
        settle_deliverables(&cards, &HashMap::new(), true, &mut sink);
        assert_eq!(sink.persisted, 1, "accepted state must reach disk");
        assert_eq!(
            sink.notes.len(),
            2,
            "the delivery and its summary: {:?}",
            sink.notes
        );
    }

    #[test]
    fn a_refused_settle_persists_nothing() {
        let cards = [event("tk-stuck", "rotated the token")];
        let mut sink = FakeSink::failing();
        settle_deliverables(&cards, &HashMap::new(), true, &mut sink);
        assert_eq!(sink.persisted, 0, "a refused settle changed nothing");
        assert_eq!(
            sink.notes.len(),
            1,
            "the failure is still reported: {:?}",
            sink.notes
        );
    }

    #[test]
    fn a_spent_allowance_reports_once_but_keeps_retrying() {
        let cards = [event("tk-done", "rotated the token")];
        let mut reported = ReportOnce::default();
        let mut sink = FakeSink::ok();
        settle_deliverables(&cards, &HashMap::new(), reported.claim(), &mut sink);
        settle_deliverables(&cards, &HashMap::new(), reported.claim(), &mut sink);
        assert_eq!(sink.persisted, 2, "the action still runs on a later tick");
        assert_eq!(
            sink.notes.len(),
            2,
            "only the first pass reports: {:?}",
            sink.notes
        );
    }
}

#[cfg(test)]
mod diff_preview_tests {
    use super::{read_diff_preview, DIFF_PREVIEW_MAX_BYTES};
    use std::io::ErrorKind;
    use std::path::PathBuf;

    fn temp_file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        (dir, path)
    }

    #[test]
    fn previews_small_utf8_file() {
        let (_dir, path) = temp_file("small.txt", b"hello\n");
        let preview = read_diff_preview(&path).expect("read");
        assert_eq!(preview.as_deref(), Some("hello\n"));
    }

    #[test]
    fn previews_file_exactly_at_budget() {
        let content = vec![b'a'; DIFF_PREVIEW_MAX_BYTES];
        let (_dir, path) = temp_file("at-budget.txt", &content);
        let preview = read_diff_preview(&path).expect("read");
        assert_eq!(preview.as_ref().map(String::len), Some(content.len()));
    }

    #[test]
    fn skips_file_one_byte_over_budget() {
        // Reading this file must not materialize all of it: one byte past the
        // budget is enough to treat it as "too large" (#724).
        let content = vec![b'a'; DIFF_PREVIEW_MAX_BYTES + 1];
        let (_dir, path) = temp_file("over-budget.txt", &content);
        let preview = read_diff_preview(&path).expect("read");
        assert!(preview.is_none());
    }

    #[test]
    fn skips_large_file_without_error() {
        let content = vec![b'A'; 8 * 1024 * 1024];
        let (_dir, path) = temp_file("large.txt", &content);
        let preview = read_diff_preview(&path).expect("read");
        assert!(preview.is_none());
    }

    #[test]
    fn skips_invalid_utf8() {
        let (_dir, path) = temp_file("binary.bin", &[0xff, 0xfe, 0x00]);
        let preview = read_diff_preview(&path).expect("read");
        assert!(preview.is_none());
    }

    #[test]
    fn reports_not_found_for_new_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("missing.txt");
        let err = read_diff_preview(&path).expect_err("missing file");
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }
}

#[cfg(test)]
mod artifact_clause_tests {
    use super::{artifact_clause, review_lines};

    /// A turn that writes many files must not turn its verdict into a wall.
    #[test]
    fn a_long_artifact_list_is_counted_not_pasted() {
        let artifacts: Vec<String> = (0..6)
            .map(|n| format!("/home/xzx/app/test/tool/w{n}.py"))
            .collect();
        let clause = artifact_clause(&artifacts);
        assert!(clause.contains("w0.py"), "{clause}");
        assert!(clause.contains("w2.py"), "{clause}");
        assert!(!clause.contains("w3.py"), "only three paths: {clause}");
        assert!(clause.contains("等 6 项"), "the rest are counted: {clause}");
    }

    #[test]
    fn a_short_artifact_list_is_unchanged() {
        let artifacts = vec!["/w/a.py".to_string(), "/w/b.py".to_string()];
        let clause = artifact_clause(&artifacts);
        assert_eq!(clause, " · 产物: /w/a.py, /w/b.py");
    }

    #[test]
    fn report_evidence_is_not_promoted_into_the_chat_artifact_clause() {
        let artifacts = vec![
            "/work/tk-1/report.md".to_string(),
            "/work/tk-1/output.csv".to_string(),
            "report.txt".to_string(),
        ];
        assert_eq!(
            artifact_clause(&artifacts),
            " · 产物: /work/tk-1/output.csv"
        );
        assert!(
            artifact_clause(&["/work/tk-1/report.md".to_string()]).is_empty(),
            "a report path alone is evidence, not a useful deliverable"
        );
    }

    /// The clause rides the verdict line and never overruns its budget.
    #[test]
    fn an_accepted_line_stays_within_its_budget() {
        let artifacts: Vec<String> = (0..16)
            .map(|n| format!("/home/xzx/app/test/a-rather-long-directory-name/file{n}.py"))
            .collect();
        let lines = review_lines(
            vec!["✓ do the thing 完成：done".to_string()],
            true,
            &artifacts,
        );
        assert!(
            lines[0].len() <= super::DELIVERED_LINE_MAX_BYTES,
            "{} bytes",
            lines[0].len()
        );
    }
}
