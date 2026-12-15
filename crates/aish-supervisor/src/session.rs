//! Live sessions: what each worker is doing right now.
//!
//! The supervisor's [`crate::View`] is a *ticket* projection: it says what work
//! is open and what it needs. A board also shows the workers themselves — which
//! tool each one just called, how full its context is, whether it is running,
//! waiting on a person, or idle. That is a different question with a different
//! lifetime (a session exists only while a turn runs), so it lives in its own
//! table rather than being bolted onto tickets.
//!
//! The table is shared: the executor writes it from the worker's thread and the
//! panel reads it on the frame it draws, so it is an `Arc<Mutex<…>>` and never
//! copied per read.

use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::Arc;

/// How many tool calls a session row keeps.
///
/// Three is what a row can show beside the task name; older calls are noise
/// once the next one starts, and unbounded history would grow with the number
/// of tools a turn happens to call.
pub const SESSION_TOOL_HISTORY: usize = 3;

/// How many deliverables a session row remembers.
///
/// Separate from [`SESSION_TOOL_HISTORY`] on purpose: that ring is what the
/// board *draws*, so it keeps three rows, while this is the record a finished
/// ticket is judged and reported by. Deriving the card's artifacts from the
/// three-row ring lost every file a longer turn wrote — a live ticket asked for
/// three files, created all three, and its result card named only `report.md`,
/// because the last calls were the test run and the report.
pub const SESSION_ARTIFACTS: usize = 16;

/// One tool call a worker made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// The tool's name.
    pub name: String,
    /// One line of its arguments, already truncated: the command for a shell
    /// call, the path for a file call.
    ///
    /// A board that only showed the tool name could not tell "edit the right
    /// file" from "edit any file", which is the first thing a person checks
    /// when a result looks wrong. The full arguments are never carried here:
    /// this row is a summary, and a file's contents would not fit anyway.
    pub target: String,
    /// Whether it succeeded; `None` while it is still running.
    pub ok: Option<bool>,
    /// Unix seconds when it started.
    pub at: u64,
    /// Write paths this call reported before its result was known.
    ///
    /// A tool start names the file it intends to write, but intent is not a
    /// receipt: these paths stay here until a successful end promotes them
    /// into [`SessionRow::write_receipts`], and a failed end drops them.
    pub pending_writes: Vec<String>,
}

/// What a worker is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionState {
    /// A turn is running.
    Running,
    /// The turn ended by asking a person a question.
    Waiting,
    /// No turn is running.
    #[default]
    Idle,
}

impl SessionState {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Running => "running",
            SessionState::Waiting => "waiting",
            SessionState::Idle => "idle",
        }
    }
}

impl std::str::FromStr for SessionState {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "running" => Ok(SessionState::Running),
            "waiting" => Ok(SessionState::Waiting),
            "idle" => Ok(SessionState::Idle),
            other => Err(format!("unknown session state: {other}")),
        }
    }
}

/// One worker session, as the board shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// The ticket the session is running.
    pub ticket: String,
    /// Which worker: `aish`, an external agent's name, or empty.
    pub worker: String,
    /// The task, one line.
    pub task: String,
    /// What it is doing.
    pub state: SessionState,
    /// How full its context window is, in percent.
    pub ctx_percent: u8,
    /// The approval this session is parked on, as one line, or `None`.
    ///
    /// A worker blocked in the tool preflight is not running anything: saying
    /// so is what lets the board show `◆ 等审批` beside the tool it wants to
    /// run, instead of a spinner for work that is not happening.
    pub approval: Option<String>,
    /// A handoff summary this session left for its successor.
    ///
    /// Present only when the turn ended with its context near the limit: the
    /// supervisor reads it, starts a fresh session for the same ticket and
    /// clears it. It lives on the row (not in a report) because the row is the
    /// only state the executor and the supervisor already share.
    pub handoff: Option<String>,
    /// How many handoffs this ticket has already spent.
    ///
    /// Kept beside the handoff so a task that keeps filling its window cannot
    /// relay forever: past the budget it is a task the worker cannot finish,
    /// and that should reach a person rather than loop silently.
    pub relays: u8,
    /// Its most recent tool calls, oldest first.
    pub tools: Vec<ToolCall>,

    /// Paths this session created or changed, in order, oldest first.
    ///
    /// The durable half of the record: it survives the tool ring rotating, so a
    /// finished ticket can still say what it produced. This includes attempted
    /// writes for display; confirmations live in [`SessionRow::write_receipts`].
    pub artifacts: Vec<String>,
    /// Paths whose writes completed successfully, in order, oldest first.
    ///
    /// Separate from [`SessionRow::artifacts`] because a display artifact is
    /// only an attempt until the tool's end event reports success.
    pub write_receipts: Vec<String>,
}

