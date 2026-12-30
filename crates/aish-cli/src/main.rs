// Suppress clippy lints that fire on Rust 1.95 stable but not on older versions.
#![allow(
    clippy::type_complexity,
    clippy::redundant_closure,
    clippy::match_like_matches_macro,
    clippy::option_as_ref_deref,
    clippy::field_reassign_with_default,
    clippy::len_zero,
    clippy::borrowed_box,
    clippy::new_without_default,
    clippy::needless_borrow,
    clippy::manual_strip,
    clippy::too_many_arguments
)]

use clap::Parser;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

/// Routes tracing log lines through the shell animation's terminal lock so a
/// `WARN` emitted during an active `Thinking` animation starts on a fresh
/// line instead of gluing onto the partially rendered frame (issue #490).
struct AnimationAwareMakeWriter;

impl<'a> MakeWriter<'a> for AnimationAwareMakeWriter {
    type Writer = aish_shell::animation::LogLineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        aish_shell::animation::LogLineWriter::new()
    }
}

mod agent_cmd;
mod attach_remote;
mod cli;
mod diag_tasks;
mod diagnose;
mod install_channel;
mod models_auth;
mod policy_signing;
mod pty_attach;
mod remote_access;
mod remote_cmd;
mod remote_hosts;
mod remote_identity;
mod session_cmd;
mod skill_cmd;
mod supervisor_daemon;
// Public: the daemon's pass loop wires it in a separate change, and until that
// call site exists a crate-root module's unused items are dead code.
pub mod supervisor_watch;
#[cfg(test)]
mod test_env;
mod tty_watchdog;
mod uninstall;
mod update;

use cli::*;
use pty_attach::*;
use session_cmd::*;

