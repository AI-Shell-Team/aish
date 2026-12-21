//! `aish-tui` — the fullscreen supervisor console.
//!
//! One alternate-screen view: CHAT on the left, the AUTO /
//! AGENDA / SESSIONS / WATCH stack on the right, an input row and a key-hint row
//! at the bottom. There are no tabs — the console is the supervisor's whole
//! surface.
//!
//! Entry points:
//!
//! * [`screen::Screen`] — the cell grid and its per-cell diff;
//! * [`view::draw`] — the layout, a pure function of panel state and size;
//! * [`state::Panel`] — the state machine between the shell and the layout;
//! * [`hub`] — the Agent Hub overlay: a roster of every agent plus its
//!   inspector and a full-screen detail screen;
//! * [`motion`] — the eleven effects, pure functions of `now` over painted
//!   cells;
//! * [`render::prepare_line`] / [`render::visible_width`] — the shared text
//!   normalization (ANSI-aware width, TAB expansion, CJK handling).
//!
//! Keeping the layout pure (data in, cells out) is what makes the console
//! testable without a terminal, and what lets the same [`Snapshot`] be fed from
//! a live supervisor or a fixture.

pub mod app;
pub mod hub;
pub mod motion;
pub mod quiet;
pub mod render;
pub mod screen;
pub mod state;
pub mod text;
pub mod view;

pub use app::{run, run_proactive, AppHooks, Key, PanelEvent};
pub use hub::{Hub, HubScreen};
pub use motion::Motion;
pub use quiet::{Quiet, RawWriter};
pub use render::{prepare_line, prepare_lines, strip_escapes, visible_width, TAB_WIDTH};
pub use screen::{Cell, CellStyle, Diff, Screen};
pub use state::{
    AgendaItem, AgendaState, AutoHeading, AutoRow, CardKind, CardState, DecisionCard, Detail,
    DetailLine, Focus, Header, Panel, Phase, ProactiveDecision, ProactiveFeedbackKind,
    ProactiveView, ScheduleKind, ScheduleRow, Section, SessionResult, SessionRow, SessionState,
    SideItem, Snapshot, TimelineItem, ToolCallRow, WatchRow, Who, PROACTIVE_RECENT_LIMIT,
};
pub use view::{draw, MIN_HEIGHT, MIN_WIDTH};
