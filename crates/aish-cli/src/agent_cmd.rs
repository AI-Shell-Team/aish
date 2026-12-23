//! Hidden advanced/debug/automation CLI for the shared agent daemon.
//!
//! The commands are intentionally a thin protocol client: normal users use the
//! shell's `;` prompt and `aish resume`, while scripts and diagnostics use the
//! Unix-socket JSON-RPC backend directly or through these commands.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aish_agent::{
    default_db_path, default_socket_path, AgentClient, AgentEvent, AgentEventKind,
    ApprovalDecision, DaemonOptions, LlmExecutor, SessionInfo,
};
use clap::Subcommand;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Subcommand, Debug)]
pub enum AgentAction {
    /// List sessions owned by the shared agent daemon
    List,
    /// Create a new agent session and print its id
    New {
        /// Working directory stored with the session
        #[arg(long)]
        cwd: Option<String>,
    },
    /// Show one session snapshot and its replayed events, then exit
    Resume {
        session: String,
        /// Only return events with seq greater than this cursor
        #[arg(long)]
        after: Option<i64>,
    },
    /// Subscribe to a session and print live events
    Watch {
        session: String,
        #[arg(long)]
        after: Option<i64>,
    },
    /// Submit a user prompt to a session
    Prompt {
        session: String,
        text: String,
        /// Stable client id for idempotent retries (generated when omitted)
        #[arg(long)]
        input_id: Option<String>,
        /// Require this turn to still be active
        #[arg(long)]
        expected_turn: Option<String>,
    },
    /// Answer a pending approval request
    Approve {
        session: String,
        request: String,
        /// approve or deny
        decision: String,
    },
    /// Interrupt a running turn
    Interrupt { session: String, turn: String },
}

pub fn run_daemon(socket: Option<String>, config_path: Option<String>) -> Result<(), String> {
    let socket_path = match socket {
        Some(path) => PathBuf::from(path),
        None => default_socket_path()?,
    };
    aish_config::ConfigLoader::load(config_path.as_deref().map(Path::new))
        .map_err(|error| format!("config load failed: {error}"))?;
    let options = DaemonOptions {
        socket_path,
        db_path: default_db_path(),
    };
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("runtime: {e}"))?;
    runtime.block_on(aish_agent::daemon::run_daemon(
        options,
        std::sync::Arc::new(LlmExecutor::from_config_path(
            config_path.map(PathBuf::from),
        )),
    ))
}

pub fn prepare_shell_agent(socket: Option<String>, config_path: Option<String>) {
    let socket_path = match socket {
        Some(path) => PathBuf::from(path),
        None => match default_socket_path() {
            Ok(path) => path,
            Err(_) => return,
        },
    };
    let reachable = daemon_reachable(&socket_path);
    if !reachable && spawn_daemon(&socket_path, config_path.as_deref()).is_err() {
        return;
    }
    std::env::set_var("AISH_AGENT_ENABLED", "1");
    std::env::set_var("AISH_AGENT_SOCKET", &socket_path);
}

/// Bounded reachability probe: a connect call can stall indefinitely when the
/// daemon listener backlog is full, so the probe runs on a helper thread and
/// shell startup keeps its existing best-effort fallback.
fn daemon_reachable(socket_path: &Path) -> bool {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let path = socket_path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("aish-agent-probe".to_string())
        .spawn(move || {
            let _ = tx.send(std::os::unix::net::UnixStream::connect(&path).is_ok());
        });
    if spawned.is_err() {
        return false;
    }
    rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
}

pub fn run_action(
    action: AgentAction,
    socket: Option<String>,
    config_path: Option<String>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("runtime: {e}"))?;
    runtime.block_on(run_action_async(action, socket, config_path))
}

