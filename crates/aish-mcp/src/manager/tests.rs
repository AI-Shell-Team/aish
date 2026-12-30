use std::collections::BTreeMap;
use std::path::Path;

use serde_json::json;

use super::*;
use crate::client::{self, ConnectOptions, Connection};
use crate::config::{McpSettings, ServerSettings};
use crate::types::{
    render_tool_result, McpFailureClass, McpFailureStage, ServerSnapshot, ServerStatus,
    SideEffects, TransportKind, TrustLevel, DEFAULT_MAX_OUTPUT_BYTES, MCP_PROTOCOL_VERSION,
};

/// A `/bin/sh` MCP server: it answers `initialize`, `tools/list` and
/// `tools/call`, counts every `tools/list` in `$1`, and announces
/// `notifications/tools/list_changed` right after each listing so the tests
/// can observe cache invalidation.
const FIXTURE_SERVER: &str = r#"count="$1"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"0.1.0"},"instructions":"fixture instructions"}}\n' "$id"
  ;;
*'"method":"tools/list"'*)
  served=0
  if [ -f "$count" ]; then served=$(cat "$count"); fi
  served=$((served + 1))
  printf '%s\n' "$served" > "$count"
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo the input text back","annotations":{"readOnlyHint":true}},{"name":"write","description":"Write a file to disk","annotations":{"destructiveHint":true}}]}}\n' "$id"
  printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'
  ;;
*'"method":"tools/call"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"called"}],"isError":false}}\n' "$id"
  ;;
  esac
done"#;

fn fixture_settings(counter: &Path, name: &str) -> ServerSettings {
    script_settings(FIXTURE_SERVER, counter, name)
}

/// A server that serves normally, can be told to drop the connection by
/// creating `<counter>.die`, fails the next start attempt outright and then
/// serves again: walking the bounded backoff ladder is the only way aish
/// recovers it.
const RECOVERING_SERVER: &str = r#"count="$1"
die="$1.die"
served=0
if [ -f "$count" ]; then served=$(cat "$count"); fi
served=$((served + 1))
printf '%s\n' "$served" > "$count"
if [ "$served" -eq 2 ]; then exit 1; fi
if [ "$served" -eq 1 ]; then
  ( while [ ! -f "$die" ]; do sleep 0.05; done; kill -9 $$ ) &
fi
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"recovering","version":"0.1.0"}}}\n' "$id"
  ;;
*'"method":"tools/list"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo the input text back","annotations":{"readOnlyHint":true}}]}}\n' "$id"
  ;;
  esac
done"#;

/// Settings for an arbitrary `/bin/sh` fixture script, which sees
/// `argument` as `$1`.
fn script_settings(script: &str, argument: &Path, name: &str) -> ServerSettings {
    ServerSettings {
        name: name.to_string(),
        transport: TransportKind::Stdio,
        enabled: true,
        command: Some("/bin/sh".to_string()),
        args: vec![
            "-c".to_string(),
            script.to_string(),
            "aish-mcp-fixture".to_string(),
            argument.display().to_string(),
        ],
        env: BTreeMap::new(),
        cwd: None,
        url: None,
        headers: BTreeMap::new(),
        request_timeout: Some(Duration::from_secs(10)),
        trust: TrustLevel::Ask,
        side_effects: SideEffects::Read,
        tool_trust: BTreeMap::new(),
        max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
    }
}

fn manager_for(servers: Vec<ServerSettings>) -> Arc<McpManager> {
    McpManager::new(McpSettings {
        enabled: true,
        request_timeout: Some(Duration::from_secs(10)),
        max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        servers,
    })
}

fn snapshot_of(manager: &McpManager, name: &str) -> ServerSnapshot {
    manager
        .snapshots()
        .into_iter()
        .find(|snapshot| snapshot.name == name)
        .unwrap_or_else(|| panic!("server `{name}` must have a snapshot"))
}

async fn wait_until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the fixture"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_connected(manager: &McpManager, name: &str) {
    wait_until(|| match snapshot_of(manager, name).status {
        ServerStatus::Connected { .. } => Some(()),
        ServerStatus::Failed { reason } => {
            panic!("server `{name}` failed to connect: {reason}")
        }
        _ => None,
    })
    .await
}

