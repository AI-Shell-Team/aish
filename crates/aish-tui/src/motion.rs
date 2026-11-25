//! The motion layer: everything that moves, kept out of the layout.
//!
//! [`crate::workspace::draw`] paints the still frame and registers *where* the
//! moving parts are (a [`crate::workspace::Scene`]); this module repaints just
//! those cells for the current moment. The split is the whole point:
//!
//! * the layout stays a pure function of its inputs, so it can be asserted cell
//!   by cell with no terminal and no clock — which is what the golden tests do;
//! * the animation is a pure function of `now`, so a test can ask for the frame
//!   at 1.2 s and get the same colours every time.
//!
//! Nothing here reads the clock, the filesystem or the supervisor. The caller
//! passes the elapsed time in.
//!
//! # Why the effects look like this
//!
//! The vocabulary is the reference panel's, because these are the effects that
//! read well in a 24-bit cell grid: a spinner on work in progress, a slow breath
//! on what is waiting, a colour travelling around the selection, a sweep across
//! text that is being produced, and a glow that fades after something arrives.
//! All of them are *additive* — they recolour or re-glyph cells the layout
//! already placed, so a scene with nothing to say leaves the frame untouched.

use std::collections::HashMap;
use std::time::Duration;

use crate::screen::Screen;
use crate::workspace::{Palette, Scene, Slot, Tone};

/// Braille spinner frames. Standard Unicode, no Nerd Font needed.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// How long one spinner step lasts.
const SPIN_STEP: Duration = Duration::from_millis(80);

/// Colours the selection ring walks through.
///
/// Accent at both ends so the wrap is not a jump back to the start.
const RING: [Tone; 5] = [
    Tone::Accent,
    Tone::Cyan,
    Tone::AccentBright,
    Tone::Ok,
    Tone::Accent,
];

/// Seconds for the ring to travel the whole border once.
const RING_PERIOD: f32 = 5.6;

/// The floor a breathing colour dims to. Not zero: a selection that fades to
/// nothing looks like it disappeared.
const BREATH_FLOOR: f32 = 0.45;

/// Seconds in one breath, per subject kind. The reference panel uses different
/// periods so several breathing things never line up.
const BREATH_PERIOD: f32 = 1.4;
/// A selected box breathes more slowly than a waiting row.
const BREATH_PERIOD_SELECTION: f32 = 2.2;

/// A small deterministic value in `0.0..1.0` from a seed.
///
/// Used to offset each subject's phase. `sin`-based rather than a hash crate:
/// this only has to look arbitrary, and being reproducible matters more than
/// being well distributed.
pub fn jitter(seed: u64) -> f32 {
    let x = ((seed as f64) * 0.61803398875).fract();
    (x * 43.758_545_3).fract() as f32
}

/// Linear interpolation between two colours.
pub fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let at = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    (at(a.0, b.0), at(a.1, b.1), at(a.2, b.2))
}

/// Scale a colour toward black, keeping a floor.
fn dimmed(rgb: (u8, u8, u8), factor: f32) -> (u8, u8, u8) {
    let at = |x: u8| (f32::from(x) * factor).round().clamp(0.0, 255.0) as u8;
    (at(rgb.0), at(rgb.1), at(rgb.2))
}

/// A slow wave in `0.0..=1.0`, offset by `seed`.
pub fn breath(now: Duration, period: f32, seed: f32) -> f32 {
    let t = now.as_secs_f32();
    let phase = std::f32::consts::TAU * t / period + seed * 2.1;
    0.5 + 0.5 * phase.sin()
}

/// Exponential decay in `1.0..=0.0` over `tau` seconds, cut off after six.
pub fn decay(age: f32, tau: f32) -> f32 {
    if age < 0.0 || age >= tau * 6.0 {
        return 0.0;
    }
    (-age / tau).exp()
}

/// The motion layer's state across frames.
///
/// Only what cannot be derived from a single `now`: how long something has been
/// in its current state, and when an effect arrived. Everything else is
/// recomputed from `now`, which is what keeps the drawing a pure function.
#[derive(Debug, Default)]
pub struct Motion {
    /// When each subject first showed a given state, so a state that was already
    /// in place when the panel opened does not replay its arrival glow.
    states: HashMap<u64, (Tone, Duration)>,
    /// Whether effects are drawn at all.
    enabled: bool,
}

impl Motion {
    /// A motion layer with effects on.
    pub fn new() -> Self {
        Self {
            states: HashMap::new(),
            enabled: true,
        }
    }

    /// A motion layer with effects off, for a still frame.
    ///
    /// A golden test, a `--no-anim` run and a `NO_COLOR` terminal all want the
    /// layout's own cells and nothing added.
    pub fn still() -> Self {
        Self {
            states: HashMap::new(),
            enabled: false,
        }
    }

