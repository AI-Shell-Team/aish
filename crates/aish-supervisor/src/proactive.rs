//! Proactive supervision: normalized signals, policy gating and an audit log.
//!
//! The supervisor's existing commands are reactive: a person asks, a timer
//! fires, or a worker reports. This module is the small decision plane that
//! sits beside them: a signal arrives, a pure gate decides whether it is worth
//! surfacing, and the outcome is recorded even when the answer is silence.
//!
//! The crate is a leaf and has no config or LLM dependency. The daemon maps the
//! config's `supervisor.proactive` section into [`ProactivePolicy`], and the
//! slow planner (when enabled later) only feeds a decision back here.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// How many decision log rows the supervisor keeps in memory and on disk.
///
/// The log is an audit ring, not an archive. Five hundred rows cover a busy
/// board without letting a long-running daemon grow the store without bound.
pub const PROACTIVE_LOG_KEEP: usize = 500;

/// How many signal ids the dedupe ring remembers.
pub const SEEN_SIGNAL_KEEP: usize = 256;

/// How many signals may wait for the slow planner at once.
pub const SLOW_QUEUE_KEEP: usize = 16;

/// How many feedback rows the supervisor keeps.
pub const PROACTIVE_FEEDBACK_KEEP: usize = 100;

/// How long one `not_now` feedback snoozes a dedupe key.
pub const PROACTIVE_SNOOZE_SECS: u64 = 3_600;

/// Most pending digest items kept before a flush is forced.
pub const PROACTIVE_DIGEST_KEEP: usize = 16;

/// Most internal rechecks one follow-up may spend.
pub const PROACTIVE_FOLLOWUP_MAX_CHECKS: u32 = 3;

/// Longest delay an internal follow-up may ask for.
pub const PROACTIVE_FOLLOWUP_MAX_DELAY_SECS: u64 = 3_600;

/// The proactive plane's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProactiveMode {
    /// Existing behavior only; the proactive plane does nothing.
    #[default]
    Legacy,
    /// Evaluate and record decisions, but do not perform any action.
    Shadow,
    /// Evaluate and perform actions allowed by the category policy.
    Active,
}

impl ProactiveMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ProactiveMode::Legacy => "legacy",
            ProactiveMode::Shadow => "shadow",
            ProactiveMode::Active => "active",
        }
    }
}

/// What kind of proactive source a signal belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveCategory {
    Watch,
    Explore,
    Review,
    Timer,
}

impl ProactiveCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            ProactiveCategory::Watch => "watch",
            ProactiveCategory::Explore => "explore",
            ProactiveCategory::Review => "review",
            ProactiveCategory::Timer => "timer",
        }
    }
}

/// How far a proactive decision may go.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ProactiveDepth {
    /// Record only; no user-visible surface.
    #[default]
    Observe,
    /// Post a supervisor notice.
    Notify,
    /// Raise a decision card.
    Ask,
    /// Create an active ticket.
    Act,
}

impl ProactiveDepth {
    pub fn as_str(self) -> &'static str {
        match self {
            ProactiveDepth::Observe => "observe",
            ProactiveDepth::Notify => "notify",
            ProactiveDepth::Ask => "ask",
            ProactiveDepth::Act => "act",
        }
    }
}

impl std::str::FromStr for ProactiveDepth {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "observe" => Ok(ProactiveDepth::Observe),
            "notify" => Ok(ProactiveDepth::Notify),
            "ask" => Ok(ProactiveDepth::Ask),
            "act" => Ok(ProactiveDepth::Act),
            other => Err(format!(
                "unknown proactive depth: {other} (observe|notify|ask|act)"
            )),
        }
    }
}

/// The verdict of one proactive evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProactiveVerdict {
    /// No action; the reason is in the decision.
    Silent,
    /// Evaluated, but waiting for a later opportunity.
    Wait,
    /// Worth acting on at the recorded depth.
    Act,
}

impl ProactiveVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            ProactiveVerdict::Silent => "silent",
            ProactiveVerdict::Wait => "wait",
            ProactiveVerdict::Act => "act",
        }
    }
}

/// Why a signal was suppressed, or why a decision is only an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionReason {
    ModeLegacy,
    CategoryDisabled,
    DuplicateSignal,
    Cooldown,
    HourlyCap,
    DailyCap,
    QuietHours,
    MaxOpenCards,
    DepthCap,
    NoEvidence,
    CategoryMuted,
    Snoozed,
    OpenTicket,
}

impl SuppressionReason {
    /// Short Chinese explanation of why the signal was held back.
    pub fn why_label(self) -> &'static str {
        match self {
            SuppressionReason::ModeLegacy => "模式为 legacy",
            SuppressionReason::CategoryDisabled => "类别已关闭",
            SuppressionReason::DuplicateSignal => "重复信号",
            SuppressionReason::Cooldown => "冷却中",
            SuppressionReason::HourlyCap => "超出每小时上限",
            SuppressionReason::DailyCap => "超出每日上限",
            SuppressionReason::QuietHours => "静默时段",
            SuppressionReason::MaxOpenCards => "待处理卡片已满",
            SuppressionReason::DepthCap => "超过类别深度上限",
            SuppressionReason::NoEvidence => "证据不足",
            SuppressionReason::CategoryMuted => "类别已静音",
            SuppressionReason::Snoozed => "已延后",
            SuppressionReason::OpenTicket => "已有处理中工单",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SuppressionReason::ModeLegacy => "mode_legacy",
            SuppressionReason::CategoryDisabled => "category_disabled",
            SuppressionReason::DuplicateSignal => "duplicate_signal",
            SuppressionReason::Cooldown => "cooldown",
            SuppressionReason::HourlyCap => "hourly_cap",
            SuppressionReason::DailyCap => "daily_cap",
            SuppressionReason::QuietHours => "quiet_hours",
            SuppressionReason::MaxOpenCards => "max_open_cards",
            SuppressionReason::DepthCap => "depth_cap",
            SuppressionReason::NoEvidence => "no_evidence",
            SuppressionReason::CategoryMuted => "category_muted",
            SuppressionReason::Snoozed => "snoozed",
            SuppressionReason::OpenTicket => "open_ticket",
        }
    }
}

/// Bounded, typed evidence for a signal.
///
/// Free-form text is deliberately not accepted here: the supervisor must only
/// reason about facts it already owns, never about a worker's transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalEvidence {
    Watch {
        id: String,
        name: String,
        value: String,
        limit: String,
        above: bool,
    },
    Timer {
        timer_id: String,
        /// Scheduled task text; empty for signals persisted before it existed.
        #[serde(default)]
        task: String,
        failures: u32,
        muted: bool,
    },
    Explore {
        watch_id: String,
        name: String,
        kind: String,
        limit: f64,
        why: String,
    },
    Review {
        ticket: String,
        verdict: String,
        reviewed: bool,
    },
}

impl SignalEvidence {
    /// One-line evidence strings for the decision record.
    pub fn summary(&self) -> Vec<String> {
        match self {
            SignalEvidence::Watch {
                id,
                name,
                value,
                limit,
                above,
            } => vec![format!(
                "watch {} ({}): {} {} {}",
                name,
                id,
                value,
                if *above { ">=" } else { "<" },
                limit
            )],
            SignalEvidence::Timer {
                timer_id,
                task,
                failures,
                muted,
            } => {
                let task = task.trim();
                if task.is_empty() {
                    vec![format!(
                        "timer {timer_id}: failures={failures}, muted={muted}"
                    )]
                } else {
                    vec![format!(
                        "timer {timer_id} ({}): failures={failures}, muted={muted}",
                        aish_core::one_line(task, 160)
                    )]
                }
            }
            SignalEvidence::Explore {
                watch_id,
                name,
                kind,
                limit,
                why,
            } => vec![format!(
                "watch {} ({}): proposed {kind} limit {limit}; {why}",
                name, watch_id
            )],
            SignalEvidence::Review {
                ticket,
                verdict,
                reviewed,
            } => vec![format!(
                "ticket {ticket}: review verdict={verdict}, reviewed={reviewed}"
            )],
        }
    }

