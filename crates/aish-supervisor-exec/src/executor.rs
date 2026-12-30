use aish_llm::LlmSession;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::config::{clamp_worker_turns, WORKER_MAX_TURNS};
use crate::process_worker;
use crate::{WorkerBlocks, WorkerOutput};

mod dispatch;
mod process_rung;
mod turn;

/// Runs detached workers: each call gets its own session, on its own thread.
///
/// Built once per daemon (or per panel session). `tools` is the main session's
/// tool set captured up front, because `create_subsession` yields an empty
/// registry; a worker without tools can only talk, which is not what a
/// delegated task means.
pub struct DetachedExecutor {
    base: Arc<LlmSession>,
    tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
    runtime: tokio::runtime::Handle,
    work_root: Option<PathBuf>,
    /// The external agents this machine has, in escalation order.
    ///
    /// Probed once when the executor is built: an agent appearing mid-session
    /// is not worth a `PATH` scan on every pass.
    agents: Arc<aish_supervisor::escalate::EscalatingExecutor>,
    /// Agents each ticket has already used, so escalation never repeats one.
    attempted: Arc<Mutex<HashMap<String, Vec<aish_supervisor::Agent>>>>,
    /// The project directory each ticket was last authorized to work in.
    ///
    /// A task that names its directory in the first prompt must keep that
    /// directory for every later turn, whose prompt may only be a follow-up
    /// like "run the tests". The runtime also pushes it through `set_workdir`;
    /// this map is what lets the executor resolve a persisted directory when
    /// the current prompt does not name one.
    workdirs: Arc<Mutex<HashMap<String, PathBuf>>>,
    /// The tools a check may use: read-only, so a check cannot become a repair.
    check_tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
    /// Per-ticket question slots: where a running worker records what it needs
    /// a person to answer. One entry per turn, created before the turn and read
    /// after it, which is what turns a worker's question into a
    /// `Waiting` report instead of a dead end.
    questions: Arc<Mutex<HashMap<String, aish_tools::ask_supervisor::QuestionSink>>>,
    /// Recent output per ticket, shown by the fullscreen window. Shared with
    /// the front end so a window opened later still sees what a worker already
    /// printed.
    output: WorkerOutput,
    /// Recent structured blocks per ticket: the transcript the agent hub
    /// renders, beside the plain lines above.
    ///
    /// A separate ring rather than a richer line type because the two have
    /// different readers and different budgets: the HUD wants the last few
    /// lines, the panel wants tool cards and prose.
    blocks: WorkerBlocks,
    /// Who answers a tool call the security layer wants confirmed.
    ///
    /// `None` means nobody is reachable, and the worker then treats a
    /// confirmation as a refusal: a background turn must never turn "somebody
    /// should look at this" into "run it".
    approvals: Option<Arc<dyn aish_supervisor::decision::ApprovalSink>>,
    /// The live session table the board reads. Every turn keeps its own row
    /// current: state, context depth and the tools it has called.
    sessions: aish_supervisor::session::SessionTable,
    /// What the configured policy may decide without a person.
    ///
    /// `auto` approves LOW/MEDIUM, `ask` sends every tier to a person, `off`
    /// refuses LOW/MEDIUM. HIGH is a person's under all three.
    autonomy: aish_supervisor::decision::AutonomyMode,
    /// The bounded, tool-less turn for the middle of the ladder.
    ///
    /// `None` means no judge is reachable, and a MEDIUM call then becomes a
    /// card (or, with no sink either, a refusal) rather than a guess.
    judge: Option<Arc<dyn aish_supervisor::judge::AiJudge>>,
    /// The mandate in force for each ticket, so the judge can be told what the
    /// work was authorized to be about. Written by the runtime before a turn and
    /// dropped with the ticket.
    mandates: Arc<Mutex<HashMap<String, aish_supervisor::judge::MandateText>>>,
    /// Which turn owns each ticket's session row, and whether the ticket may
    /// have one at all.
    ///
    /// A worker that was told to stop can still emit one last tool event, and
    /// writing it would resurrect the row the supervisor just dropped — the
    /// board would show a spinner for a session the person closed. Every write
    /// from this crate goes through a [`TurnToken`](aish_supervisor::session::TurnToken)
    /// opened from this map, so a stale turn's write is a no-op and a resumed
    /// ticket's turn can publish again.
    generations: aish_supervisor::session::GenerationSet,
    /// The program that owns `--exec`, for the default worker rung.
    ///
    /// `aish --exec` is the worker every machine has (it is this binary), so the
    /// ladder starts there rather than with an agent that may not be installed.
    /// Stored (not looked up per turn) so a test can pin a stub and so a
    /// mid-session `PATH` change cannot swap the worker under a running ticket.
    exec_program: Option<PathBuf>,
    /// The supervisor runtime a spawned child registers its control handle with.
    ///
    /// `None` (a test, a bare executor) means the cooperative token is the only
    /// stop channel; a running daemon passes its runtime so a `Cancel` can also
    /// reach the child process itself.
    supervisor_runtime: Option<Arc<aish_supervisor::Runtime>>,
    /// The board's durable memory, when the caller has one.
    ///
    /// A worker gets the two stable halves of it (standing preferences and
    /// environment facts) in its system prompt — see
    /// [`aish_supervisor::memory::MemoryKind::is_work_rule`]. `None` means no
    /// block at all, which leaves the prompt byte-identical to a build without
    /// this field; a store that cannot be reached is not a reason to refuse a
    /// turn.
    memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    /// Model turns one worker turn may spend before it is reported as
    /// incomplete.
    ///
    /// `supervisor.max_turns`, resolved once when the executor is built: every
    /// rung (the `aish --exec` child, the in-process loop) reads this field, so
    /// raising the number in the config raises it everywhere instead of in one
    /// rung. [`WORKER_MAX_TURNS`] is the fallback for an executor built without
    /// a config (a test, a bare executor).
    max_turns: u32,
}

