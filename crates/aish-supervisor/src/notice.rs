//! The supervisor's own voice in the conversation.
//!
//! CHAT shows two speakers: the person and the supervisor. A person's lines come
//! from the shell; the supervisor's lines are produced here — a dispatch, a
//! finished ticket, a monitor that crossed its threshold — and the panel reads
//! them from the same projection as the tickets.
//!
//! Three rules:
//!
//! 1. **Only the supervisor posts.** A worker's prose never lands here: the
//!    board's contract is that a session's execution never enters the
//!    supervisor's context, so its text must not enter the conversation either.
//!    What a worker did arrives as a structured report, and [`Notice`] is how the
//!    supervisor states *its own* conclusion about it.
//! 2. **A notice says what happened, not what might.** Nothing here is composed
//!    from a template that could claim an action nobody took; the text is passed
//!    in by the code that acted.
//! 3. **The log is bounded and durable.** The timeline is persisted so a restart
//!    keeps the conversation, and capped so a daemon that runs for a week does
//!    not grow a store forever.
//!
//! [`Notice`]: Notice

/// How many supervisor lines the log keeps.
///
/// The panel draws a scrolling timeline, not an archive: the motto is "the last
/// screenful or two" and the durable transcript of a session lives in
/// `aish-session`. Two hundred covers a busy board without growing without
/// bound.
pub const NOTICE_KEEP: usize = 200;

/// One supervisor line.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Notice {
    /// Stable id: what a detail overlay or a test addresses it by.
    pub id: String,
    /// The sentence, already in the supervisor's voice.
    pub text: String,
    /// Unix seconds when it was posted.
    pub at: u64,
    /// The ticket it is about, empty when it is about the board itself.
    #[serde(default)]
    pub ticket: String,
}

impl Notice {
    /// A line about a ticket.
    pub fn about(
        id: impl Into<String>,
        ticket: impl Into<String>,
        text: impl Into<String>,
        at: u64,
    ) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            at,
            ticket: ticket.into(),
        }
    }

    /// A line about the board (a monitor, a plan, a refusal).
    pub fn board(id: impl Into<String>, text: impl Into<String>, at: u64) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            at,
            ticket: String::new(),
        }
    }
}

/// The CHAT line a turn that could not go on posts about its ticket.
///
/// A failed or blocked turn is the one report a person must be able to read
/// without opening anything: the session row only says `✗ failed`, and the
/// reason lives in the result card, which is behind the hub's detail overlay.
/// So the supervisor says it in its own voice, at the moment it records the
/// report, and CHAT carries the reason for every transport (daemon, in-process,
/// watchdog reap) because this is the one writer of that state.
///
/// The reason is the report's own summary — the executor's diagnosis
/// (`worker ended with Fatal (category …)`, `stalled: no worker output for …`)
/// — collapsed to one line and bounded, never re-worded. The glyph is the
/// palette's: `✗` for a failure, `▲` for work that needs the person.
pub fn failure_line(title: &str, state: crate::domain::ReportState, reason: &str) -> String {
    let who = if title.trim().is_empty() {
        "会话"
    } else {
        title.trim()
    };
    let one_line = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let reason = crate::card::limit_tokens(one_line.trim(), FAILURE_REASON_TOKENS);
    match state {
        crate::domain::ReportState::Failed => format!("✗ {who} 失败：{reason}"),
        crate::domain::ReportState::Blocked => format!("▲ {who} 无法继续：{reason}"),
        _ => format!("▲ {who}：{reason}"),
    }
}

/// How much of a failure's reason a CHAT line keeps, in tokens.
///
/// Enough for the executor's whole diagnosis (`worker ended with Fatal
/// (category Some("llm"))` is 9) while a runaway provider body cannot bury the
/// board; the full text stays in the result card.
pub const FAILURE_REASON_TOKENS: u32 = 80;

/// How much of a timer's task text a skip line keeps, in characters.
///
/// A timer's task is a person's whole instruction, which can be a paragraph;
/// the line names the schedule, not the work, so a prefix is enough to tell
/// two timers apart in CHAT.
pub const TIMER_TASK_CHARS: usize = 32;

/// The CHAT line for a timer fire the supervisor skipped.
///
/// A ticket waiting on a person — its last report was `blocked`/`failed` and
/// nobody has spoken since, or the retry it scheduled is still backing off —
/// cannot run a turn, so a fired timer would only stack dead queued work. The
/// supervisor says it skipped the slot instead of silently dropping the fire,
/// and the schedule still advances: a skipped slot is not a paused timer.
pub fn timer_skipped_line(title: &str, task: &str, reason: &str) -> String {
    let who = if title.trim().is_empty() {
        "会话"
    } else {
        title.trim()
    };
    let full_task = task.trim();
    let truncated = full_task.chars().count() > TIMER_TASK_CHARS;
    let mut short: String = full_task.chars().take(TIMER_TASK_CHARS).collect();
    if truncated {
        short.push('…');
    }
    let task = if short.is_empty() {
        "定时任务"
    } else {
        short.as_str()
    };
    format!("▲ 定时任务 '{task}' 跳过：工单 '{who}' 等待中（{reason}）")
}

