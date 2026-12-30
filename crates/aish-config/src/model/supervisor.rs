use serde::{Deserialize, Serialize};

use super::default_true;
use super::proactive::SupervisorProactiveConfig;

/// How the supervisor process is hosted (the `supervisor:` section).
///
/// Every field carries a serde default, so a config written by an older binary
/// (only `mode`) still loads: the watchdog knobs are additive.
// No `Eq`: `explore.margin_percent` is an `f64`. No `Copy`: the watch
// section carries a list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorConfig {
    /// Master switch for the whole supervisor feature. Default: `true`.
    ///
    /// `false` turns everything off in one place: no daemon is spawned, no
    /// ticket is dispatched, the board refuses to open with a hint, and
    /// scheduled timers never fire. PTY, REPL and every other feature are
    /// untouched. Read through [`crate::model::ConfigModel::supervisor_enabled`]
    /// so every caller agrees on one decision point.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `auto` (default): try the resident daemon, fall back to in-process.
    /// `daemon`: require the daemon; fail closed with a warning.
    /// `local`: never spawn one; the supervisor lives in this shell.
    pub mode: SupervisorMode,
    /// Seconds a working ticket may go without progress before the watchdog
    /// stops its worker and re-dispatches the ticket. `0` disables the check.
    /// Default: 300.
    #[serde(default = "default_stall_timeout_secs")]
    pub stall_timeout_secs: u64,
    /// How many stalls a ticket survives before it is failed and handed to a
    /// person. Default: 2.
    ///
    /// One budget for both re-dispatch paths: the watchdog's stall retry and
    /// the automatic retry of a reviewed failure.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u8,
    /// Seconds to wait after a failed attempt before it is re-dispatched; each
    /// further attempt doubles it, up to 300 s. `0` re-dispatches immediately.
    /// Default: 5.
    #[serde(default = "default_retry_backoff_secs")]
    pub retry_backoff_secs: u64,
    /// Model turns one worker turn may spend before it is reported as
    /// incomplete. Default: [`DEFAULT_SUPERVISOR_MAX_TURNS`] (60).
    ///
    /// A worker runs unattended, so this is the only thing between a task and
    /// an unbounded token bill. It is the stopping point for a *runaway* loop,
    /// not a target: the watchdog, the wall-clock turn budget and cancellation
    /// are what bound a genuinely stuck turn.
    ///
    /// One number for every worker rung — the `aish --exec` child, the
    /// in-process loop and the CLI's `--exec` default — so a ticket gets the
    /// same budget whichever rung runs it. `0` is treated as the default: a
    /// zero-turn worker could never run, which is not a policy anyone means.
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    /// The autonomous exploration plugin: whether the daemon may suggest an
    /// extra monitor on its own, and how often it may ask.
    ///
    /// The shipped signals in `supervisor_watch::default_specs` are unaffected:
    /// they are seeded by the sampler whether this plugin is on or off.
    #[serde(default)]
    pub explore: SupervisorExploreConfig,
    /// Who approves a worker's risky tool calls. HIGH is always a person's.
    #[serde(default)]
    pub autonomy: SupervisorAutonomy,
    /// Whether an external coding agent may run its own executable tools
    /// (`task`, `bash`, `eval`). Default: true.
    ///
    /// These processes have no channel back to the approval gate, so their
    /// authority is decided in argv before they start. `true` launches them
    /// with the same toolset a person gets by opening the agent themselves
    /// (omp: `--approval-mode yolo`, claude: bypass, codex: full access);
    /// `false` keeps them to read/write and refuses commands. Only
    /// `supervisor.autonomy: auto` consults this key.
    #[serde(default = "default_true")]
    pub worker_exec: bool,
    /// Edits to the monitors the daemon samples (the `supervisor.watch`
    /// section). Empty keeps the shipped signals exactly as they are.
    ///
    /// Skipped when empty so the migration does not write an empty section into
    /// every existing config: the shipped set is the default, and a file that
    /// never mentioned monitors should keep not mentioning them.
    #[serde(default, skip_serializing_if = "SupervisorWatchConfig::is_default")]
    pub watch: SupervisorWatchConfig,
    /// Whether the resident daemon runs the autonomous review round itself.
    /// Default: true.
    ///
    /// Reviewing finished cards was the panel's job, which meant a ready ticket
    /// sat on `person/review` forever whenever nobody had the board open. The
    /// daemon is the process that owns the tickets, so it is the one that has to
    /// read the card and end or hand back the work. `false` restores the old
    /// behaviour: finished cards wait for a person.
    ///
    /// `supervisor.autonomy: off` disables the round too — that setting already
    /// means "nothing acts without a person", and a review is an act.
    #[serde(default = "default_true")]
    pub auto_review: bool,
    /// Proactive supervisor behavior: off, shadow, or active with per-category
    /// caps. Default: active, with watch monitoring and its slow judge enabled.
    #[serde(default)]
    pub proactive: SupervisorProactiveConfig,
}

