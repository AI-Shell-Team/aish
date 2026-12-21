//! Autonomous exploration: the supervisor's own suggestion to watch more
//! closely, raised on its own clock.
//!
//! The shipped signals answer "is the machine healthy at the thresholds we
//! guessed". This module is the plugin that notices a reading *sitting close to*
//! its line for several samples in a row and proposes a tighter line — one card,
//! one question, nothing installed until a person approves it.
//!
//! Five rules, each of which removes a way the plugin could go wrong:
//!
//! 1. **The evidence is only what the supervisor already owns.** A candidate is
//!    computed from the sampling history in [`crate::watch::WatchItem`] and from
//!    this module's own record of what it proposed and what was refused. No
//!    files are read, no commands are run, no worker text is consulted: a
//!    worker's prose never enters supervisor state, and the watch set is closed,
//!    so there is nothing text could be mapped onto anyway
//!    (the board's explore stage).
//! 2. **A proposal is a card, not an action.** [`crate::Supervisor::explore`]
//!    raises a `proposed_watch` decision; the monitor exists only after
//!    `decide(id, true)`. Until then the sampler has never heard of it.
//! 3. **Dedupe by identity.** A watch id that is on the board, awaiting an
//!    answer, or was proposed before is never proposed again.
//! 4. **A refusal is remembered.** A denied card, or an approved monitor the
//!    person later removed, blocks that line and every looser one of the same
//!    kind; only a strictly *stricter* line is ever asked again, because that is
//!    a different question ("catch this earlier than the one I turned down").
//! 5. **Silence while the board needs a person.** A new card is not raised while
//!    any ticket is waiting for an answer or a review, and at most
//!    [`ExplorePolicy::max_pending`] cards are open at once.
//!
//! Nothing here keeps a clock or a lock: the caller owns the pass loop and the
//! state lock, so "when" and "who may propose" stay in one place.

use crate::watch::{WatchItem, WatchKind, WatchOrigin, WatchSpec};

use std::collections::HashSet;

/// How many proposals the memory keeps.
pub const EXPLORE_KEEP: usize = 32;

/// How many refusals the memory keeps.
///
/// Bounded like every other log in the supervisor: the oldest refusal falls off
/// first, which only means the plugin may ask about it again much later.
pub const REFUSAL_KEEP: usize = 32;

/// The widest band the policy may open around a line, in the reading's unit.
///
/// A margin wider than half a percentage scale would put the whole range inside
/// the band and turn "approaching the line" into "anything at all", so the band
/// is also capped relative to the threshold by [`ExplorePolicy::margin_for`].
pub const MAX_MARGIN: f64 = 50.0;

/// When the plugin may propose, and how tight the line it proposes is.
///
/// Every field is a plain value so the config layer can build it field by field;
/// the crate itself never reads a config file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExplorePolicy {
    /// The master switch. `false` stops new proposals; nothing is removed.
    pub enabled: bool,
    /// Minimum seconds between two proposals. `0` means "every pass may
    /// propose", which only tests want.
    pub interval_secs: u64,
    /// How many proposal cards may be open at once.
    pub max_pending: usize,
    /// How many consecutive samples must sit in the band before it counts as a
    /// trend rather than a blip. Zero is read as one.
    pub recurrences: usize,
    /// How close to the line, in the reading's own unit, counts as
    /// "approaching": a disk at 90 counts a reading of 80 in with a margin of 10.
    pub margin_percent: f64,
    /// Whether a refusal blocks the same or a looser line. `false` forgets the
    /// answer on the next tick, for a person who wants the suggestion back.
    pub remember_refusals: bool,
}

impl Default for ExplorePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 600,
            max_pending: 1,
            recurrences: 3,
            margin_percent: 10.0,
            remember_refusals: true,
        }
    }
}

impl ExplorePolicy {
    /// The master switch in the off position.
    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Whether a proposal may be raised at `now`, given the last one.
    ///
    /// `0` for `last` means nothing has been proposed yet, which is always
    /// allowed; a clock that jumped backwards is allowed too, so a machine whose
    /// time was corrected does not stop watching for an hour.
    pub fn interval_elapsed(&self, last: u64, now: u64) -> bool {
        if last == 0 || now < last {
            return true;
        }
        now.saturating_sub(last) >= self.interval_secs
    }

