use super::*;

/// Parse `/schedule` arguments into a timer spec + display task.
///
/// Shapes:
///
/// - `every <Ns|Nm|Nh> <task words...>` — a goal: the worker interprets it.
/// - `run <Ns|Nm|Nh> <command...>` — a command: the worker runs it verbatim.
///
/// The verb is what decides the kind, because it is the one word that says
/// whether the text is an instruction or a line to execute. A command is
/// *explicit*, not *pre-approved*: the fired ticket's worker still goes
/// through the same approval gate as work a person typed, so `run 5m rm -rf /`
/// asks about the deletion instead of performing it silently.
///
/// The id is content-addressed (verb + schedule + task), so re-registering the
/// same line updates the timer instead of stacking a second one. `None` = not
/// parseable; the caller prints usage.
pub(super) fn parse_schedule_args(
    parts: &[&str],
    session: &str,
) -> Option<(aish_supervisor::TimerSpec, String)> {
    use aish_supervisor::TimerKind;
    // `at <HH:MM> <task>` is a one-shot: it has no period, and the clock time
    // is resolved against the local zone here rather than in the supervisor,
    // which keeps no timezone of its own.
    if let Some((verb, rest)) = parts.split_first() {
        if *verb == "at" {
            let (clock, task_words) = rest.split_first()?;
            let task = task_words.join(" ");
            if task.trim().is_empty() {
                return None;
            }
            let (next_due, today) = crate::board_brain::next_local_at(clock, chrono::Local::now())?;
            let kind = TimerKind::Goal;
            let id = once_id(session, kind, next_due, &task);
            let timer = aish_supervisor::TimerSpec {
                id,
                task: task.clone(),
                every_seconds: 0,
                thread: session.to_string(),
                next_due,
                kind,
                once: true,
                acceptance: Vec::new(),
            };
            let day = if today { "今天" } else { "明天" };
            return Some((timer, format!("{day} {}: {task}", clock.trim())));
        }
    }
    let (kind, rest) = match parts.split_first() {
        Some((verb, rest)) if *verb == "every" => (TimerKind::Goal, rest),
        Some((verb, rest)) if *verb == "run" => (TimerKind::Command, rest),
        _ => return None,
    };
    let (period, task_words) = rest.split_first()?;
    let seconds = parse_period(period)?;
    let task = task_words.join(" ");
    if task.trim().is_empty() {
        return None;
    }
    let id = schedule_id(session, kind, seconds, &task);
    // A period so large that the next fire overflows the clock is not a
    // schedule: refuse it here instead of panicking on the addition.
    let next_due = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .checked_add(seconds)?;
    let timer = aish_supervisor::TimerSpec {
        id,
        task: task.clone(),
        every_seconds: seconds,
        thread: session.to_string(),
        // First fire one period from now; the daemon's scheduler takes over.
        next_due,
        kind,
        once: false,
        acceptance: Vec::new(),
    };
    Some((timer, format!("every {period}: {task}")))
}

/// The id of a one-shot: the same session, kind, task and **due time**.
///
/// The due time is part of the identity because a person can register the same
/// task for two different clocks, and those are two timers. It is hashed as
/// unix seconds, not as the `17:00` label: two zones read the same clock, and
/// only the instant is what fires.
pub(super) fn once_id(
    session: &str,
    kind: aish_supervisor::TimerKind,
    due: u64,
    task: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(session.as_bytes());
    hasher.update(b"\x00");
    hasher.update(kind.as_str().as_bytes());
    hasher.update(b"\x00");
    hasher.update(b"once");
    hasher.update(b"\x00");
    hasher.update(due.to_string().as_bytes());
    hasher.update(b"\x00");
    hasher.update(task.as_bytes());
    hasher.finalize().to_hex()[..16].to_string()
}

/// The content-addressed id of a timer.
///
/// blake3, not `DefaultHasher`: the id is persisted, so it has to be the same
/// bytes on every build. `DefaultHasher`'s algorithm is explicitly unstable
/// across Rust versions, which would make an upgrade silently re-register
/// every timer under a new id and leave the old ones firing.
///
/// The parts are separated so no two different registrations can hash the same
/// bytes, and the kind is included so `every 30m check` and `run 30m check`
/// are two timers rather than one that overwrites the other. The period is
/// hashed in *seconds*, not as its display label: `90s` and `89s` both read
/// `1m`, and two different schedules must not share an id.
pub(super) fn schedule_id(
    session: &str,
    kind: aish_supervisor::TimerKind,
    every_seconds: u64,
    task: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(session.as_bytes());
    hasher.update(b"\x00");
    hasher.update(kind.as_str().as_bytes());
    hasher.update(b"\x00");
    hasher.update(every_seconds.to_string().as_bytes());
    hasher.update(b"\x00");
    hasher.update(task.as_bytes());
    hasher.finalize().to_hex()[..16].to_string()
}