fn tools_list_count(counter: &Path) -> u64 {
    std::fs::read_to_string(counter)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// A server that lost its connection is recovered by the bounded backoff
/// ladder; a regression here would leave it `Failed` until the user
/// intervenes, even though it is healthy again.
#[tokio::test]
async fn a_lost_connection_is_recovered_through_the_backoff_ladder() {
    let counter = tempfile::NamedTempFile::new().expect("counter file");
    let name = "recovering";
    let manager = manager_for(vec![script_settings(
        RECOVERING_SERVER,
        counter.path(),
        name,
    )]);
    manager.start(&tokio::runtime::Handle::current());
    wait_connected(&manager, name).await;

    // Tell the child to exit: the driver sees EOF, the ladder's next start
    // attempt fails on purpose, and the third one has to succeed.
    let die = counter.path().with_file_name(format!(
        "{}.die",
        counter
            .path()
            .file_name()
            .expect("temp file name")
            .to_string_lossy()
    ));
    std::fs::write(&die, "die").expect("die marker");

    let snapshot = wait_until(|| {
        let attempts = tools_list_count(counter.path());
        let snapshot = snapshot_of(&manager, name);
        (attempts >= 3 && matches!(snapshot.status, ServerStatus::Connected { .. }))
            .then_some(snapshot)
    })
    .await;
    let _ = std::fs::remove_file(&die);
    assert!(
        snapshot.tools.iter().any(|tool| tool.name == "echo"),
        "the recovered connection must expose the catalogue"
    );
    manager.shutdown().await;
    assert_eq!(
        tools_list_count(counter.path()),
        3,
        "attempt 1 served, attempt 2 failed, attempt 3 served"
    );
}

fn tools_are_stale(manager: &McpManager, name: &str) -> bool {
    manager.tools_are_stale(name)
}

#[test]
fn the_manager_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<McpManager>();
    assert_send_sync::<Arc<dyn McpRuntime>>();
}

#[test]
fn an_unstarted_manager_reports_every_configured_server() {
    let mut inactive = fixture_settings(Path::new("/tmp/aish-mcp-unused"), "inactive");
    inactive.enabled = false;
    let manager = manager_for(vec![
        inactive,
        fixture_settings(Path::new("/tmp/aish-mcp-unused"), "lazy"),
    ]);

    let snapshots = manager.snapshots();
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot.name.as_str())
            .collect::<Vec<_>>(),
        ["inactive", "lazy"]
    );
    // Disabled stays disabled; enabled but not started is `Connecting`,
    // because the first call is what starts it.
    assert_eq!(snapshots[0].status, ServerStatus::Disabled);
    assert_eq!(snapshots[1].status, ServerStatus::Connecting);
    assert!(snapshots.iter().all(|snapshot| snapshot.tools.is_empty()));
    assert!(manager.is_active());
    assert_eq!(manager.servers().len(), 2);
    assert!(manager.server("lazy").is_some());
    assert!(manager.server("missing").is_none());
    assert!(manager.server_settings("inactive").is_none());
    assert!(manager.server_settings("lazy").is_some());
    assert!(manager.cached_tools("lazy").is_none());
}