    /// The band width for `limit`, in the reading's unit.
    ///
    /// Capped so the band never swallows the whole range: half a percentage
    /// threshold can be approached from below without the band reaching zero,
    /// and a `failed_units` line at zero has no band at all (nothing below it to
    /// approach).
    pub fn margin_for(&self, limit: f64) -> f64 {
        let margin = self.margin_percent.clamp(0.0, MAX_MARGIN);
        margin.min(limit.max(0.0))
    }
}

/// One proposal this plugin raised.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExploreRecord {
    /// The watch id the card asks about.
    pub id: String,
    /// The decision the card carries.
    pub decision: String,
    /// The proposed threshold, so a refusal comparison does not need the card.
    pub limit: f64,
    /// What it measures.
    #[serde(default)]
    pub kind: WatchKind,
    /// Unix seconds when it was raised.
    pub at: u64,
}

/// A line the person said no to.
///
/// Kept separately from the decision log because a card is trimmed once the log
/// is full while the refusal has to outlive it: "I already said no" must not
/// depend on how many approvals have happened since.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExploreRefusal {
    /// The watch id that was refused (or the monitor that was removed).
    pub id: String,
    /// What it measured, so a new proposal of a different kind is unaffected.
    #[serde(default)]
    pub kind: WatchKind,
    /// The threshold that was turned down.
    pub limit: f64,
    /// Whether a high reading was the problem, i.e. which direction counts as
    /// looser.
    #[serde(default)]
    pub above_is_bad: bool,
    /// Unix seconds of the refusal.
    pub at: u64,
}

/// What the plugin remembers across restarts.
///
/// Three separate facts, and they are separate because they answer different
/// questions: `proposals` is dedupe ("did I already ask this"), `refusals` is
/// the person's answer ("stop asking"), and `removed` is the person's edit of the
/// shipped board ("do not put this default back").
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExploreMemory {
    /// Proposals raised, oldest first, capped at [`EXPLORE_KEEP`].
    #[serde(default)]
    pub proposals: Vec<ExploreRecord>,
    /// Lines the person refused, oldest first, capped at [`REFUSAL_KEEP`].
    #[serde(default)]
    pub refusals: Vec<ExploreRefusal>,
    /// Default watch ids a person removed; the daemon must not reseed them.
    #[serde(default)]
    pub removed: Vec<String>,
    /// Unix seconds of the last proposal, or `0` when there has been none.
    #[serde(default)]
    pub last_at: u64,
}

impl ExploreMemory {
    /// Whether there is nothing worth persisting.
    pub fn is_empty(&self) -> bool {
        self.proposals.is_empty() && self.refusals.is_empty() && self.removed.is_empty()
    }

    /// Record a raised proposal.
    pub fn record_proposal(
        &mut self,
        id: impl Into<String>,
        decision: impl Into<String>,
        kind: WatchKind,
        limit: f64,
        at: u64,
    ) {
        self.proposals.push(ExploreRecord {
            id: id.into(),
            decision: decision.into(),
            limit,
            kind,
            at,
        });
        trim(&mut self.proposals, EXPLORE_KEEP);
    }

    /// Record a refusal, replacing an older refusal of the same id.
    pub fn record_refusal(
        &mut self,
        id: impl Into<String>,
        kind: WatchKind,
        limit: f64,
        above_is_bad: bool,
        at: u64,
    ) {
        let id = id.into();
        self.refusals.retain(|refusal| refusal.id != id);
        self.refusals.push(ExploreRefusal {
            id,
            kind,
            limit,
            above_is_bad,
            at,
        });
        trim(&mut self.refusals, REFUSAL_KEEP);
    }

    /// Forget everything said about `id`: a person who enables a monitor by hand
    /// has overruled the earlier refusal and the earlier removal.
    pub fn forget(&mut self, id: &str) {
        self.refusals.retain(|refusal| refusal.id != id);
        self.removed.retain(|removed| removed != id);
    }

    /// Remember that the person removed a shipped signal.
    pub fn mark_removed(&mut self, id: &str) {
        if !self.was_removed(id) {
            self.removed.push(id.to_string());
            trim(&mut self.removed, EXPLORE_KEEP);
        }
    }

    /// Whether a shipped signal was removed by hand.
    pub fn was_removed(&self, id: &str) -> bool {
        self.removed.iter().any(|removed| removed == id)
    }