    /// Whether effects are drawn.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Turn effects off after construction (the environment's choice).
    pub fn disable(&mut self) {
        self.enabled = false;
    }

    /// Whether the panel should draw another frame at `now`.
    ///
    /// Table-driven, and every condition is checked because a false negative
    /// freezes the picture while something is still moving, and a false positive
    /// repaints 25 times a second for a frame that never changes.
    ///
    /// Note what is *not* here: the supervisor's own progress. A worker that is
    /// running is visible as a spinner; a ticket that is waiting on a person
    /// breathes, which is deliberate — the panel is asking for attention, and a
    /// frozen picture of a question reads as a stalled shell.
    pub fn moving(&self, scene: &Scene, now: Duration) -> bool {
        if !self.enabled {
            return false;
        }
        // Spinners turn while anything works.
        if scene.spins.iter().any(|slot| !slot.points.is_empty()) {
            return true;
        }
        // A ring travels while a selection is shown.
        if scene
            .ring
            .as_ref()
            .is_some_and(|slot| !slot.points.is_empty())
        {
            return true;
        }
        // Anything breathing is still asking for attention.
        if scene.breathes.iter().any(|slot| !slot.points.is_empty()) {
            return true;
        }
        // A subject that changed state recently is still settling.
        self.states
            .values()
            .any(|(_, at)| now.saturating_sub(*at) < STATE_SETTLE)
    }

    /// Record which state each subject is in, so arrivals can be timed.
    ///
    /// Called once per drawn frame with the freshly laid-out scene. A subject
    /// seen for the first time is recorded as having been in its state forever:
    /// the panel opening on a finished ticket must not flash every row.
    pub fn observe(&mut self, scene: &Scene, now: Duration) {
        if !self.enabled {
            return;
        }
        for slot in scene.spins.iter().chain(scene.breathes.iter()) {
            match self.states.get(&slot.seed) {
                // Same state as last frame: nothing arrived, so the clock is
                // left alone.
                Some((tone, _)) if *tone == slot.tone => {}
                // A different state is an arrival: it starts now.
                Some(_) => {
                    self.states.insert(slot.seed, (slot.tone, now));
                }
                // Never seen before: it was already like this when the panel
                // opened, so it must not glow as if it just happened.
                None => {
                    self.states
                        .insert(slot.seed, (slot.tone, Duration::from_secs(86_400)));
                }
            }
        }
    }

    /// Repaint the scene's cells for `now`, on top of the still frame.
    ///
    /// Touches only colour and glyph: a cell the layout did not place is not
    /// found, and no position is ever computed here. That is what keeps the
    /// layout authoritative about *what* is on screen.
    pub fn decorate(
        &mut self,
        screen: &mut Screen,
        scene: &Scene,
        palette: &Palette,
        now: Duration,
    ) {
        if !self.enabled {
            return;
        }
        for slot in &scene.spins {
            let step = (now.as_millis() as u64 / SPIN_STEP.as_millis() as u64)
                .wrapping_add(slot.seed.wrapping_mul(3));
            let glyph = SPINNER[(step % SPINNER.len() as u64) as usize].to_string();
            for &(x, y) in &slot.points {
                screen.set_glyph(x, y, &glyph);
            }
        }

        for slot in &scene.breathes {
            let period = if slot.seed == SELECTION_SEED {
                BREATH_PERIOD_SELECTION
            } else {
                BREATH_PERIOD
            };
            let level =
                BREATH_FLOOR + (1.0 - BREATH_FLOOR) * breath(now, period, jitter(slot.seed));
            for &(x, y) in &slot.points {
                if let Some(rgb) = screen.fg(x, y) {
                    screen.set_fg(x, y, dimmed(rgb, level));
                }
            }
        }

        if let Some(ring) = &scene.ring {
            let count = ring.points.len().max(1) as f32;
            let travel = (now.as_secs_f32() / RING_PERIOD).fract();
            for (index, &(x, y)) in ring.points.iter().enumerate() {
                let around = index as f32 / count;
                let position = (around + travel).fract();
                // Sample the gradient with linear blending between stops, so the
                // border is a continuous ramp rather than five bands.
                let span = position * RING.len() as f32;
                let from = RING[(span as usize) % RING.len()];
                let to = RING[(span as usize + 1) % RING.len()];
                let rgb = mix(from.rgb(palette), to.rgb(palette), span.fract());
                screen.set_fg(x, y, rgb);
            }
        }
    }
}

/// How long a state change keeps the panel drawing.
const STATE_SETTLE: Duration = Duration::from_secs(3);

