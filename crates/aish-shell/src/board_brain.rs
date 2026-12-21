//! The supervisor's own conversation: one planner round per user turn, and
//! the rolling summary that keeps it inside budget.
//!
//! This module implements the board's contract for one ticket:
//!
//! - The supervisor's context is the rolling summary, the agenda, the
//!   monitored values and the person's current request. A worker's execution
//!   never enters it — only `you`/`sup` turns are recorded at all.
//! - At [`COMPRESS_AT_PERCENT`] of the context budget the dialogue is
//!   compressed: a no-tool summary round folds the oldest turns into the
//!   rolling summary, and the original words go to the durable archive
//!   ([`ArchiveSink`]) *before* they leave the context. Nothing is ever
//!   dropped silently, and a refused archive write leaves the dialogue
//!   untouched.
//! - The context keeps one rolling summary plus a few recent turns; the
//!   archive keeps every folded turn, tagged with the summary that replaced
//!   it, so the dialogue can be replayed round by round.
//!
//! The conversation is delimited by *turns*, not tokens: a turn is one
//! `you`/`sup` line, capped at [`MAX_INPUT`] bytes (a prompt-assembly budget,
//! not a judgement on what the person typed — the reply-side limits are the
//! ones in characters). Percentages are byte ratios against
//! [`CONTEXT_BUDGET`], which is the conservative stand-in for the model's own
//! window (the supervisor always has room left for the agenda and the
//! monitored values).
//!
//! The current request is never part of the compressed history: the shell
//! creates it only when its planner round starts, which is after any
//! compression. The planner prompt then names it once, in its own section, and
//! [`planner_context`] additionally strips a copy that a caller recorded
//! first, so the model never reads the same ask twice.

use std::collections::VecDeque;
use std::sync::Arc;

use std::borrow::Cow;

use aish_llm::{
    ChatMessage, ContentBlock, FunctionSpec, LlmResponse, LlmSession, MessageContent, StreamParser,
    ToolCall, ToolSpec,
};
use aish_supervisor::{
    memory::MemoryDraft,
    watch::{WatchItem, WatchProposal},
    PlanStep, View,
};
use serde::Deserialize;

use crate::supervisor_client::ScheduledRow;

/// The planner's system prompt.
///
/// The watch example is inlined rather than referenced: `concat!` only folds
/// literals, and a documented example that does not parse is worse than none.
/// `WatchKind` is a serde unit enum, so `"kind":"disk"` is the wire form —
/// `{"kind":"disk"}` would not deserialize. A test parses the example back
/// out of this string, so the two cannot drift.
const SYSTEM: &str = concat!(
    "You are the user's supervisor in an AI shell: a dispatcher and a reviewer, never an executor. ",
    "You have no shell, no file access and no way to probe a machine; the only way any work happens is a step you hand to a worker or to an external agent. ",
    "You decide who does the work, in what order it runs, and whether the result that comes back is acceptable. ",
    "Reply in the user's language. ",
    "When the supervisor_reply tool is available, call it exactly once with the decision object; the tool schema is authoritative for field names and limits, and the JSON text below repeats them only for the fallback when that tool is unavailable. ",
    "When the person only wants an answer — a status question, an explanation — reply in plain text with no JSON and call no tool. ",
    "Whenever the turn asks for work or changes the board, return exactly one JSON object: ",
    r#"{"message":"...","steps":[]}"#,
    " for conversation, or ",
    r#"{"message":"...","steps":[{"id":"stable-short-id","title":"short title","prompt":"worker instructions","depends_on":[],"priority":0,"acceptance":[]}]}"#,
    " for requested work. ",
    "Use the fewest steps that get the work done: a task one agent finishes in one turn is exactly ONE step. ",
    "Split only for genuinely different owners or workspaces (another agent, another repository), or for a dependency the person has to see between two stages. ",
    "Naming a coding tool and a small task means exactly one step: never split one agent's small job into probe, write and verify steps. ",
    "Express prerequisites with depends_on. ",
    "Every depends_on entry must be the id of a step in this same reply, or the id of a ticket already on the Agenda; a reference to anything else is dropped and reported, so name an Agenda ticket id to run after existing work. A session id is never a prerequisite. ",
    "Two kinds of worker receive a step. aish is the built-in worker: a full agent with bash, read, write, edit, grep, python and web access, always available, and the right default for ordinary file and command work. ",
    "omp, claude, codex, opencode and pi are external coding-agent CLIs: full multi-turn coding agents that read, edit and run code themselves. Name one only when the person named it. ",
    "Bare omp, codex or claude means that CLI tool — never OpenMP and never a library. ",
    "When the person names one of those tools for the work (e.g. 用 omp … / 调用 omp … / use claude …), put that instruction verbatim as the first line of the step prompt; the dispatcher reads it and hands the step to that tool. ",
    "If the person names a working directory (工作目录 / working directory / cwd), repeat it verbatim in the step prompt on its own line as `工作目录：\"<absolute path>\"` (quoted; spaces are preserved); the dispatcher reads that line to set the worker's current directory. ",
    "Every step prompt must be self-contained: the worker sees no conversation, no sibling step and no other ticket. ",
    "Never write \"based on the previous conclusion\", \"continue the plan\" or anything else that points at context the worker does not have; restate every fact and path the step needs. ",
    "Write each acceptance criterion as a verifiable OUTCOME about the work in the workspace, not merely a statement that the result card says so: a concrete result value, the path of a saved artifact, a test command with its numeric pass/fail outcome, or one decisive line per result. ",
    "Do not start a workspace-outcome criterion with 'the result card says': state the concrete outcome itself (a file changed, tests/ unchanged, a test command exits 0 with pass/fail counts) and require the card to cite the evidence. ",
    "For code or test work, require the exact test command and its pass/fail counts, and require that only the named files changed when the person asked; never require the inline raw output of a command, a file's full contents or a verbatim quote in the report: the reviewer sees only a bounded card, so such a criterion can never be met. ",
    "A criterion that cannot be judged from the result card plus the files and commands it names is badly written — rewrite it before returning the plan. ",
    "At most 16 steps per reply; a longer plan is refused whole, so split it into phases. ",
    "To propose monitoring, include an optional ",
    r#"watches: [{"spec":{...},"why":"..."}]"#,
    " (at most 6, in panel order) with the spec shaped like ",
    r#"{"spec":{"id":"disk-warning","name":"disk usage","kind":"disk","limit":90},"why":"root filesystem is filling up"}"#,
    ". Supported kinds: disk, load, memory, failed_units, command_failures, work_disk, command. ",
    "Use kind command for a custom numeric signal: put a read-only shell command in command (its stdout must start with one finite number) and optionally unit, above_is_bad and interval_secs (5-86400, default 30). ",
    "A command watch runs only after the person approves a card that shows the command; never claim it is already running. ",
    "Do not invent an unsupported probe. All watches need human approval. ",
    "When the person asks you to watch, follow or check a project, host, service, skill or recurring concern, summarize the durable focus in remember and propose a coherent ordered set of monitors in watches (set priority, higher first, to arrange focused monitors at the top). ",
    "Optional remember is an array of {\"kind\":\"preference|environment|focus\",\"text\":\"...\"} (at most 4, one line each): record standing preferences, environment facts, or a concise focus summary of what to watch; never credentials or transient chatter. ",
    "When the person ties a watch trigger to an action (for example \"when it fires, stop X\"), record the watch id, trigger condition, and exact concrete command or action in a focus remember entry using the person's words or the current state; never turn that trigger into a polling schedule. ",
    "To remove existing monitors, add ",
    r#"unwatch: ["<watch id>"]"#,
    " using only ids listed under Active monitors. Monitors are platform-side: never resume, stop, create or message a session to remove one. ",
    "To manage an existing session, add a `sessions` array of ",
    r#"{"action":"resume|stop|delete|query","id":"<session id>"}"#,
    " or ",
    r#"{"action":"create","goal":"..."}"#,
    " objects, using only ids listed under Sessions. ",
    "`resume` is valid only for a session whose lifecycle is idle, done or failed; never resume a running, waiting or conversing session. ",
    "`stop` cancels the running turn and keeps the session resumable; `delete` removes it for good, with no tombstone and no resume afterwards. ",
    "Use `delete` only when the person asks for the session to be removed; a request to stop, cancel or pause is a `stop`. ",
    "At most 8 session operations per reply; a longer list is refused whole and none of it runs, so split a bigger clean-up into several turns. ",
    "Set `message` to one or two sentences the person reads in the chat, and describe only what this reply does — ",
    "do not narrate an operation, step or watch you did not include, and do not repeat its fields as prose. ",
    "A reply that carries steps or session operations may leave `message` empty; never send an empty reply with nothing else. ",
    "When the turn asks nothing and only wants an answer, plain text is accepted as the `message`; ",
    "any plan, session operation, watch or schedule must still be the JSON object above, because prose is never parsed for structure. ",
    "Never wrap an action object in a sentence: it is refused rather than run. ",
    "Only when the person explicitly asks for something to happen periodically, add ",
    r#"schedule: {"every":"30m","kind":"command|goal","task":"...","acceptance":["..."]}"#,
    ". For a scheduled goal, list verifiable outcome acceptance criteria, the same as a step. Never schedule on your own initiative: a recurring job bills forever, so it must be the person's own words. ",
    "When the person names a clock time for one run instead, add ",
    r#"schedule: {"at":"17:00","kind":"command|goal","task":"...","acceptance":["..."]}"#,
    " — 24-hour local time, and the job fires once. Never put both `every` and `at` in one reply, and never invent a clock the person did not say. ",
    "Only when the person explicitly asks to cancel or delete a periodic task, add ",
    r#"unschedule: ["<timer id>"]"#,
    " using only the ids listed under Scheduled tasks. Never cancel a timer on your own initiative, and never put the task text where the id belongs: an id that is not on the board is refused and reported. ",
    "Never claim work has started or a watch is enabled. ",
    "Do not include tool output or hidden reasoning.",
);

/// Name of the control-plane tool the planner calls.
pub(crate) const SUPERVISOR_TOOL: &str = "supervisor_reply";

/// Control-plane sampling. The supervisor makes structured decisions, so it
/// runs colder than the interactive chat default.
pub(crate) const SUPERVISOR_TEMPERATURE: f64 = 0.2;

/// Output cap for one supervisor decision. A 16-step plan with prompts needs
/// more than the chat default; this is a cap, not a target.
pub(crate) const SUPERVISOR_MAX_TOKENS: u32 = 8_192;

/// How many tool-result repair rounds one decision may spend. A malformed or
/// invalid action is returned to the model as a tool error; two attempts (the
/// first answer plus one repair) keeps a bad model from looping.
pub(crate) const MAX_TOOL_REPAIRS: usize = 1;

/// Bytes the per-turn `<state>` block may occupy after section degradation.
const MAX_STATE: usize = 10_000;

/// The compression round's system prompt.
///
/// A summary is a rewrite, not a decision: it may not ask for work, may not
/// invent a watch, and must not copy a worker's output (it has none to copy).
const COMPRESS_SYSTEM: &str = concat!(
    "You maintain the rolling summary of a supervisor's conversation in an AI shell. ",
    "You are given the summary so far and the turns that no longer fit. ",
    "Return one plain-text summary that merges them, in the user's language. ",
    "Keep: what the person asked for, decisions already taken, open questions, ",
    "the state of the agenda and the monitored conditions. ",
    "Drop: greetings, repetitions, and anything already resolved. ",
    "Do not invent facts, do not ask questions, do not use tools, and do not ",
    "quote worker output. Output the summary only.",
);

/// Bytes of recent turns the planner is shown.
///
/// Equal to [`CONTEXT_BUDGET`] so the prompt view never truncates before the
/// compression trigger fires: a turn that leaves the prompt only leaves it
/// because a compression archived it first.
const MAX_RECENT_TURNS: usize = CONTEXT_BUDGET;
/// Bytes of rolling summary.
const MAX_SUMMARY: usize = 4_000;
/// Longest request the planner prompt carries, in bytes.
///
/// Bytes here, unlike the reply-side limits, because this bounds *what is sent
/// to a model* — a transport and token budget, not a person's sentence. A
/// Chinese request therefore gets fewer characters than an English one, which
/// is the safe direction for a request that is being truncated into a prompt
/// section; the reply-side limits (message, goals, step text) are the ones
/// measured in characters, because those are judged as the person's own words.
const MAX_INPUT: usize = 8_000;
/// Longest reply line, in characters.
///
/// Characters, not bytes: a Chinese reply is three bytes per character, so a
/// byte budget would clip it at a third of the length an English reply gets.
/// The line is display material only (nothing executes from it), so it is
/// clipped rather than refused — see [`reply_message`].
const MAX_MESSAGE: usize = 2_000;
/// Longest worker prompt inside a plan step, in characters.
///
/// Characters because a step's prompt is the worker's instructions, written in
/// the person's language: a byte budget would halve a Chinese prompt that says
/// the same thing as an English one.
const MAX_PROMPT: usize = 4_000;
/// Most steps one planner reply may dispatch.
///
/// A plan is refused whole past this: its dependency edges are the point, and a
/// truncated graph is a different plan. The prompt states the number so a model
/// that needs more splits the work into phases instead of losing all of it.
const MAX_STEPS: usize = 16;
/// Bytes of agenda the planner is shown.
const MAX_AGENDA: usize = 4_000;
/// Bytes of monitored values the planner is shown.
const MAX_WATCH: usize = 2_000;
/// Bytes of dispatch ladder the planner is shown.
///
/// The ladder is a comma-separated list of agent names, so this is a guard
/// against a pathological probe result rather than a real budget.
const MAX_BACKENDS: usize = 400;
/// Bytes of session list the planner is shown.
///
/// A session row is id, lifecycle and one bounded card line; the budget is
/// what keeps a long-lived daemon from turning "resume s3" into a prompt the
/// model never reaches the request in.
const MAX_SESSIONS: usize = 2_400;
/// Most sessions the planner is shown.
const MAX_SESSION_ROWS: usize = 24;
/// Bytes of scheduled-task list the planner is shown.
///
/// One line per timer carries the id the model must name to cancel it and the
/// person's own task words, so this is a guard against a task text long enough
/// to crowd out the request rather than a real budget.
const MAX_SCHEDULE: usize = 2_400;
/// Hard limit on the assembled prompt, above which the round is refused
/// rather than sent.
///
/// It is the sum of the section budgets (`MAX_RECENT_TURNS + MAX_SUMMARY`
/// for the dialogue, `MAX_AGENDA`, `MAX_WATCH`, `MAX_INPUT` for the request)
/// with headroom for the labels, so the per-section caps are what actually
/// bound a prompt — this one only catches a section that forgot its own.
/// The section caps add up to 16 000 + 4 000 (dialogue) + 4 000 (agenda) +
/// 2 400 (sessions) + 2 400 (scheduled tasks) + 2 000 (monitors) + 400
/// (dispatch ladder) + 1 500 (durable memory) + 8 000 (request) = 40 700, so
/// there is 1 300 of headroom for the fixed labels and separators.
const MAX_CONTEXT: usize = 42_000;

/// The supervisor conversation's budget, in bytes.
///
/// The header's context bar and the 60% compression trigger both read this,
/// so "half full" means the same thing to the person and to the shell.
pub const CONTEXT_BUDGET: usize = 16_000;

/// Percentage of [`CONTEXT_BUDGET`] at which the dialogue is compressed.
pub const COMPRESS_AT_PERCENT: usize = 60;

/// Bytes one summary call may fold in.
///
/// The same constant bounds that call's input, so a fold is exactly what the
/// summary covered. A dialogue bigger than this is folded in consecutive
/// rounds, and [`MAX_COMPRESSION_ROUNDS`] bounds how many of them one request
/// may spend before the answer goes out anyway.
const MAX_FOLD_BYTES: usize = MAX_RECENT_TURNS;

/// Summary rounds one request may spend getting the dialogue under budget.
///
/// Without a cap, one enormous paste could turn a single question into an
/// unbounded model bill; with it, a dialogue that is still too big after this
/// many rounds answers first and keeps shrinking on later requests. Each round
/// removes at least one turn, so the sequence always converges.
pub const MAX_COMPRESSION_ROUNDS: u8 = 4;

/// Turns kept verbatim after a compression.
///
/// The summary carries everything older; these keep the immediate
/// back-and-forth — the request and the reply it is still answering — which is
/// what a follow-up like "and then?" needs.
const KEEP_RECENT_TURNS: usize = 2;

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
fn deserialize_watches_or_single<'de, D>(deserializer: D) -> Result<Vec<WatchProposal>, D::Error>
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
struct ModelReply {
    /// The line for CHAT. Defaulted so a reply that only carries structure
    /// (a plan, a session operation) still deserializes: `reply_message`
    /// decides whether an absent line is acceptable for *this* reply, which
    /// serde cannot know.
    #[serde(default)]
    message: String,
    #[serde(default)]
    steps: Vec<serde_json::Value>,
    #[serde(
        default,
        alias = "watch",
        deserialize_with = "deserialize_watches_or_single"
    )]
    watches: Vec<WatchProposal>,
    #[serde(default)]
    remember: Vec<MemoryDraft>,
    /// Session operations. Defaulted so a reply written by an older prompt
    /// still parses.
    #[serde(default)]
    sessions: Vec<serde_json::Value>,
    /// A recurring task. Defaulted for the same reason.
    #[serde(default)]
    schedule: Option<ModelSchedule>,
    /// Timer ids to cancel. Defaulted so an older prompt's reply still parses.
    #[serde(default)]
    unschedule: Vec<String>,
    /// Active monitor ids to remove. Defaulted for older replies.
    #[serde(default)]
    unwatch: Vec<String>,
}

/// The wire shape of a schedule request.
#[derive(Deserialize)]
struct ModelSchedule {
    /// `every 30m` / `30m` / `1800`.
    #[serde(default)]
    every: String,
    /// An absolute local clock time for a one-shot (`17:00`). Exactly one of
    /// this and `every` may be set; both is a refusal, not a preference.
    #[serde(default)]
    at: String,
    /// `command` or `goal`; omitted means `goal`.
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    task: String,
    /// Outcomes the fired ticket's result card must evidence.
    #[serde(default)]
    acceptance: Vec<String>,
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

/// The next local occurrence of `HH:MM`, as unix seconds.
///
/// A clock time already past today means tomorrow: a person asking at 17:05
/// for "17 点" means the next five o'clock, and scheduling into the past would
/// fire the moment it is registered. The flag says which day it landed on, so
/// the CHAT line can say 今天 or 明天.
///
/// Accepts `17:00`, `17：00` (full-width colon), `17点`, `17点整`, `17时`. A bare
/// hour is unambiguous here — the field exists only for clock times — so `17`
/// is 17:00 rather than a refusal.
pub fn next_local_at(clock: &str, now: chrono::DateTime<chrono::Local>) -> Option<(u64, bool)> {
    let text = clock.trim().replace('：', ":");
    let (hour, minute) = if let Some((h, m)) = text.split_once(':') {
        (h.trim().parse::<u32>().ok()?, m.trim().parse::<u32>().ok()?)
    } else {
        let stripped = text
            .trim_end_matches('整')
            .trim_end_matches('点')
            .trim_end_matches('时')
            .trim();
        (stripped.parse::<u32>().ok()?, 0)
    };
    if hour > 23 || minute > 59 {
        return None;
    }
    use chrono::TimeZone;
    let today = now.date_naive();
    let at = today.and_hms_opt(hour, minute, 0)?;
    let candidate = chrono::Local.from_local_datetime(&at).single()?;
    if candidate > now {
        return Some((candidate.timestamp() as u64, true));
    }
    let tomorrow = today.succ_opt()?;
    let at = tomorrow.and_hms_opt(hour, minute, 0)?;
    let next = chrono::Local.from_local_datetime(&at).single()?;
    Some((next.timestamp() as u64, false))
}

/// The supervisor's dialogue: a rolling summary plus the turns since.
///
/// Only `record`, compression, and the percent getter mutate or read state;
/// every other method is a projection, so the panel can call them freely
/// while a round is in flight.
#[derive(Default)]
pub struct Conversation {
    /// Everything older than [`Self::turns`], already summarized.
    summary: String,
    /// Turns since the last compression, oldest first. Display/compression
    /// material: the raw words, without any per-turn state snapshot.
    turns: VecDeque<(String, String)>,
    /// Canonical provider messages, tagged with the display turn they belong
    /// to. A user turn is the person's request only; the live `<state>`
    /// observation is never persisted here. Assistant tool calls and their
    /// `tool` results are appended to the same turn, so the next request
    /// replays a standard ReAct trace and keeps its historical prefix stable.
    wire: VecDeque<(usize, ChatMessage)>,
    /// Bytes the display turns occupy (the raw words plus their labels).
    bytes: usize,
    /// Bytes the wire messages occupy. Tool results and the current turn's
    /// state snapshot are invisible to the raw-dialogue meter but fill the
    /// model's window; [`Self::percent`] and compression read the larger value.
    wire_bytes: usize,
    /// Durable archive of folded-away turns. `None` for a scratch conversation
    /// (a read-only filesystem, a bare test), which then never compresses:
    /// turns are only folded away once the archive has accepted them.
    archive: Option<Arc<dyn ArchiveSink>>,
    /// Applied to every turn as it is recorded, and to every summary as it is
    /// installed. The planner prompt and the archive both read from here, so
    /// this is the one place a credential typed on the panel can be stopped
    /// from reaching either.
    redactor: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
    /// Completed compression rounds, for diagnostics and tests.
    rounds: u32,
    /// Version of the currently installed summary. It increments only when a
    /// compression installs a new one, so a replayed prefix carries the same
    /// version until the context epoch actually changes.
    summary_version: u32,
}

/// Bytes of model-visible content in one wire message, excluding JSON
/// field names and punctuation. Used only for the context budget; the
/// provider's tokenizer is the real measure.
fn message_content_bytes(message: &ChatMessage) -> usize {
    match message.content.as_ref() {
        Some(MessageContent::Text(text)) => text.len(),
        Some(MessageContent::Blocks(blocks)) => blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text.len(),
                ContentBlock::ImageUrl { image_url } => image_url.url.len(),
            })
            .sum(),
        None => message
            .tool_calls
            .as_ref()
            .map(|calls| calls.iter().map(|call| call.arguments.len()).sum())
            .unwrap_or(0),
    }
}

