//! Default system watch for the supervisor board.
//!
//! The board's WATCH pane answers "is the machine healthy?" without the person
//! having to ask. The readings are the closed set in [`aish_supervisor::watch::WatchKind`];
//! this module only turns a kind into a number:
//!
//! | kind              | unit | opens at                 |
//! |-------------------|------|--------------------------|
//! | `disk`            | `%`  | used ≥ 90%               |
//! | `load`            | -    | ≥ 2 × CPU count          |
//! | `memory`          | `%`  | free < 10%               |
//! | `failed_units`    | -    | failed units > 0         |
//! | `command_failures`| `%`  | failed ≥ 50%             |
//! | `work_disk`       | `%`  | used ≥ 90%               |
//!
//! Two rules:
//!
//! 1. **Sampling is split from history.** [`sample_now`] returns one reading per
//!    signal with an empty `history`, and the supervisor appends it to its own
//!    8-point ring. A sampler that kept its own history would be a second source
//!    of truth for the trend line.
//! 2. **Only approved or configured commands run.** Built-in readings use files
//!    and system calls; `systemctl --failed` is a fixed read-only query with a
//!    hard timeout. A `command` monitor runs only after explicit config or a
//!    person-approved card, and is bounded in length, cadence and run time. The
//!    explore plugin never proposes one.
//!
//! Every value is a pure function of the inputs it documents, so the maths is
//! unit-tested against synthetic fixtures instead of whatever this machine
//! happens to be doing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aish_supervisor::watch::{WatchItem, WatchKind, WatchPlan, WatchSpec};
use sysinfo::System;

/// Root filesystem usage, in percent, at which the watch opens.
pub const DISK_LIMIT_PERCENT: f64 = 90.0;

/// Available memory, in percent of total, below which the watch opens.
pub const MEM_LIMIT_PERCENT: f64 = 10.0;

/// Share of recent commands that failed, in percent, at which the watch opens.
pub const CMD_FAIL_LIMIT_PERCENT: f64 = 50.0;

/// Usage of the filesystem holding the supervisor's work root, in percent, at
/// which the watch opens.
pub const WORK_DISK_LIMIT_PERCENT: f64 = 90.0;

/// The 1-minute load average is judged against this multiple of the CPU count:
/// a load of "one per core" is a busy machine, two per core is a falling-over
/// one.
pub const LOAD_LIMIT_FACTOR: f64 = 2.0;

/// The specs of the five signals that need no extra state.
///
/// `command_failures` is built separately because its threshold is fixed and its
/// number comes from the supervisor, but the four here are pure machine
/// readings: their limit is a constant except for `load`, which depends on the
/// core count of the machine at hand.
pub fn default_specs(work_root: Option<&std::path::Path>) -> Vec<WatchSpec> {
    let mut specs = vec![
        WatchSpec::for_kind("disk", "disk /", WatchKind::Disk, DISK_LIMIT_PERCENT),
        WatchSpec::for_kind("load", "load 1m", WatchKind::Load, load_limit(cpu_count())),
        WatchSpec::for_kind("mem", "mem free", WatchKind::Memory, MEM_LIMIT_PERCENT),
        WatchSpec::for_kind("units", "units failed", WatchKind::FailedUnits, 0.0),
        WatchSpec::for_kind(
            "cmdfail",
            "cmd fail",
            WatchKind::CommandFailures,
            CMD_FAIL_LIMIT_PERCENT,
        ),
    ];
    if work_root.is_some() {
        specs.push(WatchSpec::for_kind(
            "workdisk",
            "work disk",
            WatchKind::WorkDisk,
            WORK_DISK_LIMIT_PERCENT,
        ));
    }
    specs
}