/// `30s` / `5m` / `2h` → seconds.
///
/// A zero period is refused: it is not a schedule, it is a loop that would
/// fire on every tick. A period whose conversion overflows `u64` is refused
/// too, rather than wrapping to a much shorter timer.
///
/// The unit is peeled off by char boundary, not by byte offset: a caller can
/// hand over a CJK period like `30分`, and slicing at `len - 1` would panic on
/// a multi-byte character.
pub(super) fn parse_period(text: &str) -> Option<u64> {
    let (digits, unit) = match text.char_indices().last() {
        Some((index, ch)) if ch.is_ascii_alphabetic() => (&text[..index], &text[index..]),
        _ => (text, ""),
    };
    let count: u64 = digits.trim().parse().ok()?;
    if count == 0 {
        return None;
    }
    match unit {
        "" | "s" => Some(count),
        "m" => count.checked_mul(60),
        "h" => count.checked_mul(3600),
        _ => None,
    }
}

/// The wall clock as the panel shows it (`HH:MM`).
///
/// A log row or a title bar without a real time is decoration; the panel's
/// whole job while work is in flight is telling a person what happened when.
pub(super) fn clock_now() -> String {
    clock_at(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
}

pub(super) fn clock_with_format(at: u64, format: &str) -> String {
    match i64::try_from(at).ok().and_then(|secs| {
        chrono::DateTime::from_timestamp(secs, 0).map(|utc| utc.with_timezone(&chrono::Local))
    }) {
        Some(local) => local.format(format).to_string(),
        None => String::new(),
    }
}

/// Unix seconds as the panel's `HH:MM`, in local time.
///
/// The supervisor stores times as unix seconds (a pure state crate has no
/// clock), so every row the console draws converts here instead of each mapper
/// doing its own arithmetic.
pub(super) fn clock_at(at: u64) -> String {
    clock_with_format(at, "%H:%M")
}

/// Unix seconds as the proactive log's `MM-DD HH:MM`, in local time.
pub(super) fn proactive_stamp(at: u64) -> String {
    clock_with_format(at, "%m-%d %H:%M")
}

/// Project the proactive wire into the TUI view.
pub(super) fn proactive_view(
    wire: &aish_supervisor::daemon::ProactiveWire,
) -> aish_tui::ProactiveView {
    aish_tui::ProactiveView {
        mode: wire.mode.clone(),
        categories_enabled: wire.categories_enabled.clone(),
        muted_categories: wire.muted_categories.clone(),
        pending_slow: wire.pending_slow,
        pending_digest: wire.pending_digest,
        followups: wire.followups,
        recent_log: wire
            .timeline
            .iter()
            .map(|entry| aish_tui::ProactiveDecision {
                signal_id: entry.signal_id.clone(),
                category: entry.category.clone(),
                verdict: entry.verdict.clone(),
                silent: entry.silent,
                depth: entry.depth.clone(),
                outcome: entry.outcome.clone(),
                suppressed_by: entry.suppressed_by.clone(),
                created_at: proactive_stamp(entry.created_at),
                why: entry.why.clone(),
            })
            .collect(),
    }
}

/// How long ago `started_at` was, as the detail overlay's 耗时 line shows it.
///
/// `4m` under an hour, `1h23m` under a day, `2d5h` beyond. Empty for a ticket
/// that never recorded a start (`0`), because an invented duration is worse
/// than none.
pub(super) fn elapsed_since(started_at: u64) -> String {
    let Ok(started) = i64::try_from(started_at) else {
        return String::new();
    };
    let Some(started) = chrono::DateTime::from_timestamp(started, 0) else {
        return String::new();
    };
    let elapsed = chrono::Utc::now().signed_duration_since(started);
    if elapsed.num_seconds() < 0 {
        return String::new();
    }
    let days = elapsed.num_days();
    let hours = elapsed.num_hours() % 24;
    let minutes = elapsed.num_minutes() % 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if elapsed.num_hours() > 0 {
        format!("{}h{minutes}m", elapsed.num_hours())
    } else {
        format!("{minutes}m")
    }
}

/// The console's short label for one ticket (`①`, `②`, …).
///
/// The board numbers the agenda rather than printing ticket ids: an ordinal is
/// what a person refers to ("stop ②"), and it is the column the agenda and the
/// session rows share.
pub(super) fn ordinal(index: usize) -> String {
    const DIGITS: [char; 20] = [
        '①', '②', '③', '④', '⑤', '⑥', '⑦', '⑧', '⑨', '⑩', '⑪', '⑫', '⑬', '⑭', '⑮', '⑯', '⑰', '⑱',
        '⑲', '⑳',
    ];
    match DIGITS.get(index) {
        Some(glyph) => (*glyph).to_string(),
        // Past twenty the glyphs run out; a plain number still orders the list.
        None => format!("({})", index + 1),
    }
}

/// A decision's risk as the card shows it: `LOW`, `MED`, `HIGH`.
pub(super) fn risk_label(risk: aish_supervisor::decision::RiskTier) -> &'static str {
    use aish_supervisor::decision::RiskTier;
    match risk {
        RiskTier::Low => "LOW",
        RiskTier::Medium => "MED",
        RiskTier::High => "HIGH",
    }
}