fn main() {
    let cli = Cli::parse();
    let config_path = cli.config.clone();
    // Record the explicit --config for the welcome panel ("config:" line)
    // before anything else reads it; see cli_config_source().
    CLI_CONFIG_PATH_EXPLICIT.with(|cell| *cell.borrow_mut() = config_path.clone());
    let model_override = cli.model.clone();
    let api_base_override = cli.api_base.clone();
    let api_key_override = cli.api_key.clone();
    let api_override = cli.api.clone();

    // Initialize logging. RUST_LOG wins; otherwise honor the selected
    // config's `log_level` (best-effort early load). Passing the --config
    // path here (not None) matters: load() runs an additive migration that
    // rewrites the file when keys are missing, so load(None) would touch the
    // DEFAULT path even when --config points elsewhere. Falls back to "warn".
    let config_file = config_path.as_deref().map(std::path::Path::new);
    let log_level = aish_config::ConfigLoader::load(config_file)
        .map(|c| c.log_level)
        .unwrap_or_else(|_| "warn".to_string());
    tracing_subscriber::fmt()
        .with_writer(AnimationAwareMakeWriter)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(log_level)),
        )
        .init();

    // Hidden entry: the resident supervisor daemon. Owns supervisor.db and
    // serves the newline-JSON protocol; the shell talks to it over the socket.
    if cli.supervisor_daemon {
        // Forward the daemon-only config vars the PTY daemon contract uses, so
        // a spawned supervisor reads the same model/key without argv leakage.
        for (daemon_var, shell_var) in [
            ("AISH_DAEMON_MODEL", "AISH_MODEL"),
            ("AISH_DAEMON_API_BASE", "AISH_API_BASE"),
            ("AISH_DAEMON_API_KEY", "AISH_API_KEY"),
        ] {
            if let Ok(value) = std::env::var(daemon_var) {
                std::env::set_var(shell_var, value);
            }
        }
        let socket = cli
            .supervisor_socket
            .as_deref()
            .map(std::path::PathBuf::from);
        // The shipped path calls the plain entry point; the scripted one is
        // only reachable through the hidden flag an end-to-end test passes.
        let outcome = match cli.supervisor_script.as_deref() {
            Some(script) => supervisor_daemon::run_supervisor_daemon_with(
                socket,
                Some(supervisor_daemon::scripted_workers(script)),
            ),
            None => supervisor_daemon::run_supervisor_daemon(socket),
        };
        if let Err(error) = outcome {
            eprintln!("supervisor daemon failed: {}", error);
            std::process::exit(1);
        }
        return;
    }

    if cli.sandbox_daemon {
        tty_watchdog::disarm();
        let socket_path = cli.sandbox_socket.as_deref().map(std::path::Path::new);
        if let Err(error) = aish_security::run_sandbox_daemon(socket_path) {
            eprintln!("sandbox daemon failed: {}", error);
            std::process::exit(1);
        }
        return;
    }

    if cli.sandbox_worker {
        tty_watchdog::disarm();
        if let Err(error) = aish_security::run_sandbox_worker() {
            eprintln!("sandbox worker failed: {}", error);
            std::process::exit(1);
        }
        return;
    }

    // Hidden shared AI agent daemon entry. Loads config inside the daemon and
    // serves the newline JSON-RPC protocol on a per-user Unix socket.
    if cli.agent_daemon {
        tty_watchdog::disarm();
        if let Err(error) = agent_cmd::run_daemon(cli.agent_socket.clone(), cli.config.clone()) {
            eprintln!("agent daemon failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    // Hidden PTY daemon entry point: hold a PTY running aish, serve clients
    // over a Unix socket. Survives client disconnects; replays scrollback
    // on reattach.
    if cli.pty_daemon {
        tty_watchdog::disarm();
        // Apply the effective CLI overrides before the PTY fork so the shell
        // child inherits them without needing to read or mutate the process
        // environment after fork.
        for (daemon_var, shell_var) in [
            ("AISH_DAEMON_MODEL", "AISH_MODEL"),
            ("AISH_DAEMON_API_BASE", "AISH_API_BASE"),
            ("AISH_DAEMON_API_KEY", "AISH_API_KEY"),
            ("AISH_DAEMON_API", "AISH_API"),
        ] {
            if let Ok(value) = std::env::var(daemon_var) {
                std::env::set_var(shell_var, value);
            }
        }
        let cwd = std::env::var("AISH_DAEMON_CWD").unwrap_or_else(|_| {
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });
        let socket_path = cli.pty_socket.expect("--pty-socket required");
        let session_id = cli.pty_session.expect("--pty-session required");
        let shell_exe =
            std::env::var("AISH_DAEMON_SHELL_EXE").unwrap_or_else(|_| "aish".to_string());

        let (rows, cols) = get_terminal_size();

        if let Err(e) = aish_pty::run_pty_daemon_shell(
            &cwd,
            rows,
            cols,
            std::path::Path::new(&socket_path),
            &session_id,
            &shell_exe,
            cli.config.as_deref(),
        ) {
            eprintln!("PTY daemon error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Hidden entry: discover and kill every active PTY daemon session.
    if cli.kill_pty_session {
        let sessions = aish_pty::discover_sessions();
        if sessions.is_empty() {
            println!("No active PTY sessions found.");
            return;
        }
        for s in &sessions {
            println!("Killing session {} (pid {})...", s.session_id, s.child_pid);
            let _ = aish_pty::kill_session(&s.socket_path);
        }
        // Give daemons a moment to clean up their sockets/session files.
        std::thread::sleep(std::time::Duration::from_millis(500));
        return;
    }

    let mut config = match aish_config::ConfigLoader::load(
        config_path.as_deref().map(std::path::Path::new),
    ) {
        Ok(config) => config,
        Err(e) => {
            // Issue #649: silently falling back to defaults made a
            // load failure look like "configuration incomplete" and
            // pushed users into the setup wizard to re-enter their
            // model. The wizard below may still run, but the failure
            // is now visible. The raw error can embed mistyped config
            // values (including secrets), so stderr only names the
            // file; the detail goes to the debug log.
            let shown_path = config_path.as_deref().map_or_else(
                || {
                    aish_config::ConfigLoader::default_config_path()
                        .display()
                        .to_string()
                },
                ToString::to_string,
            );
            eprintln!(
                "warning: failed to load config from {} (using defaults); run with RUST_LOG=debug for details",
                shown_path
            );
            tracing::debug!("Config load failed (using defaults): {}", e);
            // Keep the selected path on the fallback model: with an
            // invalid YAML selected via --config, setup and later saves
            // must still target that file (reporting/fixing it), not
            // silently redirect to the default config. Resolve against
            // the startup working directory exactly as a successful
            // load does, so a relative --config survives later `cd`s.
            let mut fallback = aish_config::ConfigModel::default();
            if let Some(p) = config_path.as_deref() {
                fallback.source_path = Some(
                    aish_config::ConfigLoader::resolve_against_startup_cwd(std::path::Path::new(p)),
                );
            }
            fallback
        }
    };

    // Apply CLI arg overrides
    if let Some(model) = cli.model {
        config.model = model;
    }
    if let Some(api_key) = cli.api_key {
        config.api_key = api_key;
    }
    if let Some(api_base) = cli.api_base {
        config.api_base = api_base;
    }
    if let Some(api) = cli.api.as_deref() {
        config.api = match api.parse() {
            Ok(api) => api,
            Err(err) => {
                eprintln!("Error: {err}");
                std::process::exit(2);
            }
        };
    }
    let daemon_launch_config = PtyDaemonLaunchConfig::from_cli_overrides(
        config_path.as_deref(),
        model_override.as_deref(),
        api_base_override.as_deref(),
        api_key_override.as_deref(),
        api_override.as_deref(),
    );

    // Hidden entry: raw terminal passthrough attach to an existing daemon.
    if let Some(socket_path) = &cli.pty_attach {
        tty_watchdog::disarm();
        let session_id = cli
            .pty_session
            .clone()
            .unwrap_or_else(|| "attach".to_string());
        let _ = run_pty_raw_attach(socket_path, &session_id, &daemon_launch_config);
        return;
    }
    // --- Remote C/S agent-side hidden entries (invoked over ssh) ---
    // Operator identity gate: when trusted operators are configured, every
    // --remote-* entry requires a signed challenge that verifies against one
    // of them. The identity JSON arrives as the first stdin line. Open mode
    // (no trusted keys) behaves exactly as before, so single-host usage is
    // unchanged.
    // The gate must only run for AGENT entries (--remote-*). The presence
    // of any of these flags is the definitive signal that this process was
    // spawned by a remote client; every other subcommand (including the
    // local `remote admin/diag list` management ops) runs without it.
    let is_agent_entry = cli.remote_sessions
        || cli.remote_attach.is_some()
        || cli.remote_policy_show
        || cli.remote_policy_install.is_some()
        || cli.remote_policy_install_stdin
        || cli.remote_session_rename.is_some()
        || cli.remote_session_kill.is_some()
        || cli.remote_session_replay.is_some()
        || cli.remote_audit_events
        || cli.remote_diagnose;
    if remote_identity::enforcement_active() && is_agent_entry {
        tty_watchdog::disarm();
        let action = remote_cmd::agent_action_name(
            cli.remote_sessions,
            cli.remote_attach.is_some(),
            cli.remote_policy_show,
            cli.remote_policy_install.is_some() || cli.remote_policy_install_stdin,
            cli.remote_session_rename.is_some(),
            cli.remote_session_kill.is_some(),
            cli.remote_session_replay.is_some(),
            cli.remote_audit_events,
            cli.remote_diagnose,
        );
        let mut first_line: Option<String> = None;
        let mut operator_key: Option<String> = None;
        let authed = remote_identity::authenticate_agent_action(
            action,
            || {
                if first_line.is_none() {
                    let mut line = String::new();
                    match std::io::stdin().read_line(&mut line) {
                        Ok(0) | Err(_) => None,
                        Ok(_) => {
                            let trimmed = line.trim().to_string();
                            // Remember the presenting operator for RBAC.
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&trimmed) {
                                operator_key =
                                    v.get("pubkey").and_then(|k| k.as_str()).map(String::from);
                            }
                            first_line = Some(trimmed);
                            first_line.clone()
                        }
                    }
                } else {
                    first_line.clone()
                }
            },
            |reason| {
                println!(
                    "{}",
                    serde_json::json!({"auth_failed": true, "reason": reason})
                );
            },
        );
        if !authed {
            std::process::exit(2);
        }
        // Authorization (RBAC): the installed policy's remote_access section
        // may restrict which operators may perform which actions.
        if let Some(key) = &operator_key {
            // A policy file that exists but cannot be read must fail closed
            // (review fix): treat as auth failure, not as "no policy".
            let yaml = match remote_access::installed_policy_yaml() {
                Ok(yaml) => yaml,
                Err(reason) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "auth_failed": true,
                            "reason": reason,
                        })
                    );
                    std::process::exit(4);
                }
            };
            if !remote_access::authorize_action(&yaml, action, key) {
                println!(
                    "{}",
                    serde_json::json!({
                        "auth_failed": true,
                        "reason": format!(
                            "operator {key} is not authorized for '{action}' by this host's remote_access policy"
                        ),
                    })
                );
                std::process::exit(3);
            }
        }
    } else if is_agent_entry {
        // Open mode: the client still sends the identity line to keep the
        // wire format uniform; consume and discard it so the relay / the
        // envelope reader see clean stdin.
        tty_watchdog::disarm();
        remote_identity::consume_identity_line_if_present();
    }
    // Attach over-read recovery: the identity gate's `read_line` buffers up
    // to 8 KiB from fd 0, typically swallowing the attach frame the client
    // writes immediately after the identity line. Drain whatever is still
    // sitting in the Stdin BufRead buffer and hand it to the relay so the
    // daemon actually receives the handshake. Applies in both enforcement
    // and open mode (the gate/consume runs before this in either).
    //
    // The buffer check must be non-blocking: in an interactive attach the
    // client keeps stdin open, so a second `fill_buf` would block forever
    // waiting for keystrokes that arrive long after the handshake. Poll fd 0
    // first and only pull bytes that are already buffered.
    let mut attach_prefix: Vec<u8> = Vec::new();
    if cli.remote_attach.is_some() {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        // First fill_buf is safe unconditionally: the gate's read_line pulled
        // bytes into the Stdin buffer, so the first fill_buf returns whatever
        // is already buffered without touching fd 0.
        let mut first = true;
        loop {
            if !first {
                // Subsequent fills may need a real fd 0 read; poll first so an
                // interactive attach (stdin kept open, no more bytes in
                // flight) does not block here forever.
                // SAFETY: [Category 8 — FFI] zeroed fd_set + FD_ZERO/FD_SET
                // with a small fd (0), then a zero-timeout poll.
                let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
                unsafe {
                    libc::FD_ZERO(&mut fds);
                    libc::FD_SET(0, &mut fds);
                }
                let mut tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                };
                let ret = unsafe {
                    libc::select(
                        1,
                        &mut fds,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut tv,
                    )
                };
                if ret <= 0 {
                    break; // nothing buffered on fd 0 and nothing in flight
                }
            }
            first = false;
            match lock.fill_buf() {
                Ok([]) => break, // EOF
                Ok(chunk) => {
                    attach_prefix.extend_from_slice(chunk);
                    let n = chunk.len();
                    lock.consume(n);
                }
                Err(_) => break,
            }
        }
    }
    if cli.remote_sessions {
        tty_watchdog::disarm();
        remote_cmd::agent_list_sessions();
        return;
    }
    if let Some(session_id) = &cli.remote_attach {
        tty_watchdog::disarm();
        if let Err(e) = remote_cmd::agent_attach(session_id, attach_prefix) {
            eprintln!("remote attach relay failed: {e}");
            std::process::exit(1);
        }
        return;
    }
    if cli.remote_policy_show {
        tty_watchdog::disarm();
        remote_cmd::agent_policy_show();
        return;
    }
    if let Some(envelope) = &cli.remote_policy_install {
        tty_watchdog::disarm();
        remote_cmd::agent_policy_install(envelope);
        return;
    }
    if let Some(selector) = &cli.remote_session_rename {
        tty_watchdog::disarm();
        // Format: "<session-id> <new-name>" (single arg, split on first space).
        let Some((session_id, name)) = selector.split_once(' ') else {
            eprintln!("--remote-session-rename expects '<session-id> <new-name>'");
            std::process::exit(1);
        };
        if let Err(e) = remote_cmd::agent_session_rename(session_id, name) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(session_id) = &cli.remote_session_kill {
        tty_watchdog::disarm();
        if let Err(e) = remote_cmd::agent_session_kill(session_id) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(session_id) = &cli.remote_session_replay {
        tty_watchdog::disarm();
        if let Err(e) = remote_cmd::agent_session_replay(session_id, cli.replay_tail) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    if cli.remote_policy_install_stdin {
        tty_watchdog::disarm();
        use std::io::Read;
        let mut envelope = String::new();
        // In enforcement mode the auth gate above already consumed the
        // identity line from stdin; the remainder is the envelope. In open
        // mode the whole stdin is the envelope (unchanged single-host
        // behavior).
        let _ = std::io::stdin().read_to_string(&mut envelope);
        remote_cmd::agent_policy_install(envelope.trim());
        return;
    }
    if cli.remote_audit_events {
        tty_watchdog::disarm();
        remote_cmd::agent_audit_events(cli.since.as_deref());
        return;
    }
    if cli.remote_diagnose {
        tty_watchdog::disarm();
        let checks = cli
            .checks
            .clone()
            .unwrap_or_else(|| "svc,ports,logs".to_string());
        remote_cmd::agent_diagnose(&checks, cli.enforce_read_only);
        return;
    }

    // Non-interactive entry: one prompt, one answer, exit. Checked before the
    // subcommand match so it composes with every flag (`--model`, `--config`).
    if let Some(prompt) = cli.exec.clone() {
        tty_watchdog::disarm();
        // The budget a standalone `aish --exec` run uses: the flag wins, then
        // `supervisor.max_turns` from the config, then the shipped default. One
        // number for every rung means a person who raised it sees the same
        // budget whether a ticket ran here or in a worker child.
        let exec_turns = cli
            .exec_turns
            .map(aish_supervisor_exec::clamp_worker_turns)
            .unwrap_or_else(|| aish_supervisor_exec::worker_turns_from_config(&config));
        let code = run_exec(
            config,
            &prompt,
            cli.exec_cwd.as_deref(),
            exec_turns,
            cli.exec_ticket.as_deref(),
        );
        std::process::exit(code);
    }

    if matches!(
        &cli.command,
        None | Some(Commands::Run) | Some(Commands::Resume { .. })
    ) {
        agent_cmd::prepare_shell_agent(cli.agent_socket.clone(), cli.config.clone());
    }

    match cli.command {
        // `aish` or `aish run`: start a fresh shell by default.
        // Use --continue/-c to attach to an existing live session.
        None | Some(Commands::Run) => {
            if cli.continue_session {
                run_shell_continue(config, &daemon_launch_config);
            } else {
                // Standalone shell only: the daemon-attach fallback inside
                // run_shell_new must not run with a live watchdog, because
                // exit(0) mid-attach would skip backend detach and termios
                // restore.
                tty_watchdog::arm_for_interactive();
                run_shell_new(config, &daemon_launch_config);
            }
        }
        Some(Commands::Resume { session_id }) => {
            // Resume may attach to a daemon session (run_pty_raw_attach);
            // the standalone-shell fallback inside it re-arms the watchdog.
            run_shell_resume(config, &session_id, &daemon_launch_config);
        }
        Some(Commands::Kill { ids }) => kill_session_by_id(&ids),
        Some(Commands::KillAll) => kill_session_by_id(&["all".to_string()]),
        Some(Commands::Info) => show_info(&config),
        Some(Commands::Setup) => {
            if !run_setup(&mut config) {
                std::process::exit(1);
            }
        }
        Some(Commands::ModelsUsage) => show_models_usage(&config),
        Some(Commands::CheckToolSupport {
            model,
            api_base,
            api_key,
        }) => check_tool_support(&config, model, api_base, api_key),
        Some(Commands::CheckLangfuse {
            public_key,
            secret_key,
            host,
        }) => check_langfuse(&config, public_key, secret_key, host),
        Some(Commands::Update {
            check_only,
            pre_release,
        }) => {
            update::run_update(check_only, pre_release);
        }
        Some(Commands::Uninstall { purge }) => {
            uninstall::run_uninstall(purge);
        }
        Some(Commands::Agent { action }) => {
            if model_override.is_some()
                || api_key_override.is_some()
                || api_base_override.is_some()
                || api_override.is_some()
            {
                eprintln!(
                    "aish agent does not accept --model/--api-key/--api-base/--api overrides; configure them in the shared config"
                );
                std::process::exit(2);
            }
            if let Err(error) =
                agent_cmd::run_action(action, cli.agent_socket.clone(), cli.config.clone())
            {
                eprintln!("agent error: {error}");
                std::process::exit(1);
            }
        }
        Some(Commands::Doctor { fix, json }) => {
            let doctor = aish_shell::doctor::Doctor::new();
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                doctor.run(fix, json).await;
            });
        }
        Some(Commands::ModelsAuth {
            provider,
            model,
            set_default,
            auth_flow,
            force,
            open_browser,
            callback_port,
            config: auth_config,
        }) => {
            let mut cfg = load_config(auth_config.as_deref());
            models_auth::run_models_auth(
                &mut cfg,
                provider.as_deref(),
                &model,
                set_default,
                auth_flow,
                force,
                open_browser,
                callback_port,
            );
        }
        Some(Commands::Skill { action }) => {
            let outcome: Result<(), String> = match action {
                SkillSubcommand::Search { query, limit } => {
                    skill_cmd::cmd_search(&query.join(" "), limit)
                }
                SkillSubcommand::Install { skill_id } => skill_cmd::cmd_install(&skill_id),
                SkillSubcommand::Verify { name } => skill_cmd::cmd_verify(&name),
                SkillSubcommand::List => skill_cmd::cmd_list(),
                SkillSubcommand::Remove { name } => skill_cmd::cmd_remove(&name),
                SkillSubcommand::Trust { name } => skill_cmd::cmd_trust(&name),
                SkillSubcommand::Vet { name } => skill_cmd::cmd_vet(&name),
                SkillSubcommand::Registry { action } => match action {
                    RegistryAction::List => skill_cmd::cmd_registry_list(),
                    RegistryAction::Add { name, r#type, url } => {
                        skill_cmd::cmd_registry_add(&name, &r#type, &url)
                    }
                    RegistryAction::Remove { name } => skill_cmd::cmd_registry_remove(&name),
                },
            };
            if let Err(msg) = outcome {
                eprintln!("{msg}");
                std::process::exit(1);
            }
        }
        Some(Commands::Remote { action }) => {
            let outcome = remote_cmd::run_remote_command(action);
            if let Err(msg) = outcome {
                eprintln!("{msg}");
                std::process::exit(1);
            }
        }
    }
}

/// Load the config for a subcommand path (`models-auth`), falling back to
/// defaults on failure. Mirrors the interactive startup's visibility rule
/// (issue #649): the failure is reported on stderr by path only — the raw
/// error can embed mistyped config values, so details go to the debug log.
fn load_config(config_path: Option<&str>) -> aish_config::ConfigModel {
    let path = config_path.map(std::path::Path::new);
    aish_config::ConfigLoader::load(path).unwrap_or_else(|e| {
        // Same visibility rule as the interactive startup path (issue #649):
        // never turn a load failure into a silent default config. The raw
        // error can embed mistyped config values (including secrets), so
        // stderr only names the file; the detail goes to the debug log.
        let shown_path = config_path.map_or_else(
            || aish_config::ConfigLoader::default_config_path().display().to_string(),
            ToString::to_string,
        );
        eprintln!(
            "warning: failed to load config from {} (using defaults); run with RUST_LOG=debug for details",
            shown_path
        );
        tracing::debug!("Config load failed (using defaults): {}", e);
        aish_config::ConfigModel::default()
    })
}

/// Query stdout's window size via TIOCGWINSZ; fall back to 24x80.
pub(crate) fn get_terminal_size() -> (u16, u16) {
    use std::os::fd::AsRawFd;
    // SAFETY: [Category 4 — Uninitialized memory] `winsize` is a POD C struct;
    // `zeroed()` produces a valid instance filled by ioctl below.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let fd = std::io::stdout().as_raw_fd();
    // SAFETY: [Category 8 — FFI] `ioctl(TIOCGWINSZ)` queries the terminal
    // size. `fd` is stdout (a valid open fd). `&mut ws` points to the
    // initialised struct. A non-zero return means stdout is not a terminal.
    let ret = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if ret == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        (ws.ws_row, ws.ws_col)
    } else {
        (24, 80) // fallback
    }
}