/// The shipped board after the `supervisor.watch` edits.
///
/// The config is a *delta*, not a replacement: an entry names a monitor and the
/// fields it changes, and everything it omits keeps the shipped value. That is
/// what makes `- { id: disk, limit: 95 }` a one-line edit instead of a
/// five-field restatement, and it is why dropping an entry restores the shipped
/// signal rather than deleting it.
///
/// An entry whose id is not shipped must name a `kind` and a `limit`; there is
/// nothing to inherit from. A `kind` that does not parse and a threshold the
/// kind rejects are reported in [`WatchPlan::problems`] and skipped, so one bad
/// line costs one monitor instead of the whole board.
pub fn plan(
    config: &aish_config::SupervisorWatchConfig,
    work_root: Option<&std::path::Path>,
) -> WatchPlan {
    let mut plan = WatchPlan {
        specs: default_specs(work_root),
        ..WatchPlan::default()
    };
    for entry in &config.items {
        let id = entry.id.trim();
        if id.is_empty() {
            plan.problems
                .push("supervisor.watch: an entry has no id".to_string());
            continue;
        }
        if plan.names(id) {
            plan.problems.push(format!(
                "supervisor.watch: {id} is listed more than once; only the first valid entry is applied"
            ));
            continue;
        }
        match plan.specs.iter().position(|spec| spec.id == id) {
            Some(index) => {
                if !entry.enabled {
                    plan.specs.remove(index);
                    plan.disabled.push(id.to_string());
                    plan.explicit.push(id.to_string());
                    continue;
                }
                let mut spec = plan.specs[index].clone();
                if let Some(name) = &entry.name {
                    spec.name = name.clone();
                }
                if let Some(kind) = &entry.kind {
                    match kind.parse::<WatchKind>() {
                        Ok(kind) => {
                            if kind != spec.kind {
                                spec = WatchSpec::for_kind(id, spec.name.clone(), kind, spec.limit);
                            }
                        }
                        Err(err) => {
                            plan.problems.push(format!("supervisor.watch: {id}: {err}"));
                            continue;
                        }
                    }
                }
                apply_watch_overrides(&mut spec, entry);
                let spec = spec.trimmed();
                if let Err(err) = spec.validate() {
                    plan.problems.push(format!("supervisor.watch: {id}: {err}"));
                    continue;
                }
                plan.specs[index] = spec;
                plan.explicit.push(id.to_string());
            }
            None => {
                if !entry.enabled {
                    // A monitor that was never shipped has no row to remove;
                    // saying so beats a silent no-op.
                    plan.problems.push(format!(
                        "supervisor.watch: {id} is not a shipped signal; switching it off does nothing"
                    ));
                    continue;
                }
                let Some(kind_text) = entry.kind.as_deref() else {
                    plan.problems.push(format!(
                        "supervisor.watch: {id} is not a shipped signal, so it needs a kind"
                    ));
                    continue;
                };
                let kind = match kind_text.parse::<WatchKind>() {
                    Ok(kind) => kind,
                    Err(err) => {
                        plan.problems.push(format!("supervisor.watch: {id}: {err}"));
                        continue;
                    }
                };
                let Some(limit) = entry.limit else {
                    plan.problems.push(format!(
                        "supervisor.watch: {id} is not a shipped signal, so it needs a limit"
                    ));
                    continue;
                };
                let name = entry.name.clone().unwrap_or_else(|| id.to_string());
                let mut spec = WatchSpec::for_kind(id, name, kind, limit);
                apply_watch_overrides(&mut spec, entry);
                let spec = spec.trimmed();
                if let Err(err) = spec.validate() {
                    plan.problems.push(format!("supervisor.watch: {id}: {err}"));
                    continue;
                }
                plan.specs.push(spec);
                plan.explicit.push(id.to_string());
            }
        }
    }
    plan
}

/// Apply the optional fields a `supervisor.watch.items` entry overrides.
fn apply_watch_overrides(spec: &mut WatchSpec, entry: &aish_config::SupervisorWatchItemConfig) {
    if let Some(limit) = entry.limit {
        spec.limit = limit;
    }
    if let Some(unit) = &entry.unit {
        spec.unit = Some(unit.clone());
    }
    if let Some(above_is_bad) = entry.above_is_bad {
        spec.above_is_bad = Some(above_is_bad);
    }
    if let Some(command) = &entry.command {
        spec.command = command.clone();
    }
    if let Some(interval_secs) = entry.interval_secs {
        spec.interval_secs = interval_secs;
    }
    if let Some(priority) = entry.priority {
        spec.priority = priority;
    }
}

/// Percent of a filesystem's blocks that are in use.
///
/// "Used" is `blocks - blocks_free` (all blocks, not just the ones unprivileged
/// users may allocate): the board reports how full the disk is, not how much
/// root has reserved.
pub fn disk_used_percent(blocks: u64, blocks_free: u64) -> f64 {
    if blocks == 0 {
        return 0.0;
    }
    let used = blocks.saturating_sub(blocks_free);
    100.0 * used as f64 / blocks as f64
}

/// Percent of memory still available.
///
/// A total of zero means the platform did not report memory; that reads as
/// "everything free" so an unreadable value never raises a false alarm.
pub fn memory_available_percent(available: u64, total: u64) -> f64 {
    if total == 0 {
        return 100.0;
    }
    100.0 * (available.min(total) as f64) / total as f64
}

/// The load average that opens the `load` watch for `cpu_count` CPUs.
pub fn load_limit(cpu_count: usize) -> f64 {
    LOAD_LIMIT_FACTOR * (cpu_count.max(1) as f64)
}

/// Counts the units in `systemctl --failed --no-legend --plain` output.
///
/// `--no-legend` drops both the header and the "N loaded units listed." footer,
/// so every non-empty line is one failed unit. A blank or empty output is zero
/// failed units, which is also what a machine without systemd must read as.
pub fn count_failed_units(stdout: &str) -> f64 {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count() as f64
}