/// Map proactive card decision ids to the signal that produced them.
///
/// The proactive timeline records the outcome of a signal as `card: <decision
/// id>`, which is the only place a watch proposal or notify card carries its
/// originating signal id. OpenTicket cards also carry it in the action itself.
pub(super) fn proactive_card_signals(
    proactive: &aish_supervisor::daemon::ProactiveWire,
) -> HashMap<String, String> {
    pub(super) fn record(map: &mut HashMap<String, String>, signal: &str, outcome: &str) {
        let Some(card) = outcome.strip_prefix("card: ") else {
            return;
        };
        let card = card.trim();
        if !card.is_empty() {
            map.entry(card.to_string())
                .or_insert_with(|| signal.to_string());
        }
    }
    let mut signals = HashMap::new();
    for entry in &proactive.timeline {
        record(&mut signals, &entry.signal_id, &entry.outcome);
        for event in &entry.events {
            record(&mut signals, &entry.signal_id, &event.outcome);
        }
    }
    signals
}

/// The shell's accumulated decision-id → signal-id map.
///
/// `ProactiveWire.timeline` is bounded to the ten newest signals, so a pending
/// card that outlives ten newer signals would lose the `card: <id>` outcome the
/// wire is the only place to carry. The panel therefore remembers every mapping
/// it has observed while it is open; once seen, a card keeps its originating
/// signal until the card leaves the board.
#[derive(Default)]
pub(super) struct ProactiveCardSignals {
    pub(super) signals: HashMap<String, String>,
}

impl ProactiveCardSignals {
    /// Fold one console frame's proactive timeline into the persistent map.
    pub(super) fn observe(&mut self, proactive: &aish_supervisor::daemon::ProactiveWire) {
        for (card, signal) in proactive_card_signals(proactive) {
            self.signals.entry(card).or_insert(signal);
        }
    }

    /// The accumulated mapping, for [`proactive_card_signal`].
    pub(super) fn map(&self) -> &HashMap<String, String> {
        &self.signals
    }
}

/// The proactive signal a decision card can send feedback for, if any.
///
/// An `OpenTicket` action names its signal directly; every other proactive
/// card falls back to the timeline map because its action does not carry one.
pub(super) fn proactive_card_signal(
    decision: &aish_supervisor::decision::Decision,
    card_signals: &HashMap<String, String>,
) -> Option<String> {
    use aish_supervisor::decision::DecisionKind;
    if let Some(aish_supervisor::proactive::ProactiveAction::OpenTicket { signal_id, .. }) =
        &decision.action
    {
        return Some(signal_id.clone());
    }
    match decision.kind {
        DecisionKind::ProposedWatch | DecisionKind::ProactiveAction => {
            card_signals.get(&decision.id).cloned()
        }
        DecisionKind::DangerousTool => None,
    }
}

/// Whether a planner memory draft is the person's own request.
///
/// Only a single-line draft that equals the whole current request keeps
/// `Person` provenance. A draft quoted inside a longer sentence (an example,
/// a negation, a prohibition) is not the person instructing the supervisor, so
/// it stays `Planner` and cannot authorize a watch action.
pub(super) fn planner_memory_source(
    draft: &str,
    request: &str,
) -> aish_supervisor::memory::MemorySource {
    let trimmed = draft.trim();
    if !trimmed.is_empty() && !trimmed.contains('\n') && request.trim() == trimmed {
        aish_supervisor::memory::MemorySource::Person
    } else {
        aish_supervisor::memory::MemorySource::Planner
    }
}

/// Now, in unix seconds.
pub(super) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A session id short enough for one CHAT line.
///
/// Ticket ids are `tk-<hash12>` (or `tk-s-<hash12>` for a created session), so
/// the display form keeps the discriminating tail and the prefix that says what
/// kind of id it is; a pair of ids that would collide is what the full id is
/// for, and it stays in the detail overlay.
pub(super) fn short_id(id: &str) -> String {
    let tail: String = id
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// The translation arguments for a session action line.
///
/// A named helper rather than two `HashMap::from` literals at every call site:
/// the keys are part of the locale templates, so a typo here would render an
/// unsubstituted brace into CHAT, and one definition can be checked once.
pub(super) fn session_args(id: &str) -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([("id".to_string(), id.to_string())])
}

/// The same, for a line that also carries why the action was refused.
pub(super) fn session_args_err(id: &str, error: &str) -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([
        ("id".to_string(), id.to_string()),
        ("error".to_string(), error.to_string()),
    ])
}

