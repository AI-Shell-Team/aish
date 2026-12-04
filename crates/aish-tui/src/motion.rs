//! The motion layer: everything that moves, kept out of the layout.
//!
//! [`crate::view::draw`] paints the still frame; this module repaints only the
//! cells the eleven effects of `docs/tui-board.md` §5 touch. The split is the
//! point:
//!
//! * the layout stays a pure function of its inputs, so the golden tests assert
//!   it cell by cell with no terminal and no clock;
//! * each effect is a pure function of `now`, so a test asks for the frame at
//!   1.2 s and gets the same colours every time.
//!
//! Nothing here reads the clock or the supervisor: the caller passes the time
//! in, and the effects only *change* cells the layout already painted — a
//! glyph, a foreground, a background. Layout never moves.
//!
//! # Ages
//!
//! Several effects need "how long ago did this arrive", and the snapshot only
//! carries `HH:MM` strings for humans. [`Motion`] therefore remembers the first
//! `now` at which it saw each id and derives the age from that. That is also
//! what makes the effects stop: an arrival glow decays and then stays off, and
//! once nothing is active [`Motion::next_frame`] returns `None`.
//!
//! # Switching off
//!
//! `AISH_TUI_MOTION=0`, `NO_COLOR`, and `cfg!(test)` all disable it. When it is
//! off [`Motion::decorate`] touches nothing and [`Motion::next_frame`] returns
//! `None`, so the loop falls back to its [`IDLE_POLL`].

use std::collections::HashMap;
use std::time::Duration;

use crate::render::{visible_width, Palette, Tone};
use crate::screen::{CellStyle, Screen};
use crate::state::{AgendaState, AutoRow, Focus, Panel, SessionState, Snapshot};
use crate::view::{self, Layout, SURFACE, SURFACE_WARN};

/// Braille spinner frames, 80 ms each: one turn per 640 ms.
const BIG: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
/// Thin spinner frames, 100 ms each, for one tool call.
const SMALL: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Supervisor spinner step.
const FRAME_SPIN: u64 = 80;
/// Tool spinner step.
const FRAME_TOOL: u64 = 100;
/// A fresh tool call slides in over three frames of 40 ms.
const FRAME_SLIDE: u64 = 40;
/// A verdict glyph settles from accent to its tone over this window.
const SETTLE: u64 = 300;
/// Handoff arrow scan.
const HANDOFF_SCAN: u64 = 800;
/// A newly placed row glows for this long.
const ROW_GLOW: u64 = 2_400;
/// A short arrival glow.
const GLOW: u64 = 600;
/// Two-tone breathing period for anything that waits on the person.
const BREATH_PERIOD_MS: f64 = 1_600.0;
/// Slower breath for a context meter near its limit.
const CTX_BREATH_MS: f64 = 2_400.0;
/// New approval card: its rows light in sequence, this far apart.
const CARD_STAGGER: u64 = 60;
/// A watch sample's newest cell stays bright this long.
const SAMPLE_GLOW: u64 = 400;
/// Typewriter rate for a new CHAT message.
const TYPE_CPS: u64 = 60;
/// A new CHAT message types for at most this long.
const TYPE_MAX: u64 = 800;
/// Handoff: the old session's meter clears over this window.
const HANDOFF_CLEAR: u64 = 600;
/// How long the loop may sleep when nothing moves (§5).
pub const IDLE_POLL: Duration = Duration::from_millis(200);
/// The fastest frame any effect asks for.
const FASTEST_MS: u64 = 40;
/// How many arrival times `Motion` keeps before it forgets settled ones.
const SEEN_CAP: usize = 512;

/// The panel's background, the floor every dimmed colour fades toward.
const BLACK: (u8, u8, u8) = (0x10, 0x13, 0x1a);

/// Linear interpolation between two colours.
pub fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let at = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    (at(a.0, b.0), at(a.1, b.1), at(a.2, b.2))
}

/// `0.5 + 0.5·sin(2πt/period)`: the breathing curve.
fn breath_at(now_ms: u64, period_ms: f64) -> f32 {
    let phase = std::f64::consts::TAU * (now_ms as f64) / period_ms;
    (0.5 + 0.5 * phase.sin()) as f32
}

/// The breathing colour of something that needs the person (§5).
fn breath(now_ms: u64, warn: (u8, u8, u8)) -> (u8, u8, u8) {
    mix(
        mix(BLACK, warn, 0.45),
        warn,
        breath_at(now_ms, BREATH_PERIOD_MS),
    )
}

/// An exponential decay flash: bright on arrival, gone after a few τ.
fn flash(age: u64, tau_ms: f64, strength: f32) -> f32 {
    strength * (-(age as f64) / tau_ms).exp() as f32
}

