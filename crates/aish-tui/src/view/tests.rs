/// A dim span takes the palette's dim colour and drops the row's bold.
///
/// This is what makes a tool card's clock quieter than the tool name beside
/// it; the row tone is the accent, and the clock must not be drawn in it.
#[test]
fn a_dim_span_drops_to_the_palette_dim_and_loses_bold() {
    let dim = (0x9a, 0xa3, 0xad);
    let base = CellStyle::fg((0x10, 0x20, 0x30)).bolded();
    let styled = span_style(&base, aish_md_render::MdStyle::Dim, true, false, Some(dim));
    assert_eq!(styled.fg, Some(dim), "the dim span moves to the dim colour");
    assert!(!styled.bold, "and is not bold");
}

/// Without a palette there is no dimmer colour, so the row tone stands.
#[test]
fn a_dim_span_without_a_palette_keeps_the_row_tone() {
    let base = CellStyle::fg((0x10, 0x20, 0x30)).bolded();
    let styled = span_style(&base, aish_md_render::MdStyle::Dim, true, true, None);
    assert_eq!(styled.fg, Some((0x10, 0x20, 0x30)));
    assert!(styled.bold, "mono keeps the row's own emphasis");
}

/// The other span styles are unaffected by the dim parameter.
#[test]
fn a_plain_span_still_inherits_the_row_tone() {
    let base = CellStyle::fg((0x10, 0x20, 0x30));
    let styled = span_style(
        &base,
        aish_md_render::MdStyle::Plain,
        false,
        false,
        Some((1, 2, 3)),
    );
    assert_eq!(styled.fg, Some((0x10, 0x20, 0x30)));
}
use super::*;
use crate::render::{visible_width, Palette};
use crate::screen::{CellStyle, Screen};
use crate::state::{
    AgendaItem, AgendaState, AutoHeading, AutoRow, CardKind, CardState, DecisionCard, Detail,
    Focus, Header, Phase, ScheduleKind, ScheduleRow, SessionRow, SessionState, Snapshot,
    TimelineItem, ToolCallRow, WatchRow, Who,
};
use crate::state::{Panel, Section};

/// The text of every row, trailing blanks trimmed.
fn rows(screen: &Screen) -> Vec<String> {
    (0..screen.height())
        .map(|y| {
            let mut line = String::new();
            for cell in screen.cells_row(y) {
                if cell.is_continuation() {
                    continue;
                }
                if cell.ch.is_empty() {
                    line.push(' ');
                } else {
                    line.push_str(&cell.ch);
                }
            }
            line.trim_end().to_string()
        })
        .collect()
}

/// Render one frame with colour on, independent of the environment.
fn render(panel: &Panel, width: u16, height: u16) -> Vec<String> {
    pin_locale();
    let mut screen = Screen::new(width, height);
    draw_with(panel, &Palette::default(), &mut screen, true);
    rows(&screen)
}

/// Pin the render language for this test thread.
///
/// The hint row and the help overlay are translated, so a golden frame
/// would otherwise depend on the runner's `LANG` — green on a Chinese
/// desktop, red on CI. One `set_locale` per thread, because the manager is
/// thread-local and re-parsing the YAML on every key press would make the
/// suite crawl.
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

fn card(id: &str, kind: CardKind, state: CardState, what: &str, why: &str) -> TimelineItem {
    TimelineItem::Card(DecisionCard {
        id: id.to_string(),
        kind,
        ticket: "s2".to_string(),
        risk: if kind == CardKind::DangerousTool {
            "HIGH".to_string()
        } else {
            String::new()
        },
        what: what.to_string(),
        why: why.to_string(),
        state,
        at: "14:05".to_string(),
        proactive_signal: None,
    })
}

/// The board the design document draws in §2, as data.
fn board() -> Panel {
    let mut panel = Panel {
        focus: Focus::Input,
        ..Panel::default()
    };
    panel.apply_snapshot(Snapshot {
        header: Header {
            phase: Phase::Planning,
            sessions_live: 3,
            sessions_max: 4,
            needs_you: 2,
            auto_total: 12,
            ctx_percent: 18,
            backends: "claude›aish›exec".to_string(),
            clock: "14:05".to_string(),
        },
        timeline: vec![
            TimelineItem::Message {
                who: Who::You,
                text: "把 staging 的 token 轮换了，prod 先别动".to_string(),
                at: "14:04".to_string(),
            },
            TimelineItem::Message {
                who: Who::Sup,
                text: "拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康".to_string(),
                at: "14:04".to_string(),
            },
            TimelineItem::Message {
                who: Who::Sup,
                text: "✓ s1 refactor parser 完成：改 4 个文件，测试 38/38".to_string(),
                at: "14:04".to_string(),
            },
            card(
                "d1",
                CardKind::DangerousTool,
                CardState::Pending,
                "kubectl delete secret api-key -n stg",
                "为什么：轮换需先删旧 secret；已备份到 /tmp/bk",
            ),
            card(
                "d2",
                CardKind::ProposedWatch,
                CardState::Pending,
                "prod token 有效期 < 7 天",
                "依据：你说过“prod 先别动”",
            ),
        ],
        auto: vec![],
        agenda: vec![
            AgendaItem {
                id: "g1".to_string(),
                n: "①".to_string(),
                title: "备份 staging secret".to_string(),
                session: "s2".to_string(),
                state: AgendaState::Done,
                dep: String::new(),
                dep_met: false,
                progress: Some(1.0),
                priority: 0,
            },
            AgendaItem {
                id: "g2".to_string(),
                n: "②".to_string(),
                title: "轮换 staging token".to_string(),
                session: "s2".to_string(),
                state: AgendaState::Run,
                dep: "①".to_string(),
                dep_met: true,
                progress: None,
                priority: 0,
            },
            AgendaItem {
                id: "g3".to_string(),
                n: "③".to_string(),
                title: "验证服务健康".to_string(),
                session: String::new(),
                state: AgendaState::Wait,
                dep: "②".to_string(),
                dep_met: false,
                progress: None,
                priority: 0,
            },
            AgendaItem {
                id: "g4".to_string(),
                n: "④".to_string(),
                title: "更新 CHANGELOG".to_string(),
                session: "s1".to_string(),
                state: AgendaState::Wait,
                dep: "s1 结果卡".to_string(),
                dep_met: false,
                progress: None,
                priority: 0,
            },
        ],
        agenda_hidden: 0,
        sessions: vec![
            SessionRow {
                id: "s1".to_string(),
                backend: "aish".to_string(),
                task: "④ changelog".to_string(),
                state: SessionState::Running,
                ctx_percent: 0.41,
                tools: vec![
                    ToolCallRow {
                        name: "read_file".to_string(),
                        ok: Some(true),
                        at: "14:05".to_string(),
                    },
                    ToolCallRow {
                        name: "grep".to_string(),
                        ok: Some(true),
                        at: "14:05".to_string(),
                    },
                    ToolCallRow {
                        name: "edit_file".to_string(),
                        ok: None,
                        at: "14:05".to_string(),
                    },
                ],
                tool: "edit_file".to_string(),
                idle: String::new(),
            },
            SessionRow {
                id: "s2".to_string(),
                backend: "aish".to_string(),
                task: "② rotate".to_string(),
                state: SessionState::Waiting,
                ctx_percent: 0.12,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
            SessionRow {
                id: "s3".to_string(),
                backend: "aish".to_string(),
                task: "—".to_string(),
                state: SessionState::Idle,
                ctx_percent: 0.0,
                tools: Vec::new(),
                tool: String::new(),
                idle: "4m".to_string(),
            },
        ],
        watch: vec![
            WatchRow {
                id: "w1".to_string(),
                name: "disk /".to_string(),
                value: "71%".to_string(),
                history: vec![40.0, 45.0, 48.0, 55.0, 58.0, 62.0, 66.0, 71.0],
                bad: false,
                note: String::new(),
                at: "13:59".to_string(),
            },
            WatchRow {
                id: "w2".to_string(),
                name: "load 1m".to_string(),
                value: "0.8".to_string(),
                history: vec![0.6, 0.4, 0.9, 0.7, 0.5, 0.7, 0.6, 0.8],
                bad: false,
                note: String::new(),
                at: "14:05".to_string(),
            },
            WatchRow {
                id: "w3".to_string(),
                name: "mem free".to_string(),
                value: "34%".to_string(),
                history: vec![36.0, 36.0, 34.0, 34.0, 36.0, 36.0, 34.0, 34.0],
                bad: false,
                note: String::new(),
                at: "14:05".to_string(),
            },
            WatchRow {
                id: "w4".to_string(),
                name: "units failed".to_string(),
                value: "1".to_string(),
                history: vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0],
                bad: true,
                note: "nginx.service →已排入议程".to_string(),
                at: "14:05".to_string(),
            },
            WatchRow {
                id: "w5".to_string(),
                name: "cmd fail".to_string(),
                value: "8%".to_string(),
                history: vec![2.0, 3.0, 6.0, 2.0, 2.0, 1.0, 12.0, 8.0],
                bad: false,
                note: String::new(),
                at: "14:04".to_string(),
            },
        ],
        proactive: Default::default(),
    });
    panel
}

fn decided() -> Panel {
    let mut panel = board();
    panel.snapshot.timeline.retain(|item| match item {
        TimelineItem::Card(card) => card.id != "d1",
        _ => true,
    });
    panel.snapshot.timeline.insert(
        3,
        card(
            "d1",
            CardKind::DangerousTool,
            CardState::Approved,
            "kubectl delete secret api-key -n stg",
            "为什么：轮换需先删旧 secret；已备份到 /tmp/bk",
        ),
    );
    panel.reanchor();
    panel
}

fn chat_focus() -> Panel {
    let mut panel = board();
    panel.focus_chat();
    panel
}

/// A CHAT timeline long enough to scroll in a 30-row frame, with the
/// newest line at the bottom.
///
/// The timeline is messages only: a pending card would pin the window to
/// itself on entry, and these fixtures need a window that follows the end.
fn long_chat() -> Panel {
    let mut panel = board();
    panel.snapshot.timeline = (0..40)
        .map(|index| TimelineItem::Message {
            who: Who::Sup,
            text: format!("line {index} of a conversation longer than the pane"),
            at: "14:05".to_string(),
        })
        .collect();
    panel.card_sel = None;
    panel.focus_chat();
    let max = layout(&panel, 120, 30).chat.max_scroll;
    assert!(max > 0, "the fixture must exceed the CHAT viewport");
    panel
}

fn side_focus() -> Panel {
    let mut panel = board();
    panel.focus = Focus::Side;
    panel.side_sel = Some("w4".to_string());
    panel.set_side_items(side_items(&panel, 120, 30));
    panel
}

fn composer() -> Panel {
    let mut panel = board();
    panel.draft = "让 s3 去看下 nginx".to_string();
    panel.cursor = panel.char_len();
    panel
}

fn detail_overlay() -> Panel {
    let mut panel = board();
    panel.detail = Some(Detail::new(
        "审批详情",
        vec![
            ("会话".to_string(), "s2".to_string(), false),
            (
                "动作".to_string(),
                "kubectl delete secret api-key -n stg".to_string(),
                false,
            ),
            ("风险".to_string(), "HIGH".to_string(), false),
            (
                "理由".to_string(),
                "为什么：轮换需先删旧 secret；已备份到 /tmp/bk".to_string(),
                true,
            ),
        ],
    ));
    panel
}

