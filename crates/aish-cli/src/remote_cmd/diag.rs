use super::ssh::{probe_remote_bin, ssh_json_lines, ssh_raw_lines};

/// `aish remote diagnose --hosts h1,h2 --checks svc,ports,logs` (#588).
/// `aish remote diag run ...` (#588): execute and persist the task.
pub fn diag_run(
    targets: &[crate::diagnose::HostTarget],
    checks: &[String],
    json: bool,
) -> Result<(), String> {
    crate::diagnose::run(targets, checks, json)
}

/// `aish remote diag list`: show saved tasks, newest first.
pub fn diag_list() -> Result<(), String> {
    let tasks = crate::diag_tasks::list()?;
    if tasks.is_empty() {
        println!("No diagnostic tasks saved.");
        println!("Tip: run 'aish remote diag run --hosts ... --checks ...' to create one");
        return Ok(());
    }
    println!("{:<14} {:<8} {:<24} CHECKS", "TASK", "HOSTS", "STARTED");
    for t in &tasks {
        let ok = t
            .outcomes
            .values()
            .filter(|o| **o == crate::diag_tasks::HostOutcome::Success)
            .count();
        let status = format!("{ok}/{}", t.outcomes.len());
        println!(
            "{:<14} {:<8} {:<24} {}",
            t.id,
            status,
            t.started_at,
            t.checks.join(",")
        );
    }
    Ok(())
}

/// `aish remote diag status <task>`: per-host outcome + evidence.
pub fn diag_status(task: &str, json: bool) -> Result<(), String> {
    let t = crate::diag_tasks::load(task)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&t).unwrap_or_default());
        return Ok(());
    }
    println!("task {} (started {})", t.id, t.started_at);
    println!("checks: {}", t.checks.join(", "));
    for h in &t.hosts {
        let outcome = t.outcomes.get(h).map(|o| o.label()).unwrap_or("pending");
        println!("  {h}: {outcome}");
    }
    let failed: Vec<&String> = t
        .hosts
        .iter()
        .filter(|h| t.outcomes.get(*h).map(|o| o.needs_retry()).unwrap_or(true))
        .collect();
    if !failed.is_empty() {
        println!(
            "Tip: 'aish remote diag retry {}' re-runs the {} failed host(s)",
            t.id,
            failed.len()
        );
    }
    Ok(())
}

const DIAG_SUMMARY_CHAR_LIMIT: usize = 8192;

/// Build the bounded summary evidence for a diagnostic check.
///
/// stderr is placed before stdout so scope warnings (for example journalctl's
/// restricted-visibility notice) survive the summary length cap. Truncation
/// is measured in characters to match the character-based slice.
fn compose_diagnose_summary(stdout: &str, stderr: &str) -> (String, bool) {
    let mut text = String::with_capacity(stdout.len() + stderr.len());
    if !stderr.trim().is_empty() {
        text.push_str(stderr.trim_end());
        if !stdout.is_empty() {
            text.push('\n');
        }
    }
    text.push_str(stdout);
    let truncated = text.chars().count() > DIAG_SUMMARY_CHAR_LIMIT;
    let body: String = text.chars().take(DIAG_SUMMARY_CHAR_LIMIT).collect();
    (body.trim_end().to_string(), truncated)
}

/// `--remote-diagnose --checks <list>`: run the fixed check table and print
/// one JSON line per check result. Unknown check names are denied; the table
/// itself defines the read-only probes and has no free-form command input.
pub fn agent_diagnose(checks: &str, enforce_read_only: bool) {
    let _ = enforce_read_only; // checks are fixed read-only probes
    for check in checks.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let command = match check {
            "svc" => {
                "systemctl list-units --type=service --state=running --no-pager --no-legend | head -50"
            }
            "ports" => "ss -tlnp | head -50",
            "logs" => "journalctl --no-pager -n 100 --since '24 hours ago' | tail -100",
            "disk" => "df -hP | head -25",
            "load" => "uptime; vmstat 1 2 | tail -1",
            other => {
                // Unknown check: report denial, never execute.
                println!(
                    "{}",
                    serde_json::json!({"check": other, "denied": true, "reason": "unknown check"})
                );
                continue;
            }
        };

        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .output();
        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let (body, truncated) = compose_diagnose_summary(&stdout, &stderr);
                let lines = body.lines().filter(|l| !l.trim().is_empty()).count();
                println!(
                    "{}",
                    serde_json::json!({
                        "check": check,
                        "exit_code": out.status.code(),
                        "truncated": truncated,
                        "lines": lines,
                        "summary": body,
                    })
                );
            }
            Err(e) => {
                println!(
                    "{}",
                    serde_json::json!({"check": check, "denied": false, "error": format!("spawn failed: {e}")})
                );
            }
        }
    }
}