/// FNV-1a of `text`: stable across runs and platforms, and enough to look
/// arbitrary.
///
/// Used both to stagger phases (§5's "seed = the first byte of the id's hash")
/// and as the identity of a CHAT message, which has no id of its own: keying an
/// effect on a timeline index would make it restart whenever the ring dropped a
/// line off the front.
fn hash_of(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A deterministic phase offset in `0.0..1.0` from an id.
fn seed(id: &str) -> f32 {
    ((hash_of(id) >> 8) & 0xffff) as f32 / 65_535.0
}

/// The motion layer's memory between frames.
#[derive(Debug, Default)]
pub struct Motion {
    /// Whether any effect runs at all.
    enabled: bool,
    /// First `now` each tracked id was seen, in milliseconds.
    seen: HashMap<String, u64>,
    /// Last drawn context fraction per session, for the easing.
    ctx: HashMap<String, f32>,
    /// The smallest frame interval the effects asked for on the last decorate.
    cadence: Option<u64>,
}

/// Everything the effects read, gathered once per frame.
struct Frame<'a> {
    screen: &'a mut Screen,
    palette: &'a Palette,
    layout: &'a Layout,
    snapshot: &'a Snapshot,
    panel: &'a Panel,
    now: u64,
}

impl Frame<'_> {
    /// Draw one glyph and colour it.
    fn glyph(&mut self, x: u16, y: u16, ch: &str, colour: (u8, u8, u8)) {
        self.screen.set_glyph(x, y, ch);
        self.screen.set_fg(x, y, colour);
    }

    /// Recolour one already-painted cell.
    fn recolour(&mut self, x: u16, y: u16, colour: (u8, u8, u8)) {
        self.screen.set_fg(x, y, colour);
    }

    /// Fill a row's background between the border columns, keeping its glyphs.
    fn fill_bg(&mut self, x0: u16, x1: u16, y: u16, bg: (u8, u8, u8)) {
        self.screen.tint_row(x0, y, x1.saturating_sub(x0), Some(bg));
    }
}

impl Motion {
    /// A motion layer honouring the environment: off under `AISH_TUI_MOTION=0`,
    /// `NO_COLOR` and in tests.
    pub fn new() -> Self {
        let env_off =
            std::env::var("AISH_TUI_MOTION").is_ok_and(|value| value == "0") || !view::coloured();
        Self {
            enabled: !cfg!(test) && !env_off,
            ..Self::default()
        }
    }

    /// A motion layer that always runs: tests assert effects at a fixed `now`.
    pub fn forced() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// A motion layer that never runs.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Whether effects are on.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Repaint the moving cells of an already-painted frame.
    ///
    /// `now` is the time since the panel opened. Calling this twice with the
    /// same `now` and the same panel yields the same cells.
    pub fn decorate(&mut self, screen: &mut Screen, panel: &Panel, now: Duration) {
        if !self.enabled {
            self.cadence = None;
            return;
        }
        if panel.overlay_open() {
            self.cadence = None;
            return;
        }
        let now_ms = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
        let palette = Palette::default();
        let layout = view::layout(panel, screen.width(), screen.height());
        if layout.too_small {
            self.cadence = None;
            return;
        }
        let mut cadence: Option<u64> = None;
        let mut frame = Frame {
            screen,
            palette: &palette,
            layout: &layout,
            snapshot: &panel.snapshot,
            panel,
            now: now_ms,
        };

        let mut ask = |interval: u64| {
            cadence = Some(cadence.map_or(interval, |current: u64| current.min(interval)));
        };
        self.spinner(&mut frame, &mut ask);
        self.breathing_marks(&mut frame, &mut ask);
        self.chat_cards(&mut frame, &mut ask);
        self.type_message(&mut frame, &mut ask);
        self.agenda(&mut frame, &mut ask);
        self.auto_decisions(&mut frame, &mut ask);
        self.sessions(&mut frame, &mut ask);
        self.watch(&mut frame, &mut ask);

        self.cadence = cadence.map(|interval| interval.max(FASTEST_MS));
    }