async fn run_action_async(
    action: AgentAction,
    socket: Option<String>,
    config_path: Option<String>,
) -> Result<(), String> {
    let socket_path = match socket {
        Some(path) => PathBuf::from(path),
        None => default_socket_path()?,
    };
    let client = ensure_client(&socket_path, config_path.as_deref()).await?;
    match action {
        AgentAction::List => {
            let sessions = client
                .list_sessions()
                .await
                .map_err(|error| error.message)?;
            if sessions.sessions.is_empty() {
                println!("no agent sessions");
            }
            for session in sessions.sessions {
                print_session(&session);
            }
        }
        AgentAction::New { cwd } => {
            let cwd = cwd.unwrap_or_else(|| {
                std::env::current_dir()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string()
            });
            let session = client
                .create_session(&cwd)
                .await
                .map_err(|error| error.message)?;
            println!("{}", session.id);
        }
        AgentAction::Resume { session, after } => {
            let snapshot = client
                .resume_session(&session, after)
                .await
                .map_err(|error| error.message)?;
            let mut printer = print_snapshot(&snapshot.session, &snapshot.events);
            printer.finish();
            if !snapshot.pending_requests.is_empty() {
                println!("pending approvals:");
                for request in snapshot.pending_requests {
                    println!("  {} {} {}", request.id, request.kind, request.payload);
                }
            }
        }
        AgentAction::Watch { session, after } => {
            let snapshot = client
                .resume_session(&session, after)
                .await
                .map_err(|error| error.message)?;
            let mut printer = print_snapshot(&snapshot.session, &snapshot.events);
            let mut client = client;
            loop {
                match client.next_event(Duration::from_secs(60)).await {
                    Ok(Some(event)) => printer.print(&event.event),
                    Ok(None) => break,
                    Err(error) if error.code == aish_agent::ERR_TIMEOUT => continue,
                    Err(error) => {
                        printer.finish();
                        return Err(error.message);
                    }
                }
            }
            printer.finish();
        }
        AgentAction::Prompt {
            session,
            text,
            input_id,
            expected_turn,
        } => {
            let input_id = input_id.unwrap_or_else(|| format!("cli-{}", uuid::Uuid::new_v4()));
            let result = client
                .prompt(&session, &input_id, &text, expected_turn.as_deref())
                .await
                .map_err(|error| error.message)?;
            println!("{}", serde_json::to_string(&result).unwrap_or_default());
        }
        AgentAction::Approve {
            session,
            request,
            decision,
        } => {
            let decision = ApprovalDecision::parse(&decision)
                .ok_or_else(|| format!("unknown decision '{decision}' (use approve or deny)"))?;
            let result = client
                .approval_reply(&session, &request, decision)
                .await
                .map_err(|error| error.message)?;
            println!("{}", serde_json::to_string(&result).unwrap_or_default());
        }
        AgentAction::Interrupt { session, turn } => {
            let result = client
                .interrupt(&session, &turn)
                .await
                .map_err(|error| error.message)?;
            println!("{}", serde_json::to_string(&result).unwrap_or_default());
        }
    }
    Ok(())
}