impl SessionRow {
    /// A row for `ticket`, idle until a turn starts.
    pub fn new(
        ticket: impl Into<String>,
        worker: impl Into<String>,
        task: impl Into<String>,
    ) -> Self {
        Self {
            ticket: ticket.into(),
            worker: worker.into(),
            task: task.into(),
            state: SessionState::Idle,
            ctx_percent: 0,
            approval: None,
            handoff: None,
            relays: 0,
            tools: Vec::new(),
            artifacts: Vec::new(),
            write_receipts: Vec::new(),
        }
    }

    /// Record a tool call, dropping the oldest once the row is full.
    pub fn record_tool(
        &mut self,
        name: impl Into<String>,
        target: impl Into<String>,
        ok: Option<bool>,
        at: u64,
    ) {
        let target = target.into();
        self.record_tool_with_source(name, target.clone(), target, ok, at);
    }

    /// Record a tool call whose full argument source differs from its display
    /// target.
    ///
    /// Artifacts are derived from `source` so a long path or a shell redirect
    /// beyond the display truncation still names the file; `target` stays the
    /// summarized text the board and the tools ring show.
    pub fn record_tool_with_source(
        &mut self,
        name: impl Into<String>,
        target: impl Into<String>,
        source: impl Into<String>,
        ok: Option<bool>,
        at: u64,
    ) {
        let name = name.into();
        let target = target.into();
        let source = source.into();
        // Recorded before the display ring can rotate: a file this turn wrote
        // must still be reportable after ten more calls. Display artifacts keep
        // every attempt; only confirmed successes become write receipts.
        let paths = crate::card::written_paths(&name, &source);
        Self::remember_paths(&mut self.artifacts, &paths);
        let pending_writes = match ok {
            Some(true) => {
                Self::remember_paths(&mut self.write_receipts, &paths);
                Vec::new()
            }
            Some(false) => Vec::new(),
            None => paths,
        };
        self.tools.push(ToolCall {
            name,
            target,
            ok,
            at,
            pending_writes,
        });
        let excess = self.tools.len().saturating_sub(SESSION_TOOL_HISTORY);
        if excess > 0 {
            self.tools.drain(..excess);
        }
    }

    /// Add paths to a bounded, deduplicated record, keeping the newest tail.
    fn remember_paths(record: &mut Vec<String>, paths: &[String]) {
        for path in paths {
            if !record.iter().any(|seen| seen == path) {
                record.push(path.clone());
            }
        }
        let excess = record.len().saturating_sub(SESSION_ARTIFACTS);
        if excess > 0 {
            record.drain(..excess);
        }
    }

    /// Mark the tool call named `name` finished with `ok`.
    ///
    /// The end event does not carry the call's position, and two calls of the
    /// same tool can be in flight at once, so the newest unfinished one is the
    /// one settled: tools complete in the order their events arrive. Only a
    /// successful end promotes the call's pending writes into receipts; a
    /// failed attempt leaves earlier receipts untouched.
    pub fn finish_tool(&mut self, name: &str, ok: bool) {
        if let Some(call) = self
            .tools
            .iter_mut()
            .rev()
            .find(|call| call.name == name && call.ok.is_none())
        {
            call.ok = Some(ok);
            if ok {
                let pending = std::mem::take(&mut call.pending_writes);
                Self::remember_paths(&mut self.write_receipts, &pending);
            } else {
                call.pending_writes.clear();
            }
        }
    }