    /// How long the loop may sleep before the next frame is due.
    ///
    /// `None` means nothing moves: the loop goes back to its [`IDLE_POLL`].
    pub fn next_frame(&self, now: Duration) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        let cadence = self.cadence?;
        let now_ms = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
        let remaining = cadence - (now_ms % cadence);
        Some(Duration::from_millis(remaining.max(1)).min(IDLE_POLL))
    }

    /// The age of a tracked id; zero the first time it is asked for, so a new
    /// row starts its glow rather than appearing already settled.
    fn age(&mut self, key: &str, now_ms: u64) -> u64 {
        if let Some(first) = self.seen.get(key) {
            return now_ms.saturating_sub(*first);
        }
        // The map only ever needs the rows on screen right now. Once it has
        // outgrown a screen's worth several times over, the long-settled
        // entries are dropped: a forgotten id simply starts its glow again
        // from a zero age, which no effect can distinguish from "just
        // arrived" — and a row that has been visible for minutes is not
        // moving. This keeps a day-long session's memory flat.
        if self.seen.len() > SEEN_CAP {
            let settled = now_ms.saturating_sub(GLOW);
            self.seen.retain(|_, first| *first > settled);
        }
        self.seen.insert(key.to_string(), now_ms);
        0
    }

    /// Effect 1: the supervisor spinner, and the sweep across the phase word.
    ///
    /// The word is whatever [`Phase::label`] names, so a planning round and a
    /// running worker sweep the same way while still reading as different
    /// states — the sweep is motion, the word is the fact.
    fn spinner(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let phase = frame.snapshot.header.phase;
        if !phase.active() {
            return;
        }
        ask(FRAME_SPIN);
        let palette = frame.palette;
        if let Some(x) = frame.layout.header.glyph_x {
            let step = ((frame.now / FRAME_SPIN) % BIG.len() as u64) as usize;
            frame.glyph(x, 0, BIG[step], palette.cyan);
        }
        if let Some(x) = frame.layout.header.phase_x {
            // A three-column, half-width sweep across the word, 18 cells/s.
            let label = phase.label();
            let span = label.chars().count() as f64;
            let head = ((frame.now as f64) * 18.0 / 1000.0) % (span + 6.0) - 3.0;
            for (index, ch) in label.chars().enumerate() {
                let distance = (head - index as f64).abs();
                let a = (1.0 - distance / 3.2).max(0.0) as f32;
                let colour = mix(palette.cyan, palette.bright, 0.9 * a);
                frame.glyph(x + index as u16, 0, &ch.to_string(), colour);
            }
        }
    }

    /// Effects 6 and 7: the breathing `▲` and `▌` marks, and the CHAT title's
    /// `▲ 有待你审批`.
    fn breathing_marks(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let pending = frame.snapshot.pending_count();
        if pending == 0 {
            return;
        }
        ask(FRAME_SPIN);
        let warn = frame.palette.warn;
        let colour = breath(frame.now, warn);

        if let Some(x) = frame.layout.header.needs_x {
            for column in x..x + frame.layout.header.needs_len {
                frame.recolour(column, 0, colour);
            }
        }
        if !frame.snapshot.header.phase.active() {
            if let Some(x) = frame.layout.header.glyph_x {
                frame.glyph(x, 0, "▲", colour);
            }
        }
        if frame.panel.focus != Focus::Chat {
            // Recolour the pending notice where the layout actually put it, so
            // the breath never drifts onto the navigation signal at the right
            // edge (or onto the frame border when the signal follows it).
            let chat = &frame.layout.chat;
            let tail = view::chat_tail(frame.panel, chat);
            for segment in &tail.segments {
                if segment.kind != view::TailKind::Pending {
                    continue;
                }
                for column in segment.x..segment.x + segment.width {
                    frame.recolour(column, chat.y0, colour);
                }
            }
        }
    }

    /// Effects 6 and 7 on the cards themselves: a new card lights its rows in
    /// sequence, then its `▌` breathes.
    fn chat_cards(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let chat = &frame.layout.chat;
        let bar_x = chat.x0 + view::CARD_BAR_X;
        let warn = frame.palette.warn;
        let selected = frame.panel.card_sel.clone();
        let now = frame.now;
        let cards: Vec<(u16, String, u8, bool)> = chat
            .visible()
            .filter_map(|(y, row)| {
                let id = row.card.clone()?;
                row.live.then_some((
                    y,
                    id,
                    row.card_row,
                    selected.as_deref() == Some(row.card.as_deref()?),
                ))
            })
            .collect();
        for (y, id, card_row, is_selected) in cards {
            let arrived = self.age(&format!("card:{id}"), now);
            let stagger = u64::from(card_row % 3) * CARD_STAGGER;
            let waited = arrived.saturating_sub(stagger);
            if arrived >= stagger && waited < GLOW {
                let strength = flash(waited, 500.0, 0.3);
                if strength > 0.01 {
                    let base = if is_selected { SURFACE_WARN } else { SURFACE };
                    frame.fill_bg(chat.x0 + 1, chat.x1, y, mix(base, warn, strength));
                    ask(FRAME_SLIDE * 2);
                }
            }
            frame.recolour(bar_x, y, breath(now, warn));
            ask(FRAME_SPIN);
        }
    }

    /// Effect 11: a new CHAT message types itself out, 60 chars/s, ≤ 0.8 s.
    fn type_message(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let chat = &frame.layout.chat;
        let Some((_, first, _)) = chat.newest_message else {
            return;
        };
        // Keyed on the message itself, never on its index: the timeline is
        // rebuilt from the shell's ring on every snapshot, so a notice dropping
        // off the front renumbers everything after it. An index key made an
        // already-typed line type itself again (visible as a stutter) and a
        // genuinely new line inherit a settled age (it never typed at all).
        let Some(row) = chat.rows.get(first) else {
            return;
        };
        let key = format!("msg:{:016x}", hash_of(&row.text));
        let age = self.age(&key, frame.now);
        if age >= TYPE_MAX {
            return;
        }
        let shown = (age * TYPE_CPS / 1000) as usize;
        if shown == 0 {
            ask(64);
            return;
        }
        let rows: Vec<(u16, String, Tone)> = chat
            .visible()
            .skip_while(|(_, row)| row.item != chat.rows[first].item)
            .take_while(|(_, row)| row.card.is_none())
            .map(|(y, row)| (y, row.text.clone(), row.tone))
            .collect();
        let mut left = shown;
        for (y, text, tone) in rows {
            let total = text.chars().count();
            let take = left.min(total);
            let head: String = text.chars().take(take).collect();
            let x = chat.x0 + view::MESSAGE_X;
            let typed_style = CellStyle::fg(tone.rgb(frame.palette));
            frame.screen.put(x, y, &head, &typed_style);
            if take < total {
                // The tail waits its turn. This is one frame: `draw` repaints
                // the row before the next paint.
                let typed = visible_width(&head);
                let blank = " "
                    .repeat(usize::from(visible_width(&text)).saturating_sub(usize::from(typed)));
                frame.screen.put(x + typed, y, &blank, &typed_style);
            }
            left = left.saturating_sub(total);
        }
        ask(64);
    }

    /// Effects 3 and 5: the handoff arrow scan, the run glow and the progress
    /// cursor on AGENDA.
    fn agenda(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let side = &frame.layout.side;
        let palette = frame.palette;
        let slots: Vec<(u16, String, AgendaState, String, bool)> = side
            .agenda
            .slots
            .iter()
            .filter_map(|slot| {
                let item = frame.snapshot.agenda.get(slot.index)?;
                Some((
                    slot.row,
                    item.id.clone(),
                    item.state,
                    item.n.clone(),
                    item.dep_met && !item.dep.is_empty(),
                ))
            })
            .collect();
        for (row, id, state, n, dep_met) in slots {
            if state == AgendaState::Run {
                ask(FRAME_SLIDE * 2);
                // The cursor: a three-cell band on the track, 2 s round trip.
                let band = progress_cursor(frame.now, seed(&id), 8);
                let x = side.x1.saturating_sub(10);
                for (offset, ch) in band.chars().enumerate() {
                    frame.glyph(x + offset as u16, row, &ch.to_string(), palette.accent);
                }
                let age = self.age(&format!("run:{id}"), frame.now);
                if age < ROW_GLOW {
                    let strength = flash(age, 400.0, 0.35);
                    if strength > 0.01 {
                        frame.fill_bg(
                            side.x0 + 1,
                            side.x1,
                            row,
                            mix(BLACK, palette.accent_bright, strength),
                        );
                    }
                }
            }
            if dep_met && !state.ended() {
                // `╰→` scans from chrome to ok in the 0.8 s after the
                // dependency is satisfied.
                let met = self.age(&format!("dep:{id}"), frame.now);
                if met < HANDOFF_SCAN {
                    ask(FRAME_SLIDE * 2);
                    let colour = mix(palette.chrome, palette.ok, met as f32 / HANDOFF_SCAN as f32);
                    // The arrow sits right after `glyph n `, on the title's
                    // first cells.
                    let x = side.x0 + 2 + 1 + visible_width(&n) + 1;
                    for offset in 0..3 {
                        frame.recolour(x + offset, row, colour);
                    }
                }
            }
        }
    }

    /// Effect 8: a new automatic decision keeps a short afterglow on its glyph.
    ///
    /// Only verdicts glow: a scheduled task has not decided anything, so it
    /// gets no afterglow — the countdown is its own progress signal.
    fn auto_decisions(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let side = &frame.layout.side;
        let palette = frame.palette;
        let rows: Vec<(u16, String, bool)> = side
            .auto
            .slots
            .iter()
            .filter_map(|slot| match frame.snapshot.auto.get(slot.index)? {
                AutoRow::Verdict(entry) => Some((slot.row, entry.id.clone(), entry.ok)),
                _ => None,
            })
            .collect();
        for (row, id, ok) in rows {
            let age = self.age(&format!("auto:{id}"), frame.now);
            if age >= SETTLE {
                continue;
            }
            ask(FRAME_SLIDE * 2);
            let tone = if ok { palette.ok } else { palette.error };
            let colour = mix(palette.accent_bright, tone, age as f32 / SETTLE as f32);
            frame.recolour(side.x0 + 2, row, colour);
        }
    }

    /// Effects 2, 4 and 9 on SESSIONS: the spinner, the tool calls, the context
    /// meter easing and the handoff clear.
    fn sessions(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let side = &frame.layout.side;
        let palette = frame.palette;
        let now = frame.now;
        let slots: Vec<(view::SessionSlot, crate::state::SessionRow)> = side
            .session_slots
            .iter()
            .filter_map(|slot| {
                let session = frame.snapshot.sessions.get(slot.index)?;
                Some((*slot, session.clone()))
            })
            .collect();
        for (slot, session) in slots {
            if session.state == SessionState::Running {
                ask(FRAME_SPIN);
                let offset = (seed(&session.id) * FRAME_SPIN as f32) as u64;
                let step = (((now + offset) / FRAME_SPIN) % BIG.len() as u64) as usize;
                frame.glyph(slot.state_x, slot.row, BIG[step], palette.accent);
            }
            if !slot.single {
                self.tool_calls(frame, &slot, &session, ask);
            }

            // Effect 9: the meter eases toward a new value, and breathes at 70%.
            let target = session.ctx_percent.clamp(0.0, 1.0);
            let previous = self.ctx.get(&session.id).copied();
            let shown = match previous {
                Some(prev) if (prev - target).abs() > 0.001 => {
                    ask(FRAME_SLIDE * 2);
                    prev + (target - prev) * 0.5
                }
                _ => target,
            };
            self.ctx.insert(session.id.clone(), shown);
            let tone = if shown >= 0.7 {
                ask(FRAME_SPIN);
                let warn = palette.warn;
                mix(mix(BLACK, warn, 0.7), warn, breath_at(now, CTX_BREATH_MS))
            } else {
                palette.accent
            };
            let meter = format!(
                "{}{:>3}%",
                view::ctx_bar(shown, 4),
                (shown * 100.0).round() as u16
            );
            frame
                .screen
                .put(slot.meter_x, slot.row, &meter, &CellStyle::fg(tone));

            // Effect 4: a session that just went idle clears its meter left to
            // right, as the handoff hands its work to a new session.
            if !session.state.active() && previous.is_some_and(|prev| prev > 0.01) {
                let age = self.age(&format!("idle:{}", session.id), now);
                if age < HANDOFF_CLEAR {
                    ask(FRAME_SLIDE * 2);
                    let cleared = (age * 12 / HANDOFF_CLEAR) as u16;
                    for offset in 0..cleared {
                        frame
                            .screen
                            .set_glyph(slot.meter_x + 11 - offset, slot.row, " ");
                    }
                }
            }

            // A new session row flashes on arrival.
            let age = self.age(&format!("session:{}", session.id), now);
            if age < ROW_GLOW {
                let strength = flash(age, 400.0, 0.35);
                if strength > 0.01 {
                    ask(FRAME_SLIDE * 2);
                    frame.fill_bg(
                        side.x0 + 1,
                        side.x1,
                        slot.row,
                        mix(BLACK, palette.accent_bright, strength),
                    );
                }
            }
        }
    }

    /// Effect 2: the tool calls on a session's second row slide in, spin, and
    /// flash their verdict.
    fn tool_calls(
        &mut self,
        frame: &mut Frame<'_>,
        slot: &view::SessionSlot,
        session: &crate::state::SessionRow,
        ask: &mut impl FnMut(u64),
    ) {
        let recent: Vec<&crate::state::ToolCallRow> =
            session.tools.iter().rev().take(3).rev().collect();
        if recent.is_empty() {
            return;
        }
        let palette = frame.palette;
        let now = frame.now;
        let mut x = slot.calls_x + 2;
        for (index, call) in recent.iter().enumerate() {
            if index > 0 {
                x += 3;
            }
            let name_width = visible_width(&call.name);
            let age = self.age(
                &format!("tool:{}:{}:{}", session.id, call.name, call.at),
                now,
            );
            let last = index + 1 == recent.len();
            match call.ok {
                None => {
                    ask(FRAME_TOOL);
                    if last && age < FRAME_SLIDE * 3 {
                        // Slide in from the right over three frames.
                        let shift = (3 - age / FRAME_SLIDE) as u16;
                        let style = CellStyle::fg(palette.bright);
                        frame.screen.put(
                            x + shift,
                            slot.calls_row,
                            &format!("{} ", call.name),
                            &style,
                        );
                        for offset in 0..shift {
                            frame.screen.set_glyph(x + offset, slot.calls_row, " ");
                        }
                    }
                    let step = ((now / FRAME_TOOL) % SMALL.len() as u64) as usize;
                    frame.glyph(
                        x + name_width + 1,
                        slot.calls_row,
                        SMALL[step],
                        palette.accent,
                    );
                }
                Some(ok) => {
                    if age < SETTLE {
                        ask(FRAME_SLIDE * 2);
                        let tone = if ok { palette.ok } else { palette.error };
                        let colour = mix(palette.accent_bright, tone, age as f32 / SETTLE as f32);
                        frame.recolour(x + name_width + 1, slot.calls_row, colour);
                    }
                }
            }
            x += name_width + 1;
            if x >= slot.calls_end {
                break;
            }
        }
    }

    /// Effect 10: a fresh sample brightens the trend line's newest cell; a
    /// breach breathes the whole row.
    fn watch(&mut self, frame: &mut Frame<'_>, ask: &mut impl FnMut(u64)) {
        let side = &frame.layout.side;
        let palette = frame.palette;
        let rows: Vec<(u16, String, String, bool)> = side
            .watch
            .slots
            .iter()
            .filter_map(|slot| {
                let item = frame.snapshot.watch.get(slot.index)?;
                Some((slot.row, item.id.clone(), item.value.clone(), item.bad))
            })
            .collect();
        for (row, id, value, bad) in rows {
            let age = self.age(&format!("sample:{id}:{value}"), frame.now);
            if age < SAMPLE_GLOW {
                ask(FRAME_SPIN);
                if let Some(x) = side.watch_spark_x {
                    // The newest sample is the ramp's last cell.
                    frame.recolour(x + 7, row, palette.accent_bright);
                }
            }
            if bad {
                ask(FRAME_SPIN);
                let phase = breath_at(frame.now, BREATH_PERIOD_MS);
                let bg = mix(SURFACE_WARN, palette.error, 0.15 + 0.15 * phase);
                frame.fill_bg(side.x0 + 1, side.x1, row, bg);
            }
        }
    }
}

