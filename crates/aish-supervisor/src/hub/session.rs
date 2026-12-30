use crate::card::{card_token_budget, limit_tokens, ResultCard};

/// Where a session is, from the point of view of the person who owns it.
///
/// Deliberately per *session*, not per hub: each row on the board has its own
/// state, and a hub-wide "mode" would have to be invented on top of these.
/// The display names are the wire names (`as_str`); the shell converts them
/// back with [`SessionLifecycle::parse`], so a mismatch is a refusal rather
/// than a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionLifecycle {
    /// A worker is running a turn.
    Running,
    /// Parked on a person *inside* a turn: a question, or finished work nobody
    /// has accepted yet. [`wait_of`] says which.
    ///
    /// A failure to unblock is `Failed`, not `Waiting`: the turn is over for a
    /// reason the worker could not fix, which the board must not read as
    /// "answer me and we continue".
    Waiting,
    /// Between turns; can be resumed.
    #[default]
    Idle,
    /// A worker answered and is still listening for another message.
    ///
    /// Neither `Waiting` nor `Idle`: nothing is waiting for a person to act,
    /// and no trigger is coming — the next thing that happens is the person
    /// typing. A separate lifecycle so the board can say so instead of asking
    /// someone to review work that is not finished.
    Conversing,
    /// Finished and accepted (or ended by a stop); resumable.
    Done,
    /// Could not finish and is not coming back without a person; resumable
    /// only because the person is the one who decides.
    Failed,
}

impl std::str::FromStr for SessionLifecycle {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "running" => Ok(SessionLifecycle::Running),
            "waiting" => Ok(SessionLifecycle::Waiting),
            "idle" => Ok(SessionLifecycle::Idle),
            "conversing" => Ok(SessionLifecycle::Conversing),
            "done" => Ok(SessionLifecycle::Done),
            "failed" => Ok(SessionLifecycle::Failed),
            other => Err(format!("unknown session lifecycle: {other}")),
        }
    }
}

impl SessionLifecycle {
    /// The wire name, shared by the IPC payload and the panel.
    ///
    /// `serde(rename_all = "lowercase")` on the enum is what makes the JSON
    /// form the same string: a payload that said `"Idle"` while the panel's
    /// parser expected `"idle"` would be a second vocabulary for one value.
    pub fn as_str(self) -> &'static str {
        match self {
            SessionLifecycle::Running => "running",
            SessionLifecycle::Waiting => "waiting",
            SessionLifecycle::Idle => "idle",
            SessionLifecycle::Conversing => "conversing",
            SessionLifecycle::Done => "done",
            SessionLifecycle::Failed => "failed",
        }
    }

    /// The lifecycle a wire name stands for.
    ///
    /// Named `parse` rather than `from_str` so it does not shadow the trait;
    /// [`std::str::FromStr`] is implemented beside it for callers that want
    /// `"...".parse()`.
    pub fn parse(text: &str) -> Option<Self> {
        text.trim().to_ascii_lowercase().parse().ok()
    }

    /// Whether a resume request may act on a session in this state.
    ///
    /// `Running` is refused because the work is already happening; `Waiting`
    /// is refused because the session is blocked on an answer, and silently
    /// restarting it would throw that question away. `Conversing` is refused for
    /// the same reason as `Running`: a worker is listening, and a resume would
    /// start a second one beside it.
    pub fn can_resume(self) -> bool {
        matches!(
            self,
            SessionLifecycle::Idle | SessionLifecycle::Done | SessionLifecycle::Failed
        )
    }
}

/// One session as the board and the dialogue see it.
///
/// Every field is copied out of the ticket (plus its live session row) so a
/// reader cannot accidentally mutate or hold the supervisor's lock. The card is
/// already bounded by [`crate::card`], which is the whole point of carrying it
/// instead of the report's raw summary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HubSession {
    /// Stable id: the ticket id, shared with the store and the board.
    pub id: String,
    /// One line naming the work.
    pub title: String,
    /// Derived lifecycle.
    pub lifecycle: SessionLifecycle,
    /// What a `Waiting` session is parked on; `None` for every other lifecycle.
    ///
    /// The board's row label and the revive refusal both need this: "waiting"
    /// alone cannot tell a question from finished work awaiting acceptance, and
    /// they are acted on with different keys.
    #[serde(default)]
    pub wait: Option<SessionWait>,
    /// The goal the worker was given, bounded.
    pub goal: String,
    /// Who ran it last: `aish`, `aish-exec`, an external agent's name, or
    /// empty when nothing has run yet.
    pub worker: String,
    /// The bounded result card of the last finished turn, if there is one.
    pub card: Option<ResultCard>,
    /// How many context relays this session has spent.
    pub relays: u8,
    /// How full the worker's context window is, in percent.
    pub ctx_percent: u8,
    /// Unix seconds of the last sign of life.
    pub updated_at: u64,
}

impl HubSession {
    /// The one-line summary a board row shows: the card's own words, cut to
    /// half the card budget so a list row never repeats a whole card.
    pub fn summary_line(&self) -> String {
        let Some(card) = &self.card else {
            return String::new();
        };
        limit_tokens(&card.one_line(), card_token_budget() / 2)
    }
}

/// What a `Waiting` session is parked on.
///
/// `Waiting` answers "is a person needed", which is right for the roster and
/// wrong for the row's label: a session parked on a *review* is finished work
/// nobody has accepted yet, while one parked on an `Answer` is blocked inside a
/// turn. They are also acted on differently — a review is accepted (`a`), an
/// answer is typed — so the vocabulary exists once, here, instead of each front
/// end re-deriving it from the ticket stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionWait {
    /// A worker asked a question and ended its turn on it.
    Answer,
    /// A worker reported finished work that nobody has accepted.
    Review,
}

impl SessionWait {
    /// The wire name, shared by the IPC payload and the panel.
    pub fn as_str(self) -> &'static str {
        match self {
            SessionWait::Answer => "answer",
            SessionWait::Review => "review",
        }
    }

    /// The wait a wire name stands for.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "answer" => Some(SessionWait::Answer),
            "review" => Some(SessionWait::Review),
            _ => None,
        }
    }
}

impl std::str::FromStr for SessionWait {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        SessionWait::parse(text).ok_or_else(|| format!("unknown session wait: {text}"))
    }
}
