use super::*;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::hub_keys::{hub_live, hub_scroll_max, refresh_hub_output};
use crate::app::input_key::typed_char;
use crate::app::keys::{apply_key, Outcome};
use crate::app::runtime::{
    clock, confirm_armed, refresh, repaint, say, ConfirmWindow, CONFIRM_TTL, HINT_TTL,
};
use crate::motion::Motion;
use crate::render::Palette;
use crate::screen::Screen;
use crate::state::{
    AgendaItem, AgendaState, AutoHeading, AutoRow, CardKind, CardState, DecisionCard, Detail,
    Focus, Header, Panel, ScheduleKind, ScheduleRow, SessionRow, SessionState, Snapshot,
    TimelineItem, Who,
};
use crate::view::layout;

const W: u16 = 120;
const H: u16 = 30;

#[derive(Default)]
struct FakeHooks {
    snapshot: Snapshot,
    submitted: Vec<String>,
    new_tasks: Vec<String>,
    decided: Vec<(String, bool)>,
    unscheduled: Vec<String>,
    stopped: Vec<String>,
    deleted: Vec<String>,
    revived: Vec<String>,
    answered: Vec<(String, String)>,
    accepted: Vec<String>,
    criteria: Option<usize>,
    output: Vec<String>,
    blocks: Vec<aish_core::OutputBlock>,
    detail: Option<Detail>,
    /// When set, `submit`/`new_task` refuse the line, as a planner round
    /// already in flight does.
    refuse: Option<&'static str>,
    /// Follow-ups the dialog composer sent, and whether the host took them.
    conversed: Vec<(String, String)>,
    /// What `converse_session` answers: a worker that cannot take one.
    can_converse: bool,
    /// Proactive feedback actions the panel dispatched.
    proactive_feedback: Vec<(String, crate::state::ProactiveFeedbackKind)>,
}

impl AppHooks for FakeHooks {
    fn snapshot(&self) -> Snapshot {
        self.snapshot.clone()
    }
    fn submit(&mut self, text: &str) -> Submission {
        if let Some(notice) = self.refuse {
            return Submission::Rejected(notice.to_string());
        }
        self.submitted.push(text.to_string());
        Submission::Accepted(format!("✓ 收到 {text}"))
    }
    fn new_task(&mut self, text: &str) -> Submission {
        if let Some(notice) = self.refuse {
            return Submission::Rejected(notice.to_string());
        }
        self.new_tasks.push(text.to_string());
        Submission::Accepted(format!("→ 已排入 {text}"))
    }
    fn decide(&mut self, card: &str, approve: bool) -> String {
        self.decided.push((card.to_string(), approve));
        if approve {
            "✓ 已批准".to_string()
        } else {
            "✗ 已拒绝".to_string()
        }
    }
    fn unschedule(&mut self, id: &str) -> String {
        self.unscheduled.push(id.to_string());
        format!("✓ 已取消 {id}")
    }
    fn stop_session(&mut self, id: &str) -> String {
        self.stopped.push(id.to_string());
        format!("■ 已停止 {id}")
    }
    fn delete_session(&mut self, id: &str) -> String {
        self.deleted.push(id.to_string());
        format!("␡ 已永久删除 {id}")
    }
    fn revive_session(&mut self, id: &str) -> String {
        self.revived.push(id.to_string());
        format!("▶ 已恢复 {id}")
    }
    fn answer_session(&mut self, id: &str, text: &str) -> String {
        self.answered.push((id.to_string(), text.to_string()));
        format!("✉ 已作答 {id}")
    }
    fn accept_session(&mut self, id: &str) -> String {
        self.accepted.push(id.to_string());
        format!("✓ 已接受 {id}")
    }
    fn review_criteria(&self, _id: &str) -> Option<usize> {
        self.criteria
    }
    fn output_tail(&self, _id: &str) -> Vec<String> {
        self.output.clone()
    }
    fn output_blocks(&self, _id: &str) -> Vec<aish_core::OutputBlock> {
        self.blocks.clone()
    }
    fn open_detail(&self, _id: &str) -> Option<Detail> {
        self.detail.clone()
    }
    fn converse_session(&mut self, id: &str, text: &str) -> bool {
        self.conversed.push((id.to_string(), text.to_string()));
        self.can_converse
    }
    fn proactive_feedback(
        &mut self,
        signal: &str,
        kind: crate::state::ProactiveFeedbackKind,
    ) -> String {
        self.proactive_feedback.push((signal.to_string(), kind));
        crate::text::proactive_feedback_ok(kind)
    }
}

fn card(id: &str, state: CardState) -> TimelineItem {
    TimelineItem::Card(DecisionCard {
        id: id.to_string(),
        kind: CardKind::DangerousTool,
        ticket: "s2".to_string(),
        risk: "HIGH".to_string(),
        what: format!("action {id}"),
        why: "why".to_string(),
        state,
        at: "14:05".to_string(),
        proactive_signal: None,
    })
}

fn proactive_card(id: &str, signal: Option<&str>) -> TimelineItem {
    TimelineItem::Card(DecisionCard {
        id: id.to_string(),
        kind: CardKind::Proactive,
        ticket: String::new(),
        risk: String::new(),
        what: "打开工单".to_string(),
        why: "依据：磁盘接近上限".to_string(),
        state: CardState::Pending,
        at: "14:05".to_string(),
        proactive_signal: signal.map(str::to_string),
    })
}