/// The AGENDA cursor: a three-cell band on an eight-cell track, 2 s per round
/// trip, its phase offset by the item's seed (§5).
pub fn progress_cursor(now_ms: u64, phase: f32, cells: usize) -> String {
    let span = (cells.saturating_sub(3)) as f64;
    let angle = std::f64::consts::TAU * (now_ms as f64 / 2_000.0 + f64::from(phase));
    let position = angle.sin() * 0.5 + 0.5;
    let at = (position * span).round() as usize;
    (0..cells)
        .map(|index| {
            if index >= at && index < at + 3 {
                '━'
            } else {
                '╌'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        AgendaItem, AutoEntry, AutoRow, CardKind, CardState, DecisionCard, Header, SessionRow,
        TimelineItem, ToolCallRow, WatchRow, Who,
    };

    fn panel() -> Panel {
        let mut panel = Panel::default();
        panel.apply_snapshot(Snapshot {
            header: Header {
                phase: crate::state::Phase::Planning,
                auto_total: 3,
                sessions_live: 1,
                sessions_max: 4,
                ctx_percent: 18,
                clock: "14:05".to_string(),
                ..Header::default()
            },
            timeline: vec![
                TimelineItem::Message {
                    who: Who::You,
                    text: "hello".to_string(),
                    at: "12:00".to_string(),
                },
                TimelineItem::Card(DecisionCard {
                    id: "d1".to_string(),
                    kind: CardKind::DangerousTool,
                    ticket: "s1".to_string(),
                    risk: "HIGH".to_string(),
                    what: "kubectl delete secret".to_string(),
                    why: "why".to_string(),
                    state: CardState::Pending,
                    at: "12:01".to_string(),
                }),
            ],
            auto: vec![AutoRow::Verdict(AutoEntry {
                id: "a1".to_string(),
                ok: true,
                session: "s1".to_string(),
                tool: "read".to_string(),
                arg: "~/.kube/config".to_string(),
                risk: "LOW".to_string(),
                why: String::new(),
                at: "12:01".to_string(),
                undoable: true,
            })],
            agenda: vec![AgendaItem {
                id: "g1".to_string(),
                n: "①".to_string(),
                title: "backup".to_string(),
                session: "s1".to_string(),
                state: AgendaState::Run,
                dep: "①".to_string(),
                dep_met: true,
                progress: None,
                priority: 0,
            }],
            agenda_hidden: 0,
            sessions: vec![SessionRow {
                id: "s1".to_string(),
                backend: "aish".to_string(),
                task: "① backup".to_string(),
                state: SessionState::Running,
                ctx_percent: 0.4,
                tools: vec![ToolCallRow {
                    name: "read_file".to_string(),
                    ok: None,
                    at: "12:01".to_string(),
                }],
                tool: "read_file".to_string(),
                idle: String::new(),
            }],
            watch: vec![WatchRow {
                id: "w1".to_string(),
                name: "disk /".to_string(),
                value: "71%".to_string(),
                history: vec![40.0, 55.0, 71.0],
                bad: false,
                note: String::new(),
                at: "12:01".to_string(),
            }],
        });
        panel.focus = Focus::Input;
        panel
    }

    fn blank(panel: &Panel) -> Screen {
        let mut screen = Screen::new(120, 30);
        view::draw_with(panel, &Palette::default(), &mut screen, true);
        screen
    }

    #[test]
    fn a_disabled_motion_layer_never_touches_a_cell() {
        let panel = panel();
        let mut screen = blank(&panel);
        let before = screen.clone();
        let mut motion = Motion::disabled();
        motion.decorate(&mut screen, &panel, Duration::from_millis(400));
        assert_eq!(screen, before, "motion off must be a no-op");
        assert_eq!(motion.next_frame(Duration::from_millis(400)), None);
    }

    #[test]
    fn the_spinner_steps_every_eighty_milliseconds() {
        let panel = panel();
        let mut first = blank(&panel);
        Motion::forced().decorate(&mut first, &panel, Duration::ZERO);
        let mut second = blank(&panel);
        Motion::forced().decorate(&mut second, &panel, Duration::from_millis(80));
        assert_ne!(first, second, "the spinner glyph must have changed");
    }

    #[test]
    fn an_idle_panel_asks_for_no_frames() {
        let idle = Panel::default();
        let mut screen = blank(&idle);
        let mut motion = Motion::forced();
        motion.decorate(&mut screen, &idle, Duration::ZERO);
        assert_eq!(motion.next_frame(Duration::ZERO), None);
    }

    #[test]
    fn a_thinking_supervisor_asks_for_frames_faster_than_the_idle_poll() {
        let panel = panel();
        let mut screen = blank(&panel);
        let mut motion = Motion::forced();
        motion.decorate(&mut screen, &panel, Duration::ZERO);
        let frame = motion
            .next_frame(Duration::from_millis(10))
            .expect("frames");
        assert!(frame < IDLE_POLL);
    }

    #[test]
    fn a_pending_card_bar_breathes() {
        let panel = panel();
        let mut motion = Motion::forced();
        let mut screen = blank(&panel);
        motion.decorate(&mut screen, &panel, Duration::ZERO);
        let layout = view::layout(&panel, 120, 30);
        let y = layout
            .chat
            .visible()
            .find(|(_, row)| row.card.is_some())
            .map(|(y, _)| y)
            .expect("a card row");
        let at_zero = screen.fg(view::CARD_BAR_X, y);
        let mut other = blank(&panel);
        motion.decorate(&mut other, &panel, Duration::from_millis(400));
        let at_half = other.fg(view::CARD_BAR_X, y);
        assert!(at_zero.is_some() && at_half.is_some());
        assert_ne!(at_zero, at_half, "the breath is not static");
    }

    #[test]
    fn the_progress_cursor_is_three_cells_and_moves() {
        let a = progress_cursor(0, 0.0, 8);
        let b = progress_cursor(500, 0.0, 8);
        assert_eq!(a.chars().filter(|c| *c == '━').count(), 3);
        assert_eq!(a.chars().count(), 8);
        assert_ne!(a, b);
    }

    #[test]
    fn a_new_card_lights_its_rows_then_settles() {
        let panel = panel();
        let mut motion = Motion::forced();
        let mut screen = blank(&panel);
        motion.decorate(&mut screen, &panel, Duration::from_millis(500));
        let layout = view::layout(&panel, 120, 30);
        let y = layout
            .chat
            .visible()
            .find(|(_, row)| row.card.is_some())
            .map(|(y, _)| y)
            .expect("a card row");
        let lit = screen.cell(4, y).and_then(|cell| cell.bg);
        assert!(lit.is_some(), "a fresh card must light its row");
        let mut later = blank(&panel);
        motion.decorate(&mut later, &panel, Duration::from_millis(5_000));
        let settled = later.cell(4, y).and_then(|cell| cell.bg);
        assert_ne!(lit, settled, "the glow decays");
    }

    #[test]
    fn decorate_is_deterministic_at_a_fixed_now() {
        let panel = panel();
        let mut a = blank(&panel);
        let mut b = blank(&panel);
        Motion::forced().decorate(&mut a, &panel, Duration::from_millis(320));
        Motion::forced().decorate(&mut b, &panel, Duration::from_millis(320));
        assert_eq!(a, b);
    }

    /// Each effect must actually change the frame it decorates, or it is dead
    /// code the golden tests cannot see.
    #[test]
    fn every_effect_changes_its_cells() {
        let panel = panel();
        let mut screen = blank(&panel);
        let plain = screen.clone();
        Motion::forced().decorate(&mut screen, &panel, Duration::from_millis(120));
        assert_ne!(plain, screen, "decorate must change something");

        let layout = view::layout(&panel, 120, 30);
        let mut changed = Vec::new();
        for y in 0..screen.height() {
            for x in 0..screen.width() {
                if screen.cell(x, y) != plain.cell(x, y) {
                    changed.push((x, y));
                }
            }
        }
        let touched = |x: u16, y: u16| changed.contains(&(x, y));

        // 1. The supervisor spinner in the title bar.
        assert!(
            layout.header.glyph_x.is_some_and(|x| touched(x, 0)),
            "effect 1 (spinner) did not repaint the header glyph"
        );
        // 2. The tool spinner on the session's calls row.
        let slot = layout.side.session_slots[0];
        assert!(
            slot.calls_row > slot.row && changed.iter().any(|(_, y)| *y == slot.calls_row),
            "effect 2 (tool spinner) did not repaint the calls row"
        );
        // 5. The agenda cursor.
        let agenda_row = layout.side.agenda.slots[0].row;
        assert!(
            changed.iter().any(|(_, y)| *y == agenda_row),
            "effect 5 (progress cursor) did not repaint the running row"
        );
        // 6. The pending card's bar.
        let card_y = layout
            .chat
            .visible()
            .find(|(_, row)| row.card.is_some())
            .map(|(y, _)| y)
            .expect("a card row");
        assert!(
            touched(view::CARD_BAR_X, card_y),
            "effect 6 (breathing bar) did not repaint the card's ▌"
        );
        // 9. The context meter.
        assert!(
            changed
                .iter()
                .any(|(x, y)| *y == slot.row && *x >= slot.meter_x),
            "effect 9 (context meter) did not repaint the meter"
        );
        // 3. The handoff arrow scan: the layout drew `╰→`, motion recolours it.
        let agenda_dep = layout.side.agenda.slots.iter().any(|slot| {
            changed
                .iter()
                .any(|(_, y)| *y == slot.row && *y == layout.side.agenda.slots[0].row)
        });
        assert!(agenda_dep, "effect 3 (handoff scan) repainted nothing");
        // 4/9. The handoff clear and the meter easing both re-put the meter,
        //    which lives on the session's first row.
        // 10. The watch trend line's newest cell.
        if let Some(x) = layout.side.watch_spark_x {
            let row = layout.side.watch.slots[0].row;
            assert!(
                touched(x + 7, row),
                "effect 10 (trend line) did not brighten the newest cell"
            );
        }
    }

    #[test]
    fn decorating_every_size_never_panics() {
        let panel = panel();
        for (w, h) in [
            (140, 40),
            (120, 30),
            (100, 24),
            (99, 30),
            (200, 60),
            (100, 24),
        ] {
            let mut screen = Screen::new(w, h);
            view::draw_with(&panel, &Palette::default(), &mut screen, true);
            let mut motion = Motion::forced();
            for step in 0..12 {
                motion.decorate(&mut screen, &panel, Duration::from_millis(step * 137));
            }
        }
    }

    #[test]
    fn a_breached_watch_row_breathes_its_background() {
        let mut panel = panel();
        panel.snapshot.watch[0].bad = true;
        let mut screen = blank(&panel);
        let mut motion = Motion::forced();
        motion.decorate(&mut screen, &panel, Duration::ZERO);
        let layout = view::layout(&panel, 120, 30);
        let row = layout.side.watch.slots[0].row;
        // The breach breathes the row between surface_warn and error.
        let bg = screen.cell(layout.side.x0 + 5, row).and_then(|c| c.bg);
        assert!(bg.is_some(), "a breached row must be filled");
    }

    /// A row glow must tint the row, not repaint it: the old `fill_row(' ')`
    /// erased the text it was supposed to highlight.
    #[test]
    fn a_row_glow_keeps_the_text_under_it() {
        let mut panel = panel();
        // A breached WATCH row glows its whole background every frame.
        panel.snapshot.watch[0].bad = true;
        let layout = view::layout(&panel, 120, 30);
        let row = layout.side.watch.slots[0].row;

        let mut plain = Screen::new(120, 30);
        view::draw_with(&panel, &Palette::default(), &mut plain, true);
        let before: Vec<String> = plain.cells_row(row).map(|c| c.ch.clone()).collect();
        assert!(
            before.iter().any(|ch| !ch.trim().is_empty()),
            "row {row} must carry text for the check to mean anything"
        );

        let mut motion = Motion::forced();
        let mut glowing = plain.clone();
        motion.decorate(&mut glowing, &panel, Duration::ZERO);
        let after: Vec<String> = glowing.cells_row(row).map(|c| c.ch.clone()).collect();
        assert_eq!(before, after, "the glow blanked row {row}");
        assert!(
            glowing.cells_row(row).any(|c| c.bg.is_some()),
            "the glow still paints a background"
        );
    }
}
