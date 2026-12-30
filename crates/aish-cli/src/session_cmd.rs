//! Session picker, usage cache, and shell session entry points.

use crate::pty_attach::{
    is_daemon_mode, run_pty_raw_attach, spawn_daemon_and_attach, PtyDaemonLaunchConfig,
};
use crate::tty_watchdog;
use crate::{run_setup, run_shell_normal};

pub(crate) enum SessionAction {
    Attach(aish_pty::DaemonSessionInfo),
    New,
    Cancel,
}

/// Open the session DB the running shells persist into; best-effort.
pub(crate) fn open_session_store(
    config: &aish_config::ConfigModel,
) -> Option<aish_session::SessionStore> {
    let path = config
        .session_db_path
        .as_deref()
        .map(|path| std::path::PathBuf::from(shellexpand::tilde(path).into_owned()));
    aish_session::SessionStore::open(path.as_deref()).ok()
}

/// Interactive session picker with inline rename support. Arrow keys move,
/// Enter attaches to the highlighted session, Ctrl+E renames it (then re-shows
/// the refreshed list), and Esc cancels. "Create new session" spawns a fresh
/// daemon. Owns the session list so renames can refresh it between rounds.
pub(crate) fn show_session_picker(
    initial_sessions: Vec<aish_pty::DaemonSessionInfo>,
    session_store: Option<&aish_session::SessionStore>,
) -> SessionAction {
    use aish_ui::{
        PanelOutcome, PanelRuntime, SearchSelectItem, SearchSelectOutcome, SearchSelectPanel,
    };

    let mut sessions = initial_sessions;
    sessions.sort_by_key(|s| std::cmp::Reverse(s.started_at));

    loop {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let mut items: Vec<SearchSelectItem> = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let hint = session_store.map(|store| store.live_session_hint(&s.session_id));
                let cwd = hint
                    .as_ref()
                    .and_then(|h| h.cwd.as_deref())
                    .unwrap_or(s.cwd.as_str());
                let cwd_display = display_cwd(cwd);
                let age_str = format_duration(now.saturating_sub(s.started_at));
                let last_input = hint
                    .as_ref()
                    .and_then(|h| h.last_input.as_deref())
                    // Leave room for the trailing age on 80-120 col terminals.
                    .map(|input| aish_ui::compact_inline_text(input, 72))
                    .filter(|text| !text.is_empty());
                let short_id = &s.session_id[..8.min(s.session_id.len())];
                let name = s.name.as_deref().unwrap_or("");
                // Label is the short id + latest cwd; a custom name (if any) is
                // the bold green highlight prefix so it stands out at a glance.
                let label = format!("{short_id}  {cwd_display}");
                let search_text = format!(
                    "{name} {short_id} {cwd_display} {}",
                    last_input.as_deref().unwrap_or("")
                );
                let started = aish_i18n::t_with_args(
                    "shell.live_sessions.started_label",
                    &std::collections::HashMap::from([("age".into(), age_str)]),
                );
                let detail = match last_input.as_deref() {
                    Some(input) => format!("{input} · {started}"),
                    None => started,
                };
                let mut item = SearchSelectItem::new(format!("session:{i}"), label)
                    .with_detail(detail)
                    .with_search_text(search_text)
                    .with_renamable();
                if !name.is_empty() {
                    item = item.with_highlight(name);
                }
                item
            })
            .collect();

        // "Create new" is the last item. The default row is the session the
        // user attached to most often; without any attach history it is the
        // first session (newest start). "Create new" is never preselected
        // here — it only runs when no session is live, and then no picker is
        // shown at all.
        items.push(SearchSelectItem::new(
            "new",
            aish_i18n::t("shell.live_sessions.create_new"),
        ));

        let default = default_session_index(&sessions, &read_session_usage())
            .map(|idx| format!("session:{idx}"));

        let panel = SearchSelectPanel::new(
            aish_i18n::t("shell.live_sessions.panel_title"),
            aish_i18n::t("shell.live_sessions.search_placeholder"),
            items,
        )
        .with_footer(aish_i18n::t("shell.live_sessions.panel_footer"))
        .with_selected_value(default.as_deref());

        match PanelRuntime::new().run(panel) {
            Ok(PanelOutcome::Submitted(SearchSelectOutcome::Selected(value))) => {
                if value == "new" {
                    return SessionAction::New;
                }
                if let Some(idx) = index_from_value(&value, sessions.len()) {
                    return SessionAction::Attach(sessions[idx].clone());
                }
                return SessionAction::New;
            }
            Ok(PanelOutcome::Submitted(SearchSelectOutcome::Rename(value))) => {
                if let Some(idx) = index_from_value(&value, sessions.len()) {
                    rename_session_interactive(&sessions[idx]);
                }
                // Refresh so the new name shows up, then re-show the picker.
                sessions = aish_pty::discover_sessions();
                sessions.sort_by_key(|s| std::cmp::Reverse(s.started_at));
                continue;
            }
            _ => return SessionAction::Cancel,
        }
    }
}