    /// Whether the evidence carries enough content to base a decision on.
    pub fn is_empty(&self) -> bool {
        match self {
            SignalEvidence::Watch { name, value, .. } => {
                name.trim().is_empty() && value.trim().is_empty()
            }
            SignalEvidence::Timer { timer_id, .. } => timer_id.trim().is_empty(),
            SignalEvidence::Explore { watch_id, .. } => watch_id.trim().is_empty(),
            SignalEvidence::Review { ticket, .. } => ticket.trim().is_empty(),
        }
    }

    /// The supervisor-voice line a `notify` action posts.
    pub fn notification(&self) -> String {
        match self {
            SignalEvidence::Watch {
                name,
                value,
                limit,
                above,
                ..
            } => format!(
                "▲ {} {} {}，阈值 {}",
                name,
                if *above { "超过" } else { "低于" },
                value,
                limit
            ),
            SignalEvidence::Timer {
                timer_id,
                task,
                failures,
                muted,
            } => {
                let task = task.trim();
                let label = if task.is_empty() {
                    timer_id.clone()
                } else {
                    format!("{}（{timer_id}）", aish_core::one_line(task, 60))
                };
                if *muted {
                    format!("▲ 定时任务 {label} 连续失败 {failures} 次，已暂停")
                } else {
                    format!("▲ 定时任务 {label} 连续失败 {failures} 次")
                }
            }
            SignalEvidence::Explore { name, why, .. } => {
                format!("▲ 监控建议（{name}）：{why}")
            }
            SignalEvidence::Review {
                ticket, verdict, ..
            } => format!("▲ 任务 {ticket} 复盘结论：{verdict}"),
        }
    }
}

/// One normalized proactive event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProactiveSignal {
    /// Content-addressed id; the same observation always has the same id.
    pub id: String,
    pub category: ProactiveCategory,
    /// The watch/timer/ticket id this signal is about.
    pub subject: String,
    /// When the observation happened, in unix seconds.
    pub observed_at: u64,
    pub evidence: SignalEvidence,
}

impl ProactiveSignal {
    fn content_id(
        category: ProactiveCategory,
        subject: &str,
        evidence: &SignalEvidence,
        at: u64,
    ) -> String {
        let payload = serde_json::to_vec(&(category, subject, evidence, at)).unwrap_or_default();
        let hash = blake3::hash(&payload).to_hex().to_string();
        format!("ps-{}", &hash[..24])
    }

    fn new(
        category: ProactiveCategory,
        subject: impl Into<String>,
        evidence: SignalEvidence,
        at: u64,
    ) -> Self {
        let subject = subject.into();
        let id = Self::content_id(category, &subject, &evidence, at);
        Self {
            id,
            category,
            subject,
            observed_at: at,
            evidence,
        }
    }

    /// A watch that just crossed its threshold.
    pub fn watch_breach(breach: &crate::watch::WatchBreach, at: u64) -> Self {
        let evidence = SignalEvidence::Watch {
            id: breach.id.clone(),
            name: breach.name.clone(),
            value: breach.value.clone(),
            limit: breach.limit.clone(),
            above: breach.above,
        };
        Self::new(ProactiveCategory::Watch, breach.id.clone(), evidence, at)
    }

    /// A timer that failed a turn or was paused by the fatigue limit.
    pub fn timer_health(
        timer_id: &str,
        task: &str,
        health: &crate::store::TimerHealth,
        at: u64,
    ) -> Self {
        let evidence = SignalEvidence::Timer {
            timer_id: timer_id.to_string(),
            task: task.to_string(),
            failures: health.failures,
            muted: health.muted,
        };
        Self::new(ProactiveCategory::Timer, timer_id, evidence, at)
    }

    /// A monitor proposal candidate from the exploration plugin.
    pub fn explore_candidate(
        watch_id: &str,
        name: &str,
        kind: &str,
        limit: f64,
        why: &str,
        at: u64,
    ) -> Self {
        let evidence = SignalEvidence::Explore {
            watch_id: watch_id.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            limit,
            why: why.to_string(),
        };
        Self::new(ProactiveCategory::Explore, watch_id, evidence, at)
    }

    /// A review verdict about a ticket.
    pub fn review_verdict(ticket: &str, verdict: &str, reviewed: bool, at: u64) -> Self {
        let evidence = SignalEvidence::Review {
            ticket: ticket.to_string(),
            verdict: verdict.to_string(),
            reviewed,
        };
        Self::new(ProactiveCategory::Review, ticket, evidence, at)
    }

    /// The de-duplication key shared by cooldown and frequency accounting.
    pub fn dedupe_key(&self) -> String {
        format!("{}:{}", self.category.as_str(), self.subject)
    }
}

/// One decision taken by the proactive gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProactiveDecision {
    pub signal_id: String,
    pub category: ProactiveCategory,
    pub verdict: ProactiveVerdict,
    pub depth: ProactiveDepth,
    pub reason: String,
    pub evidence: Vec<String>,
    pub dedupe_key: String,
    pub suppressed_by: Option<SuppressionReason>,
    pub evaluated_at: u64,
    #[serde(default)]
    pub next_check_at: u64,
    #[serde(default)]
    pub expires_at: u64,
}

impl ProactiveDecision {
    /// One short structured Chinese line explaining why the decision landed.
    ///
    /// The wording is derived from the structured fields only, so the board
    /// and the timeline never have to parse free-form LLM rationale.
    pub fn why_line(&self) -> String {
        match self.verdict {
            ProactiveVerdict::Silent => {
                let detail = match self.suppressed_by {
                    Some(reason) => reason.why_label().to_string(),
                    None => one_line(&self.reason, 80),
                };
                format!("沉默：{detail}")
            }
            ProactiveVerdict::Wait => {
                let detail = one_line(&self.reason, 80);
                format!("等待：{detail}")
            }
            ProactiveVerdict::Act => {
                let prefix = match self.depth {
                    ProactiveDepth::Observe => "记录",
                    ProactiveDepth::Notify => "提醒",
                    ProactiveDepth::Ask => "建议",
                    ProactiveDepth::Act => "自动处理",
                };
                let detail = one_line(&self.reason, 80);
                format!("{prefix}：{detail}")
            }
        }
    }

    pub fn suppressed(
        signal: &ProactiveSignal,
        depth: ProactiveDepth,
        reason: SuppressionReason,
        now: u64,
    ) -> Self {
        Self {
            signal_id: signal.id.clone(),
            category: signal.category,
            verdict: ProactiveVerdict::Silent,
            depth,
            reason: format!("{reason:?}"),
            evidence: signal.evidence.summary(),
            dedupe_key: signal.dedupe_key(),
            suppressed_by: Some(reason),
            evaluated_at: now,
            next_check_at: 0,
            expires_at: 0,
        }
    }
}

/// How many proactive re-dispatches deep a chain may go.
///
/// The first proactive ticket has `chain_depth == 1`; a signal produced by that
/// ticket may not open another proactive ticket unless this limit is raised.
pub const PROACTIVE_MAX_CHAIN_DEPTH: u8 = 1;

/// A request to open one proactive ticket.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProactiveTicketRequest {
    /// The signal that justified the work.
    pub signal_id: String,
    pub category: ProactiveCategory,
    /// The watch/timer/ticket id the decision is about.
    pub subject: String,
    /// The self-contained task text handed to the worker.
    pub task: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// Depth of the source ticket; the new ticket records `chain_depth + 1`.
    #[serde(default)]
    pub chain_depth: u8,
}

