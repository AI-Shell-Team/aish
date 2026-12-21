//! The resident supervisor daemon entry point (`aish --supervisor-daemon`).
//!
//! Owns the one [`Supervisor`], the one [`Store`], and the worker factory; a
//! 500 ms pass loop drives dispatch, and an accept loop serves the IPC
//! protocol ([`aish_supervisor::daemon`]).

use crate::tty_watchdog;
use aish_shell::board_review::{self, ReviewEvent, ReviewLedger, ReviewReply, ReviewSink};
use aish_supervisor::approvals::SupervisorApprovals;
use aish_supervisor::daemon::{
    bind_socket, default_socket_path, serve_forever, DaemonInfo, DaemonState, PROTOCOL_VERSION,
};
use aish_supervisor::store::Location;
use aish_supervisor::{Runtime, Supervisor, View};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often the daemon advances the supervisor and serves pending effects.
const PASS_TICK: Duration = Duration::from_millis(500);

/// How the daemon builds a worker for one pass.
///
/// The real daemon builds a [`aish_supervisor_exec::DetachedExecutor`] from the
/// config. A test builds a scripted executor instead, and nothing else changes:
/// same socket, same store, same IPC, same pass loop — which is what makes a
/// multi-round test *end-to-end* rather than a unit test of the state machine.
///
/// A factory is called once per pass, so it owns no state across ticks unless it
/// wants to; a scripted one typically closes over an `Arc<Mutex<VecDeque>>` of
/// turns.
///
/// The two arguments are the daemon's own shared handles — the session table the
/// board reads and the output ring the panel tails. A factory that made its own
/// copies would produce a worker whose sessions and output exist only inside
/// itself, which is exactly the "panel shows nothing" bug this seam exists to
/// test for.
pub type WorkerFactory = Arc<
    dyn Fn(
            &aish_supervisor::session::SessionTable,
            &aish_supervisor_exec::WorkerOutput,
            &aish_supervisor_exec::WorkerBlocks,
            &aish_supervisor::session::GenerationSet,
        ) -> Arc<dyn aish_supervisor::Executor>
        + Send
        + Sync,
>;

/// Run the daemon until a `Shutdown` request arrives, building real workers.
///
/// `socket_path` overrides the default location (tests use a tempdir).
pub fn run_supervisor_daemon(socket_path: Option<PathBuf>) -> Result<(), String> {
    run_supervisor_daemon_with(socket_path, None)
}