    /// Note that this session is blocked on an approval, or is no longer.
    ///
    /// The tool call has not started yet, so there is nothing to put in the
    /// tool list: the board's `◆ 等审批` comes from [`SessionState::Waiting`]
    /// plus the question's one-line summary, which is exactly what a person
    /// needs to decide whether it is their turn.
    pub fn set_approval(&mut self, pending: Option<String>) {
        self.approval = pending;
    }

    /// The tool call currently in flight: the newest one with no verdict.
    ///
    /// A session row shows one running tool beside its state; `None` means the
    /// model is thinking rather than calling anything.
    pub fn running_tool(&self) -> Option<&ToolCall> {
        self.tools.iter().rev().find(|call| call.ok.is_none())
    }
}

/// Sessions by ticket id, shared between the worker threads and the panel.
pub type SessionTable = Arc<Mutex<BTreeMap<String, SessionRow>>>;

/// An empty table.
pub fn new_table() -> SessionTable {
    Arc::new(Mutex::new(BTreeMap::new()))
}

/// Apply `edit` to the row for `ticket`, creating an idle row when absent.
///
/// Every writer goes through this so a session never appears with a blank task
/// or a missing ticket id: the row is created from the ticket id and then
/// edited in place.
pub fn update<F>(table: &SessionTable, ticket: &str, task: &str, edit: F)
where
    F: FnOnce(&mut SessionRow),
{
    edit(upsert(&mut table.lock(), ticket, task));
}

/// The row for `ticket`, created idle when absent, with its task filled in.
///
/// One upsert for every writer, so a session never appears with a blank task or
/// a missing ticket id whatever path created it.
fn upsert<'a>(
    table: &'a mut BTreeMap<String, SessionRow>,
    ticket: &str,
    task: &str,
) -> &'a mut SessionRow {
    let row = table
        .entry(ticket.to_string())
        .or_insert_with(|| SessionRow::new(ticket, "", task));
    if row.task.is_empty() && !task.is_empty() {
        row.task = task.to_string();
    }
    row
}

/// Who owns one ticket's row, and whether it may have one at all.
///
/// A single flag cannot answer both questions a late writer asks. After a stop
/// the row must stay gone; after a *legal resume* the ticket must get a fresh
/// row — and the turn that was in flight when the person stopped it must not be
/// the one that writes it. So the state is a pair: the generation of the turn
/// that currently owns the row, and whether the ticket is retired at all.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TicketGeneration {
    /// The turn that owns the row. Bumped by every new turn, by a retire, and
    /// by a fence, so a writer holding an older number is stale.
    current: u64,
    /// The row must stay gone until a legal resume revives the ticket.
    retired: bool,
}

/// The per-ticket turn generation, shared by the supervisor and its executors.
///
/// Writers hold a [`TurnToken`] instead of the table, so "may this turn write
/// SESSIONS at all" is answered by the token rather than by every call site
/// remembering to ask. That is what makes a stop, an accept or a delete hold
/// against a worker that is still mid-turn: its writes are compared against the
/// current owner and dropped when they are stale.
#[derive(Debug, Default)]
pub struct SessionGenerations {
    inner: Mutex<BTreeMap<String, TicketGeneration>>,
}

/// A shared [`SessionGenerations`].
pub type GenerationSet = Arc<SessionGenerations>;

impl SessionGenerations {
    /// The state of `ticket`, defaulted to "never used, not retired".
    fn entry(&self, ticket: &str) -> parking_lot::MappedMutexGuard<'_, TicketGeneration> {
        parking_lot::MutexGuard::map(self.inner.lock(), |map| {
            map.entry(ticket.to_string()).or_default()
        })
    }
}