/// An action a proactive decision may perform.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProactiveAction {
    Notify {
        message: String,
    },
    ProposeWatch {
        spec: crate::watch::WatchSpec,
        why: String,
    },
    OpenTicket {
        signal_id: String,
        category: ProactiveCategory,
        subject: String,
        task: String,
        #[serde(default)]
        acceptance: Vec<String>,
        #[serde(default)]
        chain_depth: u8,
        /// Execute `task` as a literal shell command in the runtime instead of
        /// handing it to an LLM worker. Still gated by policy and security.
        #[serde(default)]
        direct_command: bool,
    },
}

impl ProactiveAction {
    /// One bounded summary line for a decision card.
    pub fn summary(&self) -> String {
        match self {
            ProactiveAction::Notify { message } => format!("通知：{message}"),
            ProactiveAction::ProposeWatch { spec, why } => {
                format!("监控建议：{} — {why}", spec.describe())
            }
            ProactiveAction::OpenTicket {
                task,
                direct_command: true,
                ..
            } => {
                // The card is the consent surface: show the whole command, not
                // a truncated preview that hides a trailing shell operator.
                format!("运行命令：{task}")
            }
            ProactiveAction::OpenTicket { task, .. } => {
                format!("新任务：{}", crate::proactive::one_line(task, 120))
            }
        }
    }
}

/// Collapse whitespace and bound a task line for card display.
fn one_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(max_chars).collect();
    if collapsed.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// What actually happened after a decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveOutcome {
    Logged,
    Queued,
    Digest,
    Applied(String),
    Notice(String),
    Card(String),
    Ticket(String),
    Refused(String),
}

impl std::fmt::Display for ProactiveOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProactiveOutcome::Logged => f.write_str("logged"),
            ProactiveOutcome::Queued => f.write_str("queued"),
            ProactiveOutcome::Digest => f.write_str("digest"),
            ProactiveOutcome::Applied(detail) => write!(f, "applied: {detail}"),
            ProactiveOutcome::Notice(id) => write!(f, "notice: {id}"),
            ProactiveOutcome::Card(id) => write!(f, "card: {id}"),
            ProactiveOutcome::Ticket(id) => write!(f, "ticket: {id}"),
            ProactiveOutcome::Refused(reason) => write!(f, "refused: {reason}"),
        }
    }
}

/// One row of the proactive audit log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProactiveLogEntry {
    #[serde(default)]
    pub seq: u64,
    pub signal_id: String,
    pub category: ProactiveCategory,
    pub decision: ProactiveDecision,
    #[serde(default)]
    pub action: Option<ProactiveAction>,
    pub outcome: ProactiveOutcome,
    pub created_at: u64,
}

/// One state transition inside a proactive signal's timeline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveTimelineEvent {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub verdict: String,
    #[serde(default)]
    pub depth: String,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub suppressed_by: String,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub created_at: u64,
}

/// One proactive signal, grouped across every audit row that shares its id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveTimelineEntry {
    #[serde(default)]
    pub signal_id: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub verdict: String,
    #[serde(default)]
    pub silent: bool,
    #[serde(default)]
    pub depth: String,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub suppressed_by: String,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub events: Vec<ProactiveTimelineEvent>,
}

/// Group audit-log rows by signal id, keeping event order and the last `keep`
/// distinct signals (ordered by their latest event).
pub fn timeline_from_log(log: &[ProactiveLogEntry], keep: usize) -> Vec<ProactiveTimelineEntry> {
    let mut timeline: Vec<ProactiveTimelineEntry> = Vec::new();
    for row in log {
        // Disabled categories (and legacy mode) are bookkeeping noise, not
        // decisions the person needs to see. Keep the wire log intact for
        // audit, but keep them out of the user-facing timeline.
        if matches!(
            row.decision.suppressed_by,
            Some(SuppressionReason::CategoryDisabled | SuppressionReason::ModeLegacy)
        ) {
            continue;
        }
        let suppressed_by = row
            .decision
            .suppressed_by
            .map(SuppressionReason::as_str)
            .unwrap_or_default()
            .to_string();
        let event = ProactiveTimelineEvent {
            seq: row.seq,
            verdict: row.decision.verdict.as_str().to_string(),
            depth: row.decision.depth.as_str().to_string(),
            outcome: row.outcome.to_string(),
            suppressed_by,
            why: row.decision.why_line(),
            created_at: row.created_at,
        };
        let category = row.category.as_str().to_string();
        if let Some(index) = timeline
            .iter()
            .position(|entry| entry.signal_id == row.signal_id)
        {
            let mut entry = timeline.remove(index);
            // A duplicate-suppressed log line only appends an event; it must
            // not overwrite the summary of an already actioned signal with
            // `silent/logged`.
            let duplicate_event = matches!(
                row.decision.suppressed_by,
                Some(SuppressionReason::DuplicateSignal)
            ) && matches!(row.outcome, ProactiveOutcome::Logged);
            if !duplicate_event {
                entry.category = category;
                entry.verdict = event.verdict.clone();
                entry.silent = event.verdict == ProactiveVerdict::Silent.as_str();
                entry.depth = event.depth.clone();
                entry.outcome = event.outcome.clone();
                entry.suppressed_by = event.suppressed_by.clone();
                entry.why = event.why.clone();
            }
            entry.updated_at = event.created_at;
            entry.events.push(event);
            timeline.push(entry);
        } else {
            timeline.push(ProactiveTimelineEntry {
                signal_id: row.signal_id.clone(),
                category,
                verdict: event.verdict.clone(),
                silent: event.verdict == ProactiveVerdict::Silent.as_str(),
                depth: event.depth.clone(),
                outcome: event.outcome.clone(),
                suppressed_by: event.suppressed_by.clone(),
                why: event.why.clone(),
                created_at: event.created_at,
                updated_at: event.created_at,
                events: vec![event],
            });
        }
    }
    if timeline.len() > keep {
        timeline.drain(..timeline.len() - keep);
    }
    timeline
}

/// A validated slow-planner reply, before policy checks and logging.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProactiveReply {
    pub verdict: ProactiveVerdict,
    pub depth: ProactiveDepth,
    pub rationale: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// Durable summaries the slow judge extracted while reasoning about the
    /// signal (focus/project/host/skill facts, preferences, environment).
    #[serde(default)]
    pub remember: Vec<crate::memory::MemoryDraft>,
    /// Optional monitor proposal. It only becomes an approval card; nothing is
    /// installed without the person's answer.
    #[serde(default)]
    pub watch: Option<crate::watch::WatchProposal>,
    /// Optional short literal command for a direct check, without a process
    /// worker or LLM. Still gated by policy and the security layer.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub next_check_at: u64,
    #[serde(default)]
    pub expires_at: u64,
}

/// How the person reacted to one proactive decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveFeedbackKind {
    Useful,
    NotUseful,
    NotNow,
    MuteCategory,
    UnmuteCategory,
}

impl ProactiveFeedbackKind {
    /// Stable lowercase label used by prompts, logs and tests.
    pub fn as_str(&self) -> &'static str {
        match self {
            ProactiveFeedbackKind::Useful => "useful",
            ProactiveFeedbackKind::NotUseful => "not_useful",
            ProactiveFeedbackKind::NotNow => "not_now",
            ProactiveFeedbackKind::MuteCategory => "mute_category",
            ProactiveFeedbackKind::UnmuteCategory => "unmute_category",
        }
    }
}