impl DetachedExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        base: Arc<LlmSession>,
        tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
        runtime: tokio::runtime::Handle,
        work_root: Option<PathBuf>,
        agents: Arc<aish_supervisor::escalate::EscalatingExecutor>,
        check_tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
        output: WorkerOutput,
        approvals: Option<Arc<dyn aish_supervisor::decision::ApprovalSink>>,
    ) -> Self {
        Self {
            base,
            tools,
            runtime,
            work_root,
            agents,
            attempted: Arc::new(Mutex::new(HashMap::new())),
            workdirs: Arc::new(Mutex::new(HashMap::new())),
            check_tools,
            questions: Arc::new(Mutex::new(HashMap::new())),
            output,
            blocks: Default::default(),
            approvals,
            sessions: aish_supervisor::session::new_table(),
            autonomy: aish_supervisor::decision::AutonomyMode::default(),
            judge: None,
            mandates: Arc::new(Mutex::new(HashMap::new())),
            generations: aish_supervisor::session::new_generations(),
            exec_program: process_worker::exec_program(),
            supervisor_runtime: None,
            memory: None,
            max_turns: WORKER_MAX_TURNS,
        }
    }

    /// Serve the structured transcript into `blocks`.
    ///
    /// The caller shares one ring between the executor and whatever reads the
    /// panel (the shell's `worker_output` twin, or the daemon's). Left unset,
    /// the executor writes only the plain line ring.
    pub fn with_blocks(mut self, blocks: WorkerBlocks) -> Self {
        self.blocks = blocks;
        self
    }

    /// The block ring this executor writes into.
    pub fn blocks(&self) -> &WorkerBlocks {
        &self.blocks
    }

    /// Set the model-turn budget one worker turn may spend.
    ///
    /// This is `supervisor.max_turns` applied to the executor: the value is
    /// resolved once at construction (see [`worker_turns_from_config`]) so
    /// every rung reads the same number. Zero is treated as "use the default"
    /// for the same reason the config does: a worker with no turns can never
    /// run, which is not a policy anyone means. One is raised to
    /// [`MIN_WORKER_TURNS`] because the last request is the closing report,
    /// which leaves no step in which the worker could use a tool.
    pub fn with_max_turns(mut self, max_turns: u32) -> Self {
        self.max_turns = match max_turns {
            0 => WORKER_MAX_TURNS,
            turns => clamp_worker_turns(turns),
        };
        self
    }

    /// The model-turn budget this executor runs under.
    pub fn max_turns(&self) -> u32 {
        self.max_turns
    }

    /// Install the board's durable memory for worker prompts.
    ///
    /// The same handle the shell and the daemon write through, so a fact the
    /// person stated a minute ago is in the next turn's prompt without a
    /// restart. `None` (a bare executor, a test) simply means "no standing
    /// rules".
    pub fn with_worker_memory(
        mut self,
        memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    ) -> Self {
        self.memory = memory;
        self
    }

    /// The standing rules one worker prompt carries, or `""`.
    ///
    /// Built here rather than inside the async turn: the store is a plain
    /// mutex over a small local file, and a lock must never be held across an
    /// await point.
    fn worker_memory_block(&self) -> String {
        let Some(memory) = &self.memory else {
            return String::new();
        };
        memory
            .lock()
            .worker_block(aish_supervisor::memory::WORKER_BLOCK_BYTES)
    }

    /// Set the configured autonomy policy and the judge it may consult.
    pub fn with_autonomy(
        mut self,
        autonomy: aish_supervisor::decision::AutonomyMode,
        judge: Option<Arc<dyn aish_supervisor::judge::AiJudge>>,
    ) -> Self {
        self.autonomy = autonomy;
        self.judge = judge;
        self
    }

    /// The mandate a ticket's turn runs under, if any.
    fn mandate(&self, ticket: &str) -> Option<Arc<aish_supervisor::judge::MandateText>> {
        self.mandates.lock().get(ticket).cloned().map(Arc::new)
    }

    /// Publish this executor's sessions into `table`.
    ///
    /// The table belongs to the supervisor (the panel reads it there), but the
    /// executor is the writer, so the caller hands it over rather than the
    /// executor reaching for a supervisor it must not depend on.
    /// Share the supervisor's turn generations so a stop is honoured across
    /// threads.
    ///
    /// Without this the executor has its own map, and a turn that was already in
    /// flight when the person pressed stop re-creates the row. Sharing it is
    /// also what lets a resume revive the ticket: the daemon's supervisor moves
    /// the generation, and this executor's next turn opens from the same map.
    pub fn with_session_generations(
        mut self,
        generations: aish_supervisor::session::GenerationSet,
    ) -> Self {
        self.generations = generations;
        self
    }

    /// Pin the program that runs the default worker rung.
    ///
    /// A test points this at a stub so the ladder does not spawn the real
    /// binary; production leaves it at [`process_worker::exec_program`], which
    /// is this process's own executable. `None` removes that rung entirely,
    /// which is what an environment with no spawnable binary should do rather
    /// than spawning a process that cannot exist.
    pub fn with_exec_program(mut self, program: Option<PathBuf>) -> Self {
        self.exec_program = program;
        self
    }

    /// Hand the executor the runtime its children register their stop handles
    /// with.
    ///
    /// Without this a `Stop` only sets the cooperative token, which a child
    /// blocked inside a model call never observes; with it, the pass loop also
    /// signals the process handle. The runtime is passed rather than reached for
    /// so this crate never needs to know where a supervisor lives.
    pub fn with_runtime(self, runtime: Arc<aish_supervisor::Runtime>) -> Self {
        self.with_optional_runtime(Some(runtime))
    }

    /// [`Self::with_runtime`] for a caller whose runtime may be absent.
    ///
    /// Daemon mode has no local runtime (the pass loop lives in the daemon), so
    /// the panel's executor takes its handle as `None` there rather than
    /// forcing every construction site to branch.
    pub fn with_optional_runtime(mut self, runtime: Option<Arc<aish_supervisor::Runtime>>) -> Self {
        self.supervisor_runtime = runtime;
        self
    }

    pub fn with_sessions(mut self, table: aish_supervisor::session::SessionTable) -> Self {
        self.sessions = table;
        self
    }

    /// The live session table this executor writes.
    pub fn sessions(&self) -> aish_supervisor::session::SessionTable {
        Arc::clone(&self.sessions)
    }

    /// The question slot for one turn, created fresh so a stale question from
    /// an earlier turn can never be reported as this turn's.
    fn open_questions(&self, ticket_id: &str) -> aish_tools::ask_supervisor::QuestionSink {
        let sink = aish_tools::ask_supervisor::QuestionSink::new();
        self.questions
            .lock()
            .insert(ticket_id.to_string(), sink.clone());
        sink
    }

    /// Drop a turn's question slot once its report has been produced.
    fn close_questions(&self, ticket_id: &str) {
        self.questions.lock().remove(ticket_id);
    }

    /// Forget what this ticket has tried, because a turn ended with a report.
    ///
    /// Escalation history exists to stop one *failure* being retried on the
    /// same agent within an episode. A report — `Ready`, or `Waiting` for an
    /// answer — closes that episode, and the next turn (the person's answer,
    /// or new input) must start from the top of the ladder. Keeping the
    /// history past a report sent an answered question straight to an external
    /// agent (observed: the answer `main` alone was dispatched to `omp`).
    fn end_episode(&self, ticket_id: &str) {
        self.attempted.lock().remove(ticket_id);
    }

    /// Keep a worker that answered and is still listening reachable.
    ///
    /// The handle is registered again because this is the moment the first one
    /// would otherwise be dropped: `run_process_turn` returned, its local
    /// `ExecWorker` is going out of scope, and `ExecWorker`'s `Drop` cancels the
    /// channel and kills the process group. Observed: a child that had reached
    /// its wait (`converse=true cancelled=false`) vanished with no exit log,
    /// because the drop killed it. The runtime slot is what holds the handle
    /// alive past that point, so registering it here is what keeps the worker
    /// up.
    ///
    /// The escalation history is kept too: this is not a failure, so the next
    /// turn must not restart the ladder from the top.
    fn keep_conversation(
        &self,
        ticket_id: &str,
        turn: &aish_supervisor::session::TurnToken,
        conversation: Arc<dyn aish_supervisor::runtime::WorkerControl>,
    ) {
        if let Some(runtime) = self.supervisor_runtime.as_ref() {
            runtime.set_control(ticket_id, conversation);
        }
        // The session row says what the person can do next; the ticket's own
        // `conversing` flag is the supervisor's to set, from `Delivery`.
        turn.edit("", |row| {
            row.state = aish_supervisor::session::SessionState::Idle;
            row.set_approval(None);
        });
    }

    /// The shared window buffer, for the front end that displays it.
    pub fn output(&self) -> &WorkerOutput {
        &self.output
    }

    /// A PTY rooted at this ticket's directory.
    ///
    /// A worker must not inherit the front end's PTY: sharing one means its
    /// `cd` moves the user's prompt and its relative paths land in the user's
    /// cwd (observed: `touch RELATIVE.txt` created the file in both places).
    fn worker_pty(&self, dir: Option<&std::path::Path>) -> Option<aish_tools::bash::PtySlot> {
        let dir = dir?;
        let pty = aish_pty::PersistentPty::start(&dir.to_string_lossy(), 24, 80).ok()?;
        Some(Arc::new(std::sync::Mutex::new(Some(Arc::new(
            std::sync::Mutex::new(pty),
        )))))
    }
}

/// The short, bounded board detail retained for the ticket list.
fn bounded_summary(card: &aish_supervisor::card::ResultCard) -> String {
    card.one_line()
}