/// Run one prompt non-interactively and print the answer.
///
/// Returns the process exit code. Exit codes matter here because this is the
/// shape another agent calls aish with: 0 means the answer is on stdout, and
/// anything else means look at stderr. `5` is its own code — the turn ran out of
/// model turns with the work unfinished, so nothing is on stdout and the same
/// instruction is worth carrying on rather than retrying from scratch.
///
/// Nothing is printed but the answer. Progress goes to stderr, so a caller can
/// capture stdout and get exactly the result — the same contract every other
/// headless coding agent offers.
///
/// # Supervised workers
///
/// When the supervisor started this process it passes
/// `AISH_WORKER_CHANNEL` (see [`aish_supervisor::worker_channel`]) plus
/// `--exec-ticket`. The run then goes through
/// [`aish_supervisor_exec::run_child_turn`] instead of the in-process shell: the
/// child owns the turn, reports tool calls, context depth, questions and its
/// final text over the channel, and takes its approvals from the supervisor.
/// That path is the default worker, so it must be the *same* code the
/// supervisor's ladder names — not a private variant.
fn run_exec(
    config: aish_config::ConfigModel,
    prompt: &str,
    cwd: Option<&str>,
    max_turns: u32,
    ticket: Option<&str>,
) -> i32 {
    // The wizard is interactive; a headless call must never open it.
    if aish_shell::needs_interactive_setup(&config) {
        eprintln!("aish exec: configuration incomplete; run `aish setup` first");
        return 2;
    }

    let work_dir = match cwd {
        Some(dir) => {
            let path = std::path::PathBuf::from(dir);
            if !path.is_dir() {
                eprintln!("aish exec: no such directory: {dir}");
                return 2;
            }
            Some(path)
        }
        None => std::env::current_dir().ok(),
    };

    // A supervised child: the whole turn belongs to the supervisor that
    // started us, including its approval policy and its question box.
    if let (Some(channel), Some(dir)) = (
        aish_supervisor_exec::channel_from_env(),
        work_dir.as_deref(),
    ) {
        let ticket = ticket
            .map(str::to_string)
            .or_else(aish_supervisor_exec::ticket_from_env)
            .unwrap_or_else(|| "tk-unknown".to_string());
        return run_supervised_exec(&config, prompt, dir, max_turns, &channel, &ticket);
    }

    let config_source = cli_config_source(&config);
    let shell = match aish_shell::AishShell::new(config, config_source.as_deref()) {
        Ok(shell) => shell,
        Err(err) => {
            eprintln!("aish exec: failed to initialise: {err}");
            return 1;
        }
    };

    // A fresh runtime per call: `exec` is one turn, and the shell's own
    // runtime is built for a long-lived interactive session.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("aish exec: no runtime: {err}");
            return 1;
        }
    };

    match runtime.block_on(
        shell
            .ai_handler
            .run_worker_turn(prompt, max_turns, work_dir.as_deref()),
    ) {
        Ok(answer) if aish_shell::looks_like_unescaped_tool_call(&answer) => {
            // The model wrote the call as text instead of making it: nothing
            // ran, so there is no answer to print. Saying so is the difference
            // between a caller retrying and a caller believing a lie.
            eprintln!(
                "aish exec: the model returned an unexecuted tool call instead of running it"
            );
            1
        }
        Ok(answer) => {
            println!("{answer}");
            0
        }
        Err(err) if aish_llm::is_incomplete_summary(&err) => {
            // Ran out of model turns with the work unfinished. Not `1`: a
            // caller that treats every non-zero code as "the turn failed"
            // would retry work that was in fact progressing, and a caller that
            // reads stdout would otherwise have seen the progress line as an
            // answer.
            eprintln!("aish exec: {err}");
            5
        }
        Err(err) => {
            eprintln!("aish exec: {err}");
            1
        }
    }
}