impl Conversation {
    /// A conversation whose folded-away turns survive in `archive`.
    pub fn with_archive(archive: Option<Arc<dyn ArchiveSink>>) -> Self {
        Self {
            archive,
            ..Self::default()
        }
    }

    /// Give the conversation somewhere to archive folded-away turns.
    ///
    /// Idempotent: an already attached archive is kept, so opening the panel
    /// twice does not open a second database connection. Passing `None` is a
    /// no-op rather than a way to detach: a conversation that lost its
    /// archive would quietly stop compressing.
    pub fn attach_archive(&mut self, archive: Option<Arc<dyn ArchiveSink>>) {
        if self.archive.is_none() {
            self.archive = archive;
        }
    }

    /// Whether folded-away turns can be archived.
    pub fn has_archive(&self) -> bool {
        self.archive.is_some()
    }

    /// Install the redactor every recorded turn and installed summary passes
    /// through.
    ///
    /// Same shape and same rule as `AiHandler::set_secret_redactor`: the
    /// panel's dialogue is model input *and* durable archive content, so one
    /// scanner has to sit in front of both. It is a setter rather than a
    /// constructor argument because the shell builds the conversation before
    /// it builds its security manager.
    pub fn set_redactor(&mut self, redactor: Arc<dyn Fn(&str) -> String + Send + Sync>) {
        self.redactor = Some(redactor);
    }

    /// Whether recorded turns are being redacted.
    pub fn has_redactor(&self) -> bool {
        self.redactor.is_some()
    }

    /// A turn after the redactor has had it.
    ///
    /// Applied on the way in as well as on the way out: the archive keeps the
    /// words a compression removed, and a redactor that only ran when the
    /// prompt was assembled would leave the credential on disk.
    fn sanitize(&self, text: &str) -> String {
        match &self.redactor {
            Some(redact) => redact(text),
            None => text.to_string(),
        }
    }

    /// Append one turn.
    ///
    /// Only the two supervisors' voices are conversation: anything else is
    /// worker material and must not reach the planner's context
    /// (one ticket, one turn).
    pub fn record(&mut self, speaker: &str, text: &str) {
        if !matches!(speaker, "you" | "sup") {
            return;
        }
        let text = bounded(text, MAX_INPUT);
        if text.is_empty() {
            return;
        }
        let text = self.sanitize(text);
        if text.is_empty() {
            return;
        }
        self.bytes = self.bytes.saturating_add(speaker.len() + text.len() + 3);
        let wire = if speaker == "sup" {
            ChatMessage::assistant(text.clone())
        } else {
            ChatMessage::user(text.clone())
        };
        self.wire_bytes = self.wire_bytes.saturating_add(message_content_bytes(&wire));
        let turn_index = self.turns.len();
        self.turns.push_back((speaker.to_owned(), text));
        self.wire.push_back((turn_index, wire));
    }

    /// Append a host-authored line to the panel dialogue without putting it in
    /// the model's wire history.
    ///
    /// Used for the human-facing `message` carried inside a tool call and for
    /// host refusals: the person sees the line, but the model already has the
    /// tool call arguments and the tool result, so a second copy would only
    /// spend tokens and make the trace ambiguous.
    pub fn record_display(&mut self, speaker: &str, text: &str) {
        if !matches!(speaker, "you" | "sup") {
            return;
        }
        let text = bounded(text, MAX_INPUT);
        if text.is_empty() {
            return;
        }
        let text = self.sanitize(text);
        if text.is_empty() {
            return;
        }
        self.bytes = self.bytes.saturating_add(speaker.len() + text.len() + 3);
        self.turns.push_back((speaker.to_owned(), text));
    }

    /// Append the canonical tool-call/tool-result messages for the current
    /// turn.
    ///
    /// They belong to the user turn that asked for the work (the last display
    /// turn), not to a new dialogue line: the panel keeps showing the person's
    /// words and the assistant's final answer, while the model sees the
    /// standard ReAct trace.
    pub fn record_tool_messages(&mut self, messages: Vec<ChatMessage>) {
        if messages.is_empty() {
            return;
        }
        let turn_index = self.turns.len().saturating_sub(1);
        for message in messages {
            self.wire_bytes = self
                .wire_bytes
                .saturating_add(message_content_bytes(&message));
            self.wire.push_back((turn_index, message));
        }
    }

    /// The dialogue as the planner reads it: the rolling summary first, then
    /// the turns, oldest first.
    ///
    /// Truncation is a last resort, for a dialogue that has passed
    /// [`MAX_RECENT_TURNS`] with no compression available (no archive, or a
    /// refused write): the newest turns are kept, because the oldest are the
    /// ones a compression will fold first. With an archive, a compression
    /// fires at [`COMPRESS_AT_PERCENT`] long before that.
    ///
    /// Callers must read this *before* recording the turn they are about to
    /// send; [`planner_context`] additionally strips a request that was
    /// recorded first, so the request appears exactly once either way.
    pub fn recent(&self) -> String {
        let mut out = String::new();
        if !self.summary.is_empty() {
            out.push_str("summary: ");
            out.push_str(&self.summary);
            out.push('\n');
        }
        for (speaker, text) in self.kept_turns() {
            out.push_str(speaker);
            out.push_str(": ");
            out.push_str(text);
            out.push('\n');
        }
        out
    }

    /// The turns that fit the prompt budget, oldest first.
    ///
    /// Newest first while the budget lasts, then flipped back: an old turn is
    /// the one a compression is about to summarize, so it is the one a tight
    /// prompt may leave out.
    fn kept_turns(&self) -> Vec<&(String, String)> {
        let mut kept: Vec<&(String, String)> = Vec::new();
        let mut used = 0usize;
        for turn in self.turns.iter().rev() {
            let line = turn.0.len() + turn.1.len() + 3;
            if used + line > MAX_RECENT_TURNS && !kept.is_empty() {
                break;
            }
            used += line;
            kept.push(turn);
        }
        kept.reverse();
        kept
    }

    /// The conversation as real chat messages: one versioned summary system
    /// message (when a compression has installed one), then the turns that fit
    /// the budget as `user`/`assistant` messages.
    ///
    /// This is the transport form. [`Self::recent`] remains the flattened
    /// projection used by the fallback prompt and by the byte tests.
    pub fn history_messages(&self) -> Vec<ChatMessage> {
        let mut messages = Vec::new();
        if !self.summary.is_empty() {
            messages.push(ChatMessage::system(format!(
                "<rolling-summary version=\"{}\">\n{}\n</rolling-summary>",
                self.summary_version, self.summary
            )));
        }
        // The wire log is parallel to `turns`; both are trimmed to the same
        // suffix so the summary and the replayed messages describe one
        // contiguous history.
        let kept = self.kept_turns();
        let first = self.turns.len().saturating_sub(kept.len());
        messages.extend(
            self.wire
                .iter()
                .filter(|(turn, _)| *turn >= first)
                .map(|(_, message)| message.clone()),
        );
        messages
    }

    /// Version of the installed rolling summary; `0` means no compression has
    /// happened yet.
    pub fn summary_version(&self) -> u32 {
        self.summary_version
    }

    /// How full the supervisor's context is, in whole percent.
    pub fn percent(&self) -> u8 {
        let used = self.used_bytes().min(CONTEXT_BUDGET);
        ((used * 100) / CONTEXT_BUDGET) as u8
    }

    /// The larger of the display and wire payloads. A state-heavy turn is
    /// invisible to the raw-dialogue meter, but it is exactly what fills the
    /// model's window.
    fn used_bytes(&self) -> usize {
        self.bytes.max(self.wire_bytes)
    }

    /// Whether the next planner round should be preceded by a compression.
    pub fn needs_compression(&self) -> bool {
        self.used_bytes() * 100 >= CONTEXT_BUDGET * COMPRESS_AT_PERCENT
    }

    /// The turns a compression folds in, or `None` when none is due.
    ///
    /// One round folds a contiguous prefix of the dialogue, because a summary
    /// is a running rewrite: folding turns 0..k and keeping k..n is the only
    /// split where the summary is a faithful account of everything older than
    /// what the prompt shows.
    ///
    /// The prefix ends at whichever comes first:
    ///
    /// - [`KEEP_RECENT_TURNS`] turns short of the end, so the immediate
    ///   back-and-forth survives verbatim (a dialogue shorter than that is
    ///   folded whole: keeping nothing is better than a meter that can never
    ///   fall);
    /// - [`MAX_FOLD_BYTES`], the largest input one summary call accepts. A
    ///   longer dialogue shrinks over consecutive rounds, oldest first, instead
    ///   of handing a summary more than it can read.
    ///
    /// Pure: nothing is removed here. The main thread later hands the same
    /// [`Compression`] back to [`Self::commit_compression`], so what the
    /// archive receives is exactly what leaves the context.
    ///
    /// Without an archive nothing is offered: a round whose result could never
    /// be installed would only cost a model call.
    pub fn begin_compression(&self) -> Option<Compression> {
        if self.archive.is_none() || self.turns.is_empty() || !self.needs_compression() {
            return None;
        }
        // Leave the newest turns verbatim — unless that is the whole dialogue,
        // in which case all of it folds: two huge turns must still be able to
        // shrink, otherwise the meter would sit above the trigger with nothing
        // a round could do about it.
        let wanted = if self.turns.len() > KEEP_RECENT_TURNS {
            self.turns.len() - KEEP_RECENT_TURNS
        } else {
            self.turns.len()
        };
        let mut bytes = 0usize;
        let mut fold = 0usize;
        for turn in self.turns.iter().take(wanted) {
            let line = turn.0.len() + turn.1.len() + 3;
            if bytes + line > MAX_FOLD_BYTES {
                break;
            }
            bytes += line;
            fold += 1;
        }
        if fold == 0 {
            // A single turn larger than one summary call's input: it cannot be
            // folded without being archived unread, so the round is refused
            // and the turn stays in context. `MAX_INPUT` keeps this
            // unreachable by construction, and the test below pins it.
            return None;
        }
        Some(Compression {
            previous: self.summary.clone(),
            turns: self.turns.iter().take(fold).cloned().collect(),
        })
    }

    /// Archive one completed compression and only then drop its turns.
    ///
    /// The archive write comes first: a failed write leaves the dialogue
    /// exactly as it was, so a compression can never be the reason words are
    /// lost. The turns removed are the ones actually in front of the queue,
    /// not a count: a turn recorded while the round was in flight must
    /// survive.
    pub fn commit_compression(
        &mut self,
        compression: &Compression,
        summary: &str,
    ) -> Result<(), String> {
        let summary = summary.trim();
        if summary.is_empty() {
            return Err("compression summary is empty".to_string());
        }
        if summary.len() > MAX_SUMMARY {
            return Err("compression summary is too long".to_string());
        }
        if compression.turns.is_empty() {
            return Err("compression folded no turns".to_string());
        }
        // A summary is model output written from turns that were already
        // redacted on the way in, but it is also the text every later planner
        // prompt starts with, so it passes the redactor again before it is
        // stored. Cheap, and it closes the gap where the summarizer itself
        // reproduces a credential it inferred from context.
        let summary = self.sanitize(summary);
        let summary = summary.trim();
        if summary.is_empty() {
            return Err("compression summary is empty".to_string());
        }
        // No archive, no compression: dropping turns with nowhere to keep
        // them is exactly the silent loss this module exists to prevent.
        let Some(archive) = &self.archive else {
            return Err("no archive is configured for the supervisor dialogue".to_string());
        };
        archive.archive(summary, &compression.turns)?;
        let matched = self
            .turns
            .iter()
            .zip(&compression.turns)
            .take_while(|(here, there)| here == there)
            .count();
        for _ in 0..matched {
            self.turns.pop_front();
        }
        self.wire.retain(|(turn, _)| *turn >= matched);
        for (turn, _) in &mut self.wire {
            *turn = turn.saturating_sub(matched);
        }
        self.summary = summary.to_string();
        self.summary_version = self.summary_version.saturating_add(1);
        self.rounds = self.rounds.saturating_add(1);
        self.recount();
        Ok(())
    }

    /// Start a new conversation on the session that is now active.
    ///
    /// Called from `/resume` and `/fork`: the turns a person was reading belong
    /// to the session they left, and a planner that kept them would answer a
    /// new session with the old one's words (the cross-talk in the supervisor
    /// memory evidence). The **archive is deliberately kept**: its
    /// [`crate::session_transcript::TranscriptSessionHandle`] already points at
    /// the session just resumed, so clearing it would leave the conversation
    /// with nowhere to put folded turns — it would stop compressing, the
    /// meter would climb past the trigger, and `recent()` would then truncate
    /// the oldest turns *without* archiving them.
    pub fn reset(&mut self) {
        self.summary.clear();
        self.summary_version = 0;
        self.turns.clear();
        self.wire.clear();
        self.bytes = 0;
        self.wire_bytes = 0;
        self.rounds = 0;
    }

    /// How many compressions this conversation has completed.
    pub fn compression_rounds(&self) -> u32 {
        self.rounds
    }

    /// The rolling summary, as the archive last recorded it.
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// Turns currently held in context (summary excluded).
    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    fn recount(&mut self) {
        self.bytes = self.summary.len()
            + self
                .turns
                .iter()
                .map(|(speaker, text)| speaker.len() + text.len() + 3)
                .sum::<usize>();
        self.wire_bytes = self
            .wire
            .iter()
            .map(|(_, message)| message_content_bytes(message))
            .sum::<usize>();
    }
}

/// One supervisor planner round.
///
/// `history` is [`Conversation::history_messages`] taken *before* the current
/// request was recorded, so the model reads each turn once, in its own role.
/// The per-turn `<state>` snapshot and the request ride together in the last
/// user turn: state is volatile and must stay after the stable prefix.
/// `backends` is the dispatch ladder as the host knows it — the daemon's own
/// chain in daemon mode, the local probe otherwise — so a step prompt names an
/// agent that can actually be launched. `timers` is the live schedule: the
/// model can only cancel a task whose id it can read.
pub async fn respond(
    base: &LlmSession,
    text: &str,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    timers: &[ScheduledRow],
    backends: &str,
    memory: &str,
) -> Result<Reply, String> {
    let state = planner_state(view, watches, sessions, timers, backends, memory);
    let user = planner_user_message(text, &state);
    respond_messages(base, user, history, view, timers)
        .await
        .map(|planned| planned.reply)
}

/// One planner round: the decision plus the canonical tool-call/result
/// messages the next turn must replay.
#[derive(Debug, Clone)]
pub struct PlannedReply {
    pub reply: Reply,
    /// Assistant tool calls and `tool` results, in the order they were sent.
    /// Empty for a prose answer.
    pub transcript: Vec<ChatMessage>,
    /// The successful call, when the answer came from `supervisor_reply`.
    /// The shell replaces the last generic tool result with the application
    /// outcome before recording the transcript.
    pub tool_call: Option<ToolCall>,
}

/// The planner round over an already-assembled user turn.
///
/// The shell records the user request before this call and replays only that
/// request from history; the live `<state>` observation is part of this turn
/// alone. The returned transcript is what makes the next turn a standard ReAct
/// trace: assistant tool calls plus their `tool` results.
pub async fn respond_messages(
    base: &LlmSession,
    user: ChatMessage,
    history: &[ChatMessage],
    view: &View,
    timers: &[ScheduledRow],
) -> Result<PlannedReply, String> {
    let messages = planner_messages(history, user);
    tracing::debug!(
        messages = messages.len(),
        history_messages = history.len(),
        "supervisor planner context built"
    );
    let session = base.create_subsession();
    if !session.tool_specs().is_empty() {
        return Err("supervisor session unexpectedly has registered tools".into());
    }
    ask_planner(&session, messages, view, timers).await
}

/// The user turn sent for one planner round: the live state and the request as
/// two text parts of one message.
pub(crate) fn planner_user_message(text: &str, state: &str) -> ChatMessage {
    ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: format!("<state>\n{state}\n</state>"),
            },
            ContentBlock::Text {
                text: format!("<request>\n{}\n</request>", bounded(text, MAX_INPUT)),
            },
        ])),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    }
}

/// One model round of the supervisor control plane.
pub(crate) struct ModelTurn {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

/// Sampling for one control-plane completion.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlSampling {
    pub temperature: f64,
    pub max_tokens: u32,
}

impl ControlSampling {
    /// Validate sampling values configured for a control-plane role.
    ///
    /// Temperature uses the same `0.0..=2.0` range the settings panel accepts,
    /// and max_tokens must be positive: zero means "no cap" to the providers and
    /// would let a control-plane decision run without its finite output bound.
    /// The high end is capped at the supervisor's ceiling.
    pub(crate) fn bounded(temperature: f64, max_tokens: u32) -> Result<Self, String> {
        if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
            return Err(format!(
                "control-plane temperature must be between 0.0 and 2.0, got {temperature}"
            ));
        }
        if max_tokens == 0 {
            return Err("control-plane max_tokens must be greater than 0".into());
        }
        Ok(Self {
            temperature,
            max_tokens: max_tokens.min(SUPERVISOR_MAX_TOKENS),
        })
    }
}

/// Run one non-streaming completion with optional tools and normalize the
/// response through [`StreamParser`], so every dialect (OpenAI, Anthropic,
/// Responses, Gemini) yields the same text/tool/usage shape.
pub(crate) async fn one_shot(
    session: &LlmSession,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
) -> Result<ModelTurn, String> {
    // Respect a smaller configured budget; 8192 is the control-plane ceiling,
    // not a request to exceed the person's own cap.
    let max_tokens = session
        .max_tokens()
        .unwrap_or(SUPERVISOR_MAX_TOKENS)
        .min(SUPERVISOR_MAX_TOKENS);
    let sampling = ControlSampling {
        temperature: SUPERVISOR_TEMPERATURE,
        max_tokens,
    };
    one_shot_with_sampling(session, messages, tools, sampling).await
}

/// Run one control-plane completion with explicit, already-bounded sampling.
pub(crate) async fn one_shot_with_sampling(
    session: &LlmSession,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    sampling: ControlSampling,
) -> Result<ModelTurn, String> {
    let response = session
        .chat_completion_raw(
            messages,
            tools,
            false,
            Some(sampling.temperature),
            Some(sampling.max_tokens),
        )
        .await
        .map_err(|error| error.to_string())?;
    let json = match response {
        LlmResponse::Json(json) => json,
        LlmResponse::Stream(_) => {
            return Err("supervisor model returned a stream for a non-streaming request".into())
        }
    };
    let (text, _reasoning, tool_calls, usage) = StreamParser::parse_response(&json);
    if let Some(usage) = &usage {
        session.record_usage_public(usage.clone());
        tracing::debug!(
            prompt_tokens = usage.prompt_tokens,
            cached_tokens = usage.cached_tokens,
            completion_tokens = usage.completion_tokens,
            "supervisor model usage"
        );
    }
    Ok(ModelTurn { text, tool_calls })
}

/// The conversation as chat messages, with the request as the newest turn.
///
/// The state block and the request are separate text parts of one user turn:
/// the model sees a boundary, and a changing state value never moves the
/// historical prefix.
pub(crate) fn planner_messages(history: &[ChatMessage], user: ChatMessage) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(ChatMessage::system(SYSTEM));
    messages.extend_from_slice(history);
    messages.push(user);
    messages
}

/// The per-turn live state, with sections dropped lowest-priority first when
/// the whole block would exceed [`MAX_STATE`].
///
/// Priority is deliberate: durable memory and the Agenda drive decisions; the
/// session list supports explicit operations; timers and monitors are
/// read-only context; the dispatch ladder is a single line and is never worth
/// dropping before a monitor.
pub(crate) fn planner_state(
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    timers: &[ScheduledRow],
    backends: &str,
    memory: &str,
) -> String {
    let sections: [(&str, String, u8); 6] = [
        ("Supervisor memory", memory_section(memory), 5),
        (
            "Agenda and result summaries",
            format!("Agenda and result summaries:\n{}", agenda(view)),
            5,
        ),
        (
            "Sessions",
            format!(
                "Sessions (id, lifecycle, result card):\n{}",
                session_list(sessions)
            ),
            4,
        ),
        ("Scheduled tasks", schedule_section(timers), 3),
        (
            "Active monitors",
            format!("Active monitors:\n{}", monitor_list(watches)),
            2,
        ),
        ("Coding agents", backends_section(backends), 1),
    ];

    let keep = fit_sections(&sections, MAX_STATE);
    let mut out = String::new();
    for (index, (_, body, _)) in sections.iter().enumerate() {
        if keep[index] && !body.trim().is_empty() {
            out.push_str(body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}

/// Which state sections survive a byte budget, dropping the lowest priority
/// first. Kept out of [`planner_state`] so the policy is testable without
/// fabricating a board large enough to trip it.
fn fit_sections(sections: &[(&str, String, u8)], max: usize) -> Vec<bool> {
    let mut keep = vec![true; sections.len()];
    let mut remaining: usize = sections.iter().map(|(_, body, _)| body.len()).sum();
    let mut order: Vec<usize> = (0..sections.len()).collect();
    order.sort_by_key(|&index| sections[index].2);
    for &index in &order {
        if remaining <= max {
            break;
        }
        if sections[index].1.trim().is_empty() {
            continue;
        }
        remaining = remaining.saturating_sub(sections[index].1.len());
        keep[index] = false;
        tracing::warn!(
            section = sections[index].0,
            dropped_bytes = sections[index].1.len(),
            "supervisor state section dropped to fit the prompt budget"
        );
    }
    keep
}

/// Return the JSON object string a control-plane tool call supplied.
///
/// Providers normally send `function.arguments` as one object string, but some
/// wrap the object in a second JSON string. Accept that one unambiguous layer
/// and report why any other payload was refused, so the repair prompt and the
/// eventual notice name what the model actually sent instead of a bare "not a
/// JSON object".
pub(crate) fn tool_arguments_object(raw: &str) -> Result<Cow<'_, str>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("arguments were empty".into());
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
        format!(
            "arguments were not valid JSON ({} at line {}, column {})",
            err,
            err.line(),
            err.column()
        )
    })?;
    if let serde_json::Value::String(inner) = &value {
        let inner = inner.trim();
        if inner.starts_with('{') {
            let parsed: serde_json::Value = serde_json::from_str(inner).map_err(|err| {
                format!(
                    "arguments were a JSON string wrapping invalid JSON ({} at line {}, column {})",
                    err,
                    err.line(),
                    err.column()
                )
            })?;
            if parsed.is_object() {
                return Ok(Cow::Owned(inner.to_string()));
            }
        }
        return Err("arguments were a JSON string, not an object".into());
    }
    if value.is_object() {
        return Ok(Cow::Borrowed(trimmed));
    }
    let kind = match value {
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Null => "null",
        serde_json::Value::String(_) | serde_json::Value::Object(_) => unreachable!(),
    };
    Err(format!("arguments were a JSON {kind}, not an object"))
}