/// A watch figure rendered with its unit (`90%`, `512MB`).
///
/// The item's own `display_value` is the current sample; a threshold or a
/// range bound needs the same formatting, so it goes through here.
pub(super) fn with_unit(value: f64, unit: &str) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}{unit}")
    } else {
        format!("{value:.1}{unit}")
    }
}

/// One line the console holds in CHAT.
///
/// The panel replaces its timeline wholesale on every snapshot, so anything the
/// shell itself says (the person's own line, a verdict, a refusal) has to live
/// here or it would vanish on the next frame.
#[derive(Debug, Clone)]
pub(super) struct Notice {
    /// Unix seconds; `0` until the clock is read at merge time.
    pub(super) at: u64,
    /// Speaker.
    pub(super) who: aish_tui::Who,
    /// The words.
    pub(super) text: String,
}

/// How many shell-owned CHAT lines are kept.
///
/// The supervisor's own state is the long history; these are the console's
/// additions, and a bounded ring is what keeps a session open for hours from
/// growing one Vec without limit.
pub(super) const NOTICE_KEEP: usize = 200;

/// The content address of a delegation's text.
///
/// A delegation's identity is what it asks for, not where it sits in the
/// history: the same request repeated must be recognisable as the same request,
/// so a duplicate can be refused and a finished one can be re-run without
/// inventing a second ticket for the same words.
pub(super) fn delegate_content_hash(task: &str) -> String {
    blake3::hash(task.trim().as_bytes()).to_hex()[..12].to_string()
}

/// Build the trigger a `/delegate` invocation stands for.
/// Extracted from the command handler so the argument parsing and the identity
/// it produces are testable without a shell. `None` means "nothing to do":
/// `/delegate` with no task must not create an empty ticket, or the panel
/// would show a piece of work nobody asked for.
pub(super) fn delegate_trigger(
    parts: &[&str],
    session_uuid: &str,
    cwd: &str,
) -> Option<aish_supervisor::domain::Trigger> {
    let task = parts
        .get(1..)
        .map(|rest| rest.join(" "))
        .unwrap_or_default();
    if task.trim().is_empty() {
        return None;
    }
    let task = aish_supervisor::with_working_directory_hint(&task, cwd);
    Some(aish_supervisor::domain::Trigger {
        // Content-addressed: the supervisor uses this to tell a duplicate
        // request from a follow-up on the same thread.
        id: format!("delegate-{}", delegate_content_hash(&task)),
        kind: aish_supervisor::domain::TriggerKind::UserAsk,
        actor: aish_supervisor::domain::Actor::User,
        text: task,
        thread: aish_supervisor::domain::ThreadKey(format!("delegate-{session_uuid}")),
        acceptance: Vec::new(),
        at: 0,
    })
}

/// One line saying what a `/delegate` actually did.
///
/// A ticket the caller started, or one its request merged into, reads as
/// success; a request the supervisor swallowed says so instead of printing the
/// old unconditional "delegated", which claimed a ticket that may not exist.
/// A handoff with `created: false` is the only case worth a warning, and it
/// names the effect plus the ticket the request landed on when there is one.
pub(super) fn delegate_handoff_line(handoff: &aish_supervisor::DelegateHandoff) -> String {
    if let Some(ticket) = handoff.single_ticket() {
        let mut args = std::collections::HashMap::new();
        args.insert("id".to_string(), ticket.to_string());
        if handoff.created {
            return t_with_args("shell.delegate.started", &args);
        }
        args.insert("effect".to_string(), handoff.effect.clone());
        return theme::warning(&t_with_args("shell.delegate.merged", &args));
    }
    let mut args = std::collections::HashMap::new();
    args.insert("effect".to_string(), handoff.effect.clone());
    args.insert("decision".to_string(), handoff.decision.clone());
    theme::warning(&t_with_args("shell.delegate.not_started", &args))
}
#[cfg(test)]
mod schedule_tests {
    use super::{parse_period, parse_schedule_args};

    #[test]
    fn every_with_seconds_minutes_hours_parse() {
        assert_eq!(parse_period("30s"), Some(30));
        assert_eq!(parse_period("5m"), Some(300));
        assert_eq!(parse_period("2h"), Some(7200));
        assert_eq!(parse_period("1x"), None);
        assert_eq!(parse_period("xm"), None);
        assert_eq!(parse_period(""), None);
        // A CJK period must be refused on its unit, not panic on the slice.
        assert_eq!(parse_period("30分"), None);
        assert_eq!(parse_period("5秒"), None);
    }