/// Run one turn as a supervised worker child.
///
/// Exit codes match the unsupervised shape (`0` answer on stdout, non-zero
/// stderr explains), because the parent reads the channel first and the exit
/// code only when the channel said nothing. A cancelled turn exits non-zero with
/// no answer: the ticket is already over and the runtime discards the result.
fn run_supervised_exec(
    config: &aish_config::ConfigModel,
    prompt: &str,
    dir: &std::path::Path,
    max_turns: u32,
    channel: &std::path::Path,
    ticket: &str,
) -> i32 {
    // Whether to keep the session and wait for follow-ups comes from the
    // supervisor, which is the side that knows whether a person can still say
    // something. A child that guesses wrong either exits and loses the
    // conversation, or waits forever and holds a worker slot.
    let converse = std::env::var(aish_supervisor_exec::CONVERSE_ENV)
        .map(|value| value == "1")
        .unwrap_or(false);
    match aish_supervisor_exec::run_child_turn_with(
        config, prompt, dir, max_turns, channel, ticket, converse,
    ) {
        aish_supervisor_exec::ChildEnd::Done(answer) => {
            println!("{answer}");
            0
        }
        aish_supervisor_exec::ChildEnd::Asked(question) => {
            // The question already reached the supervisor, which turns it into
            // a ticket waiting for an answer. Printing it as the answer would
            // make a caller believe the work is done.
            eprintln!("aish exec: waiting for the supervisor to answer: {question}");
            3
        }
        aish_supervisor_exec::ChildEnd::Cancelled => {
            eprintln!("aish exec: stopped by the supervisor");
            4
        }
        aish_supervisor_exec::ChildEnd::Incomplete(reason) => {
            // The supervisor already learned this over the channel; the message
            // and the exit code exist for the other reader — a person running
            // the worker by hand, or a caller that only reads the exit status.
            // `5` rather than `1` because "out of budget, work unfinished" is a
            // different retry decision from "the turn failed".
            eprintln!("aish exec: {reason}");
            5
        }
        aish_supervisor_exec::ChildEnd::Failed(reason) => {
            eprintln!("aish exec: {reason}");
            1
        }
    }
}