fn watch_bad() -> Panel {
    let mut panel = board();
    // The fourth watch row is out of range and carries the supervisor's
    // note; keep only it plus a healthy neighbour so the row is provably
    // the breached one.
    panel.snapshot.watch.truncate(2);
    panel.snapshot.watch.push(WatchRow {
        id: "w4".to_string(),
        name: "units failed".to_string(),
        value: "1".to_string(),
        history: vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0],
        bad: true,
        note: "nginx.service →已排入议程".to_string(),
        at: "14:05".to_string(),
    });
    panel
}

const BOARD_140X40: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%                              claude›aish›exec  14:05",
    "┌ CHAT 2 ─────────────────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ──────────────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动                        14:04││ 还没有定时任务 · /schedule 添加                             │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康                 14:04││                                                             │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38             14:04││                                                             │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg                      ││                                                             │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk                       ││                                                             │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                                ││                                                             │",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                                   ││                                                             │",
    "│      ▌依据：你说过“prod 先别动”                                           │├ AGENDA ─────────────────────────────────────────────────────┤",
    "│      ▌y 启用监视 n 忽略                                                   ││ ✓ ① 备份 staging secret                      s2        done │",
    "│                                                                           ││ ▶ ② 轮换 staging token  ╰→ ①                 s2   ━━━╌╌╌╌╌  │",
    "│                                                                           ││ ○ ③ 验证服务健康  ← ②                                       │",
    "│                                                                           ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡              s1             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           │├ SESSIONS 3/4 ───────────────────────────────────1 待你处理 ─┤",
    "│                                                                           ││ s1 aish  ④ changelog  ⣾ edit_file               ▕██▁▁▏ 41%  │",
    "│                                                                           ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋                      │",
    "│                                                                           ││ s2 aish  ② rotate     ◆ 等审批                  ▕▁▁▁▁▏ 12%  │",
    "│                                                                           ││ s3 aish  —            idle 4m                   ▕▁▁▁▁▏  0%  │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           │├ WATCH 5 ────────────────────────────────────────────────────┤",
    "│                                                                           ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok                   13:59 │",
    "│                                                                           ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok                   14:05 │",
    "│                                                                           ││ ● mem free        34%  ██▁▁██▁▁  ok                   14:05 │",
    "│                                                                           ││ ▲ units failed      1  nginx.service →已排入议程 bad  14:05 │",
    "│                                                                           ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok                   14:04 │",
    "└───────────────────────────────────────────────────────────────────────────┘└─────────────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                                      Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
const BOARD_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
const BOARD_100X24: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12       claude›aish›exec  14:05",
    "┌ CHAT 2 ───────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动  14:04││ 还没有定时任务 · /schedule 添加           │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③    14:04││                                           │",
    "│       验证健康                                      ││                                           │",
    "│ sup   ✓ s1 refactor parser 完成：改 4          14:04│├ AGENDA ───────────────────────────────────┤",
    "│       个文件，测试 38/38                            ││ ✓ ① 备份 staging secret    s2        done │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg││ ▶ ② 轮换 staging token  ╰→…s2   ━━━╌╌╌╌╌  │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk ││ … 2 more                                  │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                          │├ SESSIONS 3/4 ─────────────────1 待你处理 ─┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天             ││ s1 aish  ④ changelog  ⣾ edit… ▕██▁▁▏ 41%  │",
    "│      ▌依据：你说过“prod 先别动”                     ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋    │",
    "│      ▌y 启用监视 n 忽略                             ││ s2 aish  ② rotate     ◆ 等审… ▕▁▁▁▁▏ 12%  │",
    "│                                                     ││ s3 aish  —            idle 4m ▕▁▁▁▁▏  0%  │",
    "│                                                     ││                                           │",
    "│                                                     │├ WATCH 5 ──────────────────────────────────┤",
    "│                                                     ││ ● disk /          71%   ok          13:59 │",
    "│                                                     ││ ● load 1m         0.8   ok          14:05 │",
    "│                                                     ││ ● mem free        34%   ok          14:05 │",
    "│                                                     ││ ▲ units failed      1  nginx.… bad  14:05 │",
    "│                                                     ││ ● cmd fail         8%   ok          14:04 │",
    "└─────────────────────────────────────────────────────┘└───────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助              Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
const BOARD_79X30: &[&str] = &[
    "aish supervisor needs 80×24",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
];
const DECIDED_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲1 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 1 ──────────────────────────────────────◇ 要不要启用监控 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup  ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌✓ 已批准 · 14:05                                         │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup❯ ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
const CHAT_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ─────────────────────────────────────⣾ 正在规划下一步… ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ↑↓ 滚动 [ ] 审批卡 y 批准 n 拒绝 ⏎ 详情 End/G 回底 Tab → 右栏 Esc         Ctrl+P 主动助手  ^S Hub  [CHAT]  Ctrl+C 退出",
];
const SIDE_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││❯▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ↑↓ 条目  PgUp/Dn 换段  x 停/取消定时  d 删会话  ⏎ 详情  Tab → 输入        Ctrl+P 主动助手  ^S Hub  [SIDE]  Ctrl+C 退出",
];
const COMPOSER_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯ 让 s3 去看下 nginx",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
const DETAIL_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮╭─ 审批详情 ───────────────────────────────────────────────────────────────────────╮                 │",
    "│      ▌y 批准 n  │                                                                                  │─────────────────┤",
    "│ sup  ▌◇ watch? p│  会话         s2                                                                 │  s2        done │",
    "│      ▌依据：你说│  动作         kubectl delete secret api-key -n stg                               │  s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视│  风险         HIGH                                                               │                 │",
    "│                 │  理由         为什么：轮换需先删旧 secret；已备份到 /tmp/bk                      │  s1             │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │─────1 待你处理 ─┤",
    "│                 │                                                                                  │     ▕██▁▁▏ 41%  │",
    "│                 │                                                                                  │le ⠋             │",
    "│                 │                                                                                  │     ▕▁▁▁▁▏ 12%  │",
    "│                 │                                                                                  │     ▕▁▁▁▁▏  0%  │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │─────────────────┤",
    "│                 │  Esc 关闭                                                                        │k          13:59 │",
    "│                 ╰──────────────────────────────────────────────────────────────────────────────────╯k          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
const WATCH_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 3 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];

/// Compare one frame against its golden rows, reporting the first row that
/// differs so a failure names the row instead of dumping the screen.
fn assert_frame(name: &str, panel: &Panel, width: u16, height: u16, expected: &[&str]) {
    let got = render(panel, width, height);
    let dump: String = got
        .iter()
        .map(|row| {
            format!(
                "\n    \"{}\",",
                row.replace('\\', "\\\\").replace('"', "\\\"")
            )
        })
        .collect();
    assert_eq!(
        got.len(),
        expected.len(),
        "{name}: expected {} rows, got {}{dump}",
        expected.len(),
        got.len()
    );
    for (index, (want, have)) in expected.iter().zip(got.iter()).enumerate() {
        assert_eq!(want, have, "{name}: row {index} differs.{dump}");
    }
}

#[test]
fn an_idle_supervisor_draws_one_state_glyph() {
    // The glyph is painted separately from the label, so the idle label must
    // not carry its own: two dots read as two supervisors.
    let mut panel = board();
    let mut header = panel.snapshot.header.clone();
    header.phase = Phase::Idle;
    header.needs_you = 0;
    panel.snapshot.header = header;
    panel
        .snapshot
        .timeline
        .retain(|item| !matches!(item, TimelineItem::Card(_)));
    let row = &render(&panel, 120, 30)[0];
    assert!(row.contains("● idle"), "row: {row}");
    assert!(!row.contains("● ●"), "the idle dot was drawn twice: {row}");
}

#[test]
fn board_140x40_golden() {
    assert_frame("board 140x40", &board(), 140, 40, BOARD_140X40);
}

#[test]
fn board_120x30_golden() {
    assert_frame("board 120x30", &board(), 120, 30, BOARD_120X30);
}

#[test]
fn board_100x24_golden() {
    assert_frame("board 100x24", &board(), 100, 24, BOARD_100X24);
}

#[test]
fn board_below_minimum_falls_back() {
    assert_frame("board 79x30", &board(), 79, 30, BOARD_79X30);
    // The fallback is one line; everything below it is blank.
    assert_eq!(BOARD_79X30[0], TOO_SMALL);
    assert!(BOARD_79X30[1..].iter().all(|row| row.is_empty()));
    let short = render(&board(), 80, 23);
    assert_eq!(short[0], TOO_SMALL);
    assert!(short[1..].iter().all(|row| row.is_empty()));
}

#[test]
fn board_80x24_renders_without_fallback() {
    let rows = render(&board(), 80, 24);
    let text = rows.join("\n");
    assert!(!text.contains(TOO_SMALL), "{text}");
    assert!(
        rows[0].contains("aish supervisor"),
        "the header fits: {text}"
    );
    for expected in ["CHAT", "AUTO", "AGENDA", "SESSIONS", "WATCH"] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert!(
        text.contains(&aish_i18n::t("shell.board.hint_input_narrow")),
        "the compact input hint is drawn without truncation: {text}"
    );
    assert!(
        text.contains(&aish_i18n::t("shell.board.hub_chord")),
        "the hub chord stays visible: {text}"
    );
}

#[test]
fn every_pane_hint_fits_at_80x24_in_every_locale() {
    for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
        aish_i18n::set_locale(locale);
        for (focus, key) in [
            (Focus::Input, "shell.board.hint_input_narrow"),
            (Focus::Chat, "shell.board.hint_chat_narrow"),
            (Focus::Side, "shell.board.hint_side_narrow"),
        ] {
            let mut panel = board();
            panel.focus = focus;
            let rows = render(&panel, 80, 24);
            let hint = aish_i18n::t(key);
            let drawn = rows.last().expect("a hint row");
            assert!(
                drawn.contains(&hint),
                "{locale} {key} was clipped: {hint:?} not in {drawn:?}"
            );
        }
    }
    aish_i18n::set_locale("zh-CN");
}

#[test]
fn a_decided_card_keeps_its_place() {
    assert_frame("decided 120x30", &decided(), 120, 30, DECIDED_120X30);
}

#[test]
fn chat_focus_drops_the_title_hint() {
    assert_frame("chat 120x30", &chat_focus(), 120, 30, CHAT_120X30);
}

#[test]
fn side_focus_selects_the_breached_watch_row() {
    assert_frame("side 120x30", &side_focus(), 120, 30, SIDE_120X30);
}

#[test]
fn the_composer_draws_the_draft_with_a_cursor() {
    assert_frame("composer 120x30", &composer(), 120, 30, COMPOSER_120X30);
}

#[test]
fn the_detail_overlay_covers_the_body() {
    assert_frame("detail 120x30", &detail_overlay(), 120, 30, DETAIL_120X30);
}

#[test]
fn a_breached_watch_row_shows_the_action_taken() {
    assert_frame("watch 120x30", &watch_bad(), 120, 30, WATCH_120X30);
}