/// Whether an error means the provider rejected the tool declaration, so the
/// same conversation can be retried with the JSON fallback.
/// Run one control-plane tool loop: offer the decision tool, fall back to the
/// JSON protocol if the provider rejects tools, and return one repaired answer.
///
/// The caller owns the prompt, the parser, and the sampling override; this
/// helper owns the loop shape shared by review and proactive planners.
pub(crate) async fn run_control_plane_tool<T, P>(
    session: &LlmSession,
    mut messages: Vec<ChatMessage>,
    tool: &ToolSpec,
    tool_name: &str,
    role: &str,
    fields_hint: &str,
    sampling: Option<ControlSampling>,
    mut parse: P,
) -> Result<T, String>
where
    P: FnMut(&str) -> Result<T, String>,
{
    let mut with_tools = true;
    let mut tool_fallback_used = false;
    let mut repairs = 0usize;
    loop {
        let tools = if with_tools {
            Some(std::slice::from_ref(tool) as &[ToolSpec])
        } else {
            None
        };
        let turn = match sampling {
            Some(sampling) => one_shot_with_sampling(session, &messages, tools, sampling).await,
            None => one_shot(session, &messages, tools).await,
        };
        let turn = match turn {
            Ok(turn) => turn,
            Err(error) if with_tools && !tool_fallback_used && is_tool_rejection(&error) => {
                tracing::warn!(%error, role, "control-plane provider rejected tools; retrying with the JSON fallback");
                with_tools = false;
                tool_fallback_used = true;
                continue;
            }
            Err(error) => return Err(error),
        };

        let Some(call) = turn
            .tool_calls
            .iter()
            .find(|call| call.name == tool_name)
            .cloned()
        else {
            return parse(&turn.text.unwrap_or_default());
        };

        let arguments = match tool_arguments_object(&call.arguments) {
            Ok(arguments) => arguments,
            Err(reason) => {
                let error = format!(
                    "{role} tool arguments must be one JSON object with the {fields_hint} fields ({reason})"
                );
                if repairs < MAX_TOOL_REPAIRS {
                    repairs += 1;
                    messages.push(assistant_tool_message(&call));
                    messages.push(tool_error_message(&call, &error));
                    continue;
                }
                return Err(error);
            }
        };

        match parse(&arguments) {
            Ok(reply) => return Ok(reply),
            Err(error) if repairs < MAX_TOOL_REPAIRS => {
                tracing::warn!(%error, role, "control-plane reply rejected; asking for a repair");
                repairs += 1;
                messages.push(assistant_tool_message(&call));
                messages.push(tool_error_message(&call, &error));
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn is_tool_rejection(error: &str) -> bool {
    let text = error.to_ascii_lowercase();
    let bad_request = text.contains("400")
        || text.contains("422")
        || text.contains("bad request")
        || text.contains("invalid request");
    bad_request
        && (text.contains("tool")
            || text.contains("function")
            || text.contains("unknown field")
            || text.contains("additional properties"))
}

/// The assistant turn that asked for a tool, replayed before its result.
pub(crate) fn assistant_tool_message(call: &ToolCall) -> ChatMessage {
    ChatMessage {
        role: "assistant".into(),
        content: None,
        tool_calls: Some(vec![call.clone()]),
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    }
}

/// A structured tool error the model can repair against in the same round.
pub(crate) fn tool_error_message(call: &ToolCall, error: &str) -> ChatMessage {
    ChatMessage::tool_result(
        call.id.clone(),
        serde_json::json!({"ok": false, "error": error}).to_string(),
    )
}

/// The host's acknowledgement of an accepted decision. Recorded as the `tool`
/// result beside the assistant's call, so the next turn replays a standard
/// ReAct trace instead of a prose paraphrase of it.
fn tool_success_message(call: &ToolCall, reply: &Reply) -> ChatMessage {
    // The host has not applied the decision yet; the application outcome
    // replaces this placeholder with the actual saved count before it is
    // replayed. Reporting zero here keeps an unapplied draft from reading as a
    // stored memory.
    ChatMessage::tool_result(
        call.id.clone(),
        planner_tool_result(reply, &[], &[], 0, &[]),
    )
}

/// The `tool` result the shell records after applying a planner decision.
///
/// `results` are the host's own outcome lines (created tickets, session
/// operations, registration failures), `created` is the ids `accept_plan`
/// returned, `remembered` is how many memory drafts were actually saved, and
/// `remember_errors` names the drafts that could not be. The result is built
/// after application, so `ok` describes what happened rather than what the
/// model asked for.
pub(crate) fn planner_tool_result(
    reply: &Reply,
    results: &[String],
    created: &[String],
    remembered: usize,
    remember_errors: &[String],
) -> String {
    let ok = remember_errors.is_empty()
        && !results.iter().any(|line| {
            line.contains("失败")
                || line.contains("未注册")
                || line.contains("无法")
                || line.contains("没有")
        });
    serde_json::json!({
        "ok": ok,
        "results": results,
        "created": created,
        "steps": reply.steps.len(),
        "sessions": reply.sessions.actions.len(),
        "watches": reply.watches.len(),
        "remember": remembered,
        "errors": remember_errors,
        "schedule": reply.schedule.is_some(),
        "unschedule": reply.unschedule.len(),
        "unwatch": reply.unwatch.len(),
        "refused": reply.refused,
        "ignored_deps": reply.ignored_deps,
    })
    .to_string()
}

/// Maximum number of monitor proposals in one planner reply.
const MAX_WATCH_PROPOSALS: usize = 6;

/// The JSON schema of one monitor spec, shared by planner and slow judge.
pub(crate) fn watch_spec_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "name": {"type": "string"},
            "kind": {"type": "string", "enum": ["disk", "load", "memory", "failed_units", "command_failures", "work_disk", "command"]},
            "unit": {"type": "string"},
            "limit": {"type": "number"},
            "above_is_bad": {"type": "boolean"},
            "command": {"type": "string", "description": "Required for kind=command: a read-only shell probe whose stdout starts with one finite number."},
            "interval_secs": {"type": "integer", "minimum": aish_supervisor::watch::MIN_COMMAND_INTERVAL_SECS, "maximum": aish_supervisor::watch::MAX_COMMAND_INTERVAL_SECS, "description": "Seconds between samples for kind=command; default 30."},
            "priority": {"type": "integer", "minimum": -100, "maximum": 100, "description": "Panel ordering weight; higher appears first."}
        },
        "required": ["id", "name", "kind", "limit"]
    })
}

/// The JSON schema of one planner/slow-judge memory summary.
pub(crate) fn memory_draft_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "kind": {"type": "string", "enum": ["preference", "environment", "focus"], "description": "Use focus for what the person asked the supervisor to watch or check (project, host, service, skill)."},
            "text": {"type": "string", "minLength": 4, "maxLength": aish_supervisor::memory::MAX_ENTRY_CHARS}
        },
        "required": ["kind", "text"]
    })
}

/// The control-plane tool: one decision object, the same fields the JSON
/// fallback accepts. The schema — not a prose paragraph — owns field names,
/// enumerations and array caps.
pub(crate) fn supervisor_tool() -> ToolSpec {
    let step = serde_json::json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Stable short id, unique in this reply."},
            "title": {"type": "string", "description": "One line shown on the board."},
            "prompt": {"type": "string", "description": "Self-contained worker instructions."},
            "depends_on": {"type": "array", "items": {"type": "string"}, "description": "Step ids in this reply or Agenda ticket ids."},
            "priority": {"type": "integer", "minimum": 0, "maximum": 255},
            "acceptance": {"type": "array", "items": {"type": "string"}, "description": "Verifiable outcomes; each must be evidenced by the result card or a saved artifact."}
        },
        "required": ["id", "title", "prompt"]
    });
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "message": {"type": "string", "description": "One or two sentences the person reads in chat; may be empty for an action-only reply."},
            "steps": {"type": "array", "maxItems": MAX_STEPS, "items": step},
            "sessions": {
                "type": "array",
                "maxItems": 8,
                "items": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["create", "resume", "stop", "delete", "query"]},
                        "id": {"type": "string", "description": "Required for every action except create."},
                        "goal": {"type": "string", "description": "Required for create."}
                    },
                    "required": ["action"]
                }
            },
            "watches": {
                "type": "array",
                "maxItems": MAX_WATCH_PROPOSALS,
                "description": "Ordered monitor proposals; each still requires approval before installation.",
                "items": {
                    "type": "object",
                    "properties": {
                        "spec": watch_spec_schema(),
                        "why": {"type": "string", "maxLength": 500}
                    },
                    "required": ["spec", "why"]
                }
            },
            "remember": {
                "type": "array",
                "maxItems": aish_supervisor::memory::MAX_MEMORY_DRAFTS,
                "description": "Durable one-line summaries: standing preference, environment fact, or focus summary of what to watch/check.",
                "items": memory_draft_schema()
            },
            "schedule": {
                "type": "object",
                "properties": {
                    "every": {"type": "string", "description": "Period such as 30m; use this or at, never both."},
                    "at": {"type": "string", "description": "Local clock time such as 17:00 for a one-shot."},
                    "kind": {"type": "string", "enum": ["command", "goal"]},
                    "task": {"type": "string"},
                    "acceptance": {"type": "array", "items": {"type": "string"}, "description": "Verifiable outcomes; each must be evidenced by the result card or a saved artifact."}
                },
                "required": ["task"]
            },
            "unschedule": {"type": "array", "items": {"type": "string"}},
            "unwatch": {"type": "array", "maxItems": 32, "items": {"type": "string"}, "description": "Active monitor ids to remove; use only ids listed under Active monitors."}
        }
    });
    ToolSpec {
        r#type: "function".into(),
        function: FunctionSpec {
            name: SUPERVISOR_TOOL.into(),
            description: "Submit the single supervisor decision for this turn. Call once for any turn that asks for work or changes the board; do not also write the decision as prose.".into(),
            parameters,
        },
    }
}

