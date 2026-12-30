use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use super::model::{Agent, Availability, Consent, Readiness};
use super::run::invoke_program_with;

/// The person's home directory, or `/` when there is none.
pub(super) fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Find an executable by name on `PATH`, then in the usual install spots.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    which_in(name, &path).or_else(|| {
        fallback_dirs()
            .iter()
            .find_map(|dir| which_in(name, dir.as_os_str()))
    })
}

/// Find an executable by name in an explicit search path.
///
/// Takes the path as an argument rather than reading the environment so that a
/// test can look in a temporary directory without mutating global state — two
/// tests setting `PATH` at once would see each other's directories.
///
/// A file is executable if any execute bit is set. Symlinks are followed, which
/// matters because package managers install agents as symlinks.
pub fn which_in(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    // `metadata` follows symlinks, so a link to a real binary counts.
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// The directories to search after `PATH`.
///
/// A supervisor daemon is started by a shell, but not by a *login* shell: its
/// `PATH` is whatever `systemd`/the launcher inherited, which on a desktop
/// typically lacks `~/.local/bin` — the very place `omp`, `opencode` and
/// friends are installed by their own installers. A ticket then reported
/// "no coding agent installed" on a machine where the person runs one all day.
///
/// Only standard install locations are added, and they come after `PATH` so an
/// explicit ordering still wins. `AISH_AGENT_PATH` (colon-separated) prepends
/// entries for a host that keeps agents somewhere else.
pub(super) fn fallback_dirs() -> &'static [PathBuf] {
    static DIRS: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(extra) = std::env::var_os("AISH_AGENT_PATH") {
            dirs.extend(std::env::split_paths(&extra).filter(|d| !d.as_os_str().is_empty()));
        }
        let home = home_dir();
        // Order matters: the per-user prefixes first, because that is where the
        // installers of these CLIs put them.
        for dir in [
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
            home.join(".local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".cargo/bin"),
            home.join(".local/share/nodejs/bin"),
        ] {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    });
    &DIRS
}

/// Probe every external agent once on `PATH` (plus [`fallback_dirs`]).
///
/// The result is path-only: [`Readiness::Unknown`] for everything, which is the
/// cheap answer a caller that only wants to draw a roster can use. Use
/// [`probe_ready`] when the result decides what to dispatch to.
pub fn probe() -> Vec<Availability> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    probe_in(&path)
}

/// Probe every external agent in an explicit search path.
///
/// Returned in escalation order, so the caller can take the first available.
/// `path` is searched first; [`fallback_dirs`] are searched after it, which is
/// what makes a daemon-started probe find a user-installed agent.
pub fn probe_in(path: &std::ffi::OsStr) -> Vec<Availability> {
    Agent::EXTERNAL
        .iter()
        .map(|&agent| Availability {
            agent,
            path: agent.binary().and_then(|name| {
                which_in(name, path).or_else(|| {
                    fallback_dirs()
                        .iter()
                        .find_map(|dir| which_in(name, dir.as_os_str()))
                })
            }),
            readiness: Readiness::Unknown,
        })
        .collect()
}

/// Probe one explicit search path and nothing else.
///
/// The difference from [`probe_in`] is the fallback directories: this variant
/// looks only where it is told, which is what a test needs (the developer's own
/// `~/.local/bin` must not leak into it) and what a caller that wants to honour
/// a deliberately narrow `PATH` needs.
pub fn probe_exact_in(path: &std::ffi::OsStr) -> Vec<Availability> {
    Agent::EXTERNAL
        .iter()
        .map(|&agent| Availability {
            agent,
            path: agent.binary().and_then(|name| which_in(name, path)),
            readiness: Readiness::Unknown,
        })
        .collect()
}

/// Probe and, only when explicitly enabled, prove: every agent found is run once.
///
/// Discovery answers "is there a file". It cannot answer "does this thing work
/// on this machine" — a logged-out CLI is a perfectly executable file. Running
/// the agent once is the only honest test, but it costs a model request per
/// agent, so it is **off by default**: a supervisor must not spend the person's
/// quota to draw a roster, and it must certainly not do so before every
/// dispatch. [`probe`] (path-only, [`Readiness::Unknown`], treated as usable) is
/// the shipped behaviour.
///
/// Opt in with `AISH_AGENT_PREFLIGHT=1` (or `true`/`yes`) for a host that wants
/// a broken agent discovered up front instead of after a failed ticket. The
/// verdict is cached per process, so the spend happens once at most, and a
/// refusal discovered this way is remembered until restart.
pub fn probe_ready() -> Vec<Availability> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    probe_ready_in(&path)
}

