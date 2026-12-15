//! Which worker a ticket goes to, and what happens when that worker fails.
//!
//! The supervisor's job is to dispatch and check, never to do the work. The
//! default worker is an **independent process**: `aish --exec`
//! ([`Agent::AishExec`]), talking to the supervisor over
//! [`crate::worker_channel`]. Isolation is the point — a panicking or wedged
//! worker must not take the board, the store or another ticket with it — and it
//! is also what makes "stop" mean something: the parent can kill a process.
//!
//! The ladder, cheapest-first for the machine and most-isolated-first for the
//! ticket:
//!
//! 1. [`Agent::AishExec`] — the same binary run headless as a child process.
//!    Always present, needs no login of its own, and cannot crash the supervisor.
//! 2. An external coding agent already installed here (`claude`, `codex`,
//!    `omp`, `opencode`, `pi`), but only when the ticket is hard or the child
//!    process failed. These tools are the user's choice, not a default: a machine
//!    that happens to have `codex` installed must still run tickets on aish.
//! 3. [`Agent::Aish`] — the shell's own model loop, in-process. The last resort:
//!    it is used when a child process is impossible (no binary, no work root) or
//!    when everything else already failed.
//!
//! "Hard" is decided before any work starts, from the ticket text alone, so the
//! decision is testable and does not depend on a model agreeing with itself.
//! Escalation after a failure is decided by the pass, which knows the report.

use std::time::Duration;

use crate::agents::{self, Agent, Availability, Consent, Failure};
use crate::domain::{Report, ReportState};

/// How long an external agent gets before it is killed.
///
/// Generous: these tools solve real tasks, and the panel keeps painting while
/// one runs. The point of the budget is that a wedged agent cannot hold a
/// ticket forever, not that the work must be quick.
pub const DEFAULT_BUDGET: Duration = Duration::from_secs(600);

/// Words that mark a ticket as too large for the built-in loop.
///
/// Deliberately conservative: escalating costs a subprocess and a different
/// model, so a ticket only goes external when it names one of these. A false
/// negative costs one retry; a false positive spends an agent on a task aish
/// could have done.
const HARD_MARKERS: [&str; 18] = [
    "refactor",
    "migrate",
    "migration",
    "rewrite",
    "port",
    "upgrade",
    "architect",
    "redesign",
    "implement the",
    "multiple files",
    "across the codebase",
    "entire",
    "whole module",
    "test suite",
    "benchmark",
    "profile",
    "debug the crash",
    "investigate why",
];

/// Whether a ticket is hard enough to hand straight to an external agent.
///
/// Matched case-insensitively on the whole task text. A short task never
/// escalates: "fix the typo" is not a migration however it is phrased.
pub fn is_hard(task: &str) -> bool {
    let lower = task.to_ascii_lowercase();
    if lower.split_whitespace().count() < 4 {
        return false;
    }
    HARD_MARKERS
        .iter()
        .any(|marker| contains_marker(&lower, marker))
}

/// Whether `marker` appears in `haystack` as a whole word or phrase.
///
/// Substring matching read `port` out of `support` and `import`, so an ordinary
/// ticket that merely mentioned support was escalated to a coding agent. A
/// boundary on both sides is the rule the markers always meant, including the
/// multi-word ones: `implement the` is not a phrase inside `implement these`.
fn contains_marker(haystack: &str, marker: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(marker).any(|(start, _)| {
        let before = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let end = start + marker.len();
        let after = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        before && after
    })
}

/// Verbs that turn "omp" from a mention into an instruction.
///
/// The distinction is the whole point: a ticket that *talks about* omp ("the
/// omp config lives in …") must not be handed to omp, while "use omp for this"
/// must not be answered by the prompt layer pretending it can. Only an
/// imperative cue directly in front of the name counts, which is why `with`
/// ("install omp with brew") and `run` ("run omp --version") are absent: both
/// describe the tool rather than hand it the work.
const DELEGATION_CUES: [&str; 9] = [
    "use", "using", "via", "let", "ask", "delegate", "hand", "call", "invoke",
];

/// The words that may sit between a cue and the name: "delegate **to** omp",
/// "use **the** claude cli".
const DELEGATION_FILLERS: [&str; 3] = ["to", "the", "installed"];

/// Delegation cues in Chinese, where whitespace does not separate words.
const DELEGATION_CUES_CJK: [&str; 5] = ["用", "交给", "让", "通过", "调用"];

/// The external agent a ticket explicitly asks for, if any.
///
/// `None` for a mere mention. The check is deliberately narrow, because a false
/// positive spends an agent the person did not ask for while a false negative
/// merely keeps the ticket on the rungs it would use anyway.
///
/// When a ticket names more than one agent, **the first instruction wins**: the
/// leftmost delegated name is the work the person put first, and any later one
/// is a follow-up this dispatcher cannot pipeline anyway. Iterating the
/// escalation order and returning the first hit gave the opposite answer — "use
/// omp to write the parser, then use claude to review it" went to `claude`,
/// because `claude` comes earlier in the ladder, and the reason then claimed the
/// task had named claude. The ladder decides *who may run a ticket nobody named*;
/// it must not reorder a person's own sentence.
///
/// Only the *first* occurrence of each name is considered: a ticket that says
/// "use omp, not the omp from the old install" is about omp either way.
pub fn requested_agent(task: &str) -> Option<Agent> {
    delegation_scan(&task.to_lowercase()).map(|(agent, _, _)| agent)
}

/// The delegation instruction a ticket states, as a quotable clause.
///
/// Returns the agent the ticket names and the slice of `task` that carries the
/// instruction — from the cue word through the agent's name, e.g. `"用 omp"` in
/// `"用 omp 修一下这个测试"` or `"delegate to claude"` in `"please delegate to
/// claude for the parser work"`. `None` when nothing is delegated.
///
/// A planner splitting one goal into steps routinely restates the goal as a
/// task and drops *who* should do it ("用 omp 修一下这个测试" becomes "修一下这个
/// 测试"). The dispatcher reads the ticket text to pick a worker, so the clause
/// is what has to survive the split; [`Supervisor::accept_plan`] prepends it to
/// a step that names nobody.
///
/// The matcher scans a lowercased copy, so its offsets are checked against
/// `task` before slicing: a name whose case folding changes the byte length
/// (the Turkish dotless i and friends) would otherwise cut a character in half.
/// Returning `None` there is the safe answer — an uninjected step still runs,
/// while a corrupted prompt does not.
pub fn delegation_clause(task: &str) -> Option<(Agent, &str)> {
    // The scan walks a lowercased copy and its offsets are reused on the
    // original, which is only sound when case folding kept the byte length.
    // Non-ASCII letters can fold to more bytes (the Turkish `İ`), so a length
    // change means the offsets may point into the middle of a character: no
    // clause is better than a corrupted one.
    let lower = task.to_lowercase();
    if lower.len() != task.len() {
        return None;
    }
    let (agent, from, to) = delegation_scan(&lower)?;
    if !task.is_char_boundary(from) || !task.is_char_boundary(to) || from >= to {
        return None;
    }
    Some((agent, &task[from..to]))
}

/// The single matcher behind [`requested_agent`] and [`delegation_clause`]:
/// both the dispatcher and the plan injector must agree on what counts as an
/// instruction, so the scan lives here once. Offsets are byte ranges into the
/// lowercased text, from the cue word through the agent's name.
fn delegation_scan(lower: &str) -> Option<(Agent, usize, usize)> {
    // Tokens carry their byte offset so two agents' instructions can be
    // ordered. An index into the list is not enough: a CJK match is a substring
    // search rather than a token, and the two must be comparable.
    let mut words: Vec<(&str, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for (offset, ch) in lower.char_indices() {
        let separator = ch.is_whitespace() || ",.;:()[]{}\"'`!?".contains(ch);
        match (separator, start) {
            (true, Some(from)) => {
                words.push((&lower[from..offset], from));
                start = None;
            }
            (false, None) => start = Some(offset),
            _ => {}
        }
    }
    if let Some(from) = start {
        words.push((&lower[from..], from));
    }
    // Each hit carries the cue's offset (for ordering the sentence) and the
    // end of the agent's name (so a caller can quote the clause verbatim).
    let mut best: Option<(usize, Agent, usize)> = None;
    for agent in Agent::EXTERNAL {
        let Some(name) = agent.binary() else {
            continue;
        };
        // Cue start and name end of the earliest hit for this agent.
        let mut at: Option<(usize, usize)> = None;
        let mut hit = |from: usize, to: usize| {
            // Keep the pair of the earliest hit: taking a later hit's end
            // would over-extend the clause while still ordering it by an
            // earlier offset.
            if at.is_none_or(|(seen, _)| from < seen) {
                at = Some((from, to));
            }
        };
        // Chinese has no word breaks, so the cue is a prefix of the name and
        // the name never stands alone as a token: check it before the token
        // scan can skip this agent.
        for cue in DELEGATION_CUES_CJK {
            for needle in [format!("{cue}{name}"), format!("{cue} {name}")] {
                if let Some(offset) = lower.find(&needle) {
                    hit(offset, offset + needle.len());
                }
            }
        }
        if let Some(index) = words.iter().position(|(word, _)| *word == name) {
            // Walk back over fillers ("to", "the") to the nearest content word,
            // and require that word to be an imperative. "the omp config" fails
            // because `the` is a filler and there is no cue before the next
            // content word; "delegate to omp" passes.
            let mut cursor = index;
            while cursor > 0 && DELEGATION_FILLERS.contains(&words[cursor - 1].0) {
                cursor -= 1;
            }
            if cursor > 0 && DELEGATION_CUES.contains(&words[cursor - 1].0) {
                let cue_word = words[cursor - 1];
                hit(cue_word.1, words[index].1 + name.len());
            }
        }
        if let Some((from, to)) = at {
            // Strict `<` keeps the escalation order as the tie-break when two
            // names start at the same offset, which only a pathological ticket
            // ("use omp/claude") can produce.
            if best.is_none_or(|(seen, _, _)| from < seen) {
                best = Some((from, agent, to));
            }
        }
    }
    best.map(|(from, agent, to)| (agent, from, to))
}

/// The worker for one dispatch, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// Where the work goes.
    pub agent: Agent,
    /// Human-readable reason, shown on the panel so the operator can see why a
    /// ticket left the shell.
    pub reason: String,
}

