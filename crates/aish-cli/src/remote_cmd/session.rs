use std::io::Write;
use std::process::Stdio;

use super::ssh::{
    accept_new_supported, probe_remote_bin, shell_quote, ssh_json_lines, CommandWhen,
};

/// `aish remote session list --host <h>`: list remote sessions with a
/// four-state model and the current controller (#586). The remote agent
/// reports both daemon liveness and whether the shell is still running.
pub fn cmd_session_list(host: &str, json: bool) -> Result<(), String> {
    let bin = probe_remote_bin(host)?;
    let args = vec![bin, "--remote-sessions".to_string()];
    let sessions = ssh_json_lines(host, &args, None)?;

    if json {
        for s in &sessions {
            println!("{}", serde_json::to_string(s).unwrap_or_default());
        }
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No sessions on {host}.");
        println!("Tip: start one with 'aish' on {host} (or attach here to create one).");
        return Ok(());
    }
    println!("Sessions on {host}:");
    println!(
        "{:<22} {:<10} {:<12} {:<28} NAME",
        "SESSION", "STATE", "CONTROLLER", "CWD"
    );
    for s in &sessions {
        let id = s.get("session_id").and_then(|v| v.as_str()).unwrap_or("?");
        let name = s.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let cwd = s.get("cwd").and_then(|v| v.as_str()).unwrap_or("?");
        let daemon_alive = s.get("alive").and_then(|v| v.as_bool()).unwrap_or(false);
        let shell_running = s.get("shell_running").and_then(|v| v.as_bool());
        // Four-state model:
        //   attached  — daemon alive, shell alive (usable right now)
        //   exited    — daemon alive but the shell exited (only cleanup is
        //               possible; the session cannot be resumed)
        //   unreachable — daemon socket did not answer (host down or daemon
        //               died; session state is unknown, not necessarily dead)
        //   detached  — daemon alive, nobody attached (reserved; the agent
        //               currently reports alive regardless of attach state)
        let state = if !daemon_alive {
            "unreachable"
        } else if shell_running == Some(false) {
            "exited"
        } else {
            "attached"
        };
        let display_id = if id.len() >= 8 { &id[..8] } else { id };
        let controller = s
            .get("controller")
            .and_then(|v| v.as_str())
            .map(|c| c.to_string())
            .unwrap_or_else(|| {
                if s.get("controller_stale").and_then(|v| v.as_bool()) == Some(true) {
                    "(lost)".to_string()
                } else {
                    "—".to_string()
                }
            });
        println!(
            "{:<22} {:<10} {:<12} {:<28} {}",
            display_id, state, controller, cwd, name
        );
    }
    Ok(())
}

/// Resolve a session selector (full UUID, unique name, or unique prefix)
/// against the remote session list. Returns the full UUID.
pub fn resolve_session(host: &str, selector: &str) -> Result<String, String> {
    let bin = probe_remote_bin(host)?;
    let args = vec![bin, "--remote-sessions".to_string()];
    let sessions = ssh_json_lines(host, &args, None)?;
    if selector.is_empty() {
        return Err("no session specified.\nTip: run 'aish remote session list --host ...' to see what is available".to_string());
    }
    // Exact id, exact name, then unique prefix.
    let exact_id = sessions
        .iter()
        .find(|s| s.get("session_id").and_then(|v| v.as_str()) == Some(selector));
    if let Some(s) = exact_id {
        return Ok(s
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or(selector)
            .to_string());
    }
    let exact_name = sessions
        .iter()
        .find(|s| s.get("name").and_then(|v| v.as_str()) == Some(selector));
    if let Some(s) = exact_name {
        return Ok(s
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or(selector)
            .to_string());
    }
    let prefix: Vec<&serde_json::Value> = sessions
        .iter()
        .filter(|s| {
            s.get("session_id")
                .and_then(|v| v.as_str())
                .map(|id| id.starts_with(selector))
                .unwrap_or(false)
        })
        .collect();
    match prefix.len() {
        1 => Ok(prefix[0].get("session_id").and_then(|v| v.as_str()).unwrap_or(selector).to_string()),
        0 => Err(format!(
            "no session matches '{selector}' on {host}.\nTip: run 'aish remote session list --host {host}' to see available sessions"
        )),
        _ => {
            let ids: Vec<&str> = prefix
                .iter()
                .filter_map(|s| s.get("session_id").and_then(|v| v.as_str()))
                .collect();
            Err(format!(
                "'{selector}' is ambiguous, matches {} sessions: {}.\nTip: use a longer prefix",
                prefix.len(),
                ids.join(", ")
            ))
        }
    }
}

/// `aish remote session attach --host <h> [session]` (#586). Without a
/// session selector, list the remote sessions and prompt for a number.
pub fn cmd_session_attach(host: &str, session: &str) -> Result<(), String> {
    let session_id = if session.is_empty() {
        pick_remote_session(host)?
    } else {
        resolve_session(host, session)?
    };
    crate::attach_remote::run(host, &session_id)
}

