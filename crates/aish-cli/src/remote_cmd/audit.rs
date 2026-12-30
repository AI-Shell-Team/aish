use super::ssh::{probe_remote_bin, ssh_json_lines};

/// `aish remote audit-sync --host <host>`: pull remote audit events newer
/// than the local sync cursor and merge them into the local audit store,
/// deduplicating by (host, ts, event_type, command) (#587).
pub fn cmd_audit_pull(host: &str, db: Option<&str>) -> Result<(), String> {
    let cursor = load_sync_cursor(host);
    let bin = probe_remote_bin(host)?;
    let args = vec![
        bin,
        "--remote-audit-events".to_string(),
        "--since".to_string(),
        cursor.to_rfc3339(),
    ];
    let events = ssh_json_lines(host, &args, None)?;

    let store = aish_session::AuditStore::open(db.map(std::path::Path::new)).map_err(|e| {
        format!(
            "cannot open local audit store: {e}.\nTip: pass --db <path> to use a dedicated file"
        )
    })?;

    let mut imported = 0usize;
    let mut duplicates = 0usize;
    for ev in &events {
        match insert_remote_event(&store, host, ev) {
            Ok(true) => imported += 1,
            Ok(false) => duplicates += 1,
            Err(e) => eprintln!("{host}: skipped malformed event: {e}"),
        }
    }
    // Cursor = now: the next sync only fetches events newer than this pull.
    let now = chrono::Utc::now();
    save_sync_cursor(host, now)?;

    println!("{host}: imported {imported}, duplicates skipped {duplicates}");
    println!("cursor: {} -> {}", cursor.to_rfc3339(), now.to_rfc3339());
    if imported == 0 && duplicates == 0 {
        println!("(no new events since the last pull; delete the cursor file to re-pull)");
    }
    Ok(())
}

/// Insert one remote event into the local store; returns false when an
/// identical event (dedup key) already exists.
fn insert_remote_event(
    store: &aish_session::AuditStore,
    host: &str,
    ev: &serde_json::Value,
) -> Result<bool, String> {
    use aish_core::{AuditEvent, AuditSink};

    let ts = ev.get("ts").and_then(|v| v.as_str()).ok_or("missing ts")?;
    let timestamp = chrono::DateTime::parse_from_rfc3339(ts)
        .map_err(|e| format!("bad ts: {e}"))?
        .with_timezone(&chrono::Utc);
    let event_type = ev
        .get("event_type")
        .and_then(|v| v.as_str())
        .unwrap_or("command");
    let command = ev.get("command").and_then(|v| v.as_str());

    // Dedup key check: same host + ts + type + command already imported.
    let query = aish_session::AuditQuery {
        user: None,
        host: Some(host.to_string()),
        event_type: event_type.parse().ok(),
        since: Some(timestamp - chrono::Duration::seconds(1)),
        until: Some(timestamp + chrono::Duration::seconds(1)),
        session_uuid: ev
            .get("session_uuid")
            .and_then(|v| v.as_str())
            .map(String::from),
        limit: 1000,
    };
    let existing = store.query(&query).map_err(|e| e.to_string())?;
    let duplicate = existing
        .iter()
        .any(|r| r.ts == timestamp && r.command.as_deref() == command);
    if duplicate {
        return Ok(false);
    }

    let event = AuditEvent {
        timestamp,
        session_uuid: ev
            .get("session_uuid")
            .and_then(|v| v.as_str())
            .map(String::from),
        user: ev.get("user").and_then(|v| v.as_str()).map(String::from),
        host: Some(host.to_string()),
        event_type: event_type
            .parse()
            .map_err(|_| format!("unknown event_type {event_type}"))?,
        command: command.map(String::from),
        source: ev.get("source").and_then(|v| v.as_str()).map(String::from),
        return_code: ev
            .get("return_code")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32),
        ai_tool: ev.get("ai_tool").and_then(|v| v.as_str()).map(String::from),
        ai_args: ev.get("ai_args").and_then(|v| v.as_str()).map(String::from),
        ai_result: ev
            .get("ai_result")
            .and_then(|v| v.as_str())
            .map(String::from),
        decision: ev
            .get("decision")
            .and_then(|v| v.as_str())
            .map(String::from),
        user_choice: ev
            .get("user_choice")
            .and_then(|v| v.as_str())
            .map(String::from),
        matched_rule: ev
            .get("matched_rule")
            .and_then(|v| v.as_str())
            .map(String::from),
        risk_level: ev
            .get("risk_level")
            .and_then(|v| v.as_str())
            .map(String::from),
        duration_ms: ev.get("duration_ms").and_then(|v| v.as_u64()),
        outcome: ev.get("outcome").and_then(|v| v.as_str()).map(String::from),
    };
    store.record(event);
    Ok(true)
}

/// Cursor file: <config dir>/aish/remote-sync/<sanitized host>.ts
fn cursor_path(host: &str) -> Result<std::path::PathBuf, String> {
    let base = dirs::config_dir().ok_or("cannot resolve config dir")?;
    let dir = base.join("aish").join("remote-sync");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {dir:?}: {e}"))?;
    let safe: String = host
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(dir.join(format!("{safe}.ts")))
}

fn load_sync_cursor(host: &str) -> chrono::DateTime<chrono::Utc> {
    cursor_path(host)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|t| t.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::hours(24))
}

fn save_sync_cursor(host: &str, at: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
    let path = cursor_path(host)?;
    std::fs::write(&path, at.to_rfc3339()).map_err(|e| format!("cannot write cursor: {e}"))
}

/// `--remote-audit-events --since <rfc3339>`: print audit events newer than
/// the timestamp as JSON lines (summary fields only).
pub fn agent_audit_events(since: Option<&str>) {
    let since_ts = since
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::hours(24));

    let store = match aish_session::AuditStore::open(None) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("audit store open failed: {e}");
            return;
        }
    };
    let query = aish_session::AuditQuery {
        user: None,
        host: None,
        event_type: None,
        since: Some(since_ts),
        until: None,
        session_uuid: None,
        limit: 10_000,
    };
    let events = match store.query(&query) {
        Ok(ev) => ev,
        Err(e) => {
            eprintln!("audit query failed: {e}");
            return;
        }
    };
    for ev in events {
        let record = serde_json::json!({
            "ts": ev.ts.to_rfc3339(),
            "session_uuid": ev.session_uuid,
            "user": ev.user,
            "event_type": ev.event_type.to_string(),
            "command": ev.command,
            "source": ev.source,
            "return_code": ev.return_code,
            "decision": ev.decision,
            "risk_level": ev.risk_level,
            "outcome": ev.outcome,
        });
        println!("{}", serde_json::to_string(&record).unwrap_or_default());
    }
}