/// Run the daemon, optionally with a caller-supplied worker factory.
///
/// `workers: None` is the shipped path (the executor is built from the config,
/// per pass, as described in [`daemon_tool_sets`]). `Some(factory)` replaces
/// only that construction; every other behaviour — dispatch, approvals, watches,
/// timers, persistence, IPC — is the same code the real daemon runs.
pub fn run_supervisor_daemon_with(
    socket_path: Option<PathBuf>,
    workers: Option<WorkerFactory>,
) -> Result<(), String> {
    // The master switch is checked before anything is taken over: no socket,
    // no store ownership, no pass loop. An explicit config beats a stale
    // `/tmp` socket or an OS unit that still wants to start the daemon — a
    // refused start is the honest answer when the feature is off.
    //
    // A config that cannot be loaded must also refuse: defaulting here would
    // be fail-open — a broken YAML silently starts the daemon with the
    // shipped switch instead of surfacing the error. The shell surfaces config
    // load errors the same way, so both sides of the switch agree.
    let config = aish_config::ConfigLoader::load(None)
        .map_err(|e| format!("config load failed; refusing to start the supervisor daemon: {e}"))?;
    if !config.supervisor_enabled() {
        return Err(
            "supervisor feature is disabled (supervisor.enabled: false); not starting the daemon"
                .to_string(),
        );
    }

    // A daemon must outlive the terminal it may have been started from.
    tty_watchdog::disarm();

    let socket = socket_path.unwrap_or(default_socket_path()?);
    let listener = bind_socket(&socket)?;

    // Restore whatever the last session persisted, then take sole ownership of
    // the store: from here the daemon is the only writer.
    let location = Location::default_file();
    let store = location.open().map_err(|e| format!("store open: {e}"))?;
    let restored = store.try_load().map_err(|e| format!("store load: {e}"))?;
    // Restore whenever there is *anything* to restore. Gating on tickets was a
    // real bug: a board whose tickets had all ended still owns its monitors, its
    // pending approval cards and its conversation, and `Supervisor::new()`
    // silently threw all three away on every restart.
    let worth_restoring = !restored.tickets.is_empty()
        || !restored.watch.is_empty()
        || !restored.decisions.is_empty()
        || !restored.notices.is_empty()
        || !restored.timers.is_empty()
        // The exploration memory is the record of what a person removed and
        // refused. Dropping it would reseed every deleted signal on the next
        // start, which is exactly the restart bug the seeding rewrite fixed.
        || !restored.explore.is_empty()
        || !restored.proactive_state.is_empty()
        || !restored.proactive_log.is_empty();
    let supervisor = if worth_restoring {
        tracing::info!(
            tickets = restored.tickets.len(),
            watch = restored.watch.len(),
            decisions = restored.decisions.len(),
            "supervisor daemon: restored"
        );
        Arc::new(Supervisor::from_persisted(restored))
    } else {
        Arc::new(Supervisor::new())
    };
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));

    // The worker factory needs the config (model, keys, tools); the same env
    // forwarding contract as the PTY daemon applies (keys travel in env, not
    // argv). The config was loaded at the top for the master-switch check.
    // The result card's token budget is process-wide and read on every render,
    // so it is installed once here, before the first card exists. Until the
    // `supervisor:` section grows the field, the value comes from
    // `AISH_CARD_TOKEN_BUDGET` and defaults to `card::CARD_TOKEN_BUDGET`.
    aish_supervisor::card::set_token_budget(aish_supervisor::card::token_budget_from_env() as usize);
    // One budget and one backoff for both re-dispatch paths, installed before
    // the pass loop starts so no worker can be retried under the defaults while
    // the person's own numbers are in the file.
    supervisor.set_retry_policy(aish_supervisor::RetryPolicy::new(
        config.supervisor.max_attempts,
        config.supervisor.retry_backoff_secs,
    ));
    supervisor.set_proactive_policy(aish_shell::board_proactive::effective_proactive_policy(
        &config.supervisor,
    ));
    let work_root = std::env::var("AISH_SUPERVISOR_WORK_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::data_local_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("aish")
                .join("work")
        });
    let _ = std::fs::create_dir_all(&work_root);

    let output_ring: aish_supervisor_exec::WorkerOutput =
        Arc::new(parking_lot::Mutex::new(Default::default()));
    // The structured twin of the line ring: same lifetime, so a View carries
    // the transcript a ticket built across every pass.
    let block_ring: aish_supervisor_exec::WorkerBlocks =
        Arc::new(parking_lot::Mutex::new(Default::default()));
    // The worker's sessions: the executor writes rows here and View responses
    // read them, so both sides hold the same table rather than a copy.
    let sessions = aish_supervisor::session::new_table();
    supervisor.set_sessions(Arc::clone(&sessions));
    // How long a worker may wait for a person's approval before the answer is
    // "no". The same knob as the stall timeout: a question that has sat that
    // long has no answer coming, and holding the worker open for it is worse
    // than refusing the call.
    let approval_waiter: Arc<dyn aish_supervisor::decision::ApprovalSink> =
        Arc::new(SupervisorApprovals {
            supervisor: Arc::clone(&supervisor),
            timeout: config.supervisor.stall_timeout(),
        });
    // Seed the default signals. Keyed on the exploration memory rather than on
    // "is the board empty": an empty board is also what a person leaves behind
    // after removing every signal, and reseeding it would silently undo their
    // edit. From here the board is the single list of what to sample.
    //
    // The plan is the shipped set after the `supervisor.watch` edits, so a
    // changed threshold is applied on every start rather than only when the
    // board is fresh, and an entry the config switched off is removed instead
    // of reseeded.
    let watch_plan = crate::supervisor_watch::plan(&config.supervisor.watch, Some(&work_root));
    for problem in &watch_plan.problems {
        // A bad entry costs one monitor, never the board: the rest of the
        // section still applies.
        tracing::warn!(problem = %problem, "supervisor.watch: entry skipped");
    }
    supervisor.seed_default_watches(&watch_plan);
    // The exploration plugin's policy, converted once. The supervisor crate is a
    // leaf, so the config shape is mapped here rather than there: the pass loop
    // and the View projection then read the same value.
    let plugin = Arc::new(aish_supervisor::ExploreControls::new(explore_policy(
        &config.supervisor.explore,
    )));
    // The worker ladder, discovered once for the whole daemon.
    //
    // Not per pass: discovery walks `PATH` and every fallback directory, and the
    // board reads the result on each frame, so a per-pass probe was a scan per
    // tick — and, worse, a ladder the View projection had no handle on. The
    // consent comes from the same config the pass loop uses, so a roster shown
    // on the panel is exactly what a ticket would be dispatched on.
    //
    // The two rings are handed over here so an external agent's thinking, tool
    // calls and results reach the same ticket window an in-process worker
    // writes: blocks feed the inspector, lines feed the HUD, and both are
    // written from the agent's own event stream as it arrives.
    let agents = Arc::new(
        aish_supervisor::escalate::EscalatingExecutor::probe(Some(work_root.clone()))
            .with_blocks(Arc::clone(&block_ring))
            .with_output(Arc::clone(&output_ring)),
    );
    aish_supervisor_exec::apply_agent_consent(&agents, &config);
    let state = Arc::new(DaemonState {
        supervisor: Arc::clone(&supervisor),
        runtime: Arc::clone(&runtime),
        store: Some(store.clone()),
        output: Arc::clone(&output_ring),
        blocks: Arc::clone(&block_ring),
        explore: Arc::clone(&plugin),
        agents: Arc::clone(&agents),
    });

    // Advertise before the loop, so a client polling for startup finds us.
    // SAFETY: `getuid()` never fails.
    let uid = unsafe { libc::getuid() };
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    aish_supervisor::daemon::write_sidecar(&DaemonInfo {
        socket_path: socket.to_string_lossy().to_string(),
        pid: std::process::id(),
        started_at,
        owner_uid: uid,
        version: PROTOCOL_VERSION,
    });

    // The worker executor lives on its own thread's tokio runtime handle; a
    // multi-thread runtime lets concurrent worker turns block independently.
    let executor_runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;

    // Build the real executor once per pass, from the config, exactly like the
    // in-process supervisor does. (Scripted/fake factories arrive with the
    // test harness.)
    let pass_runtime = Arc::clone(&runtime);
    let pass_state = Arc::clone(&state);
    let pass_store = store.clone();
    let pass_handle = executor_runtime.handle().clone();
    let pass_work_root = work_root.clone();
    // The watch's own handle on the work root: `work_disk` measures the
    // filesystem the workers write into, which is not necessarily `/`.
    let pass_work_root_for_watch = work_root.clone();
    // The watchdog's knobs, copied out of the config before it is moved into
    // the worker factory: the pass loop reads them every tick.
    let pass_supervisor_config = config.supervisor.clone();
    let pass_config = Arc::new(config);
    // One shared output ring for the daemon's lifetime: every pass's executor
    // writes into it, and View responses read the tails out of it. A fresh
    // ring per pass would erase the panel's window history each tick.
    let pass_output = Arc::clone(&output_ring);
    // A second handle on the same ring, for the watchdog: the factory below
    // consumes its own clone.
    let watchdog_output = Arc::clone(&output_ring);
    // Both rings feed the watchdog's stall clock: a worker streaming tool calls
    // may publish blocks without the line ring moving (and vice versa), so
    // observing only one of them reaps a live turn as silent.
    let watchdog_blocks = Arc::clone(&block_ring);
    // The supervisor itself travels with the executor, so a worker can share
    // the handles the supervisor owns (the session generation map) instead of
    // keeping a second copy that would drift.
    let pass_supervisor = Arc::clone(&supervisor);
    // The board's durable memory, opened once and shared with every pass's
    // executor. This is the same file the shell and its panel write through,
    // resolved via `ConfigLoader::config_dir` so `AISH_CONFIG_DIR` applies, so
    // a preference the person typed at the prompt reaches a daemon worker's
    // prompt without any forwarding. A store that cannot be opened means
    // "no standing rules", never a failed pass.
    let pass_memory: Option<aish_supervisor::memory::SharedSupervisorMemory> = {
        let policy = aish_security::load_policy(None);
        let manager = aish_security::SecurityManager::new(policy);
        aish_supervisor::memory::SupervisorMemory::open(
            &aish_config::ConfigLoader::config_dir(),
            manager.secret_scanner().clone(),
        )
        .map(|store| Arc::new(parking_lot::Mutex::new(store)))
        .ok()
    };
    // The approval channel and the session table travel with the executor:
    // every pass builds a new one, and both must outlive it on the daemon's
    // side so a question asked in one pass is still answerable in the next.
    let pass_approvals = Arc::clone(&approval_waiter);
    let pass_sessions = Arc::clone(&sessions);
    // The daemon's handle to the model for autonomous reviews. The base session
    // carries credentials and limits only; `board_review::review` derives a
    // tool-less sub-session from it, so a review can never execute anything. The
    // daemon keeps its own memory block for the prompt: there is no shell
    // dialogue here, and the card plus the board projection is the context.
    //
    // The round is off when the person said `supervisor.autonomy: off` or
    // `supervisor.auto_review: false`: both mean "finished work waits for me".
    let review_enabled = pass_supervisor_config.auto_review
        && !matches!(
            pass_supervisor_config.autonomy,
            aish_config::SupervisorAutonomy::Off
        );
    let mut reviewer = DaemonReview::new(
        Arc::clone(&supervisor),
        Arc::new(aish_supervisor_exec::llm_session_from_config(&pass_config)),
        pass_memory.clone(),
        pass_handle.clone(),
        review_enabled,
    );
    let mut proactive_runner = DaemonProactive::new(
        Arc::clone(&supervisor),
        Arc::new(aish_supervisor_exec::llm_session_from_config(&pass_config)),
        pass_memory.clone(),
        pass_handle.clone(),
    );
    // The ladder is shared, not rebuilt: see `DaemonState.agents`.
    let pass_agents = Arc::clone(&agents);
    // The worker's memory, opened once and shared with every pass's executor.
    // Reopening it per tick would re-read and re-parse `MEMORY.md` every
    // 500 ms for no gain; the store is the same file the interactive session
    // and the panel write through.
    let pass_memory_wiring = daemon_memory_wiring();
    // The real factory: one executor per pass, from the config, so a pass has
    // no cross-tick state to drift. A test's factory replaces this and nothing
    // else (see [`WorkerFactory`]).
    let real_factory: WorkerFactory = Arc::new(move |_sessions, _output, blocks, _generations| {
        let base = Arc::new(aish_supervisor_exec::llm_session_from_config(&pass_config));
        // Build the tool set from the shared builder, exactly as the shell does.
        // Deriving it from this session is what left daemon workers with no
        // tools at all: a fresh `LlmSession` holds none until something
        // registers them, and nothing did.
        //
        // The policy and memory slots are filled from disk so a daemon worker
        // still refuses what the person's security policy forbids and can
        // record and recall memory; PTY, vault and the terminal question box
        // stay empty because a worker has no terminal (it asks through
        // `ask_supervisor` instead).
        let (tools, check_tools) = daemon_tool_sets(&pass_config, pass_memory_wiring.clone());
        // The daemon's one ladder, shared with the View projection. A fresh
        // probe here would be a second answer to "who can run this": the panel
        // could then name a rung the dispatcher does not have (or the reverse),
        // and the consent stored on the roster would be overwritten per pass.
        let agents = Arc::clone(&pass_agents);
        // The configured approval policy travels with every worker, and `auto`
        // gets a real model judge rather than the word-overlap heuristic:
        // "is this action part of the task" is a judgement, and only a judge
        // that sees the ticket's goal can make it. The helper builds the judge
        // for `auto` alone (the only mode that consults one) and answers
        // `ask`/`off` from the mode itself. HIGH asks a person in all three.
        let executor: Arc<dyn aish_supervisor::Executor> = Arc::new(
            aish_supervisor_exec::apply_autonomy(
                aish_supervisor_exec::DetachedExecutor::new(
                    Arc::clone(&base),
                    tools,
                    pass_handle.clone(),
                    Some(pass_work_root.clone()),
                    agents,
                    check_tools,
                    Arc::clone(&pass_output),
                    Some(Arc::clone(&pass_approvals)),
                ),
                &pass_config,
                base,
                pass_handle.clone(),
            )
            .with_sessions(Arc::clone(&pass_sessions))
            // The generation set is the supervisor's, not the executor's: a
            // tool event that arrives *after* its ticket was stopped or
            // accepted must not recreate a session row the board has already
            // retired. Sharing it is the whole fix — the executor keeps no
            // state of its own about which tickets are over, and a stale turn
            // holds a token whose generation no longer matches.
            .with_session_generations(pass_supervisor.session_generations())
            // Children register their stop handles with this runtime, so a
            // `Stop` reaches the process itself and not only a token a blocked
            // child may never poll.
            .with_runtime(Arc::clone(&pass_runtime))
            // The transcript the panel renders: the daemon owns one ring for the
            // process, so a View carries a ticket's blocks across every pass.
            .with_blocks(Arc::clone(blocks))
            .with_worker_memory(pass_memory.clone()),
        );
        executor
    });
    let worker_factory: WorkerFactory = match workers {
        Some(factory) => factory,
        None => real_factory,
    };
    // The daemon's handles, captured once: the pass loop hands them to the
    // factory so a custom worker publishes where the board reads.
    let factory_sessions = Arc::clone(&sessions);
    let factory_output = Arc::clone(&output_ring);
    let factory_blocks = Arc::clone(&block_ring);
    // The third handle is the generation map: a worker's writes are fenced by
    // the generation its turn opened with, so a turn whose ticket was stopped
    // or accepted cannot publish a session row afterwards.
    let factory_generations = supervisor.session_generations();

    let pass_loop = std::thread::spawn(move || loop {
        // Fire due timers first (they may enqueue new Launch effects), then
        // advance once so a freshly fired timer dispatches in the same tick.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        pass_state.supervisor.fire_due_timers(now);
        pass_state.supervisor.fire_due_followups(now);
        // The workers' output is the only sign of life between dispatch and
        // report, so the watchdog's clock is advanced from the shared rings
        // first: a turn that just printed — a line or a structured block —
        // must not be reaped by the same tick. Both rings are observed because
        // an executor may publish to either one alone.
        pass_state.supervisor.observe_output(&watchdog_output);
        pass_state.supervisor.observe_blocks(&watchdog_blocks);
        // The watchdog runs before the pass: a stalled ticket is stopped and
        // relaunched here, and the same tick dispatches the relaunch instead of
        // making the person wait another 500 ms.
        let reaped = pass_state.supervisor.reap_stalled(
            now,
            pass_supervisor_config.stall_timeout(),
            pass_supervisor_config.max_attempts,
        );
        if !reaped.is_empty() {
            tracing::warn!(tickets = ?reaped, "supervisor daemon: reaped stalled tickets");
        }
        // Sampler inputs: exactly what the board says to watch. The defaults
        // were seeded once at startup, so the board is the single list — a
        // watch a person removed does not come back, and an approved threshold
        // is the one measured (a per-tick merge of "defaults + board" would
        // sample the same id twice with two different limits).
        let watches = pass_state.supervisor.watch();
        let specs: Vec<_> = watches.iter().map(|item| item.spec()).collect();
        let failure = pass_state.supervisor.command_failure_percent();
        let failure_percent = || failure;
        let proactive = pass_state.supervisor.proactive_policy();
        let active_mode = proactive.mode == aish_supervisor::proactive::ProactiveMode::Active;
        let pass = crate::supervisor_watch::Pass {
            failure_percent: &failure_percent,
            work_root: Some(pass_work_root_for_watch.clone()),
            specs,
            existing: &watches,
        };
        crate::supervisor_watch::publish_if_due(&pass, |samples| {
            for breach in pass_state.supervisor.apply_watch_samples(samples) {
                let signal =
                    aish_supervisor::proactive::ProactiveSignal::watch_breach(&breach, now);
                if active_mode {
                    // Active mode owns watch decisions. If `categories.watch` is
                    // disabled the gate logs CategoryDisabled and no notice is
                    // posted, so the /settings toggle really silences alerts.
                    pass_state.supervisor.observe_proactive_signal(signal);
                } else {
                    // Legacy/shadow keep the existing CHAT path: the board never
                    // opens a ticket by itself, because a machine turning busy
                    // is not a person asking for work.
                    pass_state.supervisor.note_board(breach.message());
                    pass_state.supervisor.note_watch(&breach.id, "已提醒");
                    pass_state.supervisor.observe_proactive_signal(signal);
                }
            }
        });
        // Autonomous exploration runs after the sampling pass, on the readings
        // that pass just folded in, and only ever raises a card: the monitor it
        // describes does not exist until a person approves it. A disabled policy
        // returns immediately, so the switch costs one comparison per tick.
        if let Some(decision) = pass_state.supervisor.explore(&plugin.policy(), now) {
            tracing::info!(
                decision = %decision,
                "supervisor daemon: proposed a monitor from the exploration plugin"
            );
        }
        pass_state.runtime.pass_detached(worker_factory(
            &factory_sessions,
            &factory_output,
            &factory_blocks,
            &factory_generations,
        ));
        // Then the autonomous review round. It runs after the dispatch pass so a
        // card that just landed is looked at in the same tick, and it is the
        // daemon's own round — not the panel's — because the daemon is the
        // process that owns the tickets: with no board open, a `ready` card used
        // to sit on `person/review` forever. At most one round is in flight and
        // at most one card is taken per pass (see [`DaemonReview`]).
        reviewer.tick(now);
        proactive_runner.tick(now);
        pass_state.supervisor.flush_proactive_digest(now);
        if let Err(error) = pass_state.supervisor.save(&pass_store) {
            tracing::error!(%error, "supervisor daemon: periodic save failed");
        }
        std::thread::sleep(PASS_TICK);
    });

    tracing::info!(socket = %socket.display(), "supervisor daemon: serving");
    serve_forever(listener, state);

    // Clean shutdown: stop the pass loop, persist, remove the socket.
    // The pass thread is parked in a 500 ms sleep; a restart of the daemon
    // rebuilds everything from the store, so a leaked final pass is harmless.
    let _ = pass_loop;
    let saved = supervisor.save(&store);
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(aish_supervisor::daemon::sidecar_path());
    tracing::info!("supervisor daemon: stopped");
    saved.map_err(|e| format!("supervisor store save: {e}"))
}