/// The exploration plugin (`supervisor.explore`).
///
/// Off by one key: `enabled: false` stops new suggestions immediately and
/// changes nothing else — no monitor is removed and no reading stops. Every
/// field is a plain number so a hand-written config is a one-liner.
// No `Eq`: `margin_percent` is an `f64`, like every threshold in this file.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorExploreConfig {
    /// Whether the plugin may raise new proposal cards. Default: true.
    ///
    /// A proposal is a card and nothing more: the monitor it describes is
    /// installed only when a person approves it.
    pub enabled: bool,
    /// Minimum seconds between two proposals, so a daemon cannot fill the
    /// conversation with suggestions. Default: 600.
    pub interval_secs: u64,
    /// How many proposal cards may be open at once. Default: 1.
    pub max_pending: usize,
    /// Consecutive samples that must sit close to a line before it counts as a
    /// trend rather than a blip. Default: 3.
    pub recurrences: usize,
    /// How close to a line counts as "approaching", in whole percent of the
    /// reading's own scale (a disk line at 90 counts readings from 80 up with a
    /// margin of 10). Default: 10, capped at 50.
    pub margin_percent: u8,
    /// A refusal blocks re-proposing the same or a looser line. A line the
    /// person asked to be told about again is asked again, so this is the only
    /// permanent memory the plugin keeps. Default: true.
    pub remember_refusals: bool,
}

impl Default for SupervisorExploreConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 600,
            max_pending: 1,
            recurrences: 3,
            margin_percent: 10,
            remember_refusals: true,
        }
    }
}

impl SupervisorExploreConfig {
    /// The plugin's master switch in the off position.
    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// Edits to the monitors the daemon samples (the `supervisor.watch` section).
///
/// The shipped signals are the default and stay on: this section is how a
/// person changes their thresholds, adds a monitor of their own, or switches a
/// shipped one off. An empty section keeps the shipped set exactly as it is.
///
/// The built-in readings stay a closed set, but an entry may add a
/// `kind: command` probe for anything else (an HTTP status code, a service's
/// own health number). A command monitor is explicit config, bounded in length
/// and cadence, and bounded per sample by a timeout; the supervisor can propose
/// one only as an approval card.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorWatchConfig {
    /// Per-monitor edits, applied after the shipped set.
    pub items: Vec<SupervisorWatchItemConfig>,
}

impl SupervisorWatchConfig {
    /// Whether this section changes anything.
    ///
    /// Used to keep the section out of a migrated file: an empty edit list is
    /// the shipped board, and writing `watch: {items: []}` into every config
    /// would suggest there is something to configure.
    pub fn is_default(&self) -> bool {
        self.items.is_empty()
    }
}

/// One entry in `supervisor.watch.items`.
///
/// Every field but `id` is optional, so a one-line edit of a shipped signal is
/// just its threshold (`- { id: disk, limit: 95 }`): what the entry omits is
/// taken from the shipped signal with the same id. An entry whose id is not
/// shipped must name a `kind` and a `limit`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorWatchItemConfig {
    /// Stable id; also the key the board and the store use.
    pub id: String,
    /// Whether the monitor is sampled. Default: true.
    ///
    /// `false` switches the monitor off. For a shipped signal that is how a
    /// person deletes it for good: the daemon removes the row on every start
    /// instead of reseeding it, and dropping this entry brings it back.
    pub enabled: bool,
    /// Short name, as the panel shows it. Default: the shipped name, else the
    /// id.
    pub name: Option<String>,
    /// What it measures: `disk`, `load`, `memory`, `failed_units`,
    /// `command_failures`, `work_disk` or `command`. Default: the shipped kind.
    pub kind: Option<String>,
    /// The threshold, in the reading's own unit. Default: the shipped limit.
    pub limit: Option<f64>,
    /// Unit suffix for a custom signal (for example `%`, `MB`, `ms`, `s`).
    /// Default: the kind's own unit.
    pub unit: Option<String>,
    /// Whether crossing upward is the problem; false means lower is worse.
    /// Default: the shipped or kind's own direction.
    pub above_is_bad: Option<bool>,
    /// Shell command for `kind: command`; stdout's first whitespace token must
    /// be a finite number.
    pub command: Option<String>,
    /// Seconds between samples for `kind: command` (5..=86400, default 30).
    pub interval_secs: Option<u64>,
    /// Panel ordering weight: higher appears first (-100..=100).
    pub priority: Option<i32>,
}

