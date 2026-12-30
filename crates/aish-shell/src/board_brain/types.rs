use super::*;

/// A validated reply from the supervisor planner.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// The line the person reads in CHAT.
    ///
    /// Empty only when the reply carries structure (a plan, a session
    /// operation, a watch, a schedule, or a review's `accept`); prose replies
    /// fill it with their own words. Either way it can execute nothing — the
    /// line is display material, and every action beside it was validated
    /// first.
    pub message: String,
    pub steps: Vec<PlanStep>,
    /// Ordered monitor proposals; approval cards are still required before any
    /// row is installed.
    pub watches: Vec<WatchProposal>,
    /// Durable summaries (standing rules, environment facts, project/host/skill
    /// focus) the planner extracted from the person's request.
    pub remember: Vec<MemoryDraft>,
    /// Session lifecycle operations this turn asked for (`create` / `resume`
    /// / `stop` / `delete` / `query`).
    ///
    /// Separate from [`Self::steps`] because they are different kinds of
    /// request: a step is *new work* for a worker, while an operation changes
    /// the life of work that already exists. The shell executes them through
    /// the same client a person's key press uses, in the order the model wrote
    /// them, so "stop s2 then resume s3" is one deterministic sequence.
    ///
    /// `delete` is here too, and it is the one operation nothing undoes: the
    /// session leaves the board and the store with no tombstone, so the prompt
    /// and the CHAT line both keep it distinct from the resumable `stop`.
    ///
    /// A [`SessionBatch`](aish_supervisor::hub::SessionBatch) rather than a
    /// list because an unusable batch is a *reported* outcome, not a parse
    /// error: a model that listed too many operations used to make the whole
    /// reply unreadable, so the person saw no answer at all for a turn whose
    /// message and plan were perfectly good.
    pub sessions: aish_supervisor::hub::SessionBatch,
    /// A periodic task this turn asked to register.
    ///
    /// Only ever present when the person's request *explicitly* asked for a
    /// recurring job ("every 30 minutes check the CI", "每小时跑一次测试").
    /// The planner cannot schedule on its own initiative: a model that could
    /// turn any request into a repeating job would bill forever from a single
    /// sentence, and the person would have no way to predict it. See
    /// [`parse_schedule_request`] for the guard.
    pub schedule: Option<ScheduleRequest>,
    /// Timer ids this turn asked to cancel, already filtered to live timers.
    ///
    /// An id is the only safe handle: the task text is unbounded and two
    /// timers can carry the same words, so a reply that named the text would
    /// either cancel the wrong job or none. Ids that match nothing are
    /// reported through [`Self::refused`] and never fail the whole turn — the
    /// plan and message beside them are still the person's answer.
    ///
    /// Only the planner path can fill this: a review has no board to read the
    /// live timers from, and a worker has no access to it at all.
    pub unschedule: Vec<String>,
    /// Active monitor ids this turn asked to remove.
    ///
    /// Filters against active monitors happen at apply time through the
    /// client's `remove_watch`; unknown ids are reported without failing the
    /// rest of the turn.
    pub unwatch: Vec<String>,
    /// Lines for CHAT about something this turn asked for and did not get.
    ///
    /// The turn still runs: these are never actions, so a field the guard
    /// refused must not discard the message, the plan or the session
    /// operations beside it. What it must never be is *silent* — a reply that
    /// asked for a timer and registered none would read as "scheduled" to
    /// anyone who only saw the prose.
    pub refused: Vec<String>,
    /// Dependency references this turn dropped because nothing could satisfy
    /// them, one `step "b" → "ghost"` line each.
    ///
    /// `depends_on` may name a step of the same reply or a ticket on the
    /// Agenda. A reference to neither used to refuse the whole plan, leaving a
    /// model no way to repair it; the planner path now filters those edges out
    /// (a step with no remaining edge still runs) and reports each one here so
    /// the person and the next turn both see what was ignored. The review path
    /// keeps the strict refusal, because a review's steps are a decision and a
    /// silently shortened decision is worse than a refused one.
    pub ignored_deps: Vec<String>,
}

/// A recurring task the planner asked for, already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleRequest {
    /// When it fires.
    pub cadence: Cadence,
    /// What fires: a command line or a goal.
    pub kind: aish_supervisor::TimerKind,
    /// The task text.
    pub task: String,
    /// Acceptance criteria the fired ticket is reviewed against.
    pub acceptance: Vec<String>,
}

/// When a scheduled task fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cadence {
    /// Every N seconds, starting one period from now.
    Every { seconds: u64 },
    /// Once, at an absolute instant.
    At {
        unix: u64,
        /// The clock as a person reads it (`17:00`), for the CHAT line.
        label: String,
        /// Whether that instant is later today.
        today: bool,
    },
}