pub(crate) fn run_shell_normal(mut config: aish_config::ConfigModel) {
    // Arm the terminal-death watchdog only for the standalone shell: this
    // function is reached from the daemon-attach fallbacks, so arming here
    // never covers run_pty_raw_attach (whose exit(0) mid-attach would skip
    // backend detach and termios restore).
    tty_watchdog::arm_for_interactive();
    let mut config_source = cli_config_source(&config);
    if aish_shell::needs_interactive_setup(&config) {
        println!("\x1b[33mConfiguration incomplete — launching setup wizard.\x1b[0m\n");
        if !run_setup(&mut config) {
            eprintln!(
                "\n\x1b[33m{}\x1b[0m",
                aish_i18n::t("cli.setup.required_cancelled")
            );
            std::process::exit(1);
        }
        // The wizard writes the session's config file (config.source_path);
        // after a successful reload the session runs on that file, so the
        // panel must display it — not the (incomplete) `--config` the launch
        // started from.
        let config_path = config.source_path.clone().map_or_else(
            || aish_config::ConfigLoader::default_config_path(),
            std::path::PathBuf::from,
        );
        if let Ok(loaded) = aish_config::ConfigLoader::load(Some(&config_path)) {
            config = loaded;
            config_source = Some(config_path);
        }
    }
    match aish_shell::AishShell::new(config, config_source.as_deref()) {
        Ok(mut shell) => {
            if let Err(e) = shell.run() {
                shell.shutdown();
                eprintln!("Shell error: {}", e);
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("Failed to initialize shell: {}", e);
            std::process::exit(1);
        }
    }
}

fn show_info(config: &aish_config::ConfigModel) {
    println!("AI Shell v{}", env!("CARGO_PKG_VERSION"));
    println!();
    println!(
        "  Model:     {}",
        if config.model.is_empty() {
            "(not set)"
        } else {
            &config.model
        }
    );
    println!("  API Base:  {}", config.api_base);
    println!("  Config:    ~/.config/aish/config.yaml");
    println!();
    println!(
        "  Platform:  {}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    );
}

pub(crate) fn run_setup(config: &mut aish_config::ConfigModel) -> bool {
    // The wizard reads and writes the exact file the session loaded (a
    // `--config` launch must round-trip to its own file), falling back to
    // the default config path when no source was recorded.
    let config_file = config
        .source_path
        .clone()
        .unwrap_or_else(aish_config::ConfigLoader::default_config_path);
    config.source_path = Some(config_file.clone());

    let mut wizard = aish_shell::wizard::SetupWizard::new(config_file);
    match wizard.run() {
        Ok(new_config) => {
            *config = aish_shell::wizard::apply_setup_result(config, new_config);
            aish_shell::wizard::print_setup_complete_hint();
            true
        }
        Err(aish_core::AishError::Cancelled) => {
            eprintln!("\x1b[33m{}\x1b[0m", aish_i18n::t("cli.setup.cancelled"));
            false
        }
        Err(e) => {
            eprintln!("\x1b[31m{}\x1b[0m", e);
            false
        }
    }
}

fn show_models_usage(config: &aish_config::ConfigModel) {
    let model = &config.model;
    let api_base = &config.api_base;
    let api_key_set = !config.api_key.is_empty();

    let provider = aish_llm::detect_provider(model, api_base);

    println!("\x1b[1mModel Configuration\x1b[0m");
    println!("  Model:      \x1b[36m{}\x1b[0m", model);
    println!("  Provider:   \x1b[36m{}\x1b[0m", provider.display_name);
    println!("  API Base:   \x1b[2m{}\x1b[0m", api_base);
    println!(
        "  API Key:    {}",
        if api_key_set {
            "\x1b[32mset\x1b[0m"
        } else {
            "\x1b[31mnot set\x1b[0m"
        }
    );

    println!();
    println!("\x1b[1mProvider Capabilities\x1b[0m");
    println!(
        "  Streaming:      {}",
        if provider.supports_streaming {
            "\x1b[32myes\x1b[0m"
        } else {
            "\x1b[33mno\x1b[0m"
        }
    );
    println!(
        "  Tool Calling:   {}",
        if provider.supports_tools {
            "\x1b[32myes\x1b[0m"
        } else {
            "\x1b[33mno\x1b[0m"
        }
    );

    if let Some(dashboard) = &provider.dashboard_url {
        println!();
        println!("\x1b[1mDashboard\x1b[0m");
        println!("  \x1b[4m{}\x1b[0m", dashboard);
    }

    println!();
    println!("\x1b[2mConfig file: ~/.config/aish/config.yaml\x1b[0m");
    println!("\x1b[2mOverride:    AISH_MODEL, AISH_API_KEY, AISH_API_BASE\x1b[0m");
}

fn check_tool_support(
    config: &aish_config::ConfigModel,
    model: Option<String>,
    api_base: Option<String>,
    api_key: Option<String>,
) {
    let model = model.unwrap_or_else(|| config.model.clone());
    let api_base = api_base.unwrap_or_else(|| config.api_base.clone());
    let api_key = api_key.unwrap_or_else(|| config.api_key.clone());

    if model.is_empty() {
        eprintln!("Error: No model specified. Use --model or set it in config.");
        std::process::exit(1);
    }
    if api_key.is_empty() {
        eprintln!("Error: No API key specified. Use --api-key or set it in config.");
        std::process::exit(1);
    }

    println!("Checking tool calling support for: {}", model);
    println!("API Base: {}", api_base);

    // Mirror interactive shell: dialect-aware streaming request with normal token budget.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let result = rt.block_on(aish_llm::probe_live_tool_support(
        &api_base, &api_key, &model,
    ));

    match result {
        Ok(()) => {
            println!("\x1b[32mTool calling is supported.\x1b[0m");
        }
        Err(e) => {
            eprintln!("\x1b[31mTool calling may not be supported: {}\x1b[0m", e);
            std::process::exit(1);
        }
    }
}