/// Build a factory that plays a scripted worker from a JSON-lines file.
///
/// One turn per line, in order:
///
/// ```json
/// {"report":"ready","summary":"did the thing","tools":[{"name":"bash","target":"cargo test","ok":true}],"context":42}
/// {"report":"waiting","question":"which branch?"}
/// ```
///
/// `report` is `ready|waiting|failed|dropped|progress`, `tools` and `context`
/// are optional, and a `delay_ms` makes a turn observable while it runs. The
/// script is read once, at daemon start, so a missing or malformed line is a
/// startup failure with the line number in it rather than a mysterious stall.
///
/// This exists so an end-to-end test can drive the *real* daemon — socket,
/// store, pass loop, approvals, monitors — with a deterministic worker. It is
/// reachable only through the hidden `--supervisor-script` flag.
pub fn scripted_workers(path: &str) -> WorkerFactory {
    let script = match load_scripted(path) {
        Ok(turns) => aish_supervisor::scripted::Script::new(turns),
        Err(err) => {
            // A daemon that cannot load its script must not pretend to work:
            // exit through the normal path with the reason on stderr.
            eprintln!("supervisor script {path}: {err}");
            std::process::exit(2);
        }
    };
    Arc::new(
        move |sessions: &aish_supervisor::session::SessionTable,
              output: &aish_supervisor_exec::WorkerOutput,
              blocks: &aish_supervisor_exec::WorkerBlocks,
              generations: &aish_supervisor::session::GenerationSet| {
            // The scripted worker is fenced like a real one: a turn whose
            // ticket was stopped or accepted must not publish a session row
            // afterwards, and the harness should obey the invariant production
            // does rather than document a difference.
            Arc::new(
                aish_supervisor::scripted::ScriptedExecutor::new(
                    script.clone(),
                    Arc::clone(sessions),
                    Arc::clone(output),
                )
                .with_session_generations(Arc::clone(generations))
                .with_blocks(Arc::clone(blocks)),
            ) as Arc<dyn aish_supervisor::Executor>
        },
    )
}