impl std::str::FromStr for ProactiveFeedbackKind {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "useful" => Ok(ProactiveFeedbackKind::Useful),
            "not_useful" | "not-useful" => Ok(ProactiveFeedbackKind::NotUseful),
            "not_now" | "not-now" => Ok(ProactiveFeedbackKind::NotNow),
            "mute_category" | "mute-category" => Ok(ProactiveFeedbackKind::MuteCategory),
            "unmute_category" | "unmute-category" => Ok(ProactiveFeedbackKind::UnmuteCategory),
            other => Err(format!("unknown proactive feedback kind: {other}")),
        }
    }
}

/// One feedback row, kept with the decision plane state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProactiveFeedback {
    pub signal_id: String,
    pub category: ProactiveCategory,
    pub subject: String,
    pub kind: ProactiveFeedbackKind,
    pub at: u64,
}

/// One queued item waiting for the digest flush.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingDigest {
    pub id: String,
    pub signal_id: String,
    pub category: ProactiveCategory,
    pub subject: String,
    pub text: String,
    pub at: u64,
}

/// One internal bounded recheck of a previous signal.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProactiveFollowup {
    pub id: String,
    pub signal: ProactiveSignal,
    pub due_at: u64,
    pub interval_secs: u64,
    pub max_checks: u32,
    #[serde(default)]
    pub attempts: u32,
    pub expires_at: u64,
}

/// Limits for one proactive category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CategoryPolicy {
    pub enabled: bool,
    pub max_depth: ProactiveDepth,
    pub cooldown_secs: u64,
    pub hourly_cap: u32,
    pub daily_cap: u32,
    pub allow_auto_ticket: bool,
}

impl Default for CategoryPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_depth: ProactiveDepth::Notify,
            cooldown_secs: 300,
            hourly_cap: 4,
            daily_cap: 20,
            allow_auto_ticket: false,
        }
    }
}

/// Quiet hours in minutes from midnight.
///
/// `offset_minutes` is `None` for the process-local clock, or a fixed offset
/// east of UTC (for example `Some(0)` for `UTC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start_minute: u16,
    pub end_minute: u16,
    #[serde(default)]
    pub offset_minutes: Option<i32>,
}

impl QuietHours {
    /// Parse `HH:MM` bounds plus a supported timezone name.
    ///
    /// Supported timezone values are `local`/empty, `UTC`/`Z`, and fixed
    /// offsets like `UTC+8`, `UTC-05:00`, `+08:00`. Unsupported names are
    /// rejected instead of silently disabling the quiet-hours window.
    pub fn parse_with_timezone(start: &str, end: &str, timezone: &str) -> Result<Self, String> {
        let start_minute =
            parse_hhmm(start).ok_or_else(|| format!("invalid quiet-hours start `{start}`"))?;
        let end_minute =
            parse_hhmm(end).ok_or_else(|| format!("invalid quiet-hours end `{end}`"))?;
        let offset_minutes = parse_timezone_offset(timezone)?;
        Ok(Self {
            start_minute,
            end_minute,
            offset_minutes,
        })
    }

    /// Whether `now` falls inside the configured window.
    pub fn contains(&self, now: u64) -> bool {
        let minute = minute_of_day(now, self.offset_minutes);
        if self.start_minute == self.end_minute {
            return false;
        }
        if self.start_minute < self.end_minute {
            minute >= self.start_minute && minute < self.end_minute
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

fn parse_timezone_offset(timezone: &str) -> Result<Option<i32>, String> {
    let trimmed = timezone.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("local") {
        return Ok(None);
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if lower == "utc" || lower == "z" {
        return Ok(Some(0));
    } else if let Some(rest) = trimmed
        .strip_prefix("UTC")
        .or_else(|| trimmed.strip_prefix("utc"))
    {
        rest.trim()
    } else {
        trimmed
    };
    if rest.is_empty() {
        return Ok(Some(0));
    }
    let (sign, digits) = match rest.as_bytes().first() {
        Some(b'+') => (1i32, &rest[1..]),
        Some(b'-') => (-1i32, &rest[1..]),
        _ => {
            return Err(format!(
                "unsupported quiet-hours timezone `{timezone}` (use local, UTC, or UTC±HH:MM)"
            ));
        }
    };
    let (hours, minutes) = match digits.split_once(':') {
        Some((h, m)) => (h, m),
        None => (digits, "0"),
    };
    let hours: i32 = hours
        .trim()
        .parse()
        .map_err(|_| format!("invalid quiet-hours timezone `{timezone}`"))?;
    let minutes: i32 = minutes
        .trim()
        .parse()
        .map_err(|_| format!("invalid quiet-hours timezone `{timezone}`"))?;
    if hours > 14 || minutes > 59 {
        return Err(format!("invalid quiet-hours timezone offset `{timezone}`"));
    }
    Ok(Some(sign * (hours * 60 + minutes)))
}

/// Parse `HH:MM` (24-hour) into minutes from midnight.
pub fn parse_hhmm(text: &str) -> Option<u16> {
    let (hour, minute) = text.trim().split_once(':')?;
    let hour: u16 = hour.trim().parse().ok()?;
    let minute: u16 = minute.trim().parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(hour * 60 + minute)
}

fn minute_of_day(now: u64, offset_minutes: Option<i32>) -> u16 {
    match offset_minutes {
        None => local_minute_of_day(now),
        Some(offset) => {
            let minutes = (now / 60) as i64 + i64::from(offset);
            (minutes.rem_euclid(1440)) as u16
        }
    }
}

fn local_minute_of_day(now: u64) -> u16 {
    // SAFETY: localtime_r writes into a caller-owned `tm` and never retains the
    // pointer. The time value is a plain `time_t`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = now as libc::time_t;
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    (tm.tm_hour as u16 * 60 + tm.tm_min as u16) % 1440
}

/// Slow-judge budget and sampling configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlowJudgePolicy {
    pub enabled: bool,
    pub budget_per_hour: u32,
    pub temperature: f64,
    pub max_tokens: u32,
}

impl Default for SlowJudgePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            budget_per_hour: 10,
            temperature: 0.2,
            max_tokens: 4096,
        }
    }
}

/// The runtime policy the daemon installs on the supervisor.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProactivePolicy {
    pub mode: ProactiveMode,
    pub categories: BTreeMap<ProactiveCategory, CategoryPolicy>,
    pub quiet_hours: Option<QuietHours>,
    pub max_open_cards: usize,
    pub slow_judge: SlowJudgePolicy,
    /// When non-zero, proactive notices queue into one digest on this cadence.
    #[serde(default)]
    pub digest_window_secs: u64,
    /// Most pending notices before a digest flush is forced.
    #[serde(default)]
    pub digest_max_items: usize,
}

impl ProactivePolicy {
    /// The policy that names a category, or the disabled default.
    pub fn category(&self, category: ProactiveCategory) -> CategoryPolicy {
        self.categories.get(&category).copied().unwrap_or_default()
    }
}