/// Parse a picker item value like "session:3" into a bounded index.
fn index_from_value(value: &str, len: usize) -> Option<usize> {
    let idx_str = value.strip_prefix("session:")?;
    let idx: usize = idx_str.parse().ok()?;
    (idx < len).then_some(idx)
}

/// Cache file mapping session id → number of successful attaches, so
/// `aish -c` preselects the session the user chooses most often.
fn session_usage_path() -> Option<std::path::PathBuf> {
    dirs::cache_dir().map(|d| d.join("aish").join("session-usage.json"))
}

fn read_session_usage() -> std::collections::HashMap<String, u64> {
    let Some(path) = session_usage_path() else {
        return std::collections::HashMap::new();
    };
    if path.exists() {
        return read_session_usage_file_at(&path);
    }
    // The cache does not exist yet: the one-time legacy import rewrites the
    // file, so it has to hold the same lock as the attach writers or it can
    // replace a count they just wrote. Without the lock, read what is there
    // and leave the import to a later run.
    let Some(_lock) = lock_session_usage(&path) else {
        return read_session_usage_file_at(&path);
    };
    read_session_usage_at(&path)
}

fn read_session_usage_file_at(path: &std::path::Path) -> std::collections::HashMap<String, u64> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return std::collections::HashMap::new();
    };
    serde_json::from_str::<std::collections::HashMap<String, u64>>(&text).unwrap_or_default()
}

/// Read that also runs the one-time legacy import. The import rewrites the
/// cache, so callers must hold `lock_session_usage` for `path`.
pub(crate) fn read_session_usage_at(
    path: &std::path::Path,
) -> std::collections::HashMap<String, u64> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return seed_from_legacy_last_attach(path);
    };
    serde_json::from_str::<std::collections::HashMap<String, u64>>(&text).unwrap_or_default()
}

/// Upgrade path for the previous single-id cache (`last-attach-session`):
/// count that id once so the user keeps their old default, then drop the file.
fn seed_from_legacy_last_attach(
    usage_path: &std::path::Path,
) -> std::collections::HashMap<String, u64> {
    let legacy = usage_path.with_file_name("last-attach-session");
    let mut usage = std::collections::HashMap::new();
    if let Ok(id) = std::fs::read_to_string(&legacy) {
        let id = id.trim();
        if !id.is_empty() {
            usage.insert(id.to_string(), 1);
            let _ = write_session_usage_at(usage_path, &usage);
        }
        let _ = std::fs::remove_file(&legacy);
    }
    usage
}