/// The `BlockKind` a script names.
///
/// Scripts are hand-written JSON, where `"kind":"thinking"` reads better than
/// the internally tagged `{"kind":"thinking"}` object the typed wire uses, so
/// both shapes are accepted.
fn parse_block_kind(value: serde_json::Value, line: usize) -> Result<aish_core::BlockKind, String> {
    if let serde_json::Value::String(name) = &value {
        return match name.as_str() {
            "text" => Ok(aish_core::BlockKind::Text),
            "user" => Ok(aish_core::BlockKind::User),
            "thinking" => Ok(aish_core::BlockKind::Thinking),
            "tool_call" => Ok(aish_core::BlockKind::ToolCall),
            "tool_result" => Ok(aish_core::BlockKind::ToolResult),
            "status" => Ok(aish_core::BlockKind::Status),
            other => Err(format!("line {line}: unknown block kind {other:?}")),
        };
    }
    serde_json::from_value(value).map_err(|e| format!("line {line}: bad block kind: {e}"))
}

/// Read a scripted-worker file into turns.
fn load_scripted(path: &str) -> Result<Vec<aish_supervisor::scripted::ScriptedTurn>, String> {
    use aish_supervisor::scripted::ScriptedTurn;

    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut turns = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("line {}: {e}", index + 1))?;
        let report = value
            .get("report")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("line {}: missing report", index + 1))?;
        let mut turn = match report {
            "ready" => ScriptedTurn::ready(
                value
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
            ),
            "waiting" => ScriptedTurn::waiting(
                value
                    .get("question")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
            ),
            "failed" => ScriptedTurn::failed(
                value
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
            ),
            other => {
                return Err(format!(
                    "line {}: unknown report {other:?} (ready|waiting|failed)",
                    index + 1
                ))
            }
        };
        if let Some(tools) = value.get("tools").and_then(|v| v.as_array()) {
            for tool in tools {
                let name = tool
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {}: tool without name", index + 1))?;
                let target = tool
                    .get("target")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let ok = tool.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                turn = turn.with_tool(name, target, ok, (index + 1) as u64);
            }
        }
        if let Some(context) = value.get("context").and_then(|v| v.as_u64()) {
            turn = turn.with_context(context, (index + 1) as u64);
        }
        // Structured blocks, in order. Two shapes so a script can exercise
        // both wire events: `{"block": {...}}` sends a finished block (the
        // inner object is a serialised `OutputBlock`), `{"delta": {...}}`
        // sends a coalesced delta.
        if let Some(blocks) = value.get("blocks").and_then(|v| v.as_array()) {
            for entry in blocks {
                let at = (index + 1) as u64;
                if let Some(block) = entry.get("block") {
                    let mut block: aish_core::OutputBlock =
                        serde_json::from_value(block.clone())
                            .map_err(|e| format!("line {}: bad block: {e}", index + 1))?;
                    if block.at == 0 {
                        block.at = at;
                    }
                    turn = turn.with_block(block);
                    continue;
                }
                if let Some(delta) = entry.get("delta") {
                    let kind = parse_block_kind(
                        delta.get("kind").cloned().unwrap_or_default(),
                        index + 1,
                    )?;
                    let replace = delta
                        .get("replace")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let text = delta
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    turn = turn.with_delta(kind, replace, text);
                    continue;
                }
                return Err(format!(
                    "line {}: a block entry needs \"block\" or \"delta\"",
                    index + 1
                ));
            }
        }
        if let Some(delay) = value.get("delay_ms").and_then(|v| v.as_u64()) {
            turn = turn.after(std::time::Duration::from_millis(delay));
        }
        turns.push(turn);
    }
    if turns.is_empty() {
        return Err("the script has no turns".to_string());
    }
    Ok(turns)
}