    /// Whether `id` was already proposed.
    pub fn was_proposed(&self, id: &str) -> bool {
        self.proposals.iter().any(|record| record.id == id)
    }

    /// Whether proposing `spec` would repeat a line the person turned down.
    ///
    /// Same id, or a threshold at least as loose as the refused one: asking for
    /// a gentler line right after a refusal is the same question twice. A
    /// *stricter* line is a new question and may be asked.
    pub fn blocks(&self, spec: &WatchSpec) -> bool {
        let above = spec.above_is_bad_or_kind();
        self.refusals.iter().any(|refusal| {
            if refusal.id == spec.id {
                return true;
            }
            if refusal.kind != spec.kind {
                return false;
            }
            if above {
                spec.limit >= refusal.limit
            } else {
                spec.limit <= refusal.limit
            }
        })
    }
}

/// The plugin's switch as the daemon holds it: the configured policy plus a
/// runtime toggle.
///
/// Two readers need one answer — the pass loop decides whether to propose, and
/// the View projection reports whether the plugin is on — and a person may want
/// it quieter *now* without editing a config file and restarting. So the
/// configured policy is kept as the ceiling and a person's runtime switch can
/// only narrow it: turning the plugin back on after the config said `false`
/// would mean the file no longer describes the daemon.
#[derive(Debug)]
pub struct ExploreControls {
    /// What the config asked for.
    configured: ExplorePolicy,
    /// Whether a person has switched proposals off for this daemon's lifetime.
    /// Not persisted: the file is the durable switch.
    enabled: std::sync::atomic::AtomicBool,
}