/// `aish remote doctor --host <h>`: self-check the remote C/S setup and
/// print actionable results (binary present, version, sessions readable,
/// audit store readable).
pub fn cmd_remote_doctor(host: &str) -> Result<(), String> {
    println!("Checking remote C/S setup on {host}...");
    let mut failures = 0usize;

    // 1. ssh connectivity + binary
    let bin = match probe_remote_bin(host) {
        Ok(b) => {
            println!("  ✓ remote aish binary: {b}");
            b
        }
        Err(e) => {
            println!("  ✗ remote aish binary: {e}");
            return Ok(()); // everything else depends on this
        }
    };

    // 2. version parity (informational)
    let args = vec![bin.clone(), "--version".to_string()];
    match ssh_raw_lines(host, &args) {
        Ok(lines) => {
            println!(
                "  ✓ remote version: {}",
                lines.first().unwrap_or(&"?".to_string())
            );
        }
        Err(e) => {
            println!("  ✗ remote version check failed: {e}");
            failures += 1;
        }
    }

    // 3. sessions listing
    let args = vec![bin.clone(), "--remote-sessions".to_string()];
    match ssh_json_lines(host, &args, None) {
        Ok(sessions) => {
            println!("  ✓ session discovery works ({} sessions)", sessions.len());
        }
        Err(e) => {
            println!("  ✗ session discovery failed: {e}");
            failures += 1;
        }
    }

    // 4. audit store readable
    let args = vec![
        bin,
        "--remote-audit-events".to_string(),
        "--since".to_string(),
        (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
    ];
    match ssh_json_lines(host, &args, None) {
        Ok(_) => println!("  ✓ audit store readable"),
        Err(e) => {
            println!("  ✗ audit store unreadable: {e}");
            failures += 1;
        }
    }

    if failures == 0 {
        println!("All checks passed.");
    } else {
        println!("{failures} check(s) failed. Fix the ✗ items above and re-run.");
    }
    Ok(())
}

#[cfg(test)]
mod diagnose_summary_tests {
    use super::{compose_diagnose_summary, DIAG_SUMMARY_CHAR_LIMIT};

    const SCOPE_WARNING: &str =
        "Hint: You are currently not seeing messages from other users and the system.";

    #[test]
    fn scope_warning_survives_truncated_log_body() {
        let stdout = "log line ".repeat(2000);
        let (summary, truncated) = compose_diagnose_summary(&stdout, SCOPE_WARNING);
        assert!(truncated);
        assert!(summary.starts_with(SCOPE_WARNING), "got: {summary}");
        assert!(summary.contains("log line"));
        assert_eq!(summary.chars().count(), DIAG_SUMMARY_CHAR_LIMIT);
    }

    #[test]
    fn full_access_truncated_logs_have_no_permission_warning() {
        let stdout = "log line ".repeat(2000);
        let (summary, truncated) = compose_diagnose_summary(&stdout, "");
        assert!(truncated);
        assert!(summary.starts_with("log line"));
        assert!(!summary.contains("not seeing messages"));
    }

    #[test]
    fn untruncated_warning_stays_with_logs() {
        let (summary, truncated) = compose_diagnose_summary("short log", SCOPE_WARNING);
        assert!(!truncated);
        assert!(summary.starts_with(SCOPE_WARNING), "got: {summary}");
        assert!(summary.ends_with("short log"), "got: {summary}");
    }

    #[test]
    fn truncation_counts_characters_not_bytes() {
        let stdout = "日".repeat(DIAG_SUMMARY_CHAR_LIMIT);
        let (summary, truncated) = compose_diagnose_summary(&stdout, "");
        assert!(!truncated);
        assert_eq!(summary.chars().count(), DIAG_SUMMARY_CHAR_LIMIT);
    }
}
