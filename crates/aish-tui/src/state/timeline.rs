/// Who said a line in the CHAT timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Who {
    /// The person.
    #[default]
    You,
    /// The supervisor.
    Sup,
}

impl Who {
    /// The speaker column's label.
    pub fn label(self) -> &'static str {
        match self {
            Who::You => "you",
            Who::Sup => "sup",
        }
    }
}

/// Which approval a card asks for (§2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardKind {
    /// A worker wants to run a risky tool.
    #[default]
    DangerousTool,
    /// The supervisor proposes a new watch item.
    ProposedWatch,
    /// The supervisor proposes a proactive action (open work, notify, ...).
    Proactive,
}

impl CardKind {
    /// The card's headline glyph.
    pub fn headline(self) -> &'static str {
        match self {
            CardKind::DangerousTool => "◆",
            CardKind::ProposedWatch => "◇",
            CardKind::Proactive => "◇",
        }
    }
}

/// Where a card stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardState {
    /// Waiting for the person.
    #[default]
    Pending,
    /// The person answered and the panel is waiting for the shell to report it.
    ///
    /// A panel-owned state, never produced by the shell: `y`/`n` adopts the
    /// decision locally so a second press inside the 500 ms slow tick cannot
    /// answer the same card twice. The next snapshot replaces the card with its
    /// `Approved`/`Denied` verdict, and this state disappears with it.
    Submitted,
    /// Approved (a watch proposal: enabled).
    Approved,
    /// Denied (a watch proposal: ignored).
    Denied,
}

impl CardState {
    /// Whether the card still wants an answer.
    pub fn pending(self) -> bool {
        matches!(self, CardState::Pending)
    }

    /// Whether the person has answered, whatever the shell has reported back.
    pub fn answered(self) -> bool {
        !self.pending()
    }

    /// The verb the third row prints once decided.
    pub fn verdict(self, kind: CardKind) -> String {
        let key = match (kind, self) {
            (CardKind::DangerousTool, CardState::Approved) => "shell.board.card_verdict_approved",
            (CardKind::DangerousTool, CardState::Denied) => "shell.board.card_verdict_denied",
            (CardKind::ProposedWatch, CardState::Approved) => "shell.board.card_verdict_enabled",
            (CardKind::ProposedWatch, CardState::Denied) => "shell.board.card_verdict_ignored",
            (CardKind::Proactive, CardState::Approved) => "shell.board.card_verdict_approved",
            (CardKind::Proactive, CardState::Denied) => "shell.board.card_verdict_ignored",
            // `Submitted` is panel-owned: the shell has not reported a verdict
            // yet, so the row must not claim one.
            (_, CardState::Pending | CardState::Submitted) => return String::new(),
        };
        aish_i18n::t(key)
    }
}

/// One approval card in the CHAT timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionCard {
    /// Stable id: the key `decide()` takes and the selection anchor.
    pub id: String,
    /// What kind of approval this is.
    pub kind: CardKind,
    /// The session that asked (`s2`), or empty for a supervisor proposal.
    pub ticket: String,
    /// Risk label: `LOW`, `MED`, `HIGH`, or empty for a watch proposal.
    pub risk: String,
    /// The action or condition, one line.
    pub what: String,
    /// The justification (`为什么：…` / `依据：…`), already worded by the shell.
    pub why: String,
    /// Whether it is still pending.
    pub state: CardState,
    /// `HH:MM` of arrival.
    pub at: String,
    /// The proactive signal this card came from, when it is a proactive card.
    ///
    /// `None` for ordinary approval and watch-proposal cards, and for a
    /// proactive card whose originating signal could not be resolved.
    pub proactive_signal: Option<String>,
}

impl DecisionCard {
    /// The headline row: `◆ s2 HIGH  <what>` / `◇ watch?  <what>`.
    pub fn headline(&self) -> String {
        match self.kind {
            CardKind::DangerousTool => {
                let who = if self.ticket.is_empty() {
                    "sup"
                } else {
                    self.ticket.as_str()
                };
                let risk = if self.risk.is_empty() {
                    "—"
                } else {
                    self.risk.as_str()
                };
                format!("{} {who} {risk}  {}", self.kind.headline(), self.what)
            }
            CardKind::ProposedWatch => {
                format!("{} watch?  {}", self.kind.headline(), self.what)
            }
            CardKind::Proactive => {
                format!(
                    "{} {}  {}",
                    self.kind.headline(),
                    aish_i18n::t("shell.board.card_proactive_label"),
                    self.what
                )
            }
        }
    }

    /// The third row: the keys while pending, the verdict once decided.
    pub fn keys(&self) -> String {
        let key = match self.kind {
            CardKind::DangerousTool => "shell.board.card_keys_dangerous",
            CardKind::ProposedWatch => "shell.board.card_keys_watch",
            CardKind::Proactive => "shell.board.card_keys_proactive",
        };
        aish_i18n::t(key)
    }
}

/// One entry in the CHAT timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineItem {
    /// A message from the person or the supervisor.
    Message {
        /// Speaker.
        who: Who,
        /// The words.
        text: String,
        /// `HH:MM` of arrival.
        at: String,
    },
    /// An approval card, at the moment it arrived.
    Card(DecisionCard),
}