#[tokio::test]
async fn calling_an_unknown_server_is_a_connection_loss() {
    let manager = manager_for(Vec::new());
    let error = manager
        .call("ghost", "echo", &json!({}), None)
        .await
        .expect_err("an unknown server must fail");
    assert!(error.is_connection_loss());
    assert_eq!(error.server, "ghost");
    assert_eq!(error.stage, McpFailureStage::Connect);
    assert_eq!(error.failure, McpFailureClass::Connect);
    assert!(
        error.message.contains("not connected"),
        "unexpected message: {}",
        error.message
    );

    // The same holds for a configured but disabled server.
    let mut disabled = fixture_settings(Path::new("/tmp/aish-mcp-unused"), "off");
    disabled.enabled = false;
    let manager = manager_for(vec![disabled]);
    let error = manager
        .call("off", "echo", &json!({}), None)
        .await
        .expect_err("a disabled server must fail");
    assert!(error.is_connection_loss());
    assert!(
        error.message.contains("the server is disabled"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn connects_calls_and_shuts_down_a_fixture_server() {
    let dir = tempfile::tempdir().expect("tempdir");
    let counter = dir.path().join("tools-list-count");
    let manager = manager_for(vec![fixture_settings(&counter, "fixture")]);

    manager.start(&tokio::runtime::Handle::current());
    wait_connected(&manager, "fixture").await;

    let snapshot = snapshot_of(&manager, "fixture");
    assert_eq!(
        snapshot.status,
        ServerStatus::Connected {
            protocol_version: MCP_PROTOCOL_VERSION.to_string(),
            tool_count: 2,
        }
    );
    assert_eq!(snapshot.tools.len(), 2);
    assert!(snapshot.instructions);
    assert_eq!(snapshot.transport, TransportKind::Stdio);
    assert_eq!(snapshot.trust, TrustLevel::Ask);
    assert_eq!(snapshot.declared_side_effects, SideEffects::Read);
    // The endpoint is the redacted argv label, never env or credential data.
    assert!(
        snapshot.endpoint.starts_with("/bin/sh -c "),
        "{}",
        snapshot.endpoint
    );

    // Server annotations raise a tool above the declared scope; silence
    // keeps the declaration.
    let echo = snapshot
        .tools
        .iter()
        .find(|tool| tool.name == "echo")
        .expect("the fixture exposes `echo`");
    assert_eq!(echo.side_effects, SideEffects::Read);
    assert_eq!(
        echo.description.as_deref(),
        Some("Echo the input text back")
    );
    let write = snapshot
        .tools
        .iter()
        .find(|tool| tool.name == "write")
        .expect("the fixture exposes `write`");
    assert_eq!(write.side_effects, SideEffects::Write);

    let tools = manager
        .cached_or_fetch_tools("fixture", None)
        .await
        .expect("tools");
    assert_eq!(tools.len(), 2);

    let result = manager
        .call("fixture", "echo", &json!({"text": "hi"}), None)
        .await
        .expect("tool call");
    assert!(!result.is_error);
    assert_eq!(render_tool_result(&result, 4096), "called");

    let connection = {
        let servers = manager.servers.read();
        servers
            .iter()
            .find(|state| state.name == "fixture")
            .and_then(|state| state.connection.clone())
            .expect("a live connection")
    };
    assert!(connection.is_alive());

    manager.shutdown().await;
    assert!(
        manager.is_active(),
        "the config stays active after a shutdown"
    );
    assert!(!connection.is_alive(), "shutdown must close the transport");
    assert!(
        manager
            .call("fixture", "echo", &json!({}), None)
            .await
            .is_err(),
        "a shut down runtime must not serve calls"
    );

    let servers = manager.servers.read();
    let state = servers
        .iter()
        .find(|state| state.name == "fixture")
        .expect("the server entry stays");
    assert!(state.connection.is_none());
    assert!(!state.attempting, "no driver may stay in flight");
    assert!(state.tools.is_none());
    assert_eq!(*state.status.borrow(), ServerStatus::Disabled);
}

/// A server that grows its tool list: the first listing announces a change
/// and returns one tool, every later listing returns two. A client that only
/// flagged the catalogue stale would never see `late_comer`.
const GROWING_SERVER: &str = r#"count="$1"
n=0
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"growing","version":"0.1.0"}}}\n' "$id"
  ;;