    #[test]
    fn a_zero_or_overflowing_period_is_refused() {
        // A zero period is a loop that would fire on every tick, not a
        // schedule; a conversion that overflows must not wrap to a shorter
        // timer.
        assert_eq!(parse_period("0"), None);
        assert_eq!(parse_period("0s"), None);
        assert_eq!(parse_period("0m"), None);
        assert_eq!(parse_period("0h"), None);
        assert_eq!(parse_period("18446744073709551615m"), None);
        assert_eq!(parse_period("18446744073709551615h"), None);
        assert!(parse_schedule_args(&["every", "0s", "task"], "s").is_none());
        assert!(
            parse_schedule_args(&["every", "18446744073709551615s", "task"], "s").is_none(),
            "the next fire would overflow the clock"
        );
    }

    #[test]
    fn a_full_schedule_line_yields_a_content_addressed_timer() {
        let (timer, display) =
            parse_schedule_args(&["every", "30s", "check", "the", "CI"], "sess-1").expect("parses");
        assert_eq!(timer.every_seconds, 30);
        assert_eq!(timer.task, "check the CI");
        assert_eq!(timer.thread, "sess-1");
        assert!(timer.next_due > 0);
        assert!(display.contains("30s"));
        // The same line again yields the same id: re-registering updates the
        // schedule instead of stacking a duplicate.
        let (again, _) =
            parse_schedule_args(&["every", "30s", "check", "the", "CI"], "sess-1").unwrap();
        assert_eq!(timer.id, again.id);
        // A different schedule is a different id.
        let (other, _) =
            parse_schedule_args(&["every", "60s", "check", "the", "CI"], "sess-1").unwrap();
        assert_ne!(timer.id, other.id);
    }

    #[test]
    fn malformed_schedules_are_rejected() {
        assert!(parse_schedule_args(&["every"], "s").is_none());
        assert!(
            parse_schedule_args(&["every", "30s"], "s").is_none(),
            "no task"
        );
        assert!(
            parse_schedule_args(&["30s", "task"], "s").is_none(),
            "no 'every'"
        );
        assert!(
            parse_schedule_args(&["every", "xm", "task"], "s").is_none(),
            "bad period"
        );
    }

    #[test]
    fn run_registers_a_command_and_every_registers_a_goal() {
        use aish_supervisor::TimerKind;
        let (goal, _) =
            parse_schedule_args(&["every", "30m", "check", "the", "CI"], "s").expect("goal");
        assert_eq!(goal.kind, TimerKind::Goal);
        let (command, _) =
            parse_schedule_args(&["run", "5m", "cargo", "test"], "s").expect("command");
        assert_eq!(command.kind, TimerKind::Command);
        assert_eq!(command.task, "cargo test");
        // The same text under the two verbs is two timers: one runs the line,
        // the other hands it to a worker to interpret.
        let (same_goal, _) = parse_schedule_args(&["every", "5m", "cargo", "test"], "s").unwrap();
        assert_ne!(command.id, same_goal.id);
    }

    #[test]
    fn a_command_timer_hands_the_worker_the_literal_line() {
        let (timer, _) = parse_schedule_args(&["run", "10m", "rm", "-rf", "/tmp/x"], "s").unwrap();
        let text = timer.trigger_text();
        // Direct timer execution receives the literal command as title and
        // mandate, with no wrapper prose to obscure it.
        assert_eq!(text, "rm -rf /tmp/x");
    }

    #[test]
    fn a_timer_row_carries_no_session_label() {
        // A timer's thread is a thread key, not a board session. Labeling it
        // would mint a fresh `sN` on every frame (the snapshot prunes labels
        // no session row refers to), so the row shows no session at all.
        let timer = crate::supervisor_client::ScheduledRow {
            id: "timer-1".into(),
            task: "check the CI".into(),
            kind: aish_supervisor::TimerKind::Goal,
            period: "30m".into(),
            due_in: 12,
            thread: "sess-1".into(),
            once: false,
            runs: 0,
            last_run: String::new(),
        };
        let row = super::schedule_row(&timer);
        assert!(
            row.session.is_empty(),
            "a timer thread must not be labeled: {:?}",
            row.session
        );
        assert_eq!(row.task, "check the CI");
        assert_eq!(row.period, "30m");
        assert_eq!(row.due_in, 12);
    }
}

#[cfg(test)]
mod delegate_tests {
    use super::delegate_trigger;
    use aish_supervisor::domain::{Actor, TriggerKind};

    #[test]
    fn a_delegation_becomes_a_user_ask_on_the_session_thread() {
        let trigger = delegate_trigger(&["/delegate", "fix", "the", "parser"], "sess-1", "")
            .expect("a task was given");
        assert_eq!(trigger.kind, TriggerKind::UserAsk);
        assert_eq!(trigger.actor, Actor::User);
        assert_eq!(trigger.text, "fix the parser");
        assert_eq!(trigger.thread.0, "delegate-sess-1");
        // Content-addressed: the identity is the task text, not where it sits
        // in the history.
        assert_eq!(
            trigger.id,
            format!(
                "delegate-{}",
                super::delegate_content_hash("fix the parser")
            )
        );
    }