impl Default for SupervisorWatchItemConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            name: None,
            kind: None,
            limit: None,
            unit: None,
            above_is_bad: None,
            command: None,
            interval_secs: None,
            priority: None,
        }
    }
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: SupervisorMode::default(),
            stall_timeout_secs: default_stall_timeout_secs(),
            max_attempts: default_max_attempts(),
            retry_backoff_secs: default_retry_backoff_secs(),
            max_turns: default_max_turns(),
            explore: SupervisorExploreConfig::default(),
            autonomy: SupervisorAutonomy::default(),
            worker_exec: true,
            watch: SupervisorWatchConfig::default(),
            auto_review: true,
            proactive: SupervisorProactiveConfig::default(),
        }
    }
}

impl SupervisorConfig {
    /// The default: `auto`.
    pub fn mode(&self) -> SupervisorMode {
        self.mode
    }

    /// Whether the supervisor feature runs at all. The single decision point:
    /// daemon spawn paths, the board and the shell all read this instead of
    /// re-reading the field, so a future policy change lands in one place.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The stall timeout as a duration. `0` means "never reap".
    pub fn stall_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.stall_timeout_secs)
    }
}

/// Who approves a worker's risky tool calls (the `supervisor.autonomy` key).
///
/// The three settings differ only in what happens to the middle of the risk
/// ladder; HIGH is always a person's, because no configuration may turn
/// "destructive" into an automatic approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorAutonomy {
    /// LOW/MEDIUM auto-approved (the supervisor is trusted to act), HIGH asks.
    /// Default: this is what "supervisor 自主执行" means.
    #[default]
    Auto,
    /// Every tier becomes a card. For a person who wants to see the supervisor
    /// think before it acts.
    Ask,
    /// LOW/MEDIUM are refused outright (not asked), HIGH asks. For an
    /// unattended machine where nothing may run without a person, but where a
    /// forgotten card must not leave a worker blocked for the whole timeout.
    Off,
}

impl SupervisorAutonomy {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            SupervisorAutonomy::Auto => "auto",
            SupervisorAutonomy::Ask => "ask",
            SupervisorAutonomy::Off => "off",
        }
    }
}

impl std::str::FromStr for SupervisorAutonomy {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(SupervisorAutonomy::Auto),
            "ask" => Ok(SupervisorAutonomy::Ask),
            "off" => Ok(SupervisorAutonomy::Off),
            other => Err(format!(
                "unknown supervisor autonomy: {other} (auto|ask|off)"
            )),
        }
    }
}

/// Default stall timeout: five minutes without a sign of life.
fn default_stall_timeout_secs() -> u64 {
    300
}

/// Default number of stalls a ticket survives: two.
fn default_max_attempts() -> u8 {
    2
}

/// Default re-dispatch backoff: five seconds after the first failure, doubling.
fn default_retry_backoff_secs() -> u64 {
    5
}

/// The shipped worker turn budget, in model turns.
///
/// This is the value `supervisor.max_turns` defaults to, and the one every
/// worker rung falls back to when the config leaves it unset. It lives here
/// (not only in `aish-supervisor-exec`) so the config's serde default and the
/// executor's fallback cannot drift apart: the executor reads
/// [`SupervisorConfig::max_turns`], which is this number.
///
/// Twenty turns was roughly ten tool calls, which a real multi-file task
/// exhausts routinely; the reported failure was work that was still making
/// progress stopping mid-task with `[incomplete: max turns reached]`.
pub const DEFAULT_SUPERVISOR_MAX_TURNS: u32 = 60;

/// Default worker turn budget: see [`DEFAULT_SUPERVISOR_MAX_TURNS`].
fn default_max_turns() -> u32 {
    DEFAULT_SUPERVISOR_MAX_TURNS
}