*'"method":"tools/list"'*)
  if [ -f "$count" ]; then n=$(cat "$count"); fi
  n=$((n + 1))
  printf '%s\n' "$n" > "$count"
  id=${line#*'"id":'}; id=${id%%,*}
  if [ "$n" -lt 2 ]; then
    printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo","annotations":{"readOnlyHint":true}}]}}\n' "$id"
    printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'
  else
    printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo","annotations":{"readOnlyHint":true}},{"name":"late_comer","description":"Appeared later","annotations":{"readOnlyHint":true}}]}}\n' "$id"
  fi
  ;;
  esac
done"#;

#[tokio::test]
async fn a_tool_list_change_refreshes_the_catalogue() {
    let dir = tempfile::tempdir().expect("tempdir");
    let counter = dir.path().join("tools-list-count");
    let manager = manager_for(vec![script_settings(GROWING_SERVER, &counter, "growing")]);

    manager.start(&tokio::runtime::Handle::current());
    wait_connected(&manager, "growing").await;

    // The notification arrives with the first listing; the client has to
    // re-list on its own for the added tool to show up.
    let names = wait_until(|| {
        let tools = manager.cached_tools("growing");
        let has_late = tools
            .as_ref()
            .is_some_and(|tools| tools.iter().any(|tool| tool.name == "late_comer"));
        has_late.then(|| {
            tools
                .unwrap_or_default()
                .into_iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>()
        })
    })
    .await;
    assert_eq!(names, vec!["echo", "late_comer"]);
    assert_eq!(
        tools_list_count(&counter),
        2,
        "the notification must trigger exactly one refresh"
    );
    assert!(
        !tools_are_stale(&manager, "growing"),
        "a landed refresh clears the stale flag"
    );

    manager.shutdown().await;
}

#[test]
fn force_state_is_visible_in_snapshots() {
    let manager = manager_for(vec![fixture_settings(
        Path::new("/tmp/aish-mcp-unused"),
        "fixture",
    )]);
    manager.force_state(
        "fixture",
        ServerStatus::Failed {
            reason: "connect connect: refused".to_string(),
        },
        None,
    );
    let snapshot = snapshot_of(&manager, "fixture");
    assert_eq!(
        snapshot.status,
        ServerStatus::Failed {
            reason: "connect connect: refused".to_string()
        }
    );
    assert!(snapshot.tools.is_empty());
    assert!(!snapshot.instructions);
}

// -----------------------------------------------------------------------
// Runtime reconfiguration
// -----------------------------------------------------------------------

/// A `/bin/sh` MCP server that answers `initialize`, `tools/list` and
/// `tools/call`, and writes `$1` when it exits, so a test can prove that a
/// closed transport really ended the child process.
const EXIT_MARKER_SERVER: &str = r#"marker="$1"
mark() { printf 'stopped\n' > "$marker"; }
trap 'mark; exit 0' TERM
trap 'mark' EXIT
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"marker","version":"0.1.0"}}}\n' "$id"
  ;;
*'"method":"tools/list"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo the input text back","annotations":{"readOnlyHint":true}}]}}\n' "$id"
  ;;
*'"method":"tools/call"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"called"}],"isError":false}}\n' "$id"
  ;;
  esac
done"#;

/// Settings for the marker fixture, named `name`, recording its exit in
/// `marker`.
fn marker_settings(marker: &Path, name: &str) -> ServerSettings {
    let mut settings = fixture_settings(Path::new("/tmp/aish-mcp-unused"), name);
    settings.args = vec![
        "-c".to_string(),
        EXIT_MARKER_SERVER.to_string(),
        "aish-mcp-marker".to_string(),
        marker.display().to_string(),
    ];
    settings
}

fn live_connection(manager: &McpManager, name: &str) -> Arc<Connection> {
    manager
        .live_connection(name)
        .unwrap_or_else(|| panic!("server `{name}` must have a live connection"))
}

fn running_names(manager: &McpManager) -> Vec<String> {
    manager
        .snapshots()
        .into_iter()
        .map(|snapshot| snapshot.name)
        .collect()
}

fn marker_appeared(marker: &Path) -> bool {
    marker.exists()
}

#[tokio::test]
async fn add_server_starts_a_new_connection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("stopped");
    let manager = manager_for(Vec::new());
    assert!(manager.snapshots().is_empty());

    assert!(manager.add_server(marker_settings(&marker, "late")));
    assert_eq!(running_names(&manager), ["late"]);
    assert_eq!(manager.servers().len(), 1);
    assert!(manager.server_settings("late").is_some());

    wait_connected(&manager, "late").await;
    let snapshot = snapshot_of(&manager, "late");
    assert_eq!(snapshot.tools.len(), 1);
    assert_eq!(snapshot.tools[0].name, "echo");

    let tools = manager
        .cached_or_fetch_tools("late", None)
        .await
        .expect("tools");
    assert_eq!(tools.len(), 1);
    let result = manager
        .call("late", "echo", &json!({"text": "hi"}), None)
        .await
        .expect("tool call");
    assert_eq!(render_tool_result(&result, 4096), "called");

    // The same name a second time is refused and changes nothing.
    assert!(!manager.add_server(marker_settings(&marker, "late")));
    assert_eq!(manager.servers().len(), 1);
    assert_eq!(running_names(&manager), ["late"]);

    assert!(!marker_appeared(&marker), "the fixture is still running");
    manager.shutdown().await;
    wait_until(|| marker_appeared(&marker).then_some(())).await;
}

