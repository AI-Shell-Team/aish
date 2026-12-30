use super::agenda::AgendaItem;
use super::proactive::ProactiveView;
use super::schedule::AutoRow;
use super::sessions::{Header, SessionRow, SessionState, WatchRow};
use super::timeline::{CardKind, DecisionCard, TimelineItem};

/// Everything the console paints, as plain data. Built by the shell's
/// `snapshot()`; the panel adds its own selection/scroll/draft on top.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Title-bar fields.
    pub header: Header,
    /// CHAT: messages and cards in one timeline, oldest first.
    pub timeline: Vec<TimelineItem>,
    /// AUTO: scheduled future work, then the recent automatic verdicts.
    ///
    /// Newest last. One vector so the keyboard walks the column with one
    /// index; a heading row keeps the label out of the selection.
    pub auto: Vec<AutoRow>,
    /// AGENDA: open items plus the last two finished ones.
    pub agenda: Vec<AgendaItem>,
    /// Finished tickets the AGENDA list leaves out.
    ///
    /// The list keeps only the two most recently finished items so a long-lived
    /// board does not grow without end, but a person looking at four finished
    /// sessions and two AGENDA rows has no way to tell a hidden row from a
    /// missing one. The count is drawn in the section's tail.
    pub agenda_hidden: usize,
    /// SESSIONS.
    pub sessions: Vec<SessionRow>,
    /// WATCH.
    pub watch: Vec<WatchRow>,
    /// The proactive plane: summary, attention budgets and recent decisions.
    pub proactive: ProactiveView,
}

impl Snapshot {
    /// The pending cards, oldest first. What `[`/`]` cycle and `y`/`n` answer.
    pub fn pending(&self) -> impl Iterator<Item = &DecisionCard> {
        self.timeline.iter().filter_map(|item| match item {
            TimelineItem::Card(card) if card.state.pending() => Some(card),
            _ => None,
        })
    }

    /// The number of pending cards.
    pub fn pending_count(&self) -> usize {
        self.pending().count()
    }

    /// What the oldest pending card asks the person to decide.
    ///
    /// The cards are not the same question: a risky-tool card is an approval,
    /// while a proposed watch asks whether a monitor should be switched on. The
    /// CHAT tail used to call both "needs your approval", which told a person an
    /// approval was blocked when nothing was — the only card on the board was a
    /// watch proposal.
    pub fn pending_kind(&self) -> Option<CardKind> {
        self.pending().next().map(|card| card.kind)
    }

    /// One card by id, decided or not.
    pub fn card(&self, id: &str) -> Option<&DecisionCard> {
        self.timeline.iter().find_map(|item| match item {
            TimelineItem::Card(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    /// Whether a worker is busy: one of the two conditions that keep the
    /// motion layer asking for frames.
    pub fn has_running(&self) -> bool {
        self.sessions
            .iter()
            .any(|s| s.state == SessionState::Running)
    }

    /// Whether the supervisor is thinking or a worker is busy.
    pub fn active(&self) -> bool {
        self.header.phase.active() || self.has_running()
    }
}

/// Which of the three panes has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// The input row (default).
    #[default]
    Input,
    /// The CHAT timeline.
    Chat,
    /// The right-hand status stack.
    Side,
}

impl Focus {
    /// Every focus, in `Tab` order.
    pub const ALL: [Focus; 3] = [Focus::Input, Focus::Chat, Focus::Side];

    /// Next focus, wrapping.
    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    /// Previous focus, wrapping.
    pub fn previous(self) -> Self {
        let index = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        let last = Self::ALL.len().saturating_sub(1);
        Self::ALL[(index + last) % Self::ALL.len()]
    }

    /// The tag the key-hint row prints on the right.
    pub fn tag(self) -> &'static str {
        match self {
            Focus::Input => "INPUT",
            Focus::Chat => "CHAT",
            Focus::Side => "SIDE",
        }
    }
}

/// Which SIDE section a row belongs to, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Section {
    /// Automatic decisions.
    Auto,
    /// The agenda.
    Agenda,
    /// The sessions.
    Sessions,
    /// The watch items.
    Watch,
}

impl Section {
    /// Every section, in display order.
    pub const ALL: [Section; 4] = [
        Section::Auto,
        Section::Agenda,
        Section::Sessions,
        Section::Watch,
    ];

    /// The section's header label.
    pub fn label(self) -> &'static str {
        match self {
            Section::Auto => "AUTO",
            Section::Agenda => "AGENDA",
            Section::Sessions => "SESSIONS",
            Section::Watch => "WATCH",
        }
    }

    /// Position in display order.
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
}

/// One selectable row in SIDE: the section it lives in plus its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideItem {
    /// Owning section.
    pub section: Section,
    /// Row id.
    pub id: String,
}

/// One key-value row of a detail overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailLine {
    /// The key column.
    pub key: String,
    /// The value column.
    pub value: String,
    /// Whether the value is de-emphasised.
    pub dim: bool,
}

/// A detail overlay's content, built by the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detail {
    /// The overlay title.
    pub title: String,
    /// The rows, top to bottom.
    pub lines: Vec<DetailLine>,
}

impl Detail {
    /// Build one from `(key, value, dim)` triples.
    pub fn new(title: impl Into<String>, lines: Vec<(String, String, bool)>) -> Self {
        Self {
            title: title.into(),
            lines: lines
                .into_iter()
                .map(|(key, value, dim)| DetailLine { key, value, dim })
                .collect(),
        }
    }

    /// One row from plain strings.
    pub fn row(title: &str, lines: &[(&str, &str)]) -> Self {
        Self::new(
            title,
            lines
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string(), false))
                .collect(),
        )
    }
}