/// An empty generation set.
pub fn new_generations() -> GenerationSet {
    Arc::new(SessionGenerations::default())
}

/// One turn's right to write its ticket's session row.
///
/// Opened once per turn and handed to every writer that turn owns — the session
/// guard, the event tracker, the approval gate, the process host. It carries the
/// ticket id so a writer cannot edit the wrong row, and the generation so a
/// write that arrives after a stop, an accept, a delete or a newer turn is a
/// no-op instead of a resurrection.
#[derive(Debug, Clone)]
pub struct TurnToken {
    table: SessionTable,
    generations: GenerationSet,
    ticket: Arc<str>,
    generation: u64,
    live: bool,
}

impl TurnToken {
    /// The ticket this turn runs for.
    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    /// Whether this turn still owns its ticket's row.
    ///
    /// Checked before expensive work a fenced turn would waste — building a
    /// card from a row it no longer owns, say. It is a *point-in-time* answer:
    /// a write must not use it as a gate, because a retire landing between the
    /// check and the write would slip through. [`TurnToken::edit`] and
    /// [`TurnToken::row`] hold the generation guard across their table access
    /// for exactly that reason.
    pub fn is_live(&self) -> bool {
        self.live && self.generations.entry(&self.ticket).current == self.generation
    }

    /// Apply `edit` to this turn's row, creating it when that turn still owns it.
    ///
    /// This is the only write path a worker has. Everything that can run after a
    /// stop — a tool's end event, the guard's `Drop`, an approval being cleared —
    /// goes through it, so the check cannot be forgotten at one call site.
    ///
    /// The generation guard is held for the whole write. Checking it and then
    /// locking the table would be a time-of-check/time-of-use hole: a `retire`
    /// landing in between would drop the row and then let this write recreate it
    /// after the fact. `generation → table` is the one lock order, and it is
    /// what makes the check and the write one step.
    pub fn edit<F>(&self, task: &str, edit: F)
    where
        F: FnOnce(&mut SessionRow),
    {
        if !self.live {
            return;
        }
        let generation = self.generations.entry(&self.ticket);
        if generation.current != self.generation {
            return;
        }
        edit(upsert(&mut self.table.lock(), &self.ticket, task));
    }

    /// This turn's row, or `None` when it no longer owns it.
    ///
    /// Reads are fenced as well as writes: a stale turn must not build a result
    /// card from the row of the turn that replaced it. Same lock order and same
    /// reason as [`TurnToken::edit`] — under the generation guard, the clone is
    /// of a row this turn really owns.
    pub fn row(&self) -> Option<SessionRow> {
        if !self.live {
            return None;
        }
        let generation = self.generations.entry(&self.ticket);
        if generation.current != self.generation {
            return None;
        }
        self.table.lock().get(self.ticket.as_ref()).cloned()
    }
}

/// Open a new generation for `ticket`'s row.
///
/// The newest turn owns the row: dropping the previous owner's token is what
/// makes the answer, the watchdog's relaunch and a fresh input each replace the
/// row's writer instead of racing it. A *retired* ticket opens a fenced token,
/// so its row cannot come back — only [`revive`] undoes that, because only a
/// person may resume an ended session.
pub fn turn(generations: &GenerationSet, table: &SessionTable, ticket: &str) -> TurnToken {
    let (generation, retired) = {
        let mut entry = generations.entry(ticket);
        if !entry.retired {
            entry.current = entry.current.wrapping_add(1);
        }
        (entry.current, entry.retired)
    };
    TurnToken {
        table: Arc::clone(table),
        generations: Arc::clone(generations),
        ticket: Arc::from(ticket),
        generation,
        live: !retired,
    }
}