/// The seed used for the selection's own effects, so `decorate` can give the
/// selection a different breath period from the rows.
pub const SELECTION_SEED: u64 = u64::MAX;

/// The glyph at spinner step `step`, for tests and callers that need one frame.
pub fn spinner_glyph(step: u64) -> char {
    SPINNER[(step % SPINNER.len() as u64) as usize]
}

/// How many spinner frames exist.
pub fn spinner_frames() -> usize {
    SPINNER.len()
}

/// The starting colour of the ring, for tests.
pub fn ring_stop(index: usize) -> Tone {
    RING[index % RING.len()]
}

/// A slot with one point, seeded from a subject id.
pub fn slot_at(x: u16, y: u16, seed: u64, tone: Tone) -> Slot {
    Slot {
        points: vec![(x, y)],
        seed,
        tone,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Screen;
    use crate::workspace::{draw, AgentState, Composer, Tab, WaitKind, Workspace};

    fn palette() -> Palette {
        Palette::default()
    }

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn the_spinner_steps_every_eighty_milliseconds_and_wraps() {
        let workspace = sample();
        let mut screen = Screen::new(110, 35);
        let drawn = draw(&workspace, &palette(), &mut screen);
        // The spinner slot only: the sample scene also breathes and rings, and
        // those move continuously, so a whole-screen compare would conflate
        // three effects. The spinner's contract is about its own glyph.
        let (x, y) = drawn.scene.spins[0].points[0];
        let glyph_at = |motion: &mut Motion, ms: u64| {
            let mut frame = screen.clone();
            motion.decorate(&mut frame, &drawn.scene, &palette(), at(ms));
            frame
                .cell(x, y)
                .map(|cell| cell.ch.clone())
                .unwrap_or_default()
        };
        let mut motion = Motion::new();
        // One step per 80 ms: within a step nothing changes, across it does.
        assert_eq!(glyph_at(&mut motion, 0), glyph_at(&mut motion, 79));
        assert_ne!(glyph_at(&mut motion, 0), glyph_at(&mut motion, 80));
        // A full turn later it is back where it started.
        let step_ms = SPIN_STEP.as_millis() as u64;
        assert_eq!(
            glyph_at(&mut motion, 0),
            glyph_at(&mut motion, step_ms * spinner_frames() as u64)
        );
        // And every frame of the turn is distinct, or the spinner would look
        // like it is stuck for part of its cycle.
        let seen: std::collections::HashSet<String> = (0..spinner_frames())
            .map(|step| glyph_at(&mut motion, step as u64 * step_ms))
            .collect();
        assert_eq!(seen.len(), spinner_frames());
    }

    #[test]
    fn a_breath_stays_inside_its_range_and_moves() {
        let mut low = f32::MAX;
        let mut high = f32::MIN;
        for step in 0..100 {
            let level = breath(at(step * 40), BREATH_PERIOD, 0.0);
            assert!((0.0..=1.0).contains(&level), "{level}");
            low = low.min(level);
            high = high.max(level);
        }
        assert!(high - low > 0.5, "the wave must be visible: {low}..{high}");
    }

    #[test]
    fn a_breath_is_offset_by_its_seed() {
        // Otherwise every breathing row pulses together and the panel looks like
        // it is blinking rather than alive.
        assert_ne!(
            breath(at(300), BREATH_PERIOD, 0.0),
            breath(at(300), BREATH_PERIOD, 0.5)
        );
    }

    #[test]
    fn decay_fades_to_nothing_and_stops() {
        assert!((decay(0.0, 0.6) - 1.0).abs() < 1e-6);
        assert!(decay(0.6, 0.6) < 0.4);
        // Past six time-constants it is gone, not merely small: this is what
        // stops an arrival glow from keeping the frame loop alive forever.
        assert_eq!(decay(3.7, 0.6), 0.0);
        assert_eq!(decay(-1.0, 0.6), 0.0);
    }

    #[test]
    fn mix_and_dim_end_where_they_should() {
        assert_eq!(mix((0, 0, 0), (255, 255, 255), 0.0), (0, 0, 0));
        assert_eq!(mix((0, 0, 0), (255, 255, 255), 1.0), (255, 255, 255));
        assert_eq!(mix((10, 20, 30), (10, 20, 30), 0.5), (10, 20, 30));
        // The floor is what keeps a breathing selection visible.
        assert_eq!(dimmed((200, 100, 50), 1.0), (200, 100, 50));
        assert_eq!(dimmed((200, 100, 50), 0.0), (0, 0, 0));
    }

    #[test]
    fn jitter_is_deterministic_and_spread() {
        assert_eq!(jitter(7), jitter(7));
        let values: Vec<f32> = (0..32).map(jitter).collect();
        assert!(values.iter().all(|v| (0.0..1.0).contains(v)));
        let spread = values.iter().cloned().fold(f32::MIN, f32::max)
            - values.iter().cloned().fold(f32::MAX, f32::min);
        assert!(spread > 0.5, "seeds must not collapse to one phase");
    }

    #[test]
    fn a_still_motion_layer_changes_nothing() {
        // This is what the golden tests and `--no-anim` rely on.
        let workspace = sample();
        let mut screen = Screen::new(110, 35);
        let drawn = draw(&workspace, &palette(), &mut screen);
        let before = screen.clone();
        let mut motion = Motion::still();
        motion.decorate(&mut screen, &drawn.scene, &palette(), at(1234));
        assert_eq!(screen, before, "still means still");
        assert!(!motion.moving(&drawn.scene, at(1234)));
    }

    #[test]
    fn a_running_worker_spins_on_screen() {
        let workspace = sample();
        let mut screen = Screen::new(110, 35);
        let drawn = draw(&workspace, &palette(), &mut screen);
        assert!(
            !drawn.scene.spins.is_empty(),
            "a running row registers a spin"
        );

        let mut motion = Motion::new();
        let first = {
            let mut frame = screen.clone();
            motion.decorate(&mut frame, &drawn.scene, &palette(), at(0));
            frame
        };
        let later = {
            let mut frame = screen.clone();
            motion.decorate(&mut frame, &drawn.scene, &palette(), at(80 * 3));
            frame
        };
        assert_ne!(first, later, "the spinner must turn");
    }

    #[test]
    fn the_ring_walks_around_the_selected_box() {
        // The FLOW tab is where the selection ring lives; the ticket list
        // marks selection with a marker instead.
        let mut workspace = sample();
        workspace.tab = Tab::Flow;
        let mut screen = Screen::new(110, 35);
        let drawn = draw(&workspace, &palette(), &mut screen);
        let ring = drawn.scene.ring.as_ref().expect("a selection is shown");
        assert!(
            ring.points.len() > 8,
            "the whole border is walked: {}",
            ring.points.len()
        );

        let mut motion = Motion::new();
        let mut first = screen.clone();
        motion.decorate(&mut first, &drawn.scene, &palette(), at(0));
        let mut later = screen.clone();
        motion.decorate(&mut later, &drawn.scene, &palette(), at(1400));
        assert_ne!(first, later, "the ring must travel");
    }

    #[test]
    fn moving_is_true_while_a_worker_runs_and_false_when_nothing_can() {
        let workspace = sample();
        let mut screen = Screen::new(110, 35);
        let drawn = draw(&workspace, &palette(), &mut screen);
        let motion = Motion::new();
        assert!(motion.moving(&drawn.scene, at(0)));

        // An empty scene has nothing that can move, so the loop goes quiet.
        // `states` is empty too, which is the "everything settled" case.
        assert!(!motion.moving(&Scene::default(), at(0)));
    }

    #[test]
    fn a_waiting_ticket_keeps_the_panel_drawing() {
        // A question on screen is the panel asking for a person; freezing it
        // makes a stalled shell look like a working one.
        let mut workspace = sample();
        for agent in &mut workspace.agents {
            agent.state = AgentState::Waits(WaitKind::Answer);
        }
        let mut screen = Screen::new(110, 35);
        let drawn = draw(&workspace, &palette(), &mut screen);
        assert!(drawn.scene.spins.is_empty(), "nothing is running");
        assert!(!drawn.scene.breathes.is_empty(), "the waiting rows breathe");
        assert!(Motion::new().moving(&drawn.scene, at(0)));
    }

    fn sample() -> Workspace {
        Workspace {
            title: "auth-refresh".to_string(),
            goal: "Rotate tokens".to_string(),
            agents: vec![
                crate::workspace::AgentLine {
                    id: "tk-1".to_string(),
                    worker: "aish".to_string(),
                    retryable: false,
                    name: "api".to_string(),
                    state: AgentState::Waits(WaitKind::Answer),
                    needs_attention: true,
                    goal: String::new(),
                    activity: "Trust this folder?".to_string(),
                    elapsed: "1:03".to_string(),
                },
                crate::workspace::AgentLine {
                    id: "tk-2".to_string(),
                    worker: "claude".to_string(),
                    retryable: true,
                    name: "store".to_string(),
                    state: AgentState::Running,
                    needs_attention: false,
                    goal: String::new(),
                    activity: "claude opus".to_string(),
                    elapsed: "0:42".to_string(),
                },
            ],
            selected: 1,
            selected_id: Some("tk-2".to_string()),
            expanded: false,
            scroll: 0,
            confirm_stop: false,
            tab: Tab::Tickets,
            composer: Composer::Closed,
            ..Workspace::default()
        }
    }
}