/// A scheduled task is future work, not a verdict: the row must say what
/// will run, how often, and how soon, and must not borrow the ✓/✗ glyphs.
#[test]
fn a_scheduled_task_reads_as_future_work() {
    let mut panel = board();
    panel.snapshot.auto = vec![
        AutoRow::Heading(AutoHeading::Schedule),
        AutoRow::Schedule(ScheduleRow {
            id: "tm-1".to_string(),
            task: "check the CI".to_string(),
            kind: ScheduleKind::Goal,
            period: "30m".to_string(),
            due_in: 90,
            session: "s2".to_string(),

            once: false,
        }),
        AutoRow::Schedule(ScheduleRow {
            id: "tm-2".to_string(),
            task: "cargo test".to_string(),
            kind: ScheduleKind::Command,
            period: "2h".to_string(),
            due_in: 0,
            session: String::new(),

            once: false,
        }),
    ];
    let rows = render(&panel, 120, 30);
    let side: Vec<&String> = rows
        .iter()
        .filter(|row| row.contains("◷") || row.contains("SCHEDULE"))
        .collect();
    assert!(
        side.iter().any(|row| row.contains("SCHEDULE")),
        "the schedule heading is missing: {side:?}"
    );
    assert!(
        side.iter()
            .any(|row| row.contains("goal") && row.contains("every 30m") && row.contains("in 1m")),
        "the goal row must name its kind, period and countdown: {side:?}"
    );
    assert!(
        side.iter()
            .any(|row| row.contains("cmd") && row.contains("every 2h") && row.contains("due")),
        "a due command row says `due`, not `0s`: {side:?}"
    );
    // A timer has decided nothing, so it never wears a verdict glyph. Only
    // the SIDE pane is checked: CHAT's own `✓` lines share the frame, and
    // the split is where the two panes meet.
    let side_x = 120 * 55 / 100;
    for row in &side {
        if !row.contains('◷') {
            continue;
        }
        let pane: String = row.chars().skip(side_x as usize).collect();
        assert!(
            !pane.contains('✓'),
            "a timer must not read as approved: {row}"
        );
        assert!(
            !pane.contains('✗'),
            "a timer must not read as denied: {row}"
        );
    }
}

/// An empty column explains itself instead of reading as "still loading".
#[test]
fn an_empty_auto_column_says_so() {
    let mut panel = board();
    panel.snapshot.auto.clear();
    let rows = render(&panel, 120, 30);
    assert!(
        rows.iter().any(|row| row.contains("还没有定时任务")),
        "an empty AUTO column must explain what would fill it"
    );
}

#[test]
fn only_the_focused_pane_uses_the_accent_border() {
    let palette = Palette::default();
    let mut screen = Screen::new(120, 30);
    draw_with(&board(), &palette, &mut screen, true);
    // CHAT's top-left corner and SIDE's top-left corner.
    let chat = screen.cell(0, 1).unwrap().fg;
    let side = screen.cell(split_of(120), 1).unwrap().fg;
    assert_eq!(chat, Some(palette.chrome), "CHAT is not focused");
    assert_eq!(side, Some(palette.chrome), "SIDE is not focused");

    let mut chat_focused = Screen::new(120, 30);
    draw_with(&chat_focus(), &palette, &mut chat_focused, true);
    assert_eq!(
        chat_focused.cell(0, 1).unwrap().fg,
        Some(palette.accent),
        "the focused CHAT border must be Accent"
    );

    let mut side_focused = Screen::new(120, 30);
    draw_with(&side_focus(), &palette, &mut side_focused, true);
    assert_eq!(
        side_focused.cell(split_of(120), 1).unwrap().fg,
        Some(palette.accent),
        "the focused SIDE border must be Accent"
    );
}

/// The title bar and the SESSIONS rule must count sessions the same way.
///
/// They did not: the header read `header.sessions_live` while the rule
/// counted `state.active()` on the spot, so the golden board showed
/// `sessions 3/4` on the top row and `SESSIONS 2/4` below it.
#[test]
fn the_header_and_the_sessions_rule_agree() {
    let rows = render(&board(), 120, 30);
    let header = &rows[0];
    let rule = rows
        .iter()
        .find(|row| row.contains("SESSIONS "))
        .expect("a SESSIONS rule");
    let header_count = header
        .split("sessions ")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .expect("the header's session count");
    assert!(
        rule.contains(&format!("SESSIONS {header_count}/")),
        "the header says {header_count} but the rule says {rule:?}"
    );
}

/// `AUTO` must not claim a number the column contradicts.
///
/// `auto_total` counts approvals the supervisor granted on its own; the
/// column lists scheduled work. With no timers the pane read `AUTO 12` above
/// the text "还没有定时任务。".
#[test]
fn the_auto_title_names_both_of_its_numbers() {
    let rows = render(&board(), 120, 30);
    let title = rows
        .iter()
        .find(|row| row.contains("AUTO"))
        .expect("an AUTO title");
    assert!(title.contains("0 定时"), "no timers registered: {title:?}");
    assert!(
        title.contains("12 已自动批准"),
        "the automatic approvals are named separately: {title:?}"
    );
}

/// A breached WATCH row keeps its verdict and its time.
///
/// The note used to take the rest of the row and return, dropping `bad` and
/// `HH:MM` on exactly the row that most needs them: a breach with no time
/// cannot be correlated with anything.
#[test]
fn a_breached_watch_row_keeps_its_verdict_and_time() {
    let rows = render(&watch_bad(), 120, 30);
    let row = rows
        .iter()
        .find(|row| row.contains("units failed"))
        .expect("the breached row");
    assert!(
        row.contains("bad"),
        "the verdict survives the note: {row:?}"
    );
    assert!(
        row.contains("14:05"),
        "the sample time survives the note: {row:?}"
    );
    assert!(
        row.contains("nginx"),
        "the note is still there, clipped: {row:?}"
    );
}

/// A CHAT message carries its arrival time.
///
/// Only the approval cards used to, so a timeline could not be read against
/// a log or a screenshot.
#[test]
fn a_chat_message_carries_its_time() {
    let rows = render(&board(), 120, 30);
    let row = rows
        .iter()
        .find(|row| row.contains("把 staging 的 token 轮换了"))
        .expect("the first message");
    assert!(row.contains("14:04"), "the message is timed: {row:?}");
}

/// A draft longer than the row scrolls instead of being cut off.
///
/// `Screen::put` drops what does not fit, so a long message used to end
/// mid-word with the cursor invisible.
#[test]
fn a_long_draft_scrolls_rather_than_being_cut() {
    let mut panel = board();
    let long: String = "x".repeat(200);
    for ch in long.chars() {
        panel.insert_char(ch);
    }
    let rows = render(&panel, 120, 30);
    let input = &rows[rows.len() - 2];
    // The cursor is at the end, so the row must show the tail, not the head.
    assert!(
        input.contains("xxxx"),
        "the visible part is the draft: {input:?}"
    );
    assert!(
        input.trim_end().ends_with('x') || input.contains("xxxxx"),
        "the tail of the draft must be visible: {input:?}"
    );
    // And nothing was written past the right edge.
    assert!(
        visible_width(input) <= 120,
        "the row stays inside the grid: {} cells",
        visible_width(input)
    );
}

/// Hidden tool calls are counted, not silently dropped.
#[test]
fn hidden_tool_calls_are_counted() {
    let mut panel = board();
    let session = panel
        .snapshot
        .sessions
        .iter_mut()
        .find(|row| row.id == "s1")
        .expect("s1");
    for index in 0..3 {
        session.tools.push(crate::state::ToolCallRow {
            name: format!("extra_{index}"),
            ok: Some(true),
            at: "14:05".to_string(),
        });
    }
    let rows = render(&panel, 120, 30);
    // Only the newest three calls are drawn, so the row shows the `extra_*`
    // ones and must count the three that fell off the front.
    let row = rows
        .iter()
        .find(|row| row.contains("extra_"))
        .expect("the tool row");
    assert!(
        row.contains("+3"),
        "the three hidden calls are counted: {row:?}"
    );
}

#[test]
fn the_hint_row_names_the_focus() {
    for (focus, tag) in [
        (Focus::Input, "[INPUT]"),
        (Focus::Chat, "[CHAT]"),
        (Focus::Side, "[SIDE]"),
    ] {
        let mut panel = board();
        panel.focus = focus;
        let rows = render(&panel, 120, 30);
        let hints = rows.last().expect("a hint row");
        assert!(hints.contains(tag), "{tag} missing from {hints:?}");
        assert!(hints.contains("Ctrl+C 退出"));
    }
}

/// The hub chord must appear in every pane's hint row.
///
/// `^S`/`Alt+A` opens the Agent Hub from any pane, but it was in no hint and
/// no help line, so it was only usable by someone who already knew it.
#[test]
fn the_hint_row_names_the_hub_chord_in_every_pane() {
    for focus in [Focus::Input, Focus::Chat, Focus::Side] {
        let mut panel = board();
        panel.focus = focus;
        let rows = render(&panel, 120, 30);
        let hints = rows.last().expect("a hint row");
        assert!(hints.contains("^S Hub"), "{focus:?} hint: {hints:?}");
    }
}

/// An armed unschedule must name itself on the hint row.
///
/// It was the one confirmation the hint row never showed, and its window
/// never closed — so nothing on screen said an `x` was armed, and a stray
/// `x` minutes later cancelled the timer.
#[test]
fn the_hint_row_names_the_armed_unschedule() {
    let mut panel = board();
    panel.focus = Focus::Side;
    panel.confirm_unschedule = Some("tm-1".to_string());
    let rows = render(&panel, 120, 30);
    let hints = rows.last().expect("a hint row");
    assert!(hints.contains("取消定时任务 tm-1"), "{hints:?}");
    assert!(hints.contains("x 确认"), "{hints:?}");
    assert!(hints.contains("Esc 取消"), "{hints:?}");
}

/// The selection must survive `NO_COLOR`.
///
/// The selection used to be a background colour alone, and `on()` bolds
/// every row that carries one — so with colour off a selected row and an
/// unselected one were both bold and the cursor was invisible. The caret is
/// a glyph, so it reads the same either way.
#[test]
fn the_selection_caret_survives_without_colour() {
    let mut panel = board();
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());
    for colour in [true, false] {
        let mut screen = Screen::new(120, 30);
        draw_with(&panel, &Palette::default(), &mut screen, colour);
        let rows = rows(&screen);
        let sessions = rows
            .iter()
            .find(|row| row.contains("s1 aish"))
            .unwrap_or_else(|| panic!("no s1 row in {rows:?}"));
        assert!(
            sessions.contains('❯'),
            "colour={colour}: the SIDE cursor is missing from {sessions:?}"
        );
    }
    // And the same for the selected CHAT card.
    let mut panel = board();
    panel.focus_chat();
    for colour in [true, false] {
        let mut screen = Screen::new(120, 30);
        draw_with(&panel, &Palette::default(), &mut screen, colour);
        let rows = rows(&screen);
        let card = rows
            .iter()
            .find(|row| row.contains("kubectl delete secret"))
            .unwrap_or_else(|| panic!("no card row in {rows:?}"));
        assert!(
            card.contains('❯'),
            "colour={colour}: the CHAT cursor is missing from {card:?}"
        );
    }
}

#[test]
fn without_colour_the_frame_has_no_foregrounds() {
    let mut screen = Screen::new(120, 30);
    draw_with(&board(), &Palette::default(), &mut screen, false);
    for y in 0..screen.height() {
        for cell in screen.cells_row(y) {
            assert!(cell.fg.is_none(), "row {y} still paints a colour");
            assert!(cell.bg.is_none() || cell.bold);
        }
    }
}

/// The column the SIDE pane starts at, as the layout splits the width.
fn split_of(width: u16) -> u16 {
    width * CHAT_SHARE / 100
}

#[test]
fn wrap_never_loses_a_character() {
    // A word longer than the line used to be cut *with* an ellipsis, which
    // silently dropped the text after it. Every glyph must survive.
    let long = "abcdefghijklmnopqrstuvwxyz0123456789";
    let lines = wrap(long, 10);
    assert_eq!(lines.concat(), long, "wrapping dropped characters");
    assert!(lines.iter().all(|line| visible_width(line) <= 10));

    // CJK has no spaces at all, so it is the case that matters.
    let cjk = "把staging的token轮换了prod先别动";
    let lines = wrap(cjk, 8);
    assert_eq!(lines.concat(), cjk, "CJK wrapping dropped characters");
    assert!(lines.iter().all(|line| visible_width(line) <= 8));
}

