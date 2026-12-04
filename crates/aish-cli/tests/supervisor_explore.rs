//! End-to-end tests for the autonomous exploration plugin: a real
//! `aish --supervisor-daemon`, a real socket, the real sampler and the real
//! store.
//!
//! The plugin's job is narrow and every part of it is observable from outside
//! the process, which is what makes these tests worth their runtime:
//!
//! - it proposes **one** monitor, as a `proposed_watch` card, and the board does
//!   not gain a row until a person approves that card;
//! - a denial is remembered, so the same suggestion is not raised again;
//! - `supervisor.explore.enabled: false` stops suggestions and leaves the shipped
//!   signals exactly as they were;
//! - a shipped signal a person removed stays removed across a daemon restart.
//!
//! The evidence is manufactured through the one input the plugin actually reads
//! besides its own definitions: the `cmdfail` rate, which the shell reports over
//! IPC (`RecordCommand`). Ten outcomes with four failures put the watch at 40%,
//! inside the 10-point band below its 50% line, so no model and no fabricated
//! reading is involved — the daemon computes the band from numbers this test
//! produced.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a test waits for the daemon socket to appear.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a proposal may take to appear: the sampler runs every 2s.
const PROPOSE_TIMEOUT: Duration = Duration::from_secs(15);

/// Serializes the daemon tests: each spawns a real process that binds a socket
/// and samples the machine's clock.
static SERIAL: Mutex<()> = Mutex::new(());

/// The exploration section a test wants, merged with the base config.
const BASE_CONFIG: &str = "model: probe-model\n\
api_key: probe-key\n\
api_base: http://127.0.0.1:9/v1\n\
check_update_on_startup: false\n";

/// A daemon on a temp sandbox, killed on drop.
struct Daemon {
    child: Child,
    socket: PathBuf,
    root: PathBuf,
}

impl Daemon {
    /// Start a daemon whose `supervisor.explore` section is `explore_yaml`.
    fn start(case: &str, explore_yaml: &str) -> Self {
        Self::start_with_supervisor(case, &format!("  explore:\n{explore_yaml}"))
    }