impl ExploreControls {
    /// Controls for a configured policy.
    pub fn new(configured: ExplorePolicy) -> Self {
        Self {
            configured,
            enabled: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The policy in force right now.
    pub fn policy(&self) -> ExplorePolicy {
        let mut policy = self.configured;
        if !self.enabled.load(std::sync::atomic::Ordering::Relaxed) {
            policy.enabled = false;
        }
        policy
    }

    /// Whether the plugin may propose right now.
    pub fn enabled(&self) -> bool {
        self.policy().enabled
    }

    /// Set the runtime switch; returns whether the plugin is on afterwards.
    pub fn set_enabled(&self, enabled: bool) -> bool {
        self.enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        self.enabled()
    }

    /// The configured policy, ignoring the runtime switch.
    pub fn configured(&self) -> ExplorePolicy {
        self.configured
    }
}

/// A proposal ready to become a card.
#[derive(Debug, Clone, PartialEq)]
pub struct ExploreCandidate {
    /// The monitor the card asks about, already validated by construction.
    pub spec: WatchSpec,
    /// One line of evidence, in the supervisor's voice.
    pub why: String,
}

/// Pick the next monitor to suggest, if any.
///
/// `watch` is the board's current rows (the sampler's own readings), `pending`
/// the ids of cards already waiting for an answer, and `memory` what this plugin
/// has already asked and been told. The first qualifying row in board order wins,
/// so the proposal is stable across passes rather than cycling.
pub fn candidate(
    watch: &[WatchItem],
    pending: &HashSet<String>,
    memory: &ExploreMemory,
    policy: &ExplorePolicy,
) -> Option<ExploreCandidate> {
    if !policy.enabled {
        return None;
    }
    let needed = policy.recurrences.max(1);
    let installed_ids: HashSet<&str> = watch.iter().map(|item| item.id.as_str()).collect();
    for item in watch {
        // A machine signal only: a watch a person owns is their threshold, and
        // the plugin does not second-guess it. A custom probe is also never
        // auto-tightened: deriving a command spec would drop the command, and
        // the plugin should not manufacture new probes.
        if item.origin != WatchOrigin::Default || item.kind == WatchKind::Command {
            continue;
        }
        let window = match item.history.len().checked_sub(needed) {
            Some(start) => &item.history[start..],
            None => continue,
        };
        if !window
            .iter()
            .all(|value| approaching(*value, item.limit, item.above_is_bad, policy))
        {
            continue;
        }
        let Some(limit) = tighter_limit(window, item.limit, item.above_is_bad) else {
            continue;
        };
        // The id is derived from the signal being tightened (`disk` →
        // `disk-early-86`), so "this is a proposal about that row" is visible in
        // the key a person, a test and the store all address it by. Two signals
        // of one kind keep distinct ids, and a refusal is still matched by kind
        // and threshold rather than by id (`ExploreMemory::blocks`).
        let spec = WatchSpec::for_kind(
            format!("{}-early-{}", item.id, number(limit)),
            early_name(&item.name),
            item.kind,
            limit,
        );
        if spec.validate().is_err() {
            continue;
        }
        if installed_ids.contains(spec.id.as_str()) || pending.contains(&spec.id) {
            continue;
        }
        if memory.was_proposed(&spec.id) || (policy.remember_refusals && memory.blocks(&spec)) {
            continue;
        }
        return Some(ExploreCandidate {
            why: why_for(item, &spec, window),
            spec,
        });
    }
    None
}

/// Whether one sample sits in the band just short of the line.
///
/// A reading already past the line is *not* approaching: the person has been
/// told about it by the sampler, and a second, tighter line would only mean two
/// alarms for one problem.
fn approaching(value: f64, limit: f64, above_is_bad: bool, policy: &ExplorePolicy) -> bool {
    let margin = policy.margin_for(limit);
    if above_is_bad {
        value < limit && value >= limit - margin
    } else {
        value > limit && value <= limit + margin
    }
}

/// The line the plugin suggests for a window that sits in the band.
///
/// The whole-window extreme, rounded outward to a tenth: for a high-is-bad signal
/// the ceiling of the highest reading (so crossing the new line means "worse than
/// anything observed so far"), for a low-is-bad one the floor of the lowest.
/// Rounding outward is what keeps the proposed line on the safe side of every
/// sample it was derived from — a line the very evidence already breaches would
/// alarm on the first sampling pass. `None` when rounding leaves nothing tighter
/// than the line the person already has.
fn tighter_limit(window: &[f64], limit: f64, above_is_bad: bool) -> Option<f64> {
    if window.is_empty() {
        return None;
    }
    let tenth = |value: f64, up: bool| {
        let scaled = value * 10.0;
        let rounded = if up { scaled.ceil() } else { scaled.floor() };
        (rounded / 10.0).clamp(0.0, 1_000.0)
    };
    if above_is_bad {
        let peak = window.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let proposed = tenth(peak, true);
        (proposed < limit && proposed.is_finite()).then_some(proposed)
    } else {
        let trough = window.iter().copied().fold(f64::INFINITY, f64::min);
        let proposed = tenth(trough, false);
        (proposed > limit && proposed.is_finite()).then_some(proposed)
    }
}

/// `disk /` → `disk / early`, bounded so the name stays one row of the pane.
///
/// The suffix is the whole point of the row: the same signal exists already, so
/// the name has to say "this one goes off earlier". A name that would exceed
/// [`crate::watch::MAX_NAME_CHARS`] is cut first, because a proposal that fails
/// validation would be dropped silently.
fn early_name(name: &str) -> String {
    const SUFFIX: &str = " early";
    let room = crate::watch::MAX_NAME_CHARS.saturating_sub(SUFFIX.len());
    let mut cut: String = name.trim().chars().take(room).collect();
    cut.push_str(SUFFIX);
    cut
}

/// `90.0` → `"90"`, `86.5` → `"86.5"`: the id carries the line as displayed.
fn number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// The evidence line the card shows.
///
/// One sentence: what was read, over how many samples, that none of it crossed
/// the line, and therefore what line the plugin suggests. Bounded by construction
/// (the window is at most [`crate::watch::WATCH_HISTORY`] samples) so a card never
/// has to be truncated.
fn why_for(item: &WatchItem, spec: &WatchSpec, window: &[f64]) -> String {
    let readings: Vec<String> = window.iter().map(|value| render(*value)).collect();
    format!(
        "{} 最近 {} 次采样 {}，均未越界但持续贴近阈值 {}；建议提前到 {}",
        item.name,
        window.len(),
        readings.join(", "),
        item.display_limit(),
        spec.describe_limit(),
    )
}

/// One reading rendered the way the pane shows it (`33%`, `0.8`).
fn render(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// Keep a memory vector bounded, oldest first.
fn trim<T>(items: &mut Vec<T>, keep: usize) {
    let excess = items.len().saturating_sub(keep);
    if excess > 0 {
        items.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::WatchOrigin;

    fn disk(history: &[f64]) -> WatchItem {
        let spec = WatchSpec::for_kind("disk", "disk /", WatchKind::Disk, 90.0);
        let mut item = WatchItem::sample(&spec, history[0], 1);
        for value in &history[1..] {
            item.push_sample(*value);
        }
        item
    }

    fn mem(history: &[f64]) -> WatchItem {
        let spec = WatchSpec::for_kind("mem", "mem free", WatchKind::Memory, 10.0);
        let mut item = WatchItem::sample(&spec, history[0], 1);
        for value in &history[1..] {
            item.push_sample(*value);
        }
        item
    }

    fn policy() -> ExplorePolicy {
        ExplorePolicy {
            recurrences: 2,
            margin_percent: 10.0,
            ..ExplorePolicy::default()
        }
    }

    #[test]
    fn a_sustained_approach_to_a_high_line_is_proposed_with_the_peak_as_the_new_line() {
        let watch = vec![disk(&[70.0, 84.0, 86.5])];
        let candidate = candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy(),
        )
        .expect("84 and 86.5 both sit within 10 of 90");
        assert_eq!(candidate.spec.id, "disk-early-86.5");
        assert_eq!(candidate.spec.kind, WatchKind::Disk);
        assert_eq!(candidate.spec.limit, 86.5);
        // The kind decides the direction, so a proposal cannot invert a signal.
        assert!(candidate.spec.above_is_bad_or_kind());
        assert_eq!(candidate.spec.unit_or_kind(), "%");
        assert!(candidate.spec.validate().is_ok());
        assert!(
            candidate.why.contains("86.5") && candidate.why.contains("90%"),
            "{}",
            candidate.why
        );
        // The proposal is a definition only: it carries no reading.
        assert_eq!(candidate.spec.name, "disk / early");
    }

    #[test]
    fn the_proposed_line_is_never_below_its_own_evidence() {
        // Rounding outward is what keeps the new line from alarming on the very
        // samples that justified it.
        let watch = vec![disk(&[84.4, 86.42])];
        let candidate = candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy(),
        )
        .expect("both readings are within 10 of 90");
        assert_eq!(candidate.spec.limit, 86.5);
        assert!(
            candidate.spec.limit > 86.42,
            "an already-breached line would fire immediately"
        );
    }

    #[test]
    fn a_reading_past_the_line_is_not_approaching() {
        // Already reported by the sampler; a tighter line would double the alarm.
        let watch = vec![disk(&[91.0, 92.0])];
        assert!(candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy()
        )
        .is_none());
    }

    #[test]
    fn a_single_blip_is_not_a_trend() {
        let watch = vec![disk(&[40.0, 87.0, 40.0])];
        assert!(
            candidate(
                &watch,
                &HashSet::new(),
                &ExploreMemory::default(),
                &policy()
            )
            .is_none(),
            "the last `recurrences` samples must all sit in the band"
        );
    }

    #[test]
    fn too_little_history_proposes_nothing() {
        let watch = vec![disk(&[88.0])];
        assert!(candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy()
        )
        .is_none());
    }