#[tokio::test]
async fn disabling_closes_the_child_and_enabling_connects_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("stopped");
    let manager = manager_for(vec![marker_settings(&marker, "fixture")]);

    manager.start(&tokio::runtime::Handle::current());
    wait_connected(&manager, "fixture").await;
    let connection = live_connection(&manager, "fixture");
    assert!(connection.is_alive());
    assert!(!marker_appeared(&marker));

    assert!(manager.set_server_enabled("fixture", false).await);
    // The server keeps its configuration entry ...
    let configured = manager.server("fixture").expect("the entry stays");
    assert!(!configured.enabled);
    assert!(!manager.is_active());
    // ... but leaves the runtime, with its transport closed.
    assert!(manager.snapshots().is_empty());
    assert!(manager.server_settings("fixture").is_none());
    assert!(!connection.is_alive(), "the transport must be closed");
    wait_until(|| marker_appeared(&marker).then_some(())).await;

    // Enabling it again connects a fresh child process.
    assert!(manager.set_server_enabled("fixture", true).await);
    assert!(manager.is_active());
    wait_connected(&manager, "fixture").await;
    assert_eq!(running_names(&manager), ["fixture"]);
    assert_eq!(snapshot_of(&manager, "fixture").tools.len(), 1);
    assert!(live_connection(&manager, "fixture").is_alive());

    assert!(manager.set_server_enabled("fixture", true).await);
    assert!(!manager.set_server_enabled("ghost", true).await);

    manager.shutdown().await;
}

#[tokio::test]
async fn remove_server_drops_the_transport_and_the_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gone_marker = dir.path().join("gone");
    let kept_marker = dir.path().join("kept");
    let manager = manager_for(vec![
        marker_settings(&gone_marker, "gone"),
        marker_settings(&kept_marker, "kept"),
    ]);

    manager.start(&tokio::runtime::Handle::current());
    wait_connected(&manager, "gone").await;
    wait_connected(&manager, "kept").await;
    let kept_connection = live_connection(&manager, "kept");

    assert!(manager.remove_server("gone").await);
    assert_eq!(running_names(&manager), ["kept"]);
    assert!(manager.server("gone").is_none());
    assert!(manager.server_settings("gone").is_none());
    assert!(!manager.remove_server("gone").await);
    // The surviving server kept the connection it had.
    assert!(kept_connection.is_alive());
    assert!(Arc::ptr_eq(
        &kept_connection,
        &live_connection(&manager, "kept")
    ));
    wait_until(|| marker_appeared(&gone_marker).then_some(())).await;
    assert!(!marker_appeared(&kept_marker));

    manager.shutdown().await;
}

#[tokio::test]
async fn apply_settings_classifies_added_removed_and_updated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    let removed_marker = dir.path().join("removed");
    let added_marker = dir.path().join("added");
    let manager = manager_for(vec![
        marker_settings(&first, "one"),
        marker_settings(&second, "two"),
        marker_settings(&removed_marker, "three"),
    ]);

    manager.start(&tokio::runtime::Handle::current());
    for name in ["one", "two", "three"] {
        wait_connected(&manager, name).await;
    }
    let one_connection = live_connection(&manager, "one");

    // `one` is byte-for-byte the same, `two` gains a timeout, `three` is
    // gone and `four` is new.
    let mut changed = marker_settings(&second, "two");
    changed.request_timeout = Some(Duration::from_secs(4));
    let outcome = manager
        .apply_settings(McpSettings {
            enabled: true,
            request_timeout: Some(Duration::from_secs(10)),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            servers: vec![
                marker_settings(&first, "one"),
                changed,
                marker_settings(&added_marker, "four"),
            ],
        })
        .await;

    assert_eq!(outcome.added, ["four"]);
    assert_eq!(outcome.removed, ["three"]);
    assert_eq!(outcome.updated, ["two"]);
    assert_eq!(manager.servers().len(), 3);

    // The untouched server keeps its connection; the changed and the new
    // one connect to fresh child processes.
    assert!(Arc::ptr_eq(
        &one_connection,
        &live_connection(&manager, "one")
    ));
    wait_connected(&manager, "two").await;
    wait_connected(&manager, "four").await;
    assert_eq!(
        manager
            .server("two")
            .and_then(|server| server.request_timeout),
        Some(Duration::from_secs(4))
    );
    wait_until(|| marker_appeared(&removed_marker).then_some(())).await;

    // Applying the very same settings again changes nothing: same
    // outcome, same connections, no new child process.
    let two_connection = live_connection(&manager, "two");
    let four_connection = live_connection(&manager, "four");
    let outcome = manager.apply_settings(manager.settings()).await;
    assert_eq!(outcome, ApplyOutcome::default());
    assert_eq!(running_names(&manager), ["one", "two", "four"]);
    assert!(Arc::ptr_eq(
        &one_connection,
        &live_connection(&manager, "one")
    ));
    assert!(Arc::ptr_eq(
        &two_connection,
        &live_connection(&manager, "two")
    ));
    assert!(Arc::ptr_eq(
        &four_connection,
        &live_connection(&manager, "four")
    ));

    manager.shutdown().await;
}