    /// Start a daemon with a whole `supervisor:` section body (already
    /// indented under the key).
    fn start_with_supervisor(case: &str, supervisor_yaml: &str) -> Self {
        let bin = aish_binary();
        let root = std::env::temp_dir().join(format!("aish-ex-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = root.join("config/aish");
        let run = root.join("run");
        for dir in [
            &config,
            &run,
            &root.join("data"),
            &root.join("state"),
            &root.join("work"),
        ] {
            std::fs::create_dir_all(dir).expect("sandbox dirs");
        }
        std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("run perms");
        let yaml = format!("{BASE_CONFIG}supervisor:\n{supervisor_yaml}");
        std::fs::write(config.join("config.yaml"), yaml).expect("config");
        let socket = run.join("supervisor.sock");
        let child = Command::new(&bin)
            .arg("--supervisor-daemon")
            .arg("--supervisor-socket")
            .arg(&socket)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", &root)
            .env("SHELL", "/bin/bash")
            .env("AISH_CONFIG_DIR", &config)
            .env("AISH_SUPERVISOR_WORK_ROOT", root.join("work"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .env("RUST_LOG", "off")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(root.join("daemon.log")).expect("log"))
            .current_dir(&root)
            .process_group(0)
            .spawn()
            .expect("spawn daemon");
        let daemon = Self {
            child,
            socket,
            root,
        };
        daemon.wait_ready();
        daemon
    }

    /// Restart the same sandbox (same config, same store) after a SIGKILL.
    fn restart_after_kill(&mut self) {
        // SAFETY: the pid is valid until `wait`.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGKILL) };
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
        let config = self.root.join("config/aish");
        let run = self.root.join("run");
        let child = Command::new(aish_binary())
            .arg("--supervisor-daemon")
            .arg("--supervisor-socket")
            .arg(&self.socket)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", &self.root)
            .env("SHELL", "/bin/bash")
            .env("AISH_CONFIG_DIR", &config)
            .env("AISH_SUPERVISOR_WORK_ROOT", self.root.join("work"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .env("RUST_LOG", "off")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(&self.root)
            .process_group(0)
            .spawn()
            .expect("spawn daemon");
        self.child = child;
        self.wait_ready();
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + READY_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(&self.socket) {
                if client.ping() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!(
            "daemon never became ready at {:?}; log: {}",
            self.socket,
            std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
        );
    }

    fn client(&self) -> Client {
        Client::connect(&self.socket).expect("connect")
    }

    /// The sandbox's `config.yaml`, for a test that rewrites the section.
    fn config_path(&self) -> PathBuf {
        self.root.join("config/aish/config.yaml")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let log = std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default();
        if !log.is_empty() {
            eprintln!("daemon log [{}]: {log}", self.root.display());
        }
        if let Ok(mut client) = Client::connect(&self.socket) {
            client.shutdown();
        }
        // SAFETY: the pid is valid until `wait`.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGKILL) };
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn aish_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AISH_TEST_BIN") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_aish"))
}

/// A newline-JSON client, mirroring what the shell's DaemonClient does.
struct Client {
    stream: UnixStream,
}

impl Client {
    fn connect(socket: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        Ok(Self { stream })
    }

    fn call(&mut self, op: &str, args: serde_json::Value) -> serde_json::Value {
        let req = if args.is_null() {
            serde_json::json!({ "op": op })
        } else {
            serde_json::json!({ "op": op, "args": args })
        };
        let request = serde_json::json!({ "id": "t", "req": req });
        self.stream
            .write_all(format!("{request}\n").as_bytes())
            .expect("write");
        self.stream.flush().ok();
        let mut reader = BufReader::new(self.stream.try_clone().expect("clone"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read");
        serde_json::from_str(line.trim_end()).expect("valid response")
    }

    fn ping(&mut self) -> bool {
        self.call("Ping", serde_json::Value::Null)["ok"] == "Yes"
    }

    fn view(&mut self) -> serde_json::Value {
        let response = self.call("View", serde_json::Value::Null);
        assert_eq!(response["ok"], "Yes", "view refused: {response}");
        response["payload"].clone()
    }

    fn shutdown(&mut self) {
        self.call("Shutdown", serde_json::Value::Null);
    }
}

/// Report ten shell command outcomes, four of them failures.
///
/// Ten outcomes with four failures is 40%: inside the ten-point band below the
/// shipped 50% `cmdfail` line, and on the near side of it (a reading past the
/// line is an alarm, not something to approach).
fn four_failures_in_ten(client: &mut Client) {
    for ok in [
        false, true, false, true, false, true, false, true, true, true,
    ] {
        let response = client.call("RecordCommand", serde_json::json!({ "ok": ok }));
        assert_eq!(response["ok"], "Yes", "RecordCommand refused: {response}");
    }
}

/// Exclude machine-dependent signals before the first exploration pass.
fn cmdfail_daemon(case: &str) -> Daemon {
    Daemon::start_with_supervisor(
        case,
        "  explore: {enabled: true, interval_secs: 0, recurrences: 1, margin_percent: 10}\n  watch:\n    items:\n      - {id: disk, enabled: false}\n      - {id: load, enabled: false}\n      - {id: mem, enabled: false}\n      - {id: units, enabled: false}\n      - {id: workdisk, enabled: false}\n",
    )
}

/// The pending watch cards, as the panel reads them.
fn pending_watch_cards(view: &serde_json::Value) -> Vec<serde_json::Value> {
    view["decisions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|card| card["kind"] == "proposed_watch" && card["state"] == "pending")
        .collect()
}

/// The watch rows' ids.
fn watch_ids(view: &serde_json::Value) -> Vec<String> {
    view["watch"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|row| row["id"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn wait_for(mut probe: impl FnMut() -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if probe() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    probe()
}

#[test]
fn a_sustained_approach_raises_one_card_and_installs_nothing() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // One recurrence and no interval: the trend is the single reading the test
    // manufactured, and the plugin may speak as soon as it has sampled it.
    let daemon = cmdfail_daemon("propose");
    four_failures_in_ten(&mut daemon.client());

    let found = wait_for(
        || {
            let mut client = daemon.client();
            !pending_watch_cards(&client.view()).is_empty()
        },
        PROPOSE_TIMEOUT,
    );
    let mut client = daemon.client();
    let view = client.view();
    assert!(
        found,
        "the plugin must propose from a sustained approach: {view}"
    );

    let cards = pending_watch_cards(&view);
    assert_eq!(cards.len(), 1, "one question at a time: {cards:?}");
    let spec = &cards[0]["watch"];
    assert_eq!(spec["kind"], "command_failures");
    assert_eq!(spec["limit"], 40.0, "the line is the observed reading");
    assert!(
        cards[0]["why"].as_str().unwrap_or_default().contains("40"),
        "the card carries its evidence: {}",
        cards[0]["why"]
    );

    // The card is a question, not a monitor: the board must not have gained a
    // row, and the sampler must never have heard of the proposed id.
    assert!(
        !watch_ids(&view).contains(&"cmdfail-early-40".to_string()),
        "a pending proposal is never sampled: {:?}",
        watch_ids(&view)
    );

    // And the plugin reports itself as on, having proposed once.
    assert_eq!(view["explore"]["enabled"], true);
    assert_eq!(view["explore"]["proposals"], 1);
}

#[test]
fn approving_the_card_installs_the_monitor_with_the_proposed_line() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = cmdfail_daemon("approve");
    four_failures_in_ten(&mut daemon.client());

    let card = wait_for(
        || {
            let mut client = daemon.client();
            !pending_watch_cards(&client.view()).is_empty()
        },
        PROPOSE_TIMEOUT,
    );
    assert!(card, "no proposal to approve");
    let mut client = daemon.client();
    let decision = pending_watch_cards(&client.view())[0]["id"]
        .as_str()
        .expect("card id")
        .to_string();

    let approved = client.call(
        "Decide",
        serde_json::json!({ "decision": decision, "approve": true }),
    );
    assert_eq!(approved["ok"], "Yes", "approve refused: {approved}");

    // The monitor exists, belongs to the person's approval, and keeps the line
    // the card showed rather than the shipped 50%.
    let installed = wait_for(
        || {
            let mut client = daemon.client();
            client.view()["watch"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|row| row["id"] == "cmdfail-early-40")
        },
        PROPOSE_TIMEOUT,
    );
    let view = client.view();
    assert!(installed, "approval must install the monitor: {view}");
    let row = view["watch"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|row| row["id"] == "cmdfail-early-40")
        .expect("row");
    assert_eq!(row["origin"], "proposed");
    assert_eq!(row["limit"], 40.0);
    assert!(
        pending_watch_cards(&view).is_empty(),
        "the answered card is no longer pending"
    );
}

#[test]
fn a_denied_proposal_is_remembered_and_not_raised_again() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = cmdfail_daemon("deny");
    four_failures_in_ten(&mut daemon.client());

    assert!(
        wait_for(
            || {
                let mut client = daemon.client();
                !pending_watch_cards(&client.view()).is_empty()
            },
            PROPOSE_TIMEOUT
        ),
        "no proposal to deny"
    );
    let mut client = daemon.client();
    let decision = pending_watch_cards(&client.view())[0]["id"]
        .as_str()
        .expect("card id")
        .to_string();
    let denied = client.call(
        "Decide",
        serde_json::json!({ "decision": decision, "approve": false }),
    );
    assert_eq!(denied["ok"], "Yes", "deny refused: {denied}");

    // Several sampling passes later the same evidence must still be silent.
    std::thread::sleep(Duration::from_secs(5));
    let view = client.view();
    assert!(
        pending_watch_cards(&view).is_empty(),
        "a refusal is an answer for good: {view}"
    );
    assert!(
        !watch_ids(&view).contains(&"cmdfail-early-40".to_string()),
        "a denied proposal installs nothing: {:?}",
        watch_ids(&view)
    );
    assert_eq!(
        view["explore"]["refusals"], 1,
        "the refusal is part of the plugin's durable memory"
    );
}

#[test]
fn the_off_switch_stops_proposals_and_leaves_the_shipped_signals_alone() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // The same evidence that produced a card in the tests above, with the
    // plugin switched off: nothing may be proposed, and every shipped signal
    // must still be on the board and sampled.
    let daemon = Daemon::start(
        "off",
        "    enabled: false\n    interval_secs: 0\n    recurrences: 1\n    margin_percent: 10\n",
    );
    four_failures_in_ten(&mut daemon.client());
    std::thread::sleep(Duration::from_secs(5));

    let mut client = daemon.client();
    let view = client.view();
    assert!(
        pending_watch_cards(&view).is_empty(),
        "a disabled plugin proposes nothing: {view}"
    );
    assert_eq!(view["explore"]["enabled"], false);
    assert_eq!(view["explore"]["proposals"], 0);

    let ids = watch_ids(&view);
    for expected in ["disk", "load", "mem", "units", "cmdfail"] {
        assert!(
            ids.contains(&expected.to_string()),
            "{expected} missing from the shipped signals: {ids:?}"
        );
    }
    // The shipped signals are still being sampled, not merely listed: the
    // `cmdfail` reading is the 40% the test produced.
    let cmdfail = view["watch"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|row| row["id"] == "cmdfail")
        .expect("cmdfail row");
    assert_eq!(cmdfail["pending"], false, "the sampler is still running");
    assert_eq!(cmdfail["value"], 40.0);
    assert_eq!(cmdfail["limit"], 50.0, "the off switch moves no threshold");
}

#[test]
fn a_removed_shipped_signal_stays_removed_across_a_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut daemon = Daemon::start("removed", "    enabled: true\n");
    {
        let mut client = daemon.client();
        // The seeded board, then one signal deleted by hand.
        assert!(watch_ids(&client.view()).contains(&"disk".to_string()));
        let removed = client.call("RemoveWatch", serde_json::json!({ "watch": "disk" }));
        assert_eq!(removed["ok"], "Yes", "remove refused: {removed}");
        assert!(!watch_ids(&client.view()).contains(&"disk".to_string()));
    }

    daemon.restart_after_kill();

    let mut client = daemon.client();
    let ids = watch_ids(&client.view());
    assert!(
        !ids.contains(&"disk".to_string()),
        "reseeding must not undo the person's edit: {ids:?}"
    );
    assert!(
        ids.contains(&"load".to_string()),
        "the other shipped signals come back: {ids:?}"
    );
}

/// The `supervisor.watch` section is a delta on the shipped signals, and the
/// daemon applies it on every start — including a restart that restores a
/// board written by the previous run.
#[test]
fn the_watch_section_edits_the_shipped_board_and_survives_a_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut daemon = Daemon::start_with_supervisor(
        "watchcfg",
        "  watch:\n    items:\n      - id: disk\n        limit: 95\n      \
         - id: units\n        enabled: false\n",
    );
    {
        let mut client = daemon.client();
        let view = client.view();
        let rows = view["watch"].as_array().cloned().unwrap_or_default();
        let row = |id: &str| rows.iter().find(|row| row["id"] == id).cloned();
        assert_eq!(
            row("disk").and_then(|row| row["limit"].as_f64()),
            Some(95.0),
            "the config's line is the one measured: {rows:?}"
        );
        assert!(
            row("units").is_none(),
            "an entry with `enabled: false` switches the shipped signal off: {rows:?}"
        );
        assert_eq!(
            row("mem").and_then(|row| row["limit"].as_f64()),
            Some(10.0),
            "an entry edits only what it names: {rows:?}"
        );

        // A row deleted from the board is a later decision than the config
        // entry, so the config wins on the next start.
        let removed = client.call("RemoveWatch", serde_json::json!({ "watch": "disk" }));
        assert_eq!(removed["ok"], "Yes", "remove refused: {removed}");
        assert!(!watch_ids(&client.view()).contains(&"disk".to_string()));
    }

    daemon.restart_after_kill();

    let mut client = daemon.client();
    let view = client.view();
    let rows = view["watch"].as_array().cloned().unwrap_or_default();
    let row = |id: &str| rows.iter().find(|row| row["id"] == id).cloned();
    assert_eq!(
        row("disk").and_then(|row| row["limit"].as_f64()),
        Some(95.0),
        "a config-named signal returns with the config's line: {rows:?}"
    );
    assert!(
        row("units").is_none(),
        "the switched-off signal stays off across a restart: {rows:?}"
    );
    // The rest of the board is untouched by the section.
    for expected in ["load", "mem", "cmdfail"] {
        assert!(
            row(expected).is_some(),
            "{expected} missing after the config edit: {rows:?}"
        );
    }
}

/// Dropping the entry brings the shipped signal back: `enabled: false` is a
/// config statement, not a permanent refusal like a row deleted in the panel.
#[test]
fn removing_a_watch_entry_restores_the_shipped_signal() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut daemon = Daemon::start_with_supervisor(
        "watchdrop",
        "  watch:\n    items:\n      - id: units\n        enabled: false\n",
    );
    assert!(!watch_ids(&daemon.client().view()).contains(&"units".to_string()));

    // Rewrite the config without the entry and restart: the shipped signal is
    // back, because switching it off was never recorded as a removal.
    let config = daemon.config_path();
    std::fs::write(
        &config,
        format!("{BASE_CONFIG}supervisor:\n  watch: {{}}\n"),
    )
    .expect("rewrite config");
    daemon.restart_after_kill();

    let ids = watch_ids(&daemon.client().view());
    assert!(
        ids.contains(&"units".to_string()),
        "dropping the entry restores the shipped signal: {ids:?}"
    );
}