/// [`probe_ready`] with an explicit search path.
///
/// Without the opt-in this is exactly [`probe_in`]: the same paths, no process
/// started. The env var is read here rather than at construction so a caller
/// can flip it for one probe in a test.
pub fn probe_ready_in(path: &std::ffi::OsStr) -> Vec<Availability> {
    let found = probe_in(path);
    if !preflight_enabled() {
        return found;
    }
    found
        .into_iter()
        .map(|mut one| {
            if let Some(program) = one.path.clone() {
                one.readiness = preflight(&program, one.agent);
            }
            one
        })
        .collect()
}

/// Whether the operator asked for the (billable) preflight run.
pub fn preflight_enabled() -> bool {
    match std::env::var("AISH_AGENT_PREFLIGHT") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

/// The prompt a preflight run sends. Read-only by construction: it names no
/// file and asks for the tool's own name.
const PREFLIGHT_PROMPT: &str = "Reply with the single word READY. Do not run commands, \
                                do not read files, do not write anything.";

/// How long a preflight run may take.
///
/// A cold CLI start plus one small completion is a few seconds; a minute covers
/// a slow network and still leaves the daemon responsive. A tool that cannot
/// answer inside this is not worth a 600 s ticket.
pub const PREFLIGHT_BUDGET: Duration = Duration::from_secs(60);

/// Run one agent once, harmlessly, and report whether it answered.
///
/// The verdict is sticky per `(program, kind)` for the life of the process: a
/// probe is not repeated for every pass, and two callers that find the same
/// agent share the answer. A refusal is therefore remembered until restart —
/// which is the right scope, because a login does not happen mid-pass.
pub fn preflight(program: &Path, agent: Agent) -> Readiness {
    static CACHE: LazyLock<std::sync::Mutex<HashMap<(PathBuf, Agent), Readiness>>> =
        LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    let key = (program.to_path_buf(), agent);
    if let Some(known) = CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return known;
    }
    let outcome = preflight_uncached(program, agent);
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(key, outcome.clone());
    }
    outcome
}

/// The uncached body of [`preflight`], so a test can observe one run exactly.
fn preflight_uncached(program: &Path, agent: Agent) -> Readiness {
    // A temp dir, not the person's home: the probe must leave nothing behind in
    // a place they would notice.
    let Ok(dir) = temp_probe_dir(agent) else {
        return Readiness::Unknown;
    };
    let outcome = invoke_program_with(
        program,
        agent,
        PREFLIGHT_PROMPT,
        &dir,
        PREFLIGHT_BUDGET,
        Consent::ReadOnly,
    );
    let _ = std::fs::remove_dir_all(&dir);
    match outcome {
        Ok(answer) if !answer.trim().is_empty() => Readiness::Verified,
        Ok(_) => Readiness::Refused("answered with nothing".to_string()),
        Err(failure) => Readiness::Refused(bounded_reason(&failure.to_string())),
    }
}

/// A directory that exists only for one preflight run.
fn temp_probe_dir(agent: Agent) -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    // A process-wide sequence, not the clock: two threads can call this inside
    // the same nanosecond, and a shared probe dir would race the log file
    // (`invoke_program_with` writes `.aish-<agent>.log` into it) and the stub
    // execution itself.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = base.join(format!("aish-preflight-{}-{pid}-{seq}", agent.label()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// A refusal reason small enough for a panel line or a report summary.
fn bounded_reason(text: &str) -> String {
    let one = text.replace('\n', " ");
    let one = one.trim();
    if one.chars().count() <= 200 {
        return one.to_string();
    }
    one.chars().take(200).collect::<String>()
}

/// The first external agent that is installed, if any.
pub fn first_available() -> Option<Availability> {
    probe().into_iter().find(Availability::available)
}