fn check_langfuse(
    config: &aish_config::ConfigModel,
    public_key: Option<String>,
    secret_key: Option<String>,
    host: Option<String>,
) {
    // Priority: CLI args > env vars > config.yaml
    let public_key = public_key
        .or_else(|| std::env::var("LANGFUSE_PUBLIC_KEY").ok())
        .or_else(|| config.langfuse_public_key.clone());
    let secret_key = secret_key
        .or_else(|| std::env::var("LANGFUSE_SECRET_KEY").ok())
        .or_else(|| config.langfuse_secret_key.clone());
    let host = host
        .or_else(|| std::env::var("LANGFUSE_BASE_URL").ok())
        .or_else(|| config.langfuse_host.clone());

    match (public_key, secret_key) {
        (Some(pk), Some(sk)) => {
            if pk.is_empty() || sk.is_empty() {
                eprintln!("Langfuse configuration is incomplete.");
                return;
            }
            let base_url = host
                .as_deref()
                .map(|h| h.trim_end_matches('/').to_string())
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| "https://cloud.langfuse.com".to_string());
            let cfg = aish_llm::LangfuseConfig {
                enabled: true,
                public_key: pk.clone(),
                secret_key: sk.clone(),
                base_url: base_url.clone(),
            };
            let _client = aish_llm::LangfuseClient::new(cfg);
            println!("Langfuse configuration found.");
            println!("  Host: {}", base_url);
            if pk.len() > 8 {
                println!("  Public Key: {}...{}", &pk[..4], &pk[pk.len() - 4..]);
            } else {
                println!(
                    "  Public Key: {}...{}",
                    &pk[..2.min(pk.len())],
                    &pk[(pk.len() - 2).min(pk.len())..]
                );
            }
            println!("\x1b[32mLangfuse is configured and ready.\x1b[0m");
        }
        (None, _) | (_, None) => {
            eprintln!("Langfuse is not configured.");
            eprintln!("Set LANGFUSE_PUBLIC_KEY and LANGFUSE_SECRET_KEY environment variables,");
            eprintln!("or add langfuse_public_key and langfuse_secret_key to config.yaml.");
        }
    }
}