/// Seconds between samples.
///
/// The daemon's pass ticks every 500 ms because dispatch wants to be prompt; a
/// filesystem walk and a `systemctl` fork every tick would cost far more than
/// the health trend is worth, so the watch runs at a slower cadence.
pub const SAMPLE_INTERVAL_SECS: u64 = 2;

/// Whether a sample is due, given the last sample time and now.
///
/// `None` means nothing has been sampled yet, which is always due. A clock that
/// moved backwards is also due: sampling an extra time costs one filesystem
/// walk, while trusting the jump would leave the board blind until real time
/// caught up.
pub fn sample_due(last_at: Option<u64>, now: u64) -> bool {
    match last_at {
        None => true,
        Some(last) => now < last || now.saturating_sub(last) >= SAMPLE_INTERVAL_SECS,
    }
}

/// When the last sample was taken, for the daemon's 500 ms pass loop.
static LAST_SAMPLE_AT: Mutex<Option<u64>> = Mutex::new(None);

/// How one sampling pass reaches the board.
///
/// The daemon hands over three functions rather than a supervisor reference:
/// this module must not depend on the supervisor's type, and a test can pass
/// closures that record instead of mutate. `failure_percent` is a reader because
/// the command window lives in the supervisor (it is the only thing that sees
/// the shell's outcomes), and `work_root` is where the extra disk reading is
/// taken from when the daemon has one.
pub struct Pass<'a> {
    /// The supervisor's current failure rate for the person's shell commands.
    pub failure_percent: &'a dyn Fn() -> f64,
    /// The directory whose filesystem `work_disk` measures, when watched.
    pub work_root: Option<std::path::PathBuf>,
    /// The specs the board should currently measure, as the supervisor has them.
    pub specs: Vec<WatchSpec>,
    /// Current board rows, used to respect a command probe's own cadence.
    pub existing: &'a [WatchItem],
}

/// Samples every due signal and hands the readings to `publish`.
///
/// This is the daemon pass loop's entire watch wiring: one call per tick, with
/// the cadence owned here. `publish` receives one reading per signal.
pub fn publish_if_due(pass: &Pass<'_>, publish: impl FnOnce(Vec<WatchItem>)) {
    if let Some(samples) = sample_if_due(pass) {
        publish(samples);
    }
}

/// Samples if [`SAMPLE_INTERVAL_SECS`] have passed since the last sample.
///
/// `None` also means "nothing to measure": a board with no watch specs at all
/// (every default was removed) must not fork `systemctl` every two seconds.
pub fn sample_if_due(pass: &Pass<'_>) -> Option<Vec<WatchItem>> {
    let now = now_secs();
    let mut last = LAST_SAMPLE_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !sample_due(*last, now) {
        return None;
    }
    if pass.specs.is_empty() {
        return None;
    }
    *last = Some(now);
    drop(last);
    Some(sample_specs(pass, now))
}

/// One in-flight or finished custom command probe.
#[derive(Default)]
struct ProbeSlot {
    in_flight: bool,
    ready: Option<f64>,
    /// Identifies the probe that owns this slot; a completion from an older
    /// generation (before a withdraw/reinstall) is ignored.
    generation: u64,
}

static PROBE_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Probe results keyed by watch id and command text, so a spec edit drops the
/// old command's result instead of attributing it to the new one.
static PROBE_SLOTS: Mutex<Option<HashMap<String, ProbeSlot>>> = Mutex::new(None);
static POLICY_WARNED: AtomicBool = AtomicBool::new(false);

fn probe_key(spec: &WatchSpec) -> String {
    format!("{}\0{}", spec.id, spec.command)
}

/// One reading of every requested signal, stamped with the sample time.
///
/// Each item's history contains only this reading; the supervisor merges trends.
/// A custom command probe is skipped while its own interval has not elapsed,
/// returning its existing row unchanged so the merge keeps the old reading.
pub fn sample_specs(pass: &Pass<'_>, at: u64) -> Vec<WatchItem> {
    let has_command = pass
        .specs
        .iter()
        .any(|spec| spec.kind == WatchKind::Command);
    let policy = if has_command {
        match aish_security::try_load_policy(None) {
            Ok(policy) => {
                POLICY_WARNED.store(false, Ordering::Relaxed);
                Some(policy)
            }
            Err(error) => {
                if !POLICY_WARNED.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%error, "supervisor watch: security policy unavailable; command probes skipped");
                }
                None
            }
        }
    } else {
        None
    };
    sample_specs_with_policy(pass, at, policy.as_ref())
}