/// Supervisor hosting mode. Defaults to `auto` via `SupervisorConfig::default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorMode {
    #[default]
    Auto,
    Daemon,
    Local,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ConfigModel;

    #[test]
    fn supervisor_section_defaults_when_absent_or_partial() {
        // An empty config: the whole `supervisor:` section is missing.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("failed to parse");
        assert_eq!(config.supervisor.mode, SupervisorMode::Auto);
        assert_eq!(config.supervisor.stall_timeout_secs, 300);
        assert_eq!(config.supervisor.max_attempts, 2);
        assert_eq!(
            config.supervisor.stall_timeout(),
            std::time::Duration::from_secs(300)
        );

        // A config written by an older binary: only `mode` exists, the
        // watchdog keys must fall back to their defaults instead of failing
        // the whole load.
        let config: ConfigModel = serde_yaml::from_str("supervisor:\n  mode: daemon\n")
            .expect("old supervisor section must load");
        assert_eq!(config.supervisor.mode, SupervisorMode::Daemon);
        assert_eq!(config.supervisor.stall_timeout_secs, 300);
        assert_eq!(config.supervisor.max_attempts, 2);

        // Explicit values win, including `0` (the "never reap" switch).
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  mode: local\n  stall_timeout_secs: 0\n  max_attempts: 5\n",
        )
        .expect("explicit supervisor section must load");
        assert_eq!(config.supervisor.mode, SupervisorMode::Local);
        assert_eq!(config.supervisor.stall_timeout_secs, 0);
        assert_eq!(config.supervisor.max_attempts, 5);
    }

    /// The worker turn budget is a config key, not a compiled constant: a
    /// person who raises it must see the same number in every worker rung.
    #[test]
    fn the_worker_turn_budget_defaults_to_sixty_and_is_configurable() {
        // Absent key: the shipped default, and it is the constant the executor
        // falls back to (one definition, not two).
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        assert_eq!(config.supervisor.max_turns, 60);
        assert_eq!(
            config.supervisor.max_turns,
            crate::model::DEFAULT_SUPERVISOR_MAX_TURNS
        );

        // A config written by an older binary (no `max_turns`) still loads.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert_eq!(config.supervisor.max_turns, 60);

        // An explicit value wins, and it round-trips through YAML.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  max_turns: 12\n").expect("explicit budget");
        assert_eq!(config.supervisor.max_turns, 12);
        let yaml = serde_yaml::to_string(&config).expect("serialize");
        assert!(yaml.contains("max_turns: 12"), "{yaml}");
    }

    /// The daemon's autonomous review is on by default: without it a finished
    /// ticket waits on `person/review` until somebody opens the board, which is
    /// the stall this key exists to fix. An older config that never named the
    /// key keeps working, and `false` is a real off switch.
    #[test]
    fn auto_review_defaults_on_and_is_switchable_off() {
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        assert!(config.supervisor.auto_review);

        // A config written before the key existed must still load, with the
        // shipped default.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert!(config.supervisor.auto_review);

        // Explicit off survives the round trip.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  auto_review: false\n").expect("parse");
        assert!(!config.supervisor.auto_review);
        let yaml = serde_yaml::to_string(&config).expect("serialize");
        assert!(yaml.contains("auto_review: false"), "{yaml}");
    }

    /// The master switch ships on: the supervisor is a default-on feature, and
    /// a config written before the key existed must keep it on rather than
    /// silently disabling it. `false` is a real off switch and round-trips.
    #[test]
    fn supervisor_enabled_defaults_on_and_round_trips() {
        // Absent key: on.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        assert!(config.supervisor.enabled);
        assert!(config.supervisor_enabled());

        // A config from an older binary that named the section but not the key
        // must still load, with the shipped default.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert!(config.supervisor.enabled);

        // Explicit off survives the round trip.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  enabled: false\n").expect("parse");
        assert!(!config.supervisor_enabled());
        let yaml = serde_yaml::to_string(&config).expect("serialize");
        assert!(yaml.contains("enabled: false"), "{yaml}");
    }

    #[test]
    fn the_exploration_plugin_defaults_on_and_every_knob_is_optional() {
        // Absent section: the plugin ships enabled, which is the difference
        // between "the board watches the machine" and "the board waits to be
        // asked".
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        let explore = config.supervisor.explore;
        assert!(explore.enabled);
        assert_eq!(explore.interval_secs, 600);
        assert_eq!(explore.max_pending, 1);
        assert_eq!(explore.recurrences, 3);
        assert_eq!(explore.margin_percent, 10);
        assert!(explore.remember_refusals);

        // A partially written section keeps the defaults for what it omits.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  explore:\n    enabled: false\n").expect("parse");
        assert!(!config.supervisor.explore.enabled);
        assert_eq!(config.supervisor.explore.interval_secs, 600);

        // Every knob round-trips as written.
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  explore:\n    enabled: true\n    interval_secs: 30\n    \
             max_pending: 2\n    recurrences: 4\n    margin_percent: 5\n    \
             remember_refusals: false\n",
        )
        .expect("parse");
        let explore = config.supervisor.explore;
        assert!(explore.enabled);
        assert_eq!(explore.interval_secs, 30);
        assert_eq!(explore.max_pending, 2);
        assert_eq!(explore.recurrences, 4);
        assert_eq!(explore.margin_percent, 5);
        assert!(!explore.remember_refusals);
    }

    #[test]
    fn the_autonomy_key_defaults_to_auto_and_reads_all_three_modes() {
        // Absent: the supervisor acts on LOW/MEDIUM by itself.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parses");
        assert_eq!(config.supervisor.autonomy, SupervisorAutonomy::Auto);
        assert_eq!(config.supervisor.autonomy.as_str(), "auto");

        // A config written before the key existed must still load.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert_eq!(config.supervisor.autonomy, SupervisorAutonomy::Auto);

        // Each explicit value round-trips, and a typo is a load error rather
        // than a silent fallback to the most permissive mode.
        for (text, expected) in [
            ("auto", SupervisorAutonomy::Auto),
            ("ask", SupervisorAutonomy::Ask),
            ("off", SupervisorAutonomy::Off),
        ] {
            let yaml = format!("supervisor:\n  autonomy: {text}\n");
            let config: ConfigModel =
                serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("{text} must parse: {e}"));
            assert_eq!(config.supervisor.autonomy, expected);
            assert_eq!(
                expected.as_str().parse::<SupervisorAutonomy>(),
                Ok(expected)
            );
        }
        assert!(serde_yaml::from_str::<ConfigModel>("supervisor:\n  autonomy: maybe\n").is_err());
        assert!("MAYBE".parse::<SupervisorAutonomy>().is_err());
    }

    #[test]
    fn the_worker_exec_key_defaults_to_on_and_can_be_turned_off() {
        // A dispatched worker is as capable as one a person opens themselves
        // unless the file says otherwise.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parses");
        assert!(config.supervisor.worker_exec);
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  worker_exec: false\n").expect("parses");
        assert!(!config.supervisor.worker_exec);
    }

    #[test]
    fn the_watch_section_defaults_to_no_edits_and_parses_a_delta() {
        // Absent: no edits, so the shipped signals are exactly what the daemon
        // samples.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parses");
        assert!(config.supervisor.watch.items.is_empty());

        // A config written before the section existed must still load.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert!(config.supervisor.watch.items.is_empty());

        // An entry only names the fields it changes; everything else is
        // `None`, which is what makes the entry a delta rather than a
        // restatement of the shipped signal.
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  watch:\n    items:\n      - id: disk\n        limit: 95\n      \
             - id: units\n        enabled: false\n",
        )
        .expect("watch section parses");
        let items = &config.supervisor.watch.items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "disk");
        assert_eq!(items[0].limit, Some(95.0));
        assert!(items[0].enabled, "an entry is on unless it says otherwise");
        assert!(items[0].name.is_none());
        assert!(items[0].kind.is_none());
        assert!(!items[1].enabled);
        assert!(items[1].limit.is_none());
    }

    #[test]
    fn a_watch_entry_round_trips_every_field() {
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  watch:\n    items:\n      - id: api-http\n        enabled: true\n        name: api http\n        kind: command\n        command: printf 200\n        limit: 500\n        unit: ''\n        above_is_bad: true\n        interval_secs: 15\n        priority: 9\n",
        )
        .expect("watch entry parses");
        let item = &config.supervisor.watch.items[0];
        assert_eq!(item.id, "api-http");
        assert!(item.enabled);
        assert_eq!(item.name.as_deref(), Some("api http"));
        assert_eq!(item.kind.as_deref(), Some("command"));
        assert_eq!(item.command.as_deref(), Some("printf 200"));
        assert_eq!(item.limit, Some(500.0));
        assert_eq!(item.unit.as_deref(), Some(""));
        assert_eq!(item.above_is_bad, Some(true));
        assert_eq!(item.interval_secs, Some(15));
        assert_eq!(item.priority, Some(9));

        // A wrong type is a load error, not a silent fallback: a string limit
        // would otherwise be dropped and the entry would silently keep the
        // shipped threshold.
        assert!(serde_yaml::from_str::<ConfigModel>(
            "supervisor:\n  watch:\n    items:\n      - id: disk\n        limit: high\n"
        )
        .is_err());
    }
}