/// The reply channel of one review round in flight.
type ReviewResult = Result<ReviewReply, String>;

/// One review round waiting on the model: the card it is about and its answer.
type InflightReview = (ReviewEvent, std::sync::mpsc::Receiver<ReviewResult>);

/// Read the bounded durable-memory block shared by the control-plane roles.
fn memory_block(memory: &Option<aish_supervisor::memory::SharedSupervisorMemory>) -> String {
    memory_block_for(memory, None)
}

/// The memory block with entries mentioning `hint` (the current watch
/// subject) kept ahead of the rest, so a long watch binding fits the budget.
fn memory_block_for(
    memory: &Option<aish_supervisor::memory::SharedSupervisorMemory>,
    hint: Option<&str>,
) -> String {
    let Some(memory) = memory else {
        return String::new();
    };
    aish_supervisor::memory::context_block_reloaded_with_hint(
        memory,
        aish_supervisor::memory::CONTEXT_BLOCK_BYTES,
        hint,
    )
}

/// How long a review that never reached a verdict waits before it is tried again.
///
/// A round that failed on the provider is not a judgement on the card, so its
/// reservation is refunded and a later pass retries it. Retrying on the very
/// next tick would hammer a provider that is down — one daemon, one card, 2 Hz —
/// so the retry is spaced out. A verdict, by contrast, is never retried: the
/// ledger keeps its key.
const CONTROL_PLANE_RETRY_SECS: u64 = 30;

/// The daemon's autonomous review round.
///
/// The panel used to be the only thing that reviewed finished cards, so a ticket
/// that reported `ready` with no board open sat on `person/review` forever: the
/// work was done, the ticket never ended, and nothing was handed back. The
/// daemon owns the tickets, so it owns the round — it projects the board, picks
/// at most one reviewable card per pass, and runs the same
/// [`aish_shell::board_review`] policy the panel does (one prompt, one parser,
/// one budget, one acceptance check) against a model session built from the same
/// config the workers use. There is no second copy of the decision.
///
/// Four properties keep it from running away:
///
/// * one card per pass, and at most one round in flight at a time, so a slow
///   provider cannot stack review calls behind each other;
/// * the ledger's per-ticket, per-session and per-generation caps — the panel's
///   own numbers, not a daemon-specific copy;
/// * the ledger lives on this (the pass) thread, so a card already judged can
///   never buy a second round from this daemon;
/// * a round that never reached a verdict is refunded, so one provider outage
///   does not look like "the board reviewed everything it may".
///
/// The sink is the supervisor itself: accepting ends the ticket and releases its
/// dependents, handing back is a `say` on the same ticket, and a follow-up plan
/// is registered on the ticket's thread. CHAT lines are posted as durable
/// notices, because a verdict is board history and has to survive a restart. The
/// daemon has no local dialogue and no shell memory sink, which is exactly what
/// the review prompt's "may be empty" sections are for.
struct DaemonReview {
    supervisor: Arc<Supervisor>,
    /// The model session every round derives from: credentials and limits only,
    /// never tools (a review that could execute would be a second worker).
    base: Arc<aish_llm::LlmSession>,
    /// The durable memory block a round may read, when the store opened.
    memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    /// The daemon's tokio runtime, where the model call runs.
    handle: tokio::runtime::Handle,
    /// What this daemon has reviewed, and what it may still review.
    ledger: ReviewLedger,
    /// The round on the reactor, if any.
    inflight: Option<InflightReview>,
    /// When a round that never reached a verdict may be tried again.
    ///
    /// Zero means "no failed round is waiting"; a small clock instead of a flag
    /// because the refunded card is still reserved by nothing, and a provider
    /// that is down must not be hit every 500 ms.
    retry_at: u64,
    /// Whether the spent allowance has been reported once, so a 2 Hz pass does
    /// not repeat the line every tick.
    budget_reported: bool,
}

impl DaemonReview {
    /// A reviewer over `supervisor`, using `base` for the model call.
    fn new(
        supervisor: Arc<Supervisor>,
        base: Arc<aish_llm::LlmSession>,
        memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
        handle: tokio::runtime::Handle,
        enabled: bool,
    ) -> Self {
        Self {
            supervisor,
            base,
            memory,
            handle,
            ledger: ReviewLedger::with_enabled(enabled),
            inflight: None,
            retry_at: 0,
            budget_reported: false,
        }
    }

    /// Advance the round by one step: install a finished verdict, start the next
    /// card, or report the spent allowance — never more than one of those.
    fn tick(&mut self, now: u64) {
        if !self.ledger.budget().enabled {
            return;
        }
        // A finished round is installed before a new one may start, so the
        // tickets it released are visible to the same tick's next pass.
        if self.settle(now) {
            return;
        }
        // A card whose round failed is still on the board; the backoff keeps a
        // provider outage from turning into a model call every 500 ms. The
        // ledger already refunded the reservation, so nothing is lost by
        // waiting.
        if self.retry_at > now {
            return;
        }
        let view = self.supervisor.view();
        match self.ledger.next(&view, now) {
            Some(event) => self.start(&event, &view),
            None => self.report_exhaustion(&view),
        }
    }

    /// Install the round that finished, if one did.
    ///
    /// Returns `true` when a round is or was in flight, which is the caller's
    /// "do not start another card this pass" signal.
    fn settle(&mut self, now: u64) -> bool {
        let outcome = match self.inflight.as_ref() {
            None => return false,
            Some((_, rx)) => match rx.try_recv() {
                Ok(outcome) => outcome,
                // Still waiting on the model: one round at a time.
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("复盘轮中断".to_string()),
            },
        };
        let Some((event, _)) = self.inflight.take() else {
            return true;
        };
        match outcome {
            Ok(reply) => self.install(&event, &reply),
            Err(error) => {
                // The model failing is not a judgement on the card, so the
                // reservation goes back and a later pass can try again after
                // the backoff.
                self.ledger.refund(&event);
                self.retry_at = now.saturating_add(CONTROL_PLANE_RETRY_SECS);
                self.supervisor
                    .note_ticket(&event.ticket, format!("▲ 复盘未完成：{error}"));
            }
        }
        true
    }