fn busy() -> FakeHooks {
    FakeHooks {
        snapshot: Snapshot {
            header: Header {
                sessions_max: 4,
                ..Header::default()
            },
            timeline: vec![
                TimelineItem::Message {
                    who: Who::You,
                    text: "rotate the token".to_string(),
                    at: "14:04".to_string(),
                },
                card("d1", CardState::Pending),
                card("d2", CardState::Pending),
            ],
            sessions: vec![SessionRow {
                id: "s1".to_string(),
                backend: "aish".to_string(),
                task: "① backup".to_string(),
                state: SessionState::Running,
                ctx_percent: 0.4,
                tools: Vec::new(),
                tool: "read_file".to_string(),
                idle: String::new(),
            }],
            watch: Vec::new(),
            proactive: Default::default(),
            auto: Vec::new(),
            agenda: Vec::new(),
            agenda_hidden: 0,
        },
        ..FakeHooks::default()
    }
}

/// Enter the panel with `hooks`' snapshot applied.
/// Pin the panel's language for this thread.
///
/// The key handlers now print translated lines, so a test that asserted on
/// the Chinese wording would pass on a Chinese desktop and fail on CI.
/// One `set_locale` per thread: the manager is thread-local, and re-parsing
/// six YAML files per key press would dominate the suite's runtime.
fn pin_locale() {
    thread_local! {
        static PINNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    PINNED.with(|pinned| {
        if !pinned.replace(true) {
            aish_i18n::set_locale("zh-CN");
        }
    });
}

fn start(hooks: &mut FakeHooks) -> Panel {
    let mut panel = Panel::default();
    panel.apply_snapshot(hooks.snapshot());
    refresh(&mut panel, W, H);
    panel
}

/// A snapshot with enough CHAT rows to scroll: 200 one-line messages.
fn long_chat() -> FakeHooks {
    let mut hooks = busy();
    hooks.snapshot.timeline = (0..200)
        .map(|index| TimelineItem::Message {
            who: Who::Sup,
            text: format!("line {index}"),
            at: "14:04".to_string(),
        })
        .collect();
    hooks
}

fn press(key: Key, panel: &mut Panel, hooks: &mut FakeHooks) -> Outcome {
    pin_locale();
    apply_key(key, panel, hooks, W, H)
}

/// Type a whole string into the draft, one key at a time.
fn type_str(text: &str, panel: &mut Panel, hooks: &mut FakeHooks) {
    for ch in text.chars() {
        press(Key::Char(ch), panel, hooks);
    }
}

// ── Agent Hub ───────────────────────────────────────────────────────────

/// A roster of three agents in three lifecycle states, so the hub's
/// per-state rules (revive, stop) can each be exercised.
fn roster() -> FakeHooks {
    let mut hooks = busy();
    hooks.snapshot.sessions = vec![
        SessionRow {
            id: "s1".to_string(),
            backend: "aish".to_string(),
            task: "① backup".to_string(),
            state: SessionState::Running,
            ctx_percent: 0.4,
            tools: vec![crate::state::ToolCallRow {
                name: "read_file".to_string(),
                ok: Some(true),
                at: "14:05".to_string(),
            }],
            tool: "read_file".to_string(),
            idle: String::new(),
        },
        SessionRow {
            id: "s2".to_string(),
            backend: "aish".to_string(),
            task: "② rotate".to_string(),
            state: SessionState::Done,
            ctx_percent: 0.12,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
        SessionRow {
            id: "s3".to_string(),
            backend: String::new(),
            task: "③ verify".to_string(),
            state: SessionState::Idle,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
    ];
    hooks
}

/// The roster plus one row parked on a question and one awaiting review:
/// the `a` key's two targets.
fn waiters() -> FakeHooks {
    let mut hooks = roster();
    hooks.snapshot.sessions.push(SessionRow {
        id: "s4".to_string(),
        backend: "aish".to_string(),
        task: "④ release".to_string(),
        state: SessionState::Answer,
        ctx_percent: 0.3,
        tools: Vec::new(),
        tool: String::new(),
        idle: String::new(),
    });
    hooks.snapshot.sessions.push(SessionRow {
        id: "s5".to_string(),
        backend: "aish".to_string(),
        task: "⑤ deploy".to_string(),
        state: SessionState::Review,
        ctx_percent: 0.5,
        tools: Vec::new(),
        tool: String::new(),
        idle: String::new(),
    });
    hooks
}

fn proactive_decision(id: &str) -> crate::state::ProactiveDecision {
    crate::state::ProactiveDecision {
        signal_id: id.to_string(),
        category: "watch".to_string(),
        verdict: "act".to_string(),
        silent: false,
        depth: "notify".to_string(),
        outcome: "logged".to_string(),
        suppressed_by: String::new(),
        why: String::new(),
        created_at: "12:00".to_string(),
    }
}

fn proactive_hooks(ids: &[&str]) -> FakeHooks {
    let mut hooks = busy();
    hooks.snapshot.proactive = crate::state::ProactiveView {
        mode: "active".to_string(),
        categories_enabled: vec!["watch".to_string()],
        recent_log: ids.iter().map(|id| proactive_decision(id)).collect(),
        ..crate::state::ProactiveView::default()
    };
    hooks
}

mod answers;
mod console;
mod dialog_keys;
mod hub;
mod proactive;
mod runtime;
