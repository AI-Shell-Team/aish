use std::path::Path;
use std::sync::Arc;

use aish_supervisor::worker_channel::{WorkerControl, WorkerHost};

use crate::output::record_output;
use crate::WorkerOutput;

/// The host half: answers a child's approvals from the supervisor's policy.
///
/// One instance per turn, because the mandate, the ticket and the session row
/// are all per-turn facts.
pub struct TurnHost {
    turn: aish_supervisor::session::TurnToken,
    gate: Arc<crate::ApprovalGate>,
    output: WorkerOutput,
    /// The ticket's structured transcript, beside the plain line ring.
    blocks: aish_core::WorkerBlocks,
}

impl TurnHost {
    /// A host for one turn.
    pub fn new(
        turn: aish_supervisor::session::TurnToken,
        gate: Arc<crate::ApprovalGate>,
        output: WorkerOutput,
    ) -> Self {
        Self {
            turn,
            gate,
            output,
            blocks: Default::default(),
        }
    }

    /// Serve the same turn's structured transcript into `blocks`.
    ///
    /// A separate builder rather than a fourth positional argument: every
    /// existing caller keeps compiling, and a host built without it simply
    /// writes no blocks (the plain line ring still carries the turn).
    pub fn with_blocks(mut self, blocks: aish_core::WorkerBlocks) -> Self {
        self.blocks = blocks;
        self
    }
}

impl WorkerHost for TurnHost {
    fn decide(
        &self,
        request: &aish_supervisor::decision::ApprovalRequest,
    ) -> aish_supervisor::decision::ApprovalOutcome {
        let mut request = request.clone();
        // The wire request carries the tool and the action, not the ticket: the
        // host knows which ticket it is serving, and trusting the child's copy
        // would let a confused worker address a card to somebody else's work.
        request.ticket = self.turn.ticket().to_string();
        self.gate.decide(request)
    }

    fn question(&self, text: &str) {
        self.turn.edit("", |row| {
            row.state = aish_supervisor::session::SessionState::Waiting;
        });
        record_output(
            &self.output,
            self.turn.ticket(),
            &format!("[question] {text}"),
        );
    }

    fn tool_start(&self, name: &str, target: &str, at: u64) {
        self.turn.edit("", |row| {
            row.record_tool(name, target, None, at);
        });
    }

    fn tool_end(&self, name: &str, ok: bool) {
        self.turn.edit("", |row| {
            row.finish_tool(name, ok);
        });
    }

    fn context(&self, percent: u8) {
        self.turn.edit("", |row| {
            row.ctx_percent = percent;
        });
    }

    fn log(&self, text: &str) {
        record_output(&self.output, self.turn.ticket(), text);
    }

    fn block(&self, block: &aish_core::OutputBlock) {
        aish_core::record_block(&self.blocks, self.turn.ticket(), block.clone());
    }

    fn delta(&self, kind: &aish_core::BlockKind, replace: bool, text: &str) {
        aish_core::record_delta(&self.blocks, self.turn.ticket(), *kind, replace, text);
    }

    fn ready(&self, pid: u32) {
        record_output(
            &self.output,
            self.turn.ticket(),
            &format!("[worker] aish --exec connected (pid {pid})"),
        );
    }
}

/// Called with the live handle right after the child is spawned.
///
/// The registration must happen *before* the child can block in a model call:
/// a stop that arrives during the spawn window is otherwise only the
/// cooperative token, which a child that has not started polling never sees.
pub type OnSpawn = Arc<dyn Fn(Arc<dyn WorkerControl>) + Send + Sync>;

/// Everything one process turn is spawned with.
///
/// A struct rather than nine arguments: every field belongs to the same turn,
/// so a caller that gets one wrong should be wrong in one named place, and a
/// future field does not renumber every call site.
pub struct ProcessTurn<'a> {
    /// The binary that owns `--exec`.
    pub program: &'a Path,
    /// The ticket being worked on.
    pub ticket: &'a str,
    /// The prompt the child receives.
    pub prompt: &'a str,
    /// The ticket's scratch directory: the worker log and artifacts live here.
    pub dir: &'a Path,
    /// The effective project directory to run the child in; `None` falls back to
    /// [`Self::dir`].
    pub work_dir: Option<&'a Path>,
    /// Model turns the child may spend before it reports incomplete.
    ///
    /// Forwarded as `--exec-turns`: the child is a separate process, so the
    /// configured `supervisor.max_turns` has to travel with the spawn or the
    /// child silently runs on the CLI default.
    pub max_turns: u32,
    /// Where the child's confirmations are decided.
    pub gate: Arc<crate::ApprovalGate>,
    /// The turn this child runs for: it names the ticket and gates every
    /// session-row write, so a child that outlives a stop cannot publish.
    pub token: aish_supervisor::session::TurnToken,
    /// The per-ticket output window.
    pub output: WorkerOutput,
    /// The per-ticket structured transcript. `None` keeps the old behaviour
    /// (plain lines only), which is what a test that asserts lines wants.
    pub blocks: Option<aish_core::WorkerBlocks>,
    /// The supervisor's stop request.
    pub cancel: &'a aish_supervisor::runtime::CancelToken,
    /// Called with the stop handle immediately after the spawn.
    pub on_spawn: Option<OnSpawn>,
    /// Whether the child keeps its session and waits for follow-up prompts.
    ///
    /// `false` is the one-shot shape: the child answers and exits. `true` leaves
    /// it waiting, which is what lets a person continue a task from the hub's
    /// dialog instead of starting a new ticket that knows nothing about it.
    pub converse: bool,
}

/// A no-op host for tests that only exercise transport.
pub struct NullHost;

impl WorkerHost for NullHost {
    fn decide(
        &self,
        _request: &aish_supervisor::decision::ApprovalRequest,
    ) -> aish_supervisor::decision::ApprovalOutcome {
        aish_supervisor::decision::ApprovalOutcome::Denied
    }
    fn question(&self, _text: &str) {}
}