    /// Carry out one verdict through the supervisor itself.
    fn install(&mut self, event: &ReviewEvent, reply: &ReviewReply) {
        let sink = DaemonSink {
            supervisor: Arc::clone(&self.supervisor),
        };
        // Read before the verdict: accepting retires the session row, and the
        // card's artifact paths live on that row.
        let artifacts: Vec<String> = self
            .supervisor
            .sessions_overview()
            .into_iter()
            .find(|session| session.id == event.ticket)
            .and_then(|session| session.card)
            .map(|card| card.artifacts)
            .unwrap_or_default();
        let outcome = board_review::apply(event, reply, &sink, &mut self.ledger);
        let accepted = outcome.accepted;
        if accepted {
            if let Some(memory) = &self.memory {
                let summary = aish_supervisor::card::ResultCard::chat_headline(&event.card, 180);
                let line = format!("accepted: {} — {summary}", event.title);
                let mut store = memory.lock();
                if let Err(error) = store.remember(
                    aish_supervisor::memory::MemoryKind::Task,
                    &line,
                    aish_supervisor::memory::MemorySource::Event,
                    None,
                    Some(event.thread.as_str()),
                ) {
                    tracing::debug!(%error, "supervisor daemon: task memory write failed");
                }
            }
        }
        for line in aish_shell::app::review_lines(outcome.lines, accepted, &artifacts) {
            self.supervisor.note_ticket(&event.ticket, line);
        }
        let verdict = if outcome.accepted {
            "accepted"
        } else if outcome.returned {
            "returned"
        } else {
            "no_action"
        };
        self.supervisor.observe_proactive_signal(
            aish_supervisor::proactive::ProactiveSignal::review_verdict(
                &event.ticket,
                verdict,
                true,
                aish_supervisor::now_secs(),
            ),
        );
        if outcome.accepted || outcome.returned {
            tracing::info!(
                ticket = %event.ticket,
                accepted = outcome.accepted,
                returned = outcome.returned,
                created = outcome.created.len(),
                "supervisor daemon: autonomous review settled a card"
            );
        }
    }

    /// Start one round on the reactor.
    ///
    /// The prompt material is assembled here, on the pass thread, from one
    /// projection; the future owns only that snapshot and the worker session's
    /// credential clone. Tools are not part of it: `board_review::review` builds
    /// a tool-less sub-session and refuses one that has any.
    fn start(&mut self, event: &ReviewEvent, view: &View) {
        let memory = self.memory_block();
        let watches = self.supervisor.watch();
        let sessions = self.supervisor.sessions_overview();
        let view = view.clone();
        let base = Arc::clone(&self.base);
        let event_for_task = event.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.inflight = Some((event.clone(), rx));
        self.handle.spawn(async move {
            // The daemon keeps no interactive dialogue, so there is no
            // history to send: the card, the agenda, the monitor readings and
            // memory are the whole context, by design.
            let reply = board_review::review(
                &base,
                &event_for_task,
                &[],
                &view,
                &watches,
                &sessions,
                &memory,
            )
            .await;
            let _ = tx.send(reply);
        });
    }

    /// Settle the cards the spent review allowance left on the board.
    ///
    /// A card is a *result*: the worker produced something and the round that
    /// would judge it no longer exists. Two kinds, and they are not the same
    /// thing:
    ///
    /// * a **budget-notice** card (`out of turn budget …`) carries no result at
    ///   all — the round narrowed and re-ran it as far as its own budgets allow,
    ///   so parking it on a person asks them to press retry on a deadlock. It is
    ///   closed here, exactly as the panel closes it;
    /// * a **real result** is *delivered*: the ticket is accepted (a card that is
    ///   not in the review stage — a failure handed to a person — is stopped
    ///   instead) and CHAT says what came back, the report's own first line plus
    ///   the paths its tools named.
    ///
    /// Either way the board stops asking. The old line — "复盘轮次已用尽…留给你
    /// 确认" — named no content and asked the person to re-read work the board
    /// already held, so it is gone; the summary line below says how many cards
    /// were settled instead.
    fn report_exhaustion(&mut self, view: &View) {
        if !self.ledger.exhausted() || self.budget_reported {
            return;
        }
        let pending = aish_shell::app::deliverable_on_exhaustion(&self.ledger, view);
        if pending.is_empty() {
            return;
        }
        // Read before the verdict retires the row: the card's artifact paths
        // live on the session projection, not on the review event.
        let artifacts: std::collections::HashMap<String, Vec<String>> = self
            .supervisor
            .sessions_overview()
            .into_iter()
            .filter_map(|session| {
                let card = session.card?;
                (!card.artifacts.is_empty()).then_some((session.id, card.artifacts))
            })
            .collect();
        let mut delivered = 0usize;
        let mut settled = true;
        for event in pending {
            if event.card_is_budget_notice() {
                match aish_supervisor::Supervisor::stop(&self.supervisor, &event.ticket) {
                    Ok(()) => {
                        delivered += 1;
                        self.supervisor.note_ticket(
                            &event.ticket,
                            format!(
                                "✗ {} 在轮次预算内两次未达成验收标准，已自动结束（卡片仍在，可复核后重开）",
                                event.title
                            ),
                        );
                    }
                    Err(refusal) => {
                        settled = false;
                        self.supervisor.note_ticket(
                            &event.ticket,
                            format!("▲ {} 自动结束失败：{}", event.title, refusal),
                        );
                    }
                }
                continue;
            }
            let outcome = match aish_supervisor::Supervisor::accept(&self.supervisor, &event.ticket)
            {
                Ok(()) => Ok(()),
                Err(_) => aish_supervisor::Supervisor::stop(&self.supervisor, &event.ticket),
            };
            match outcome {
                Ok(()) => {
                    delivered += 1;
                    let paths = artifacts.get(&event.ticket).cloned().unwrap_or_default();
                    self.supervisor.note_ticket(
                        &event.ticket,
                        aish_shell::app::delivered_line(&event.title, &event.card, &paths),
                    );
                }
                Err(refusal) => {
                    settled = false;
                    self.supervisor.note_ticket(
                        &event.ticket,
                        format!("▲ {} 自动收尾失败：{}", event.title, refusal),
                    );
                }
            }
        }
        if delivered > 0 {
            self.supervisor
                .note_board(aish_shell::app::delivered_summary_line(delivered));
        }
        // Report once the board is actually settled; a transient failure retries
        // on the next pass instead of going silent.
        self.budget_reported = settled;
    }

    /// The durable memory block a round may read.
    fn memory_block(&self) -> String {
        memory_block(&self.memory)
    }
}

/// The daemon's slow proactive planner.
///
/// Mirrors [`DaemonReview`]: at most one model call is in flight, a failure
/// removes the pending signal and pauses new calls for a short backoff, and the
/// model call runs on the tokio runtime without blocking the 500 ms pass loop.
/// The prompt is built in `aish_shell::board_proactive` from a snapshot taken
/// on the pass thread; the supervisor itself owns every state change.
struct DaemonProactive {
    supervisor: Arc<Supervisor>,
    base: Arc<aish_llm::LlmSession>,
    memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    handle: tokio::runtime::Handle,
    inflight: Option<(
        String,
        std::sync::mpsc::Receiver<Result<aish_supervisor::proactive::ProactiveReply, String>>,
    )>,
    retry_at: u64,
}

