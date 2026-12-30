/// One scheduled task: future work the supervisor will start on its own.
///
/// The AUTO column's first half. A timer is not a verdict — nothing has run
/// yet — so it carries the three facts that decide whether to leave it alone:
/// what will run, how often, and how soon. `due_in` is a countdown, not a
/// clock time, because "23s" answers "is it about to fire" without the reader
/// subtracting two times in their head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleRow {
    /// Stable id, for `unschedule` and selection.
    pub id: String,
    /// The task text as registered, one line.
    pub task: String,
    /// `cmd` or `goal`: a literal command line, or an instruction.
    pub kind: ScheduleKind,
    /// The period as a person reads it (`30m`, `2h`), or the clock time of a
    /// one-shot (`17:00`).
    pub period: String,
    /// Whether this fires once at that clock time instead of repeating.
    pub once: bool,
    /// Seconds until the next fire.
    pub due_in: u64,
    /// The session the fired ticket belongs to (`s2`), empty when unknown.
    pub session: String,
}

impl ScheduleRow {
    /// The countdown as the row prints it: `due` once it is within a tick.
    ///
    /// A `0s` countdown reads as "not running" to anyone glancing at the
    /// board, so the last second says `due` instead — the same word the row
    /// would use if the fire were already in flight.
    pub fn countdown(&self) -> String {
        if self.due_in == 0 {
            "due".to_string()
        } else {
            period_label(self.due_in)
        }
    }
}

/// Seconds as a compact period label (`30s`, `5m`, `2h`, `3d`).
///
/// A local copy of `aish_supervisor::period_label` on purpose: `aish-tui` is a
/// leaf crate (it depends on nothing but crossterm/unicode-width/tracing), and
/// pulling in the supervisor just to format a number would make the console
/// unbuildable without a database. The two must agree, so both are unit
/// tested against the same cases.
fn period_label(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// What a scheduled task's text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScheduleKind {
    /// A literal command line the worker must run verbatim.
    Command,
    /// An instruction the worker interprets. Default: every timer written
    /// before the kinds existed was one of these.
    #[default]
    Goal,
}

impl ScheduleKind {
    /// The one-word label the row prints.
    pub fn label(self) -> &'static str {
        match self {
            ScheduleKind::Command => "cmd",
            ScheduleKind::Goal => "goal",
        }
    }
}

/// One row of the AUTO column: scheduled future work.
///
/// The column used to carry a second half — the supervisor's automatic
/// verdicts — and a heading between them. It is gone: those rows were the
/// decisions the person had already delegated (LOW and MEDIUM are approved
/// without anyone being asked), so the half could never say anything the
/// policy had not been told to do, and the undo window it offered had always
/// expired by the time a row was on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRow {
    /// A sub-heading, drawn as a rule with its own label.
    Heading(AutoHeading),
    /// A scheduled task.
    Schedule(ScheduleRow),
}

impl AutoRow {
    /// The selection anchor id, or `None` for a heading.
    ///
    /// Headings are not selectable: a cursor that can land on a label has a
    /// position where `u` and `⏎` mean nothing.
    pub fn id(&self) -> Option<&str> {
        match self {
            AutoRow::Heading(_) => None,
            AutoRow::Schedule(row) => Some(&row.id),
        }
    }
}

/// The AUTO column's sub-headings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoHeading {
    /// Future work: the timers a person registered.
    Schedule,
}

impl AutoHeading {
    /// The rule's label.
    pub fn label(self) -> &'static str {
        match self {
            AutoHeading::Schedule => "SCHEDULE",
        }
    }
}
