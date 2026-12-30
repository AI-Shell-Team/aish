//! The console's state machine: everything a frame paints, plus the selection,
//! scroll and overlay state the layout reads.
//!
//! Split from the layout (`view.rs`): the state owns *what is on screen*, the
//! layout owns *where*. The state never touches a `Screen` and the layout never
//! mutates the state; the frame loop is the only thing that connects them
//! (the board layout).
//!
//! Selection is anchored on ids, never row indexes: every snapshot can reorder
//! the side stack and drop cards out of the timeline, so an index would make a
//! cursor drift onto an unrelated row. Two anchors exist — `card_sel` inside
//! CHAT (only ever a pending card, §2.2) and `side_sel` inside SIDE (§3).

mod agenda;
mod panel;
mod proactive;
mod schedule;
mod sessions;
mod snapshot;
mod timeline;

pub use self::agenda::{AgendaItem, AgendaState};
pub use self::panel::Panel;
pub use self::proactive::{
    ProactiveDecision, ProactiveFeedbackKind, ProactivePanel, ProactiveView, PROACTIVE_RECENT_LIMIT,
};
pub use self::schedule::{AutoHeading, AutoRow, ScheduleKind, ScheduleRow};
pub use self::sessions::{
    Header, Phase, SessionResult, SessionRow, SessionState, ToolCallRow, WatchRow,
};
pub use self::snapshot::{Detail, DetailLine, Focus, Section, SideItem, Snapshot};
pub use self::timeline::{CardKind, CardState, DecisionCard, TimelineItem, Who};

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