impl DaemonProactive {
    fn new(
        supervisor: Arc<Supervisor>,
        base: Arc<aish_llm::LlmSession>,
        memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            supervisor,
            base,
            memory,
            handle,
            inflight: None,
            retry_at: 0,
        }
    }

    fn tick(&mut self, now: u64) {
        if self.settle(now) {
            return;
        }
        if self.retry_at > now {
            return;
        }
        let Some((signal, policy)) = self.supervisor.begin_proactive_candidate() else {
            return;
        };
        let view = self.supervisor.view();
        let watches = self.supervisor.watch();
        let sessions = self.supervisor.sessions_overview();
        let memory = memory_block_for(&self.memory, Some(&signal.subject));
        let proactive_state = self.supervisor.proactive_state();
        let recent_log = self.supervisor.proactive_log();
        let base = Arc::clone(&self.base);
        let signal_id = signal.id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.inflight = Some((signal_id, rx));
        self.handle.spawn(async move {
            let context = aish_shell::board_proactive::ProactiveHostContext {
                state: proactive_state,
                recent_log,
                now,
            };
            let reply = aish_shell::board_proactive::plan(
                &base,
                &signal,
                &policy,
                &context,
                &[],
                &view,
                &watches,
                &sessions,
                &memory,
            )
            .await;
            let _ = tx.send(reply);
        });
    }

    fn settle(&mut self, now: u64) -> bool {
        let outcome = match self.inflight.as_ref() {
            None => return false,
            Some((_, rx)) => match rx.try_recv() {
                Ok(outcome) => outcome,
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("proactive round interrupted".to_string())
                }
            },
        };
        let Some((signal_id, _)) = self.inflight.take() else {
            return true;
        };
        match outcome {
            Ok(reply) => {
                let outcome = self.supervisor.apply_proactive_reply(&signal_id, &reply);
                if !matches!(
                    outcome,
                    aish_supervisor::proactive::ProactiveOutcome::Refused(_)
                ) {
                    if let Some(memory) = &self.memory {
                        let written = aish_supervisor::memory::store_drafts(
                            memory,
                            &reply.remember,
                            aish_supervisor::memory::MemorySource::Planner,
                            None,
                            Some(signal_id.as_str()),
                        );
                        if written > 0 {
                            tracing::info!(written, "supervisor daemon: stored proactive memories");
                        }
                    }
                }
                tracing::info!(
                    signal = %signal_id,
                    ?outcome,
                    "supervisor daemon: proactive slow judge settled"
                );
            }
            Err(error) => {
                self.supervisor.fail_proactive_candidate(&signal_id, &error);
                self.retry_at = now.saturating_add(CONTROL_PLANE_RETRY_SECS);
                tracing::warn!(%error, "supervisor daemon: proactive slow judge failed");
            }
        }
        true
    }
}

/// The daemon's review sink: the supervisor's own commands.
///
/// Not an IPC client — the daemon *is* the process that owns the tickets, so a
/// verdict goes straight into the state machine. Same three commands the panel
/// sends over the socket, which is what makes a verdict mean one thing whichever
/// front end reached it.
struct DaemonSink {
    supervisor: Arc<Supervisor>,
}

impl ReviewSink for DaemonSink {
    fn accept(&self, ticket: &str) -> Result<(), String> {
        // Fully qualified, exactly as the in-process impl: the inherent method
        // is what ends the ticket and releases its dependents.
        aish_supervisor::Supervisor::accept(&self.supervisor, ticket)
            .map_err(|refusal| refusal.to_string())
    }

    fn send_back(&self, ticket: &str, text: &str) -> Result<(), String> {
        aish_supervisor::Supervisor::say(&self.supervisor, ticket, text)
            .map_err(|refusal| refusal.to_string())
    }

    fn plan(
        &self,
        thread: &str,
        goal: &str,
        steps: &[aish_supervisor::PlanStep],
    ) -> Result<Vec<String>, String> {
        let thread = aish_supervisor::domain::ThreadKey(thread.to_owned());
        Ok(aish_supervisor::Supervisor::accept_plan(
            &self.supervisor,
            &thread,
            goal,
            steps,
        ))
    }

    fn accept_review(
        &self,
        event: &aish_shell::board_review::ReviewEvent,
        card_acceptance: Vec<String>,
    ) -> Result<(), String> {
        self.supervisor
            .accept_review_with_criteria(
                &event.ticket,
                &event.card,
                event.card_truncated,
                &event.acceptance,
                card_acceptance,
            )
            .map_err(|refusal| refusal.to_string())
    }
}

/// The exploration plugin's policy, from the config section.
///
/// The supervisor crate is a leaf and must not read config, so this is the one
/// place the config shape becomes the crate's own vocabulary. Every field is
/// converted explicitly rather than by a `From` impl so a new config key has to
/// be considered here instead of silently keeping a stale default.
fn explore_policy(config: &aish_config::SupervisorExploreConfig) -> aish_supervisor::ExplorePolicy {
    aish_supervisor::ExplorePolicy {
        enabled: config.enabled,
        interval_secs: config.interval_secs,
        max_pending: config.max_pending,
        recurrences: config.recurrences,
        margin_percent: f64::from(config.margin_percent.min(50)),
        remember_refusals: config.remember_refusals,
    }
}

/// The memory wiring a daemon worker turn runs with.
///
/// Built once per daemon and cloned into every pass's slots: the store is the
/// same `MEMORY.md` the interactive session and the panel write through, and
/// reopening it per tick would re-read and re-parse the file every 500 ms for
/// no gain.
///
/// The file is resolved by `MemoryManager::default_path`, which goes through
/// `ConfigLoader::config_dir`, so `AISH_CONFIG_DIR` applies and an isolated
/// profile never touches the real one. A file that cannot be opened degrades to
/// "memory unavailable" — the same best-effort behaviour the shell has — rather
/// than failing the pass. The scanner comes from the policy on disk so a secret
/// the model chose to remember is redacted on the way in and out.
fn daemon_memory_wiring() -> aish_tools::MemoryWiring {
    let policy = aish_security::load_policy(None);
    let scanner = aish_security::SecurityManager::new(policy)
        .secret_scanner()
        .clone();
    let memory: aish_memory::SharedMemoryManager = Arc::new(std::sync::Mutex::new(
        aish_memory::MemoryManager::new(aish_memory::MemoryManager::default_path()).ok(),
    ));
    aish_tools::MemoryWiring {
        mm: memory,
        // The daemon has no interactive session, so there is no session UUID
        // or host to stamp on an entry; both are optional provenance.
        session_uuid: None,
        audit_host: None,
        scanner: Some(scanner),
    }
}