/// Mark that `ticket`'s session was retired, and drop its row.
///
/// Every ending a person can cause — stop, accept, delete — goes through here:
/// the ended ticket must not keep a row a late tool event can bring back.
pub fn retire(table: &SessionTable, generations: &GenerationSet, ticket: &str) -> bool {
    // Both the bump and the removal happen under the generation guard: a writer
    // that already passed its check is either ahead of this (its row is then
    // dropped here) or behind it (its check sees the new generation and it does
    // nothing). `generation → table` is the only lock order in this module.
    let mut entry = generations.entry(ticket);
    entry.current = entry.current.wrapping_add(1);
    entry.retired = true;
    table.lock().remove(ticket).is_some()
}

/// Let a ticket own a session row again, after a person resumed it.
///
/// A resume is the one act that un-retires a ticket: the work is open again on
/// the same id, so the next turn must be able to publish a row. The generation
/// moves past every turn that existed before it, which is what keeps the old
/// turn's late events out of the resumed session's row.
pub fn revive(generations: &GenerationSet, ticket: &str) {
    let mut entry = generations.entry(ticket);
    entry.current = entry.current.wrapping_add(1);
    entry.retired = false;
}

/// Close the current turn's ownership of `ticket`'s row without retiring it.
///
/// A stopped session stays on the board and stays resumable, so its row and its
/// relay count are kept. What must not happen is the cancelled turn writing into
/// them, so this is two changes in one critical section:
///
/// * the generation moves past every token handed out so far, which makes the
///   stopped turn's late events no-ops, and
/// * the row is left readable as a session nobody is running — `Idle`, no tool
///   call still drawing a spinner, no parked approval.
///
/// Both halves belong together: fencing without parking leaves a row that
/// claims work is happening, and parking without fencing lets the turn that is
/// still unwinding write it again.
pub fn fence(table: &SessionTable, generations: &GenerationSet, ticket: &str) {
    let mut entry = generations.entry(ticket);
    entry.current = entry.current.wrapping_add(1);
    if let Some(row) = table.lock().get_mut(ticket) {
        row.state = SessionState::Idle;
        row.tools.clear();
        row.set_approval(None);
    }
}

/// Whether `ticket`'s row is retired and must not be recreated.
pub fn is_retired(generations: &GenerationSet, ticket: &str) -> bool {
    generations.entry(ticket).retired
}

/// A snapshot of the table, in ticket order.
pub fn snapshot(table: &SessionTable) -> Vec<SessionRow> {
    table.lock().values().cloned().collect()
}

/// One session row, cloned out of the shared table.
///
/// The clone is deliberate: a caller that keeps the guard while it takes
/// another lock (the supervisor's state, a store write) would deadlock against
/// a writer that has those two in the opposite order.
pub fn row(table: &SessionTable, ticket: &str) -> Option<SessionRow> {
    table.lock().get(ticket).cloned()
}

