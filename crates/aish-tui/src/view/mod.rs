//! The console's layout: a pure function from [`Panel`] + size to [`Screen`].
//!
//! No clock, no I/O, no state mutation. That is what makes the golden tests
//! assert cell rows without a terminal, and what lets the motion layer
//! (`motion.rs`) re-derive the same geometry without a second copy of the
//! layout rules.
//!
//! Structure (the board layout):
//!
//! ```text
//!  ◆ aish supervisor  ⣾ planning   sessions 3/4  ▲2 needs you  auto 12  ctx ▕██▁▁▁▁▁▏18%   aish›exec  14:05
//! ┌ CHAT 2 ───────────────────────────────┐┌ AUTO 12 ──────────────────────────────┐
//! │ you   …                               ││ ✓ s2 read  ~/.kube/config  LOW  14:05 │
//! │ sup  ▌◆ s2 HIGH kubectl delete …      │├ AGENDA ───────────────────────────────┤
//! │      ▌为什么：轮换需先删旧 secret     ││ ✓ ① 备份 staging secret  s2   done     │
//! │      ▌y 批准 n 拒绝 ⏎ 详情             │├ SESSIONS 3/4 ─────────────────────────┤
//! │                                       ││ s1 aish ④ changelog    ▕██▁▁▏ 41%     │
//! │                                       │├ WATCH 5 ──────────────────────────────┤
//! │                                       ││ ● disk /  71%  ▁▂▃▄▅▆▇█  ok  13:59    │
//! └───────────────────────────────────────┘└───────────────────────────────────────┘
//!  ❯ draft_
//!  ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                [INPUT]   Ctrl+C 退出
//!
//! The bottom row is the only text this module does not own: it comes from
//! `crate::text`, which reads `shell.board.hint_*` from the active locale, so a
//! translated panel never renders a dotted key and every translation is held to
//! the same width budget at the 100-column floor (`text::tests`).
//! ```

/// Below this width the layout only prints the fallback message.
pub const MIN_WIDTH: u16 = 80;
/// Below this height the layout only prints the fallback message.
pub const MIN_HEIGHT: u16 = 24;

/// The fallback line, shown when the terminal is below [`MIN_WIDTH`] ×
/// [`MIN_HEIGHT`].
pub const TOO_SMALL: &str = "aish supervisor needs 80×24";

/// CHAT's share of the body width, in percent.
const CHAT_SHARE: u16 = 55;
/// Narrowest SIDE column the split gives up room for (80-column floor).
const SIDE_MIN_WIDTH: u16 = 38;
/// Below this width the SIDE column uses its compact row geometry.
const COMPACT_SIDE_MAX_WIDTH: u16 = 45;
/// Task column width in a compact SIDE column.
const COMPACT_TASK_WIDTH: u16 = 4;
/// Reserve for the context meter in a compact SIDE column. The meter itself is
/// always ten cells; the roomy layout keeps two extra trailing cells, but the
/// narrow one gives them to the session state.
const COMPACT_METER_WIDTH: u16 = 10;
/// Backend column cap in a compact SIDE column, so a long worker name cannot
/// squeeze the session state label below its readable width.
const COMPACT_BACKEND_WIDTH: u16 = 4;
/// Below this width the key-hint row switches to the compact translations.
const FULL_HINT_WIDTH: u16 = 100;

/// Below this width the WATCH rows drop their trend line (§2, 100–119 columns).
const TREND_MIN_WIDTH: u16 = 120;

/// Background of a live approval card (§4).
pub const SURFACE: (u8, u8, u8) = (0x1c, 0x22, 0x2e);
/// Background of the selected approval card, and of a watch row out of range.
pub const SURFACE_WARN: (u8, u8, u8) = (0x2e, 0x26, 0x16);

/// Sparkline ramp, lowest first.
pub(crate) const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// CHAT speaker column, offset from the pane's left border.
pub(crate) const SPEAKER_X: u16 = 2;
/// CHAT message text column, offset from the pane's left border.
pub(crate) const MESSAGE_X: u16 = 8;
/// The `▌` column of a card, offset from the pane's left border.
pub(crate) const CARD_BAR_X: u16 = 7;
/// CHAT card text column, offset from the pane's left border.
pub(crate) const CARD_TEXT_X: u16 = 8;
/// Width of the `HH:MM` column at the right edge of a CHAT message row.
const AT_WIDTH: u16 = 5;

/// Minimum rows one right-hand section gets, header included.
const MIN_SECTION: u16 = 3;

/// Task column width in the SESSIONS rows.
const TASK_WIDTH: u16 = 12;
/// Right-hand columns the SESSIONS meter takes.
const METER_WIDTH: u16 = 12;

mod geometry;
mod overlay;
mod paint;
#[cfg(test)]
mod tests;

pub use geometry::{clock_at_secs, side_items, ChatAnchor};
pub use paint::draw;

pub(crate) use geometry::*;
pub(crate) use paint::*;