/// The CHAT line for queued work the supervisor dropped.
///
/// `next_effect` purges an effect whose ticket can never run it — the ticket is
/// over, or a prerequisite will never deliver. The effect is gone, but the
/// unread inputs it would have run are still on the ticket, so the person must
/// be told: the work is not lost, it waits for the ticket to be retried, and
/// silence here is exactly the "queued forever" the board must never show.
///
/// `retryable` distinguishes the two reasons. Work under a doomed prerequisite
/// comes back when that ticket is retried, so the line promises exactly that;
/// an ended ticket can never be retried, and saying otherwise would be a
/// promise the supervisor cannot keep.
pub fn dropped_work_line(title: &str, reason: &str, inputs: usize, retryable: bool) -> String {
    let who = if title.trim().is_empty() {
        "会话"
    } else {
        title.trim()
    };
    let reason = reason.trim();
    let reason = if reason.is_empty() {
        "工单无法继续"
    } else {
        reason
    };
    let tail = if retryable {
        format!("{inputs} 条待执行输入在工单重试前不会运行")
    } else {
        format!("{inputs} 条待执行输入不会再运行")
    };
    format!("▲ 丢弃了 '{who}' 的排队工作：{reason}，{tail}")
}

/// Keep a notice log bounded, oldest first.
///
/// Pending questions and open tickets are not a concern here: a notice is
/// history, so dropping the oldest is always safe — the panel would have
/// scrolled past it anyway.
pub fn trim(notices: &mut Vec<Notice>) {
    let excess = notices.len().saturating_sub(NOTICE_KEEP);
    if excess > 0 {
        notices.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_is_bounded_to_the_log_capacity() {
        let mut log: Vec<Notice> = (0..NOTICE_KEEP + 5)
            .map(|i| Notice::board(format!("n-{i}"), format!("line {i}"), i as u64))
            .collect();
        trim(&mut log);
        assert_eq!(log.len(), NOTICE_KEEP);
        assert_eq!(log.first().map(|n| n.id.as_str()), Some("n-5"));
        assert_eq!(
            log.last().map(|n| n.text.as_str()),
            Some(format!("line {}", NOTICE_KEEP + 4).as_str())
        );
    }

    #[test]
    fn a_board_notice_has_no_ticket_and_a_ticket_notice_does() {
        assert_eq!(Notice::board("n-1", "disk 越界", 5).ticket, "");
        let about = Notice::about("n-2", "tk-1", "s1 完成", 6);
        assert_eq!(about.ticket, "tk-1");
        assert_eq!(about.at, 6);
    }

    #[test]
    fn a_failure_line_names_the_ticket_and_keeps_the_executors_reason() {
        use crate::domain::ReportState;
        let line = failure_line(
            "rotate the tokens",
            ReportState::Failed,
            "worker ended with Fatal (category Some(\"llm\"))",
        );
        assert_eq!(
            line,
            "✗ rotate the tokens 失败：worker ended with Fatal (category Some(\"llm\"))"
        );
        let blocked = failure_line("refactor", ReportState::Blocked, "turn budget spent");
        assert!(
            blocked.starts_with("▲ refactor 无法继续："),
            "a blocked turn is not a failure: {blocked}"
        );
    }

    #[test]
    fn a_failure_line_is_one_line_and_bounded() {
        use crate::domain::ReportState;
        let reason = format!("provider said\n\n  {}\r\n", "x".repeat(4_000));
        let line = failure_line("t", ReportState::Failed, &reason);
        assert!(!line.contains('\n') && !line.contains('\r'), "{line}");
        assert!(
            crate::card::tokens_of(&line) <= FAILURE_REASON_TOKENS + 24,
            "a runaway reason must be cut: {} tokens",
            crate::card::tokens_of(&line)
        );
        // An untitled ticket still reads as a sentence, never as `✗  失败：`.
        let untitled = failure_line("  ", ReportState::Failed, "boom");
        assert_eq!(untitled, "✗ 会话 失败：boom");
    }

    #[test]
    fn a_timer_skip_line_names_the_task_the_ticket_and_the_wait() {
        let line = timer_skipped_line("rotate the tokens", "check the rotation", "retry/backoff");
        assert_eq!(
            line,
            "▲ 定时任务 'check the rotation' 跳过：工单 'rotate the tokens' 等待中（retry/backoff）"
        );
        // A long task is a prefix, so a paragraph cannot bury the line.
        let long = timer_skipped_line("t", &"x".repeat(500), "retry/backoff");
        assert!(
            long.chars().count() < TIMER_TASK_CHARS + 80,
            "the task is bounded: {} chars",
            long.chars().count()
        );
        // An untitled ticket and an empty task still read as a sentence.
        assert_eq!(
            timer_skipped_line("  ", "  ", "retry/backoff"),
            "▲ 定时任务 '定时任务' 跳过：工单 '会话' 等待中（retry/backoff）"
        );
    }

    #[test]
    fn a_dropped_work_line_says_whether_the_work_can_come_back() {
        let retryable = dropped_work_line("deploy", "up did not finish", 2, true);
        assert_eq!(
            retryable,
            "▲ 丢弃了 'deploy' 的排队工作：up did not finish，2 条待执行输入在工单重试前不会运行"
        );
        let ended = dropped_work_line("deploy", "工单已结束", 1, false);
        assert!(
            ended.contains("1 条待执行输入不会再运行"),
            "an ended ticket promises nothing: {ended}"
        );
        // An untitled ticket still reads as a sentence.
        assert!(dropped_work_line("  ", "", 1, true).contains("'会话'"));
    }
}