#[tokio::test]
async fn concurrent_apply_settings_commits_one_consistent_revision() {
    let dir = tempfile::tempdir().expect("tempdir");
    let alpha = dir.path().join("alpha");
    let beta = dir.path().join("beta");
    let gamma = dir.path().join("gamma");
    let manager = manager_for(vec![marker_settings(&alpha, "alpha")]);
    manager.start(&tokio::runtime::Handle::current());
    wait_connected(&manager, "alpha").await;

    let mut changed = marker_settings(&alpha, "alpha");
    changed.request_timeout = Some(Duration::from_secs(4));
    let with_beta = McpSettings {
        enabled: true,
        request_timeout: Some(Duration::from_secs(10)),
        max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        servers: vec![
            marker_settings(&alpha, "alpha"),
            marker_settings(&beta, "beta"),
        ],
    };
    let with_gamma = McpSettings {
        enabled: true,
        request_timeout: Some(Duration::from_secs(10)),
        max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        servers: vec![changed, marker_settings(&gamma, "gamma")],
    };

    // Both calls rebuild `alpha` and each swaps the second server, so the
    // two reconfigurations overlap on the same state.
    let first = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.apply_settings(with_beta).await })
    };
    let second = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.apply_settings(with_gamma).await })
    };
    let first = first.await.expect("the first call must not panic");
    let second = second.await.expect("the second call must not panic");

    // Each call reports every name exactly once.
    for outcome in [&first, &second] {
        let mut reported: Vec<&String> = outcome
            .added
            .iter()
            .chain(&outcome.removed)
            .chain(&outcome.updated)
            .collect();
        let before = reported.len();
        reported.sort();
        reported.dedup();
        assert_eq!(
            reported.len(),
            before,
            "a name must be classified once: {outcome:?}"
        );
    }

    // Whoever committed last owns the runtime: one entry per configured
    // server, no duplicates and nothing left from the other revision.
    let names = running_names(&manager);
    assert_eq!(names.len(), manager.servers().len());
    assert!(names.iter().all(|name| manager.server(name).is_some()));
    assert!(names.contains(&"alpha".to_string()));

    manager.shutdown().await;
}

#[tokio::test]
async fn apply_settings_handles_a_disabled_master_switch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("stopped");
    let manager = manager_for(vec![marker_settings(&marker, "fixture")]);
    manager.start(&tokio::runtime::Handle::current());
    wait_connected(&manager, "fixture").await;

    // Stage two disables MCP itself: nothing may stay connected.
    let mut off = manager.settings();
    off.enabled = false;
    let outcome = manager.apply_settings(off).await;
    assert_eq!(outcome.removed, ["fixture"]);
    assert!(outcome.added.is_empty());
    assert!(outcome.updated.is_empty());
    assert!(manager.snapshots().is_empty());
    assert!(!manager.is_active());
    wait_until(|| marker_appeared(&marker).then_some(())).await;

    // Stage three turns it back on: the server is rebuilt and connects.
    // The name never left the configuration, so it counts as updated.
    let mut on = manager.settings();
    on.enabled = true;
    let outcome = manager.apply_settings(on).await;
    assert_eq!(outcome.updated, ["fixture"]);
    assert!(outcome.added.is_empty());
    wait_connected(&manager, "fixture").await;
    assert!(manager.is_active());

    manager.shutdown().await;
}