/// Pick a worker for a new ticket.
///
/// The first rung is `aish --exec` as a child process: a ticket always runs in
/// its own process unless the machine cannot start one (`self_exec` false — no
/// binary, no work root), or the ticket is hard enough that the user's own
/// coding agent is a better choice.
///
/// `installed` is what the probe found, in escalation order. Nothing installed
/// is the normal case, not a failure: `aish --exec` needs no probe.
///
/// Only agents that can express [`Consent::Workspace`] are considered; use
/// [`choose_consenting`] when the caller's policy is stricter.
pub fn choose(task: &str, installed: &[Availability]) -> Choice {
    choose_with(task, installed, true)
}

/// [`choose`] with the process-worker capability made explicit.
///
/// `self_exec: false` is the in-process-only machine: the caller cannot start a
/// child (a test that forbids processes, a host without the binary). The ladder
/// then starts where it used to, at [`Agent::Aish`].
pub fn choose_with(task: &str, installed: &[Availability], self_exec: bool) -> Choice {
    choose_consenting(task, installed, self_exec, Consent::Workspace)
}

/// [`choose`] under one policy, and with what the probe actually proved.
///
/// Two filters, both of which exist because the alternative is a wasted ticket:
/// an agent whose first run refused ([`Availability::usable`]) is skipped like a
/// missing one, and an agent that cannot encode `consent` in its argv
/// ([`Agent::support`]) is skipped because running it would grant authority the
/// policy withholds. A machine with no eligible agent still has a worker: the
/// rungs below the coding agents need no consent argument.
pub fn choose_consenting(
    task: &str,
    installed: &[Availability],
    self_exec: bool,
    consent: Consent,
) -> Choice {
    // An explicit instruction outranks the heuristic: when the person names an
    // agent, that agent runs the ticket. The planner answering a delegation
    // itself is the "prompt layer pretending to be execution" failure, and a
    // ticket that says "use omp" must either reach omp or say why it could not.
    let requested = requested_agent(task);
    if let Some(agent) = requested {
        if installed
            .iter()
            .any(|one| one.agent == agent && one.usable() && one.agent.support(consent))
        {
            return Choice {
                agent,
                reason: format!("task names {}: delegated to it", agent.label()),
            };
        }
    }
    // Named but not dispatchable here. The refusal is built before the branch
    // that picks a rung, because every sentence that explains a substitute
    // needs it: the remedy ("install it", "log in", "this tool has no headless
    // mode") is the only part of the decision a person can act on. It used to
    // be appended only outside the hard-task branch, so `use opencode to
    // refactor the whole module` reported "hard task: no usable coding agent"
    // with no account of the name the ticket had given.
    let refusal = requested.map(|agent| named_refusal(agent, installed, consent));
    if is_hard(task) {
        if let Some(agent) = eligible(installed, consent).map(|one| one.agent) {
            return Choice {
                agent,
                reason: explained(
                    refusal.as_deref(),
                    format!("hard task: escalated to {}", agent.label()),
                ),
            };
        }
        if self_exec {
            return Choice {
                agent: Agent::AishExec,
                reason: explained(
                    refusal.as_deref(),
                    "hard task: no usable coding agent, using aish --exec".to_string(),
                ),
            };
        }
        return Choice {
            agent: Agent::Aish,
            reason: explained(
                refusal.as_deref(),
                "hard task, but no worker process can start".to_string(),
            ),
        };
    }
    // Not hard, so the default rung is the child process. `refusal` is
    // `Some` only when the ticket named an agent that could not take it — a
    // dispatchable one returned above.
    let (agent, fallback) = if self_exec {
        (Agent::AishExec, "using aish --exec")
    } else {
        (Agent::Aish, "using the built-in loop")
    };
    Choice {
        agent,
        reason: match refusal {
            Some(why) => format!("{why}; {fallback}"),
            None if self_exec => "runs in its own aish --exec process".to_string(),
            None => "handled by the built-in loop".to_string(),
        },
    }
}

/// A rung's own sentence, preceded by why a named agent did not take the
/// ticket.
///
/// The two facts are independent — "who ran it" and "what the ticket asked
/// for" — so both belong in the line, and the refusal comes first because it
/// names the remedy.
fn explained(refusal: Option<&str>, base: impl Into<String>) -> String {
    let base = base.into();
    match refusal {
        Some(why) => format!("{why}; {base}"),
        None => base,
    }
}

/// Why a ticket's named agent cannot take it, in the person's own terms.
///
/// The three answers are three different remedies, so they are three different
/// sentences: nothing on this machine to install-and-retry, a program that
/// cannot express the configured policy, and a program that was found but did
/// not answer its probe.
fn named_refusal(agent: Agent, installed: &[Availability], consent: Consent) -> String {
    // "Found" means the probe resolved a path, not merely that the agent has
    // an entry in the roster: every agent has one, with `path: None` when it is
    // missing.
    if !installed
        .iter()
        .any(|one| one.agent == agent && one.available())
    {
        return format!("{} was named but is not installed", agent.label());
    }
    format!(
        "{} was named but cannot run here ({})",
        agent.label(),
        agent
            .unsupported_reason(consent)
            .unwrap_or("it did not answer its probe")
    )
}

/// The first agent that is both proven usable and able to honour `consent`.
///
/// A refusal is not permanent knowledge about the task, but it is permanent
/// knowledge about the *agent* for this process: an unauthenticated CLI stays
/// unauthenticated until someone logs in, so dispatching to it again only
/// repeats the same refusal.
pub fn eligible(installed: &[Availability], consent: Consent) -> Option<&Availability> {
    installed
        .iter()
        .find(|one| one.usable() && one.agent.unsupported_reason(consent).is_none())
}

/// Pick a worker after `failed` went wrong.
///
/// Escalation moves one rung down the ladder and never repeats a rung this
/// ticket already used: `aish --exec` hands over to an installed coding agent,
/// a coding agent hands over to the next one and then to an untried
/// `aish --exec` (the child process is skipped when the ticket is hard), and the
/// in-process loop is the last thing tried because it shares the supervisor's
/// fate.
pub fn escalate(failed: Agent, already: &[Agent], installed: &[Availability]) -> Option<Choice> {
    escalate_consenting(failed, already, installed, Consent::Workspace)
}

/// [`escalate`] under one policy. See [`choose_consenting`] for the filters.
pub fn escalate_consenting(
    failed: Agent,
    already: &[Agent],
    installed: &[Availability],
    consent: Consent,
) -> Option<Choice> {
    // One rung down: never the agent that just failed, never one this ticket
    // already used. Trying a refusing agent twice spends the budget twice for
    // the same refusal.
    let next = installed
        .iter()
        .filter(|one| one.usable() && one.agent.support(consent))
        .map(|one| one.agent)
        // `aish --exec` needs no probe, so it is not in `installed`, but it is
        // a rung: a hard ticket starts on a coding agent and never tried the
        // child process, which must be offered before the in-process loop.
        .chain(std::iter::once(Agent::AishExec))
        // The in-process loop is the final rung, after every process has been
        // tried: it is the least isolated, so it is the last choice.
        .chain(std::iter::once(Agent::Aish))
        .find(|agent| !already.contains(agent) && *agent != failed)?;
    Some(Choice {
        agent: next,
        reason: format!("{} failed: escalated to {}", failed.label(), next.label()),
    })
}

/// Whether a refusal is worth escalating, as opposed to retrying.
///
/// A worker that could not be started, timed out, or refused for lack of auth
/// has told us nothing about the task; another agent may still do it. A worker
/// that ran and answered has done the task, however unhappy the answer.
pub fn should_escalate(failure: &Failure) -> bool {
    match failure {
        Failure::NotInstalled | Failure::Spawn(_) | Failure::Timeout(_) | Failure::Empty => true,
        // A refusal is about credentials or policy, which differ per agent.
        Failure::Exited { .. } => true,
        // The agent never ran: the next rung is one that *can* express the
        // configured policy (or the in-process loop, which asks a person).
        Failure::Policy(_) => true,
        // A stop is the person's answer, not a fault of this agent: the right
        // next move is to stop, never to spend another rung on the ticket.
        Failure::Cancelled => false,
    }
}

