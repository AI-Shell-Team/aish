/// One session operation a supervisor may ask for in a dialogue turn.
///
/// A closed set: a model that wants to do something else gets a parse error,
/// not a guess. The shell executes the parsed actions through the same client
/// a person's key press uses, so both paths land in one supervisor command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAction {
    /// Start an independent session for `goal`.
    Create {
        /// The work, as one instruction for the worker.
        goal: String,
    },
    /// Bring an ended or idle session back with its result card as context.
    Resume {
        /// Session id.
        id: String,
    },
    /// Cancel the running worker but keep the session resumable.
    Stop {
        /// Session id.
        id: String,
    },
    /// Remove the session for good: no tombstone, not resumable afterwards.
    ///
    /// Distinct from [`Self::Stop`] because the two are not degrees of the same
    /// thing: a stop is undone by a resume from the result card, while a delete
    /// takes the ticket, its durable row and its whole assignment history away
    /// and leaves nothing to resume. The supervisor cancels a running turn
    /// first (see [`crate::Supervisor::delete_session`]), so the row cannot be
    /// written after it is gone.
    Delete {
        /// Session id.
        id: String,
    },
    /// Read one session's record.
    Query {
        /// Session id.
        id: String,
    },
}

impl SessionAction {
    /// The action name, as the model writes it.
    pub fn verb(&self) -> &'static str {
        match self {
            SessionAction::Create { .. } => "create",
            SessionAction::Resume { .. } => "resume",
            SessionAction::Stop { .. } => "stop",
            SessionAction::Delete { .. } => "delete",
            SessionAction::Query { .. } => "query",
        }
    }
}

/// Longest goal text a planner action may carry, in characters.
///
/// Characters rather than bytes: a Chinese instruction says the same thing in
/// three bytes per character, so a byte budget would refuse it at a third of
/// the length an English one gets. Prompt *assembly* budgets stay in bytes
/// (they bound a request to a model); this one bounds what a person wrote.
pub const MAX_ACTION_GOAL: usize = 4_000;
/// Most actions one planner reply may carry.
pub const MAX_ACTIONS: usize = 8;
/// Longest accepted session id.
pub const MAX_ACTION_ID: usize = 128;

/// Why a reply's session batch was not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRefusal {
    /// The model asked for more operations than one turn may carry.
    ///
    /// The batch is refused **whole** rather than truncated: a cleanup that
    /// deletes eight of twelve sessions and leaves four is a board state
    /// nobody asked for, and the person has no way to tell which four
    /// survived. The refusal is reported, so the turn is not silent either.
    TooMany {
        /// How many operations the model wrote.
        requested: usize,
        /// The per-reply cap.
        limit: usize,
    },
    /// One operation in the batch could not be read.
    ///
    /// Refused whole for the same reason as [`Self::TooMany`]: a partial
    /// batch is a board state the person cannot reconstruct from the line they
    /// are shown. The reason names the actual defect, so the next turn can fix
    /// it instead of guessing.
    Malformed(String),
}

impl SessionRefusal {
    /// The defect in one English sentence, for a log or an IPC error.
    ///
    /// The wording for CHAT lives in the shell (`board_brain`), because this
    /// crate's errors are English by contract and the panel's timeline is not.
    /// What both share is the *fact*: nothing in this batch ran.
    pub fn detail(&self) -> String {
        match self {
            SessionRefusal::TooMany { requested, limit } => {
                format!("{requested} session operations exceed the per-turn limit of {limit}")
            }
            SessionRefusal::Malformed(reason) => format!("unreadable session operation: {reason}"),
        }
    }
}

/// The session operations one planner reply carries.
///
/// A batch rather than a bare list because "refused" is a third outcome
/// beside "ran" and "failed": the reply's message, plan, watch and schedule
/// still apply, and the shell reports the refusal in the same CHAT timeline
/// the individual outcomes use. Nothing here is ever dropped silently.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionBatch {
    /// Actions to run, in the order the model wrote them.
    pub actions: Vec<SessionAction>,
    /// Set when the batch was not accepted at all.
    pub refusal: Option<SessionRefusal>,
}

impl SessionBatch {
    /// Whether there is anything to run or to report.
    ///
    /// A refused batch is *not* empty: its refusal has to reach CHAT even
    /// though no action runs.
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty() && self.refusal.is_none()
    }
}

/// Parse the `sessions` array of a planner reply.
///
/// Validation is by shape and budget only: whether the named session exists or
/// may be resumed is decided by the supervisor command the action turns into,
/// because that is the only place with the live state. What is checked here is
/// everything a model can get wrong without the state — an unknown verb, a
/// missing id, an oversized goal, a malformed id.
///
/// An over-budget batch is *not* an error: it comes back refused and empty, so
/// the turn's words and plan are not thrown away with it (a planner that
/// listed twelve sessions used to make the whole reply unreadable, which read
/// to the person as the supervisor having answered nothing at all).
pub fn parse_session_actions(values: &[serde_json::Value]) -> SessionBatch {
    if values.len() > MAX_ACTIONS {
        return SessionBatch {
            actions: Vec::new(),
            refusal: Some(SessionRefusal::TooMany {
                requested: values.len(),
                limit: MAX_ACTIONS,
            }),
        };
    }
    let mut actions = Vec::with_capacity(values.len());
    for value in values {
        match parse_one(value) {
            Ok(action) => actions.push(action),
            // One unreadable operation refuses the batch it came in. Running
            // the readable half would delete some sessions and keep others for
            // reasons the person cannot see, so the whole list is reported back
            // unexecuted instead — the turn's message and plan are unaffected.
            Err(reason) => {
                return SessionBatch {
                    actions: Vec::new(),
                    refusal: Some(SessionRefusal::Malformed(reason)),
                };
            }
        }
    }
    SessionBatch {
        actions,
        refusal: None,
    }
}

/// One action object, or the reason it cannot be read.
fn parse_one(value: &serde_json::Value) -> Result<SessionAction, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "session action must be an object".to_string())?;
    let verb = object
        .get("action")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session action missing action".to_string())?
        .trim()
        .to_ascii_lowercase();
    let id = object
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let goal = object
        .get("goal")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    match verb.as_str() {
        "create" => {
            if goal.is_empty() {
                return Err("create needs a goal".to_string());
            }
            if goal.chars().count() > MAX_ACTION_GOAL {
                return Err(format!(
                    "create goal is too long (max {MAX_ACTION_GOAL} characters)"
                ));
            }
            Ok(SessionAction::Create { goal })
        }
        "resume" | "stop" | "delete" | "query" => {
            check_id(&id)?;
            Ok(match verb.as_str() {
                "resume" => SessionAction::Resume { id },
                "stop" => SessionAction::Stop { id },
                // An explicit word for an irreversible act: `delete` is never
                // inferred from a stop, so a model that means "cancel this turn"
                // cannot remove the row by accident.
                "delete" => SessionAction::Delete { id },
                _ => SessionAction::Query { id },
            })
        }
        other => Err(format!("unknown session action: {other}")),
    }
}

/// Reject an id that cannot name a ticket.
///
/// Ticket ids are generated (`tk-…`), never typed by a model from free text, so
/// anything outside the id alphabet is a hallucination rather than a session.
fn check_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("session action needs an id".to_string());
    }
    if id.chars().count() > MAX_ACTION_ID {
        return Err("session id is too long".to_string());
    }
    if !id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(format!("not a session id: {id}"));
    }
    Ok(())
}