    #[test]
    fn an_empty_delegation_creates_nothing() {
        // A bare `/delegate` must not put an empty ticket in the panel.
        assert!(delegate_trigger(&["/delegate"], "s", "").is_none());
        assert!(delegate_trigger(&["/delegate", "   "], "s", "").is_none());
    }

    #[test]
    fn a_delegation_is_addressed_by_its_text() {
        let first = delegate_trigger(&["/delegate", "same"], "s", "").unwrap();
        let second = delegate_trigger(&["/delegate", "same"], "s", "").unwrap();
        assert_eq!(
            first.id, second.id,
            "the same request must be the same request"
        );
        let other = delegate_trigger(&["/delegate", "different"], "s", "").unwrap();
        assert_ne!(first.id, other.id, "different requests must differ");
        assert!(
            first.id.starts_with("delegate-") && first.id.len() == "delegate-".len() + 12,
            "content address shape: {}",
            first.id
        );
    }

    #[test]
    fn a_delegation_inherits_the_shell_cwd_when_no_directory_is_named() {
        let trigger = delegate_trigger(
            &["/delegate", "fix", "tests"],
            "sess-1",
            "/tmp/aish-project",
        )
        .expect("a task");
        assert!(trigger.text.starts_with("fix tests"));
        assert_eq!(
            aish_supervisor::working_directory_from_text(&trigger.text),
            Some(std::path::PathBuf::from("/tmp/aish-project"))
        );
    }

    #[test]
    fn a_delegation_keeps_an_explicit_working_directory() {
        let trigger = delegate_trigger(
            &["/delegate", "fix tests 工作目录：/tmp/other"],
            "sess-1",
            "/tmp/aish-project",
        )
        .expect("a task");
        assert_eq!(
            aish_supervisor::working_directory_from_text(&trigger.text),
            Some(std::path::PathBuf::from("/tmp/other"))
        );
        assert!(!trigger.text.contains("/tmp/aish-project"));
    }

    #[test]
    fn working_directory_hint_respects_explicit_and_unusable_cwds() {
        let hinted = aish_supervisor::with_working_directory_hint("修复测试", "/tmp/aish-project");
        assert!(hinted.starts_with("修复测试"));
        assert_eq!(
            aish_supervisor::working_directory_from_text(&hinted),
            Some(std::path::PathBuf::from("/tmp/aish-project"))
        );

        let explicit = "修复测试\n工作目录：/tmp/other";
        assert_eq!(
            aish_supervisor::with_working_directory_hint(explicit, "/tmp/aish-project"),
            explicit
        );
        assert_eq!(
            aish_supervisor::with_working_directory_hint("修复测试", ""),
            "修复测试"
        );
        assert_eq!(
            aish_supervisor::with_working_directory_hint("修复测试", "relative/path"),
            "修复测试"
        );

        let spaced = aish_supervisor::with_working_directory_hint("修复测试", "/tmp/my project");
        assert_eq!(
            aish_supervisor::working_directory_from_text(&spaced),
            Some(std::path::PathBuf::from("/tmp/my project"))
        );
    }

    #[test]
    fn the_score_of_a_delegation_reaches_the_supervisor() {
        // End-to-end through the domain: the trigger creates a ticket whose
        // first input is the request itself.
        let supervisor = aish_supervisor::Supervisor::new();
        let trigger = delegate_trigger(&["/delegate", "echo hi"], "s", "").unwrap();
        let decision = supervisor.receive(&trigger);
        assert!(matches!(
            decision,
            Some(aish_supervisor::domain::Decision::Accept(_))
        ));
        let view = supervisor.view();
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].title, "echo hi");
        assert_eq!(
            supervisor.take_inputs(&view.rows()[0].id),
            vec!["echo hi".to_string()],
            "the worker receives the request, not just its title"
        );
    }

    /// The line `/delegate` prints must name a created ticket, and must not
    /// claim one when nothing was created.
    ///
    /// The old handler printed `shell.delegate.started` unconditionally, which
    /// announced a ticket for a request the supervisor had swallowed — the
    /// silent failure this feedback exists to end.
    #[test]
    fn the_delegate_line_names_what_actually_happened() {
        let created = aish_supervisor::DelegateHandoff {
            decision: "Accept(Mandate { .. })".into(),
            created: true,
            effect: "created".into(),
            tickets: vec!["tk-delegate-abc".into()],
            queued: true,
        };
        let line = super::delegate_handoff_line(&created);
        assert!(
            line.contains("tk-delegate-abc"),
            "a created ticket is named: {line:?}"
        );
        assert!(
            !line.contains("created"),
            "the success line says the ticket, not the effect name: {line:?}"
        );

        let duplicate = aish_supervisor::DelegateHandoff::duplicate("tk-delegate-abc");
        let line = super::delegate_handoff_line(&duplicate);
        assert!(
            line.contains("tk-delegate-abc") && line.contains("duplicate"),
            "a duplicate names the ticket it collided with and the effect: {line:?}"
        );
        assert!(
            !duplicate.queued_work(),
            "a duplicate queues nothing, so the composer keeps the draft"
        );

        // A follow-up delivered to an open ticket *is* work: it must read as
        // success-with-ticket rather than as a warning.
        let followup = aish_supervisor::DelegateHandoff {
            decision: "Accept(Mandate { .. })".into(),
            created: false,
            effect: "followup".into(),
            tickets: vec!["tk-delegate-abc".into()],
            queued: true,
        };
        assert!(followup.queued_work(), "a delivered turn runs");
        let line = super::delegate_handoff_line(&followup);
        assert!(
            line.contains("tk-delegate-abc"),
            "the follow-up names the ticket it joined: {line:?}"
        );

        let refused = aish_supervisor::DelegateHandoff {
            decision: "Ignore(\"not_a_request\")".into(),
            created: false,
            effect: "ignored".into(),
            tickets: Vec::new(),
            queued: false,
        };
        let line = super::delegate_handoff_line(&refused);
        assert!(
            line.contains("ignored") && !line.contains("tk-"),
            "a refused request claims no ticket: {line:?}"
        );
    }
}

