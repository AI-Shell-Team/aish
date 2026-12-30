use super::*;
use aish_supervisor::decision::{Decision as DecisionRecord, DecisionKind, DecisionState};

/// The console's board mappings.
///
/// Split from the trait impl because each one is a plain translation
/// between two data shapes, and a reader checking "does AGENDA show
/// what the supervisor says" should not have to read past six action
/// methods to find it.
impl Hooks<'_> {
    /// CHAT: the supervisor's own lines, the shell's notes and its
    /// cards, merged in the order they happened.
    ///
    /// Cards are not a pane of their own on purpose: who wants what,
    /// and in which context, only reads correctly beside the
    /// conversation that surrounded it (the handoff rule).
    ///
    /// Two sources speak as `sup`. [`console.notices`] is the
    /// supervisor's durable log — a monitor breach, a dispatch — and is
    /// the only one that survives a restart, which is why it is read
    /// first. `self.notices` is what *this* process said since the panel
    /// opened (a verdict, a refusal); it is never persisted.
    ///
    /// The two are separate rings with separate writers, so a line is
    /// never in both: [`Hooks::say_sup`] posts durably and mirrors into
    /// the local ring only when the durable write was refused. That is
    /// why there is no text-based de-duplication here — it used to drop
    /// a *legitimately* repeated line (the same refusal twice in one
    /// second), which is a worse bug than the one it guarded against.
    pub(super) fn timeline(
        &self,
        console: &crate::supervisor_client::ConsoleData,
    ) -> Vec<aish_tui::TimelineItem> {
        // `(at, rank, arrival, item)`: `at` is the second the event
        // happened, `rank` keeps a message ahead of a card stamped in
        // the same second, and `arrival` is a single counter across both
        // sources so the merge is a total order — two entries can never
        // compare equal, which is what keeps the timeline from swapping
        // rows between frames.
        let mut entries: Vec<(u64, u8, usize, aish_tui::TimelineItem)> = Vec::new();
        let mut card_signals = self.proactive_card_signals.lock();
        card_signals.observe(&console.proactive);
        let proactive_signals = card_signals.map();
        let mut arrival = 0usize;
        for notice in console.notices.iter() {
            entries.push((
                notice.at,
                0,
                arrival,
                aish_tui::TimelineItem::Message {
                    who: aish_tui::Who::Sup,
                    // The text was written by whoever acted; the board
                    // repeats it verbatim rather than re-wording it.
                    text: notice.text.clone(),
                    at: clock_at(notice.at),
                },
            ));
            arrival += 1;
        }
        for notice in self.notices.iter() {
            entries.push((
                notice.at,
                0,
                arrival,
                aish_tui::TimelineItem::Message {
                    who: notice.who,
                    text: notice.text.clone(),
                    at: clock_at(notice.at),
                },
            ));
            arrival += 1;
        }
        for decision in console.decisions.iter() {
            entries.push((
                decision.at,
                1,
                arrival,
                aish_tui::TimelineItem::Card(self.decision_card(decision, proactive_signals)),
            ));
            arrival += 1;
        }
        entries.sort_by_key(|(at, rank, arrival, _)| (*at, *rank, *arrival));
        entries.into_iter().map(|(_, _, _, item)| item).collect()
    }

    /// One approval card, as CHAT shows it.
    pub(super) fn decision_card(
        &self,
        decision: &DecisionRecord,
        proactive_signals: &std::collections::HashMap<String, String>,
    ) -> aish_tui::DecisionCard {
        let kind = match decision.kind {
            DecisionKind::DangerousTool => aish_tui::CardKind::DangerousTool,
            DecisionKind::ProposedWatch => aish_tui::CardKind::ProposedWatch,
            DecisionKind::ProactiveAction => aish_tui::CardKind::Proactive,
        };
        // A watch proposal carries its monitor, so the card shows the
        // condition and the line it would cross (`prod token < 7d`)
        // instead of parsing them back out of `tool`/`args_summary`.
        // Parsing a display string is how a card ends up disagreeing
        // with what an approval actually installs.
        let what = match (kind, &decision.spec) {
            (aish_tui::CardKind::ProposedWatch, Some(spec)) => spec.describe(),
            _ => {
                if decision.args_summary.is_empty() {
                    decision.tool.clone()
                } else {
                    format!("{} {}", decision.tool, decision.args_summary)
                }
            }
        };
        // The shell words the justification so the card's second row
        // speaks in the same voice as the rest of CHAT.
        let why = match (decision.kind, decision.why.is_empty()) {
            (_, true) => String::new(),
            (DecisionKind::DangerousTool, false) => format!("为什么：{}", decision.why),
            (DecisionKind::ProposedWatch, false) | (DecisionKind::ProactiveAction, false) => {
                format!("依据：{}", decision.why)
            }
        };
        aish_tui::DecisionCard {
            id: decision.id.clone(),
            kind,
            ticket: if decision.ticket.is_empty() {
                String::new()
            } else {
                self.label(&decision.ticket)
            },
            risk: match kind {
                // A watch proposal has no risk tier: it asks about a
                // condition, not about running something.
                aish_tui::CardKind::DangerousTool => risk_label(decision.risk).to_string(),
                aish_tui::CardKind::ProposedWatch => String::new(),
                aish_tui::CardKind::Proactive => String::new(),
            },
            what,
            why,
            state: match decision.state {
                DecisionState::Pending => aish_tui::CardState::Pending,
                DecisionState::Approved => aish_tui::CardState::Approved,
                DecisionState::Denied => aish_tui::CardState::Denied,
            },
            at: clock_at(decision.at),
            proactive_signal: proactive_card_signal(decision, proactive_signals),
        }
    }

    /// The AUTO column: the timers a person registered, soonest first.
    ///
    /// It used to carry a second half — the supervisor's automatic
    /// verdicts — and both are gone: those rows were the decisions the
    /// person had already delegated (LOW and MEDIUM are approved
    /// without anyone being asked), so the half could only repeat what
    /// the policy was told to do.
    pub(super) fn auto_rows(
        &self,
        console: &crate::supervisor_client::ConsoleData,
    ) -> Vec<aish_tui::AutoRow> {
        use aish_tui::{AutoHeading, AutoRow};
        if console.schedule.is_empty() {
            return Vec::new();
        }
        let mut rows = Vec::with_capacity(console.schedule.len() + 1);
        rows.push(AutoRow::Heading(AutoHeading::Schedule));
        rows.extend(
            console
                .schedule
                .iter()
                .map(|timer| AutoRow::Schedule(schedule_row(timer))),
        );
        rows
    }

    /// SESSIONS: the durable session list, with live-turn data joined
    /// in where a worker is running.
    ///
    /// Driven from [`ConsoleData::hub`] rather than the live table
    /// because the live table only has rows for workers that ran in
    /// this process: an idle or done session has none, so a board
    /// reading it alone made every finished session invisible. The
    /// lifecycle is the hub's, the tool/context detail is the live
    /// row's, and they join on the ticket id — one id namespace, as
    /// `aish_supervisor::hub` guarantees.
    pub(super) fn sessions(
        &self,
        console: &crate::supervisor_client::ConsoleData,
    ) -> Vec<aish_tui::SessionRow> {
        let live: std::collections::HashMap<&str, &aish_supervisor::session::SessionRow> = console
            .sessions
            .iter()
            .map(|row| (row.ticket.as_str(), row))
            .collect();
        console
            .hub
            .iter()
            .map(|session| self.hub_session_row(session, live.get(session.id.as_str()).copied()))
            .collect()
    }

    /// One SESSIONS row, from the durable session and its live turn
    /// (when there is one).
    pub(super) fn hub_session_row(
        &self,
        session: &aish_supervisor::hub::HubSession,
        live: Option<&aish_supervisor::session::SessionRow>,
    ) -> aish_tui::SessionRow {
        let label = self.label(&session.id);
        // The live turn's own state outranks the derived one while a
        // worker is actually running: the hub says "running" from the
        // ticket's assignment, the row says which tool the process is
        // in, and the row is the more specific fact.
        let state = session_row_state(session.lifecycle, session.wait);
        let parked = live
            .and_then(|row| row.approval.as_ref())
            .is_some_and(|approval| !approval.is_empty());
        aish_tui::SessionRow {
            id: label,
            backend: live
                .map(|row| &row.worker)
                .filter(|worker| !worker.is_empty())
                .unwrap_or(&session.worker)
                .clone(),
            task: live
                .map(|row| row.task.clone())
                .filter(|task| !task.is_empty())
                .unwrap_or_else(|| session.title.clone()),
            // A parked approval is what a person has to act on, so it
            // is shown as waiting even when the derived state says
            // running: a turn blocked in preflight is not running.
            state: if parked {
                aish_tui::SessionState::Waiting
            } else {
                state
            },
            ctx_percent: live
                .map(|row| f32::from(row.ctx_percent) / 100.0)
                .unwrap_or(0.0),
            tools: live
                .map(|row| {
                    row.tools
                        .iter()
                        .map(|call| aish_tui::ToolCallRow {
                            name: if call.target.is_empty() {
                                call.name.clone()
                            } else {
                                format!("{} · {}", call.name, call.target)
                            },
                            ok: call.ok,
                            at: clock_at(call.at),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            tool: if parked {
                live.and_then(|row| row.approval.clone())
                    .unwrap_or_default()
            } else {
                live.and_then(|row| {
                    row.tools
                        .iter()
                        .rev()
                        .find(|call| call.ok.is_none())
                        .map(|call| call.name.clone())
                })
                .unwrap_or_default()
            },
            // No idle clock exists anywhere in the supervisor, and an
            // invented duration is worse than none.
            idle: String::new(),
        }
    }

    /// AGENDA: open work plus the two most recently finished items.
    ///
    /// The second half of the pair is how many finished tickets the two
    /// kept rows leave out: the section draws it in its tail, because a
    /// board showing four finished sessions beside two AGENDA rows reads
    /// as "two went missing" without it.
    pub(super) fn agenda(
        &self,
        view: &aish_supervisor::View,
        console: &crate::supervisor_client::ConsoleData,
    ) -> (Vec<aish_tui::AgendaItem>, usize) {
        use aish_supervisor::stage::{PersonAction, Stage};

        let mut display: Vec<&aish_supervisor::TicketRow> = view
            .rows()
            .iter()
            .filter(|row| !matches!(row.stage, Stage::Ended))
            .collect();
        let ended: Vec<&aish_supervisor::TicketRow> = view
            .rows()
            .iter()
            .filter(|row| matches!(row.stage, Stage::Ended))
            .collect();
        let kept = ended.len().min(2);
        display.extend(ended.iter().rev().take(kept).rev().copied());
        let hidden = ended.len().saturating_sub(kept);

        // The board names work by its ordinal, while a dependency is a
        // ticket id: resolve that once instead of at every row.
        let ordinals: Vec<String> = (0..display.len()).map(ordinal).collect();
        let by_id: std::collections::HashMap<&str, &str> = display
            .iter()
            .zip(ordinals.iter())
            .map(|(row, n)| (row.id.as_str(), n.as_str()))
            .collect();

        let items = display
            .iter()
            .enumerate()
            .map(|(index, row)| aish_tui::AgendaItem {
                id: row.id.clone(),
                n: ordinals[index].clone(),
                title: row.title.clone(),
                // The session column names the worker on this item; a
                // ticket nobody has picked up has none.
                session: if console.sessions.iter().any(|s| s.ticket == row.id) {
                    self.label(&row.id)
                } else {
                    String::new()
                },
                state: match row.stage {
                    Stage::Ended => aish_tui::AgendaState::Done,
                    Stage::Working { queued: false } => aish_tui::AgendaState::Run,
                    Stage::Person(PersonAction::Blocked) | Stage::Person(PersonAction::Failed) => {
                        aish_tui::AgendaState::Fail
                    }
                    // A live conversation is not "waiting" on anything:
                    // nobody has to act, and the agenda must not read as
                    // blocked work.
                    Stage::Conversing => aish_tui::AgendaState::Run,
                    Stage::Person(_)
                    | Stage::Working { queued: true }
                    | Stage::Interrupted
                    | Stage::Idle => aish_tui::AgendaState::Wait,
                },
                // Two different dependencies, one column: a
                // prerequisite that will never deliver (`blocked_by`,
                // drawn as an arrow to its ordinal) and one still on
                // its way (`waiting_on`, the ordinary case for queued
                // plan steps).
                dep: {
                    let waiting: Vec<String> = row
                        .waiting_on
                        .iter()
                        .map(|id| {
                            by_id
                                .get(id.as_str())
                                .map(|n| (*n).to_string())
                                .unwrap_or_else(|| self.label(id))
                        })
                        .collect();
                    if !waiting.is_empty() {
                        waiting.join(" ")
                    } else if row.blocked_by.is_empty() {
                        String::new()
                    } else {
                        by_id
                            .get(row.blocked_by.as_str())
                            .map(|n| (*n).to_string())
                            .unwrap_or_else(|| self.label(&row.blocked_by))
                    }
                },
                // Only unmet prerequisites are drawn: `← ②` for one
                // still on its way, `← ④` for one that will never
                // deliver. The satisfied case (`╰→`, §5's handoff
                // sweep) needs the id of the prerequisite that just
                // released this row, and neither `waiting_on` nor
                // `blocked_by` carries a released edge — claiming one
                // from "it is running now" would invent an event
                // nobody recorded, so the arrow stays a wait.
                dep_met: false,
                progress: None,
                priority: row.priority,
            })
            .collect::<Vec<_>>();
        (items, hidden)
    }
}

/// One WATCH row: a monitored value with its last samples.
pub(super) fn watch_row(item: &aish_supervisor::watch::WatchItem) -> aish_tui::WatchRow {
    aish_tui::WatchRow {
        id: item.id.clone(),
        name: item.name.clone(),
        // `display_value` renders `--` for a watch that exists but has
        // never been sampled; formatting `value` directly would show a
        // just-approved monitor as `0%`.
        value: item.display_value(),
        history: item.history.iter().map(|sample| *sample as f32).collect(),
        bad: item.is_bad(),
        // The supervisor stamps what it did when a watch crossed its
        // threshold; empty means nothing was done, which the row shows
        // by printing nothing rather than inventing a reaction.
        note: item.note.clone(),
        at: clock_at(item.at),
    }
}

/// The detail overlay for one scheduled task.
///
/// The row is one line, so the overlay is where the full task text
/// lives: a command truncated to fit the column is not something a
/// person can approve leaving alone.
pub(super) fn schedule_detail(
    timer: &crate::supervisor_client::ScheduledRow,
    session: &str,
) -> aish_tui::Detail {
    let kind = match timer.kind {
        aish_supervisor::TimerKind::Command => "命令（原样执行）",
        aish_supervisor::TimerKind::Goal => "目标（交给 worker 理解）",
    };
    let countdown = if timer.due_in == 0 {
        "即将触发".to_string()
    } else {
        format!("{} 后", aish_supervisor::period_label(timer.due_in))
    };
    aish_tui::Detail::new(
        "定时任务",
        vec![
            ("会话".to_string(), session.to_string(), false),
            ("类型".to_string(), kind.to_string(), false),
            ("周期".to_string(), format!("每 {}", timer.period), false),
            ("下次".to_string(), countdown, false),
            ("历史".to_string(), format!("{} 次", timer.runs), false),
            (
                "最近".to_string(),
                if timer.last_run.is_empty() {
                    "尚未运行".to_string()
                } else {
                    timer.last_run.clone()
                },
                false,
            ),
            ("任务".to_string(), timer.task.clone(), false),
            (
                "取消".to_string(),
                format!("/schedule unschedule {}", timer.id),
                true,
            ),
        ],
    )
}

/// The detail overlay for one live session.
///
/// `hub` supplies what the live row cannot know — the durable
/// lifecycle and the result card — so the overlay answers "what did
/// this session do" without a second command.
pub(super) fn session_detail(
    row: &aish_supervisor::session::SessionRow,
    label: &str,
    hub: Option<&aish_supervisor::hub::HubSession>,
) -> aish_tui::Detail {
    let tools = row
        .tools
        .iter()
        .map(|call| {
            let verdict = match call.ok {
                None => "…",
                Some(true) => "✓",
                Some(false) => "✗",
            };
            // The target is the one-line argument summary: without it
            // `edit_file` says nothing about which file.
            if call.target.is_empty() {
                format!("{} {}", call.name, verdict)
            } else {
                format!("{} {} {}", call.name, call.target, verdict)
            }
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let mut lines = vec![
        ("票据".to_string(), row.ticket.clone(), true),
        ("后端".to_string(), row.worker.clone(), false),
        ("任务".to_string(), row.task.clone(), false),
        ("状态".to_string(), row.state.as_str().to_string(), false),
        ("上下文".to_string(), format!("{}%", row.ctx_percent), false),
    ];
    if let Some(approval) = &row.approval {
        lines.push(("等审批".to_string(), approval.clone(), false));
    }
    if row.relays > 0 {
        lines.push(("交接".to_string(), format!("{} 次", row.relays), false));
    }
    if let Some(session) = hub {
        lines.push((
            "生命周期".to_string(),
            session.lifecycle.as_str().to_string(),
            false,
        ));
        let card = session.summary_line();
        if !card.is_empty() {
            lines.push(("结果".to_string(), card, true));
        }
    }
    lines.push((
        "工具".to_string(),
        if tools.is_empty() {
            "—".to_string()
        } else {
            tools
        },
        true,
    ));
    aish_tui::Detail::new(format!("会话 {label}"), lines)
}

/// The detail overlay for one approval card.
pub(super) fn decision_detail(decision: &DecisionRecord, session: &str) -> aish_tui::Detail {
    // A monitor proposal is not a tool call, so it has no risk tier and
    // no command: what a person is agreeing to is the condition and the
    // threshold, both of which are on the spec.
    let is_watch = decision.kind == DecisionKind::ProposedWatch;
    let is_proactive = decision.kind == DecisionKind::ProactiveAction;
    let mut lines = vec![(
        if is_watch {
            "监视"
        } else if is_proactive {
            "主动"
        } else {
            "会话"
        }
        .to_string(),
        if is_watch {
            decision
                .spec
                .as_ref()
                .map(|spec| spec.describe())
                .unwrap_or_else(|| decision.tool.clone())
        } else if is_proactive {
            decision
                .action
                .as_ref()
                .map(|action| action.summary())
                .unwrap_or_else(|| decision.args_summary.clone())
        } else {
            session.to_string()
        },
        false,
    )];
    if !is_watch && !is_proactive {
        lines.push((
            "动作".to_string(),
            if decision.args_summary.is_empty() {
                decision.tool.clone()
            } else {
                format!("{} {}", decision.tool, decision.args_summary)
            },
            false,
        ));
        lines.push((
            "风险".to_string(),
            risk_label(decision.risk).to_string(),
            false,
        ));
    } else if is_watch {
        if let Some(spec) = &decision.spec {
            lines.push(("监视项".to_string(), spec.name.clone(), false));
            lines.push(("阈值".to_string(), spec.describe_limit(), false));
            // Built-in kinds are read-only probes; command shows its
            // full command and cadence so approval is informed.
            let reading = match spec.kind {
                aish_supervisor::watch::WatchKind::Disk => "根文件系统使用率",
                aish_supervisor::watch::WatchKind::Load => "1 分钟负载",
                aish_supervisor::watch::WatchKind::Memory => "可用内存",
                aish_supervisor::watch::WatchKind::FailedUnits => "失败的 systemd unit 数",
                aish_supervisor::watch::WatchKind::CommandFailures => "近期 shell 命令失败率",
                aish_supervisor::watch::WatchKind::WorkDisk => "工作目录所在文件系统使用率",
                aish_supervisor::watch::WatchKind::Command => "自定义命令首行数值",
            };
            lines.push(("读取".to_string(), reading.to_string(), false));
            if spec.kind == aish_supervisor::watch::WatchKind::Command {
                lines.push(("命令".to_string(), spec.command.clone(), true));
                lines.push((
                    "间隔".to_string(),
                    format!("每 {} 秒", spec.effective_interval_secs()),
                    false,
                ));
            }
        }
        lines.push(("答复".to_string(), "y 启用监视   n 忽略".to_string(), false));
    } else {
        lines.push(("答复".to_string(), "y 批准   n 忽略".to_string(), false));
    }
    if !decision.why.is_empty() {
        lines.push(("理由".to_string(), decision.why.clone(), true));
    }
    lines.push((
        "状态".to_string(),
        // A watch's verdict reads 已启用/已忽略 and a proactive action's
        // reads 已批准/已忽略, not 已批准/已拒绝: approving a monitor
        // switches it on and a proactive action is not a tool call.
        match (is_watch, is_proactive, decision.state) {
            (true, _, DecisionState::Pending) => "等你的答复",
            (true, _, DecisionState::Approved) => "已启用",
            (true, _, DecisionState::Denied) => "已忽略",
            (false, true, DecisionState::Pending) => "待审批",
            (false, true, DecisionState::Approved) => "已批准",
            (false, true, DecisionState::Denied) => "已忽略",
            (false, false, DecisionState::Pending) => "待审批",
            (false, false, DecisionState::Approved) => "已批准",
            (false, false, DecisionState::Denied) => "已拒绝",
        }
        .to_string(),
        false,
    ));
    lines.push(("时间".to_string(), clock_at(decision.at), true));
    aish_tui::Detail::new(
        if is_watch {
            "监视详情"
        } else if is_proactive {
            "主动建议"
        } else {
            "审批详情"
        },
        lines,
    )
}

/// The detail overlay for a session with no live worker.
///
/// Everything here comes from the durable record: id, lifecycle,
/// worker, goal, and the bounded card. No tool calls are listed because
/// there are none — inventing an empty "工具 —" row would claim the
/// session ran nothing, which a done session contradicts.
pub(super) fn hub_session_detail(
    session: &aish_supervisor::hub::HubSession,
    label: &str,
    agenda_acceptance: &[String],
) -> aish_tui::Detail {
    let mut lines = vec![
        ("票据".to_string(), session.id.clone(), true),
        (
            "生命周期".to_string(),
            session.lifecycle.as_str().to_string(),
            false,
        ),
    ];
    if !session.worker.is_empty() {
        lines.push(("后端".to_string(), session.worker.clone(), false));
    }
    if !session.title.is_empty() {
        lines.push(("任务".to_string(), session.title.clone(), false));
    }
    if !session.goal.is_empty() {
        lines.push(("目标".to_string(), session.goal.clone(), false));
    }
    if session.relays > 0 {
        lines.push(("交接".to_string(), format!("{} 次", session.relays), false));
    }
    let card = session.summary_line();
    if !card.is_empty() {
        lines.push(("结果".to_string(), card, true));
    } else {
        lines.push(("结果".to_string(), "（还没有结果）".to_string(), false));
    }
    let acceptance = match &session.card {
        Some(card) => card.acceptance.as_slice(),
        None => agenda_acceptance,
    };
    if !acceptance.is_empty() {
        let criteria = acceptance
            .iter()
            .enumerate()
            .map(|(index, item)| format!("{}. {}", index + 1, item.trim()))
            .collect::<Vec<_>>()
            .join("\n");
        lines.push(("验收".to_string(), criteria, true));
    }
    if let Some(card) = &session.card {
        if !card.artifacts.is_empty() {
            lines.push(("产物".to_string(), card.artifacts.join(", "), true));
        }
        if !card.body.trim().is_empty() {
            lines.push(("完整结果".to_string(), card.body.clone(), true));
        }
    }
    aish_tui::Detail::new(format!("会话 {label}"), lines)
}

/// The detail overlay for one agenda item.
pub(super) fn ticket_detail(row: &aish_supervisor::TicketRow) -> aish_tui::Detail {
    let mut lines = vec![
        ("票据".to_string(), row.id.clone(), true),
        ("状态".to_string(), row.stage.label().to_string(), false),
        ("线程".to_string(), row.thread.clone(), true),
        ("优先级".to_string(), row.priority.to_string(), false),
    ];
    let elapsed = elapsed_since(row.started_at);
    if !elapsed.is_empty() {
        lines.push(("耗时".to_string(), elapsed, false));
    }
    if !row.worker.is_empty() {
        lines.push(("后端".to_string(), row.worker.clone(), false));
    }
    if !row.goal.is_empty() {
        lines.push(("目标".to_string(), row.goal.clone(), false));
    }
    if !row.workdir.is_empty() {
        lines.push(("工作目录".to_string(), row.workdir.clone(), false));
    }
    if !row.acceptance.is_empty() {
        let criteria = row
            .acceptance
            .iter()
            .enumerate()
            .map(|(index, item)| format!("{}. {}", index + 1, item.trim()))
            .collect::<Vec<_>>()
            .join("\n");
        lines.push(("验收".to_string(), criteria, true));
    }
    if !row.detail.is_empty() {
        lines.push(("结果".to_string(), row.detail.clone(), true));
    }
    // The board row's `detail` is one bounded line; the worker's full
    // closing report (and the paths it names) lives in `review_body`
    // and must stay reachable from the detail overlay rather than
    // existing only inside the reviewer's prompt.
    let full = row.review_body.trim();
    if !full.is_empty() && full != row.detail.trim() {
        lines.push(("完整结果".to_string(), row.review_body.clone(), true));
    }
    if let Some(question) = &row.question {
        lines.push(("等你回答".to_string(), question.clone(), false));
    }
    if !row.blocked_by.is_empty() {
        lines.push(("被阻塞".to_string(), row.blocked_by.clone(), true));
    }
    aish_tui::Detail::new(format!("议程 · {}", row.title), lines)
}

/// The detail overlay for one monitored value.
pub(super) fn watch_detail(item: &aish_supervisor::watch::WatchItem) -> aish_tui::Detail {
    let (low, high) = item.range();
    aish_tui::Detail::new(
        format!("监视 · {}", item.name),
        vec![
            ("当前".to_string(), item.display_value(), false),
            ("阈值".to_string(), with_unit(item.limit, &item.unit), false),
            (
                "方向".to_string(),
                if item.above_is_bad {
                    "高于即异常"
                } else {
                    "低于即异常"
                }
                .to_string(),
                false,
            ),
            (
                "判定".to_string(),
                if item.is_bad() { "越界" } else { "正常" }.to_string(),
                false,
            ),
            (
                "区间".to_string(),
                format!(
                    "{}..{}",
                    with_unit(low, &item.unit),
                    with_unit(high, &item.unit)
                ),
                true,
            ),
            ("最近".to_string(), clock_at(item.at), true),
        ],
    )
}

// The AI handler cannot be borrowed mutably alongside the shell's other
// fields for the whole call, so it is borrowed immutably here: a worker
// turn only needs `&self`.
//
// Daemon mode: the panel is a pure view over the client — there is no
// local runtime and no local executor. Workers are started and advanced
// by the daemon's own pass loop, so `run_pass` is a no-op and the
// snapshot comes from the socket.