/// Helper: print a one-line observer-mode hint at the top of the terminal.
/// Safe to call in raw mode: writes directly to stdout with CRLF line endings.
pub(crate) fn print_observer_notice(stdout_fd: i32, message: &str) {
    let msg = if message.is_empty() {
        "\r\n\x1b[33m[aish] observer mode: input is read-only; the session is controlled by another client. Press Ctrl+G to request input takeover; Ctrl+Q detaches.\x1b[0m\r\n"
            .to_string()
    } else {
        format!("\r\n\x1b[33m[aish] observer mode: {}\x1b[0m\r\n", message)
    };
    // SAFETY: [Category 8 — FFI] write() to stdout (valid fd); buffer valid
    // for the duration of the call.
    unsafe {
        libc::write(stdout_fd, msg.as_ptr() as *const _, msg.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_config_and_overrides_are_forwarded_without_putting_key_in_args() {
        let mut command = std::process::Command::new("aish");
        forward_pty_daemon_config(
            &mut command,
            Some("/tmp/aish-config/custom.yaml"),
            Some("model-b"),
            Some("http://127.0.0.1:9000/v1"),
            Some("test-credential-b"),
            Some("google-generative-ai"),
            false,
        );

        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--config".to_string(),
                "/tmp/aish-config/custom.yaml".to_string()
            ]
        );
        assert!(!args.iter().any(|arg| arg == "test-credential-b"));

        let env: std::collections::HashMap<String, String> = command
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert_eq!(
            env.get("AISH_DAEMON_CONFIG").map(String::as_str),
            Some("/tmp/aish-config/custom.yaml")
        );
        assert_eq!(
            env.get("AISH_DAEMON_MODEL").map(String::as_str),
            Some("model-b")
        );
        assert_eq!(
            env.get("AISH_DAEMON_API_BASE").map(String::as_str),
            Some("http://127.0.0.1:9000/v1")
        );
        assert_eq!(
            env.get("AISH_DAEMON_API_KEY").map(String::as_str),
            Some("test-credential-b")
        );
        assert_eq!(
            env.get("AISH_DAEMON_API").map(String::as_str),
            Some("google-generative-ai")
        );
    }

    #[test]
    fn new_sessions_only_inherit_a_config_path_from_a_daemon_child() {
        assert_eq!(
            resolve_pty_daemon_config_path(
                None,
                true,
                Some("/tmp/aish-config/custom.yaml".into()),
                std::path::Path::new("/workspace")
            ),
            Some("/tmp/aish-config/custom.yaml".into())
        );
        assert_eq!(
            resolve_pty_daemon_config_path(
                None,
                false,
                Some("/tmp/stale.yaml".into()),
                std::path::Path::new("/workspace")
            ),
            None
        );
        assert_eq!(
            resolve_pty_daemon_config_path(
                Some("/tmp/explicit.yaml"),
                true,
                Some("/tmp/inherited.yaml".into()),
                std::path::Path::new("/workspace")
            ),
            Some("/tmp/explicit.yaml".into())
        );
        assert_eq!(
            resolve_pty_daemon_config_path(
                Some("configs/custom.yaml"),
                false,
                None,
                std::path::Path::new("/workspace/project")
            ),
            Some("/workspace/project/configs/custom.yaml".into())
        );
    }

    #[test]
    fn test_show_models_usage_does_not_panic() {
        let config = aish_config::ConfigModel::default();
        show_models_usage(&config);
    }

    fn session(id: &str, started_at: u64) -> aish_pty::DaemonSessionInfo {
        aish_pty::DaemonSessionInfo {
            controller: None,
            controller_stale: false,
            session_id: id.to_string(),
            socket_path: std::path::PathBuf::from(format!("/tmp/{id}.sock")),
            daemon_pid: 1,
            child_pid: 2,
            started_at,
            cwd: "/tmp".to_string(),
            model: None,
            api_base: None,
            name: None,
        }
    }

    #[test]
    fn default_session_prefers_most_used() {
        // Newest-first ordering is the picker's invariant.
        let sessions = vec![
            session("newest", 300),
            session("old", 100),
            session("mid", 200),
        ];
        let usage =
            std::collections::HashMap::from([("old".to_string(), 5u64), ("newest".to_string(), 1)]);
        assert_eq!(default_session_index(&sessions, &usage), Some(1));
    }

    #[test]
    fn default_session_falls_back_to_newest_without_history() {
        let sessions = vec![session("newest", 300), session("old", 100)];
        assert_eq!(
            default_session_index(&sessions, &std::collections::HashMap::new()),
            Some(0)
        );
    }

    #[test]
    fn default_session_keeps_newest_on_tie() {
        let sessions = vec![session("newest", 300), session("old", 100)];
        let usage =
            std::collections::HashMap::from([("newest".to_string(), 2u64), ("old".to_string(), 2)]);
        assert_eq!(default_session_index(&sessions, &usage), Some(0));
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "aish-usage-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir.join("session-usage.json")
    }

    #[test]
    fn session_usage_counts_every_concurrent_attach() {
        let path = scratch_dir("concurrent");
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        // Retry a lock miss; an I/O failure must fail the test
                        // rather than spin.
                        while !record_session_use_at(&path, "sess").expect("usage write") {}
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("worker");
        }
        let usage = read_session_usage_at(&path);
        assert_eq!(usage.get("sess").copied(), Some(200));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn legacy_last_attach_seeds_usage_once() {
        let path = scratch_dir("legacy");
        let legacy = path.with_file_name("last-attach-session");
        std::fs::write(&legacy, "old-session\n").expect("legacy file");
        assert_eq!(
            read_session_usage_at(&path).get("old-session").copied(),
            Some(1)
        );
        assert!(!legacy.exists());
        assert_eq!(
            read_session_usage_at(&path).get("old-session").copied(),
            Some(1)
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn default_session_ignores_dead_session_history() {
        let sessions = vec![session("live", 100)];
        let usage = std::collections::HashMap::from([("gone".to_string(), 9u64)]);
        assert_eq!(default_session_index(&sessions, &usage), Some(0));
        assert_eq!(default_session_index(&[], &usage), None);
    }
}