fn sample_specs_with_policy(
    pass: &Pass<'_>,
    at: u64,
    policy: Option<&aish_security::SecurityPolicy>,
) -> Vec<WatchItem> {
    // Drop slots for watches or commands that are no longer configured.
    let active: std::collections::HashSet<String> = pass
        .specs
        .iter()
        .filter(|spec| spec.kind == WatchKind::Command)
        .map(probe_key)
        .collect();
    {
        let mut slots = PROBE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = slots.as_mut() {
            // A withdrawn watch must not keep a slot alive or let a reinstalled
            // watch consume its old result.
            map.retain(|key, _| active.contains(key));
        }
    }
    let mut samples = Vec::with_capacity(pass.specs.len());
    for spec in &pass.specs {
        if spec.kind == WatchKind::Command {
            let interval = spec.effective_interval_secs();
            if let Some(old) = pass.existing.iter().find(|item| item.id == spec.id) {
                let has_reading = !old.history.is_empty() || old.failed;
                if old.at > 0 && at >= old.at && has_reading && at.saturating_sub(old.at) < interval
                {
                    continue;
                }
            }
            let timeout = Duration::from_secs(aish_supervisor::watch::COMMAND_PROBE_TIMEOUT_SECS);
            let Some(policy) = policy else {
                // Fail closed: an unreadable policy never runs the probe.
                samples.push(WatchItem::sample(spec, f64::NAN, at));
                continue;
            };
            let key = probe_key(spec);
            let generation = PROBE_GENERATION.fetch_add(1, Ordering::Relaxed);
            {
                let mut slots = PROBE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
                let map = slots.get_or_insert_with(HashMap::new);
                if let Some(slot) = map.get_mut(&key) {
                    if let Some(value) = slot.ready.take() {
                        slot.in_flight = false;
                        drop(slots);
                        samples.push(WatchItem::sample(spec, value, at));
                        continue;
                    }
                    if slot.in_flight {
                        // Wait for the background probe; keep the existing row.
                        continue;
                    }
                }
                map.insert(
                    key.clone(),
                    ProbeSlot {
                        in_flight: true,
                        ready: None,
                        generation,
                    },
                );
            }
            let command = spec.command.clone();
            let policy = policy.clone();
            let thread_key = key.clone();
            let spawned = std::thread::Builder::new()
                .name("aish-watch-probe".to_string())
                .spawn(move || {
                    let value = run_command_probe_with_policy(&command, timeout, &policy)
                        .unwrap_or(f64::NAN);
                    let mut slots = PROBE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(slot) = slots.as_mut().and_then(|map| map.get_mut(&thread_key)) {
                        if slot.generation == generation && slot.in_flight {
                            slot.ready = Some(value);
                        }
                    }
                });
            if let Err(error) = spawned {
                tracing::warn!(%error, watch = %spec.id, "supervisor watch: probe thread failed to start");
                let mut slots = PROBE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(map) = slots.as_mut() {
                    map.remove(&key);
                }
                // Report a failed reading so the next due pass retries.
                samples.push(WatchItem::sample(spec, f64::NAN, at));
            }
            continue;
        }
        let value = match spec.kind {
            WatchKind::Disk => root_disk_used_percent(),
            WatchKind::Load => System::load_average().one,
            WatchKind::Memory => memory_free_percent(),
            WatchKind::FailedUnits => failed_unit_count(),
            WatchKind::CommandFailures => (pass.failure_percent)(),
            WatchKind::WorkDisk => pass
                .work_root
                .as_deref()
                .map(disk_used_percent_at)
                .unwrap_or(0.0),
            WatchKind::Command => unreachable!("command probes are handled above"),
        };
        samples.push(WatchItem::sample(spec, value, at));
    }
    samples
}

/// One reading of every default signal, for callers without a `Pass`.
pub fn sample_now() -> Vec<WatchItem> {
    let pass = Pass {
        failure_percent: &|| 0.0,
        work_root: None,
        specs: default_specs(None),
        existing: &[],
    };
    sample_specs(&pass, now_secs())
}

/// Usage of the filesystem that holds `path`; an unreadable path reports 0%.
fn disk_used_percent_at(path: &std::path::Path) -> f64 {
    match nix::sys::statvfs::statvfs(path) {
        Ok(vfs) => disk_used_percent(vfs.blocks(), vfs.blocks_free()),
        Err(_) => 0.0,
    }
}

/// Root filesystem usage; an unreadable filesystem reports 0% used.
fn root_disk_used_percent() -> f64 {
    disk_used_percent_at(std::path::Path::new("/"))
}

/// Logical CPU count, never zero (a zero would make the load limit 0 and open
/// the watch on every sample).
fn cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Available memory as a percent of total.
fn memory_free_percent() -> f64 {
    let mut system = System::new();
    system.refresh_memory();
    memory_available_percent(system.available_memory(), system.total_memory())
}

/// Number of failed systemd units.
///
/// A machine without a reachable systemd bus is not a machine with failures, so
/// any error reads as zero.
fn failed_unit_count() -> f64 {
    match run_systemctl_failed(SYSTEMCTL_TIMEOUT) {
        Some(stdout) => count_failed_units(&stdout),
        None => 0.0,
    }
}