/// Durable runtime state kept beside the config policy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProactiveState {
    /// Recently evaluated signal ids, newest last.
    #[serde(default)]
    pub seen_signals: Vec<String>,
    /// Last action timestamp per dedupe key.
    #[serde(default)]
    pub last_action_at: BTreeMap<String, u64>,
    /// Hour-bucket counts (`category:epoch_hour`) for frequency caps.
    #[serde(default)]
    pub hourly_counts: BTreeMap<String, u32>,
    /// Day-bucket counts (`category:epoch_day`) for frequency caps.
    #[serde(default)]
    pub daily_counts: BTreeMap<String, u32>,
    /// Slow-judge call counts per hour bucket.
    #[serde(default)]
    pub slow_judge_calls: BTreeMap<String, u32>,
    /// Signals waiting for the optional slow planner, oldest first.
    #[serde(default)]
    pub pending_slow: Vec<ProactiveSignal>,
    /// Recent feedback rows, oldest first, bounded.
    #[serde(default)]
    pub feedback: Vec<ProactiveFeedback>,
    /// Consecutive `not_useful` count per category, used to stretch cooldowns.
    #[serde(default)]
    pub feedback_streaks: BTreeMap<String, u32>,
    /// Per-dedupe-key snooze deadlines from `not_now`.
    #[serde(default)]
    pub snooze_until: BTreeMap<String, u64>,
    /// Categories muted at runtime by feedback.
    #[serde(default)]
    pub muted_categories: Vec<ProactiveCategory>,
    /// Notices waiting for the digest flush.
    #[serde(default)]
    pub pending_digest: Vec<PendingDigest>,
    /// Internal bounded rechecks of earlier signals.
    #[serde(default)]
    pub followups: Vec<ProactiveFollowup>,
    /// Number of Wait-triggered rechecks scheduled per canonical dedupe key.
    #[serde(default)]
    pub followup_counts: BTreeMap<String, u32>,
    /// Last time any signal was evaluated.
    #[serde(default)]
    pub last_evaluated_at: u64,
}

impl ProactiveState {
    pub fn is_empty(&self) -> bool {
        self.seen_signals.is_empty()
            && self.last_action_at.is_empty()
            && self.hourly_counts.is_empty()
            && self.daily_counts.is_empty()
            && self.slow_judge_calls.is_empty()
            && self.pending_slow.is_empty()
            && self.feedback.is_empty()
            && self.feedback_streaks.is_empty()
            && self.snooze_until.is_empty()
            && self.muted_categories.is_empty()
            && self.pending_digest.is_empty()
            && self.followups.is_empty()
            && self.followup_counts.is_empty()
            && self.last_evaluated_at == 0
    }

    /// Remember a signal id, keeping the ring bounded.
    pub fn mark_seen(&mut self, signal_id: &str) {
        if self.seen_signals.iter().any(|id| id == signal_id) {
            return;
        }
        self.seen_signals.push(signal_id.to_string());
        let excess = self.seen_signals.len().saturating_sub(SEEN_SIGNAL_KEEP);
        if excess > 0 {
            self.seen_signals.drain(..excess);
        }
    }

    /// Record that an action was taken, updating cooldown and frequency counts.
    pub fn record_action(&mut self, decision: &ProactiveDecision, now: u64) {
        self.mark_seen(&decision.signal_id);
        self.last_action_at.insert(decision.dedupe_key.clone(), now);
        let hour_key = hour_bucket(decision.category, now);
        *self.hourly_counts.entry(hour_key).or_insert(0) += 1;
        let day_key = day_bucket(decision.category, now);
        *self.daily_counts.entry(day_key).or_insert(0) += 1;
        self.followup_counts.remove(&decision.dedupe_key);
        self.last_evaluated_at = now;
        prune_buckets(self, now);
    }
}

fn hour_bucket(category: ProactiveCategory, now: u64) -> String {
    format!("{}:{}", category.as_str(), now / 3600)
}

fn day_bucket(category: ProactiveCategory, now: u64) -> String {
    format!("{}:{}", category.as_str(), now / 86_400)
}

/// Drop counters from closed buckets so the state stays tiny across days.
fn prune_buckets(state: &mut ProactiveState, now: u64) {
    let current_hour = now / 3600;
    state.hourly_counts.retain(|key, _| {
        key.rsplit_once(':')
            .and_then(|(_, value)| value.parse::<u64>().ok())
            .is_some_and(|hour| hour >= current_hour.saturating_sub(1))
    });
    let current_day = now / 86_400;
    state.daily_counts.retain(|key, _| {
        key.rsplit_once(':')
            .and_then(|(_, value)| value.parse::<u64>().ok())
            .is_some_and(|day| day >= current_day.saturating_sub(1))
    });
    state.slow_judge_calls.retain(|key, _| {
        key.rsplit_once(':')
            .and_then(|(_, value)| value.parse::<u64>().ok())
            .is_some_and(|hour| hour >= current_hour.saturating_sub(1))
    });
}

/// Per-category attention usage shown to the board and slow judge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveAttentionView {
    pub category: String,
    pub enabled: bool,
    pub hourly_used: u32,
    pub hourly_cap: u32,
    pub daily_used: u32,
    pub daily_cap: u32,
    pub cooldown_secs: u64,
    pub cooldown_remaining_secs: u64,
    pub muted: bool,
    #[serde(default)]
    pub snoozed_subjects: Vec<String>,
}

/// Build the bounded attention summary for one category at `now`.
pub fn attention_view(
    state: &ProactiveState,
    category: ProactiveCategory,
    policy: &CategoryPolicy,
    now: u64,
) -> ProactiveAttentionView {
    let hourly_used = state
        .hourly_counts
        .get(&hour_bucket(category, now))
        .copied()
        .unwrap_or(0);
    let daily_used = state
        .daily_counts
        .get(&day_bucket(category, now))
        .copied()
        .unwrap_or(0);
    let prefix = format!("{}:", category.as_str());
    let streak = state
        .feedback_streaks
        .get(category.as_str())
        .copied()
        .unwrap_or(0)
        .min(3);
    let cooldown = policy.cooldown_secs.saturating_mul(1 + u64::from(streak));
    let cooldown_remaining_secs = state
        .last_action_at
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(_, last)| cooldown.saturating_sub(now.saturating_sub(*last)))
        .max()
        .unwrap_or(0);
    let mut snoozed_subjects: Vec<String> = state
        .snooze_until
        .iter()
        .filter(|(key, until)| key.starts_with(&prefix) && now < **until)
        .filter_map(|(key, _)| key.strip_prefix(&prefix).map(str::to_string))
        .take(8)
        .collect();
    snoozed_subjects.sort();
    ProactiveAttentionView {
        category: category.as_str().to_string(),
        enabled: policy.enabled,
        hourly_used,
        hourly_cap: policy.hourly_cap,
        daily_used,
        daily_cap: policy.daily_cap,
        cooldown_secs: policy.cooldown_secs,
        cooldown_remaining_secs,
        muted: state.muted_categories.contains(&category),
        snoozed_subjects,
    }
}

/// The default depth a category asks for when its policy allows it.
fn desired_depth(category: ProactiveCategory) -> ProactiveDepth {
    match category {
        ProactiveCategory::Watch => ProactiveDepth::Notify,
        ProactiveCategory::Explore => ProactiveDepth::Ask,
        ProactiveCategory::Timer => ProactiveDepth::Notify,
        ProactiveCategory::Review => ProactiveDepth::Observe,
    }
}

/// Shared policy gate for [`evaluate`] and [`action_suppression`].
///
/// `active_only` makes the slow-judge recheck reject shadow mode as well as
/// legacy mode; `check_duplicate` is skipped there because the signal was
/// already marked seen when it was queued.
#[derive(Clone, Copy)]
struct GateChecks {
    active_only: bool,
    check_duplicate: bool,
}

