//! The resident supervisor daemon entry point (`aish --supervisor-daemon`).
//!
//! Owns the one [`Supervisor`], the one [`Store`], and the worker factory; a
//! 500 ms pass loop drives dispatch, and an accept loop serves the IPC
//! protocol ([`aish_supervisor::daemon`]). See docs/supervisor-daemon.md.

use crate::tty_watchdog;
use aish_supervisor::daemon::{
    bind_socket, default_socket_path, serve_forever, DaemonInfo, DaemonState, PROTOCOL_VERSION,
};
use aish_supervisor::store::Location;
use aish_supervisor::{Runtime, Supervisor};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often the daemon advances the supervisor and serves pending effects.
const PASS_TICK: Duration = Duration::from_millis(500);

/// Run the daemon until a `Shutdown` request arrives.
///
/// `socket_path` overrides the default location (tests use a tempdir).
pub fn run_supervisor_daemon(socket_path: Option<PathBuf>) -> Result<(), String> {
    // A daemon must outlive the terminal it may have been started from.
    tty_watchdog::disarm();

    let socket = socket_path.unwrap_or(default_socket_path()?);
    let listener = bind_socket(&socket)?;

    // Restore whatever the last session persisted, then take sole ownership of
    // the store: from here the daemon is the only writer.
    let location = Location::default_file();
    let store = location.open().map_err(|e| format!("store open: {e}")).ok();
    let restored = store.as_ref().map(|store| store.load()).unwrap_or_default();
    let supervisor = if restored.tickets.is_empty() {
        Arc::new(Supervisor::new())
    } else {
        tracing::info!(
            tickets = restored.tickets.len(),
            "supervisor daemon: restored"
        );
        Arc::new(Supervisor::from_persisted(restored))
    };
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));

    // The worker factory needs the config (model, keys, tools); the same env
    // forwarding contract as the PTY daemon applies (keys travel in env, not
    // argv).
    let config = aish_config::ConfigLoader::load(None).unwrap_or_default();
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
    let state = Arc::new(DaemonState {
        supervisor: Arc::clone(&supervisor),
        runtime: Arc::clone(&runtime),
        store: store.clone(),
        output: Arc::clone(&output_ring),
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
    // test harness; see docs/supervisor-daemon.md §8.)
    let pass_state = Arc::clone(&state);
    let pass_store = store.clone();
    let pass_handle = executor_runtime.handle().clone();
    let pass_work_root = work_root.clone();
    let pass_config = Arc::new(config);
    // One shared output ring for the daemon's lifetime: every pass's executor
    // writes into it, and View responses read the tails out of it. A fresh
    // ring per pass would erase the panel's window history each tick.
    let pass_output = Arc::clone(&output_ring);
    // Build one worker executor per pass: the session, tool set, and external
    // ladder all come from the config, so a pass has no cross-tick state to
    // drift. (Scripted/fake factories arrive with the test harness; see
    // docs/supervisor-daemon.md §8.)
    let worker_factory = move || {
        let base = Arc::new(aish_supervisor_exec::llm_session_from_config(&pass_config));
        let tools: Arc<Vec<Arc<dyn aish_llm::Tool>>> = {
            let session = base.clone();
            let names: Vec<String> = session
                .tool_specs()
                .into_iter()
                .map(|s| s.function.name)
                .collect();
            Arc::new(session.shared_tools_by_names(names.iter().map(String::as_str)))
        };
        let check_tools: Arc<Vec<Arc<dyn aish_llm::Tool>>> = {
            const ALLOWED: [&str; 3] = ["read_file", "glob", "grep"];
            let session = base.clone();
            Arc::new(session.shared_tools_by_names(ALLOWED))
        };
        let agents = Arc::new(aish_supervisor::escalate::EscalatingExecutor::probe(Some(
            pass_work_root.clone(),
        )));
        let executor: Arc<dyn aish_supervisor::Executor> =
            Arc::new(aish_supervisor_exec::DetachedExecutor::new(
                base,
                tools,
                pass_handle.clone(),
                Some(pass_work_root.clone()),
                agents,
                check_tools,
                Arc::clone(&pass_output),
            ));
        executor
    };
    let pass_loop = std::thread::spawn(move || loop {
        // Fire due timers first (they may enqueue new Launch effects), then
        // advance once so a freshly fired timer dispatches in the same tick.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        pass_state.supervisor.fire_due_timers(now);
        pass_state.runtime.pass_detached(worker_factory());
        if let Some(store) = pass_store.as_ref() {
            let _ = pass_state.supervisor.save(store);
        }
        std::thread::sleep(PASS_TICK);
    });

    tracing::info!(socket = %socket.display(), "supervisor daemon: serving");
    serve_forever(listener, state);

    // Clean shutdown: stop the pass loop, persist, remove the socket.
    // The pass thread is parked in a 500 ms sleep; a restart of the daemon
    // rebuilds everything from the store, so a leaked final pass is harmless.
    let _ = pass_loop;
    if let Some(store) = &store {
        let _ = supervisor.save(store);
    }
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(aish_supervisor::daemon::sidecar_path());
    tracing::info!("supervisor daemon: stopped");
    Ok(())
}