/// A report for an external agent's answer.
///
/// The answer becomes the summary; the panel shows it as the ticket's detail.
/// An agent that answered is `ready` even if its answer is a description of
/// work it could not do: only the worker can say "blocked", so the summary is
/// kept verbatim for the person rather than guessed at.
pub fn report_for(answer: &str) -> Report {
    Report {
        state: ReportState::Ready,
        summary: answer.to_string(),
        question: None,
        reviewed: false,
    }
}

/// Mirror an external agent's tool events into its session row.
///
/// The same row is what the result card derives artifacts from, so tool starts
/// and ends must reach it while the agent runs — an external child has no
/// in-process event bridge of its own.
fn record_external_tool_event(
    turn: &crate::session::TurnToken,
    event: &crate::agent_stream::AgentEvent,
) {
    use crate::agent_stream::AgentEvent;
    match event {
        AgentEvent::ToolStart {
            name,
            target,
            source,
            ..
        } => {
            let at = crate::now_secs();
            turn.edit("", |row| {
                row.record_tool_with_source(name.clone(), target.clone(), source.clone(), None, at);
            });
        }
        AgentEvent::ToolEnd { name, ok, .. } => {
            turn.edit("", |row| row.finish_tool(name, *ok));
        }
        _ => {}
    }
}

/// A report for a worker that could not run.
pub fn failure_report(agent: Agent, failure: &Failure) -> Report {
    Report {
        state: ReportState::Failed,
        summary: format!("{} {}", agent.label(), failure),
        question: None,
        reviewed: false,
    }
}

/// What an executor should do with a ticket.
///
/// Computed from the ticket text and what has already been tried, so the
/// decision itself is testable without a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Run the shell's own model loop.
    BuiltIn,
    /// Run this external agent.
    External(Agent),
    /// Nothing can run it; report so the ticket reaches a person.
    GiveUp(String),
}

/// Resolve the plan for a ticket.
///
/// `attempted` lists the agents that already refused, oldest first. When it is
/// empty this is a first dispatch and [`choose`] decides; otherwise the ticket
/// is escalated one rung.
pub fn plan(task: &str, attempted: &[Agent], installed: &[Availability]) -> Plan {
    plan_with(task, attempted, installed, true)
}

/// [`plan`] with the process-worker capability made explicit.
///
/// `self_exec: false` means "this caller cannot start a child process", so the
/// ladder begins at the in-process loop. The executor decides this once, from
/// whether the binary and a work root are both present.
pub fn plan_with(
    task: &str,
    attempted: &[Agent],
    installed: &[Availability],
    self_exec: bool,
) -> Plan {
    plan_consenting(task, attempted, installed, self_exec, Consent::Workspace)
}

/// [`plan_with`] under the policy the caller's config grants.
///
/// This is the shape the executor uses: `consent` is derived once from
/// `supervisor.autonomy`, and both the choice and the escalation filter by it,
/// so a stricter policy cannot be bypassed by a retry.
pub fn plan_consenting(
    task: &str,
    attempted: &[Agent],
    installed: &[Availability],
    self_exec: bool,
    consent: Consent,
) -> Plan {
    plan_consenting_explained(task, attempted, installed, self_exec, consent).0
}

/// [`plan_consenting`] plus the sentence that explains the decision.
///
/// The plan alone answers "who runs this"; a person looking at a ticket that
/// left the shell also needs "why that worker and not the shell itself". The
/// reason is the same sentence [`Choice::reason`] builds — it names the rung,
/// the instruction that put it there, or the substitution that replaced a
/// named agent — so the executor can print it into the ticket's own window
/// instead of leaving the decision unexplained.
///
/// `installed` may be the raw probe result: every filter (readiness, consent)
/// is applied inside, which is what lets the reason distinguish "not
/// installed" from "installed but refused its probe".
pub fn plan_consenting_explained(
    task: &str,
    attempted: &[Agent],
    installed: &[Availability],
    self_exec: bool,
    consent: Consent,
) -> (Plan, String) {
    let planned = |choice: Choice| match choice.agent {
        Agent::Aish => Plan::BuiltIn,
        agent => Plan::External(agent),
    };
    match attempted.last() {
        None => {
            let choice = choose_consenting(task, installed, self_exec, consent);
            let plan = planned(choice.clone());
            (plan, choice.reason)
        }
        Some(&failed) => match escalate_consenting(failed, attempted, installed, consent) {
            // The in-process loop is a rung like any other; naming it here is
            // what makes it reachable after every process has failed.
            Some(choice) => {
                let plan = planned(choice.clone());
                (plan, choice.reason)
            }
            None => {
                let reason = format!(
                    "{} failed and every other worker was already tried",
                    failed.label()
                );
                (Plan::GiveUp(reason.clone()), reason)
            }
        },
    }
}

/// The byte a [`Consent`] is stored as.
fn consent_code(consent: Consent) -> u8 {
    match consent {
        Consent::ReadOnly => 0,
        Consent::Workspace => 1,
        Consent::Exec => 2,
    }
}

/// Decode [`consent_code`]. An unknown byte reads as the stricter level: a
/// corrupt value must not widen what a worker may do.
fn consent_of(code: u8) -> Consent {
    match code {
        1 => Consent::Workspace,
        2 => Consent::Exec,
        _ => Consent::ReadOnly,
    }
}

/// An executor that dispatches to external agents and never does the work.
///
/// The shell wraps this: a ticket the plan sends to aish is run by the shell's
/// own session, which is the only thing that can, and one the plan sends
/// external is run here.
pub struct EscalatingExecutor {
    /// What the probe found, in escalation order.
    installed: Vec<Availability>,
    /// The directory tickets work in.
    work_root: Option<std::path::PathBuf>,
    /// How long an external agent gets.
    budget: Duration,
    /// What an external agent may do without a person.
    ///
    /// Atomic because the executor is shared behind an `Arc` and the policy is
    /// applied once, after construction, by the caller that knows the config.
    consent: std::sync::atomic::AtomicU8,
    /// The structured transcript an external agent writes into while it runs.
    ///
    /// `None` for an executor built by a caller that has no board (a unit
    /// test, the live agent check): the agent still runs and still answers, it
    /// just has nobody watching. Set with [`Self::with_blocks`].
    blocks: Option<aish_core::WorkerBlocks>,
    /// The plain-line ring the HUD reads, written alongside the blocks.
    output: Option<aish_core::WorkerOutput>,
    /// The live session of the last external agent that left one open.
    ///
    /// `run_external_cancellable` answers with a `Report`, which has nowhere to
    /// put a process handle. An ACP agent's session outlives its turn, so it is
    /// parked here for the caller to take with [`Self::take_conversation`] and
    /// register as the ticket's conversation — without that the hub's dialog is
    /// a transcript, because there is nothing left to send a follow-up on.
    conversation: parking_lot::Mutex<Option<std::sync::Arc<crate::acp::SharedSession>>>,
}

impl EscalatingExecutor {
    /// Build from discovery, plus the opt-in proof when it is enabled.
    ///
    /// Discovery alone starts nothing: the shipped probe is path-only, so
    /// drawing a roster never spends the person's model quota. With
    /// `AISH_AGENT_PREFLIGHT=1` each agent found is run once, harmlessly, and a
    /// tool that refuses is recorded as unusable — the difference between a
    /// roster that says "omp" and one that says "omp, and it answered". The
    /// verdict is cached per process, so the spend happens once, not per pass.
    pub fn probe(work_root: Option<std::path::PathBuf>) -> Self {
        Self {
            installed: agents::probe_ready(),
            work_root,
            budget: DEFAULT_BUDGET,
            consent: std::sync::atomic::AtomicU8::new(consent_code(Consent::Workspace)),
            blocks: None,
            output: None,
            conversation: parking_lot::Mutex::new(None),
        }
    }