#[test]
fn wrap_keeps_explicit_newlines_as_breaks() {
    let lines = wrap("one\ntwo", 20);
    assert_eq!(lines, vec!["one".to_string(), "two".to_string()]);
}

#[test]
fn a_scrolled_chat_reports_its_bound() {
    let mut panel = board();
    let view = |panel: &Panel| layout(panel, 120, 30).chat;
    let first = view(&panel);
    assert_eq!(
        first.max_scroll as usize,
        first
            .rows
            .len()
            .saturating_sub(usize::from(first.y1.saturating_sub(first.y0 + 1)))
    );
    panel.chat_scroll = u16::MAX;
    panel.free_scroll = true;
    let clamped = view(&panel);
    assert_eq!(clamped.scrolled, clamped.max_scroll, "scroll is clamped");
}

/// The off-bottom signal counts the rows the window really left behind, so
/// it is exact rather than a guess, and it disappears at the bottom.
#[test]
fn the_navigation_signal_counts_the_real_offbottom_rows() {
    let mut panel = long_chat();
    let tail = |panel: &Panel| chat_tail(panel, &layout(panel, 120, 30).chat);
    assert!(
        !tail(&panel).text.contains('↓'),
        "a window at the newest row offers nothing to jump to: {:?}",
        tail(&panel).text
    );
    panel.chat_scroll = 5;
    panel.free_scroll = true;
    let geom = layout(&panel, 120, 30).chat;
    assert!(geom.scrolled > 0, "the fixture must actually scroll");
    let scrolled = chat_tail(&panel, &geom);
    assert_eq!(
        scrolled
            .segments
            .iter()
            .find(|segment| segment.kind == TailKind::Newer)
            .map(|segment| segment.text.clone()),
        Some(crate::text::chat_newer(Focus::Chat, geom.scrolled)),
        "{scrolled:?}"
    );
    assert!(
        scrolled
            .segments
            .iter()
            .find(|segment| segment.kind == TailKind::Newer)
            .is_some_and(|segment| segment.text.contains(&geom.scrolled.to_string())),
        "the count is the geometry's own, not a guess: {scrolled:?}"
    );
    // `End` returns; there is nothing newer, so the signal is gone.
    panel.follow_chat();
    assert!(
        !tail(&panel).text.contains('↓'),
        "returning to the bottom must drop the signal"
    );
}

/// The navigation signal names the key that actually works for the focus:
/// `End` edits the draft in INPUT and does nothing in SIDE, so a tail that
/// told everyone "End" would point at a dead key.
#[test]
fn the_navigation_signal_names_the_key_that_works_there() {
    let mut panel = long_chat();
    panel.chat_scroll = 3;
    panel.free_scroll = true;
    let signal = |focus: Focus| {
        let mut panel = panel.clone();
        panel.focus = focus;
        let tail = chat_tail(&panel, &layout(&panel, 120, 30).chat);
        tail.segments
            .iter()
            .find(|segment| segment.kind == TailKind::Newer)
            .map(|segment| segment.text.clone())
            .expect("a scrolled window always offers a way back")
    };
    assert!(signal(Focus::Chat).contains("End/G"));
    // INPUT's arrows scroll CHAT only while the draft is empty; `End` there
    // moves the draft cursor, so it is not named.
    let input = signal(Focus::Input);
    assert!(input.contains("↓/PgDn"), "{input:?}");
    assert!(
        !input.contains("End"),
        "INPUT's End edits the draft: {input:?}"
    );
    // SIDE has no scroll keys at all: the way back is to reach CHAT first.
    let side = signal(Focus::Side);
    assert!(side.contains("Shift+Tab"), "{side:?}");
    assert!(!side.contains("End"), "SIDE has no End: {side:?}");
}

/// A phase sentence or a key's feedback must not swallow the way back: the
/// signal is appended, and the notice is cut to whatever room is left.
#[test]
fn a_phase_or_hint_never_hides_the_navigation_signal() {
    let mut panel = long_chat();
    panel.chat_scroll = 4;
    panel.free_scroll = true;
    // The board's snapshot is planning, so the phase notice is standing.
    let with_phase = chat_tail(&panel, &layout(&panel, 120, 30).chat);
    assert!(
        with_phase
            .segments
            .iter()
            .any(|segment| segment.kind == TailKind::Phase),
        "the phase sentence is still shown beside the signal: {with_phase:?}"
    );
    let nav = with_phase
        .segments
        .iter()
        .find(|segment| segment.kind == TailKind::Newer)
        .expect("the signal survives a phase sentence");
    assert_eq!(with_phase.text.trim_end(), {
        let phase = with_phase
            .segments
            .iter()
            .find(|segment| segment.kind == TailKind::Phase)
            .expect("phase");
        format!("{}  {}", phase.text, nav.text)
    });

    // Now a transient hint on top of a scrolled window.
    panel.say("已批准 s2 的 kubectl delete secret");
    let with_hint = chat_tail(&panel, &layout(&panel, 120, 30).chat);
    assert!(
        with_hint
            .segments
            .iter()
            .any(|segment| segment.kind == TailKind::Hint),
        "the key's feedback still lands: {with_hint:?}"
    );
    assert!(
        with_hint
            .segments
            .iter()
            .any(|segment| segment.kind == TailKind::Newer),
        "and the signal is still there: {with_hint:?}"
    );
}

/// At the narrowest pane the tail keeps the signal and gives up the notice,
/// because the notice is status and the signal is the only way back.
#[test]
fn a_too_narrow_tail_keeps_the_way_back() {
    let mut panel = long_chat();
    panel.chat_scroll = 2;
    panel.free_scroll = true;
    let chat = ChatGeom {
        x0: 0,
        y0: 1,
        x1: 28,
        y1: 20,
        ..layout(&panel, 120, 30).chat
    };
    let tail = chat_tail(&panel, &chat);
    assert!(
        tail.segments
            .iter()
            .any(|segment| segment.kind == TailKind::Newer),
        "a cramped pane must still offer the way back: {tail:?}"
    );
    assert!(
        visible_width(&tail.text) + 4 < chat.x1 - chat.x0,
        "and the tail must still fit the frame: {:?}",
        tail.text
    );
}

/// A decided card still sits in the timeline, so the signal must count
/// geometry rows, not unread events: after `End` it is simply gone.
#[test]
fn reaching_the_bottom_clears_the_signal_in_one_key() {
    let mut panel = long_chat();
    panel.chat_scroll = u16::MAX;
    panel.free_scroll = true;
    let before = chat_tail(&panel, &layout(&panel, 120, 30).chat);
    assert!(before.text.contains('↓'), "scrolled: {:?}", before.text);
    panel.follow_chat();
    let after = chat_tail(&panel, &layout(&panel, 120, 30).chat);
    assert!(
        !after
            .segments
            .iter()
            .any(|segment| segment.kind == TailKind::Newer),
        "one key back to the end clears it: {after:?}"
    );
}

/// A browsing window must not drift when the timeline appends: the row
/// being read stays at the same screen row. The layout compensates by the
/// growth, measured from the previous frame's row count.
#[test]
fn appending_a_line_does_not_move_the_row_being_read() {
    let mut panel = long_chat();
    panel.chat_scroll = 6;
    panel.free_scroll = true;
    let before = layout(&panel, 120, 30).chat;
    panel.sync_chat(&before.window());
    let top_before = before.start;
    let total_before = before.rows.len();

    // Two lines arrive at the end.
    for index in 0..2 {
        panel.snapshot.timeline.push(TimelineItem::Message {
            who: Who::Sup,
            text: format!("appended {index}"),
            at: "14:06".to_string(),
        });
    }
    let after = layout(&panel, 120, 30).chat;
    assert_eq!(
        after.rows.len(),
        total_before + 2,
        "the fixture must actually grow"
    );
    assert_eq!(
        after.start, top_before,
        "the top of the window must not move when lines are appended"
    );
    assert_eq!(
        after.scrolled,
        before.scrolled + 2,
        "the scroll absorbs the growth instead of the view"
    );
}

/// The shell's notice ring is capped, so appending one line also drops one
/// from the front and the row count does not change. A count cannot see
/// that; the anchor can, and it keeps the line being read still.
#[test]
fn a_capped_ring_does_not_drift_the_row_being_read() {
    let mut panel = long_chat();
    panel.chat_scroll = 6;
    panel.free_scroll = true;
    let before = layout(&panel, 120, 30).chat;
    panel.sync_chat(&before.window());
    let top_before = before.start;
    let anchored = before.rows[before.start].text.clone();
    let total_before = before.rows.len();

    // One line arrives at the end and one drops off the front: the total is
    // unchanged, exactly as the capped ring behaves.
    panel.snapshot.timeline.remove(0);
    panel.snapshot.timeline.push(TimelineItem::Message {
        who: Who::Sup,
        text: "appended".to_string(),
        at: "14:06".to_string(),
    });
    let after = layout(&panel, 120, 30).chat;
    assert_eq!(after.rows.len(), total_before, "the count cannot see it");
    // The anchored row is still the first one painted: its index shifted
    // down by the row dropped in front of it, and so did the window, so the
    // line sits on the same screen row.
    assert_eq!(
        after.rows[after.start].text, anchored,
        "the anchored row must still be at the top of the window"
    );
    assert_eq!(
        after.start,
        top_before - 1,
        "the window follows the dropped row so the content does not move"
    );
}

/// Following the end is not browsing: an appended line keeps the window at
/// the newest row rather than banking a scroll that freezes it.
#[test]
fn following_the_end_stays_at_the_newest_row() {
    let mut panel = long_chat();
    let before = layout(&panel, 120, 30).chat;
    assert_eq!(before.scrolled, 0, "the fixture follows the end");
    panel.sync_chat(&before.window());
    panel.snapshot.timeline.push(TimelineItem::Message {
        who: Who::Sup,
        text: "appended".to_string(),
        at: "14:06".to_string(),
    });
    let after = layout(&panel, 120, 30).chat;
    assert_eq!(after.scrolled, 0, "the live end must stay pinned");
    assert!(
        after.start > before.start,
        "the newest row is still the last one painted"
    );
}

/// A card arriving must not move the window: only `[`/`]` and entering CHAT
/// pin it. A browsing person keeps the row they are reading.
#[test]
fn a_card_arriving_does_not_move_a_browsing_window() {
    let mut panel = long_chat();
    // No pending card yet, so the arrival is the one that gets selected.
    panel
        .snapshot
        .timeline
        .retain(|item| !matches!(item, TimelineItem::Card(card) if card.state.pending()));
    panel.card_sel = None;
    panel.chat_scroll = 6;
    panel.free_scroll = true;
    panel.card_pin = false;
    let before = layout(&panel, 120, 30).chat;
    panel.sync_chat(&before.window());
    let top_before = before.start;

    // A pending card arrives and re-anchors the selection onto it.
    panel.snapshot.timeline.push(card(
        "new",
        CardKind::DangerousTool,
        CardState::Pending,
        "rm -rf /",
        "why",
    ));
    panel.reanchor_cards();
    assert_eq!(panel.card_sel.as_deref(), Some("new"));
    assert!(!panel.card_pin, "a card arriving must not pin the view");

    let after = layout(&panel, 120, 30).chat;
    assert_eq!(
        after.start, top_before,
        "the browsing window must not jump to the new card"
    );
}