async fn ensure_client(socket: &Path, config_path: Option<&str>) -> Result<AgentClient, String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let mut last_error = match tokio::time::timeout(remaining, connect_initialized(socket)).await {
        Ok(Ok(client)) => return Ok(client),
        Ok(Err(error)) => error,
        Err(_) => "connect timed out".to_string(),
    };
    spawn_daemon(socket, config_path)?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "agent daemon did not become ready at {}: {}",
                socket.display(),
                last_error
            ));
        }
        match tokio::time::timeout(remaining, connect_initialized(socket)).await {
            Ok(Ok(client)) => return Ok(client),
            Ok(Err(error)) => last_error = error,
            Err(_) => last_error = "connect timed out".to_string(),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn connect_initialized(socket: &Path) -> Result<AgentClient, String> {
    AgentClient::connect_initialized(socket, "aish-cli", env!("CARGO_PKG_VERSION"))
        .await
        .map_err(|error| error.message)
}

fn print_snapshot(session: &SessionInfo, events: &[AgentEvent]) -> EventPrinter {
    print_session(session);
    let mut printer = EventPrinter::default();
    for event in events {
        printer.print(event);
    }
    printer
}

fn spawn_daemon(socket: &Path, config_path: Option<&str>) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().map_err(|e| format!("resolve aish executable: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("--agent-daemon").arg("--agent-socket").arg(socket);
    if let Some(config) = config_path {
        cmd.arg("--config").arg(config);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn agent daemon: {e}"))?;
    // Reap the daemon child so a short-lived or failed daemon does not remain
    // a zombie under the long-lived shell process.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn print_session(session: &SessionInfo) {
    let active = session
        .active_turn_id
        .as_deref()
        .map(|turn| format!(" running:{turn}"))
        .unwrap_or_else(|| " idle".to_string());
    println!(
        "{}  [{}]  {}{}  {}  {}",
        session.id,
        session.owner.as_str(),
        session.cwd,
        active,
        session.model,
        session.updated_at
    );
}

#[derive(Default)]
struct EventPrinter {
    delta_open: bool,
    delta_text: String,
    reasoning_open: bool,
}

impl EventPrinter {
    fn print(&mut self, event: &AgentEvent) {
        match event.kind {
            AgentEventKind::AssistantDelta => {
                let delta = event.data["delta"].as_str().unwrap_or_default();
                print!("{delta}");
                let _ = std::io::stdout().flush();
                self.delta_text.push_str(delta);
                self.delta_open = true;
            }
            AgentEventKind::AssistantMessage => {
                let text = event.data["text"].as_str().unwrap_or_default();
                if self.delta_open {
                    if let Some(rest) = text.strip_prefix(&self.delta_text) {
                        print!("{rest}");
                    } else {
                        // Dropped deltas left a gap: show the authoritative
                        // final message instead of silently hiding it.
                        println!();
                        print!("{text}");
                    }
                    println!();
                    self.delta_open = false;
                    self.delta_text.clear();
                } else {
                    println!("[assistant] {text}");
                }
            }
            AgentEventKind::UserMessage => {
                self.break_delta();
                println!("[user] {}", event.data["text"].as_str().unwrap_or_default());
            }
            AgentEventKind::ReasoningStart => {
                self.break_delta();
                print!("[reasoning] ");
                let _ = std::io::stdout().flush();
                self.reasoning_open = true;
            }
            AgentEventKind::ReasoningDelta => {
                print!("{}", event.data["delta"].as_str().unwrap_or_default());
                let _ = std::io::stdout().flush();
            }
            AgentEventKind::ReasoningEnd => {
                if self.reasoning_open {
                    println!();
                    self.reasoning_open = false;
                }
            }
            AgentEventKind::InputQueued => {
                self.break_delta();
                println!(
                    "[queued] {}",
                    event.data["text"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::InputCancelled => {
                self.break_delta();
                println!(
                    "[queued] cancelled {}",
                    event.data["input_id"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::TurnStarted => {
                self.break_delta();
                println!(
                    "[turn] started {}",
                    event.data["turn_id"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::TurnCompleted => {
                self.break_delta();
                println!(
                    "[turn] completed {}",
                    event.data["turn_id"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::TurnFailed => {
                self.break_delta();
                println!(
                    "[turn] failed {}: {}",
                    event.data["turn_id"].as_str().unwrap_or_default(),
                    event.data["error"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::TurnCancelled => {
                self.break_delta();
                println!(
                    "[turn] cancelled {}",
                    event.data["turn_id"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::ToolStarted => {
                self.break_delta();
                println!(
                    "[tool] started {} {}",
                    event.data["tool"].as_str().unwrap_or_default(),
                    event.data["args_preview"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::ToolCompleted => {
                self.break_delta();
                println!(
                    "[tool] completed {} ok={} {}",
                    event.data["tool"].as_str().unwrap_or_default(),
                    event.data["ok"].as_bool().unwrap_or(true),
                    event.data["output_preview"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::ApprovalRequested => {
                self.break_delta();
                let request = &event.data["request"];
                println!(
                    "[approval] {} {} {}",
                    request["id"].as_str().unwrap_or_default(),
                    request["kind"].as_str().unwrap_or_default(),
                    request["payload"]
                );
            }
            AgentEventKind::ApprovalResolved => {
                self.break_delta();
                println!(
                    "[approval] resolved {} {}",
                    event.data["request_id"].as_str().unwrap_or_default(),
                    event.data["decision"].as_str().unwrap_or_default()
                );
            }
            AgentEventKind::InteractionRequested => {
                self.break_delta();
                let request = &event.data["request"];
                println!(
                    "[interaction] {} {} {}",
                    request["id"].as_str().unwrap_or_default(),
                    request["kind"].as_str().unwrap_or_default(),
                    request["payload"]
                );
            }
            AgentEventKind::InteractionResolved => {
                self.break_delta();
                println!(
                    "[interaction] resolved {} {}",
                    event.data["request_id"].as_str().unwrap_or_default(),
                    event.data["response"]
                );
            }
            AgentEventKind::SessionRewound => {
                self.break_delta();
                println!(
                    "[session] rewound keep_messages={}",
                    event.data["keep_messages"].as_u64().unwrap_or_default()
                );
            }
        }
    }

    fn break_delta(&mut self) {
        if self.delta_open {
            println!();
            self.delta_open = false;
        }
        self.delta_text.clear();
    }

    fn finish(&mut self) {
        self.break_delta();
    }
}