/// Record a handoff and count it against the ticket's relay budget.
///
/// The count is incremented when the relay is actually queued, so a refused
/// relay spends nothing and an accepted one cannot be spent twice. The text
/// stays on the row for the board's handoff animation; the successor's input is
/// carried by the effect itself, not read back from here — two carriers for one
/// handoff would let them disagree.
///
/// The queueing decision and the row write are two locks, so a ticket retired in
/// between (a person accepted it while the relay was being queued) must not get
/// its row back: the generation check is what closes that window.
pub fn record_handoff(
    table: &SessionTable,
    generations: &GenerationSet,
    ticket: &str,
    handoff: impl Into<String>,
) -> u8 {
    // Under the generation guard, for the same reason as `retire`: the relay is
    // queued under the state lock and recorded here afterwards, so a person's
    // accept can land in between. Without the guard the row would come back.
    let entry = generations.entry(ticket);
    if entry.retired {
        return 0;
    }
    let mut guard = table.lock();
    let row = guard
        .entry(ticket.to_string())
        .or_insert_with(|| SessionRow::new(ticket, "", ""));
    row.handoff = Some(handoff.into());
    row.relays = row.relays.saturating_add(1);
    row.relays
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_keeps_only_the_three_newest_tool_calls() {
        let mut row = SessionRow::new("tk-1", "aish", "do the thing");
        row.record_tool("read_file", "src/a.rs", Some(true), 1);
        row.record_tool("bash", "cargo test", Some(false), 2);
        row.record_tool("edit_file", "src/a.rs", Some(true), 3);
        assert_eq!(row.tools.len(), SESSION_TOOL_HISTORY);
        row.record_tool("grep", "fn main", None, 4);
        assert_eq!(row.tools.len(), SESSION_TOOL_HISTORY);
        let names: Vec<&str> = row.tools.iter().map(|call| call.name.as_str()).collect();
        assert_eq!(names, vec!["bash", "edit_file", "grep"]);
        assert_eq!(row.tools.last().and_then(|call| call.ok), None);
    }

    #[test]
    fn a_finished_call_settles_the_newest_unfinished_one_of_that_tool() {
        let mut row = SessionRow::new("tk-1", "aish", "task");
        row.record_tool("bash", "make", None, 1);
        row.record_tool("bash", "make test", None, 2);
        row.finish_tool("bash", true);
        assert_eq!(row.tools[0].ok, None, "the older call is still running");
        assert_eq!(row.tools[1].ok, Some(true));
    }

    #[test]
    fn a_call_carries_the_arguments_it_is_running_on() {
        // The board's second session line says which file (or command) each
        // call worked on; a row that only stored the tool name could not.
        let mut row = SessionRow::new("tk-1", "aish", "task");
        row.record_tool("edit_file", "src/parse.rs", None, 1);
        assert_eq!(row.tools[0].target, "src/parse.rs");
        assert_eq!(
            row.running_tool().map(|call| call.name.as_str()),
            Some("edit_file")
        );
        row.finish_tool("edit_file", true);
        assert!(
            row.running_tool().is_none(),
            "a settled call is not running"
        );
    }

    #[test]
    fn an_approval_is_reported_and_cleared_separately_from_the_state() {
        let mut row = SessionRow::new("tk-1", "aish", "task");
        assert!(row.approval.is_none());
        row.set_approval(Some("bash kubectl delete secret api-key".to_string()));
        assert_eq!(
            row.approval.as_deref(),
            Some("bash kubectl delete secret api-key")
        );
        // Answering clears it; the state is the writer's business, not this
        // field's, so clearing the question must not silently un-wait it.
        row.set_approval(None);
        assert!(row.approval.is_none());
    }

    #[test]
    fn session_states_round_trip_and_default_to_idle() {
        for state in [
            SessionState::Running,
            SessionState::Waiting,
            SessionState::Idle,
        ] {
            assert_eq!(state.as_str().parse::<SessionState>(), Ok(state));
        }
        assert_eq!(SessionState::default(), SessionState::Idle);
        assert!("sleeping".parse::<SessionState>().is_err());
    }

    #[test]
    fn update_creates_a_row_and_keeps_its_task() {
        let table = new_table();
        update(&table, "tk-1", "first task", |row| {
            row.state = SessionState::Running;
        });
        update(&table, "tk-1", "other task", |row| {
            row.record_tool("bash", "ls", Some(true), 5);
        });
        let rows = snapshot(&table);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task, "first task");
        assert_eq!(rows[0].state, SessionState::Running);
        assert_eq!(rows[0].tools.len(), 1);
    }

    #[test]
    fn a_fresh_table_has_no_rows() {
        assert!(snapshot(&new_table()).is_empty());
    }

    #[test]
    fn a_handoff_is_recorded_and_counts_against_the_budget() {
        let table = new_table();
        let generations = new_generations();
        assert_eq!(
            record_handoff(&table, &generations, "tk-1", "did A, B half done"),
            1
        );
        assert_eq!(
            snapshot(&table)[0].handoff.as_deref(),
            Some("did A, B half done")
        );
        // Each accepted relay spends one from the budget, and the text is
        // replaced rather than accumulated: the row is a state, not a log.
        assert_eq!(
            record_handoff(&table, &generations, "tk-1", "step 2 half done"),
            2
        );
        assert_eq!(
            snapshot(&table)[0].handoff.as_deref(),
            Some("step 2 half done")
        );
    }

    #[test]
    fn a_turn_writes_the_row_it_opened() {
        let table = new_table();
        let generations = new_generations();
        let turn = turn(&generations, &table, "tk-1");
        turn.edit("do the thing", |row| {
            row.state = SessionState::Running;
        });
        let rows = snapshot(&table);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task, "do the thing");
        assert_eq!(rows[0].state, SessionState::Running);
        assert_eq!(turn.row().map(|row| row.state), Some(SessionState::Running));
    }

    #[test]
    fn a_stopped_tickets_late_events_cannot_resurrect_its_row() {
        // The bug this prevents: a worker that was told to stop emits one last
        // tool event, a write creates the row again, and the board shows a
        // spinner for a session the person already closed.
        let table = new_table();
        let generations = new_generations();
        let stopped = turn(&generations, &table, "tk-1");
        stopped.edit("task", |row| row.state = SessionState::Running);
        assert!(retire(&table, &generations, "tk-1"));
        assert!(snapshot(&table).is_empty(), "the row is dropped");

        stopped.edit("task", |row| {
            row.record_tool("bash", "ls", None, 5);
        });
        assert!(
            snapshot(&table).is_empty(),
            "a late event must not resurrect a retired ticket"
        );
        assert!(!stopped.is_live());
        assert!(stopped.row().is_none());

        // A different ticket is unaffected: the generation is per ticket, not a
        // switch.
        let other = turn(&generations, &table, "tk-2");
        other.edit("other", |row| row.state = SessionState::Running);
        assert_eq!(snapshot(&table).len(), 1);
    }

    #[test]
    fn a_newer_turn_owns_the_row_and_the_older_one_goes_quiet() {
        // An answer, a relaunch and fresh input each start a new turn on the
        // same ticket. The previous turn may still be unwinding (a tool's end
        // event, the guard's Drop); those writes belong to the old turn.
        let table = new_table();
        let generations = new_generations();
        let first = turn(&generations, &table, "tk-1");
        first.edit("task", |row| row.state = SessionState::Running);

        let second = turn(&generations, &table, "tk-1");
        second.edit("task", |row| row.record_tool("bash", "ls", None, 7));
        first.edit("task", |row| row.state = SessionState::Idle);
        snapshot(&table).iter().for_each(|row| {
            assert_eq!(
                row.state,
                SessionState::Running,
                "the old turn must not write"
            )
        });

        assert!(!first.is_live());
        assert!(second.is_live());
    }

    #[test]
    fn a_legal_resume_lets_the_next_turn_publish_a_fresh_row() {
        // Retirement must hold against late events, not against a person: after
        // `revive`, the resumed session gets a row — and only the new turn can
        // write it, so the stopped turn's leftovers stay out.
        let table = new_table();
        let generations = new_generations();
        let stopped = turn(&generations, &table, "tk-1");
        stopped.edit("task", |row| row.state = SessionState::Running);
        retire(&table, &generations, "tk-1");
        assert!(snapshot(&table).is_empty());

        revive(&generations, "tk-1");
        let resumed = turn(&generations, &table, "tk-1");
        assert!(resumed.is_live(), "a resumed ticket may have a row again");
        resumed.edit("resume", |row| row.state = SessionState::Running);
        assert_eq!(snapshot(&table).len(), 1);
        assert_eq!(snapshot(&table)[0].state, SessionState::Running);

        // The pre-resume turn is still fenced out, or the resume would show the
        // dead session's tool call instead of the new turn's.
        stopped.edit("", |row| row.record_tool("bash", "stale", None, 1));
        assert!(snapshot(&table)[0].tools.is_empty());
    }

    #[test]
    fn parking_a_row_leaves_it_idle_and_keeps_it() {
        // A stop keeps the session on the board (it is resumable), so its row
        // must survive — but not still claim a spinner or a parked approval.
        let table = new_table();
        let generations = new_generations();
        let turn = turn(&generations, &table, "tk-1");
        turn.edit("task", |row| {
            row.state = SessionState::Waiting;
            row.record_tool("bash", "make", None, 1);
            row.set_approval(Some("bash rm -rf build".to_string()));
            row.relays = 2;
        });
        fence(&table, &generations, "tk-1");

        let rows = snapshot(&table);
        assert_eq!(rows.len(), 1, "a stopped session stays on the board");
        assert_eq!(rows[0].state, SessionState::Idle);
        assert!(rows[0].tools.is_empty(), "a stopped turn has no tool");
        assert!(rows[0].approval.is_none(), "nobody is being waited on");
        assert_eq!(rows[0].relays, 2, "the relay budget is not a turn's");

        // Fencing never creates a row: a session that never ran has nothing to
        // report.
        fence(&table, &generations, "tk-2");
        assert_eq!(snapshot(&table).len(), 1);
    }

    #[test]
    fn a_successful_finish_promotes_pending_writes_to_receipts() {
        let mut row = SessionRow::new("tk-1", "aish", "task");
        row.record_tool("write_file", "report.md", None, 1);
        assert_eq!(row.artifacts, vec!["report.md".to_string()]);
        assert!(
            row.write_receipts.is_empty(),
            "a started write is an attempt, not yet a receipt"
        );
        row.finish_tool("write_file", true);
        assert_eq!(row.write_receipts, vec!["report.md".to_string()]);
        assert!(
            row.tools[0].pending_writes.is_empty(),
            "a settled call keeps no pending writes"
        );
    }

    #[test]
    fn a_failed_write_is_not_a_receipt_and_keeps_earlier_receipts() {
        let mut row = SessionRow::new("tk-1", "aish", "task");
        row.record_tool("write_file", "report.md", Some(true), 1);
        assert_eq!(row.write_receipts, vec!["report.md".to_string()]);

        row.record_tool("write_file", "report.md", None, 2);
        row.finish_tool("write_file", false);
        assert_eq!(
            row.write_receipts,
            vec!["report.md".to_string()],
            "a later failed attempt must not erase the earlier success"
        );

        row.record_tool("write_file", "failed.md", None, 3);
        row.finish_tool("write_file", false);
        assert!(
            !row.write_receipts.contains(&"failed.md".to_string()),
            "a failed write is not a receipt: {:?}",
            row.write_receipts
        );
        assert!(
            row.artifacts.contains(&"failed.md".to_string()),
            "display artifacts still include every attempted write: {:?}",
            row.artifacts
        );
    }

    #[test]
    fn immediate_success_records_a_receipt_without_a_start_event() {
        let mut row = SessionRow::new("tk-1", "aish", "task");
        row.record_tool("bash", "printf x > result.txt", Some(true), 1);
        assert_eq!(row.write_receipts, vec!["result.txt".to_string()]);
        assert!(row.tools[0].pending_writes.is_empty());
    }

    #[test]
    fn a_retired_ticket_does_not_get_a_handoff_row() {
        // The relay is queued under the state lock and recorded after it, so a
        // person's accept can land in between. The row must not come back.
        let table = new_table();
        let generations = new_generations();
        retire(&table, &generations, "tk-1");
        assert_eq!(record_handoff(&table, &generations, "tk-1", "handoff"), 0);
        assert!(snapshot(&table).is_empty());
        assert!(is_retired(&generations, "tk-1"));
        assert!(!is_retired(&generations, "tk-2"));
    }
}