    /// Build with an explicit probe result, for tests.
    pub fn with_installed(
        installed: Vec<Availability>,
        work_root: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            installed,
            work_root,
            budget: DEFAULT_BUDGET,
            consent: std::sync::atomic::AtomicU8::new(consent_code(Consent::Workspace)),
            blocks: None,
            output: None,
            conversation: parking_lot::Mutex::new(None),
        }
    }

    /// Apply the approval policy to what an external agent may do.
    ///
    /// `supervisor.autonomy` chooses between LOW/MEDIUM auto-approval and
    /// asking; an external process cannot ask, so the same setting decides
    /// whether it may write at all. Without this the flag was decorative for
    /// external workers: they always ran with their default authority.
    pub fn with_consent(self, consent: Consent) -> Self {
        self.set_consent(consent);
        self
    }

    /// Serve the structured transcript into `blocks`.
    ///
    /// The external agent's thinking, tool calls and results are written here
    /// while it runs, so the panel shows the same kind of transcript it shows
    /// for the shell's own worker. A caller without a board simply does not
    /// call this.
    pub fn with_blocks(mut self, blocks: aish_core::WorkerBlocks) -> Self {
        self.blocks = Some(blocks);
        self
    }

    /// Serve the HUD's plain lines into `output`.
    ///
    /// The line ring and the block ring are different projections of the same
    /// events — the HUD reads one, the inspector the other — and both are
    /// written from the same callback so they cannot disagree about what
    /// happened.
    /// Take the live session the last external agent left open, if any.
    ///
    /// Taking empties the slot, so a second call cannot hand the same session
    /// to two tickets: one process, one conversation.
    pub fn take_conversation(&self) -> Option<std::sync::Arc<crate::acp::SharedSession>> {
        self.conversation.lock().take()
    }

    pub fn with_output(mut self, output: aish_core::WorkerOutput) -> Self {
        self.output = Some(output);
        self
    }

    /// The per-run budget, for a test that must not wait ten minutes.
    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    /// [`with_consent`](Self::with_consent) through a shared reference, for the
    /// caller that holds the executor behind an `Arc`.
    pub fn set_consent(&self, consent: Consent) {
        self.consent
            .store(consent_code(consent), std::sync::atomic::Ordering::Relaxed);
    }

    /// The policy this executor applies to external agents.
    pub fn consent(&self) -> Consent {
        consent_of(self.consent.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The agents this machine can dispatch to.
    pub fn installed(&self) -> &[Availability] {
        &self.installed
    }

    /// The agents discovery found and dispatch will accept, in order.
    ///
    /// This is the projection the dispatcher must use: an agent that did not
    /// answer its preflight, or cannot encode the configured consent, is not a
    /// worker — it is a process that would burn a ticket budget to say so.
    pub fn usable(&self) -> Vec<Availability> {
        let consent = self.consent();
        self.installed
            .iter()
            .filter(|one| one.usable() && one.agent.support(consent))
            .cloned()
            .collect()
    }

    /// Which agents are present and usable, for the panel's roster.
    pub fn roster(&self) -> Vec<(Agent, bool)> {
        let consent = self.consent();
        self.installed
            .iter()
            .map(|one| (one.agent, one.usable() && one.agent.support(consent)))
            .collect()
    }

    /// One line naming the backends this machine can dispatch to, in order.
    ///
    /// The panel shows it so "why did aish do this rather than codex" has an
    /// answer on screen: the ladder is a property of the machine, not of the
    /// ticket, and a person looking at a wrong result needs to know which
    /// worker produced it and what else was available.
    ///
    /// Only rungs that could actually take a ticket are named. A tool that is
    /// installed but cannot run headless under this policy is already excluded
    /// by [`Self::usable`], and `aish-exec` is named only when this process
    /// can resolve a binary to spawn: a roster line that promises a rung the
    /// dispatcher would refuse is worse than no line, because the person then
    /// reads a failed ticket as a bug in the task.
    ///
    /// The order is the escalation order, not alphabetical: a sorted list read
    /// as if it were the ladder.
    pub fn backend_chain(&self) -> String {
        let mut names: Vec<&str> = self.usable().iter().map(|one| one.agent.label()).collect();
        if self.work_root.is_some() && Agent::self_executable().is_some() {
            names.push(Agent::AishExec.label());
        }
        names.push(Agent::Aish.label());
        names.join(", ")
    }

    /// Run one external agent for a ticket, stoppable by the supervisor.
    ///
    /// The program is the one the probe already resolved rather than a fresh
    /// `PATH` lookup: `PATH` is process-global, so resolving by name again could
    /// launch a different binary than the roster names — most dangerously, a
    /// real agent where a test meant to run its stub.
    ///
    /// An external agent is a process with no channel back, so a stop can only
    /// reach it by killing it, and only `cancel` can tell it that a stop landed
    /// while the agent was still inside its own budget. Without the token,
    /// stopping a ticket whose worker was `claude -p` left the agent running for
    /// up to [`DEFAULT_BUDGET`] after the board showed an idle session.
    ///
    /// The agent's own event stream is forwarded while it runs: thinking and
    /// prose into the block ring, tool calls and results into both rings (see
    /// [`Self::with_blocks`] and [`Self::with_output`]). The answer is still
    /// what the call returns, so a caller that only wants the report is
    /// unaffected — an executor built without a board runs exactly as it did
    /// before the transcript existed.
    pub fn run_external_cancellable(
        &self,
        agent: Agent,
        ticket_id: &str,
        prompt: &str,
        cancel: Option<&crate::runtime::CancelToken>,
    ) -> Report {
        self.run_external_cancellable_with_turn(agent, ticket_id, prompt, cancel, None, None)
    }

    /// Same as [`run_external_cancellable`], also feeding the external agent's
    /// tool calls into the ticket's session row.
    ///
    /// `workdir` is the ticket's persisted project directory. The runtime
    /// resolves it from the ticket's inputs newest-first, so it is authoritative
    /// even when the accumulated prompt still mentions an older directory;
    /// prompt parsing is only a fallback when no persisted directory exists.
    ///
    /// The row's artifact list is what the result card reports as deliverables;
    /// without this callback an `omp` turn wrote files while its card's
    /// `artifacts` stayed empty.
    pub fn run_external_cancellable_with_turn(
        &self,
        agent: Agent,
        ticket_id: &str,
        prompt: &str,
        cancel: Option<&crate::runtime::CancelToken>,
        turn: Option<&crate::session::TurnToken>,
        workdir: Option<&std::path::Path>,
    ) -> Report {
        let Some(root) = self.work_root.as_ref() else {
            return failure_report(agent, &Failure::Spawn("no work root".to_string()));
        };
        let Some(program) = self.program_for(agent) else {
            return failure_report(agent, &Failure::NotInstalled);
        };
        // An agent that cannot express the policy is refused before it starts,
        // with the reason, rather than being launched with its own defaults.
        if let Some(reason) = agent.unsupported_reason(self.consent()) {
            return failure_report(agent, &Failure::Policy(reason.to_string()));
        }
        let ticket_dir = root.join(crate::sanitize_for_path(ticket_id));
        if let Err(err) = std::fs::create_dir_all(&ticket_dir) {
            return failure_report(agent, &Failure::Spawn(err.to_string()));
        }
        // The ticket workspace is scratch; when the ticket has a persisted
        // project directory, the agent must run there so relative paths and
        // test commands land in the person's repository instead of the scratch
        // tree. The persisted directory is authoritative because a joined
        // prompt can still contain an older directory; parsing the prompt is
        // only the fallback for callers without a persisted directory.
        let dir = workdir
            .filter(|path| path.is_dir())
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                crate::workdir::working_directory_from_text(prompt).filter(|path| path.is_dir())
            })
            .unwrap_or_else(|| ticket_dir.clone());
        // Clear the slot this run will fill. The executor is shared across
        // tickets, so a session left here by an earlier run would otherwise be
        // handed to this ticket by `take_conversation` — a different agent's
        // process answering this ticket's follow-up, and a stop on this ticket
        // killing the wrong process group.
        *self.conversation.lock() = None;
        // The transcript is written as the agent talks, not after it exits.
        // One tap owns the delta batching for this run, so a burst of thinking
        // becomes one block that grows instead of hundreds of one-word ones; the
        // line ring gets the structural lines (tool cards, status) in parallel
        // for the HUD. Both are optional: an executor built without a board
        // runs the agent exactly as before.
        //
        // `on_event` runs on this thread (the poll loop calls it), so the tap
        // behind a `RefCell` needs no lock: nothing else can touch it while a
        // borrow is live.
        // Behind a `Mutex` in an `Arc`, not a `RefCell`: an ACP session's
        // follow-up turns run on the driver thread, and their events must reach
        // this same tap or the dialog would split into two transcripts. `RefCell`
        // would have made that a panic rather than a wait.
        let tap = std::sync::Arc::new(parking_lot::Mutex::new(crate::agent_stream::BlockTap::new(
            self.blocks.clone(),
            ticket_id,
        )));
        let output = self.output.clone();
        let ticket = ticket_id.to_string();
        let tracked = turn.cloned();
        let on_event = |event: crate::agent_stream::AgentEvent| {
            if let Some(turn) = tracked.as_ref() {
                record_external_tool_event(turn, &event);
            }
            if let Some(line) = event.plain_line() {
                if let Some(output) = output.as_ref() {
                    crate::agent_stream::record_output_line(output, &ticket, &line);
                }
            }
            tap.lock().push(&event);
        };
        // In text mode every line is progress or an answer, so all of them are
        // kept; a line the parser turned into an event has already become a
        // transcript entry and must not also be duplicated as a raw one.
        let keep_line: std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync> =
            std::sync::Arc::new(|line: &str| !line.trim().is_empty());
        // An agent with a live-session mode runs as one: the child stays up and
        // its stdin is the protocol, so the same worker can be asked another
        // question instead of being respawned with no memory of the first. The
        // one-shot form stays for every agent that has no such mode.
        // A session is tried first; a binary that cannot be driven as one falls
        // back to the one-shot form, so a wrapper script or an older build still
        // works. The fallback runs through the same tap, so its transcript
        // reaches the panel the same way.
        let mut acp_answer = None;
        if agents::acp_capable(agent) {
            match agents::invoke_acp(
                &program,
                agent,
                prompt,
                &dir,
                self.budget,
                self.consent(),
                cancel,
                &on_event,
            ) {
                Ok(agents::AcpOutcome::Answered { text, session }) => {
                    // Parked, not dropped: this is the handle a follow-up
                    // message is sent on. The driver is what turns a queued
                    // message into a turn — `AcpSession::prompt` blocks, so
                    // nothing else can run one while the first turn's thread
                    // is still inside it, and that thread is gone by the time a
                    // person types.
                    // A follow-up's own words go through the same tap, so the
                    // dialog shows what the person asked before the answer. The
                    // sink is `Send + Sync` because `WorkerControl::prompt` is
                    // called from whichever thread delivered the message.
                    let echo_tap = tap.clone();
                    let echo_output = output.clone();
                    let echo_ticket = ticket.clone();
                    let echo_turn = tracked.clone();
                    session.set_echo(Box::new(move |event: crate::agent_stream::AgentEvent| {
                        if let Some(turn) = echo_turn.as_ref() {
                            record_external_tool_event(turn, &event);
                        }
                        if let Some(line) = event.plain_line() {
                            if let Some(output) = echo_output.as_ref() {
                                crate::agent_stream::record_output_line(
                                    output,
                                    &echo_ticket,
                                    &line,
                                );
                            }
                        }
                        echo_tap.lock().push(&event);
                    }));
                    let sink = tap.clone();
                    let line_sink = output.clone();
                    let line_ticket = ticket.clone();
                    let driver = std::sync::Arc::clone(&session);
                    let driver_turn = tracked.clone();
                    let budget = self.budget;
                    std::thread::spawn(move || {
                        crate::acp::drive(
                            driver,
                            budget,
                            // An ACP agent is resident by design: a person
                            // reading a long answer is not an idle session.
                            crate::acp::IDLE_WAIT,
                            move |event: crate::agent_stream::AgentEvent| {
                                // The first turn's events ran through the
                                // initial tap above; this driver only runs
                                // queued follow-up turns, so recording here
                                // fills the session row without duplicating
                                // the first turn's tools.
                                if let Some(turn) = driver_turn.as_ref() {
                                    record_external_tool_event(turn, &event);
                                }
                                if let Some(line) = event.plain_line() {
                                    if let Some(output) = line_sink.as_ref() {
                                        crate::agent_stream::record_output_line(
                                            output,
                                            &line_ticket,
                                            &line,
                                        );
                                    }
                                }
                                sink.lock().push(&event);
                            },
                            // The turn's end is settled by the ticket's own
                            // delivery path, not here: a follow-up is a new
                            // turn on a ticket that is already conversing, and
                            // reporting it from this thread would race the
                            // runtime's slot.
                            |_end| {},
                        );
                    });
                    *self.conversation.lock() = Some(session);
                    acp_answer = Some(text)
                }
                // No session to be had: run the one-shot form below.
                Ok(agents::AcpOutcome::Unsupported) => {}
                Err(failure) => {
                    tap.lock().finish();
                    return failure_report(agent, &failure);
                }
            }
        }
        let outcome = match acp_answer {
            Some(answer) => Ok(answer),
            None => agents::invoke_streaming(
                &program,
                agent,
                prompt,
                &dir,
                self.budget,
                self.consent(),
                &agents::StreamSink {
                    cancel,
                    keep_line,
                    on_event: &on_event,
                    log_dir: Some(ticket_dir.as_path()),
                },
            ),
        };
        tap.lock().finish();
        match outcome {
            Ok(answer) => report_for(&answer),
            Err(failure) => failure_report(agent, &failure),
        }
    }

    /// The binary that runs `agent`.
    ///
    /// The probe result is used for the agents it probed: resolving by name
    /// again could launch a different binary than the roster names — most
    /// dangerously, a real agent where a test meant to run its stub. `aish-exec`
    /// is not in the probe because it is never missing, so it resolves to this
    /// process's own binary. That lookup is what makes the last rung real: it
    /// used to come back `NotInstalled` every time, so a machine with no coding
    /// agent had no worker at all.
    fn program_for(&self, agent: Agent) -> Option<std::path::PathBuf> {
        match agent {
            // aish's own loop is the caller's job, not a subprocess.
            Agent::Aish => None,
            Agent::AishExec => Agent::self_executable(),
            other => self
                .installed
                .iter()
                .find(|one| one.agent == other)
                .and_then(|one| one.path.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn installed(agents: &[Agent]) -> Vec<Availability> {
        Agent::EXTERNAL
            .iter()
            .map(|&agent| Availability {
                agent,
                path: agents
                    .contains(&agent)
                    .then(|| PathBuf::from(format!("/usr/bin/{agent:?}"))),
                // A test's roster means "discovery found these and each one
                // answered", which is what a dispatcher may act on.
                readiness: crate::agents::Readiness::Verified,
            })
            .collect()
    }

    #[test]
    fn an_ordinary_ticket_runs_in_its_own_process_by_default() {
        // The default is isolation, not a thread: a ticket runs as `aish --exec`
        // in its own process even when a coding agent happens to be installed.
        // Choosing `claude` for the user because it exists is a decision nobody
        // asked for.
        let choice = choose(
            "fix the failing assertion in parser_test",
            &installed(&[Agent::Claude, Agent::Codex]),
        );
        assert_eq!(choice.agent, Agent::AishExec);
        assert!(choice.reason.contains("own"), "{}", choice.reason);
    }

    #[test]
    fn a_hard_ticket_goes_to_the_first_installed_agent() {
        let choice = choose(
            "migrate the parser to the new tokenizer across the codebase",
            &installed(&[Agent::Codex, Agent::Omp]),
        );
        assert_eq!(
            choice.agent,
            Agent::Codex,
            "escalation order, not alphabetical"
        );
        assert!(choice.reason.contains("hard task"), "{}", choice.reason);
    }

    #[test]
    fn a_hard_ticket_with_nothing_installed_still_runs_in_a_process() {
        let choice = choose(
            "refactor the whole module into separate files",
            &installed(&[]),
        );
        assert_eq!(choice.agent, Agent::AishExec);
        assert!(choice.reason.contains("--exec"), "{}", choice.reason);
    }

    #[test]
    fn a_machine_that_cannot_start_a_child_falls_back_to_the_built_in_loop() {
        // No binary and no work root: the only worker left is this process.
        let choice = choose_with("fix the typo", &installed(&[Agent::Claude]), false);
        assert_eq!(choice.agent, Agent::Aish);
    }

    #[test]
    fn a_three_word_ticket_is_never_hard() {
        // "rewrite" alone must not escalate: length is part of the signal.
        assert!(!is_hard("rewrite the parser"));
        assert!(is_hard("rewrite the parser so it handles nested generics"));
    }

    #[test]
    fn a_marker_inside_another_word_is_not_a_hard_ticket() {
        // The substring bug: "port " matched inside "support " and "import ",
        // so an ordinary ticket was escalated to a coding agent for a word it
        // only contained. "port" as a word is still a marker.
        assert!(!is_hard("support the legacy flag in the parser"));
        assert!(!is_hard("import the parser module from the crate"));
        assert!(is_hard("port the parser to the new tokenizer"));
        assert!(is_hard("please port the loader across the whole module"));
    }

    #[test]
    fn a_failed_coding_agent_reaches_aish_exec_before_the_built_in_loop() {
        // A hard ticket starts on a coding agent, so the child process was
        // never tried; the documented ladder puts `aish --exec` before the
        // in-process loop, and escalation must follow it rather than jumping
        // straight to a worker that shares the supervisor's fate.
        let found = installed(&[Agent::Omp]);
        let next = escalate(Agent::Omp, &[Agent::Omp], &found).expect("a rung");
        assert_eq!(next.agent, Agent::AishExec);
        assert!(next.reason.contains("aish-exec"), "{}", next.reason);
        // Once that failed too, the in-process loop is the last rung.
        let next =
            escalate(Agent::AishExec, &[Agent::Omp, Agent::AishExec], &found).expect("a rung");
        assert_eq!(next.agent, Agent::Aish);
    }

    #[test]
    fn escalation_moves_one_rung_and_remembers_who_failed() {
        let found = installed(&[Agent::Claude, Agent::Omp]);
        // The child process goes first, so its failure hands over to the first
        // installed coding agent.
        let next = escalate(Agent::AishExec, &[Agent::AishExec], &found).unwrap();
        assert_eq!(next.agent, Agent::Claude);
        // Claude already refused, so the next attempt skips it.
        let next = escalate(Agent::Claude, &[Agent::AishExec, Agent::Claude], &found).unwrap();
        assert_eq!(next.agent, Agent::Omp);
        // After every process, the in-process loop is the last rung: it shares
        // the supervisor's fate, so it is never the first choice.
        let next = escalate(
            Agent::Omp,
            &[Agent::AishExec, Agent::Claude, Agent::Omp],
            &found,
        )
        .unwrap();
        assert_eq!(next.agent, Agent::Aish);
        // Once that has run too, there is genuinely nothing left to try.
        assert!(escalate(
            Agent::Aish,
            &[Agent::AishExec, Agent::Claude, Agent::Omp, Agent::Aish],
            &found
        )
        .is_none());
    }

    #[test]
    fn a_first_dispatch_on_a_hard_ticket_plans_the_external_agent() {
        let found = installed(&[Agent::Omp]);
        assert_eq!(
            plan("migrate every call site to the new API", &[], &found),
            Plan::External(Agent::Omp)
        );
        assert_eq!(
            plan("fix the typo", &[], &found),
            Plan::External(Agent::AishExec)
        );
    }

    #[test]
    fn an_exhausted_ladder_reaches_the_in_process_loop_before_giving_up() {
        // The built-in loop is a rung, and `plan` must name it: a plan that
        // forgot it would report "nothing to try" on a machine that could still
        // run the ticket in-process.
        let found = installed(&[]);
        assert_eq!(plan("fix it", &[Agent::AishExec], &found), Plan::BuiltIn);
        match plan("fix it", &[Agent::AishExec, Agent::Aish], &found) {
            Plan::GiveUp(reason) => assert!(reason.contains("aish"), "{reason}"),
            other => panic!("expected GiveUp, got {other:?}"),
        }
    }

    #[test]
    fn any_failure_is_worth_trying_another_agent() {
        // None of these say anything about whether the task is doable.
        assert!(should_escalate(&Failure::NotInstalled));
        assert!(should_escalate(&Failure::Timeout(Duration::from_secs(5))));
        assert!(should_escalate(&Failure::Empty));
        assert!(should_escalate(&Failure::Spawn("boom".into())));
        assert!(should_escalate(&Failure::Exited {
            code: Some(1),
            stderr: "not logged in".into()
        }));
        // A stop is the person's answer: escalating would run work nobody
        // asked for any more.
        assert!(!should_escalate(&Failure::Cancelled));
    }

    #[test]
    fn an_external_agent_runs_in_the_ticket_directory_and_names_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let stub = agents_dir.join("omp");
        std::fs::write(&stub, "#!/bin/sh\npwd\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let executor = EscalatingExecutor::with_installed(
            vec![Availability {
                agent: Agent::Omp,
                path: Some(stub),
                readiness: crate::agents::Readiness::Verified,
            }],
            Some(work.clone()),
        );
        // The executor runs the binary the probe resolved (`stub`), so the
        // ticket's work lands there without touching the process `PATH`.
        let report = executor.run_external_cancellable(Agent::Omp, "tk-1", "do it", None);

        assert_eq!(report.state, ReportState::Ready);
        assert!(
            report
                .summary
                .contains(&work.join("tk-1").display().to_string()),
            "{}",
            report.summary
        );
    }

    #[test]
    fn an_external_agent_runs_in_the_working_directory_named_by_the_task() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let stub = agents_dir.join("omp");
        std::fs::write(&stub, "#!/bin/sh\npwd\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let work = tmp.path().join("work");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let executor = EscalatingExecutor::with_installed(
            vec![Availability {
                agent: Agent::Omp,
                path: Some(stub),
                readiness: crate::agents::Readiness::Verified,
            }],
            Some(work.clone()),
        );
        let prompt = format!("调用 omp\n工作目录：{}\n修复测试", project.display());
        let report = executor.run_external_cancellable(Agent::Omp, "tk-1", &prompt, None);
        assert_eq!(report.state, ReportState::Ready);
        assert!(
            report.summary.contains(&project.display().to_string()),
            "the named project directory must be the child cwd: {}",
            report.summary
        );
        assert!(
            !report
                .summary
                .contains(&work.join("tk-1").display().to_string()),
            "the scratch directory must not be the child cwd: {}",
            report.summary
        );
    }

    #[test]
    fn an_external_followup_uses_the_persisted_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let stub = agents_dir.join("omp");
        std::fs::write(&stub, "#!/bin/sh\npwd\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let work = tmp.path().join("work");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let executor = EscalatingExecutor::with_installed(
            vec![Availability {
                agent: Agent::Omp,
                path: Some(stub),
                readiness: crate::agents::Readiness::Verified,
            }],
            Some(work.clone()),
        );
        let report = executor.run_external_cancellable_with_turn(
            Agent::Omp,
            "tk-1",
            "调用 omp\n运行测试",
            None,
            None,
            Some(&project),
        );
        assert_eq!(report.state, ReportState::Ready);
        assert!(
            report.summary.contains(&project.display().to_string()),
            "the persisted project directory must be the child cwd: {}",
            report.summary
        );
        assert!(
            !report
                .summary
                .contains(&work.join("tk-1").display().to_string()),
            "the scratch directory must not win over the persisted project: {}",
            report.summary
        );
    }

    #[test]
    fn a_persisted_workdir_wins_over_a_directory_in_the_accumulated_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let stub = agents_dir.join("omp");
        std::fs::write(&stub, "#!/bin/sh\npwd\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let work = tmp.path().join("work");
        let old_project = tmp.path().join("old-project");
        let new_project = tmp.path().join("new-project");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&old_project).unwrap();
        std::fs::create_dir_all(&new_project).unwrap();
        let executor = EscalatingExecutor::with_installed(
            vec![Availability {
                agent: Agent::Omp,
                path: Some(stub),
                readiness: crate::agents::Readiness::Verified,
            }],
            Some(work.clone()),
        );
        // The joined prompt still names the old directory from an earlier
        // message, while the ticket's newest input resolved to new_project.
        let prompt = format!(
            "调用 omp\n工作目录：{}\n修完后再看：{}",
            old_project.display(),
            new_project.display()
        );
        let report = executor.run_external_cancellable_with_turn(
            Agent::Omp,
            "tk-1",
            &prompt,
            None,
            None,
            Some(&new_project),
        );
        assert_eq!(report.state, ReportState::Ready);
        assert!(
            report.summary.contains(&new_project.display().to_string()),
            "the authoritative workdir must win: {}",
            report.summary
        );
        assert!(
            !report.summary.contains(&old_project.display().to_string()),
            "the older prompt directory must not win: {}",
            report.summary
        );
    }

    #[test]
    fn failed_external_write_event_does_not_become_a_receipt() {
        let table = crate::session::new_table();
        let generations = crate::session::new_generations();
        let turn = crate::session::turn(&generations, &table, "tk-1");
        record_external_tool_event(
            &turn,
            &crate::agent_stream::AgentEvent::ToolStart {
                name: "write".to_string(),
                target: "report.md".to_string(),
                source: "report.md".to_string(),
                intent: String::new(),
                fingerprint: String::new(),
            },
        );
        let row = turn.row().expect("row");
        assert!(row.write_receipts.is_empty(), "start is not a receipt");
        record_external_tool_event(
            &turn,
            &crate::agent_stream::AgentEvent::ToolEnd {
                name: "write".to_string(),
                ok: false,
                preview: String::new(),
            },
        );
        let row = turn.row().expect("row");
        assert!(
            row.write_receipts.is_empty(),
            "a failed write must not be a receipt: {:?}",
            row.write_receipts
        );
    }

    #[test]
    fn external_tool_events_reach_the_result_card_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let stub = agents_dir.join("omp");
        std::fs::write(
            &stub,
            r#"#!/bin/sh
printf '%s\n' '{"type":"tool_execution_start","toolName":"write","args":{"path":"inventory.py"},"intent":"write inventory"}'
printf '%s\n' '{"type":"tool_execution_end","toolName":"write","isError":false,"result":{"content":"ok"}}'
printf '%s\n' '{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"result: fixed inventory.py\nfiles: inventory.py"}]}}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let work = tmp.path().join("work");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let executor = EscalatingExecutor::with_installed(
            vec![Availability {
                agent: Agent::Omp,
                path: Some(stub),
                readiness: crate::agents::Readiness::Verified,
            }],
            Some(work),
        );
        let table = crate::session::new_table();
        let generations = crate::session::new_generations();
        let turn = crate::session::turn(&generations, &table, "tk-1");
        let prompt = format!(
            "调用 omp\n工作目录：{}\n修复 inventory.py",
            project.display()
        );
        let report = executor.run_external_cancellable_with_turn(
            Agent::Omp,
            "tk-1",
            &prompt,
            None,
            Some(&turn),
            None,
        );
        assert_eq!(report.state, ReportState::Ready);
        let row = turn.row().expect("tracked session row");
        assert!(
            row.artifacts.contains(&"inventory.py".to_string()),
            "external write tool must record an artifact: {:?}",
            row.artifacts
        );
        assert!(
            row.write_receipts.contains(&"inventory.py".to_string()),
            "a successful external write must produce a receipt: {:?}",
            row.write_receipts
        );
        let card = crate::card::card_for_turn(Some(&row), &report.summary, None);
        assert!(
            card.artifacts.contains(&"inventory.py".to_string()),
            "the result card must show the artifact: {:?}",
            card.artifacts
        );
    }

    #[test]
    fn aish_exec_resolves_to_this_binary_even_though_it_is_never_probed() {
        // The regression: the last rung looked itself up in the probe results,
        // where it never appears, so every exhausted ladder ended in
        // "aish-exec not installed" and a fresh machine had no worker.
        let executor = EscalatingExecutor::with_installed(installed(&[]), None);
        let program = executor.program_for(Agent::AishExec).expect("self");
        assert!(program.is_absolute(), "{program:?}");
        assert!(program.exists(), "{program:?}");
        // The built-in loop is never a subprocess.
        assert!(executor.program_for(Agent::Aish).is_none());
        // An unprobed external agent has no program.
        assert!(executor.program_for(Agent::Claude).is_none());
    }

    #[test]
    fn a_missing_agent_becomes_a_failed_report_not_a_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let executor =
            EscalatingExecutor::with_installed(installed(&[]), Some(tmp.path().to_path_buf()));
        // No agent in the roster resolved a path, so this is `NotInstalled`
        // without consulting `PATH` at all.
        let report = executor.run_external_cancellable(Agent::Claude, "tk-2", "do it", None);
        assert_eq!(report.state, ReportState::Failed);
        assert!(report.summary.contains("claude"), "{}", report.summary);
    }

    #[test]
    fn the_roster_says_which_agents_are_present() {
        let executor = EscalatingExecutor::with_installed(installed(&[Agent::Omp]), None);
        let roster = executor.roster();
        assert_eq!(roster.len(), Agent::EXTERNAL.len());
        assert_eq!(roster.iter().filter(|(_, present)| *present).count(), 1);
    }

    #[test]
    fn an_agent_that_never_answered_is_skipped_by_dispatch() {
        // Discovery says the file exists; the preflight is what says it can be
        // dispatched. Choosing an agent whose first run refused spends the
        // ticket's budget to rediscover a login the person must fix by hand.
        let mut found = installed(&[Agent::Omp]);
        for one in &mut found {
            if one.agent == Agent::Omp {
                one.readiness = crate::agents::Readiness::Refused("not logged in".to_string());
            }
        }
        let choice = choose_consenting(
            "migrate the parser across the codebase",
            &found,
            true,
            Consent::Workspace,
        );
        assert_eq!(choice.agent, Agent::AishExec);
        // The same machine with the agent proven does use it, so the filter is
        // the readiness and not something else.
        let proven = installed(&[Agent::Omp]);
        assert_eq!(
            choose_consenting(
                "migrate the parser across the codebase",
                &proven,
                true,
                Consent::Workspace
            )
            .agent,
            Agent::Omp
        );
    }

    #[test]
    fn a_policy_the_agent_cannot_express_removes_it_from_the_ladder() {
        // pi has no read-only switch and no session mode, so under any consent
        // it is skipped rather than launched with its own default authority.
        let found = installed(&[Agent::Pi]);
        assert_eq!(
            choose_consenting(
                "migrate the parser across the codebase",
                &found,
                true,
                Consent::Workspace
            )
            .agent,
            Agent::AishExec
        );
        assert_eq!(
            choose_consenting(
                "migrate the parser across the codebase",
                &found,
                true,
                Consent::ReadOnly
            )
            .agent,
            Agent::AishExec
        );
        // And the refusal is escalated past instead of repeated: opencode made
        // unusable by the policy is not retried, the child process is next.
        let next = escalate_consenting(
            Agent::Opencode,
            &[Agent::Opencode],
            &found,
            Consent::Workspace,
        )
        .unwrap();
        assert_eq!(next.agent, Agent::AishExec);
    }

    #[test]
    fn the_consent_is_the_autonomy_setting_and_the_exec_opt_in() {
        use crate::decision::AutonomyMode;
        // `auto` lets an unsupervised worker act; `worker_exec` decides whether
        // that includes commands. Off keeps the old write-only level; ask/off
        // never grant commands because nobody agreed to them.
        assert_eq!(
            Consent::from_autonomy(AutonomyMode::Auto, true),
            Consent::Exec
        );
        assert_eq!(
            Consent::from_autonomy(AutonomyMode::Auto, false),
            Consent::Workspace
        );
        assert_eq!(
            Consent::from_autonomy(AutonomyMode::Ask, true),
            Consent::ReadOnly
        );
        assert_eq!(
            Consent::from_autonomy(AutonomyMode::Ask, false),
            Consent::ReadOnly
        );
        assert_eq!(
            Consent::from_autonomy(AutonomyMode::Off, true),
            Consent::ReadOnly
        );
        assert_eq!(
            Consent::from_autonomy(AutonomyMode::Off, false),
            Consent::ReadOnly
        );
    }

    #[test]
    fn a_refused_worker_is_not_run_and_says_why() {
        // A policy refusal must not be a silent success: the ticket learns the
        // agent was skipped and with which reason, and the ladder moves on.
        let tmp = tempfile::tempdir().unwrap();
        // pi is the agent that still has no way to express a policy: `pi -p`
        // has no permission flag and there is no `pi acp`.
        let stub = tmp.path().join("pi");
        std::fs::write(&stub, "#!/bin/sh\necho should-not-run\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let executor = EscalatingExecutor::with_installed(
            vec![Availability {
                agent: Agent::Pi,
                path: Some(stub),
                readiness: crate::agents::Readiness::Verified,
            }],
            Some(tmp.path().join("work")),
        );
        let report = executor.run_external_cancellable(Agent::Pi, "tk-3", "do it", None);
        assert_eq!(report.state, ReportState::Failed);
        assert!(
            report.summary.contains("policy"),
            "the refusal names the reason: {}",
            report.summary
        );
        assert!(should_escalate(&Failure::Policy("no mode".to_string())));
    }

    #[test]
    fn an_explicitly_named_agent_runs_the_ticket() {
        // The user said "use omp": the planner must not answer it itself. This
        // is the difference between describing a delegation and performing it.
        let found = installed(&[Agent::Omp]);
        assert_eq!(
            requested_agent("use omp to update the README"),
            Some(Agent::Omp)
        );
        assert_eq!(
            requested_agent("please delegate to claude for the parser work"),
            Some(Agent::Claude)
        );
        // Even an ordinary ticket, which would otherwise run in `aish --exec`,
        // goes to the agent that was named.
        let choice = choose_consenting(
            "use omp to update the README",
            &found,
            true,
            Consent::Workspace,
        );
        assert_eq!(choice.agent, Agent::Omp);
        assert!(choice.reason.contains("names omp"), "{}", choice.reason);
        // A Chinese instruction has no word breaks: the cue is a prefix.
        assert_eq!(requested_agent("用omp修一下这个测试"), Some(Agent::Omp));
        // "调用 omp" is the natural Chinese form; the dispatcher must route it
        // instead of letting the built-in worker reinterpret omp as a library
        // or run the work itself.
        assert_eq!(
            requested_agent(
                "调用 omp，工作目录 /home/xzx/nfs/xzx/github/aish。步骤：(1) 检查 issue"
            ),
            Some(Agent::Omp)
        );
        assert_eq!(
            delegation_clause("调用 omp，工作目录 /tmp/repo"),
            Some((Agent::Omp, "调用 omp"))
        );
        // The English imperative "call omp" must work symmetrically.
        assert_eq!(
            requested_agent("call omp to update the README"),
            Some(Agent::Omp)
        );
    }

    #[test]
    fn a_mere_mention_of_an_agent_is_not_a_delegation() {
        // A ticket that *talks about* a tool must not be handed to it: that is
        // an unrequested agent spending the person's quota.
        for task in [
            "the omp config lives in ~/.omp and needs a review",
            "install omp with brew on the new laptop",
            "run omp --version and paste the output",
            "claude is mentioned in the deployment doc",
        ] {
            assert_eq!(requested_agent(task), None, "{task:?}");
        }
        // …so such a ticket keeps the default rung.
        let choice = choose_consenting(
            "the omp config lives in ~/.omp and needs a review",
            &installed(&[Agent::Omp]),
            true,
            Consent::Workspace,
        );
        assert_eq!(choice.agent, Agent::AishExec);
    }

    #[test]
    fn a_named_agent_that_cannot_run_explains_the_substitution() {
        // The ticket still runs, but the reason records that the request could
        // not be honoured — silence here looks like the agent did the work.
        let choice = choose_consenting(
            "use opencode to fix the failing test",
            &installed(&[Agent::Opencode]),
            true,
            Consent::Workspace,
        );
        assert_eq!(choice.agent, Agent::AishExec);
        assert!(choice.reason.contains("opencode"), "{}", choice.reason);
        assert!(choice.reason.contains("cannot run"), "{}", choice.reason);

        let missing = choose_consenting(
            "use omp to fix the failing test",
            &installed(&[]),
            true,
            Consent::Workspace,
        );
        assert_eq!(missing.agent, Agent::AishExec);
        assert!(
            missing.reason.contains("not installed"),
            "{}",
            missing.reason
        );
    }

    #[test]
    fn the_first_named_agent_wins_over_the_escalation_order() {
        // The ladder orders agents nobody asked for; it must not reorder a
        // person's own sentence. Iterating `Agent::EXTERNAL` (claude before omp)
        // sent "use omp …, then use claude" to claude, and the dispatch line then
        // claimed the task had named claude — true only if you ignore the first
        // half of the ticket.
        assert_eq!(
            requested_agent("use omp to write the parser, then use claude to review it"),
            Some(Agent::Omp)
        );
        assert_eq!(
            requested_agent("use claude to review it, then use omp to write the parser"),
            Some(Agent::Claude)
        );
        // The same rule for the Chinese cue form, where there are no tokens.
        assert_eq!(
            requested_agent("用pi修解析器，然后用omp跑测试"),
            Some(Agent::Pi)
        );
        assert_eq!(
            requested_agent("用omp跑测试，然后用pi修解析器"),
            Some(Agent::Omp)
        );
        // A mention earlier in the sentence is still a mention, not an order:
        // the delegated name is the one that counts, wherever it is.
        assert_eq!(
            requested_agent("the omp config is stale; use claude to rewrite it"),
            Some(Agent::Claude)
        );
    }

    #[test]
    fn a_named_agent_that_failed_its_probe_is_not_reported_as_missing() {
        // Two different things to fix, two different sentences: an agent that
        // is not there needs an install, one that answered badly needs a login.
        // The executor passes the raw probe list for exactly this reason — a
        // pre-filtered one made every refusal read as "not installed".
        let mut found = installed(&[Agent::Omp]);
        for one in &mut found {
            if one.agent == Agent::Omp {
                one.readiness = crate::agents::Readiness::Refused("not logged in".to_string());
            }
        }
        assert!(found
            .iter()
            .find(|one| one.agent == Agent::Omp)
            .is_some_and(Availability::available));

        let choice = choose_consenting(
            "use omp to fix the failing test",
            &found,
            true,
            Consent::Workspace,
        );
        assert_eq!(choice.agent, Agent::AishExec);
        assert!(choice.reason.contains("cannot run"), "{}", choice.reason);
        assert!(choice.reason.contains("probe"), "{}", choice.reason);
        assert!(
            !choice.reason.contains("not installed"),
            "a refusal is not a missing install: {}",
            choice.reason
        );
    }

    #[test]
    fn a_hard_ticket_that_names_an_unavailable_agent_still_explains_it() {
        // Observed on the shipped binary: `use opencode to refactor the entire
        // module across the codebase` dispatched to `aish --exec` with the
        // reason "hard task: no usable coding agent" — the named agent, and
        // with it every remedy, was gone from the line a person reads. "Hard"
        // changes which rung is picked, never whether a substitution is
        // explained.
        let missing = choose_consenting(
            "use opencode to refactor the entire module across the codebase",
            &installed(&[]),
            true,
            Consent::Workspace,
        );
        assert_eq!(missing.agent, Agent::AishExec);
        assert!(missing.reason.contains("opencode"), "{}", missing.reason);
        assert!(
            missing.reason.contains("not installed"),
            "{}",
            missing.reason
        );
        assert!(missing.reason.contains("hard task"), "{}", missing.reason);

        // Installed but unable to honour the policy: the remedy is different,
        // and so is the sentence.
        let unsupported = choose_consenting(
            "use opencode to refactor the entire module across the codebase",
            &installed(&[Agent::Opencode]),
            true,
            Consent::Workspace,
        );
        // opencode is dispatchable as a session, so naming it now gets it
        // rather than falling through to the last rung.
        assert_eq!(unsupported.agent, Agent::Opencode);
        assert!(
            !unsupported.reason.contains("not installed"),
            "{}",
            unsupported.reason
        );

        // A hard ticket that names nobody keeps the old, short sentence: there
        // is no substitution to report.
        let unnamed = choose_consenting(
            "refactor the entire module across the codebase",
            &installed(&[]),
            true,
            Consent::Workspace,
        );
        assert!(!unnamed.reason.contains("was named"), "{}", unnamed.reason);
    }

    #[test]
    fn the_backend_chain_is_the_escalation_order() {
        // Alphabetical sorting made the header read like a set rather than a
        // ladder, which is exactly the question it is there to answer.
        let executor = EscalatingExecutor::with_installed(
            installed(&[Agent::Omp, Agent::Claude]),
            Some(std::path::PathBuf::from("/work")),
        );
        let chain = executor.backend_chain();
        let claude = chain.find("claude").expect("claude listed");
        let omp = chain.find("omp").expect("omp listed");
        assert!(claude < omp, "{chain}");
        assert!(chain.contains("aish-exec"), "{chain}");
        // It is built from what dispatch would accept.
        assert!(executor.usable().iter().any(|one| one.agent == Agent::Omp));
    }

    #[test]
    fn the_backend_chain_never_names_a_rung_that_cannot_run() {
        // A header that promises `aish-exec` on a machine with no spawnable
        // binary ("no work root") makes a failed ticket read as a bug in the
        // task. The chain is what dispatch would accept, so a missing rung is
        // missing from it.
        let no_root = EscalatingExecutor::with_installed(installed(&[]), None);
        assert_eq!(no_root.backend_chain(), "aish");
        // A tool the policy cannot drive is not a rung either, even though the
        // probe found it: it stays on the roster, off the chain.
        let executor = EscalatingExecutor::with_installed(installed(&[Agent::Opencode]), None);
        assert_eq!(executor.backend_chain(), "aish");
        executor.set_consent(Consent::ReadOnly);
        assert_eq!(executor.backend_chain(), "aish");
        // With a work root, the in-process loop is still last: it shares the
        // supervisor's fate, so it is never offered before the child process.
        let with_root = EscalatingExecutor::with_installed(installed(&[]), Some("/work".into()));
        let chain = with_root.backend_chain();
        assert_eq!(chain, "aish-exec, aish");
    }

    #[test]
    fn a_plan_states_the_reason_for_the_worker_it_picked() {
        // The board shows a worker name; the reason is what answers "why that
        // one". It must come from the same decision, never be re-derived, and
        // it must exist for every outcome — including a give-up.
        let found = installed(&[Agent::Omp]);

        let (plan, why) = plan_consenting_explained(
            "migrate the parser across the codebase",
            &[],
            &found,
            true,
            Consent::Workspace,
        );
        assert_eq!(plan, Plan::External(Agent::Omp));
        assert!(why.contains("hard task"), "{why}");
        assert!(why.contains("omp"), "{why}");

        let (plan, why) = plan_consenting_explained(
            "use omp to update the README",
            &[],
            &found,
            true,
            Consent::Workspace,
        );
        assert_eq!(plan, Plan::External(Agent::Omp));
        assert!(why.contains("names omp"), "{why}");

        let (plan, why) =
            plan_consenting_explained("fix the typo", &[], &found, true, Consent::Workspace);
        assert_eq!(plan, Plan::External(Agent::AishExec));
        assert!(why.contains("own"), "{why}");

        // Escalation explains itself the same way, and names the rung that
        // failed rather than only the one that replaced it.
        let (plan, why) = plan_consenting_explained(
            "fix the typo",
            &[Agent::AishExec],
            &found,
            true,
            Consent::Workspace,
        );
        assert_eq!(plan, Plan::External(Agent::Omp));
        assert!(why.contains("aish-exec failed"), "{why}");
        assert!(why.contains("omp"), "{why}");

        // An exhausted ladder is a give-up with a reason, not a silent plan.
        let (plan, why) = plan_consenting_explained(
            "fix the typo",
            &[Agent::AishExec, Agent::Omp, Agent::Aish],
            &found,
            true,
            Consent::Workspace,
        );
        assert!(matches!(plan, Plan::GiveUp(_)));
        assert!(why.contains("already tried"), "{why}");
    }

    #[test]
    fn the_plan_reason_is_the_same_sentence_the_choice_gives() {
        // Two spellings of the same decision would drift: the executor prints
        // the plan's reason, the panel prints the choice's. They are one
        // sentence produced once.
        for task in [
            "fix the typo",
            "use omp to update the README",
            "migrate the parser across the codebase",
            "the omp config lives in ~/.omp and needs a review",
        ] {
            let found = installed(&[Agent::Omp, Agent::Claude]);
            let choice = choose_consenting(task, &found, true, Consent::Workspace);
            let (_, why) = plan_consenting_explained(task, &[], &found, true, Consent::Workspace);
            assert_eq!(why, choice.reason, "{task:?}");
        }
    }

    #[test]
    fn a_delegation_clause_quotes_the_cue_and_the_name() {
        // The clause is what a planner's step loses when it restates the goal
        // as a bare task, so it must be quotable verbatim: cue word through the
        // name, no leading "please", no trailing sentence.
        assert_eq!(
            delegation_clause("use omp to update the README"),
            Some((Agent::Omp, "use omp"))
        );
        // Fillers sit inside the clause: the instruction is "delegate to
        // claude", and a dispatcher reading a bare "to claude" would not.
        assert_eq!(
            delegation_clause("please delegate to claude for the parser work"),
            Some((Agent::Claude, "delegate to claude"))
        );
        // Chinese has no word breaks, so the cue and the name are adjacent.
        assert_eq!(
            delegation_clause("用omp修一下这个测试"),
            Some((Agent::Omp, "用omp"))
        );
        // A mention is not an instruction, so there is nothing to quote.
        assert_eq!(
            delegation_clause("the omp config lives in ~/.omp and needs a review"),
            None
        );
        assert_eq!(delegation_clause("fix the typo"), None);
        // A lowercasing that changes the byte length makes the scan's offsets
        // meaningless on the original: no clause rather than a cut character.
        assert_eq!(delegation_clause("İstanbul: use omp to fix it"), None);
    }

    #[test]
    fn the_delegation_clause_is_the_first_named_agent() {
        // Agreement with `requested_agent` is the requirement: injecting a
        // clause for an agent the dispatcher would not pick would hand the
        // step to nobody while claiming it was delegated.
        let task = "use omp to write the parser, then use claude to review it";
        assert_eq!(
            delegation_clause(task),
            Some((Agent::Omp, "use omp")),
            "the first instruction is the clause"
        );
        let cjk = "用omp跑测试，然后用pi修解析器";
        assert_eq!(delegation_clause(cjk), Some((Agent::Omp, "用omp")));
        // Every hit agrees with the dispatcher's own answer.
        for task in [
            "use omp to update the README",
            "please delegate to claude for the parser work",
            "用omp修一下这个测试",
            "the omp config is stale; use claude to rewrite it",
            "use codex to port the module",
        ] {
            let (agent, clause) = delegation_clause(task).expect(task);
            assert_eq!(requested_agent(task), Some(agent), "{task:?}");
            assert!(
                task.contains(clause),
                "{task:?} does not contain {clause:?}"
            );
        }
    }
}