/// `[`/`]` (and entering CHAT) pin the selection, so the card is brought
/// into view even when it is above the fold.
#[test]
fn asking_for_a_card_scrolls_it_into_view() {
    let mut panel = long_chat();
    // A card at the very top, far above a window following the end.
    panel.snapshot.timeline.insert(
        0,
        card(
            "old",
            CardKind::DangerousTool,
            CardState::Pending,
            "kubectl delete secret",
            "why",
        ),
    );
    panel.card_sel = Some("old".to_string());
    panel.card_pin = true;
    let geom = layout(&panel, 120, 30).chat;
    assert!(geom.scrolled > 0, "the pinned card must scroll into view");
    let card_top = geom
        .rows
        .iter()
        .position(|row| row.card.as_deref() == Some("old"))
        .expect("the card is in the timeline");
    assert!(
        card_top >= geom.start && card_top < geom.start + geom.painted,
        "the pinned card must be inside the window"
    );
    assert!(
        !geom.card_hidden,
        "a card lined up with the window is visible"
    );
}

/// `y`/`n` must not decide a card that is off screen: the geometry reports
/// it, and the state refuses the key on that report.
#[test]
fn an_off_screen_card_is_reported_hidden() {
    let mut panel = long_chat();
    panel.snapshot.timeline.insert(
        0,
        card(
            "old",
            CardKind::DangerousTool,
            CardState::Pending,
            "kubectl delete secret",
            "why",
        ),
    );
    panel.card_sel = Some("old".to_string());
    // Not pinned: the window follows the end, so the card at the top is off
    // screen.
    panel.card_pin = false;
    let geom = layout(&panel, 120, 30).chat;
    assert_eq!(geom.scrolled, 0, "the window follows the end");
    assert!(
        geom.card_hidden,
        "a card above the fold cannot be answered blind"
    );
}