/// How long `systemctl` may take before it is killed and the sample reads zero.
///
/// This runs on the daemon's pass thread, which also dispatches tickets: a
/// wedged systemd bus must cost a missed reading, never a stalled board.
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_millis(1500);

/// Runs `systemctl --failed --no-legend --plain` and returns its stdout.
///
/// `None` on a spawn failure, a non-zero exit (no systemd, no bus), a timeout,
/// or unreadable output. Only a successful, complete listing produces a count,
/// because a partial read would under-report failures.
///
/// The drain runs on its own thread: a machine with hundreds of failed units can
/// outfill the pipe buffer, and a reader that only started after the child
/// exited would deadlock against a child blocked writing.
fn run_systemctl_failed(timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = std::process::Command::new("systemctl")
        .args(["--failed", "--no-legend", "--plain"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        (stdout.read_to_string(&mut buf).is_ok()).then_some(buf)
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // The child is gone either way, so its pipe is closed and the reader ends.
    let output = reader.join().ok().flatten();
    match (status, output) {
        (Some(status), Some(stdout)) if status.success() => Some(stdout),
        _ => None,
    }
}

/// Parses the first whitespace-separated token of a probe's stdout as a finite
/// number. Anything else (`true`, empty output, NaN, inf) is unreadable.
fn parse_probe_number(output: &str) -> Option<f64> {
    let token = output.split_whitespace().next()?;
    let value: f64 = token.parse().ok()?;
    value.is_finite().then_some(value)
}

/// Runs `/bin/sh -c command`, returning the first numeric stdout token.
///
/// Spawn failure, non-zero exit, timeout, or unparseable output all read as
/// `None` (the caller stores a non-finite reading, never a false alarm). Output
/// is drained continuously with a 4 KiB retained byte cap so a chatty command
/// can neither fill memory nor deadlock on a full pipe.
fn run_command_probe_with_policy(
    command: &str,
    timeout: Duration,
    policy: &aish_security::SecurityPolicy,
) -> Option<f64> {
    const MAX_RETAINED_OUTPUT: usize = 4096;
    let actual_cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let request = aish_security::SecurityRequest::ai_command()
        .with_cwd(actual_cwd.clone())
        .with_repo_root(actual_cwd.clone());
    let decision =
        aish_security::SecurityManager::new(policy.clone()).decide_with_request(command, &request);
    if !decision.allow || decision.require_confirmation {
        return None;
    }
    let run = aish_supervisor::process::run_shell_command(
        command,
        &actual_cwd,
        timeout,
        MAX_RETAINED_OUTPUT,
        false,
        || false,
    )
    .ok()?;
    if run.aborted.is_some() {
        return None;
    }
    if !run.status?.success() {
        return None;
    }
    // A retained prefix may cut the first token; never parse a fragment as a
    // complete reading.
    if run.stdout_truncated {
        return None;
    }
    parse_probe_number(&run.stdout)
}

/// Unix seconds, the timestamp unit the board uses.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass<'a>(failure: &'a dyn Fn() -> f64) -> Pass<'a> {
        Pass {
            failure_percent: failure,
            work_root: None,
            specs: default_specs(None),
            existing: &[],
        }
    }

    #[test]
    fn disk_percent_is_used_blocks_over_total() {
        assert_eq!(disk_used_percent(1000, 100), 90.0);
        assert_eq!(disk_used_percent(1000, 1000), 0.0);
        assert_eq!(disk_used_percent(1000, 0), 100.0);
        // A free count above the total (an unprivileged-quota quirk) must not
        // underflow into a huge value.
        assert_eq!(disk_used_percent(1000, 2000), 0.0);
        // An unreadable filesystem is zero, not an alarm.
        assert_eq!(disk_used_percent(0, 0), 0.0);
    }

    #[test]
    fn memory_percent_handles_the_edges() {
        assert_eq!(memory_available_percent(5, 100), 5.0);
        assert_eq!(memory_available_percent(100, 100), 100.0);
        // Unreported memory reads as "all free", never as an alarm.
        assert_eq!(memory_available_percent(0, 0), 100.0);
        assert_eq!(memory_available_percent(500, 100), 100.0);
    }

    #[test]
    fn load_limit_is_twice_the_core_count() {
        assert_eq!(load_limit(4), 8.0);
        assert_eq!(load_limit(1), 2.0);
        // A zero core count would otherwise open the watch on every sample.
        assert_eq!(load_limit(0), 2.0);
    }

    #[test]
    fn failed_units_count_every_non_empty_line() {
        assert_eq!(count_failed_units(""), 0.0);
        assert_eq!(count_failed_units("   \n\n\t\n"), 0.0);
        assert_eq!(
            count_failed_units("nginx.service loaded failed failed"),
            1.0
        );
        assert_eq!(
            count_failed_units(
                "nginx.service    loaded failed failed A web server\n\
                 \n\
                 sshd.service     loaded failed failed OpenSSH server\n"
            ),
            2.0
        );
    }

    #[test]
    fn default_specs_cover_the_machine_signals_with_kind_directions() {
        let specs = default_specs(None);
        let ids: Vec<&str> = specs.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["disk", "load", "mem", "units", "cmdfail"]);
        for spec in &specs {
            assert!(spec.validate().is_ok(), "{spec:?}");
        }
        let by_id = |id: &str| specs.iter().find(|s| s.id == id).expect("spec");
        assert_eq!(by_id("disk").limit, DISK_LIMIT_PERCENT);
        assert!(by_id("disk").above_is_bad_or_kind());
        assert_eq!(by_id("load").limit, load_limit(cpu_count()));
        assert_eq!(by_id("mem").limit, MEM_LIMIT_PERCENT);
        assert!(
            !by_id("mem").above_is_bad_or_kind(),
            "low memory is the alarm"
        );
        assert_eq!(by_id("units").limit, 0.0);
        assert_eq!(by_id("cmdfail").limit, CMD_FAIL_LIMIT_PERCENT);

        // The work disk only exists when the daemon has a work root to measure.
        let with_root = default_specs(Some(std::path::Path::new("/tmp")));
        assert_eq!(with_root.len(), specs.len() + 1);
        assert_eq!(with_root.last().map(|s| s.kind), Some(WatchKind::WorkDisk));
    }

    /// Parse a `supervisor.watch` section the way the config loader would.
    fn watch_config(yaml: &str) -> aish_config::SupervisorWatchConfig {
        serde_yaml::from_str(yaml).expect("watch section must parse")
    }

    #[test]
    fn an_empty_watch_section_keeps_the_shipped_signals() {
        let resolved = plan(&aish_config::SupervisorWatchConfig::default(), None);
        assert_eq!(resolved.specs, default_specs(None));
        assert!(resolved.disabled.is_empty());
        assert!(resolved.explicit.is_empty());
        assert!(resolved.problems.is_empty());
    }

    #[test]
    fn a_threshold_edit_keeps_everything_the_entry_omits() {
        let resolved = plan(
            &watch_config("items:\n  - id: disk\n    limit: 95\n  - id: mem\n    name: free mem\n"),
            None,
        );
        assert!(resolved.problems.is_empty(), "{:?}", resolved.problems);
        let by_id = |id: &str| {
            resolved
                .specs
                .iter()
                .find(|spec| spec.id == id)
                .expect("spec")
        };
        assert_eq!(by_id("disk").limit, 95.0);
        assert_eq!(by_id("disk").name, "disk /", "the shipped name is kept");
        assert_eq!(by_id("disk").kind, WatchKind::Disk);
        assert_eq!(by_id("mem").name, "free mem");
        assert_eq!(
            by_id("mem").limit,
            MEM_LIMIT_PERCENT,
            "the shipped line is kept"
        );
        // Everything the config did not name is untouched.
        assert_eq!(resolved.specs.len(), default_specs(None).len());
        assert_eq!(resolved.explicit, ["disk", "mem"]);
        assert!(resolved.disabled.is_empty());
    }

    #[test]
    fn an_entry_can_switch_a_shipped_signal_off() {
        let resolved = plan(
            &watch_config("items:\n  - id: units\n    enabled: false\n"),
            None,
        );
        assert!(resolved.problems.is_empty(), "{:?}", resolved.problems);
        assert!(!resolved.specs.iter().any(|spec| spec.id == "units"));
        assert_eq!(resolved.disabled, ["units"]);
        assert_eq!(resolved.explicit, ["units"]);
    }

    #[test]
    fn a_new_monitor_needs_a_kind_and_a_limit() {
        let resolved = plan(
            &watch_config(
                "items:\n  - id: workdisk\n    kind: work_disk\n    limit: 80\n    name: work\n",
            ),
            None,
        );
        assert!(resolved.problems.is_empty(), "{:?}", resolved.problems);
        let spec = resolved
            .specs
            .iter()
            .find(|spec| spec.id == "workdisk")
            .expect("the added monitor");
        assert_eq!(spec.kind, WatchKind::WorkDisk);
        assert_eq!(spec.limit, 80.0);
        assert_eq!(spec.name, "work");

        // An id that is neither shipped nor complete cannot be resolved: the
        // entry is reported and skipped, and the rest of the board applies.
        let partial = plan(
            &watch_config("items:\n  - id: custom\n    limit: 80\n  - id: disk\n    limit: 95\n"),
            None,
        );
        assert_eq!(partial.problems.len(), 1, "{:?}", partial.problems);
        assert!(
            partial.problems[0].contains("custom"),
            "{:?}",
            partial.problems
        );
        assert_eq!(
            partial
                .specs
                .iter()
                .find(|s| s.id == "disk")
                .map(|s| s.limit),
            Some(95.0),
            "a bad entry does not cost the good ones"
        );
    }

    #[test]
    fn a_reading_that_cannot_be_measured_is_reported_not_installed() {
        // A kind that does not parse, a percentage out of range, a name that
        // would break the row, and an id with a space: each is one problem and
        // none of them reaches the sampler.
        let resolved = plan(
            &watch_config(
                "items:\n  - id: disk\n    kind: nope\n  - id: mem\n    limit: 140\n  \
                 - id: units\n    name: ''\n  - id: 'has space'\n    kind: load\n    limit: 4\n",
            ),
            None,
        );
        assert_eq!(resolved.problems.len(), 4, "{:?}", resolved.problems);
        assert_eq!(resolved.specs, default_specs(None), "nothing was installed");
        assert!(resolved.explicit.is_empty());
    }

    #[test]
    fn a_duplicate_id_keeps_the_first_entry_and_says_so() {
        let resolved = plan(
            &watch_config("items:\n  - id: disk\n    limit: 95\n  - id: disk\n    limit: 70\n"),
            None,
        );
        assert_eq!(resolved.problems.len(), 1, "{:?}", resolved.problems);
        assert_eq!(
            resolved
                .specs
                .iter()
                .find(|s| s.id == "disk")
                .map(|s| s.limit),
            Some(95.0)
        );
    }

    #[test]
    fn switching_off_an_id_that_was_never_shipped_is_reported() {
        let resolved = plan(
            &watch_config("items:\n  - id: workdisk\n    kind: work_disk\n    enabled: false\n"),
            None,
        );
        // Without a work root there is no `workdisk` row, so there is nothing
        // to switch off; the entry is a no-op with a reason.
        assert_eq!(resolved.problems.len(), 1, "{:?}", resolved.problems);
        assert!(
            resolved.problems[0].contains("workdisk"),
            "{:?}",
            resolved.problems
        );
    }

    #[test]
    fn a_sample_covers_the_requested_specs_and_never_invents_history() {
        let samples = sample_specs(&pass(&|| 25.0), 1_700_000_000);
        let ids: Vec<&str> = samples.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["disk", "load", "mem", "units", "cmdfail"]);

        let by_id = |id: &str| samples.iter().find(|i| i.id == id).expect("item");
        assert_eq!(
            by_id("cmdfail").value,
            25.0,
            "the rate comes from the caller"
        );
        for id in ["disk", "mem", "cmdfail"] {
            let value = by_id(id).value;
            assert!((0.0..=100.0).contains(&value), "{id} = {value}");
        }
        assert!(by_id("load").value >= 0.0);
        assert!(by_id("units").value >= 0.0);

        // A fresh sample contains the current reading, but no earlier readings.
        assert!(samples.iter().all(|i| i.history.as_slice() == [i.value]));
        // One clock for the whole sample: the pane sorts and aligns on it.
        assert!(samples.iter().all(|i| i.at == 1_700_000_000));
        // Every sample carries its kind, so the board can style and describe it.
        assert!(samples.iter().all(|i| i.kind == i.spec().kind));
    }

    #[test]
    fn a_pass_with_no_specs_samples_nothing() {
        let empty = Pass {
            failure_percent: &|| 0.0,
            work_root: None,
            specs: Vec::new(),
            existing: &[],
        };
        // The cadence is not consumed either, so the next real pass is due.
        assert!(sample_if_due(&empty).is_none());
    }

    #[test]
    fn first_sample_is_always_due_then_the_interval_gates_it() {
        assert!(sample_due(None, 1000));

        let last = 1000;
        assert!(!sample_due(Some(last), last));
        assert!(!sample_due(Some(last), last + SAMPLE_INTERVAL_SECS - 1));
        assert!(sample_due(Some(last), last + SAMPLE_INTERVAL_SECS));
        // A clock that jumped backwards must not park sampling forever.
        assert!(sample_due(Some(last), last - 5));
    }

    #[test]
    fn a_readable_work_root_produces_a_reading() {
        let pass = Pass {
            failure_percent: &|| 0.0,
            work_root: Some(std::path::PathBuf::from("/")),
            specs: default_specs(Some(std::path::Path::new("/"))),
            existing: &[],
        };
        let samples = sample_specs(&pass, 5);
        let work = samples
            .iter()
            .find(|i| i.kind == WatchKind::WorkDisk)
            .expect("work disk");
        assert!((0.0..=100.0).contains(&work.value), "{}", work.value);
    }

    #[test]
    fn a_custom_command_monitor_is_resolved_and_validated() {
        let resolved = plan(
            &watch_config(
                "items:\n  - id: http-health\n    name: http 503\n    kind: command\n    command: \"printf '200'\"\n    limit: 500\n    interval_secs: 15\n    priority: 7\n",
            ),
            None,
        );
        assert!(resolved.problems.is_empty(), "{:?}", resolved.problems);
        let spec = resolved
            .specs
            .iter()
            .find(|spec| spec.id == "http-health")
            .expect("custom monitor");
        assert_eq!(spec.kind, WatchKind::Command);
        assert_eq!(spec.command, "printf '200'");
        assert_eq!(spec.limit, 500.0);
        assert_eq!(spec.interval_secs, 15);
        assert_eq!(spec.priority, 7);
        assert_eq!(spec.resolved().interval_secs, 15);
        assert_eq!(spec.unit_or_kind(), "");

        // Missing command or an out-of-range cadence is reported, not installed.
        let invalid = plan(
            &watch_config(
                "items:\n  - id: no-command\n    kind: command\n    limit: 1\n  - id: too-fast\n    kind: command\n    command: echo 1\n    interval_secs: 2\n    limit: 1\n",
            ),
            None,
        );
        assert_eq!(invalid.problems.len(), 2, "{:?}", invalid.problems);
        assert!(!invalid.specs.iter().any(|spec| spec.id == "no-command"));
        assert!(!invalid.specs.iter().any(|spec| spec.id == "too-fast"));
    }

    #[test]
    fn switching_a_shipped_monitor_to_command_resets_kind_defaults() {
        let resolved = plan(
            &watch_config(
                "items:\n  - id: disk\n    kind: command\n    command: \"printf 42\"\n    limit: 1\n",
            ),
            None,
        );
        assert!(resolved.problems.is_empty(), "{:?}", resolved.problems);
        let spec = resolved
            .specs
            .iter()
            .find(|spec| spec.id == "disk")
            .expect("disk spec");
        assert_eq!(spec.kind, WatchKind::Command);
        assert_eq!(spec.unit_or_kind(), "");
        assert!(spec.above_is_bad_or_kind());
        assert_eq!(
            spec.effective_interval_secs(),
            aish_supervisor::watch::DEFAULT_COMMAND_INTERVAL_SECS
        );
    }

    #[test]
    fn probe_number_parsing_rejects_non_finite_or_non_numeric() {
        assert_eq!(parse_probe_number("42\n"), Some(42.0));
        assert_eq!(parse_probe_number("  -3.5 ms\n"), Some(-3.5));
        assert_eq!(parse_probe_number("NaN"), None);
        assert_eq!(parse_probe_number("inf"), None);
        assert_eq!(parse_probe_number("ok"), None);
        assert_eq!(parse_probe_number(""), None);
    }

    #[test]
    fn a_command_probe_reads_stdout_and_honors_timeout() {
        let policy = aish_security::SecurityPolicy::default();
        assert_eq!(
            run_command_probe_with_policy("printf '7.5\\n'", Duration::from_secs(1), &policy),
            Some(7.5)
        );
        assert_eq!(
            run_command_probe_with_policy("printf 'not-a-number'", Duration::from_secs(1), &policy),
            None
        );
        assert_eq!(
            run_command_probe_with_policy("exit 3", Duration::from_secs(1), &policy),
            None
        );
        assert_eq!(
            run_command_probe_with_policy("sleep 2", Duration::from_millis(80), &policy),
            None
        );
    }

    /// Poll the background command probe until its result is published.
    fn sample_until_probe_returns(
        pass: &Pass<'_>,
        at: u64,
        policy: &aish_security::SecurityPolicy,
    ) -> Vec<WatchItem> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let samples = sample_specs_with_policy(pass, at, Some(policy));
            if !samples.is_empty() || Instant::now() >= deadline {
                return samples;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_command_probe_respects_its_interval_and_returns_old_row_when_skipped() {
        let policy = aish_security::SecurityPolicy::default();
        let spec = WatchSpec::command("custom", "custom", "printf '7\\n'", "", 10.0, true, 10);
        let pass = Pass {
            failure_percent: &|| 0.0,
            work_root: None,
            specs: vec![spec.clone()],
            existing: &[],
        };
        let first = sample_until_probe_returns(&pass, 100, &policy);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].value, 7.0);
        assert_eq!(first[0].at, 100);

        let old = WatchItem::sample(&spec, 5.0, 100);
        let existing = [old];
        let waiting = Pass {
            failure_percent: &|| 0.0,
            work_root: None,
            specs: vec![spec.clone()],
            existing: &existing,
        };
        let skipped = sample_specs_with_policy(&waiting, 105, Some(&policy));
        assert!(skipped.is_empty(), "not due yet: no sample emitted");
        let merged = aish_supervisor::watch::merge_samples(existing.to_vec(), skipped);
        assert_eq!(merged[0].at, 100);
        assert_eq!(merged[0].value, 5.0, "the existing command row is kept");
        let due = sample_until_probe_returns(&waiting, 110, &policy);
        assert_eq!(due[0].at, 110);
        assert_eq!(due[0].value, 7.0, "due again: run the probe");
    }
}
