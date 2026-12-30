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

mod compress;
mod conversation;
mod parse;
mod planner;
mod schedule;
mod types;

#[cfg(test)]
mod one_shot_schedule_tests;
#[cfg(test)]
mod pending_input_tests;
#[cfg(test)]
mod redaction_tests;
#[cfg(test)]
mod tests;

pub use self::compress::{checked_summary, compress};
pub use self::conversation::Conversation;
pub use self::parse::{session_refusal_line, unschedule_line, unwatch_line};
pub use self::planner::{respond, respond_messages, PlannedReply};
pub use self::schedule::{next_local_at, one_shot_intent_clear, schedule_intent_clear};
pub use self::types::{ArchiveSink, Cadence, Compression, PendingInputs, Reply, ScheduleRequest};

#[cfg(test)]
pub(crate) use self::compress::planner_context;
pub(crate) use self::compress::{
    agenda, backends_section, bounded, memory_section, monitor_list, schedule_section, session_list,
};
#[cfg(test)]
pub(crate) use self::parse::parse_reply;
pub(crate) use self::parse::{
    embeds_action, parse_reply_allowing, parse_reply_with_board, response_json_body,
};
#[cfg(test)]
pub(crate) use self::planner::{
    assistant_tool_message, fit_sections, is_tool_rejection, planner_messages, supervisor_tool,
    tool_arguments_object, tool_success_message,
};
pub(crate) use self::planner::{
    memory_draft_schema, planner_state, planner_tool_result, planner_user_message,
    run_control_plane_tool, watch_spec_schema, ControlSampling, MAX_WATCH_PROPOSALS,
};
#[cfg(test)]
pub(crate) use self::schedule::parse_schedule_period;
pub(crate) use self::schedule::parse_schedule_request;
pub(crate) use self::types::{ModelReply, ModelSchedule};