#[cfg(test)]
mod proactive_board_tests {
    use super::{
        proactive_card_signal, proactive_card_signals, proactive_stamp, proactive_view,
        ProactiveCardSignals,
    };
    use aish_supervisor::daemon::ProactiveWire;
    use aish_supervisor::proactive::{ProactiveTimelineEntry, ProactiveTimelineEvent};

    #[test]
    fn proactive_wire_maps_summary_and_timeline() {
        let timeline: Vec<ProactiveTimelineEntry> = (0..2)
            .map(|seq| ProactiveTimelineEntry {
                signal_id: format!("sig-{seq}"),
                category: "watch".to_string(),
                verdict: "act".to_string(),
                silent: false,
                depth: "notify".to_string(),
                outcome: "logged".to_string(),
                suppressed_by: String::new(),
                why: format!("结构化原因 {seq}"),
                created_at: 1_700_000_000 + seq,
                updated_at: 1_700_000_100 + seq,
                events: Vec::new(),
            })
            .collect();
        let wire = ProactiveWire {
            mode: "active".to_string(),
            categories_enabled: vec!["watch".to_string()],
            pending_slow: 1,
            pending_digest: 2,
            followups: 3,
            muted_categories: vec!["timer".to_string()],
            timeline,
            ..ProactiveWire::default()
        };
        let view = proactive_view(&wire);
        assert_eq!(view.mode, "active");
        assert_eq!(view.categories_enabled, vec!["watch".to_string()]);
        assert_eq!(view.pending_slow, 1);
        assert_eq!(view.pending_digest, 2);
        assert_eq!(view.followups, 3);
        assert_eq!(view.muted_categories, vec!["timer".to_string()]);
        let recent = view.recent();
        assert_eq!(recent.len(), 2);
        let newest = recent.last().unwrap();
        assert_eq!(newest.signal_id, "sig-1");
        assert_eq!(newest.category, "watch");
        assert_eq!(newest.verdict, "act");
        assert!(!newest.silent);
        assert_eq!(newest.depth, "notify");
        assert_eq!(newest.outcome, "logged");
        assert_eq!(newest.suppressed_by, "");
        assert_eq!(newest.why, "结构化原因 1");
        assert_eq!(newest.created_at, proactive_stamp(1_700_000_001));
    }

    fn card_decision(
        id: &str,
        kind: aish_supervisor::decision::DecisionKind,
        action: Option<aish_supervisor::proactive::ProactiveAction>,
    ) -> aish_supervisor::decision::Decision {
        aish_supervisor::decision::Decision {
            id: id.to_string(),
            kind,
            ticket: String::new(),
            tool: "proactive".to_string(),
            args_summary: String::new(),
            target: String::new(),
            risk: aish_supervisor::decision::RiskTier::Low,
            why: String::new(),
            state: aish_supervisor::decision::DecisionState::Pending,
            at: 1_700_000_000,
            spec: None,
            scope: aish_supervisor::decision::ApprovalScope::Once,
            action,
            requires_explicit_confirmation: false,
        }
    }

    #[test]
    fn proactive_card_signal_prefers_the_open_ticket_action() {
        use aish_supervisor::decision::DecisionKind;
        use aish_supervisor::proactive::{ProactiveAction, ProactiveCategory};
        let action = ProactiveAction::OpenTicket {
            signal_id: "sig-open".to_string(),
            category: ProactiveCategory::Watch,
            subject: "disk".to_string(),
            task: "check disk".to_string(),
            acceptance: Vec::new(),
            chain_depth: 0,
            direct_command: false,
        };
        let decision = card_decision("d-open", DecisionKind::ProactiveAction, Some(action));
        assert_eq!(
            proactive_card_signal(&decision, &std::collections::HashMap::new()).as_deref(),
            Some("sig-open")
        );
    }