/// A finished-but-unaccepted session must say "待验收", not "等审批": the
/// two ask for different keys, and telling the person to approve a result
/// nobody asked them to approve is exactly the confusion this row is for.
#[test]
fn a_review_row_does_not_read_as_an_approval_wait() {
    let mut panel = board();
    panel.snapshot.sessions = vec![
        SessionRow {
            id: "s1".to_string(),
            backend: "aish".to_string(),
            task: "rotate token".to_string(),
            state: SessionState::Waiting,
            ctx_percent: 0.1,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
        SessionRow {
            id: "s2".to_string(),
            backend: "aish".to_string(),
            task: "write the test".to_string(),
            state: SessionState::Review,
            ctx_percent: 0.2,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
        SessionRow {
            id: "s3".to_string(),
            backend: "aish".to_string(),
            task: "pick a branch".to_string(),
            state: SessionState::Answer,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
    ];
    let rows = render(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(text.contains("◆ 待验收"), "the review row: {text}");
    // The label names the work the person is being asked to accept: the
    // bare word said only that somebody owed an acceptance.
    assert!(
        rows.iter()
            .any(|row| row.contains("◆ 待验收 · write the test")),
        "the review row names its work: {text}"
    );
    assert!(text.contains("◆ 等审批"), "the approval row: {text}");
    assert!(text.contains("◆ 等回答"), "the question row: {text}");
    // The labels are distinct on the frame itself, not only in the enum.
    let labels = [
        rows.iter().filter(|row| row.contains("待验收")).count(),
        rows.iter().filter(|row| row.contains("等审批")).count(),
        rows.iter().filter(|row| row.contains("等回答")).count(),
    ];
    assert!(labels.iter().all(|count| *count >= 1), "{text}");
}

/// At the 80-column floor the compact SIDE column must still show the
/// whole state label. The task and meter used to squeeze the state column
/// to four cells, leaving Waiting, Answer and Review all as `◆ …`, which
/// made the three "a person is needed" states impossible to tell apart.
#[test]
fn session_state_labels_stay_readable_at_80x24() {
    let mut panel = board();
    panel.snapshot.watch.clear();
    panel.snapshot.sessions = vec![
        SessionRow {
            id: "s1".to_string(),
            backend: "aish-exec".to_string(),
            task: "rotate token".to_string(),
            state: SessionState::Waiting,
            ctx_percent: 0.1,
            tools: Vec::new(),
            tool: "kubectl delete secret".to_string(),
            idle: String::new(),
        },
        SessionRow {
            id: "s2".to_string(),
            backend: "aish".to_string(),
            task: "write the test".to_string(),
            state: SessionState::Review,
            ctx_percent: 0.2,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
        SessionRow {
            id: "s3".to_string(),
            backend: "aish-exec".to_string(),
            task: "pick a branch".to_string(),
            state: SessionState::Answer,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: "which branch?".to_string(),
            idle: String::new(),
        },
    ];
    let rows = render(&panel, 80, 24);
    let text = rows.join("\n");
    for label in ["◆ 等审批", "◆ 待验收", "◆ 等回答"] {
        assert!(
            text.contains(label),
            "the full state label {label:?} must be visible at 80x24: {text}"
        );
    }
    assert!(
        !text.contains("◆ …"),
        "no state row may collapse to the glyph and an ellipsis: {text}"
    );
    let state_rows: Vec<&String> = rows
        .iter()
        .filter(|row| {
            row.contains("◆ 等审批") || row.contains("◆ 待验收") || row.contains("◆ 等回答")
        })
        .collect();
    assert_eq!(state_rows.len(), 3, "one distinct row per state: {text}");
}

/// A settled session is exactly one row: no tools and no running tool. If
/// it took the two-row path its empty calls line would read as a session
/// that is merely quiet.
#[test]
fn a_failed_session_is_one_row_and_says_so() {
    let mut panel = board();
    panel.snapshot.sessions = vec![
        SessionRow {
            id: "s1".to_string(),
            backend: "aish".to_string(),
            task: "rotate token".to_string(),
            state: SessionState::Done,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
        SessionRow {
            id: "s2".to_string(),
            backend: "aish".to_string(),
            task: "verify health".to_string(),
            state: SessionState::Failed,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        },
    ];
    let geom = layout(&panel, 120, 30);
    assert_eq!(geom.side.session_slots.len(), 2, "one row each");
    assert!(geom.side.session_slots.iter().all(|slot| slot.single));

    let rows = render(&panel, 120, 30);
    assert!(
        rows.iter().any(|row| row.contains("✓ done")),
        "a finished session must name itself: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("✗ failed")),
        "a failed session must name itself"
    );
    // The settled rows must not claim to be running: check only their own
    // rows, since the title bar legitimately shows a supervisor spinner.
    for slot in &geom.side.session_slots {
        assert!(
            !rows[usize::from(slot.row)].contains('⣾'),
            "settled row {} claims to be running",
            slot.row
        );
    }
}

#[test]
fn every_session_is_reachable_even_when_the_pane_is_short() {
    // Six sessions with tool lists in a 24-row pane cannot all fit; the
    // cursor must still be able to select the last one and the pane must
    // show it rather than leaving it permanently below the fold.
    let mut panel = board();
    panel.snapshot.sessions = (1..=6)
        .map(|index| SessionRow {
            id: format!("s{index}"),
            backend: "aish".to_string(),
            task: format!("{index} work"),
            state: SessionState::Running,
            ctx_percent: 0.3,
            tools: vec![ToolCallRow {
                name: "read_file".to_string(),
                ok: None,
                at: "14:05".to_string(),
            }],
            tool: "read_file".to_string(),
            idle: String::new(),
        })
        .collect();
    panel.set_side_items(side_items(&panel, 120, 24));
    assert_eq!(
        panel
            .side_items
            .iter()
            .filter(|item| item.section == Section::Sessions)
            .count(),
        6,
        "every session must be selectable, not only the ones that fit"
    );
    panel.side_sel = Some("s6".to_string());
    panel.side_anchor = Some(Section::Sessions);
    let geom = layout(&panel, 120, 24);
    assert!(
        geom.side.session_slots.iter().any(|slot| slot.index == 5),
        "the selected session must be drawn, not hidden below the fold"
    );
}

#[test]
fn a_tall_detail_wraps_and_reports_more_rows() {
    let mut panel = board();
    // One value far wider than the overlay: it must wrap, and the footer
    // must say there is more to scroll to.
    panel.detail = Some(Detail::new(
        "审批详情",
        vec![(
            "动作".to_string(),
            "kubectl delete secret api-key -n staging --dry-run=server ".repeat(30),
            false,
        )],
    ));
    let rows = render(&panel, 120, 30);
    let body: Vec<&String> = rows.iter().filter(|row| row.contains("动作")).collect();
    assert_eq!(body.len(), 1, "the key is printed once, on its first line");
    let footer = rows
        .iter()
        .find(|row| row.contains("Esc 关闭"))
        .expect("a footer");
    assert!(
        footer.contains("还有"),
        "long content must announce scrolling: {footer:?}"
    );

    // Scrolled to the end, the last part of the value is visible.
    panel.detail_scroll = 60;
    let rows = render(&panel, 120, 30);
    assert!(
        rows.iter().any(|row| row.contains("dry-run=server")),
        "scrolling must reach the wrapped tail"
    );
}

// ── Agent Hub ───────────────────────────────────────────────────────────

/// The hub over the board's three sessions, with the cursor on the second.
fn hub_panel() -> Panel {
    let mut panel = board();
    let mut hub = crate::hub::Hub::open(&panel.snapshot, Some("s2"));
    hub.output = vec![
        "read src/parse.rs".to_string(),
        "grep pattern foo -> 3 matches".to_string(),
    ];
    hub.output_id = Some("s2".to_string());
    panel.hub = Some(hub);
    panel
}

#[test]
fn the_hub_draws_the_roster_and_the_inspector_side_by_side() {
    let rows = render(&hub_panel(), 120, 30);
    let text = rows.join("\n");
    assert!(rows[0].contains("Agent Hub"), "{text}");
    assert!(rows[0].contains("3 agents"), "the summary: {text}");
    // Every agent is on the roster, with its lifecycle glyph.
    assert!(text.contains("▶ s1"), "running: {text}");
    assert!(text.contains("◆ s2"), "waiting: {text}");
    assert!(text.contains("○ s3"), "idle: {text}");
    // The inspector names the selected agent and its sections. The labels
    // are translated, so the assertion reads the same keys the painter does
    // instead of freezing one language into the test.
    for section in [
        "shell.board.sec_task",
        "shell.board.sec_current",
        "shell.board.sec_tools",
        "shell.board.sec_output",
        "shell.board.sec_actions",
    ] {
        let label = aish_i18n::t(section);
        assert!(text.contains(&label), "missing {section}: {text}");
    }
    assert!(text.contains("② rotate"), "the task: {text}");
    assert!(text.contains("◆ 等审批"), "the current state: {text}");
    assert!(text.contains("grep pattern foo"), "the output tail: {text}");
    // The two columns are divided, not merged.
    assert!(
        rows.iter()
            .any(|row| row.contains("│ Agent Hub") || row.contains("─┬")),
        "a divider: {text}"
    );
}

#[test]
fn the_hub_marks_the_cursor_with_an_arrow() {
    let rows = render(&hub_panel(), 120, 30);
    let selected = rows
        .iter()
        .find(|row| row.contains("◆ s2"))
        .expect("the selected row");
    assert!(selected.contains("❯"), "the cursor: {selected:?}");
    let other = rows
        .iter()
        .find(|row| row.contains("▶ s1"))
        .expect("another row");
    assert!(!other.contains("❯"), "only one cursor: {other:?}");
}

#[test]
fn the_hub_detail_screen_uses_the_whole_width() {
    let mut panel = hub_panel();
    panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Detail;
    let rows = render(&panel, 120, 30);
    let text = rows.join("\n");
    assert!(rows[0].contains("Agent Hub · s2"), "the title: {text}");
    assert!(
        text.contains(&aish_i18n::t("shell.board.sec_output")),
        "{text}"
    );
    assert!(text.contains("grep pattern foo"), "{text}");
    // No roster: the other agents are not on this screen.
    assert!(!text.contains("▶ s1"), "the detail is one agent: {text}");
    assert!(
        rows.iter()
            .any(|row| row.contains(&aish_i18n::t("shell.board.hub_hint_detail"))),
        "the way back: {text}"
    );
}

#[test]
fn a_narrow_hub_draws_one_column_and_swaps_with_tab() {
    let mut panel = hub_panel();
    // 80 columns is below `SPLIT_MIN_WIDTH`: the roster alone.
    let rows = render(&panel, 80, 30);
    let text = rows.join("\n");
    assert!(text.contains("▶ s1"), "{text}");
    assert!(
        !text.contains(&aish_i18n::t("shell.board.sec_task")),
        "no inspector yet: {text}"
    );
    assert!(
        text.contains(&aish_i18n::t("shell.board.hub_hint_narrow_roster")),
        "the swap hint: {text}"
    );

    panel.hub.as_mut().unwrap().narrow_detail = true;
    let rows = render(&panel, 80, 30);
    let text = rows.join("\n");
    assert!(
        text.contains(&aish_i18n::t("shell.board.sec_task")),
        "{text}"
    );
    assert!(!text.contains("▶ s1"), "the roster is hidden: {text}");
    assert!(
        text.contains(&aish_i18n::t("shell.board.hub_hint_narrow_detail")),
        "the swap hint: {text}"
    );
}

#[test]
fn a_hub_below_the_minimum_only_says_so() {
    let panel = hub_panel();
    let rows = render(&panel, 39, 30);
    assert_eq!(rows[0], crate::hub::TOO_SMALL);
    assert!(rows[1..].iter().all(|row| row.is_empty()));
}

#[test]
fn an_empty_hub_says_how_to_get_an_agent() {
    let mut panel = board();
    panel.snapshot.sessions.clear();
    panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, None));
    let rows = render(&panel, 120, 30);
    let text = rows.join("\n");
    assert!(
        text.contains(&aish_i18n::t("shell.board.no_agents_yet")),
        "{text}"
    );
    assert!(
        text.contains(&aish_i18n::t("shell.board.no_agent_selected")),
        "{text}"
    );
}

#[test]
fn the_hub_filter_is_visible_while_typing() {
    let mut panel = hub_panel();
    {
        let hub = panel.hub.as_mut().unwrap();
        hub.filtering = true;
        hub.filter = "rot".to_string();
    }
    let rows = render(&panel, 120, 30);
    let text = rows.join("\n");
    assert!(text.contains("/rot▏"), "the filter line: {text}");
    assert!(text.contains("filter: rot"), "and the summary: {text}");
    assert!(!text.contains("▶ s1"), "the filter narrowed it: {text}");
}

#[test]
fn a_long_roster_windows_around_the_cursor() {
    let mut panel = board();
    panel.snapshot.sessions = (0..40)
        .map(|index| SessionRow {
            id: format!("s{index}"),
            backend: "aish".to_string(),
            task: format!("task {index}"),
            state: SessionState::Idle,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        })
        .collect();
    panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s20")));
    let rows = render(&panel, 120, 30);
    let text = rows.join("\n");
    assert!(text.contains("❯ ○ s20"), "the cursor is on screen: {text}");
    assert!(
        text.contains("more"),
        "and the hidden rows are counted: {text}"
    );
    assert!(!text.contains("s0 "), "the top is off screen: {text}");
}

#[test]
fn the_hub_armed_action_replaces_the_hint_row() {
    let mut panel = hub_panel();
    panel.hub.as_mut().unwrap().confirm_stop = Some("s2".to_string());
    let rows = render(&panel, 120, 30);
    let last = rows.last().expect("a hint row");
    assert!(last.contains("停止 s2？"), "{last:?}");
    assert!(last.contains("Esc 取消"), "{last:?}");
}

use crate::hub::{Hub, HubScreen, RowKind};
use aish_core::{BlockKind, OutputBlock};

fn block(kind: BlockKind, text: &str) -> OutputBlock {
    OutputBlock {
        kind,
        text: text.to_string(),
        tool: String::new(),
        ok: None,
        at: 0,
        ..Default::default()
    }
}

fn tool_block(kind: BlockKind, tool: &str, text: &str, ok: Option<bool>) -> OutputBlock {
    OutputBlock {
        kind,
        text: text.to_string(),
        tool: tool.to_string(),
        ok,
        at: 0,
        ..Default::default()
    }
}

/// The mixed transcript from the acceptance criteria: ten thinking lines,
/// a tool call, its result, markdown prose with a table, and a status line.
fn mixed_blocks() -> Vec<OutputBlock> {
    let mut blocks: Vec<OutputBlock> = (0..10)
        .map(|i| {
            block(
                BlockKind::Thinking,
                &format!("considered option {i} and rejected it"),
            )
        })
        .collect();
    blocks.push(tool_block(
        BlockKind::ToolCall,
        "bash",
        "rotate --dry-run",
        None,
    ));
    blocks.push(tool_block(
        BlockKind::ToolResult,
        "bash",
        "line1\nline2\nline3\nline4\nline5",
        Some(true),
    ));
    blocks.push(block(
            BlockKind::Text,
            "## Plan\n\nDo the **safe** thing with `kubectl`.\n\n| step | status |\n|----|----|\n| backup | ok |\n",
        ));
    blocks.push(block(BlockKind::Status, "[worker] dispatch: aish (rotate)"));
    blocks
}

fn running_panel(blocks: Vec<OutputBlock>, output: Vec<String>) -> Panel {
    let mut panel = board();
    let mut hub = Hub::open(&panel.snapshot, Some("s1"));
    hub.output_id = Some("s1".to_string());
    hub.blocks = blocks;
    hub.output = output;
    hub.screen = HubScreen::Detail;
    panel.hub = Some(hub);
    // The first session is running, which the fast tick requires.
    panel
}

/// The screen rows of the drawn frame, with each cell's foreground.
fn painted(panel: &Panel, width: u16, height: u16) -> (Vec<String>, Screen) {
    pin_locale();
    let palette = Palette::default();
    let mut screen = Screen::new(width, height);
    draw_with(panel, &palette, &mut screen, true);
    (rows(&screen), screen)
}

/// The screen row index of the first line containing `needle`.
fn row_of(rows: &[String], needle: &str) -> Option<u16> {
    rows.iter()
        .position(|row| row.contains(needle))
        .map(|y| y as u16)
}

#[test]
fn the_mixed_transcript_renders_with_tones() {
    // 100 columns is the narrowest split the hub draws, and the height is
    // tall enough for the whole transcript so one frame shows every layer.
    let panel = running_panel(mixed_blocks(), Vec::new());
    let (text_rows, screen) = painted(&panel, 100, 44);
    let text = text_rows.join("\n");
    let palette = Palette::default();

    // Thinking folds to one named line that counts what it hides. It used
    // to keep the last six source lines, which for a paragraph with no
    // newlines meant keeping all of it.
    assert!(
        text.contains(&aish_i18n::t("shell.board.output_thinking")),
        "the folded reasoning label: {text}"
    );
    assert!(
        !text.contains("considered option 0 and rejected it"),
        "the reasoning itself is folded: {text}"
    );

    // The card head is the PTY card's: `╭─ ❯ bash (command)`.
    assert!(text.contains("╭─ ❯ bash"), "{text}");
    assert!(
        text.contains("rotate --dry-run"),
        "the head carries the command in parentheses: {text}"
    );
    let tool_y = row_of(&text_rows, "❯ bash").expect("the tool row");
    let tool_x = text_rows[tool_y as usize].find("❯ bash").unwrap() as u16;
    assert_eq!(
        screen.cell(tool_x, tool_y).unwrap().fg,
        Some(palette.accent),
        "a tool call is Accent"
    );
    // The card closes with the completion row, in Ok for a call that
    // succeeded — the accent is for a call starting, not finishing.
    let end_y = row_of(&text_rows, "╰─ ✔ bash").expect("the completion row");
    let end_x = text_rows[end_y as usize].find("✔").unwrap() as u16;
    assert_eq!(
        screen.cell(end_x, end_y).unwrap().fg,
        Some(palette.ok),
        "a completed card's close is Ok"
    );

    let result_y = row_of(&text_rows, "line1").expect("a result row");
    let result_x = text_rows[result_y as usize].find("line1").unwrap() as u16;
    assert_eq!(
        screen.cell(result_x, result_y).unwrap().fg,
        Some(palette.ok),
        "a successful result is Ok"
    );
    assert!(text.contains("line2"), "the result head: {text}");
    assert!(!text.contains("line3"), "only two result lines: {text}");
    // The fold line is the PTY card's: rail, count, rule, then the key.
    assert!(
        text.contains("───") && text.contains(&aish_i18n::t("shell.board.output_hidden_lines")),
        "the hidden-line marker: {text}"
    );
    // The result rows hang off the mid rail, not flush with the gutter.
    assert!(
        text_rows[result_y as usize]
            .trim_start()
            .starts_with("│   "),
        "a result hangs off the rail: {:?}",
        text_rows[result_y as usize]
    );

    // The markdown prose and the status line are on the same frame: the
    // heading is bold, the table is drawn, each in its own tone.
    assert!(text.contains("Plan"), "the heading: {text}");
    assert!(text.contains('┌'), "the table border: {text}");
    assert!(text.contains("backup"), "the table body: {text}");
    let heading_y = row_of(&text_rows, "Plan").expect("the heading row");
    let heading_x = text_rows[heading_y as usize].find("Plan").unwrap() as u16;
    let cell = screen.cell(heading_x, heading_y).unwrap();
    assert_eq!(cell.fg, Some(palette.cyan), "a heading is Cyan");
    assert!(cell.bold, "a heading is bold");

    // The status line is dim.
    let status_y = row_of(&text_rows, "[worker] dispatch").expect("the status row");
    let status_x = text_rows[status_y as usize].find('[').unwrap() as u16;
    assert_eq!(
        screen.cell(status_x, status_y).unwrap().fg,
        Some(palette.dim),
        "a status line is Dim"
    );

    // A failed result is red.
    let mut failed = mixed_blocks();
    for block in &mut failed {
        if block.kind == BlockKind::ToolResult {
            block.ok = Some(false);
        }
    }
    let panel = running_panel(failed, Vec::new());
    let (failed_rows, failed_screen) = painted(&panel, 100, 44);
    let failed_y = row_of(&failed_rows, "line1").expect("a failed result row");
    let failed_x = failed_rows[failed_y as usize].find("line1").unwrap() as u16;
    assert_eq!(
        failed_screen.cell(failed_x, failed_y).unwrap().fg,
        Some(palette.error),
        "a failed result is Error"
    );
    // A failed card closes in Error with the failure icon.
    let failed_end_y = row_of(&failed_rows, "╰─ ✘ bash").expect("the failed close");
    let failed_end_x = failed_rows[failed_end_y as usize].find("✘").unwrap() as u16;
    assert_eq!(
        failed_screen.cell(failed_end_x, failed_end_y).unwrap().fg,
        Some(palette.error),
        "a failed card's close is Error"
    );
}

/// A roster row with nothing but an identity and a task.
fn session(id: &str, backend: &str, task: &str) -> SessionRow {
    SessionRow {
        id: id.to_string(),
        backend: backend.to_string(),
        task: task.to_string(),
        state: SessionState::Idle,
        ctx_percent: 0.0,
        tools: Vec::new(),
        tool: String::new(),
        idle: String::new(),
    }
}

/// Every roster row's task starts at the same column.
///
/// Ids and backends vary in length, so a task that starts wherever the
/// previous field ended leaves no column to scan down: the roster has to be
/// read one row at a time instead of by task.
/// The dialog composer is drawn, on its own row, with the agent it addresses.
///
/// The hub owns the whole screen and `draw_with` returns after painting it,
/// so the console's input row never runs — a composer with nowhere to appear
/// is a person typing into nothing.
#[test]
fn the_dialog_composer_is_drawn_on_its_own_row() {
    let mut panel = board();
    panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s2")));
    panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Dialog;
    panel.open_converse("s2");
    for ch in "go on".chars() {
        panel.insert_char(ch);
    }
    let rows = render(&panel, 120, 30);
    let composer = rows
        .iter()
        .find(|row| row.contains("❯ s2"))
        .expect("the composer names the agent it addresses");
    assert!(
        composer.contains("go on"),
        "the words are there: {composer}"
    );
    // Its own row: the frame's bottom border is above it, not under it.
    let border = rows
        .iter()
        .rposition(|row| row.starts_with('└'))
        .expect("a bottom border");
    let at = rows.iter().position(|row| row.contains("❯ s2")).unwrap();
    assert!(at > border, "the composer sits below the frame: {rows:?}");
}

/// While composing, the hint row names the composer, not the scroll keys.
///
/// The hub hint says `j/k scroll`, and in the composer those keys are
/// characters. A hint that names keys which no longer work is worse than no
/// hint.
#[test]
fn the_hint_row_describes_the_composer_not_the_scroll_keys() {
    let mut panel = board();
    panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s2")));
    panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Dialog;
    panel.open_converse("s2");
    let rows = render(&panel, 120, 30);
    let hint = rows.last().expect("a hint row");
    assert!(
        hint.contains(&aish_i18n::t("shell.board.hub_hint_composing")),
        "the hint names the composer: {hint}"
    );
    assert!(
        !hint.contains("j/k scroll"),
        "the scroll keys are characters now: {hint}"
    );
}

/// A dialog with no composer keeps the hub's own hint and layout.
#[test]
fn a_dialog_without_a_composer_keeps_the_scroll_hint() {
    let mut panel = board();
    panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s2")));
    panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Dialog;
    let rows = render(&panel, 120, 30);
    let hint = rows.last().expect("a hint row");
    assert!(hint.contains("j/k"), "the scroll keys still work: {hint}");
    assert!(
        !rows.iter().any(|row| row.contains("❯ s2")),
        "no composer row when none is open"
    );
}

#[test]
fn the_roster_aligns_its_task_column() {
    let mut panel = board();
    let mut snapshot = panel.snapshot.clone();
    snapshot.sessions = vec![
        session("s1", "aish", "① backup"),
        // A longer id and a longer backend: the task must not move.
        session("s12", "omp", "② rotate"),
        // No backend at all: the task must still line up.
        session("s3", "", "③ verify"),
    ];
    panel.apply_snapshot(snapshot);
    panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s1")));
    let rows = render(&panel, 120, 30);
    let tasks = ["① backup", "② rotate", "③ verify"];
    let columns: Vec<usize> = tasks
        .iter()
        .map(|task| {
            let row = rows
                .iter()
                .find(|row| row.contains(task))
                .unwrap_or_else(|| panic!("a roster row for {task:?}"));
            // Cell index, not byte index: the tasks are CJK, so a byte
            // offset would say nothing about where the text starts on screen.
            let byte = row.find(task).expect("the task is in the row");
            row[..byte]
                .chars()
                .map(|ch| if ch as u32 > 0x2e80 { 2 } else { 1 })
                .sum()
        })
        .collect();
    assert!(
        columns.windows(2).all(|pair| pair[0] == pair[1]),
        "every task starts at the same column: {columns:?}"
    );
}

#[test]
fn every_layer_of_the_mixed_inspector_is_laid_out() {
    // The structural companion to the golden above: the row kinds in order,
    // so a change in the block→row mapping is caught even if the painted
    // text happens to still match.
    let panel = running_panel(mixed_blocks(), Vec::new());
    let hub = panel.hub.as_ref().unwrap();
    let row = hub.selected(&panel.snapshot).unwrap();
    let width = crate::hub::inspector_text_width(100);
    let inspector = crate::hub::inspector(Some(row), &hub.blocks, &[], width, &hub.expanded, None);
    let laid = crate::hub::lay_out(&inspector, width);
    let kinds: Vec<RowKind> = laid.iter().map(|row| row.kind).collect();
    // The reasoning region folds to one Dim label; no Thinking rows are
    // painted unless it is unfolded.
    assert!(
        !kinds.contains(&RowKind::Thinking),
        "a folded reasoning region paints no prose: {kinds:?}"
    );
    assert!(kinds.contains(&RowKind::Tool));
    assert!(kinds.contains(&RowKind::ToolResult { ok: Some(true) }));
    assert!(kinds.contains(&RowKind::Code) || kinds.contains(&RowKind::Heading));
}

#[test]
fn a_code_block_is_coral_and_hard_cut_not_reflowed() {
    // A 60-cell code line in a narrow inspector must be truncated, not
    // wrapped onto a second row where it would read as different source.
    let long = "fn main() { println!(\"this line is far longer than the column\"); }";
    let code = format!("```\n{long}\n```");
    let panel = running_panel(vec![block(BlockKind::Text, &code)], Vec::new());
    let hub = panel.hub.as_ref().unwrap();
    let row = hub.selected(&panel.snapshot).unwrap();
    let width = crate::hub::inspector_text_width(100);
    let inspector = crate::hub::inspector(Some(row), &hub.blocks, &[], width, &hub.expanded, None);
    let laid = crate::hub::lay_out(&inspector, width);
    let code_rows: Vec<&crate::hub::LaidRow> = laid
        .iter()
        .filter(|row| row.kind == RowKind::Code)
        .collect();
    assert_eq!(
        code_rows.len(),
        1,
        "a code line stays one row: {code_rows:?}"
    );
    assert!(
        visible_width(&code_rows[0].text()) <= width,
        "the code row must fit the column"
    );
    assert!(
        !code_rows[0].text().ends_with(" }"),
        "the code row was cut, not completed: {:?}",
        code_rows[0].text()
    );
}

#[test]
fn an_empty_block_list_falls_back_to_the_dim_line_ring() {
    // A pre-block worker has only the line ring. The inspector must render
    // it exactly as it did before blocks existed: every line Dim, indent 2.
    let output = vec![
        "read src/parse.rs".to_string(),
        "grep pattern foo -> 3 matches".to_string(),
    ];
    let panel = running_panel(Vec::new(), output.clone());
    let hub = panel.hub.as_ref().unwrap();
    let row = hub.selected(&panel.snapshot).unwrap();
    let width = crate::hub::inspector_text_width(120);
    let inspector = crate::hub::inspector(Some(row), &[], &output, width, &hub.expanded, None);

    // A block-driven inspector would have Kind Tool/Thinking/Code rows; the
    // fallback has none.
    assert!(
        inspector.iter().all(|row| !matches!(
            row.kind,
            RowKind::Tool | RowKind::Thinking | RowKind::ToolResult { .. } | RowKind::Code
        )),
        "the fallback must not invent block kinds"
    );
    let output_rows: Vec<&crate::hub::InspectorRow> = inspector
        .iter()
        .filter(|row| {
            row.text().contains("read src/parse.rs") || row.text().contains("grep pattern foo")
        })
        .collect();
    assert_eq!(output_rows.len(), 2, "both lines survive");
    for row in output_rows {
        assert_eq!(row.kind, RowKind::Dim, "the fallback is Dim");
        assert_eq!(row.indent, 2);
    }

    // And the painted frame shows the same text, dim.
    let (text_rows, screen) = painted(&panel, 120, 30);
    let text = text_rows.join("\n");
    assert!(text.contains("grep pattern foo"), "{text}");
    let y = row_of(&text_rows, "grep pattern foo").expect("the fallback row");
    let x = text_rows[y as usize].find("grep").unwrap() as u16;
    assert_eq!(
        screen.cell(x, y).unwrap().fg,
        Some(Palette::default().dim),
        "the fallback line is Dim"
    );
}

/// The fallback is byte-identical to the pre-S4 rendering: the same rows,
/// the same kinds, the same indents, and — the part a per-span painter can
/// silently break — the same cells on screen, cut at the same column.
#[test]
fn the_fallback_line_ring_matches_the_old_rendering() {
    // A line past the column, so the fallback's truncation is exercised.
    let long = "read src/parse.rs then grep the pattern across every module in the tree";
    let output = vec!["alpha".to_string(), long.to_string(), "beta".to_string()];
    let panel = running_panel(Vec::new(), output.clone());
    let row = board().snapshot.sessions[0].clone();
    let width = 40;
    // The OUTPUT heading is translated, and `painted` pins the locale on
    // its first call. Build the rows through the same pin, or the heading
    // this test searches for is worded in the runner's locale while the
    // frame it compares against is Chinese.
    pin_locale();
    let rows = crate::hub::inspector(Some(&row), &[], &output, width, &[], None);

    let alpha = rows
        .iter()
        .find(|row| row.text() == "alpha")
        .expect("the first line");
    assert_eq!(alpha.kind, RowKind::Dim);
    assert_eq!(alpha.indent, 2);
    assert_eq!(alpha.spans.len(), 1, "one plain span, no styling");
    assert_eq!(alpha.spans[0].style, aish_md_render::MdStyle::Plain);

    // Rebuild the old rendering from the laid-out rows: every output line
    // is one Dim row at indent 2, cut at the same column. The painted cells
    // must match it, tone included.
    let laid = crate::hub::lay_out(&rows, crate::hub::inspector_text_width(100));
    let palette = Palette::default();
    let (painted_rows, screen) = painted(&panel, 100, 44);
    // The OUTPUT region runs from its heading to the next one.
    let start = laid
        .iter()
        .position(|row| {
            row.kind == RowKind::Heading && row.text() == aish_i18n::t("shell.board.sec_output")
        })
        .expect("the output heading")
        + 1;
    let end = laid[start..]
        .iter()
        .position(|row| row.kind == RowKind::Heading)
        .map(|offset| start + offset)
        .unwrap_or(laid.len());
    let expected: Vec<&crate::hub::LaidRow> = laid[start..end]
        .iter()
        .filter(|laid_row| laid_row.kind == RowKind::Dim && !laid_row.text().is_empty())
        .collect();
    // Line one, the long line (now wrapped), and line two.
    assert!(expected.len() >= 3, "every output line has rows");
    for laid_row in expected {
        let head: String = laid_row.text().chars().take(12).collect();
        let y = row_of(&painted_rows, &head).unwrap_or_else(|| panic!("row not painted: {head:?}"));
        let x0 = 2 + laid_row.x;
        for x in x0..(x0 + visible_width(&laid_row.text())) {
            assert_eq!(
                screen.cell(x, y).map(|c| c.fg),
                Some(Some(palette.dim)),
                "a fallback cell lost its Dim tone at {x},{y}"
            );
        }
    }
}
/// A finished ticket the AGENDA list left out must be counted somewhere.
///
/// Observed live: a board with four finished sessions showed two AGENDA
/// rows and no explanation, which reads as two rows going missing.
#[test]
fn the_agenda_rule_names_hidden_finished_rows() {
    let snapshot = Snapshot {
        agenda: vec![AgendaItem {
            id: "tk-1".to_string(),
            n: "①".to_string(),
            title: "keep me".to_string(),
            session: String::new(),
            state: AgendaState::Done,
            dep: String::new(),
            dep_met: false,
            progress: None,
            priority: 0,
        }],
        agenda_hidden: 2,
        ..Snapshot::default()
    };
    let mut panel = Panel::default();
    panel.apply_snapshot(snapshot);
    let (rows, _) = painted(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(
        text.contains("+2"),
        "the hidden count must be visible: {text}"
    );
}

#[test]
fn a_complete_agenda_has_no_count_tail() {
    let snapshot = Snapshot {
        agenda: vec![AgendaItem {
            id: "tk-1".to_string(),
            n: "①".to_string(),
            title: "only row".to_string(),
            session: String::new(),
            state: AgendaState::Run,
            dep: String::new(),
            dep_met: false,
            progress: None,
            priority: 0,
        }],
        agenda_hidden: 0,
        ..Snapshot::default()
    };
    let mut panel = Panel::default();
    panel.apply_snapshot(snapshot);
    let (rows, _) = painted(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(
        !text.contains("+0"),
        "no noise when nothing is hidden: {text}"
    );
}
fn pending_card_of(kind: CardKind) -> DecisionCard {
    DecisionCard {
        id: "d-1".to_string(),
        kind,
        ticket: "s1".to_string(),
        risk: "MED".to_string(),
        what: "ls".to_string(),
        why: String::new(),
        at: "14:05".to_string(),
        state: CardState::Pending,
        proactive_signal: None,
    }
}

#[test]
fn a_watch_proposal_does_not_read_as_an_approval() {
    let snapshot = Snapshot {
        timeline: vec![TimelineItem::Card(pending_card_of(CardKind::ProposedWatch))],
        ..Snapshot::default()
    };
    let mut panel = Panel::default();
    panel.apply_snapshot(snapshot);
    let (rows, _) = painted(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(
        text.contains("要不要启用监控"),
        "the tail must name the watch question: {text}"
    );
    assert!(
        !text.contains("有待你审批"),
        "a watch proposal is not an approval: {text}"
    );
}

#[test]
fn a_dangerous_tool_card_still_reads_as_an_approval() {
    let snapshot = Snapshot {
        timeline: vec![TimelineItem::Card(pending_card_of(CardKind::DangerousTool))],
        ..Snapshot::default()
    };
    let mut panel = Panel::default();
    panel.apply_snapshot(snapshot);
    let (rows, _) = painted(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(
        text.contains("有待你审批"),
        "a risky tool still needs approval: {text}"
    );
}

fn proactive_row(id: &str) -> crate::state::ProactiveDecision {
    crate::state::ProactiveDecision {
        signal_id: id.to_string(),
        category: "watch".to_string(),
        verdict: "act".to_string(),
        silent: false,
        depth: "notify".to_string(),
        outcome: "notice: n-1".to_string(),
        suppressed_by: String::new(),
        why: format!("decision {}", id.trim_start_matches("sig-")),
        created_at: "04-05 10:00".to_string(),
    }
}

fn proactive_panel(ids: &[&str]) -> Panel {
    let mut panel = board();
    panel.snapshot.proactive = crate::state::ProactiveView {
        mode: "active".to_string(),
        categories_enabled: vec!["watch".to_string(), "timer".to_string()],
        muted_categories: vec!["timer".to_string()],
        pending_slow: 2,
        pending_digest: 1,
        followups: 3,
        recent_log: ids.iter().map(|id| proactive_row(id)).collect(),
    };
    panel.open_proactive();
    panel
}

#[test]
fn the_proactive_panel_shows_user_facing_status_and_decisions() {
    let panel = proactive_panel(&["sig-1"]);
    let rows = render(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(
        rows[0].contains("主动助手 开启"),
        "the title bar surfaces the proactive mode: {text}"
    );
    for expected in [
        "状态: 自动判断已开启",
        "关注中: 监控项, 定时任务",
        "已暂停提醒: 定时任务",
        "后台处理: 判断 2 · 合并 1 · 复查 3",
        "监控项",
        "已提醒",
        "04-05 10:00",
        "decision 1",
    ] {
        assert!(text.contains(expected), "missing {expected:?}: {text}");
    }
    for forbidden in ["sig-1", "act/notify", "已记录", "cooldown", "每小时 1/4"] {
        assert!(
            !text.contains(forbidden),
            "technical text {forbidden:?} must stay out of the primary view: {text}"
        );
    }
    assert!(
        text.contains('❯'),
        "the selected decision is marked: {text}"
    );
    assert!(
        text.contains(&aish_i18n::t("shell.board.proactive_hint")),
        "the feedback key hint is visible: {text}"
    );
}

#[test]
fn the_proactive_panel_bounds_recent_decisions_and_shows_the_note() {
    let ids: Vec<String> = (0..15).map(|n| format!("sig-{n}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut panel = proactive_panel(&refs);
    panel.say("已记录：有用");
    let rows = render(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(
        text.contains("decision 14"),
        "the newest decision is shown: {text}"
    );
    assert!(
        !text.contains("decision 4"),
        "decisions older than the bound are not drawn: {text}"
    );
    assert!(
        text.contains("已记录：有用"),
        "the feedback note is shown in the panel: {text}"
    );
}

#[test]
fn the_hint_row_names_the_proactive_chord_with_its_label() {
    let _ = render(&board(), 140, 40);
    let chord = aish_i18n::t("shell.board.proactive_chord");
    for focus in [Focus::Input, Focus::Chat, Focus::Side] {
        let mut panel = board();
        panel.focus = focus;
        let rows = render(&panel, 140, 40);
        let hints = rows.last().expect("a hint row");
        assert!(hints.contains(&chord), "{focus:?} hint: {hints:?}");
        assert!(!hints.contains("^P"), "bare caret shorthand: {hints:?}");
    }
    // The default input hint is short enough to keep the chord even at
    // the 80-column floor.
    let rows = render(&board(), 80, 24);
    assert!(
        rows.last().expect("a hint row").contains(&chord),
        "80-column input hint: {rows:?}"
    );
}

#[test]
fn the_hint_row_fits_around_the_chords_in_every_locale() {
    // Pin the thread-local locale before switching it per iteration.
    let _ = render(&board(), 140, 40);
    for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
        aish_i18n::set_locale(locale);
        let chord = aish_i18n::t("shell.board.proactive_chord");
        let hub = aish_i18n::t("shell.board.hub_chord");
        let exit = aish_i18n::t("shell.board.exit_hint");
        for width in [100u16, 120u16] {
            for focus in [Focus::Input, Focus::Chat, Focus::Side] {
                let mut panel = board();
                panel.focus = focus;
                let full = crate::text::hint(focus);
                let narrow = crate::text::hint_narrow(focus);
                let rows = render(&panel, width, 30);
                let hints = rows.last().expect("a hint row");
                assert!(
                    hints.contains(&chord),
                    "{locale} {width} {focus:?}: {hints:?}"
                );
                assert!(
                    hints.contains(&hub),
                    "{locale} {width} {focus:?}: {hints:?}"
                );
                assert!(
                    hints.contains(&exit),
                    "{locale} {width} {focus:?}: {hints:?}"
                );
                assert!(
                    hints.contains(&full) || hints.contains(&narrow),
                    "{locale} {width} {focus:?} hint clipped: {hints:?}"
                );
            }
        }
    }
    aish_i18n::set_locale("zh-CN");
}

#[test]
fn the_help_overlay_explains_the_proactive_chord() {
    let mut panel = board();
    panel.help = true;
    for (width, height) in [(140u16, 40u16), (80, 24)] {
        let rows = render(&panel, width, height);
        let text = rows.join("\n");
        assert!(text.contains("Ctrl+P"), "{width}x{height}: {text}");
        assert!(text.contains("主动助手"), "{width}x{height}: {text}");
        assert!(!text.contains("^P 打开"), "bare caret shorthand: {text}");
        assert!(
                rows.iter()
                    .take(rows.len().saturating_sub(1))
                    .any(|row| row.contains("Ctrl+P") && row.contains("主动助手")),
                "the help overlay itself must show Ctrl+P without scrolling at {width}x{height}: {text}"
            );
    }
    let rows = render(&panel, 140, 40);
    assert!(rows
        .join("\n")
        .contains(&aish_i18n::t("shell.board.proactive_help")));
}

#[test]
fn an_empty_board_offers_a_start_guide() {
    let panel = Panel::default();
    let rows = render(&panel, 140, 40);
    let text = rows.join("\n");
    for key in [
        "shell.board.empty_chat_title",
        "shell.board.empty_chat_hint",
        "shell.board.empty_chat_proactive",
        "shell.board.empty_chat_keys",
        "shell.board.empty_auto",
        "shell.board.empty_agenda",
        "shell.board.empty_sessions",
        "shell.board.empty_watch",
    ] {
        assert!(text.contains(&aish_i18n::t(key)), "missing {key}: {text}");
    }
    assert!(text.contains("Ctrl+P"), "the guide names Ctrl+P: {text}");
}

/// The WATCH empty hint must be drawn on the 80×24 floor too: its rule
/// occupied the bottom row and left no content row, so the hint could
/// never satisfy the old `rule + 1 < y1 - 1` check.
#[test]
fn an_empty_watch_hint_is_drawn_at_80x24() {
    let panel = Panel::default();
    let rows = render(&panel, 80, 24);
    let text = rows.join("\n");
    assert!(
        text.contains(&aish_i18n::t("shell.board.empty_watch")),
        "the empty WATCH hint must be painted: {text}"
    );
    assert!(
        !text.contains("empty_watch"),
        "the raw dotted key leaked onto the board: {text}"
    );
}

#[test]
fn the_proactive_panel_explains_its_empty_state() {
    let mut panel = Panel::default();
    panel.snapshot.proactive.mode = "active".to_string();
    panel.open_proactive();
    let rows = render(&panel, 140, 40);
    let text = rows.join("\n");
    assert!(
        text.contains(&aish_i18n::t("shell.board.proactive_intro")),
        "{text}"
    );
    assert!(
        text.contains(&aish_i18n::t("shell.board.proactive_no_decisions")),
        "{text}"
    );
    assert!(
        text.contains(&aish_i18n::t("shell.board.proactive_empty_hint")),
        "{text}"
    );
}

#[test]
fn the_proactive_panel_works_at_80x24() {
    let panel = proactive_panel(&["sig-1"]);
    let rows = render(&panel, 80, 24);
    let text = rows.join("\n");
    assert!(
        !text.contains(TOO_SMALL),
        "80x24 is supported, not a fallback: {text}"
    );
    assert!(
        text.contains(&aish_i18n::t("shell.board.proactive_title")),
        "the panel title is visible: {text}"
    );
    assert!(text.contains("监控项"), "the category is visible: {text}");
    assert!(
        text.contains("decision 1"),
        "the why line is visible: {text}"
    );
    assert!(
        !text.contains("sig-1"),
        "raw signal ids stay out of the primary view: {text}"
    );
    assert!(
        text.contains('❯'),
        "the selection marker is visible: {text}"
    );
    assert!(
        text.contains("有用") && text.contains("Esc"),
        "the friendly feedback key hint stays visible: {text}"
    );
}