    #[test]
    fn a_low_is_bad_signal_is_proposed_from_the_trough_upwards() {
        let watch = vec![mem(&[30.0, 14.0, 12.5])];
        let candidate = candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy(),
        )
        .expect("12.5 is within 10 of 10");
        assert_eq!(candidate.spec.id, "mem-early-12.5");
        assert_eq!(candidate.spec.limit, 12.5);
        assert_eq!(candidate.spec.name, "mem free early");
        assert!(
            !candidate.spec.above_is_bad_or_kind(),
            "free memory is still `below is bad` after tightening"
        );
    }

    #[test]
    fn a_zero_line_has_no_band_to_approach_from() {
        // `failed_units` opens at 0; nothing is below it, so no tighter line
        // exists and the plugin stays quiet instead of inventing one.
        let spec = WatchSpec::for_kind("units", "units failed", WatchKind::FailedUnits, 0.0);
        let mut item = WatchItem::sample(&spec, 0.0, 1);
        item.push_sample(0.0);
        item.push_sample(0.0);
        assert_eq!(item.history.len(), 3, "enough history for the window");
        let watch = vec![item];
        assert!(candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy()
        )
        .is_none());
    }

    #[test]
    fn a_watch_a_person_owns_is_never_second_guessed() {
        let mut item = disk(&[84.0, 86.0]);
        item.origin = WatchOrigin::Proposed;
        let watch = vec![item];
        assert!(candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy()
        )
        .is_none());
    }

    #[test]
    fn an_approved_or_pending_or_already_proposed_id_is_never_repeated() {
        let watch = vec![disk(&[84.0, 86.0])];
        let mut pending = HashSet::new();
        pending.insert("disk-early-86".to_string());
        assert!(candidate(&watch, &pending, &ExploreMemory::default(), &policy()).is_none());

        let mut memory = ExploreMemory::default();
        memory.record_proposal("disk-early-86", "d-1", WatchKind::Disk, 86.0, 5);
        assert!(candidate(&watch, &HashSet::new(), &memory, &policy()).is_none());

        // The monitor itself on the board is the strongest dedupe.
        let mut installed = disk(&[84.0, 86.0]);
        installed.id = "disk-early-86".to_string();
        installed.origin = WatchOrigin::Proposed;
        let watch = vec![disk(&[84.0, 86.0]), installed];
        assert!(candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy()
        )
        .is_none());
    }

    #[test]
    fn a_long_name_is_shortened_so_the_proposal_still_validates() {
        let long = "x".repeat(crate::watch::MAX_NAME_CHARS + 10);
        let name = early_name(&long);
        assert_eq!(name.chars().count(), crate::watch::MAX_NAME_CHARS);
        assert!(name.ends_with(" early"));
        let spec = WatchSpec::for_kind("disk", name, WatchKind::Disk, 88.0);
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn two_signals_of_one_kind_keep_distinct_proposal_ids() {
        let root = WatchSpec::for_kind("disk", "disk /", WatchKind::Disk, 90.0);
        let work = WatchSpec::for_kind("workdisk", "work disk", WatchKind::WorkDisk, 90.0);
        let mut first = WatchItem::sample(&root, 84.0, 1);
        first.push_sample(86.0);
        let mut second = WatchItem::sample(&work, 84.0, 1);
        second.push_sample(86.0);
        let watch = vec![first, second];
        let candidate = candidate(
            &watch,
            &HashSet::new(),
            &ExploreMemory::default(),
            &policy(),
        )
        .expect("the first row qualifies");
        assert_eq!(candidate.spec.id, "disk-early-86");
        assert!(watch.iter().all(|item| item.id != candidate.spec.id));
    }

    #[test]
    fn a_refusal_blocks_the_same_and_every_looser_line_but_not_a_stricter_one() {
        let mut memory = ExploreMemory::default();
        memory.record_refusal("disk-early-88", WatchKind::Disk, 88.0, true, 5);

        let refused = WatchSpec::for_kind("disk-early-88", "disk early", WatchKind::Disk, 88.0);
        assert!(memory.blocks(&refused), "the same line stays refused");
        let looser = WatchSpec::for_kind("disk-early-89", "disk early", WatchKind::Disk, 89.0);
        assert!(
            memory.blocks(&looser),
            "a gentler line is the same question"
        );
        let stricter = WatchSpec::for_kind("disk-early-82", "disk early", WatchKind::Disk, 82.0);
        assert!(
            !memory.blocks(&stricter),
            "a stricter line is a new question"
        );

        // A different kind is unaffected by a disk refusal.
        let other = WatchSpec::for_kind("load-early-8", "load early", WatchKind::Load, 8.0);
        assert!(!memory.blocks(&other));
    }

    #[test]
    fn a_low_is_bad_refusal_blocks_looser_lines_in_its_own_direction() {
        let mut memory = ExploreMemory::default();
        memory.record_refusal("mem-early-20", WatchKind::Memory, 20.0, false, 5);
        let same = WatchSpec::for_kind("mem-early-20", "mem free early", WatchKind::Memory, 20.0);
        assert!(memory.blocks(&same));
        let looser = WatchSpec::for_kind("mem-early-18", "mem free early", WatchKind::Memory, 18.0);
        assert!(
            memory.blocks(&looser),
            "18 alerts later than 20, so it is looser"
        );
        let stricter =
            WatchSpec::for_kind("mem-early-25", "mem free early", WatchKind::Memory, 25.0);
        assert!(!memory.blocks(&stricter));
    }

    #[test]
    fn a_refused_proposal_is_not_re_raised_from_the_same_history() {
        let watch = vec![disk(&[84.0, 86.0])];
        let mut memory = ExploreMemory::default();
        memory.record_refusal("disk-early-86", WatchKind::Disk, 86.0, true, 9);
        assert!(candidate(&watch, &HashSet::new(), &memory, &policy()).is_none());
    }

    #[test]
    fn the_interval_is_a_rate_limit_and_a_backwards_clock_still_allows() {
        let policy = ExplorePolicy {
            interval_secs: 600,
            ..ExplorePolicy::default()
        };
        assert!(policy.interval_elapsed(0, 1_000));
        assert!(!policy.interval_elapsed(1_000, 1_100));
        assert!(policy.interval_elapsed(1_000, 1_600));
        assert!(
            policy.interval_elapsed(1_000, 900),
            "a clock jump must not park the plugin"
        );
        assert!(ExplorePolicy {
            interval_secs: 0,
            ..ExplorePolicy::default()
        }
        .interval_elapsed(5, 5));
    }

    #[test]
    fn a_disabled_policy_proposes_nothing() {
        let watch = vec![disk(&[84.0, 86.0])];
        let policy = ExplorePolicy {
            enabled: false,
            ..policy()
        };
        assert!(candidate(&watch, &HashSet::new(), &ExploreMemory::default(), &policy).is_none());
    }

    #[test]
    fn the_margin_never_swallows_the_whole_scale() {
        let policy = ExplorePolicy {
            margin_percent: 100.0,
            ..ExplorePolicy::default()
        };
        // Capped at MAX_MARGIN and then at the line itself.
        assert_eq!(policy.margin_for(90.0), MAX_MARGIN.min(90.0));
        assert_eq!(policy.margin_for(0.0), 0.0);
        assert_eq!(policy.margin_for(4.0), 4.0);
        let wide = ExplorePolicy {
            margin_percent: 50.0,
            ..ExplorePolicy::default()
        };
        assert_eq!(wide.margin_for(30.0), 30.0);
    }

    #[test]
    fn the_memory_is_bounded_and_forgets_on_request() {
        let mut memory = ExploreMemory::default();
        for index in 0..EXPLORE_KEEP + 4 {
            memory.record_proposal(
                format!("w-{index}"),
                format!("d-{index}"),
                WatchKind::Disk,
                80.0,
                index as u64,
            );
        }
        assert_eq!(memory.proposals.len(), EXPLORE_KEEP);
        assert_eq!(memory.proposals.first().map(|r| r.id.as_str()), Some("w-4"));

        memory.mark_removed("disk");
        assert!(memory.was_removed("disk"));
        assert!(!memory.was_removed("load"));
        memory.record_refusal("disk", WatchKind::Disk, 80.0, true, 8);
        assert!(!memory.is_empty());

        // Enabling it by hand overrules both the refusal and the removal.
        memory.forget("disk");
        assert!(!memory.was_removed("disk"));
        assert!(!memory.blocks(&WatchSpec::for_kind(
            "disk",
            "disk /",
            WatchKind::Disk,
            90.0
        )));
    }

    #[test]
    fn the_runtime_switch_can_only_narrow_the_configured_policy() {
        let controls = ExploreControls::new(ExplorePolicy::default());
        assert!(controls.enabled());
        assert!(!controls.set_enabled(false), "off means off");
        assert!(!controls.enabled());
        assert!(controls.set_enabled(true), "and it can be turned back on");

        // A config that says off is the ceiling: the runtime switch may not
        // override the file.
        let controls = ExploreControls::new(ExplorePolicy::off());
        assert!(!controls.enabled());
        assert!(!controls.set_enabled(true));
        assert!(!controls.policy().enabled);
        assert!(
            controls.configured().interval_secs == ExplorePolicy::default().interval_secs,
            "the other knobs are still the configured ones"
        );
    }

    #[test]
    fn a_refusal_replaces_an_earlier_refusal_of_the_same_id() {
        let mut memory = ExploreMemory::default();
        memory.record_refusal("disk-early-86", WatchKind::Disk, 86.0, true, 1);
        memory.record_refusal("disk-early-86", WatchKind::Disk, 86.0, true, 2);
        assert_eq!(memory.refusals.len(), 1);
        assert_eq!(memory.refusals[0].at, 2);
    }
}