fn suppression_reason(
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    state: &ProactiveState,
    depth: ProactiveDepth,
    open_cards: usize,
    now: u64,
    checks: GateChecks,
) -> Option<SuppressionReason> {
    if checks.active_only {
        if policy.mode != ProactiveMode::Active {
            return Some(SuppressionReason::ModeLegacy);
        }
    } else if policy.mode == ProactiveMode::Legacy {
        return Some(SuppressionReason::ModeLegacy);
    }
    let category = policy.category(signal.category);
    if !category.enabled {
        return Some(SuppressionReason::CategoryDisabled);
    }
    if state.muted_categories.contains(&signal.category) {
        return Some(SuppressionReason::CategoryMuted);
    }
    if depth > category.max_depth {
        return Some(SuppressionReason::DepthCap);
    }
    if signal.evidence.is_empty() {
        return Some(SuppressionReason::NoEvidence);
    }
    if checks.check_duplicate && state.seen_signals.iter().any(|id| id == &signal.id) {
        return Some(SuppressionReason::DuplicateSignal);
    }
    let dedupe_key = signal.dedupe_key();
    if state
        .snooze_until
        .get(&dedupe_key)
        .is_some_and(|until| now < *until)
    {
        return Some(SuppressionReason::Snoozed);
    }
    if category.cooldown_secs > 0 {
        let streak = state
            .feedback_streaks
            .get(signal.category.as_str())
            .copied()
            .unwrap_or(0)
            .min(3);
        let cooldown = category.cooldown_secs.saturating_mul(1 + u64::from(streak));
        if let Some(last) = state.last_action_at.get(&dedupe_key) {
            if now.saturating_sub(*last) < cooldown {
                return Some(SuppressionReason::Cooldown);
            }
        }
    }
    if category.hourly_cap > 0 {
        let count = state
            .hourly_counts
            .get(&hour_bucket(signal.category, now))
            .copied()
            .unwrap_or(0);
        if count >= category.hourly_cap {
            return Some(SuppressionReason::HourlyCap);
        }
    }
    if category.daily_cap > 0 {
        let count = state
            .daily_counts
            .get(&day_bucket(signal.category, now))
            .copied()
            .unwrap_or(0);
        if count >= category.daily_cap {
            return Some(SuppressionReason::DailyCap);
        }
    }
    if depth >= ProactiveDepth::Notify {
        if let Some(quiet) = policy.quiet_hours {
            if quiet.contains(now) {
                return Some(SuppressionReason::QuietHours);
            }
        }
    }
    if depth >= ProactiveDepth::Ask
        && policy.max_open_cards > 0
        && open_cards >= policy.max_open_cards
    {
        return Some(SuppressionReason::MaxOpenCards);
    }
    None
}

/// Evaluate one signal against the policy and current state.
///
/// Pure and deterministic: it never mutates state or performs IO. The caller
/// records the returned decision and, in active mode, performs its action.
pub fn evaluate(
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    state: &ProactiveState,
    open_cards: usize,
    now: u64,
) -> ProactiveDecision {
    let desired = desired_depth(signal.category);
    if let Some(reason) = suppression_reason(
        signal,
        policy,
        state,
        desired,
        open_cards,
        now,
        GateChecks {
            active_only: false,
            check_duplicate: true,
        },
    ) {
        let depth = match reason {
            SuppressionReason::ModeLegacy
            | SuppressionReason::CategoryDisabled
            | SuppressionReason::CategoryMuted => ProactiveDepth::Observe,
            SuppressionReason::DepthCap => policy.category(signal.category).max_depth,
            _ => desired,
        };
        return ProactiveDecision::suppressed(signal, depth, reason, now);
    }
    ProactiveDecision {
        signal_id: signal.id.clone(),
        category: signal.category,
        verdict: ProactiveVerdict::Act,
        depth: desired,
        reason: "policy allows".to_string(),
        evidence: signal.evidence.summary(),
        dedupe_key: signal.dedupe_key(),
        suppressed_by: None,
        evaluated_at: now,
        next_check_at: 0,
        expires_at: 0,
    }
}