/// The tool sets one daemon worker turn runs with.
///
/// The policy slot is filled from disk so a daemon worker still refuses what the
/// person's security policy forbids; PTY, vault and the terminal question box
/// stay empty because a worker has no terminal (it asks through
/// `ask_supervisor` instead).
///
/// The memory slot is filled too: a delegated ticket must be able to record a
/// fact, read the ones the person already recorded, and forget a stale one,
/// through the same `MEMORY.md` the interactive session writes.
fn daemon_tool_sets(
    config: &aish_config::ConfigModel,
    memory: aish_tools::MemoryWiring,
) -> (
    Arc<Vec<Arc<dyn aish_llm::Tool>>>,
    Arc<Vec<Arc<dyn aish_llm::Tool>>>,
) {
    let slots = aish_tools::build::ToolSlots {
        policy: Some(Arc::new(std::sync::Mutex::new(Some(
            aish_security::load_policy(None),
        )))),
        memory: Some(memory),
        ..aish_tools::build::ToolSlots::default()
    };
    let build = |profile| -> Arc<Vec<Arc<dyn aish_llm::Tool>>> {
        Arc::new(
            aish_tools::build::build_tools(config, &slots, profile)
                .into_iter()
                .map(Arc::from)
                .collect(),
        )
    };
    (
        build(aish_tools::build::ToolProfile::Worker),
        build(aish_tools::build::ToolProfile::Check),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The environment every test here runs in.
    ///
    /// `daemon_tool_sets` reads the security policy and opens `MEMORY.md` at
    /// paths resolved from the environment, so each test points the environment
    /// at a temp tree first. Without this, a test would seed the developer's
    /// real `security_policy.yaml` and `MEMORY.md`.
    ///
    /// Field order is load-bearing: the sandbox restores the environment on
    /// drop and the lock is released after it, so no other test can observe the
    /// temp tree's paths after they are gone.
    struct Sandboxed {
        _sandbox: crate::test_env::ConfigSandbox,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Sandboxed {
        fn config_dir(&self) -> std::path::PathBuf {
            self._sandbox.config_dir()
        }
    }

    fn sandbox() -> Sandboxed {
        let guard = crate::test_env::lock();
        let sandbox = crate::test_env::ConfigSandbox::new();
        Sandboxed {
            _sandbox: sandbox,
            _guard: guard,
        }
    }

    /// The daemon's tool sets, built the way the pass factory builds them.
    fn tool_sets(
        config: &aish_config::ConfigModel,
    ) -> (
        Arc<Vec<Arc<dyn aish_llm::Tool>>>,
        Arc<Vec<Arc<dyn aish_llm::Tool>>>,
    ) {
        daemon_tool_sets(config, daemon_memory_wiring())
    }

    /// The daemon-mode regression: a worker whose tool set came from a fresh
    /// `LlmSession` had no tools at all, so every delegated task could only
    /// talk. The worker set must contain the tools that do work.
    #[test]
    fn daemon_workers_get_real_tools() {
        let _env = sandbox();
        let config = aish_config::ConfigModel::default();
        let (worker, _) = tool_sets(&config);
        let names: Vec<&str> = worker.iter().map(|tool| tool.name()).collect();
        for expected in [
            "bash",
            "read_file",
            "write_file",
            "edit_file",
            "grep",
            "memory",
        ] {
            assert!(
                names.contains(&expected),
                "{expected} missing from {names:?}"
            );
        }
    }

    /// A worker with no memory tool would have to guess what the person already
    /// told the shell, and its own answer would evaporate with the ticket. The
    /// slot must be filled, and the store must be the one
    /// `AISH_CONFIG_DIR` names — the same file the interactive session writes.
    #[test]
    fn daemon_worker_memory_is_wired_to_the_configured_store() {
        let env = sandbox();
        let config = aish_config::ConfigModel::default();
        let (worker, _) = tool_sets(&config);
        assert!(
            worker.iter().any(|tool| tool.name() == "memory"),
            "a daemon worker must be able to record and recall memory"
        );
        // Opening the manager creates the file with just a header. Its presence
        // under the sandbox proves the path came from `AISH_CONFIG_DIR` and
        // that the wiring did open a store rather than silently degrade.
        assert!(
            env.config_dir().join("MEMORY.md").is_file(),
            "memory must resolve inside the configured directory"
        );
    }

    /// A check may look at files and rerun tests/read-only git checks, but must
    /// not get edit tools or remember something as evidence for itself.
    #[test]
    fn daemon_checks_get_no_memory_tool() {
        let _env = sandbox();
        let config = aish_config::ConfigModel::default();
        let (_, check) = tool_sets(&config);
        assert!(!check.iter().any(|tool| tool.name() == "memory"));
    }

    /// A check cannot edit files; its only command tool accepts test runners
    /// and read-only git commands.
    #[test]
    fn daemon_checks_are_read_only() {
        let _env = sandbox();
        let config = aish_config::ConfigModel::default();
        let (_, check) = tool_sets(&config);
        let mut names: Vec<&str> = check.iter().map(|tool| tool.name()).collect();
        names.sort();
        assert_eq!(names, vec!["glob", "grep", "read_file", "run_check"]);
    }

    /// A worker has no terminal, so the interactive question box must not be
    /// offered: calling it would block a background thread forever.
    #[test]
    fn daemon_workers_do_not_get_the_terminal_question_box() {
        let _env = sandbox();
        let config = aish_config::ConfigModel::default();
        let (worker, _) = tool_sets(&config);
        assert!(!worker.iter().any(|tool| tool.name() == "ask_user"));
    }

    /// The off switch is the one thing a person is most likely to set, so it has
    /// to survive the config-to-crate boundary: `enabled: false` must reach the
    /// policy the pass loop uses.
    #[test]
    fn the_explore_off_switch_reaches_the_policy() {
        let disabled = aish_config::SupervisorExploreConfig::off();
        assert!(!explore_policy(&disabled).enabled);

        let enabled = aish_config::SupervisorExploreConfig::default();
        assert!(explore_policy(&enabled).enabled);
    }

    /// Every knob is mapped field by field; a knob that is silently dropped
    /// would make the config file a lie.
    #[test]
    fn every_explore_knob_is_mapped() {
        let config = aish_config::SupervisorExploreConfig {
            enabled: true,
            interval_secs: 42,
            max_pending: 3,
            recurrences: 5,
            margin_percent: 7,
            remember_refusals: false,
        };
        let policy = explore_policy(&config);
        assert!(policy.enabled);
        assert_eq!(policy.interval_secs, 42);
        assert_eq!(policy.max_pending, 3);
        assert_eq!(policy.recurrences, 5);
        assert!((policy.margin_percent - 7.0).abs() < f64::EPSILON);
        assert!(!policy.remember_refusals);
    }

    /// The margin is capped where the policy caps it, so a config cannot widen
    /// the band past the point where "approaching" means nothing.
    #[test]
    fn an_absurd_margin_is_clamped_to_the_policy_ceiling() {
        let config = aish_config::SupervisorExploreConfig {
            margin_percent: 255,
            ..aish_config::SupervisorExploreConfig::default()
        };
        assert_eq!(explore_policy(&config).margin_percent, 50.0);
    }
}