/// Accept the legacy single-watch object as well as the array form.
pub(crate) fn deserialize_watches_or_single<'de, D>(
    deserializer: D,
) -> Result<Vec<WatchProposal>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<WatchProposal>),
        One(WatchProposal),
    }
    // Legacy replies used `Option<WatchProposal>`, so `"watch": null` means no
    // proposal rather than an invalid document.
    match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(OneOrMany::Many(watches)) => Ok(watches),
        Some(OneOrMany::One(watch)) => Ok(vec![watch]),
    }
}

#[derive(Deserialize)]
pub(crate) struct ModelReply {
    /// The line for CHAT. Defaulted so a reply that only carries structure
    /// (a plan, a session operation) still deserializes: `reply_message`
    /// decides whether an absent line is acceptable for *this* reply, which
    /// serde cannot know.
    #[serde(default)]
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) steps: Vec<serde_json::Value>,
    #[serde(
        default,
        alias = "watch",
        deserialize_with = "deserialize_watches_or_single"
    )]
    pub(crate) watches: Vec<WatchProposal>,
    #[serde(default)]
    pub(crate) remember: Vec<MemoryDraft>,
    /// Session operations. Defaulted so a reply written by an older prompt
    /// still parses.
    #[serde(default)]
    pub(crate) sessions: Vec<serde_json::Value>,
    /// A recurring task. Defaulted for the same reason.
    #[serde(default)]
    pub(crate) schedule: Option<ModelSchedule>,
    /// Timer ids to cancel. Defaulted so an older prompt's reply still parses.
    #[serde(default)]
    pub(crate) unschedule: Vec<String>,
    /// Active monitor ids to remove. Defaulted for older replies.
    #[serde(default)]
    pub(crate) unwatch: Vec<String>,
}

/// The wire shape of a schedule request.
#[derive(Deserialize)]
pub(crate) struct ModelSchedule {
    /// `every 30m` / `30m` / `1800`.
    #[serde(default)]
    pub(crate) every: String,
    /// An absolute local clock time for a one-shot (`17:00`). Exactly one of
    /// this and `every` may be set; both is a refusal, not a preference.
    #[serde(default)]
    pub(crate) at: String,
    /// `command` or `goal`; omitted means `goal`.
    #[serde(default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) task: String,
    /// Outcomes the fired ticket's result card must evidence.
    #[serde(default)]
    pub(crate) acceptance: Vec<String>,
}

/// Durable home for the raw turns a compression removes.
///
/// The board contract promises the original words stay recoverable
/// after they leave the context, so a compression only completes once the
/// archive has accepted them: a sink that fails freezes the conversation
/// instead of losing it. Implementations must be idempotent per call and
/// must not block on anything but local storage.
pub trait ArchiveSink: Send + Sync {
    /// Append `turns` to the archive, tagged with the `summary` that
    /// replaces them.
    fn archive(&self, summary: &str, turns: &[(String, String)]) -> Result<(), String>;
}

/// The turns a compression is folding away.
///
/// Produced by [`Conversation::begin_compression`] and handed to
/// [`compress`]; the summary it returns is installed by
/// [`Conversation::commit_compression`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compression {
    /// The rolling summary produced by the previous round (`""` for the first).
    pub previous: String,
    /// The turns this round folds in, oldest first, including their speakers.
    pub turns: Vec<(String, String)>,
}

impl Compression {
    /// The turns as the compression round reads them: one `speaker: text`
    /// line each, bounded so the round's prompt cannot grow past the budget.
    pub fn transcript(&self) -> String {
        let mut out = String::new();
        for (speaker, text) in &self.turns {
            let line = format!("{speaker}: {text}\n");
            if out.len() + line.len() > MAX_RECENT_TURNS {
                break;
            }
            out.push_str(&line);
        }
        out
    }
}

/// Lines a person sent while a model round was still running.
///
/// The board used to refuse them: "wait for this round to finish" made the
/// person hold the thought until the supervisor answered, which for a planner
/// round is a model call plus a pass. The words are the one thing this program
/// must never drop, so they wait here instead and go out one per turn, in the
/// order they were typed.
#[derive(Default)]
pub struct PendingInputs {
    queue: std::collections::VecDeque<String>,
}

impl PendingInputs {
    /// How many lines may wait. Beyond this the person is typing into a void,
    /// and saying so is better than growing without bound.
    pub const CAP: usize = 20;

    /// Queue `text`, returning how many lines are waiting.
    ///
    /// An empty line is not queued: it is not something the person said.
    pub fn push(&mut self, text: &str) -> Result<usize, usize> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(self.queue.len());
        }
        if self.queue.len() >= Self::CAP {
            return Err(Self::CAP);
        }
        self.queue.push_back(text.to_string());
        Ok(self.queue.len())
    }

    /// The oldest waiting line, if any.
    pub fn pop(&mut self) -> Option<String> {
        self.queue.pop_front()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}