/// Re-check the policy gates immediately before executing a slow-judge action.
///
/// The signal was gated when it entered `pending_slow`, but policy state can
/// change while the model call is in flight (mute, snooze, cooldown, caps,
/// quiet hours, open cards). This helper uses the action's effective depth and
/// intentionally skips the signal-id duplicate check because the signal was
/// already marked seen at enqueue time.
pub fn action_suppression(
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    state: &ProactiveState,
    depth: ProactiveDepth,
    open_cards: usize,
    now: u64,
) -> Option<SuppressionReason> {
    suppression_reason(
        signal,
        policy,
        state,
        depth,
        open_cards,
        now,
        GateChecks {
            active_only: true,
            check_duplicate: false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::WatchBreach;

    fn signal(at: u64) -> ProactiveSignal {
        let breach = WatchBreach {
            id: "disk".to_string(),
            name: "disk usage".to_string(),
            value: "95%".to_string(),
            limit: "90%".to_string(),
            above: true,
        };
        ProactiveSignal::watch_breach(&breach, at)
    }

    fn policy() -> ProactivePolicy {
        let mut categories = BTreeMap::new();
        categories.insert(
            ProactiveCategory::Watch,
            CategoryPolicy {
                enabled: true,
                max_depth: ProactiveDepth::Notify,
                cooldown_secs: 60,
                hourly_cap: 2,
                daily_cap: 10,
                allow_auto_ticket: false,
            },
        );
        ProactivePolicy {
            mode: ProactiveMode::Active,
            categories,
            quiet_hours: None,
            max_open_cards: 1,
            slow_judge: SlowJudgePolicy::default(),
            digest_window_secs: 0,
            digest_max_items: 8,
        }
    }

    #[test]
    fn a_watch_breach_has_a_stable_content_id() {
        let first = signal(100);
        let same = signal(100);
        let later = signal(200);
        assert_eq!(first.id, same.id);
        assert_ne!(first.id, later.id);
        assert!(first.id.starts_with("ps-"));
    }

    #[test]
    fn legacy_mode_suppresses_every_signal() {
        let mut p = policy();
        p.mode = ProactiveMode::Legacy;
        let decision = evaluate(&signal(100), &p, &ProactiveState::default(), 0, 100);
        assert_eq!(decision.verdict, ProactiveVerdict::Silent);
        assert_eq!(decision.suppressed_by, Some(SuppressionReason::ModeLegacy));
    }

    #[test]
    fn disabled_category_is_suppressed() {
        let p = ProactivePolicy {
            mode: ProactiveMode::Active,
            ..Default::default()
        };
        let decision = evaluate(&signal(100), &p, &ProactiveState::default(), 0, 100);
        assert_eq!(
            decision.suppressed_by,
            Some(SuppressionReason::CategoryDisabled)
        );
    }

    #[test]
    fn duplicate_signal_is_suppressed() {
        let mut state = ProactiveState::default();
        let signal = signal(100);
        state.mark_seen(&signal.id);
        let decision = evaluate(&signal, &policy(), &state, 0, 100);
        assert_eq!(
            decision.suppressed_by,
            Some(SuppressionReason::DuplicateSignal)
        );
    }

    #[test]
    fn cooldown_and_caps_are_respected() {
        let signal = signal(100);
        let mut state = ProactiveState::default();
        state.last_action_at.insert(signal.dedupe_key(), 90);
        let decision = evaluate(&signal, &policy(), &state, 0, 100);
        assert_eq!(decision.suppressed_by, Some(SuppressionReason::Cooldown));

        let mut state = ProactiveState::default();
        state
            .hourly_counts
            .insert(hour_bucket(ProactiveCategory::Watch, 100), 2);
        let decision = evaluate(&signal, &policy(), &state, 0, 100);
        assert_eq!(decision.suppressed_by, Some(SuppressionReason::HourlyCap));
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        let quiet = QuietHours::parse_with_timezone("22:00", "08:00", "local").unwrap();
        // 2026-01-01 23:00:00 UTC; local clock is environment-dependent, so
        // test the minute arithmetic directly through a helper-like boundary.
        let minute = local_minute_of_day(1_767_308_400);
        let inside = if quiet.start_minute < quiet.end_minute {
            minute >= quiet.start_minute && minute < quiet.end_minute
        } else {
            minute >= quiet.start_minute || minute < quiet.end_minute
        };
        assert_eq!(quiet.contains(1_767_308_400), inside);
    }

    #[test]
    fn an_allowed_signal_returns_act_at_category_depth() {
        let decision = evaluate(&signal(100), &policy(), &ProactiveState::default(), 0, 100);
        assert_eq!(decision.verdict, ProactiveVerdict::Act);
        assert_eq!(decision.depth, ProactiveDepth::Notify);
        assert_eq!(decision.suppressed_by, None);
    }

    #[test]
    fn the_negative_eval_matrix_stays_silent_for_every_reason() {
        let now = 1_700_000_000u64;
        let base = signal(now);
        let active = policy();
        let assert_reason = |decision: ProactiveDecision, reason: SuppressionReason| {
            assert_eq!(decision.verdict, ProactiveVerdict::Silent);
            assert_eq!(decision.suppressed_by, Some(reason));
        };

        let mut legacy = active.clone();
        legacy.mode = ProactiveMode::Legacy;
        assert_reason(
            evaluate(&base, &legacy, &ProactiveState::default(), 0, now),
            SuppressionReason::ModeLegacy,
        );

        let mut disabled = active.clone();
        disabled
            .categories
            .get_mut(&ProactiveCategory::Watch)
            .unwrap()
            .enabled = false;
        assert_reason(
            evaluate(&base, &disabled, &ProactiveState::default(), 0, now),
            SuppressionReason::CategoryDisabled,
        );

        let empty = ProactiveSignal {
            id: "ps-empty".to_string(),
            category: ProactiveCategory::Watch,
            subject: "disk".to_string(),
            observed_at: now,
            evidence: SignalEvidence::Watch {
                id: "disk".to_string(),
                name: String::new(),
                value: String::new(),
                limit: "90%".to_string(),
                above: true,
            },
        };
        assert_reason(
            evaluate(&empty, &active, &ProactiveState::default(), 0, now),
            SuppressionReason::NoEvidence,
        );

        let mut state = ProactiveState::default();
        state.mark_seen(&base.id);
        assert_reason(
            evaluate(&base, &active, &state, 0, now),
            SuppressionReason::DuplicateSignal,
        );

        let mut state = ProactiveState::default();
        state.muted_categories.push(ProactiveCategory::Watch);
        assert_reason(
            evaluate(&base, &active, &state, 0, now),
            SuppressionReason::CategoryMuted,
        );

        let mut state = ProactiveState::default();
        state.snooze_until.insert(base.dedupe_key(), now + 60);
        assert_reason(
            evaluate(&base, &active, &state, 0, now),
            SuppressionReason::Snoozed,
        );

        let mut state = ProactiveState::default();
        state.last_action_at.insert(base.dedupe_key(), now);
        assert_reason(
            evaluate(&base, &active, &state, 0, now),
            SuppressionReason::Cooldown,
        );

        let mut state = ProactiveState::default();
        state
            .hourly_counts
            .insert(hour_bucket(ProactiveCategory::Watch, now), 2);
        assert_reason(
            evaluate(&base, &active, &state, 0, now),
            SuppressionReason::HourlyCap,
        );

        let mut state = ProactiveState::default();
        state
            .daily_counts
            .insert(day_bucket(ProactiveCategory::Watch, now), 10);
        assert_reason(
            evaluate(&base, &active, &state, 0, now),
            SuppressionReason::DailyCap,
        );

        let mut quiet = active.clone();
        let minute = local_minute_of_day(now);
        quiet.quiet_hours = Some(QuietHours {
            start_minute: minute,
            end_minute: (minute + 1) % 1440,
            offset_minutes: None,
        });
        assert_reason(
            evaluate(&base, &quiet, &ProactiveState::default(), 0, now),
            SuppressionReason::QuietHours,
        );

        let mut shallow = active.clone();
        shallow
            .categories
            .get_mut(&ProactiveCategory::Watch)
            .unwrap()
            .max_depth = ProactiveDepth::Observe;
        assert_reason(
            evaluate(&base, &shallow, &ProactiveState::default(), 0, now),
            SuppressionReason::DepthCap,
        );

        let explore_signal = ProactiveSignal::explore_candidate(
            "disk-early-86",
            "disk usage",
            "disk",
            86.0,
            "approaching the line",
            now,
        );
        let mut explore_policy = active.clone();
        explore_policy.categories.insert(
            ProactiveCategory::Explore,
            CategoryPolicy {
                enabled: true,
                max_depth: ProactiveDepth::Ask,
                cooldown_secs: 0,
                hourly_cap: 4,
                daily_cap: 10,
                allow_auto_ticket: false,
            },
        );
        assert_reason(
            evaluate(
                &explore_signal,
                &explore_policy,
                &ProactiveState::default(),
                1,
                now,
            ),
            SuppressionReason::MaxOpenCards,
        );
    }

    #[test]
    fn quiet_hours_parse_timezones_and_reject_invalid_values() {
        let utc = QuietHours::parse_with_timezone("22:00", "08:00", "UTC").unwrap();
        assert_eq!(utc.offset_minutes, Some(0));
        let plus = QuietHours::parse_with_timezone("22:00", "08:00", "UTC+08:00").unwrap();
        assert_eq!(plus.offset_minutes, Some(8 * 60));
        assert!(QuietHours::parse_with_timezone("25:00", "08:00", "local").is_err());
        assert!(QuietHours::parse_with_timezone("22:00", "08:00", "Mars/Olympus").is_err());
    }

    #[test]
    fn action_suppression_checks_mute_cooldown_caps_and_quiet_hours() {
        let now = 1_700_000_000u64;
        let signal = signal(now);
        let active = policy();

        let mut state = ProactiveState::default();
        state.muted_categories.push(ProactiveCategory::Watch);
        assert_eq!(
            action_suppression(&signal, &active, &state, ProactiveDepth::Notify, 0, now),
            Some(SuppressionReason::CategoryMuted)
        );

        let mut state = ProactiveState::default();
        state.last_action_at.insert(signal.dedupe_key(), now);
        assert_eq!(
            action_suppression(&signal, &active, &state, ProactiveDepth::Notify, 0, now),
            Some(SuppressionReason::Cooldown)
        );

        let mut quiet = active.clone();
        let minute = local_minute_of_day(now);
        quiet.quiet_hours = Some(QuietHours {
            start_minute: minute,
            end_minute: (minute + 1) % 1440,
            offset_minutes: None,
        });
        assert_eq!(
            action_suppression(
                &signal,
                &quiet,
                &ProactiveState::default(),
                ProactiveDepth::Notify,
                0,
                now
            ),
            Some(SuppressionReason::QuietHours)
        );

        let mut ask_policy = active.clone();
        ask_policy
            .categories
            .get_mut(&ProactiveCategory::Watch)
            .unwrap()
            .max_depth = ProactiveDepth::Ask;
        assert_eq!(
            action_suppression(
                &signal,
                &ask_policy,
                &ProactiveState::default(),
                ProactiveDepth::Ask,
                1,
                now
            ),
            Some(SuppressionReason::MaxOpenCards)
        );
    }

    fn decision(
        verdict: ProactiveVerdict,
        depth: ProactiveDepth,
        suppressed_by: Option<SuppressionReason>,
        reason: &str,
    ) -> ProactiveDecision {
        ProactiveDecision {
            signal_id: "ps-why".to_string(),
            category: ProactiveCategory::Watch,
            verdict,
            depth,
            reason: reason.to_string(),
            evidence: Vec::new(),
            dedupe_key: "watch:disk".to_string(),
            suppressed_by,
            evaluated_at: 100,
            next_check_at: 0,
            expires_at: 0,
        }
    }

    #[test]
    fn why_line_maps_every_structured_verdict_and_suppression() {
        let silent = |reason| {
            decision(
                ProactiveVerdict::Silent,
                ProactiveDepth::Observe,
                Some(reason),
                "ignored",
            )
            .why_line()
        };
        assert_eq!(silent(SuppressionReason::ModeLegacy), "沉默：模式为 legacy");
        assert_eq!(
            silent(SuppressionReason::CategoryDisabled),
            "沉默：类别已关闭"
        );
        assert_eq!(silent(SuppressionReason::CategoryMuted), "沉默：类别已静音");
        assert_eq!(silent(SuppressionReason::DuplicateSignal), "沉默：重复信号");
        assert_eq!(silent(SuppressionReason::Cooldown), "沉默：冷却中");
        assert_eq!(silent(SuppressionReason::HourlyCap), "沉默：超出每小时上限");
        assert_eq!(silent(SuppressionReason::DailyCap), "沉默：超出每日上限");
        assert_eq!(silent(SuppressionReason::QuietHours), "沉默：静默时段");
        assert_eq!(
            silent(SuppressionReason::MaxOpenCards),
            "沉默：待处理卡片已满"
        );
        assert_eq!(
            silent(SuppressionReason::DepthCap),
            "沉默：超过类别深度上限"
        );
        assert_eq!(silent(SuppressionReason::NoEvidence), "沉默：证据不足");
        assert_eq!(silent(SuppressionReason::Snoozed), "沉默：已延后");
        assert_eq!(
            silent(SuppressionReason::OpenTicket),
            "沉默：已有处理中工单"
        );

        let notify = decision(
            ProactiveVerdict::Act,
            ProactiveDepth::Notify,
            None,
            "磁盘使用率 95%",
        );
        assert_eq!(notify.why_line(), "提醒：磁盘使用率 95%");

        let ask = decision(
            ProactiveVerdict::Act,
            ProactiveDepth::Ask,
            None,
            "清理缓存并复查",
        );
        assert_eq!(ask.why_line(), "建议：清理缓存并复查");

        let act = decision(
            ProactiveVerdict::Act,
            ProactiveDepth::Act,
            None,
            "直接重试任务",
        );
        assert_eq!(act.why_line(), "自动处理：直接重试任务");

        let observe = decision(
            ProactiveVerdict::Act,
            ProactiveDepth::Observe,
            None,
            "仅记录",
        );
        assert_eq!(observe.why_line(), "记录：仅记录");

        let wait = decision(
            ProactiveVerdict::Wait,
            ProactiveDepth::Observe,
            None,
            "稍后复查",
        );
        assert_eq!(wait.why_line(), "等待：稍后复查");

        // An empty rationale renders only the structural prefix; the UI
        // replaces the empty tail with a locale-specific wording without
        // matching fixed strings.
        assert_eq!(
            decision(ProactiveVerdict::Silent, ProactiveDepth::Observe, None, "").why_line(),
            "沉默："
        );
        assert_eq!(
            decision(ProactiveVerdict::Wait, ProactiveDepth::Observe, None, "").why_line(),
            "等待："
        );
        assert_eq!(
            decision(ProactiveVerdict::Act, ProactiveDepth::Notify, None, "").why_line(),
            "提醒："
        );
    }

    #[test]
    fn timeline_groups_by_signal_and_keeps_latest_outcome() {
        let ask = decision(
            ProactiveVerdict::Act,
            ProactiveDepth::Ask,
            None,
            "清理缓存并复查",
        );
        let mut card_decision = ask.clone();
        card_decision.signal_id = "ps-ask".to_string();
        let mut latest_decision = ask.clone();
        latest_decision.signal_id = "ps-ask".to_string();
        let cooldown = decision(
            ProactiveVerdict::Silent,
            ProactiveDepth::Observe,
            Some(SuppressionReason::Cooldown),
            "Cooldown",
        );
        let log = vec![
            ProactiveLogEntry {
                seq: 1,
                signal_id: "ps-ask".to_string(),
                category: ProactiveCategory::Watch,
                decision: card_decision,
                action: None,
                outcome: ProactiveOutcome::Card("d-1".to_string()),
                created_at: 100,
            },
            ProactiveLogEntry {
                seq: 2,
                signal_id: "ps-silent".to_string(),
                category: ProactiveCategory::Watch,
                decision: cooldown,
                action: None,
                outcome: ProactiveOutcome::Logged,
                created_at: 150,
            },
            ProactiveLogEntry {
                seq: 3,
                signal_id: "ps-ask".to_string(),
                category: ProactiveCategory::Watch,
                decision: latest_decision,
                action: None,
                outcome: ProactiveOutcome::Ticket("tk-1".to_string()),
                created_at: 200,
            },
        ];

        let timeline = timeline_from_log(&log, 10);
        assert_eq!(timeline.len(), 2);
        let ask = timeline
            .iter()
            .find(|entry| entry.signal_id == "ps-ask")
            .expect("grouped entry");
        assert_eq!(ask.created_at, 100);
        assert_eq!(ask.updated_at, 200);
        assert_eq!(ask.outcome, "ticket: tk-1");
        assert_eq!(ask.events.len(), 2);
        assert_eq!(ask.events[0].outcome, "card: d-1");
        assert_eq!(ask.events[1].outcome, "ticket: tk-1");
        assert_eq!(ask.events[1].why, "建议：清理缓存并复查");
        assert!(!ask.silent);

        let silent = timeline
            .iter()
            .find(|entry| entry.signal_id == "ps-silent")
            .expect("silent entry");
        assert!(silent.silent);
        assert_eq!(silent.verdict, "silent");
        assert_eq!(silent.suppressed_by, "cooldown");
        assert_eq!(silent.why, "沉默：冷却中");
    }

    #[test]
    fn timeline_hides_disabled_category_bookkeeping() {
        let log = vec![
            ProactiveLogEntry {
                seq: 1,
                signal_id: "ps-disabled".to_string(),
                category: ProactiveCategory::Review,
                decision: decision(
                    ProactiveVerdict::Silent,
                    ProactiveDepth::Observe,
                    Some(SuppressionReason::CategoryDisabled),
                    "CategoryDisabled",
                ),
                action: None,
                outcome: ProactiveOutcome::Logged,
                created_at: 100,
            },
            ProactiveLogEntry {
                seq: 2,
                signal_id: "ps-real".to_string(),
                category: ProactiveCategory::Watch,
                decision: decision(
                    ProactiveVerdict::Act,
                    ProactiveDepth::Notify,
                    None,
                    "磁盘使用率 95%",
                ),
                action: None,
                outcome: ProactiveOutcome::Notice("n-1".to_string()),
                created_at: 110,
            },
        ];
        let timeline = timeline_from_log(&log, 10);
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].signal_id, "ps-real");
        assert_eq!(timeline[0].outcome, "notice: n-1");
    }

    #[test]
    fn timeline_limits_to_the_last_ten_distinct_signals() {
        let log: Vec<_> = (0..12)
            .map(|i| ProactiveLogEntry {
                seq: i + 1,
                signal_id: format!("ps-{i}"),
                category: ProactiveCategory::Watch,
                decision: decision(
                    ProactiveVerdict::Silent,
                    ProactiveDepth::Observe,
                    Some(SuppressionReason::DuplicateSignal),
                    "DuplicateSignal",
                ),
                action: None,
                outcome: ProactiveOutcome::Logged,
                created_at: 100 + i,
            })
            .collect();
        let timeline = timeline_from_log(&log, 10);
        assert_eq!(timeline.len(), 10);
        assert_eq!(timeline[0].signal_id, "ps-2");
        assert_eq!(timeline[9].signal_id, "ps-11");
    }
}