/// Numbered picker over the remote sessions (works over plain ssh, no TUI
/// required — honest about the remote context, unlike reusing the local TUI).
fn pick_remote_session(host: &str) -> Result<String, String> {
    let bin = probe_remote_bin(host)?;
    let args = vec![bin, "--remote-sessions".to_string()];
    let sessions = ssh_json_lines(host, &args, None)?;
    if sessions.is_empty() {
        return Err(format!(
            "no sessions on {host}.\nTip: start one with 'aish' on {host}, or use 'aish run --continue' locally"
        ));
    }
    println!("Sessions on {host}:");
    for (idx, s) in sessions.iter().enumerate() {
        let name = s.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let cwd = s.get("cwd").and_then(|v| v.as_str()).unwrap_or("?");
        let id = s.get("session_id").and_then(|v| v.as_str()).unwrap_or("?");
        let short = if id.len() >= 8 { &id[..8] } else { id };
        println!("  [{}] {}  {cwd}  {name}", idx + 1, short);
    }
    print!("attach to session [1-{}]: ", sessions.len());
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let choice: usize = line.trim().parse().map_err(|_| {
        format!(
            "invalid selection '{}'.\nTip: enter a number between 1 and {}",
            line.trim(),
            sessions.len()
        )
    })?;
    if choice == 0 || choice > sessions.len() {
        return Err(format!(
            "selection {choice} out of range (1-{})",
            sessions.len()
        ));
    }
    Ok(sessions[choice - 1]
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string())
}

/// `aish remote session rename --host <h> <session> --to <name>`.
pub fn cmd_session_rename(host: &str, session: &str, to: &str) -> Result<(), String> {
    let session_id = resolve_session(host, session)?;
    let bin = probe_remote_bin(host)?;
    // Combined single arg: ssh joins remote argv with spaces, which would
    // split a name containing spaces into separate clap subcommands.
    let combined = format!("{session_id} {to}");
    let args = vec![bin, "--remote-session-rename".to_string(), combined];
    ssh_json_lines(host, &args, None)?;
    println!("{host}: renamed {session_id} -> {to}");
    Ok(())
}

/// `aish remote session kill --host <h> <session>`.
pub fn cmd_session_kill(host: &str, session: &str) -> Result<(), String> {
    let session_id = resolve_session(host, session)?;
    let bin = probe_remote_bin(host)?;
    let args = vec![
        bin,
        "--remote-session-kill".to_string(),
        session_id.to_string(),
    ];
    ssh_json_lines(host, &args, None)?;
    println!("{host}: killed session {session_id}");
    Ok(())
}

/// `aish remote session replay`: stream the session's recorded output over
/// ssh. Replay bytes go to stdout verbatim; stderr carries ssh errors.
pub fn cmd_session_replay(host: &str, session: &str, tail: Option<usize>) -> Result<(), String> {
    let session_id = resolve_session(host, session)?;
    let bin = probe_remote_bin(host)?;
    let mut args = vec![
        bin,
        "--remote-session-replay".to_string(),
        session_id.to_string(),
    ];
    if let Some(n) = tail {
        args.push("--replay-tail".to_string());
        args.push(n.to_string());
    }
    let password = crate::remote_hosts::env_password();
    let mut child = match &password {
        Some(_) => std::process::Command::new("sshpass"),
        None => std::process::Command::new("ssh"),
    };
    if let Some(pw) = &password {
        child.arg("-e").arg("ssh").env("SSHPASS", pw);
    }
    // Same auth policy as SshChannel::spawn (review fix): BatchMode would
    // suppress the password prompt sshpass injects into.
    match &password {
        None => {
            child.arg("-o").arg("BatchMode=yes");
        }
        Some(_) => {
            child.arg("-o").arg("NumberOfPasswordPrompts=1");
        }
    }
    let mut child = child
        .when(accept_new_supported(), |c| {
            c.arg("-o").arg("StrictHostKeyChecking=accept-new")
        })
        .arg("-o")
        .arg("ConnectTimeout=10")
        .arg("--")
        .arg(host)
        .args(args.iter().map(|a| shell_quote(a)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh spawn failed: {e}"))?;
    // Operator identity: the first stdin line satisfies the target's auth
    // gate (no-op in open mode). Then EOF so the agent streams the replay.
    {
        let mut stdin = child.stdin.take().ok_or("ssh stdin not piped")?;
        if let Ok(identity) = crate::remote_identity::identity_request_json("session.replay") {
            use std::io::Write;
            let _ = writeln!(stdin, "{identity}");
            let _ = stdin.flush();
        }
    } // stdin dropped → EOF
    let output = child
        .wait_with_output()
        .map_err(|e| format!("ssh wait failed: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        let reason = if err.trim().is_empty() {
            out.trim()
        } else {
            err.trim()
        };
        return Err(format!("replay failed: {reason}"));
    }
    use std::io::Write;
    std::io::stdout()
        .write_all(&output.stdout)
        .map_err(|e| format!("write failed: {e}"))?;
    Ok(())
}