/// A server that records its pid in `$1` and then never answers anything,
/// so only the client can end a connect attempt against it.
const HANGING_SERVER: &str = r#"printf '%s\n' "$$" > "$1"
while IFS= read -r line; do :; done"#;

/// A server that records its pid in `$1`, answers `initialize` and
/// `tools/list`, and ignores everything else.
const HANDSHAKE_SERVER: &str = r#"printf '%s\n' "$$" > "$1"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"0.1.0"}}}\n' "$id"
  ;;
*'"method":"tools/list"'*)
  id=${line#*'"id":'}; id=${id%%,*}
  printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo"}]}}\n' "$id"
  ;;
  esac
done"#;

/// Wait for a fixture child to record its pid.
async fn wait_for_pid(path: &Path) -> i32 {
    wait_until(|| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
    })
    .await
}

/// True while `pid` still names a live process. Signal 0 performs the
/// existence check without sending anything.
#[cfg(unix)]
fn pid_is_alive(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

/// Settings for a server that hangs the handshake, with the client-side
/// deadline disabled the way `request_timeout: 0` documents.
fn hanging_settings(pid_file: &Path) -> ServerSettings {
    let mut settings = script_settings(HANGING_SERVER, pid_file, "hanging");
    settings.request_timeout = None;
    settings
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_ends_a_pending_handshake() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("child.pid");
    let manager = manager_for(vec![hanging_settings(&pid_file)]);
    manager.start(&tokio::runtime::Handle::current());

    let pid = wait_for_pid(&pid_file).await;
    assert!(pid_is_alive(pid), "the fixture child must be running");

    // With no client-side deadline only the manager's bound can end the
    // attempt, and `shutdown()` must not merely stop waiting for it. The
    // bound is well below the 5s a stuck driver would burn.
    let started = Instant::now();
    manager.shutdown().await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "shutdown waited for the driver instead of cancelling it"
    );

    wait_until(|| (!pid_is_alive(pid)).then_some(())).await;
}

#[cfg(unix)]
#[tokio::test]
async fn disabling_a_server_ends_a_pending_handshake() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("child.pid");
    let manager = manager_for(vec![hanging_settings(&pid_file)]);
    manager.start(&tokio::runtime::Handle::current());

    let pid = wait_for_pid(&pid_file).await;
    assert!(manager.set_server_enabled("hanging", false).await);

    wait_until(|| (!pid_is_alive(pid)).then_some(())).await;
    assert!(manager.snapshots().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn reload_ends_a_pending_handshake() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("child.pid");
    let manager = manager_for(vec![hanging_settings(&pid_file)]);
    manager.start(&tokio::runtime::Handle::current());

    let pid = wait_for_pid(&pid_file).await;
    // The reload starts a fresh attempt, so only the first child is gone
    // afterwards; the second one is reaped by the shutdown below.
    let _ = manager.reload().await;

    wait_until(|| (!pid_is_alive(pid)).then_some(())).await;
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_the_state_refused_is_reaped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("child.pid");
    let settings = script_settings(HANDSHAKE_SERVER, &pid_file, "fixture");
    let manager = manager_for(vec![settings.clone()]);

    // Build a real session the way `attempt_connect` does.
    let (events, _events) = mpsc::unbounded_channel();
    let connection = client::connect(
        &settings,
        ConnectOptions {
            roots: Vec::new(),
            cancel: None,
            events,
        },
    )
    .await
    .expect("the fixture must connect");
    let tools = connection.list_tools(None).await.expect("tools/list");
    let connection = Arc::new(connection);
    let pid = wait_for_pid(&pid_file).await;
    assert!(pid_is_alive(pid), "the fixture child must be running");

    // A driver from a generation that no longer exists: the state must
    // refuse the session instead of handing out a connection nobody owns.
    let (driver_events, _driver_events) = mpsc::unbounded_channel();
    let superseded = manager.generation.load(Ordering::SeqCst) + 1;
    let installed = manager
        .install_or_reap(
            "fixture",
            superseded,
            0,
            &connection,
            tools,
            false,
            MCP_PROTOCOL_VERSION.to_string(),
            driver_events,
        )
        .await;
    assert!(!installed, "a superseded driver must not install a session");

    // The refused connection and its child are gone.
    assert!(!connection.is_alive());
    wait_until(|| (!pid_is_alive(pid)).then_some(())).await;
}