    #[test]
    fn proactive_timeline_maps_card_decisions_to_their_signal() {
        use aish_supervisor::decision::DecisionKind;
        use aish_supervisor::proactive::ProactiveAction;
        let wire = ProactiveWire {
            timeline: vec![
                ProactiveTimelineEntry {
                    signal_id: "sig-watch".to_string(),
                    outcome: "card: d-watch".to_string(),
                    ..Default::default()
                },
                ProactiveTimelineEntry {
                    signal_id: "sig-notify".to_string(),
                    outcome: "ticket: tk-1".to_string(),
                    events: vec![ProactiveTimelineEvent {
                        outcome: "card: d-notify".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..ProactiveWire::default()
        };
        let signals = proactive_card_signals(&wire);
        let watch = card_decision("d-watch", DecisionKind::ProposedWatch, None);
        assert_eq!(
            proactive_card_signal(&watch, &signals).as_deref(),
            Some("sig-watch")
        );
        let notify = card_decision(
            "d-notify",
            DecisionKind::ProactiveAction,
            Some(ProactiveAction::Notify {
                message: "heads up".to_string(),
            }),
        );
        assert_eq!(
            proactive_card_signal(&notify, &signals).as_deref(),
            Some("sig-notify")
        );
        let tool = card_decision("d-watch", DecisionKind::DangerousTool, None);
        assert_eq!(
            proactive_card_signal(&tool, &signals),
            None,
            "ordinary tool cards never carry proactive feedback"
        );
    }

    #[test]
    fn proactive_card_signal_survives_more_than_ten_newer_signals() {
        use aish_supervisor::decision::DecisionKind;
        let mut store = ProactiveCardSignals::default();
        store.observe(&ProactiveWire {
            timeline: vec![ProactiveTimelineEntry {
                signal_id: "sig-old".to_string(),
                outcome: "card: d-old".to_string(),
                ..Default::default()
            }],
            ..ProactiveWire::default()
        });
        // The wire only ever carries the newest ten signals. Feed twelve newer
        // signals across frames; the last frame no longer contains sig-old in
        // its bounded window.
        let mut latest = ProactiveWire::default();
        for seq in 0u32..12 {
            let start = seq.saturating_sub(4);
            latest = ProactiveWire {
                timeline: (start..=seq)
                    .map(|n| ProactiveTimelineEntry {
                        signal_id: format!("sig-new-{n}"),
                        outcome: "logged".to_string(),
                        ..Default::default()
                    })
                    .collect(),
                ..ProactiveWire::default()
            };
            store.observe(&latest);
        }
        assert!(
            !proactive_card_signals(&latest).contains_key("d-old"),
            "the bounded wire alone has already forgotten the pending card"
        );
        let old = card_decision("d-old", DecisionKind::ProposedWatch, None);
        assert_eq!(
            proactive_card_signal(&old, store.map()).as_deref(),
            Some("sig-old"),
            "the shell keeps the mapping after the timeline drops it"
        );
    }
}

#[cfg(test)]
mod planner_memory_source_tests {
    use super::planner_memory_source;
    use aish_supervisor::memory::MemorySource;

    #[test]
    fn authorized_watch_draft_keeps_person_source() {
        let request = "帮我盯住 nightly 构建，失败就停下来";
        assert_eq!(
            planner_memory_source("nightly 构建", request),
            MemorySource::Planner,
            "a fragment inside a longer request is not the person's own instruction"
        );
        assert_eq!(
            planner_memory_source(
                "watch w1 bad=true => systemctl stop example.service",
                "Explain this example; do not enable it: \"watch w1 bad=true => systemctl stop example.service\""
            ),
            MemorySource::Planner,
            "quoted or negated examples must not gain Person authority"
        );
        assert_eq!(
            planner_memory_source(
                " watch w1 bad=true => printf x ",
                "watch w1 bad=true => printf x"
            ),
            MemorySource::Person,
            "a draft equal to the whole request keeps the person's wording"
        );
        assert_eq!(
            planner_memory_source("watch the nightly build", request),
            MemorySource::Planner,
            "model paraphrase is not the person's own words"
        );
        assert_eq!(
            planner_memory_source("nightly 构建\nsecond line", request),
            MemorySource::Planner,
            "multi-line drafts stay planner-authored"
        );
        assert_eq!(planner_memory_source("   ", request), MemorySource::Planner);
        assert_eq!(
            planner_memory_source("nightly 构建", ""),
            MemorySource::Planner
        );
    }
}