fn write_session_usage_at(
    path: &std::path::Path,
    usage: &std::collections::HashMap<String, u64>,
) -> std::io::Result<()> {
    let json = serde_json::to_string(usage)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Write-then-rename so an interrupted write cannot corrupt the cache, with
    // a per-process temp name so concurrent writers cannot clobber each other.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Err(error) = std::fs::write(&tmp, json) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// Exclusive advisory lock held across the usage read-modify-write so two
/// attaches finishing at the same time cannot drop a count; dropping the
/// guard closes the file and releases the lock.
struct SessionUsageLock {
    _file: std::fs::File,
}

/// Bounded wait: the attach path must never stall on the cache, so give up
/// after ~100 ms and skip the counter update instead.
fn lock_session_usage(path: &std::path::Path) -> Option<SessionUsageLock> {
    use std::os::unix::io::AsRawFd;

    let lock_path = path.with_file_name("session-usage.lock");
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .ok()?;
    for _ in 0..20 {
        // SAFETY: [Category 8 — FFI] `flock` takes a valid fd from a live
        // `File` and a flag word; `LOCK_NB` makes it non-blocking, and a
        // failure return is retried with the same live fd.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(SessionUsageLock { _file: file });
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    None
}

pub(crate) fn record_session_use(session_id: &str) {
    if let Some(path) = session_usage_path() {
        // Best effort: the attach already succeeded, a lost count only
        // nudges the picker default.
        let _ = record_session_use_at(&path, session_id);
    }
}

/// `Ok(false)` means the lock stayed busy for the whole bounded wait and this
/// count was skipped; `Err` means the cache itself could not be written.
pub(crate) fn record_session_use_at(
    path: &std::path::Path,
    session_id: &str,
) -> std::io::Result<bool> {
    let Some(_lock) = lock_session_usage(path) else {
        return Ok(false);
    };
    let mut usage = read_session_usage_at(path);
    *usage.entry(session_id.to_string()).or_insert(0) += 1;
    write_session_usage_at(path, &usage)?;
    Ok(true)
}

/// Default row of the session picker: the live session with the highest
/// attach count. Sessions are sorted newest-first, so ties and an empty usage
/// map both keep the newest session. `None` only when nothing is live, in
/// which case the caller spawns a new session without showing the picker.
pub(crate) fn default_session_index(
    sessions: &[aish_pty::DaemonSessionInfo],
    usage: &std::collections::HashMap<String, u64>,
) -> Option<usize> {
    let mut best: Option<(usize, u64)> = None;
    for (idx, session) in sessions.iter().enumerate() {
        let count = usage.get(&session.session_id).copied().unwrap_or(0);
        if best.is_none_or(|(_, best_count)| count > best_count) {
            best = Some((idx, count));
        }
    }
    best.map(|(idx, _)| idx)
}

/// Resolve the config path the session actually loaded. Prefer the loader's
/// resolved `config.source_path` (absolute, honors `AISH_CONFIG_DIR`, already
/// set on the fallback model when loading failed); fall back to the explicit
/// `--config` value, then the resolved default. Feeds the welcome panel's
/// "config:" line so it shows the real file — the same path saves target.
pub(crate) fn cli_config_source(config: &aish_config::ConfigModel) -> Option<std::path::PathBuf> {
    if let Some(p) = &config.source_path {
        return Some(std::path::PathBuf::from(p));
    }
    CLI_CONFIG_PATH_EXPLICIT
        .with(|cell| cell.borrow().clone())
        .map_or_else(
            || aish_config::ConfigLoader::default_config_path(),
            std::path::PathBuf::from,
        )
        .into()
}

thread_local! {
    pub(crate) static CLI_CONFIG_PATH_EXPLICIT: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Open a text-input panel to rename a live session. Returns `true` when the
/// name was written to disk (so callers can refresh their session list).
fn rename_session_interactive(session: &aish_pty::DaemonSessionInfo) -> bool {
    use aish_ui::{ChoiceOutcome, ChoicePanel, PanelOutcome, PanelRuntime};

    let short_id = &session.session_id[..8.min(session.session_id.len())];
    let current = session.name.as_deref().unwrap_or("");

    let panel = ChoicePanel::new(
        aish_i18n::t_with_args("shell.live_sessions.rename_title", &{
            let mut a = std::collections::HashMap::new();
            a.insert("id".to_string(), short_id.to_string());
            a
        }),
        if current.is_empty() {
            aish_i18n::t("shell.live_sessions.rename_current_none")
        } else {
            aish_i18n::t_with_args("shell.live_sessions.rename_current_set", &{
                let mut a = std::collections::HashMap::new();
                a.insert("name".to_string(), current.to_string());
                a
            })
        },
        Vec::new(),
    )
    .with_custom_label(aish_i18n::t("shell.live_sessions.rename_input_label"))
    .with_allow_cancel(true)
    .with_allow_empty_custom_input(true)
    .with_footer(aish_i18n::t("shell.live_sessions.rename_input_footer"));

    match PanelRuntime::new().run(panel) {
        Ok(PanelOutcome::Submitted(ChoiceOutcome::CustomInput(name))) => {
            match aish_pty::rename_session(&session.session_id, &name) {
                Ok(()) => {
                    if name.trim().is_empty() {
                        println!(
                            "{}",
                            aish_i18n::t_with_args("shell.live_sessions.rename_cleared", &{
                                let mut a = std::collections::HashMap::new();
                                a.insert("id".to_string(), short_id.to_string());
                                a
                            })
                        );
                    } else {
                        println!(
                            "{}",
                            aish_i18n::t_with_args("shell.live_sessions.rename_done", &{
                                let mut a = std::collections::HashMap::new();
                                a.insert("id".to_string(), short_id.to_string());
                                a.insert("name".to_string(), name.trim().to_string());
                                a
                            })
                        );
                    }
                    true
                }
                Err(e) => {
                    eprintln!(
                        "{}",
                        aish_i18n::t_with_args("shell.live_sessions.rename_failed", &{
                            let mut a = std::collections::HashMap::new();
                            a.insert("err".to_string(), e.to_string());
                            a
                        })
                    );
                    false
                }
            }
        }
        _ => false,
    }
}

pub(crate) fn kill_session_by_id(ids: &[String]) {
    let sessions = aish_pty::discover_sessions();
    if sessions.is_empty() {
        println!("No active PTY sessions.");
        return;
    }

    // No args: list sessions so the user can pick an ID.
    if ids.is_empty() {
        println!("\x1b[1mActive PTY sessions:\x1b[0m");
        for s in &sessions {
            println!("  {} {}", session_label(s), display_cwd(&s.cwd));
        }
        println!("\n\x1b[2mUsage: aish kill <id> [id ...]  ·  aish kill all\x1b[0m");
        return;
    }

    // `aish kill all`
    if ids.len() == 1 && ids[0] == "all" {
        for s in &sessions {
            print!("Killing {} ... ", session_label(s));
            match aish_pty::kill_session(&s.socket_path) {
                Ok(()) => println!("done"),
                Err(e) => println!("failed: {}", e),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        println!("\n{} session(s) terminated.", sessions.len());
        return;
    }

    // Kill each specified ID prefix.
    let mut killed = 0u32;
    let mut errors = 0u32;
    for id in ids {
        let target = sessions
            .iter()
            .find(|s| s.session_id == *id || s.session_id.starts_with(id.as_str()));
        match target {
            Some(s) => {
                print!("Killing {} ... ", session_label(s));
                match aish_pty::kill_session(&s.socket_path) {
                    Ok(()) => {
                        println!("done");
                        killed += 1;
                    }
                    Err(e) => {
                        println!("failed: {}", e);
                        errors += 1;
                    }
                }
            }
            None => {
                eprintln!("Session '{}' not found.", id);
                errors += 1;
            }
        }
    }
    if killed > 0 {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if killed + errors > 1 {
        println!("\n{} killed, {} failed.", killed, errors);
    }
    if errors > 0 {
        std::process::exit(1);
    }
}

fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{}s ago", secs)
    } else if secs < 3600 {
        format!("{}min ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

/// Render a cwd path with the home directory abbreviated to `~`.
fn display_cwd(cwd: &str) -> String {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    if !home.is_empty() && cwd.starts_with(&home) {
        format!("~{}", &cwd[home.len()..])
    } else {
        cwd.to_string()
    }
}

/// Render a session's primary label: its custom name if set, otherwise the
/// 8-char short ID. Used by the attach picker, `live-sessions`, and `kill`.
fn session_label(s: &aish_pty::DaemonSessionInfo) -> String {
    let short_id = &s.session_id[..8.min(s.session_id.len())];
    match &s.name {
        // Bold green name + dim short id, so custom names stand out at a glance.
        Some(n) if !n.is_empty() => {
            format!("\x1b[1;32m{n}\x1b[0m \x1b[2m({short_id})\x1b[0m")
        }
        _ => format!("\x1b[2m{short_id}\x1b[0m"),
    }
}

/// Start a new daemon-backed shell with the selected CLI configuration.
pub(crate) fn run_shell_new(
    config: aish_config::ConfigModel,
    launch_config: &PtyDaemonLaunchConfig,
) {
    if !is_daemon_mode(&config) {
        run_shell_normal(config);
        return;
    }

    if !spawn_daemon_and_attach(launch_config) {
        eprintln!("\x1b[33m[aish] Falling back to standalone shell.\x1b[0m");
        run_shell_normal(config);
    }
}

/// Resume a live daemon session, preserving CLI settings for any later `/new`.
pub(crate) fn run_shell_resume(
    config: aish_config::ConfigModel,
    session_id: &str,
    launch_config: &PtyDaemonLaunchConfig,
) {
    // First check if this is an active daemon session (by UUID or 8-char prefix)
    let sessions = aish_pty::discover_sessions();
    if let Some(session) = sessions
        .iter()
        .find(|s| s.session_id == session_id || s.session_id.starts_with(session_id))
    {
        eprintln!(
            "\x1b[32m[aish] Resuming daemon session {}\x1b[0m",
            &session.session_id[..8.min(session.session_id.len())]
        );
        if run_pty_raw_attach(
            &session.socket_path.to_string_lossy(),
            &session.session_id,
            launch_config,
        ) {
            record_session_use(&session.session_id);
        }
        return;
    }

    // Not a daemon session — fall back to SQLite AI context resume
    eprintln!(
        "\x1b[33m[aish] No active daemon session '{}', resuming AI context.\x1b[0m",
        session_id
    );
    run_shell_normal_resume(config, session_id);
}

fn run_shell_normal_resume(mut config: aish_config::ConfigModel, session_id: &str) {
    // Standalone resume: same watchdog scoping as run_shell_normal — the
    // daemon-attach path above (run_shell_resume) must stay unwatched.
    tty_watchdog::arm_for_interactive();
    let mut config_source = cli_config_source(&config);
    // Auto-trigger setup wizard on first run if config is incomplete
    if aish_shell::needs_interactive_setup(&config) {
        println!("\x1b[33mConfiguration incomplete — launching setup wizard.\x1b[0m\n");
        if !run_setup(&mut config) {
            eprintln!(
                "\n\x1b[33m{}\x1b[0m",
                aish_i18n::t("cli.setup.required_cancelled")
            );
            std::process::exit(1);
        }
        // Same rule as run_shell_normal: after a successful reload the
        // session runs on the wizard's file (config.source_path), so display
        // that path.
        let config_path = config.source_path.clone().map_or_else(
            || aish_config::ConfigLoader::default_config_path(),
            std::path::PathBuf::from,
        );
        if let Ok(loaded) = aish_config::ConfigLoader::load(Some(&config_path)) {
            config = loaded;
            config_source = Some(config_path);
        }
    }

    match aish_shell::AishShell::resume(config, session_id, config_source.as_deref()) {
        Ok(mut shell) => {
            if let Err(e) = shell.run() {
                shell.shutdown();
                eprintln!("Shell error: {}", e);
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!(
                "{}",
                aish_i18n::t_with_args("cli.resume_failed", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("error".to_string(), e.to_string());
                    args
                })
            );
            std::process::exit(1);
        }
    }
}