/// Ask the planner once, repairing an invalid tool payload through a tool
/// result instead of failing the whole turn.
async fn ask_planner(
    session: &LlmSession,
    messages: Vec<ChatMessage>,
    view: &View,
    timers: &[ScheduledRow],
) -> Result<PlannedReply, String> {
    let tool = supervisor_tool();
    let mut messages = messages;
    let mut transcript: Vec<ChatMessage> = Vec::new();
    let mut with_tools = true;
    let mut tool_fallback_used = false;
    let mut repairs = 0usize;
    let mut empty_retries = 0u8;

    loop {
        let tools = if with_tools {
            Some(std::slice::from_ref(&tool) as &[ToolSpec])
        } else {
            None
        };
        let turn = match one_shot(session, &messages, tools).await {
            Ok(turn) => turn,
            Err(error) if with_tools && !tool_fallback_used && is_tool_rejection(&error) => {
                tracing::warn!(%error, "supervisor provider rejected tools; retrying with the JSON fallback");
                with_tools = false;
                tool_fallback_used = true;
                continue;
            }
            Err(error) => return Err(error),
        };

        let Some(call) = turn
            .tool_calls
            .iter()
            .find(|call| call.name == SUPERVISOR_TOOL)
            .cloned()
        else {
            // A provider can hallucinate a tool name outside the one we
            // offered. Giving it a tool error to repair against is better than
            // reading an empty content field as "no answer".
            if let Some(other) = turn.tool_calls.first().cloned() {
                if repairs < MAX_TOOL_REPAIRS {
                    repairs += 1;
                    let assistant = assistant_tool_message(&other);
                    let error = tool_error_message(
                        &other,
                        &format!(
                            "unknown tool `{}`; call `{}` with one JSON decision object",
                            other.name, SUPERVISOR_TOOL
                        ),
                    );
                    messages.push(assistant.clone());
                    messages.push(error.clone());
                    transcript.push(assistant);
                    transcript.push(error);
                    continue;
                }
                return Err(format!(
                    "supervisor called unknown tool `{}` instead of `{}`",
                    other.name, SUPERVISOR_TOOL
                ));
            }
            let raw = turn.text.unwrap_or_default();
            if raw.trim().is_empty() {
                if empty_retries == 0 {
                    empty_retries = 1;
                    tracing::warn!(
                        "supervisor returned an empty response; retrying the planning round once"
                    );
                    continue;
                }
                return Err("supervisor returned no answer".into());
            }
            // The fallback protocol and a plain conversational answer both
            // arrive as content; the shared parser decides which it is.
            return parse_reply_with_board(&raw, view, timers).map(|reply| PlannedReply {
                reply,
                transcript,
                tool_call: None,
            });
        };

        let arguments = match tool_arguments_object(&call.arguments) {
            Ok(arguments) => arguments,
            Err(reason) => {
                if repairs < MAX_TOOL_REPAIRS {
                    repairs += 1;
                    let assistant = assistant_tool_message(&call);
                    let error = tool_error_message(
                        &call,
                        &format!(
                            "arguments must be one JSON object with the decision fields ({reason})"
                        ),
                    );
                    messages.push(assistant.clone());
                    messages.push(error.clone());
                    transcript.push(assistant);
                    transcript.push(error);
                    continue;
                }
                return Err(format!(
                    "supervisor tool arguments are not a JSON object ({reason})"
                ));
            }
        };

        match parse_reply_with_board(&arguments, view, timers) {
            Ok(reply) => {
                transcript.push(assistant_tool_message(&call));
                transcript.push(tool_success_message(&call, &reply));
                return Ok(PlannedReply {
                    reply,
                    transcript,
                    tool_call: Some(call),
                });
            }
            Err(error) if repairs < MAX_TOOL_REPAIRS => {
                tracing::warn!(%error, "supervisor tool reply rejected; asking for a repair");
                repairs += 1;
                let assistant = assistant_tool_message(&call);
                let error = tool_error_message(&call, &error);
                messages.push(assistant.clone());
                messages.push(error.clone());
                transcript.push(assistant);
                transcript.push(error);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Accept bare JSON or one explicitly labelled JSON block with optional prose.
///
/// `Ok(None)` is a reply that carries no object at all: prose. Whether prose
/// answers the turn is the caller's decision — a conversational turn's answer
/// *is* words (`parse_reply`), while a review's answer is a decision and
/// therefore still requires the object
/// ([`parse_review`](crate::board_review::parse_review)) — but every
/// *malformed* attempt at an object is an error here, because guessing which of
/// two blocks the model meant is how a plan gets silently dropped.
///
/// Only a `json` fence is structure. A reply that quotes a config in a `yaml`
/// or unlabelled block is prose: it is a conversational answer that happens to
/// contain a fence, and refusing it would lose the answer over its formatting.
/// Prose that *wraps* an action object is refused later, by
/// [`parse_reply_allowing`] — not here, because this function's job is to find
/// the body, not to judge the turn.
pub(crate) fn response_json_body(raw: &str) -> Result<Option<&str>, String> {
    let raw = raw.trim();
    // A reply that opens `{` has promised the reply object, so it is parsed
    // strictly: a malformed one is reported (`invalid supervisor object`)
    // instead of being shown to the person as chat prose. Nothing else is
    // structure — not a leading `[` (`"[1/3] s1 done"` is a sentence), and not
    // a fence labelled anything but `json`.
    if raw.starts_with('{') {
        return Ok(Some(raw));
    }
    let Some((prefix, fenced)) = raw.split_once("```json") else {
        return Ok(None);
    };
    let close = fenced
        .find("```")
        .ok_or("supervisor JSON block is incomplete")?;
    let suffix = fenced[close + 3..].trim();
    if prefix.contains("```") || suffix.contains("```") {
        return Err("supervisor response contains multiple code blocks".into());
    }
    let body = fenced[..close].trim();
    if body.is_empty() {
        return Err("supervisor JSON block is empty".into());
    }
    Ok(Some(body))
}

/// Whether `text` carries an action-shaped JSON object somewhere inside it.
///
/// The reply shape is the whole object, one `json` fence, or words. An object
/// embedded mid-sentence is none of those, and it is detected only in order to
/// refuse the turn: showing it as prose would put a plan in CHAT that the board
/// never ran, and pulling it out would be the extraction this module promises
/// never to do. Only action keys count, so a sentence that quotes unrelated
/// JSON — or a `yaml` fence — stays prose.
pub(crate) fn embeds_action(text: &str) -> bool {
    const ACTION_KEYS: [&str; 7] = [
        "steps",
        "sessions",
        "watches",
        "watch",
        "remember",
        "schedule",
        "unschedule",
    ];
    // Cheap reject first: a sentence that never names one of the action keys
    // cannot wrap an action, so the parser below never runs on ordinary prose
    // that happens to contain braces.
    if !ACTION_KEYS.iter().any(|key| text.contains(*key)) {
        return false;
    }
    // `serde_json`'s streaming reader is what makes the brace scan correct: it
    // skips braces inside strings (`{"prompt":"use { here"}`) and stops at the
    // end of the first value, so no hand-written depth counter has to agree
    // with the JSON grammar.
    for (start, _) in text.match_indices('{') {
        let mut values =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        let Some(Ok(serde_json::Value::Object(fields))) = values.next() else {
            continue;
        };
        if ACTION_KEYS.iter().any(|key| fields.contains_key(*key)) {
            return true;
        }
    }
    false
}

/// Validate a planner or review reply before dispatching any action.
///
/// Every field is checked before anything runs, and the checks are all
/// *recoverable or whole*: a plan is refused whole (a truncated dependency
/// graph is a different plan), a session batch is refused whole and reported,
/// and prose is bounded rather than treated as a defect. What is never done is
/// executing part of a batch and quietly dropping the rest — the person would
/// have no way to tell which operations took effect.
///
/// A conversational turn may answer in plain prose: a status question ("what is
/// running?") has a sentence for an answer, and refusing it made the supervisor
/// report "规划失败" for a turn that had nothing to plan. Prose is accepted
/// **only** as a message — it can carry no step, session operation, watch or
/// schedule, so a plain-text answer cannot execute anything. Anything that
/// *looks* like structure (a reply that opens `{`, or a `json` fence) is still
/// parsed and validated strictly; a malformed object is an error, never
/// silently demoted to prose. A sentence that quotes *unrelated* JSON keeps its
/// words, while a sentence — or a JSON array — that wraps an action object (one
/// with `steps` / `sessions` / `watch` / `schedule` / `unschedule`) is refused
/// rather than shown as chat prose the board never acted on: see
/// [`embeds_action`].
///
/// `extra_structure` says the caller's own field carries what this turn does.
///
/// A review carries `accept`, which is a decision even when there is no
/// narration and no plan; that is how the review check reaches the message
/// check without this module having to know about reviews.
pub(crate) fn parse_reply_allowing(raw: &str, extra_structure: bool) -> Result<Reply, String> {
    parse_reply_core(raw, extra_structure, None, None)
}

/// The strict parser with no extra structure and no Agenda ids.
///
/// Only the tests use this shape: the planner path goes through
/// [`parse_reply_with_board`], and a review goes through
/// [`parse_reply_allowing`] with its own `accept` bit.
#[cfg(test)]
pub(crate) fn parse_reply(raw: &str) -> Result<Reply, String> {
    parse_reply_allowing(raw, false)
}

/// The planner path's parser: a plan may also wait on tickets already on the
/// Agenda, and may cancel a timer that is actually on the board.
///
/// `depends_on` has two legal id spaces — the steps of this same reply and the
/// tickets listed under Agenda. The parser in `aish-supervisor` sees only the
/// reply, so the board's ids are supplied here, from `view`; session ids are
/// excluded because a session is independent work, not a prerequisite a new
/// step can wait on.
///
/// A reference to neither space is **filtered out and reported**, not refused:
/// one bad edge used to fail the whole plan with a message that named no id, so
/// the model could only repeat the same mistake. The step keeps its remaining
/// edges (or becomes a root) and reaches the person again through
/// [`Reply::ignored_deps`]. Everything else — a duplicated id, a cycle, a
/// missing id — is still refused whole.
///
/// `timers` is the same rule for `unschedule`: an id on this list is applied,
/// an id that is not is reported through [`Reply::refused`] and the rest of the
/// turn still runs.
pub(crate) fn parse_reply_with_board(
    raw: &str,
    view: &View,
    timers: &[ScheduledRow],
) -> Result<Reply, String> {
    let known = agenda_ids(view);
    parse_reply_core(raw, false, Some(&known), Some(timers))
}

/// The ids a `depends_on` entry may name besides this reply's own steps.
///
/// Sessions share the ticket space (`aish_supervisor::hub::SESSION_ID_PREFIX`),
/// and a session row is a ticket with its own lifecycle, but a new step waiting
/// on one is a request the person did not make: the prompt lists sessions in
/// their own section for lifecycle operations, never as prerequisites.
fn agenda_ids(view: &View) -> Vec<String> {
    view.rows()
        .iter()
        .filter(|row| !row.id.starts_with(aish_supervisor::hub::SESSION_ID_PREFIX))
        .map(|row| row.id.clone())
        .collect()
}

/// Drop `depends_on` entries that name neither a step of this reply nor an
/// Agenda ticket, collecting one `step "b" → "ghost"` line per dropped edge.
///
/// Both wire spellings are filtered (`depends_on` and its `prereqs` /
/// `dependsOn` aliases) because the supervisor parser accepts either.
fn filter_unknown_deps(steps: &mut [serde_json::Value], agenda: &[String]) -> Vec<String> {
    const EDGE_KEYS: [&str; 3] = ["depends_on", "prereqs", "dependsOn"];
    let mut legal: std::collections::HashSet<String> = agenda.iter().cloned().collect();
    for step in steps.iter() {
        if let Some(id) = step.get("id").and_then(|value| value.as_str()) {
            legal.insert(id.trim().to_string());
        }
    }
    let mut ignored = Vec::new();
    for step in steps.iter_mut() {
        let Some(fields) = step.as_object_mut() else {
            continue;
        };
        let label = fields
            .get("id")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        for key in EDGE_KEYS {
            let Some(list) = fields.get_mut(key).and_then(|value| value.as_array_mut()) else {
                continue;
            };
            list.retain(|dep| {
                // A non-string entry is a malformed reply, not an unknown id:
                // it is left in place so the plan parser refuses the turn by
                // name instead of this filter silently deleting it.
                let Some(target) = dep.as_str().map(str::trim) else {
                    return true;
                };
                let keep = legal.contains(target);
                if !keep {
                    ignored.push(format!("step \"{label}\" → \"{target}\""));
                }
                keep
            });
        }
    }
    ignored
}

/// The one reply parser; `agenda` decides how unknown edges are treated and
/// `timers` how unknown cancellations are.
///
/// `None` is the strict path (a review, or a caller with no board): an edge to
/// an id outside the reply is a refusal, and no timer may be cancelled. `Some`
/// is the planner path: the ids are legal targets, anything else is filtered
/// and reported.
fn parse_reply_core(
    raw: &str,
    extra_structure: bool,
    agenda: Option<&[String]>,
    timers: Option<&[ScheduledRow]>,
) -> Result<Reply, String> {
    let Some(body) = response_json_body(raw)? else {
        // No object at all: the reply is prose. It answers the turn as a
        // message and nothing else — the empty structure below is what makes
        // that a guarantee rather than a convention.
        //
        // Structure that arrived as part of a sentence is a different thing.
        // Reading it as prose would show a plan in CHAT that the board never
        // ran, and extracting it would be guessing structure out of arbitrary
        // text — so the reply is reported with the fix ("as the whole reply or
        // inside one ```json block") instead of being either executed or
        // silently displayed.
        if embeds_action(raw) {
            return Err(
                "supervisor response embeds a JSON action outside a json fence; return it as the whole reply or inside one ```json block, or send words only"
                    .into(),
            );
        }
        return Ok(Reply {
            message: reply_message(raw.trim(), extra_structure)?,
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: aish_supervisor::hub::SessionBatch::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        });
    };
    let parsed: ModelReply = serde_json::from_str(body).map_err(|err| {
        format!(
            "invalid supervisor object at line {}, column {}",
            err.line(),
            err.column()
        )
    })?;
    if parsed.steps.len() > MAX_STEPS {
        return Err(format!(
            "supervisor plan has too many steps (max {MAX_STEPS})"
        ));
    }
    let mut ignored_deps = Vec::new();
    let mut raw_steps = parsed.steps;
    let steps = if raw_steps.is_empty() {
        Vec::new()
    } else {
        // Only the planner path may repair edges: it has the board, so an id
        // outside the reply can be told apart from a hallucinated one. The
        // strict path (`agenda == None`) parses the reply untouched and refuses
        // the whole plan, which is what a review needs.
        let known: &[String] = match agenda {
            Some(agenda) => {
                ignored_deps = filter_unknown_deps(&mut raw_steps, agenda);
                agenda
            }
            None => &[],
        };
        let encoded = serde_json::to_string(&raw_steps).map_err(|error| error.to_string())?;
        aish_supervisor::parse_plan_with_known(&encoded, known)
            .map_err(|error| format!("supervisor plan rejected: {}", error.reason()))?
    };
    if steps.iter().any(|step| {
        step.id.chars().count() > 64
            || step.title.chars().count() > 200
            || step.prompt.trim().is_empty()
            || step.prompt.chars().count() > MAX_PROMPT
            || step.depends_on.len() > MAX_STEPS
            || step.acceptance.len() > 16
            || step
                .acceptance
                .iter()
                .any(|line| line.chars().count() > 500)
    }) {
        return Err("supervisor plan exceeds its safety limits".into());
    }
    if parsed.watches.len() > MAX_WATCH_PROPOSALS {
        return Err(format!(
            "too many monitor proposals (max {MAX_WATCH_PROPOSALS})"
        ));
    }
    for watch in &parsed.watches {
        // The kind enum is enforced by `WatchKind`'s serde implementation;
        // `validate` covers the spec, and the justification is checked here
        // because a card with no reason asks a person to approve a mystery.
        watch.validate()?;
    }
    let remember = aish_supervisor::memory::validated_drafts(parsed.remember)
        .map_err(|error| format!("invalid memory draft: {error}"))?;
    // Session operations are validated by shape and budget here; whether the
    // named session exists or may be resumed belongs to the supervisor command
    // the operation becomes, which is the only place with the live state. An
    // unusable batch comes back *refused* rather than as an error, so the plan
    // and the message of the same turn are not thrown away with it.
    let sessions = aish_supervisor::hub::parse_session_actions(&parsed.sessions);
    let mut refused = Vec::new();
    // A cancellation is filtered against the live schedule for the same reason
    // an edge is filtered against the Agenda: the model can only know an id it
    // was shown, and one it invented must be reported instead of failing the
    // plan or silently pretending the job is gone. Only the planner path has a
    // schedule to check, so the strict path fills nothing here.
    let unschedule = match timers {
        Some(timers) => filter_unschedule(parsed.unschedule, timers, &mut refused),
        None => Vec::new(),
    };
    // Monitor removal is planner-only, like timer cancellation. The active
    // watch list is validated at apply time through `remove_watch`, which has
    // the live state; the strict review path ignores the field entirely.
    let unwatch = match timers {
        Some(_) => filter_unwatch(parsed.unwatch),
        None => Vec::new(),
    };
    let structured = extra_structure
        || !steps.is_empty()
        || !sessions.is_empty()
        || !parsed.watches.is_empty()
        || (agenda.is_some() && !remember.is_empty())
        || parsed.schedule.is_some()
        || !unschedule.is_empty()
        || !unwatch.is_empty();
    let message = reply_message(parsed.message.trim(), structured)?;
    // A schedule is the one reply field that outlives the turn, so it is
    // validated against the person's own words rather than trusted: a model
    // that could turn any request into a repeating job would bill forever from
    // a single sentence. The intent check reads the *unclipped* message so a
    // long reply cannot lose the "every …" that justified the timer.
    //
    // A refusal drops the timer and keeps the turn. Both halves matter: the
    // guard's whole job is to *not* register the job, and reporting why is what
    // stops a reply that said "check the CI hourly" from being read as though
    // the timer exists. The message and plan beside it are unaffected, because
    // neither of them is the recurring job the guard just refused.
    let schedule = match parsed.schedule {
        Some(schedule) => match parse_schedule_request(&schedule, parsed.message.trim()) {
            Ok(request) => Some(request),
            Err(reason) => {
                refused.push(format!("▲ 未注册定时任务：{reason}"));
                None
            }
        },
        None => None,
    };
    Ok(Reply {
        message,
        steps,
        watches: parsed.watches,
        remember,
        sessions,
        schedule,
        unschedule,
        unwatch,
        refused,
        ignored_deps,
    })
}

/// Keep the timer ids this reply may cancel, reporting the rest.
///
/// Order and dedup are part of the promise: two ids that name the same timer
/// must produce one cancellation and one CHAT line, not two. A refused id is
/// reported once as well, so a model that repeats a hallucinated id does not
/// flood CHAT.
fn filter_unschedule(
    ids: Vec<String>,
    timers: &[ScheduledRow],
    refused: &mut Vec<String>,
) -> Vec<String> {
    let known: std::collections::HashSet<&str> =
        timers.iter().map(|timer| timer.id.as_str()).collect();
    let mut accepted = Vec::new();
    for id in dedup_trimmed_ids(ids, None, None) {
        if !known.contains(id.as_str()) {
            refused.push(format!(
                "· 没有 {id} 这个定时任务（现有 {} 个）",
                timers.len()
            ));
            continue;
        }
        accepted.push(id);
    }
    accepted
}

/// Trim, drop empties, dedupe in order, and apply optional per-id and count caps.
fn dedup_trimmed_ids(
    ids: Vec<String>,
    max_chars: Option<usize>,
    max_count: Option<usize>,
) -> Vec<String> {
    let mut accepted = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty()
            || max_chars.is_some_and(|max| id.chars().count() > max)
            || !seen.insert(id.to_string())
        {
            continue;
        }
        accepted.push(id.to_string());
        if max_count.is_some_and(|max| accepted.len() >= max) {
            break;
        }
    }
    accepted
}

/// The CHAT line for a cancelled timer: its id, then the start of its task.
///
/// The id is what the panel's row and `/schedule unschedule` name, so it leads;
/// the task is what the person recognizes, so it follows. Forty characters is
/// one row's worth beside the id; the full text stays in the AUTO column and
/// its overlay.
pub fn unschedule_line(id: &str, task: &str) -> String {
    let task = task.trim();
    if task.is_empty() {
        return format!("◷ 已取消 {id}");
    }
    let head: String = task.chars().take(40).collect();
    if task.chars().count() > 40 {
        format!("◷ 已取消 {id} {head}…")
    } else {
        format!("◷ 已取消 {id} {task}")
    }
}

/// Sanitize monitor ids a planner turn asked to remove.
///
/// Empty entries are dropped and order-preserving dedup keeps one CHAT line
/// per monitor. The live set is checked at apply time through `remove_watch`,
/// which is the one place that knows which monitors exist.
fn filter_unwatch(ids: Vec<String>) -> Vec<String> {
    dedup_trimmed_ids(ids, Some(128), Some(32))
}

/// The CHAT line for a removed monitor: its id, then its display name.
pub fn unwatch_line(id: &str, name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        return format!("◌ 已移除监控 {id}");
    }
    let head: String = name.chars().take(80).collect();
    if name.chars().count() > 80 {
        format!("◌ 已移除监控 {id}（{head}…）")
    } else {
        format!("◌ 已移除监控 {id}（{name}）")
    }
}

/// The reply line, or a refusal when the reply says nothing at all.
///
/// Two defects used to share one error here, and both discarded the whole
/// turn:
///
/// - **Too long** is a display problem, not a defect. The line is one CHAT
///   entry, so it is clipped at a character boundary and the turn's plan still
///   runs. Clipping prose is safe in a way clipping a worker prompt would not
///   be: nothing executes from `message`.
/// - **Empty** is only a defect when the reply carries nothing else. A model
///   that writes a plan, a session operation, a watch or a schedule and no
///   narration has said what it is doing through the structure; inventing a
///   sentence for it would put words in the supervisor's mouth, and refusing
///   the turn would throw away real work over missing prose. A question nobody
///   can answer is the one reply that must still carry words, so that case —
///   `structured == false` — stays an error.
fn reply_message(raw: &str, structured: bool) -> Result<String, String> {
    if raw.is_empty() {
        if !structured {
            return Err(
                "supervisor response carries nothing: no message, no plan and no session operation"
                    .into(),
            );
        }
        return Ok(String::new());
    }
    Ok(clip_chars(raw, MAX_MESSAGE))
}

/// Clip `text` to at most `max` characters, marking the cut.
///
/// Character-based on purpose: a Chinese reply is three bytes per character, so
/// a byte budget would clip it at a third of the length an English reply gets.
/// The marker is what keeps a clipped line from reading as a complete sentence.
fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

/// The CHAT line for a session batch that was not run.
///
/// The wording lives here, not in `aish-supervisor`: that crate's errors are
/// English by contract, and this line is read by a person in the panel. What
/// both share is the fact — nothing in the batch ran — so the last clause is
/// not decoration, it is the point: a message that only described the list
/// would read as "done".
pub fn session_refusal_line(refusal: &aish_supervisor::hub::SessionRefusal) -> String {
    use aish_supervisor::hub::SessionRefusal;
    match refusal {
        SessionRefusal::TooMany { requested, limit } => format!(
            "▲ 会话操作过多（{requested} 个，单轮上限 {limit}），这一轮没有执行任何会话操作；请分批再发"
        ),
        SessionRefusal::Malformed(reason) => {
            format!("▲ 会话操作无法解析：{reason}；这一轮没有执行任何会话操作")
        }
    }
}

/// Longest task text a schedule may carry, in characters.
///
/// Characters for the same reason as [`MAX_MESSAGE`]: the task is the person's
/// own words, and a byte budget would refuse a Chinese one at a third of the
/// length an English one gets.
const MAX_SCHEDULE_TASK: usize = 2_000;
/// Shortest period a schedule may have, in seconds.
///
/// A one-second timer would fire on every pass and turn the board into a
/// runaway worker: the daemon ticks at 500 ms, so this is the smallest period
/// that still leaves the person time to read the row.
const MIN_SCHEDULE_SECONDS: u64 = 30;
/// Longest period a schedule may have, in seconds (30 days).
const MAX_SCHEDULE_SECONDS: u64 = 30 * 86_400;

/// Words that ask for something to happen repeatedly.
///
/// The guard is deliberately *narrow*: a schedule is only accepted when the
/// person's message contains one of these. A model that schedules without them
/// is inventing a recurring job, which is exactly the failure this prevents —
/// the person says "check the CI", and a timer bills every thirty minutes
/// forever. Matching is on the lowercased message, so it is a keyword check
/// and not an understanding of intent; that is the point, because the failure
/// mode of a false negative is a refused schedule the person can retype, while
/// a false positive is an unbounded bill.
const SCHEDULE_INTENT: &[&str] = &[
    "every",
    "each",
    "hourly",
    "daily",
    "weekly",
    "monthly",
    "periodically",
    "recurring",
    "cron",
    "schedule",
    "定时",
    "每隔",
    "每",
    "周期",
    "每天",
    "每小时",
    "每周",
    "每月",
    "regelmäßig",
    "jede",
    "cada",
    "chaque",
    "toutes",
    "定期的",
];

/// Whether `message` asks for a recurring job.
pub fn schedule_intent_clear(message: &str) -> bool {
    let lowered = message.to_lowercase();
    SCHEDULE_INTENT.iter().any(|word| lowered.contains(word))
}

/// Whether the person's own words ask for a clock time rather than a period.
///
/// "今天 17 点" and "at 17:00" are one-shots; "every 30m" is not. The check is
/// deliberately separate from [`schedule_intent_clear`]: a request that says
/// "每天 17 点" contains both a recurring word and a clock, and it is the
/// recurring word that decides — the caller checks that one first.
pub fn one_shot_intent_clear(message: &str) -> bool {
    const ONCE: [&str; 6] = ["点", "时", ":", "：", "at ", "一次"];
    let lowered = message.to_lowercase();
    ONCE.iter().any(|word| lowered.contains(word))
}

/// Validate one schedule request against the person's own message.
///
/// Three checks, all of which must pass:
///
/// 1. The message asks for something recurring ([`schedule_intent_clear`]).
/// 2. The period parses and sits inside the allowed range.
/// 3. The task is non-empty and bounded.
///
/// A failure is an error rather than a silent drop: a reply that asked for a
/// schedule and did not get one must not read as "planned".
fn parse_schedule_request(
    schedule: &ModelSchedule,
    message: &str,
) -> Result<ScheduleRequest, String> {
    // The two shapes are gated by their own words: a one-shot needs a clock in
    // the request, a periodic timer needs a recurring word. Checking the
    // recurring one first refused every "今天 17 点" line before the clock was
    // ever read.
    let at = schedule.at.trim();
    let every = schedule.every.trim();
    if !at.is_empty() && !every.is_empty() {
        return Err("schedule has both a period and a clock time: pick one".to_string());
    }
    if !at.is_empty() {
        if !one_shot_intent_clear(message) {
            return Err(
                "schedule refused: the request names no clock time to run once at".to_string(),
            );
        }
        let (unix, today) = next_local_at(at, chrono::Local::now())
            .ok_or_else(|| format!("invalid schedule clock: {at}"))?;
        let task = schedule.task.trim();
        if task.is_empty() {
            return Err("schedule needs a task".to_string());
        }
        if task.chars().count() > MAX_SCHEDULE_TASK {
            return Err(format!(
                "schedule task is too long (max {MAX_SCHEDULE_TASK} characters)"
            ));
        }
        let kind = match schedule.kind.as_deref().map(str::trim) {
            None | Some("") => aish_supervisor::TimerKind::Goal,
            Some(raw) => raw
                .parse()
                .map_err(|error: String| format!("invalid schedule kind: {error}"))?,
        };
        let acceptance = validate_schedule_acceptance(&schedule.acceptance)?;
        return Ok(ScheduleRequest {
            cadence: Cadence::At {
                unix,
                label: at.to_string(),
                today,
            },
            kind,
            task: task.to_string(),
            acceptance,
        });
    }
    if !schedule_intent_clear(message) {
        return Err(
            "schedule refused: the request does not ask for anything recurring".to_string(),
        );
    }
    let every_seconds =
        parse_schedule_period(every).ok_or_else(|| format!("invalid schedule period: {every}"))?;
    if !(MIN_SCHEDULE_SECONDS..=MAX_SCHEDULE_SECONDS).contains(&every_seconds) {
        return Err(format!(
            "schedule period out of range: {every_seconds}s (allowed {MIN_SCHEDULE_SECONDS}..={MAX_SCHEDULE_SECONDS})"
        ));
    }
    let task = schedule.task.trim();
    if task.is_empty() {
        return Err("schedule needs a task".to_string());
    }
    if task.chars().count() > MAX_SCHEDULE_TASK {
        return Err(format!(
            "schedule task is too long (max {MAX_SCHEDULE_TASK} characters)"
        ));
    }
    let kind = match schedule.kind.as_deref().map(str::trim) {
        None | Some("") => aish_supervisor::TimerKind::Goal,
        Some(raw) => raw
            .parse()
            .map_err(|error: String| format!("invalid schedule kind: {error}"))?,
    };
    let acceptance = validate_schedule_acceptance(&schedule.acceptance)?;
    Ok(ScheduleRequest {
        cadence: Cadence::Every {
            seconds: every_seconds,
        },
        kind,
        task: task.to_string(),
        acceptance,
    })
}

/// Validate a schedule's acceptance list under the same limits a plan step
/// uses, so a scheduled ticket's review contract cannot exceed the schema.
fn validate_schedule_acceptance(items: &[String]) -> Result<Vec<String>, String> {
    if items.len() > 16 {
        return Err("schedule has too many acceptance criteria (max 16)".to_string());
    }
    let mut out = Vec::new();
    for item in items {
        let text = item.trim();
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > 500 {
            return Err(
                "schedule acceptance criterion is too long (max 500 characters)".to_string(),
            );
        }
        out.push(text.to_string());
    }
    Ok(out)
}

/// `30s` / `5m` / `2h` / `1d` / `1800` → seconds.
///
/// A bare number is seconds, which is what a model writes when it does not
/// pick a unit. Days are accepted because "daily" is a schedule a person asks
/// for by name.
fn parse_schedule_period(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    let (digits, unit) = match text.char_indices().last() {
        Some((index, ch)) if ch.is_ascii_alphabetic() => (&text[..index], &text[index..]),
        _ => (text, ""),
    };
    let count: u64 = digits.trim().parse().ok()?;
    match unit {
        "" | "s" => Some(count),
        "m" => count.checked_mul(60),
        "h" => count.checked_mul(3_600),
        "d" => count.checked_mul(86_400),
        _ => None,
    }
}

/// One compression round: merge the summary so far with the turns that no
/// longer fit.
///
/// A plain completion, not a tool loop: a summary that could run something
/// would be a second, unapproved worker.
pub async fn compress(base: &LlmSession, previous: &str, turns: &str) -> Result<String, String> {
    let previous = bounded(previous, MAX_SUMMARY);
    let turns = bounded(turns, MAX_RECENT_TURNS);
    let prompt = format!(
        "Rolling summary so far (may be empty):\n{previous}\n\nTurns to fold in (oldest first):\n{turns}"
    );
    if prompt.len() > MAX_CONTEXT {
        return Err("supervisor compression input exceeds its safety limit".into());
    }
    let session = base.create_subsession();
    if !session.tool_specs().is_empty() {
        return Err("supervisor session unexpectedly has tools".into());
    }
    let raw = session
        .completion(&prompt, Some(COMPRESS_SYSTEM), false)
        .await
        .map_err(|error| error.to_string())?;
    checked_summary(&raw)
}

/// The context one planner round reads, assembled under every budget.
///
/// Split out so the assembly — request once, agenda, sessions, scheduled tasks
/// and monitors capped independently — is testable without a model.
#[cfg(test)]
fn planner_context(
    text: &str,
    recent: &str,
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    timers: &[ScheduledRow],
    backends: &str,
    memory: &str,
) -> Result<String, String> {
    let text = bounded(text, MAX_INPUT);
    // `recent` is already bounded by its own section budgets; truncating it
    // again would cut the newest turns, which are the ones worth keeping.
    let recent = strip_current_request(recent, text);
    // The memory section sits between the dialogue and the agenda, and is
    // omitted whole when empty: a store with no entries must leave the prompt
    // byte-identical to one from a build without this section.
    let memory = memory_section(memory);
    let backends = backends_section(backends);
    // The schedule section is omitted whole when empty for the same reason: a
    // heading over nothing reads as a failed load, and a board with no timers
    // must leave the prompt byte-identical to one from before the section
    // existed.
    let schedule = schedule_section(timers);
    let context = format!(
        "Recent supervisor conversation (may be empty):\n{recent}\n{memory}Agenda and result summaries:\n{}\nSessions (id, lifecycle, result card):\n{}\n{schedule}Active monitors:\n{}\n{backends}\nUser request:\n{text}",
        agenda(view),
        session_list(sessions),
        monitor_list(watches),
    );
    if context.len() > MAX_CONTEXT {
        return Err("supervisor context exceeds its safety limit".into());
    }
    Ok(context)
}

/// The scheduled tasks the planner reads: id, period and the person's words.
///
/// The id leads because it is the only thing an `unschedule` may name; the
/// task follows verbatim because it is what the person recognizes. Empty when
/// there are no timers, so the section disappears rather than naming nothing.
fn schedule_section(timers: &[ScheduledRow]) -> String {
    if timers.is_empty() {
        return String::new();
    }
    let mut out = String::from("Scheduled tasks (id · every period · task):\n");
    for timer in timers {
        let line = format!("{} · every {} · {}\n", timer.id, timer.period, timer.task);
        if out.len() + line.len() > MAX_SCHEDULE {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The dispatch-ladder section, always present.
///
/// The planner can only route a ticket to an external agent by naming it in
/// the step's prompt, and [`aish_supervisor::escalate::requested_agent`] only
/// honours a name it can match against a cue. Listing the ladder the shell
/// actually has — the local probe in local mode, the daemon's own chain in
/// daemon mode — is what stops the model from naming `omp` on a machine where
/// only `claude` is installed, and the empty case says so rather than printing
/// a blank list the model would read as "anything goes".
fn backends_section(backends: &str) -> String {
    let list = bounded(backends.trim(), MAX_BACKENDS);
    let body = if list.is_empty() {
        "(none — use the built-in worker)"
    } else {
        list
    };
    format!(
        "Coding agents available for dispatch (name them in step prompts to route work):\n{body}\n"
    )
}

/// The durable-memory section, or `""` when the store had nothing to say.
///
/// The block is built by [`aish_supervisor::memory::SupervisorMemory`], which
/// already applies its own byte budget and redaction; this adds the one line
/// naming the section and bounds the result again, because `MAX_CONTEXT` is a
/// hard error rather than a truncation. A char-boundary cut is the only safe
/// one: the facts are written in the person's own language.
pub(crate) fn memory_section(block: &str) -> String {
    let block = block.trim();
    if block.is_empty() {
        return String::new();
    }
    let block = bounded(block, aish_supervisor::memory::CONTEXT_BLOCK_BYTES);
    format!("\n{}\n{block}\n", aish_supervisor::memory::SECTION_HEADER)
}

/// Drop the current request from the tail of `recent` when the caller
/// recorded it before reading.
///
/// The planner prompt names the request once, in its own section; a second
/// copy in the dialogue history reads as two identical asks, which is how a
/// model ends up planning the same work twice.
#[cfg(test)]
fn strip_current_request<'a>(recent: &'a str, text: &str) -> &'a str {
    let mut tail = String::with_capacity(text.len() + 6);
    tail.push_str("you: ");
    tail.push_str(text);
    tail.push('\n');
    recent.strip_suffix(&tail).unwrap_or(recent)
}

/// A compression result, checked against the summary budget.
///
/// The summary is the only durable account of the turns it replaced, so an
/// empty or oversized one is refused here rather than installed: a summary
/// that cannot be read next round would take the folded turns with it.
pub fn checked_summary(raw: &str) -> Result<String, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("compression summary is empty".to_string());
    }
    if text.len() > MAX_SUMMARY {
        return Err("compression summary is too long".to_string());
    }
    Ok(text.to_string())
}

fn bounded(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn agenda(view: &View) -> String {
    let mut out = String::new();
    for row in view.rows().iter().take(32) {
        let criteria = if row.acceptance.is_empty() {
            String::new()
        } else {
            format!(" [acceptance: {}]", row.acceptance.join("; "))
        };
        let line = format!(
            "{} [{}] {} — {}{}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
            bounded(&row.detail, 400),
            bounded(&criteria, 800)
        );
        if out.len() + line.len() > MAX_AGENDA {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The session list the planner reads: id, lifecycle, and the card's own
/// one-line summary, so a resume/stop/delete action names a session that
/// exists instead of a hallucinated id.
fn session_list(sessions: &[aish_supervisor::hub::HubSession]) -> String {
    let mut out = String::new();
    for session in sessions.iter().take(MAX_SESSION_ROWS) {
        let line = format!(
            "{} [{}]{}\n",
            bounded(&session.id, 128),
            session.lifecycle.as_str(),
            if session.title.is_empty() {
                String::new()
            } else {
                format!(" {}", bounded(&session.title, 120))
            },
        );
        if out.len() + line.len() > MAX_SESSIONS {
            break;
        }
        out.push_str(&line);
    }
    out
}

fn monitor_list(watches: &[WatchItem]) -> String {
    let mut out = String::new();
    for watch in watches.iter().take(32) {
        let line = format!(
            "{} ({}) = {}\n",
            bounded(&watch.id, 80),
            bounded(&watch.name, 100),
            watch.display_value()
        );
        if out.len() + line.len() > MAX_WATCH {
            break;
        }
        out.push_str(&line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_supervisor::stage::Stage;
    use aish_supervisor::watch::{WatchItem, WatchKind, WatchOrigin};
    use aish_supervisor::{TicketRow, View};

    #[test]
    fn control_plane_tool_arguments_normalize_one_string_layer() {
        let object = r#"{"message":"ok"}"#;
        assert_eq!(
            tool_arguments_object(&format!("  {object}\n")).unwrap(),
            object
        );

        // Some providers wrap the object in a second JSON string. Accept that
        // one unambiguous layer instead of rejecting a valid decision.
        let wrapped = serde_json::to_string(object).unwrap();
        assert_eq!(tool_arguments_object(&wrapped).unwrap(), object);

        assert!(tool_arguments_object("").unwrap_err().contains("empty"));
        assert!(tool_arguments_object("[]").unwrap_err().contains("array"));
        assert!(tool_arguments_object("\"plain\"")
            .unwrap_err()
            .contains("JSON string"));
        assert!(tool_arguments_object("{broken")
            .unwrap_err()
            .contains("not valid JSON"));
    }

    /// An archive that records what it was handed, or refuses to.
    #[derive(Default)]
    struct RecordingArchive {
        calls: parking_lot::Mutex<Vec<(String, Vec<(String, String)>)>>,
        fail: bool,
    }

    impl ArchiveSink for RecordingArchive {
        fn archive(&self, summary: &str, turns: &[(String, String)]) -> Result<(), String> {
            if self.fail {
                return Err("disk full".to_string());
            }
            self.calls
                .lock()
                .push((summary.to_string(), turns.to_vec()));
            Ok(())
        }
    }

    fn ticket(id: &str, title: &str, detail: &str) -> TicketRow {
        TicketRow {
            id: id.to_string(),
            title: title.to_string(),
            stage: Stage::Idle,
            retryable: false,
            detail: detail.to_string(),
            question: None,
            thread: String::new(),
            worker: String::new(),
            goal: String::new(),
            acceptance: Vec::new(),
            review_body: String::new(),
            priority: 0,
            started_at: 0,
            blocked_by: String::new(),
            dependency_held: false,
            waiting_on: Vec::new(),
            workdir: String::new(),
        }
    }

    fn watch(name: &str) -> WatchItem {
        WatchItem {
            id: format!("w-{name}"),
            name: name.to_string(),
            value: 42.0,
            unit: "%".to_string(),
            limit: 90.0,
            above_is_bad: true,
            history: vec![42.0],
            at: 1,
            origin: WatchOrigin::Default,
            kind: WatchKind::Disk,
            note: String::new(),
            command: String::new(),
            interval_secs: 0,
            priority: 0,
            failed: false,
        }
    }

    #[test]
    fn context_keeps_latest_dialogue_and_excludes_worker_output() {
        let mut history = Conversation::default();
        for n in 0..90 {
            history.record("you", &format!("turn-{n}: {}", "答".repeat(380)));
        }
        history.record("worker", "private transcript");
        let recent = history.recent();
        assert!(recent.contains("turn-89:"));
        assert!(!recent.contains("turn-0:"));
        assert!(!recent.contains("private transcript"));
        assert!(
            recent.len() <= MAX_RECENT_TURNS + 8,
            "summary is empty here"
        );
    }

    /// The dialogue never shows a turn twice, and an archived turn is never
    /// still in the prompt.
    #[test]
    fn a_compressed_turn_leaves_the_prompt_exactly_once() {
        let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut history = Conversation::with_archive(Some(sink));
        for n in 0..6 {
            history.record("you", &format!("unique-{n} {}", "x".repeat(2_000)));
        }
        while let Some(compression) = history.begin_compression() {
            let summary = format!("sum-{}", history.compression_rounds());
            history
                .commit_compression(&compression, &summary)
                .expect("archive accepts");
        }
        let recent = history.recent();
        for n in 0..6 {
            let marker = format!("unique-{n} ");
            let in_prompt = recent.matches(&marker).count();
            assert!(in_prompt <= 1, "{marker} appears {in_prompt} times");
        }
        assert!(!history.needs_compression(), "the loop reached the budget");
    }

    #[test]
    fn percent_reads_the_shared_context_budget() {
        let mut history = Conversation::default();
        assert_eq!(history.percent(), 0);
        // A turn costs its text plus `"you: "` and the newline.
        let turn = 4_000;
        for _ in 0..2 {
            history.record("you", &"x".repeat(turn));
        }
        // 8012 of 16000 bytes: half full, below the trigger.
        assert_eq!(history.percent(), 50);
        assert!(!history.needs_compression());
        history.record("you", &"y".repeat(turn));
        // 12018 bytes: 75%, past the 60% trigger.
        assert_eq!(history.percent(), 75);
        assert!(history.needs_compression());
        // The bar never exceeds the budget's own scale.
        for _ in 0..10 {
            history.record("you", &"z".repeat(MAX_INPUT));
        }
        assert_eq!(history.percent(), 100);
    }

    #[test]
    fn compression_archives_the_original_and_keeps_the_recent_turns() {
        let archive = Arc::new(RecordingArchive::default());
        let sink: Arc<dyn ArchiveSink> = archive.clone();
        let mut history = Conversation::with_archive(Some(sink));
        for n in 0..10 {
            history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
            history.record("sup", &format!("reply-{n} {}", "y".repeat(1_500)));
        }
        assert!(history.needs_compression());
        let before = history.turn_count();
        let compression = history.begin_compression().expect("due at 60%");
        let folded = compression.turns.len();
        let kept = before - folded;
        let folded_bytes: usize = compression
            .turns
            .iter()
            .map(|(speaker, text)| speaker.len() + text.len() + 3)
            .sum();
        assert!(
            folded > 0 && folded_bytes <= MAX_FOLD_BYTES,
            "one summary call's worth: {folded} turns / {folded_bytes} bytes"
        );
        assert!(kept > 0, "the newest turns stay verbatim");
        assert!(
            history.begin_compression().is_some(),
            "begin is a pure read"
        );
        history
            .commit_compression(&compression, "the person asked for ten things")
            .expect("archive accepts");
        assert_eq!(history.turn_count(), kept);
        assert_eq!(history.summary(), "the person asked for ten things");
        assert_eq!(history.compression_rounds(), 1);
        let recent = history.recent();
        assert!(recent.starts_with("summary: the person asked for ten things\n"));
        // The newest turn is always the last of the kept ones.
        assert!(recent.contains("reply-9 "), "the newest turn survives");
        assert!(
            !recent.contains("request-0 "),
            "the folded turn left context"
        );
        let calls = archive.calls.lock();
        assert_eq!(calls.len(), 1);
        let (summary, turns) = &calls[0];
        assert_eq!(summary, "the person asked for ten things");
        assert_eq!(turns.len(), folded, "every folded turn was archived");
        assert_eq!(turns[0].0, "you");
        assert!(turns[0].1.starts_with("request-0 "));
    }

    #[test]
    fn compression_keeps_the_turns_when_the_archive_refuses() {
        let archive = Arc::new(RecordingArchive {
            fail: true,
            ..RecordingArchive::default()
        });
        let sink: Arc<dyn ArchiveSink> = archive;
        let mut history = Conversation::with_archive(Some(sink));
        for n in 0..10 {
            history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
        }
        let before = history.turn_count();
        let compression = history.begin_compression().expect("due at 60%");
        assert_eq!(
            history
                .commit_compression(&compression, "summary")
                .unwrap_err(),
            "disk full"
        );
        assert_eq!(history.turn_count(), before, "no turn is lost");
        assert!(history.summary().is_empty());
        assert!(
            history.needs_compression(),
            "still over budget, so the next round retries"
        );
    }

    #[test]
    fn compression_requires_a_usable_summary() {
        let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut history = Conversation::with_archive(Some(sink));
        for n in 0..10 {
            history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
        }
        let compression = history.begin_compression().expect("due at 60%");
        assert!(history.commit_compression(&compression, "   ").is_err());
        assert!(history.commit_compression(&compression, "ok").is_ok());
    }

    #[test]
    fn compression_needs_an_archive() {
        let mut history = Conversation::default();
        for n in 0..10 {
            history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
        }
        assert!(history.needs_compression(), "the budget is exceeded");
        assert!(
            history.begin_compression().is_none(),
            "no archive, so no round is worth a model call"
        );
        let before = history.turn_count();
        // A round handed in from elsewhere is still refused: the archive
        // write is the gate, not the caller's optimism.
        let compression = Compression {
            previous: String::new(),
            turns: vec![("you".to_string(), "request-0".to_string())],
        };
        assert!(history
            .commit_compression(&compression, "summary")
            .unwrap_err()
            .contains("no archive"));
        assert_eq!(history.turn_count(), before);
        assert!(history.summary().is_empty());
    }

    #[test]
    fn commit_compression_survives_a_turn_arriving_mid_round() {
        let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut history = Conversation::with_archive(Some(sink));
        for n in 0..10 {
            history.record("you", &format!("request-{n} {}", "x".repeat(1_500)));
        }
        let compression = history.begin_compression().expect("due at 60%");
        let kept = history.turn_count() - compression.turns.len();
        // A reply lands while the summary round is on the reactor.
        history.record("sup", "late answer");
        history
            .commit_compression(&compression, "ten requests")
            .unwrap();
        let recent = history.recent();
        assert!(recent.contains("late answer"), "the new turn survived");
        assert_eq!(history.turn_count(), kept + 1);
    }

    #[test]
    fn a_two_turn_dialogue_can_still_shrink() {
        let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut history = Conversation::with_archive(Some(sink));
        history.record("you", &"x".repeat(MAX_INPUT));
        history.record("sup", &"y".repeat(MAX_INPUT));
        assert!(history.needs_compression());
        let compression = history.begin_compression().expect("the oldest folds");
        // Two `MAX_INPUT` turns overflow one summary call's input, so this
        // round folds the oldest and keeps the newest.
        assert_eq!(compression.turns.len(), 1);
        assert_eq!(history.turn_count(), 2, "begin does not remove anything");
        history
            .commit_compression(&compression, "one exchange")
            .unwrap();
        assert_eq!(history.turn_count(), 1, "the newest turn survives");
        assert!(!history.needs_compression());
    }

    #[test]
    fn a_reset_lets_the_dialogue_compress_again_after_a_session_switch() {
        // Regression for the trap a naive `*self = Self::default()` would set:
        // dropping the archive would leave the meter above the trigger with no
        // round able to move it, and `recent()` would then cut the oldest turns
        // without archiving them.
        let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut history = Conversation::with_archive(Some(sink));
        // `record` caps one turn at `MAX_INPUT`, so the trigger needs two.
        history.record("you", &"x".repeat(MAX_INPUT));
        history.record("sup", &"x".repeat(MAX_INPUT));
        assert!(history.needs_compression());
        history.reset();
        // New session, same archive: a dialogue that grows again can still be
        // folded, and nothing is left over from the previous session.
        history.record("you", &"y".repeat(MAX_INPUT));
        history.record("sup", &"y".repeat(MAX_INPUT));
        assert!(history.needs_compression());
        assert!(history.begin_compression().is_some());
    }

    #[test]
    fn a_turn_too_large_for_one_summary_call_is_never_folded() {
        // Unreachable through `record` (which caps a turn at `MAX_INPUT`), so
        // the invariant is pinned at the queue level: a turn bigger than one
        // summary call's input stays in context instead of being archived by a
        // summary that never read it.
        let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut history = Conversation::with_archive(Some(sink));
        history
            .turns
            .push_back(("you".to_string(), "x".repeat(MAX_FOLD_BYTES + 1)));
        history.record("sup", "short reply");
        history.recount();
        assert!(history.needs_compression());
        assert!(
            history.begin_compression().is_none(),
            "nothing fits one call, so no round is worth a model call"
        );
    }

    #[test]
    fn a_store_with_entries_adds_one_memory_section_between_dialogue_and_agenda() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = aish_supervisor::memory::SupervisorMemory::at(
            dir.path()
                .join(aish_supervisor::memory::SUPERVISOR_MEMORY_FILE),
            aish_security::secret::SecretScanner::new(&[]),
        )
        .expect("store");
        memory
            .remember(
                aish_supervisor::memory::MemoryKind::Preference,
                "prefers short diffs",
                aish_supervisor::memory::MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        let block = memory.context_block(aish_supervisor::memory::CONTEXT_BLOCK_BYTES);
        let view = View::from_parts(Vec::new(), 0);
        let context = planner_context(
            "keep going",
            "you: older\n",
            &view,
            &[],
            &[],
            &[],
            "aish",
            &block,
        )
        .expect("context");

        assert!(context.contains("<supervisor-memory>"), "{context}");
        assert!(
            context.contains(aish_supervisor::memory::SECTION_HEADER),
            "{context}"
        );
        assert!(
            context.contains("[pref] (person) prefers short diffs"),
            "{context}"
        );
        // Exactly one section, and it sits between the dialogue and the agenda.
        assert_eq!(context.matches("<supervisor-memory>").count(), 1);
        let dialogue = context.find("Recent supervisor conversation").unwrap();
        let memory_at = context
            .find(aish_supervisor::memory::SECTION_HEADER)
            .unwrap();
        let agenda = context.find("Agenda and result summaries").unwrap();
        assert!(dialogue < memory_at && memory_at < agenda, "{context}");
    }

    #[test]
    fn an_empty_memory_block_leaves_the_prompt_unchanged() {
        let view = View::from_parts(Vec::new(), 0);
        let with_empty = planner_context(
            "keep going",
            "you: older\n",
            &view,
            &[],
            &[],
            &[],
            "aish",
            "",
        )
        .expect("context");
        assert!(
            !with_empty.contains(aish_supervisor::memory::SECTION_HEADER),
            "{with_empty}"
        );
        assert!(!with_empty.contains("<supervisor-memory>"), "{with_empty}");
    }

    #[test]
    fn a_reset_clears_the_dialogue_and_keeps_the_archive() {
        let sink: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut history = Conversation::with_archive(Some(sink));
        history.record("you", "ALPHA-SECRET-BUDGET");
        history.record("sup", "noted");
        assert!(history.has_archive());

        history.reset();

        assert_eq!(history.turn_count(), 0);
        assert_eq!(history.bytes, 0);
        assert_eq!(history.compression_rounds(), 0);
        assert!(history.summary().is_empty());
        assert!(history.recent().is_empty(), "{}", history.recent());
        // The archive survives: without it the conversation could never
        // compress again, and the next `recent()` would truncate silently.
        assert!(history.has_archive());
    }

    #[test]
    fn planner_context_names_the_request_once() {
        // `respond` builds this context; the assembly is what must not repeat
        // the request, so it is exercised directly.
        let mut history = Conversation::default();
        history.record("you", "older question");
        history.record("sup", "older answer");
        // The caller recorded the request before reading `recent`: the
        // context builder strips the duplicate.
        history.record("you", "rotate the token");
        let recent = history.recent();
        let view = View::from_parts(Vec::new(), 0);
        let context = planner_context(
            "rotate the token",
            &recent,
            &view,
            &[],
            &[],
            &[],
            "aish",
            "",
        )
        .unwrap();
        assert_eq!(context.matches("rotate the token").count(), 1);
        assert!(context.contains("older question"));

        // The documented order (read, then record) needs no stripping.
        let mut history = Conversation::default();
        history.record("you", "rotate the token");
        let without =
            planner_context("rotate the token", "", &view, &[], &[], &[], "aish", "").unwrap();
        assert_eq!(without.matches("rotate the token").count(), 1);
        assert_eq!(history.turn_count(), 1);
    }

    #[test]
    fn history_messages_keep_real_roles_and_a_versioned_summary() {
        let archive: Arc<dyn ArchiveSink> = Arc::new(RecordingArchive::default());
        let mut conversation = Conversation::with_archive(Some(archive));
        conversation.record("you", "first");
        conversation.record("sup", "one");

        let before = conversation.history_messages();
        assert_eq!(before.len(), 2);
        assert_eq!(before[0].role, "user");
        assert_eq!(before[1].role, "assistant");

        // Install a summary exactly as a completed compression would.
        let folded = vec![("you".to_string(), "first".to_string())];
        conversation
            .commit_compression(
                &Compression {
                    previous: String::new(),
                    turns: folded.clone(),
                },
                "the person asked for first",
            )
            .expect("archive accepted the fold");

        assert_eq!(conversation.summary_version(), 1);
        let after = conversation.history_messages();
        assert_eq!(after[0].role, "system");
        let summary = after[0]
            .content
            .as_ref()
            .and_then(|content| content.to_text())
            .expect("summary text");
        assert!(
            summary.contains("<rolling-summary version=\"1\">"),
            "{summary}"
        );
        assert!(summary.contains("the person asked for first"), "{summary}");
        // The folded turn is gone; the surviving assistant turn keeps its role.
        assert_eq!(after.len(), 2);
        assert_eq!(after[1].role, "assistant");
    }

    #[test]
    fn planner_messages_put_state_and_request_in_separate_parts() {
        let history = vec![
            ChatMessage::user("older question"),
            ChatMessage::assistant("older answer"),
        ];
        let user = planner_user_message("rotate the token", "Agenda:\ntk-1 [Idle]");
        let messages = planner_messages(&history, user);
        assert_eq!(messages.len(), 4, "system + history + current turn");
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[2].role, "assistant");
        assert_eq!(messages[3].role, "user");

        let parts = match messages[3].content.as_ref().expect("current content") {
            MessageContent::Blocks(parts) => parts,
            other => panic!("expected state/request blocks, got {other:?}"),
        };
        assert_eq!(parts.len(), 2, "state and request are distinct parts");
        let state = match &parts[0] {
            ContentBlock::Text { text } => text,
            other => panic!("expected text state, got {other:?}"),
        };
        let request = match &parts[1] {
            ContentBlock::Text { text } => text,
            other => panic!("expected text request, got {other:?}"),
        };
        assert!(state.starts_with("<state>"), "{state}");
        assert!(state.contains("Agenda:"), "{state}");
        assert!(request.starts_with("<request>"), "{request}");
        assert!(request.contains("rotate the token"), "{request}");
        assert!(
            !request.contains("older question"),
            "history stays out of the request"
        );
    }

    fn text_of(message: &ChatMessage) -> String {
        message
            .content
            .as_ref()
            .and_then(|content| content.to_text())
            .unwrap_or_default()
    }

    #[test]
    fn history_keeps_the_canonical_trace_and_not_the_state() {
        let mut conversation = Conversation::default();
        conversation.record("you", "first");
        let call = ToolCall {
            id: "call-1".into(),
            name: SUPERVISOR_TOOL.into(),
            arguments: "{}".into(),
            provider_metadata: None,
        };
        let reply = Reply {
            message: "one".into(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        };
        conversation.record_tool_messages(vec![
            assistant_tool_message(&call),
            tool_success_message(&call, &reply),
        ]);
        conversation.record("sup", "one");

        let history = conversation.history_messages();
        assert_eq!(
            history
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>(),
            vec!["user", "assistant", "tool", "assistant"],
            "the canonical ReAct trace is replayed"
        );
        assert!(
            history
                .iter()
                .all(|message| !text_of(message).contains("<state>")),
            "the live state is not persisted into history"
        );

        let user2 = planner_user_message("second", "Agenda:\ntk-2 [Idle]");
        let turn2 = planner_messages(&history, user2);
        let current = turn2.last().expect("current turn");
        assert!(text_of(current).contains("tk-2"));
        assert!(text_of(current).contains("<request>"));
        assert!(
            turn2[..turn2.len() - 1]
                .iter()
                .all(|message| !text_of(message).contains("<state>")),
            "only the current turn carries an observation"
        );
    }

    #[test]
    fn display_only_lines_stay_out_of_the_wire_history() {
        let mut conversation = Conversation::default();
        conversation.record("you", "question");
        conversation.record_display("sup", "human line");
        assert_eq!(conversation.turn_count(), 2);
        assert!(conversation.recent().contains("human line"));
        let history = conversation.history_messages();
        assert_eq!(
            history
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>(),
            vec!["user"],
            "a host display line is not replayed to the model"
        );
    }

    #[test]
    fn the_applications_outcome_replaces_the_generic_tool_ack() {
        let mut conversation = Conversation::default();
        conversation.record("you", "run it");
        let call = ToolCall {
            id: "call-1".into(),
            name: SUPERVISOR_TOOL.into(),
            arguments: r#"{"message":"on it","steps":[]}"#.into(),
            provider_metadata: None,
        };
        let reply = Reply {
            message: "on it".into(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        };
        let mut transcript = vec![
            assistant_tool_message(&call),
            tool_success_message(&call, &reply),
        ];
        let actual =
            planner_tool_result(&reply, &["新增 1 项议程".into()], &["tk-1".into()], 0, &[]);
        transcript.last_mut().expect("tool result").content = Some(MessageContent::Text(actual));
        conversation.record_tool_messages(transcript);
        conversation.record_display("sup", &reply.message);

        let history = conversation.history_messages();
        assert_eq!(
            history
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>(),
            vec!["user", "assistant", "tool"],
            "the human line lives in the tool call, not a second assistant message"
        );
        let tool_result = text_of(history.last().expect("tool result"));
        assert!(tool_result.contains("\"ok\":true"), "{tool_result}");
        assert!(
            tool_result.contains("\"created\":[\"tk-1\"]"),
            "{tool_result}"
        );
        assert!(conversation.recent().contains("on it"));
    }

    #[test]
    fn planner_tool_result_reports_application_outcome() {
        let reply = Reply {
            message: "one".into(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        };
        let ok = planner_tool_result(&reply, &["新增 1 项议程".into()], &["tk-1".into()], 0, &[]);
        let value: serde_json::Value = serde_json::from_str(&ok).expect("result JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["created"][0], "tk-1");
        assert_eq!(value["results"][0], "新增 1 项议程");

        let failed = planner_tool_result(&reply, &["提交失败：x".into()], &[], 0, &[]);
        let value: serde_json::Value = serde_json::from_str(&failed).expect("result JSON");
        assert_eq!(value["ok"], false);
        assert_eq!(value["results"][0], "提交失败：x");
    }

    #[test]
    fn planner_tool_result_counts_saved_remember_entries_and_surfaces_errors() {
        let reply = Reply {
            message: "noted".into(),
            steps: Vec::new(),
            watches: Vec::new(),
            remember: vec![
                aish_supervisor::memory::MemoryDraft {
                    kind: aish_supervisor::memory::MemoryKind::Focus,
                    text: "watch api on prod".into(),
                },
                aish_supervisor::memory::MemoryDraft {
                    kind: aish_supervisor::memory::MemoryKind::Preference,
                    text: "prefer short diffs".into(),
                },
            ],
            sessions: Default::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        };
        let saved = planner_tool_result(&reply, &[], &[], 1, &[]);
        let value: serde_json::Value = serde_json::from_str(&saved).expect("result JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(
            value["remember"], 1,
            "the count is saved entries, not input drafts"
        );
        assert_eq!(value["errors"].as_array().map(Vec::len), Some(0));

        let failed = planner_tool_result(
            &reply,
            &["记忆保存失败：disk full".into()],
            &[],
            1,
            &["disk full".into()],
        );
        let value: serde_json::Value = serde_json::from_str(&failed).expect("result JSON");
        assert_eq!(value["ok"], false);
        assert_eq!(value["remember"], 1);
        assert_eq!(value["errors"][0], "disk full");
    }

    #[test]
    fn large_tool_results_count_toward_the_context_budget() {
        let mut conversation = Conversation::default();
        for n in 0..6 {
            conversation.record("you", &format!("ask {n}"));
            conversation
                .record_tool_messages(vec![ChatMessage::tool_result("call-1", "s".repeat(2_000))]);
            conversation.record("sup", "ok");
        }
        // The raw dialogue is a few hundred bytes, but the tool results are
        // what fill the model window.
        assert!(
            conversation.needs_compression(),
            "wire tool results must count toward the context budget"
        );
        assert!(conversation.percent() >= COMPRESS_AT_PERCENT as u8);
    }

    #[test]
    fn supervisor_tool_schema_carries_the_decision_contract() {
        let tool = supervisor_tool();
        assert_eq!(tool.function.name, SUPERVISOR_TOOL);
        let properties = &tool.function.parameters["properties"];
        assert_eq!(properties["steps"]["maxItems"], MAX_STEPS);
        assert_eq!(properties["sessions"]["maxItems"], 8);
        let kinds = properties["watches"]["items"]["properties"]["spec"]["properties"]["kind"]
            ["enum"]
            .as_array()
            .expect("watch kind enum");
        for kind in [
            "disk",
            "load",
            "memory",
            "failed_units",
            "command_failures",
            "work_disk",
            "command",
        ] {
            assert!(kinds.iter().any(|value| value == kind), "missing {kind}");
        }
        assert_eq!(
            properties["watches"]["items"]["properties"]["spec"]["properties"]["interval_secs"]
                ["minimum"],
            5
        );
        assert_eq!(
            properties["remember"]["items"]["properties"]["kind"]["enum"][2],
            "focus"
        );
        let step = &properties["steps"]["items"];
        assert!(step["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|key| key == "prompt")));
    }

    #[test]
    fn only_a_bad_request_that_names_tools_counts_as_a_tool_rejection() {
        assert!(is_tool_rejection("API error 400: unknown field `tools`"));
        assert!(is_tool_rejection(
            "API error 422: tool_choice not permitted"
        ));
        assert!(is_tool_rejection(
            "API error 400: function calling is not supported"
        ));
        assert!(!is_tool_rejection("API error 500: server error"));
        assert!(!is_tool_rejection("API error 400: context length exceeded"));
    }

    #[test]
    fn state_budget_drops_low_priority_sections_first() {
        let sections = vec![
            ("Agenda", "a".repeat(9_000), 5u8),
            ("Active monitors", "m".repeat(2_000), 2u8),
        ];
        let keep = fit_sections(&sections, MAX_STATE);
        assert!(keep[0], "the agenda survives");
        assert!(!keep[1], "monitors are dropped to fit the budget");

        let sections = vec![
            ("Supervisor memory", String::new(), 5u8),
            ("Active monitors", "m".repeat(20_000), 2u8),
        ];
        let keep = fit_sections(&sections, MAX_STATE);
        assert!(keep[0], "an empty section costs nothing");
        assert!(!keep[1], "an oversized monitor block is dropped");
    }

    #[test]
    fn planner_agenda_includes_existing_acceptance_criteria() {
        let mut row = ticket("tk-criteria", "verify", "done");
        row.acceptance = vec!["all rows are present".into()];
        let agenda = agenda(&View::from_parts(vec![row], 0));
        assert!(agenda.contains("acceptance: all rows are present"));
    }
    #[test]
    fn agenda_and_monitors_have_independent_budgets() {
        let rows: Vec<_> = (0..40)
            .map(|n| {
                ticket(
                    &format!("t{n}"),
                    &"title ".repeat(40),
                    &"detail ".repeat(80),
                )
            })
            .collect();
        let view = View::from_parts(rows, 0);
        let rendered = agenda(&view);
        assert!(rendered.len() <= MAX_AGENDA);
        assert!(!rendered.is_empty());

        let watches: Vec<_> = (0..40).map(|_| watch(&"name ".repeat(30))).collect();
        let rendered = monitor_list(&watches);
        assert!(rendered.len() <= MAX_WATCH);
        assert!(!rendered.is_empty());
    }

    #[test]
    fn a_planner_reply_accepts_ordered_watches_and_focus_memory() {
        let raw = r#"{
            "message":"I will watch the service and host",
            "watches":[
                {"spec":{"id":"http","name":"api http","kind":"command","command":"printf 200","limit":500,"priority":5},"why":"watch api status"},
                {"spec":{"id":"disk","name":"disk /","kind":"disk","limit":90,"priority":1},"why":"disk fills"}
            ],
            "remember":[
                {"kind":"focus","text":"watch project api on prod host"},
                {"kind":"environment","text":"prod api listens on port 8443"}
            ]
        }"#;
        let reply = parse_reply(raw).expect("parsed");
        assert_eq!(reply.watches.len(), 2);
        assert_eq!(reply.watches[0].spec.kind, WatchKind::Command);
        assert_eq!(reply.watches[0].spec.priority, 5);
        assert_eq!(reply.watches[1].spec.id, "disk");
        assert_eq!(reply.remember.len(), 2);
        assert_eq!(
            reply.remember[0].kind,
            aish_supervisor::memory::MemoryKind::Focus
        );

        // Older replies used the singular `watch` key. It must still parse
        // into the same proposals instead of being silently dropped as an
        // unknown field.
        let legacy = raw.replace("\"watches\":", "\"watch\":");
        let legacy_reply = parse_reply(&legacy).expect("legacy watch key still parses");
        assert_eq!(legacy_reply.watches.len(), 2);
        assert_eq!(legacy_reply.watches[0].spec.id, "http");
        let legacy_object = r#"{
            "message":"watch one",
            "watch":{"spec":{"id":"disk","name":"disk /","kind":"disk","limit":90},"why":"disk fills"}
        }"#;
        let parsed = parse_reply(legacy_object).expect("legacy single watch object parses");
        assert_eq!(parsed.watches.len(), 1);
        assert_eq!(parsed.watches[0].spec.id, "disk");
        let no_watch = parse_reply(r#"{"message":"ok","watch":null}"#)
            .expect("legacy null watch parses as no proposal");
        assert!(no_watch.watches.is_empty());

        // Too many watches or non-model-writable memory kinds fail the turn cleanly.
        let too_many = format!(
            r#"{{"message":"x","watches":[{}]}}"#,
            (0..=MAX_WATCH_PROPOSALS)
                .map(|n| format!(
                    r#"{{"spec":{{"id":"w{n}","name":"w","kind":"disk","limit":90}},"why":"x"}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(parse_reply(&too_many).is_err());
        let invalid_memory =
            r#"{"message":"x","remember":[{"kind":"task","text":"claiming a finished task"}]}"#;
        assert!(parse_reply(invalid_memory).is_err());
    }

    #[test]
    fn the_prompt_example_parses_as_a_watch_proposal() {
        use std::str::FromStr as _;

        // The example is read back out of the prompt itself, so a doc example
        // that stops parsing fails here rather than in a model's reply.
        let example = SYSTEM
            .split("with the spec shaped like ")
            .nth(1)
            .and_then(|rest| rest.split(". Supported kinds").next())
            .expect("the prompt documents a watch example");
        let proposal: WatchProposal = serde_json::from_str(example).unwrap();
        proposal.spec.validate().unwrap();
        assert_eq!(proposal.spec.kind, WatchKind::Disk);
        assert_eq!(proposal.spec.limit, 90.0);
        assert!(!proposal.why.trim().is_empty());

        // Every advertised kind is on the wire as a unit variant, including
        // the work-root disk.
        for kind in WatchKind::ALL {
            assert!(SYSTEM.contains(kind.as_str()), "{kind} is advertised");
            let json = format!(
                r#"{{"spec":{{"id":"id","name":"name","kind":"{}","limit":1}},"why":"why"}}"#,
                kind.as_str()
            );
            let parsed: WatchProposal = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.spec.kind, kind);
        }
        // An invented probe never deserializes into a spec.
        assert!(serde_json::from_str::<WatchProposal>(
            r#"{"spec":{"id":"x","name":"x","kind":"http_probe","limit":1},"why":"why"}"#
        )
        .is_err());
        assert!(WatchKind::from_str("work_disk").is_ok());
    }

    #[test]
    fn checked_summary_bounds_the_round() {
        assert_eq!(checked_summary("  ok  ").unwrap(), "ok");
        assert!(checked_summary("").is_err());
        assert!(checked_summary(&"x".repeat(MAX_SUMMARY + 1)).is_err());
        assert_eq!(
            checked_summary(&"x".repeat(MAX_SUMMARY)).unwrap().len(),
            MAX_SUMMARY
        );
    }

    #[test]
    fn compression_transcript_is_bounded() {
        let compression = Compression {
            previous: String::new(),
            turns: (0..20)
                .map(|n| ("you".to_string(), format!("{n}: {}", "x".repeat(1_000))))
                .collect(),
        };
        let transcript = compression.transcript();
        assert!(transcript.len() <= MAX_RECENT_TURNS);
        assert!(transcript.starts_with("you: 0: "));
    }

    #[test]
    fn a_reply_parses_session_actions_alongside_a_plan() {
        let raw = r#"{"message":"ok","steps":[],"sessions":[
            {"action":"resume","id":"tk-s-abc"},
            {"action":"create","goal":"write the changelog"},
            {"action":"stop","id":"tk-s-old"},
            {"action":"delete","id":"tk-s-gone"}]}"#;
        let reply = parse_reply(raw).expect("parsed");
        assert_eq!(reply.sessions.actions.len(), 4);
        assert!(reply.sessions.refusal.is_none());
        assert!(reply.refused.is_empty());
        assert!(matches!(
            reply.sessions.actions[0],
            aish_supervisor::hub::SessionAction::Resume { .. }
        ));
        assert!(matches!(
            reply.sessions.actions[1],
            aish_supervisor::hub::SessionAction::Create { .. }
        ));
        assert!(matches!(
            reply.sessions.actions[2],
            aish_supervisor::hub::SessionAction::Stop { .. }
        ));
        // A delete travels the same batch as the rest, with the same id check:
        // the model may remove a session the board showed it, and nothing else.
        assert_eq!(
            reply.sessions.actions[3],
            aish_supervisor::hub::SessionAction::Delete {
                id: "tk-s-gone".into()
            }
        );
    }

    #[test]
    fn a_delete_is_its_own_verb_and_still_subject_to_the_id_check() {
        // `stop` is the resumable one, so an explicit `delete` must not be
        // silently read as a stop, and an id the model invented is refused
        // before anything irreversible runs.
        let reply =
            parse_reply(r#"{"sessions":[{"action":"delete","id":"tk-s-gone"}]}"#).expect("parsed");
        assert_eq!(reply.sessions.actions.len(), 1);
        assert_eq!(
            reply.sessions.actions[0],
            aish_supervisor::hub::SessionAction::Delete {
                id: "tk-s-gone".into()
            }
        );

        let bad = r#"{"message":"removed","sessions":[{"action":"delete","id":"../etc"}]}"#;
        let reply = parse_reply(bad).expect("the turn survives");
        assert!(reply.sessions.actions.is_empty(), "nothing may run");
        assert!(reply.sessions.refusal.is_some());
    }

    #[test]
    fn accepts_one_complete_json_fence_after_prose_and_rejects_ambiguous_text() {
        let wrapped = "准备好了。\n\n```json\n{\"message\":\"ok\",\"steps\":[]}\n```";
        assert_eq!(parse_reply(wrapped).unwrap().message, "ok");
        assert!(parse_reply("说明\n```json\n{}\n```").is_err());
        assert!(parse_reply("说明\n```json\n{\"message\":\"ok\",\"steps\":[]}\n").is_err());
        assert_eq!(
            parse_reply(&format!("{wrapped}\n已完成")).unwrap().message,
            "ok"
        );
    }

    #[test]
    fn a_plain_text_status_answer_is_a_message_and_nothing_else() {
        // A status question ("what is running?") has a sentence for an answer.
        // This used to be a parse error, so the panel printed "规划失败" for a
        // turn that had nothing to plan.
        let reply = parse_reply("三个会话在跑：s1 已完成，s2 在等审批，s3 空闲。")
            .expect("prose answers a conversational turn");
        assert_eq!(
            reply.message,
            "三个会话在跑：s1 已完成，s2 在等审批，s3 空闲。"
        );
        // Prose carries no structure, so it can execute nothing: no step, no
        // session operation, no watch, no timer.
        assert!(reply.steps.is_empty());
        assert!(reply.sessions.is_empty());
        assert!(reply.watches.is_empty());
        assert!(reply.schedule.is_none());
        assert!(reply.refused.is_empty());

        // Leading and trailing whitespace is not part of the answer.
        assert_eq!(
            parse_reply("\n  all quiet  \n").unwrap().message,
            "all quiet"
        );
        // A sentence that merely *starts* with a bracket is prose: no leading
        // `[` is structure, only a leading `{` or a `json` fence.
        let progress = "[1/3] s1 done, s2 waiting";
        assert_eq!(parse_reply(progress).unwrap().message, progress);
        // A long prose answer is clipped, not refused, exactly like a JSON one.
        let long = "说".repeat(MAX_MESSAGE + 10);
        assert_eq!(
            parse_reply(&long).unwrap().message.chars().count(),
            MAX_MESSAGE
        );
    }

    #[test]
    fn prose_cannot_smuggle_structure_past_the_validator() {
        // An action object wrapped in a sentence is refused rather than shown
        // as chat words: reading it as prose would display a plan the board
        // never ran, and extracting it would be guessing structure from text.
        let step =
            r#"{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}"#;
        let raw = format!("I could plan this: {{\"steps\":[{step}]}}");
        let error = parse_reply(&raw).unwrap_err();
        assert!(error.contains("embeds a JSON action"), "{error}");
        assert!(error.contains("```json"), "the fix is named: {error}");

        // A fence that is not labelled `json` is prose when it holds no action:
        // a reply that quotes configuration must not lose its answer.
        let quoted = "配置如下：\n```yaml\nsteps: []\n```\n需要我改吗？";
        let reply = parse_reply(quoted).expect("a yaml fence is prose");
        assert_eq!(reply.message, quoted);
        assert!(reply.steps.is_empty());

        // Unrelated JSON in a sentence stays prose too: only the four action
        // keys make an object an action.
        let menu = r#"the build prints {"status":"ok","files":12} when it passes"#;
        let reply = parse_reply(menu).expect("ordinary JSON is words");
        assert_eq!(reply.message, menu);
        assert!(reply.steps.is_empty());
        assert!(reply.sessions.is_empty());

        // A brace inside a JSON string must not cut the object short, so the
        // scan cannot be a naive depth count.
        let inner = r#"I would run {"steps":[{"id":"a","title":"t","prompt":"print {x} and }","depends_on":[],"priority":0,"acceptance":[]}]} now"#;
        let error = parse_reply(inner).unwrap_err();
        assert!(error.contains("embeds a JSON action"), "{error}");

        // An action object that never closes is a sentence fragment, not a
        // plan: it has no closing brace to parse, so it stays words.
        let fragment = "the plan starts {\"steps\": [ and then I stopped";
        let reply = parse_reply(fragment).expect("a fragment is not a plan");
        assert_eq!(reply.message, fragment);
        assert!(reply.steps.is_empty());

        // The legacy singular watch key is an action key too: wrapping it in a
        // sentence must not smuggle a monitor proposal through as prose.
        let watch_wrapped = r#"I would add {"watch":[{"spec":{"id":"http","name":"api","kind":"disk","limit":90},"why":"x"}]} now"#;
        let error = parse_reply(watch_wrapped).unwrap_err();
        assert!(error.contains("embeds a JSON action"), "{error}");
        assert!(embeds_action(r#"{"watch":[]}"#));
        assert!(embeds_action(r#"{"watches":[]}"#));
    }

    #[test]
    fn a_malformed_object_is_still_an_error_not_prose() {
        // Structure is never guessed at: a reply that opens an object has
        // promised one, so a broken one is a defect rather than a sentence.
        let truncated = r#"{"message":"ok","steps":["#;
        let error = parse_reply(truncated).unwrap_err();
        assert!(error.contains("invalid supervisor object"), "{error}");
        // A schema the validator rejects stays rejected — prose is not a
        // fallback for a plan that failed its checks. The reason names the
        // edge, so a model reading it back can repair the plan.
        let unknown_dep = r#"{"message":"x","steps":[{"id":"a","title":"t","prompt":"p","depends_on":["nope"],"priority":0,"acceptance":[]}]}"#;
        let error = parse_reply(unknown_dep).unwrap_err();
        assert!(error.contains("depends on \"nope\""), "{error}");
        assert!(error.contains("\"a\""), "{error}");
        // A reply that is a JSON array is not the wire shape, and its elements
        // name action keys, so the embedded-action rule reports it instead of
        // letting a plan through as words.
        assert!(parse_reply(r#"[{"steps":[]}]"#)
            .unwrap_err()
            .contains("embeds a JSON action"));
        // An empty reply is still not an answer, prose or not.
        assert!(parse_reply("   ").unwrap_err().contains("no message"));
    }

    #[test]
    fn a_plan_may_wait_on_a_ticket_already_on_the_agenda() {
        // A planner that splits a request into follow-up work routinely orders
        // it behind something already on the board. The planner path knows the
        // Agenda ids, so that edge is kept instead of failing the whole plan.
        let existing = ticket("tk-plan-abc", "migrate the schema", "");
        let view = View::from_parts(vec![existing], 0);
        let raw = r#"{"message":"then","steps":[
            {"id":"b","title":"t","prompt":"p","depends_on":["tk-plan-abc"],"priority":0,"acceptance":[]}]}"#;
        let reply = parse_reply_with_board(raw, &view, &[]).expect("an Agenda edge is legal");
        assert_eq!(reply.steps[0].depends_on, vec!["tk-plan-abc"]);
        assert!(reply.ignored_deps.is_empty());

        // The same reply through the strict parser is still refused: without a
        // board, an id outside the reply is indistinguishable from a
        // hallucination, and a review must not apply a shortened plan.
        let strict = parse_reply(raw).unwrap_err();
        assert!(strict.contains("depends on \"tk-plan-abc\""), "{strict}");
    }

    #[test]
    fn an_unknown_dependency_is_dropped_and_reported_instead_of_refusing_the_plan() {
        // One bad edge used to refuse the whole plan with a message that named
        // nothing, leaving the model no way to repair it. It is now dropped and
        // reported: the step keeps its good edges and still runs.
        let view = View::from_parts(vec![ticket("tk-plan-good", "backup", "")], 0);
        let raw = r#"{"message":"then","steps":[
            {"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]},
            {"id":"b","title":"u","prompt":"q","depends_on":["a","ghost"],"priority":0,"acceptance":[]}]}"#;
        let reply = parse_reply_with_board(raw, &view, &[]).expect("the good part runs");
        assert_eq!(reply.steps.len(), 2);
        assert_eq!(reply.steps[1].depends_on, vec!["a"]);
        assert_eq!(reply.ignored_deps, vec!["step \"b\" → \"ghost\""]);

        // The `prereqs` alias is the same edge under another name.
        let alias = r#"{"message":"then","steps":[
            {"id":"a","title":"t","prompt":"p","prereqs":["ghost"],"priority":0,"acceptance":[]}]}"#;
        let reply = parse_reply_with_board(alias, &view, &[]).expect("parsed");
        assert!(reply.steps[0].depends_on.is_empty());
        assert_eq!(reply.ignored_deps, vec!["step \"a\" → \"ghost\""]);
    }

    #[test]
    fn a_session_id_is_never_a_plan_prerequisite() {
        // Sessions share the ticket id space, but one is independent work, not
        // a prerequisite: a step waiting on a session was never asked for, and
        // the prompt lists sessions only for lifecycle operations.
        let view = View::from_parts(
            vec![
                ticket("tk-plan-abc", "real work", ""),
                ticket("tk-s-0123456789ab", "a session", ""),
            ],
            0,
        );
        let raw = r#"{"message":"then","steps":[
            {"id":"b","title":"t","prompt":"p","depends_on":["tk-plan-abc","tk-s-0123456789ab"],"priority":0,"acceptance":[]}]}"#;
        let reply = parse_reply_with_board(raw, &view, &[]).expect("parsed");
        assert_eq!(reply.steps[0].depends_on, vec!["tk-plan-abc"]);
        assert_eq!(
            reply.ignored_deps,
            vec!["step \"b\" → \"tk-s-0123456789ab\""]
        );
    }

    #[test]
    fn an_unreadable_session_operation_refuses_the_batch_but_keeps_the_turn() {
        // The reply's own words and plan are fine; only one operation is not.
        // Refusing the whole *reply* would read as the supervisor answering
        // nothing, and running the readable half would leave a board nobody
        // asked for.
        let bad = r#"{"message":"cleaned up","steps":[],"sessions":[
            {"action":"resume","id":"tk-1"},
            {"action":"reboot","id":"tk-2"}]}"#;
        let reply = parse_reply(bad).expect("the turn still parses");
        assert_eq!(reply.message, "cleaned up");
        assert!(reply.sessions.actions.is_empty(), "nothing may run");
        let line = session_refusal_line(&reply.sessions.refusal.expect("refused"));
        assert!(line.contains("reboot"), "{line}");
        assert!(line.contains("没有执行"), "{line}");
    }

    #[test]
    fn an_over_budget_session_batch_is_reported_and_does_not_eat_the_plan() {
        let values: Vec<String> = (0..9)
            .map(|n| format!(r#"{{"action":"query","id":"tk-{n}"}}"#))
            .collect();
        let raw = format!(
            r#"{{"message":"清理一轮","steps":[{{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}}],"sessions":[{}]}}"#,
            values.join(",")
        );
        let reply = parse_reply(&raw).expect("the plan is still usable");
        assert_eq!(reply.steps.len(), 1);
        assert_eq!(reply.message, "清理一轮");
        assert!(reply.sessions.actions.is_empty(), "no operation runs");
        let refusal = reply.sessions.refusal.expect("refused");
        assert_eq!(
            refusal,
            aish_supervisor::hub::SessionRefusal::TooMany {
                requested: 9,
                limit: 8
            }
        );
        // The batch's own reporting path is what the panel prints, so assert on
        // the line the person reads rather than on the enum.
        let line = session_refusal_line(&refusal);
        assert!(line.contains("9"), "{line}");

        // The cap is not bypassed by the irreversible verb: a clean-up that
        // lists nine deletes is refused whole exactly like nine queries, so a
        // model cannot turn an over-budget turn into a mass removal by naming
        // the operation differently.
        let deletes: Vec<String> = (0..9)
            .map(|n| format!(r#"{{"action":"delete","id":"tk-{n}"}}"#))
            .collect();
        let raw = format!(
            r#"{{"message":"purge","sessions":[{}]}}"#,
            deletes.join(",")
        );
        let reply = parse_reply(&raw).expect("the turn still parses");
        assert!(reply.sessions.actions.is_empty(), "no delete may run");
        assert_eq!(
            reply.sessions.refusal,
            Some(aish_supervisor::hub::SessionRefusal::TooMany {
                requested: 9,
                limit: 8
            })
        );
    }

    #[test]
    fn a_reply_without_sessions_still_parses_and_an_unknown_verb_is_refused() {
        let reply = parse_reply(r#"{"message":"hi","steps":[]}"#).expect("parsed");
        assert!(reply.sessions.is_empty());
        let bad = r#"{"message":"hi","steps":[],"sessions":[{"action":"reboot","id":"tk-1"}]}"#;
        // The turn survives; the operation does not run and is reported.
        let reply = parse_reply(bad).expect("parsed");
        assert!(reply.sessions.actions.is_empty());
        assert!(reply.sessions.refusal.is_some());
    }

    #[test]
    fn a_long_message_is_clipped_in_characters_not_refused() {
        // A Chinese reply is three bytes per character: clipping by bytes would
        // cut it at a third the length, and refusing it would throw away the
        // plan beside it.
        let long = "说".repeat(MAX_MESSAGE + 500);
        let raw = format!(
            r#"{{"message":"{long}","steps":[{{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}}]}}"#
        );
        let reply = parse_reply(&raw).expect("clipped, not refused");
        assert_eq!(reply.message.chars().count(), MAX_MESSAGE);
        assert!(reply.message.ends_with('…'), "the cut is marked");
        assert_eq!(reply.steps.len(), 1, "the plan still dispatches");
        // A message at the limit is left exactly as written.
        let at_limit = "说".repeat(MAX_MESSAGE);
        let raw = format!(r#"{{"message":"{at_limit}","steps":[]}}"#);
        assert_eq!(
            parse_reply(&raw).unwrap().message.chars().count(),
            MAX_MESSAGE
        );
    }

    #[test]
    fn a_structural_reply_may_omit_its_narration_but_an_empty_one_may_not() {
        // A model that listed work and wrote no prose has still answered; a
        // model that sent nothing at all has not.
        let step =
            r#"{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}"#;
        let reply = parse_reply(&format!(r#"{{"steps":[{step}]}}"#))
            .expect("a plan with no narration is a valid answer");
        assert!(reply.message.is_empty());
        assert_eq!(reply.steps.len(), 1);

        let reply = parse_reply(r#"{"sessions":[{"action":"query","id":"tk-1"}]}"#)
            .expect("an operation with no narration is a valid answer");
        assert!(reply.message.is_empty());
        assert_eq!(reply.sessions.actions.len(), 1);

        // Nothing to say and nothing to do: that is a failed turn.
        let error = parse_reply(r#"{"message":"   ","steps":[]}"#).unwrap_err();
        assert!(error.contains("no message"), "{error}");
    }

    #[test]
    fn a_schedule_carries_its_acceptance_criteria() {
        let raw = r#"{"message":"每小时检查一次","schedule":{"every":"1h","task":"检查部署","acceptance":["exit 0 reported","report.md exists"]}}"#;
        let reply = parse_reply(raw).expect("parsed");
        let schedule = reply.schedule.expect("schedule");
        assert_eq!(
            schedule.acceptance,
            vec![
                "exit 0 reported".to_string(),
                "report.md exists".to_string()
            ]
        );

        // Over-limit criteria refuse the timer but keep the turn's words, like
        // every other schedule validation failure.
        let many = (0..17)
            .map(|i| format!("\"c{i}\""))
            .collect::<Vec<_>>()
            .join(",");
        let raw = format!(
            r#"{{"message":"每小时检查一次","schedule":{{"every":"1h","task":"x","acceptance":[{many}]}}}}"#
        );
        let reply = parse_reply(&raw).expect("turn parsed");
        assert!(reply.schedule.is_none());
        assert!(
            reply
                .refused
                .iter()
                .any(|line| line.contains("too many acceptance criteria")),
            "{:?}",
            reply.refused
        );
    }

    #[test]
    fn a_refused_schedule_is_reported_and_keeps_the_turn() {
        // The guard's job is to not register the timer. It must not also eat
        // the message and steps of the turn that asked for it.
        let raw = r#"{"message":"check the CI","steps":[{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}],"schedule":{"every":"30m","task":"check the CI"}}"#;
        let reply = parse_reply(raw).expect("the turn parses");
        assert!(reply.schedule.is_none(), "no timer without intent");
        assert_eq!(reply.steps.len(), 1);
        assert_eq!(reply.refused.len(), 1);
        assert!(
            reply.refused[0].contains("recurring"),
            "{:?}",
            reply.refused
        );
    }

    #[test]
    fn a_reply_that_names_a_live_timer_cancels_it() {
        use crate::supervisor_client::SupervisorClient as _;

        // The id list is the only safe handle: a live id survives to the
        // client call, and the reply line names both the id and the task so
        // the person can tell which row is gone. The call itself is the same
        // `unschedule` the panel's `x` reaches.
        let supervisor = std::sync::Arc::new(aish_supervisor::Supervisor::new());
        supervisor.schedule(aish_supervisor::TimerSpec {
            id: "tm-1".to_string(),
            task: "check the CI".to_string(),
            every_seconds: 600,
            thread: "s3".to_string(),
            next_due: 0,
            kind: aish_supervisor::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        let client = crate::supervisor_client::InProcessClient::new(
            std::sync::Arc::clone(&supervisor),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        let timers = vec![timer_row("tm-1", "check the CI")];
        let view = View::from_parts(Vec::new(), 0);
        let raw = r#"{"message":"已经取消","unschedule":["tm-1","tm-1"]}"#;
        let reply = parse_reply_with_board(raw, &view, &timers).expect("parsed");
        assert_eq!(reply.unschedule, vec!["tm-1".to_string()], "deduped");
        assert!(reply.refused.is_empty(), "{:?}", reply.refused);
        let mut lines = Vec::new();
        for id in &reply.unschedule {
            assert!(client.unschedule(id).unwrap(), "the timer was there");
            lines.push(unschedule_line(id, "check the CI"));
        }
        assert!(supervisor.timers().is_empty(), "the timer is gone");
        assert_eq!(lines, vec!["◷ 已取消 tm-1 check the CI".to_string()]);
    }

    #[test]
    fn a_reply_that_names_live_watches_removes_them() {
        use crate::supervisor_client::SupervisorClient as _;

        let supervisor = std::sync::Arc::new(aish_supervisor::Supervisor::new());
        let mut workdisk = watch("work disk");
        workdisk.id = "workdisk".to_string();
        let mut work_a = watch("工作盘占用(a-watch 所在盘)");
        work_a.id = "work-disk-a-watch".to_string();
        supervisor.set_watch(vec![workdisk, work_a]);
        let client = crate::supervisor_client::InProcessClient::new(
            std::sync::Arc::clone(&supervisor),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        let view = View::from_parts(Vec::new(), 0);
        let raw =
            r#"{"message":"移除这两个监控","unwatch":["work-disk-a-watch","workdisk","workdisk"]}"#;
        let reply = parse_reply_with_board(raw, &view, &[]).expect("parsed");
        assert_eq!(
            reply.unwatch,
            vec!["work-disk-a-watch".to_string(), "workdisk".to_string()],
            "deduped while preserving order"
        );
        assert!(reply.refused.is_empty(), "{:?}", reply.refused);
        let names: std::collections::HashMap<_, _> = supervisor
            .watch()
            .into_iter()
            .map(|watch| (watch.id, watch.name))
            .collect();
        let mut lines = Vec::new();
        for id in &reply.unwatch {
            client.remove_watch(id).expect("live watch is removed");
            let name = names.get(id).map(String::as_str).unwrap_or("");
            lines.push(unwatch_line(id, name));
        }
        assert!(supervisor.watch().is_empty(), "all named monitors are gone");
        assert!(
            lines[0].contains("已移除监控") && lines[0].contains("工作盘占用"),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("已移除监控") && lines[1].contains("work disk"),
            "{lines:?}"
        );

        // An invented id is refused by the same live-set authority rather
        // than printed as removed.
        let error = client.remove_watch("work-disk-ghost").unwrap_err();
        assert!(
            error.to_string().contains("unknown watch"),
            "unknown monitor must be reported: {error}"
        );
    }

    #[test]
    fn the_monitor_list_exposes_ids_for_removal() {
        let mut item = watch("work disk");
        item.id = "workdisk".to_string();
        let rendered = monitor_list(&[item]);
        assert!(
            rendered.contains("workdisk (work disk) = 42%"),
            "the planner needs the id it can name in unwatch: {rendered}"
        );
    }

    #[test]
    fn the_planner_prompt_lists_the_unwatch_action() {
        assert!(
            SYSTEM.contains("unwatch: [\"<watch id>\"]"),
            "planner must know how to remove monitors: {SYSTEM}"
        );
        assert!(
            SYSTEM.contains("never resume, stop, create or message a session to remove one"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("never resume a running, waiting or conversing session"),
            "{SYSTEM}"
        );
    }

    #[test]
    fn an_unknown_timer_id_is_reported_and_leaves_the_schedule_intact() {
        // A hallucinated id must not fail the turn, cancel anything, or pass
        // silently: the live timers stay as they were and CHAT says which id
        // was unknown.
        let view = View::from_parts(Vec::new(), 0);
        let timers = vec![
            timer_row("tm-1", "check the CI"),
            timer_row("tm-2", "rotate the token"),
        ];
        let raw = r#"{"message":"取消","unschedule":["tm-ghost","tm-1","tm-ghost"]}"#;
        let reply = parse_reply_with_board(raw, &view, &timers).expect("parsed");
        assert_eq!(reply.unschedule, vec!["tm-1".to_string()]);
        assert_eq!(
            reply.refused,
            vec!["· 没有 tm-ghost 这个定时任务（现有 2 个）".to_string()]
        );
        assert_eq!(timers.len(), 2, "the live schedule is untouched");
    }

    #[test]
    fn planner_context_lists_every_scheduled_task() {
        // The model can only cancel an id it was shown, so both ids and the
        // person's words have to be in the prompt, between the sessions and
        // the monitors.
        let timers = vec![
            timer_row("tm-1", "check the CI"),
            timer_row("tm-2", "rotate the token"),
        ];
        let view = View::from_parts(Vec::new(), 0);
        let context = planner_context(
            "取消这两个定时任务",
            "",
            &view,
            &[],
            &[],
            &timers,
            "aish",
            "",
        )
        .expect("context");
        assert!(
            context.contains("Scheduled tasks (id · every period · task):"),
            "{context}"
        );
        assert!(
            context.contains("tm-1 · every 10m · check the CI"),
            "{context}"
        );
        assert!(
            context.contains("tm-2 · every 10m · rotate the token"),
            "{context}"
        );
        let sessions = context
            .find("Sessions (id, lifecycle, result card):")
            .unwrap();
        let schedule = context.find("Scheduled tasks").unwrap();
        let monitors = context.find("Active monitors:").unwrap();
        let request = context.find("User request:").unwrap();
        assert!(sessions < schedule && schedule < monitors, "{context}");
        assert!(monitors < request, "{context}");
    }

    #[test]
    fn an_empty_schedule_leaves_the_prompt_without_a_section() {
        // A heading over no rows reads as a failed load, and a board with no
        // timers must not spend a line on an empty list.
        let view = View::from_parts(Vec::new(), 0);
        let context =
            planner_context("hello", "", &view, &[], &[], &[], "aish", "").expect("context");
        assert!(!context.contains("Scheduled tasks"), "{context}");
        assert!(context.ends_with("User request:\nhello"), "{context}");
    }

    #[test]
    fn a_session_created_with_a_chinese_goal_passes_the_character_budget() {
        // Three bytes per character: a byte budget would refuse a goal the
        // person could legitimately write.
        let goal = "修".repeat(3_000);
        let raw = format!(r#"{{"sessions":[{{"action":"create","goal":"{goal}"}}]}}"#);
        let reply = parse_reply(&raw).expect("parsed");
        assert!(reply.sessions.refusal.is_none(), "{:?}", reply.sessions);
        assert_eq!(reply.sessions.actions.len(), 1);
    }

    #[test]
    fn a_chinese_plan_step_passes_the_character_budget() {
        // The same rule for the other side of a turn: a step prompt and a
        // schedule task are the worker's instructions and the person's words,
        // so they are measured in characters too.
        let prompt = "改".repeat(3_500);
        let raw = format!(
            r#"{{"steps":[{{"id":"a","title":"{title}","prompt":"{prompt}","depends_on":[],"priority":0,"acceptance":["{accept}"]}}]}}"#,
            title = "题".repeat(150),
            accept = "过".repeat(400),
        );
        let reply = parse_reply(&raw).expect("parsed");
        assert_eq!(reply.steps.len(), 1);
        assert_eq!(reply.steps[0].prompt.chars().count(), 3_500);

        // A Chinese schedule task is bounded in characters as well.
        let task = "查".repeat(1_800);
        let raw = format!(
            r#"{{"message":"每小时检查一次","schedule":{{"every":"1h","task":"{task}"}}}}"#
        );
        let reply = parse_reply(&raw).expect("parsed");
        assert!(reply.schedule.is_some(), "{:?}", reply.refused);
        assert_eq!(reply.schedule.unwrap().task.chars().count(), 1_800);
    }

    #[test]
    fn the_planner_prompt_lists_the_dispatch_ladder() {
        // The model can only route work by naming an agent in a step prompt,
        // and `requested_agent` only honours a name from the real ladder. A
        // prompt that omitted it let the model name `omp` on a machine with no
        // `omp` installed.
        let view = View::from_parts(Vec::new(), 0);
        let context = planner_context(
            "use omp to fix it",
            "",
            &view,
            &[],
            &[],
            &[],
            "claude, omp, aish-exec",
            "",
        )
        .expect("context");
        assert!(
            context.contains(
                "Coding agents available for dispatch (name them in step prompts to route work):"
            ),
            "{context}"
        );
        assert!(context.contains("claude, omp, aish-exec"), "{context}");
        // It sits after the monitors and before the request, so the request is
        // still the last thing the model reads.
        let monitors = context.find("Active monitors:").unwrap();
        let backends = context
            .find("Coding agents available for dispatch")
            .unwrap();
        let request = context.find("User request:").unwrap();
        assert!(monitors < backends && backends < request, "{context}");
    }

    #[test]
    fn an_empty_dispatch_ladder_says_none_explicitly() {
        let view = View::from_parts(Vec::new(), 0);
        let context =
            planner_context("just fix it", "", &view, &[], &[], &[], "", "").expect("context");
        // A blank list would read as "anything goes"; the empty case names the
        // only worker that exists.
        assert!(
            context.contains("(none — use the built-in worker)"),
            "{context}"
        );
        // Whitespace-only is the same case.
        let padded =
            planner_context("just fix it", "", &view, &[], &[], &[], "   ", "").expect("context");
        assert!(
            padded.contains("(none — use the built-in worker)"),
            "{padded}"
        );
    }

    #[test]
    fn the_planner_prompt_lists_sessions_and_the_action_shape() {
        // The prompt names the only actions a model may emit and the wire shape
        // it must use, so a reply that invents a verb is a parse error rather
        // than a silently dropped command.
        assert!(SYSTEM.contains("\"action\":\"resume|stop|delete|query\""));
        // A delete is irreversible, so the prompt has to draw the line the
        // parser and the CHAT line draw: stop is the resumable one, and the
        // model may not turn "cancel that" into a removal.
        assert!(SYSTEM.contains("`delete` removes it for good"), "{SYSTEM}");
        assert!(
            SYSTEM.contains("a request to stop, cancel or pause is a `stop`"),
            "{SYSTEM}"
        );
        assert!(SYSTEM.contains("using only ids listed under Sessions"));
        // It also documents the batch cap the parser enforces and the fact that
        // an over-budget list runs nothing, so a model that needs ten clean-ups
        // splits them instead of losing all ten to a refusal.
        assert!(
            SYSTEM.contains("At most 8 session operations per reply"),
            "{SYSTEM}"
        );
        assert!(SYSTEM.contains("refused whole"), "{SYSTEM}");
        // And the narration rule the validator implements: no prose is required
        // when the reply carries structure, but nothing at all is not an answer.
        assert!(SYSTEM.contains("may leave `message` empty"), "{SYSTEM}");
        assert!(SYSTEM.contains("never send an empty reply"), "{SYSTEM}");
        // The numbers in the prompt are literals (`concat!` only folds
        // literals), so they are tied back to the constants here: a raised cap
        // with a stale prompt would have the model write batches the parser
        // refuses.
        assert!(
            SYSTEM.contains(&format!(
                "At most {} session operations",
                aish_supervisor::hub::MAX_ACTIONS
            )),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains(&format!("At most {MAX_STEPS} steps")),
            "{SYSTEM}"
        );
        // The dependency rule the shipped planner path implements: a reference
        // outside the reply's own steps and the Agenda is dropped and reported
        // rather than failing the plan, so the prompt must name the two legal
        // id spaces *and* say what happens to anything else.
        assert!(
            SYSTEM.contains(
                "Every depends_on entry must be the id of a step in this same reply, or the id of a ticket already on the Agenda"
            ),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("a reference to anything else is dropped and reported"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("name an Agenda ticket id to run after existing work"),
            "{SYSTEM}"
        );
        // A session id is the mistake the old prompt invited: resumable session
        // ids are visible under Sessions, so the model reached for the one id
        // space that is never a plan node.
        assert!(
            SYSTEM.contains("A session id is never a prerequisite"),
            "{SYSTEM}"
        );
        // The tool names are CLIs, not the OpenMP library: the observed bug was
        // a plan that split "omp" work into OpenMP-parallel steps.
        assert!(
            SYSTEM.contains(
                "Bare omp, codex or claude means that CLI tool — never OpenMP and never a library"
            ),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("put that instruction verbatim as the first line of the step prompt"),
            "{SYSTEM}"
        );
        // The two worker families and their capabilities: the model has to know
        // that the built-in worker is a full agent so it does not reach for an
        // external CLI, and that an external CLI is only named on request.
        assert!(
            SYSTEM.contains("aish is the built-in worker: a full agent with bash, read, write, edit, grep, python and web access")
        );
        assert!(
            SYSTEM.contains("external coding-agent CLIs: full multi-turn coding agents that read, edit and run code themselves")
        );
        assert!(SYSTEM.contains("Name one only when the person named it"));
        let context = planner_context(
            "clean up",
            "",
            &View::from_parts(Vec::new(), 0),
            &[],
            &[aish_supervisor::hub::HubSession {
                id: "tk-s-abc".to_string(),
                title: "fix the parser".to_string(),
                lifecycle: aish_supervisor::hub::SessionLifecycle::Done,
                wait: None,
                goal: "fix the parser".to_string(),
                worker: "aish-exec".to_string(),
                card: None,
                relays: 0,
                ctx_percent: 0,
                updated_at: 0,
            }],
            &[],
            "aish",
            "",
        )
        .expect("context");
        assert!(
            context.contains("tk-s-abc [done] fix the parser"),
            "{context}"
        );
    }

    #[test]
    fn the_session_section_has_its_own_budget() {
        let sessions: Vec<_> = (0..60)
            .map(|n| aish_supervisor::hub::HubSession {
                id: format!("tk-s-{n}"),
                title: "title ".repeat(40),
                lifecycle: aish_supervisor::hub::SessionLifecycle::Idle,
                wait: None,
                goal: String::new(),
                worker: String::new(),
                card: None,
                relays: 0,
                ctx_percent: 0,
                updated_at: 0,
            })
            .collect();
        let rendered = session_list(&sessions);
        assert!(rendered.len() <= MAX_SESSIONS, "{}", rendered.len());
        assert!(!rendered.is_empty());
    }

    fn schedule(every: &str, kind: Option<&str>, task: &str) -> ModelSchedule {
        ModelSchedule {
            every: every.to_string(),
            at: String::new(),
            kind: kind.map(str::to_string),
            task: task.to_string(),
            acceptance: Vec::new(),
        }
    }

    fn timer_row(id: &str, task: &str) -> ScheduledRow {
        ScheduledRow {
            id: id.to_string(),
            task: task.to_string(),
            kind: aish_supervisor::TimerKind::Goal,
            period: "10m".to_string(),
            due_in: 42,
            thread: "s3".to_string(),
            once: false,
            runs: 0,
            last_run: String::new(),
        }
    }

    #[test]
    fn a_schedule_without_recurring_intent_is_refused() {
        // The person said "check the CI", not "check it every 30 minutes". A
        // model that schedules anyway would bill forever from one sentence.
        let refused =
            parse_schedule_request(&schedule("30m", None, "check the CI"), "check the CI");
        assert!(refused.is_err(), "{refused:?}");
        assert!(refused.unwrap_err().contains("recurring"));
    }

    #[test]
    fn an_explicit_recurring_request_is_accepted() {
        let request = parse_schedule_request(
            &schedule("30m", Some("goal"), "check the CI"),
            "every 30 minutes check the CI",
        )
        .expect("explicit intent");
        assert_eq!(request.cadence, Cadence::Every { seconds: 1_800 });
        assert_eq!(request.kind, aish_supervisor::TimerKind::Goal);
        assert_eq!(request.task, "check the CI");
    }

    #[test]
    fn a_period_outside_the_allowed_range_is_refused() {
        // One second would fire on every pass; a year would never fire.
        assert!(parse_schedule_request(&schedule("1s", None, "x"), "every 1s x").is_err());
        assert!(parse_schedule_request(&schedule("365d", None, "x"), "every year x").is_err());
        // The floor and ceiling themselves are accepted.
        assert!(parse_schedule_request(&schedule("30s", None, "x"), "every 30s x").is_ok());
    }

    #[test]
    fn schedule_periods_parse_with_and_without_units() {
        assert_eq!(parse_schedule_period("30s"), Some(30));
        assert_eq!(parse_schedule_period("30"), Some(30));
        assert_eq!(parse_schedule_period("5m"), Some(300));
        assert_eq!(parse_schedule_period("2h"), Some(7_200));
        assert_eq!(parse_schedule_period("1d"), Some(86_400));
        assert_eq!(parse_schedule_period(""), None);
        assert_eq!(parse_schedule_period("xm"), None);
    }

    #[test]
    fn an_unknown_schedule_kind_is_refused() {
        let refused = parse_schedule_request(
            &schedule("30m", Some("explode"), "check"),
            "every 30m check",
        );
        assert!(refused.is_err());
    }

    #[test]
    fn the_planner_prompt_documents_the_schedule_field() {
        // The example must be the wire shape the parser reads, or the model
        // writes a field that is silently dropped.
        assert!(SYSTEM.contains(r#"schedule: {"every":"30m""#), "{SYSTEM}");
    }

    /// The supervisor is a dispatcher, not a worker. Without this the planner
    /// planned its own probes and verification steps: the person's three-line
    /// request became "probe OpenMP, write the file, verify it", and the probe
    /// ticket then froze the two behind it.
    #[test]
    fn the_planner_prompt_states_the_dispatcher_identity() {
        assert!(
            SYSTEM.contains("You are the user's supervisor in an AI shell: a dispatcher and a reviewer, never an executor."),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("You have no shell, no file access and no way to probe a machine"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("the only way any work happens is a step you hand to a worker or to an external agent"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("You decide who does the work, in what order it runs, and whether the result that comes back is acceptable"),
            "{SYSTEM}"
        );
    }

    /// One agent, one turn, one step. The split into probe/write/verify steps is
    /// what turned a trivial hello task into three chained tickets.
    #[test]
    fn the_planner_prompt_requires_the_fewest_steps() {
        assert!(
            SYSTEM.contains("Use the fewest steps that get the work done: a task one agent finishes in one turn is exactly ONE step."),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("Split only for genuinely different owners or workspaces"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("Naming a coding tool and a small task means exactly one step"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("never split one agent's small job into probe, write and verify steps"),
            "{SYSTEM}"
        );
    }

    /// A worker gets no conversation and no sibling step, so a prompt that says
    /// "依 据上游探测结论" cannot be carried out. The prompt has to say so, and to
    /// restate what a step needs.
    #[test]
    fn the_planner_prompt_requires_self_contained_step_prompts() {
        assert!(
            SYSTEM.contains("Every step prompt must be self-contained"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("the worker sees no conversation, no sibling step and no other ticket"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains(
                "Never write \"based on the previous conclusion\", \"continue the plan\""
            ),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("restate every fact and path the step needs"),
            "{SYSTEM}"
        );
    }

    /// Acceptance criteria must be satisfiable from a bounded card. The incident
    /// demanded "report.md 内联了 mkdir/ls … 每组注明 return_code", which a 775-byte
    /// card can never satisfy; the prompt now forbids exactly that shape.
    #[test]
    fn the_planner_prompt_requires_outcome_only_acceptance() {
        assert!(
            SYSTEM.contains("Write each acceptance criterion as a verifiable OUTCOME about the work in the workspace"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("not merely a statement that the result card says so"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM
                .contains("Do not start a workspace-outcome criterion with 'the result card says'"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("a concrete result value, the path of a saved artifact, a test command with its numeric pass/fail outcome"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains("never require the inline raw output of a command, a file's full contents or a verbatim quote in the report"),
            "{SYSTEM}"
        );
        assert!(
            SYSTEM.contains(
                "A criterion that cannot be judged from the result card plus the files and commands it names is badly written"
            ),
            "{SYSTEM}"
        );
    }

    #[test]
    fn the_planner_prompt_preserves_the_working_directory_for_the_dispatcher() {
        assert!(SYSTEM.contains("工作目录：\"<absolute path>\""), "{SYSTEM}");
        assert!(
            SYSTEM.contains("the dispatcher reads that line to set the worker's current directory"),
            "{SYSTEM}"
        );
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;
    use parking_lot::Mutex;

    /// Stands in for `aish_security::secret::redact_secrets`: the assertions
    /// below are about *where* the redactor is applied, not about which
    /// patterns it knows.
    fn redactor() -> Arc<dyn Fn(&str) -> String + Send + Sync> {
        Arc::new(|text: &str| text.replace("SECRET-VALUE", "[REDACTED:api_key]"))
    }

    struct Sink {
        calls: Mutex<Vec<(String, Vec<(String, String)>)>>,
    }

    impl ArchiveSink for Sink {
        fn archive(&self, summary: &str, turns: &[(String, String)]) -> Result<(), String> {
            self.calls
                .lock()
                .push((summary.to_string(), turns.to_vec()));
            Ok(())
        }
    }

    fn with_redactor() -> (Conversation, Arc<Sink>) {
        let sink = Arc::new(Sink {
            calls: Mutex::new(Vec::new()),
        });
        let mut conversation =
            Conversation::with_archive(Some(Arc::clone(&sink) as Arc<dyn ArchiveSink>));
        conversation.set_redactor(redactor());
        (conversation, sink)
    }

    #[test]
    fn a_recorded_turn_is_redacted_before_the_planner_can_read_it() {
        let (mut conversation, _sink) = with_redactor();
        conversation.record("you", "connect with SECRET-VALUE now");
        let recent = conversation.recent();
        assert!(!recent.contains("SECRET-VALUE"), "{recent}");
        assert!(recent.contains("[REDACTED:api_key]"), "{recent}");
    }

    /// Fill the dialogue past the compression trigger without a credential in
    /// every turn, so the assertions are about the turns that do carry one.
    fn fill(conversation: &mut Conversation) {
        for n in 0..8 {
            conversation.record("you", &format!("turn {n} {}", "padding ".repeat(200)));
            conversation.record("sup", &format!("ack {n}"));
        }
    }

    #[test]
    fn the_archived_copy_is_redacted_too_not_only_the_prompt() {
        // The archive outlives the context, so a redactor that only ran when
        // the prompt was assembled would still leave the credential on disk.
        let (mut conversation, sink) = with_redactor();
        conversation.record("you", "token is SECRET-VALUE");
        conversation.record("sup", "noted");
        fill(&mut conversation);
        let compression = conversation.begin_compression().expect("due");
        conversation
            .commit_compression(&compression, "the person mentioned a token")
            .expect("commit");
        let calls = sink.calls.lock();
        let (_, turns) = &calls[0];
        assert!(
            turns.iter().all(|(_, text)| !text.contains("SECRET-VALUE")),
            "{turns:?}"
        );
    }

    #[test]
    fn an_installed_summary_is_redacted_before_it_becomes_the_prompt_prefix() {
        let (mut conversation, _sink) = with_redactor();
        conversation.record("you", "hello");
        conversation.record("sup", "hi");
        fill(&mut conversation);
        let compression = conversation.begin_compression().expect("due");
        conversation
            .commit_compression(&compression, "the key is SECRET-VALUE")
            .expect("commit");
        assert!(!conversation.summary().contains("SECRET-VALUE"));
        assert!(!conversation.recent().contains("SECRET-VALUE"));
    }

    #[test]
    fn a_conversation_without_a_redactor_is_byte_identical_to_the_old_shape() {
        let mut conversation = Conversation::default();
        assert!(!conversation.has_redactor());
        conversation.record("you", "plain words");
        assert_eq!(conversation.recent(), "you: plain words\n");
    }

    #[test]
    fn worker_material_is_still_not_recorded_with_a_redactor_present() {
        let (mut conversation, _sink) = with_redactor();
        conversation.record("worker", "SECRET-VALUE");
        assert_eq!(conversation.turn_count(), 0);
    }
}

#[cfg(test)]
mod pending_input_tests {
    use super::PendingInputs;

    /// The lines go out in the order they were typed: a person who sent three
    /// thoughts while the supervisor was thinking expects to be answered about
    /// the first one first.
    #[test]
    fn queued_lines_leave_in_the_order_they_arrived() {
        let mut pending = PendingInputs::default();
        assert_eq!(pending.push("先备份"), Ok(1));
        assert_eq!(pending.push("再轮换"), Ok(2));
        assert_eq!(pending.push("最后验证"), Ok(3));
        assert_eq!(pending.pop().as_deref(), Some("先备份"));
        assert_eq!(pending.pop().as_deref(), Some("再轮换"));
        assert_eq!(pending.pop().as_deref(), Some("最后验证"));
        assert_eq!(pending.pop(), None);
        assert!(pending.is_empty());
    }

    /// A queue that grows without bound is a leak the person cannot see; the
    /// cap is reported so the line can say why it was not taken.
    #[test]
    fn the_queue_refuses_past_its_cap() {
        let mut pending = PendingInputs::default();
        for n in 0..PendingInputs::CAP {
            assert_eq!(pending.push(&format!("line {n}")), Ok(n + 1));
        }
        assert_eq!(pending.push("one too many"), Err(PendingInputs::CAP));
        assert_eq!(pending.len(), PendingInputs::CAP, "nothing was dropped");
    }

    /// Blank input is not a queued thought, and it must not consume a slot.
    #[test]
    fn a_blank_line_is_not_queued() {
        let mut pending = PendingInputs::default();
        assert_eq!(pending.push("   \n\t "), Ok(0));
        assert!(pending.is_empty());
    }
}

#[cfg(test)]
mod one_shot_schedule_tests {
    use super::*;

    fn at(clock: &str, task: &str) -> ModelSchedule {
        ModelSchedule {
            every: String::new(),
            at: clock.to_string(),
            kind: None,
            task: task.to_string(),
            acceptance: Vec::new(),
        }
    }

    /// A clock time is a one-shot: the request carries the instant and the
    /// label, not a period.
    #[test]
    fn a_clock_time_becomes_a_one_shot() {
        let request = parse_schedule_request(
            &at("17:00", "在 /home/xzx/app/test 让 omp 分析有多少文件"),
            "创建定时任务，今天 17 点整，在 /home/xzx/app/test 让 omp 分析有多少文件",
        )
        .expect("a clock is an explicit one-shot");
        match request.cadence {
            Cadence::At { unix, label, .. } => {
                assert_eq!(label, "17:00");
                let at = chrono::DateTime::from_timestamp(unix as i64, 0)
                    .expect("instant")
                    .with_timezone(&chrono::Local);
                assert_eq!(at.format("%H:%M").to_string(), "17:00");
            }
            other => panic!("expected a one-shot: {other:?}"),
        }
    }

    /// Both shapes in one reply is ambiguous, and a model that sends both is
    /// guessing: refuse rather than pick.
    #[test]
    fn a_period_and_a_clock_together_are_refused() {
        let both = ModelSchedule {
            every: "30m".to_string(),
            at: "17:00".to_string(),
            kind: None,
            task: "check".to_string(),
            acceptance: Vec::new(),
        };
        let error = parse_schedule_request(&both, "今天 17 点每 30 分钟检查一次")
            .expect_err("both is ambiguous");
        assert!(error.contains("both"), "{error}");
    }

    /// A clock without the person asking for one is the model inventing work.
    #[test]
    fn a_clock_the_person_did_not_name_is_refused() {
        let error = parse_schedule_request(&at("17:00", "check"), "check the CI")
            .expect_err("no clock in the request");
        assert!(error.contains("clock"), "{error}");
    }

    /// A time already past today means tomorrow: scheduling into the past
    /// would fire the moment it is registered.
    #[test]
    fn a_clock_already_past_today_lands_tomorrow() {
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 12, 7, 18, 30, 0)
            .single()
            .expect("a local noon");
        let (unix, today) = next_local_at("17:00", now).expect("resolves");
        assert!(!today, "17:00 is behind 18:30");
        let at = chrono::DateTime::from_timestamp(unix as i64, 0)
            .unwrap()
            .with_timezone(&chrono::Local);
        assert_eq!(at.format("%Y-%m-%d %H:%M").to_string(), "2026-12-08 17:00");
    }

    #[test]
    fn a_clock_still_ahead_today_stays_today() {
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 12, 7, 9, 0, 0)
            .single()
            .expect("a local morning");
        let (unix, today) = next_local_at("17:00", now).expect("resolves");
        assert!(today);
        let at = chrono::DateTime::from_timestamp(unix as i64, 0)
            .unwrap()
            .with_timezone(&chrono::Local);
        assert_eq!(at.format("%Y-%m-%d %H:%M").to_string(), "2026-12-07 17:00");
    }
}
