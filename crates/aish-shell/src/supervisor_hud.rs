//! The one-line prompt HUD: supervisor state without opening the panel.
//!
//! [`render`] turns a [`View`] into a single line printed above the prompt;
//! [`refresh`] wraps it with the bell (new needs-you tickets ring `\x07`).
//! Everything goes through the [`SupervisorClient`] seam, so local and daemon
//! mode share one code path.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use aish_supervisor::stage::{PersonAction, Stage};
use aish_supervisor::View;
use parking_lot::Mutex;

/// How long a daemon-mode HUD reading stays fresh. Local mode reads the
/// in-process supervisor directly, so it never uses the cache.
const DAEMON_TTL: Duration = Duration::from_secs(2);

/// The cached daemon reading: when it was taken and what it said.
static DAEMON_CACHE: LazyLock<Mutex<(Instant, Option<String>)>> =
    LazyLock::new(|| Mutex::new((Instant::now() - Duration::from_secs(60), None)));

/// Needs-you ids seen at the last refresh, for bell edge detection.
static LAST_NEEDS_YOU: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Shorten a ticket title for the HUD line.
///
/// The HUD is one line; a long title would push the counts off screen, so
/// anything past ~40 chars is cut with an ellipsis.
fn short_title(title: &str) -> String {
    const MAX: usize = 40;
    let trimmed = title.trim();
    if trimmed.chars().count() <= MAX {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX).collect();
    out.push('…');
    out
}

/// The suggested action for a stage that needs a person.
fn action_hint(stage: Stage) -> Option<&'static str> {
    match stage {
        Stage::Person(PersonAction::Answer) => Some("shell.hud.action_answer"),
        Stage::Person(PersonAction::Review) => Some("shell.hud.action_review"),
        Stage::Person(PersonAction::Blocked) => Some("shell.hud.action_blocked"),
        Stage::Person(PersonAction::Failed) => Some("shell.hud.action_failed"),
        _ => None,
    }
}

/// Render the HUD line from a view. `None` when there is nothing to show.
///
/// Needs-you tickets win: the oldest one is named with its suggested action.
/// Otherwise the running count and the newest open ticket carry the line.
pub fn render_view(view: &View) -> Option<String> {
    let rows = view.rows();
    if rows.is_empty() {
        return None;
    }
    let running = rows
        .iter()
        .filter(|row| matches!(row.stage, Stage::Working { queued: false }))
        .count();
    let needs_you: Vec<_> = view.needing_person().collect();
    let waiting = needs_you.len();

    let mut args = HashMap::new();
    args.insert("running".to_string(), running.to_string());
    args.insert("waiting".to_string(), waiting.to_string());

    if let Some(row) = needs_you.first() {
        // `View` puts needs-you rows first, in insertion order, so the first
        // is the oldest one waiting on a person.
        args.insert("id".to_string(), row.id.clone());
        args.insert("title".to_string(), short_title(&row.title));
        let action = action_hint(row.stage).unwrap_or("shell.hud.needs_you");
        args.insert("action".to_string(), aish_i18n::t(action));
        Some(aish_i18n::t_with_args("shell.hud.line", &args))
    } else {
        // Newest open ticket: rows are insertion-ordered, so the last one.
        let newest = rows
            .iter()
            .rev()
            .find(|row| !matches!(row.stage, Stage::Ended))?;
        args.insert("id".to_string(), newest.id.clone());
        args.insert("title".to_string(), short_title(&newest.title));
        Some(aish_i18n::t_with_args("shell.hud.line_running", &args))
    }
}

/// Render the HUD for a client. `None` when there is nothing to show.
///
/// Local mode reads the supervisor directly; daemon mode serves a reading at
/// most [`DAEMON_TTL`] old, so typing a command never blocks on the socket.
pub fn render(client: &dyn crate::supervisor_client::SupervisorClient) -> Option<String> {
    if client.is_daemon() {
        let mut cache = DAEMON_CACHE.lock();
        if cache.0.elapsed() < DAEMON_TTL {
            return cache.1.clone();
        }
        let line = client.view().ok().as_ref().and_then(render_view);
        *cache = (Instant::now(), line.clone());
        line
    } else {
        let view = client.view().ok()?;
        render_view(&view)
    }
}

/// Refresh the HUD for the prompt: render, and ring on newly-needing tickets.
///
/// Returns the line to print (if any) with `\x07` prepended when the
/// needs-you set grew since the last refresh.
pub fn refresh(client: &dyn crate::supervisor_client::SupervisorClient) -> Option<String> {
    let line = render(client)?;
    let view = client.view().ok()?;
    let current: HashSet<String> = view.needing_person().map(|row| row.id.clone()).collect();
    let mut last = LAST_NEEDS_YOU.lock();
    let grew = current.iter().any(|id| !last.contains(id));
    *last = current;
    if grew {
        Some(format!("\x07{line}"))
    } else {
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor_client::InProcessClient;
    use aish_supervisor::domain::{Actor, ThreadKey, Trigger, TriggerKind};
    use aish_supervisor::Supervisor;
    use std::sync::Arc;

    fn client() -> (Arc<Supervisor>, InProcessClient) {
        let supervisor = Arc::new(Supervisor::new());
        let output = aish_supervisor_exec::WorkerOutput::default();
        let client = InProcessClient::new(Arc::clone(&supervisor), output);
        (supervisor, client)
    }

    fn trigger(id: &str, text: &str) -> Trigger {
        Trigger {
            id: id.to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: text.to_string(),
            thread: ThreadKey(format!("t-{id}")),
            at: 0,
        }
    }

    /// Make `trigger_id`'s ticket need a person: start its assignment, then
    /// report a question (the only path that raises the attention flag).
    fn raise_question(supervisor: &Supervisor, trigger_id: &str, question: &str) {
        let id = supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == format!("tk-{trigger_id}"))
            .map(|row| row.id.clone())
            .expect("ticket exists");
        assert!(supervisor.assignment_started(&id, false), "slot taken");
        supervisor
            .report(
                &id,
                aish_supervisor::domain::Report {
                    state: aish_supervisor::domain::ReportState::Progress,
                    summary: "stuck".to_string(),
                    question: Some(question.to_string()),
                },
            )
            .expect("report accepted");
    }

    fn clear_bell_state() {
        LAST_NEEDS_YOU.lock().clear();
        // Reset the daemon cache so tests never see a stale reading.
        *DAEMON_CACHE.lock() = (Instant::now() - Duration::from_secs(60), None);
    }

    #[test]
    fn no_tickets_renders_nothing() {
        clear_bell_state();
        let (_supervisor, client) = client();
        assert!(render(&client).is_none());
    }

    #[test]
    fn running_ticket_shows_count_and_title() {
        clear_bell_state();
        let (supervisor, client) = client();
        supervisor.receive(&trigger("1", "rotate tokens"));
        let line = render(&client).expect("hud line");
        assert!(line.contains("tk-1"), "line: {line}");
        assert!(line.contains("rotate tokens"), "line: {line}");
    }

    #[test]
    fn needs_you_first_with_action() {
        clear_bell_state();
        let (supervisor, _client) = client();
        supervisor.receive(&trigger("1", "running thing"));
        supervisor.receive(&trigger("2", "rotate tokens"));
        // tk-1 keeps working; tk-2's report asks a question → needs you.
        raise_question(&supervisor, "2", "which tokens?");
        let view = supervisor.view();
        let line = render_view(&view).expect("hud line");
        assert!(line.contains("tk-2"), "needs-you ticket named: {line}");
        assert!(line.contains("rotate tokens"), "line: {line}");
    }

    #[test]
    fn long_title_is_truncated() {
        clear_bell_state();
        let (supervisor, client) = client();
        let long = "a very long task title that keeps going and going and going and going";
        supervisor.receive(&trigger("1", long));
        let line = render(&client).expect("hud line");
        assert!(line.contains('…'), "truncated: {line}");
        assert!(!line.contains(long), "full title absent: {line}");
    }

    #[test]
    fn bell_rings_only_when_needs_you_grows() {
        clear_bell_state();
        let (supervisor, client) = client();
        supervisor.receive(&trigger("1", "first"));
        supervisor.receive(&trigger("2", "second"));
        raise_question(&supervisor, "2", "which one?");
        // First refresh: tk-2 newly needs a person → ring.
        let first = refresh(&client).expect("line");
        assert!(first.starts_with('\x07'), "rings: {first:?}");
        // Second refresh: same set → no ring.
        let second = refresh(&client).expect("line");
        assert!(!second.starts_with('\x07'), "no repeat ring: {second:?}");
        // A second ticket joins the needs-you set → ring again.
        supervisor.receive(&trigger("3", "third"));
        raise_question(&supervisor, "3", "why?");
        let third = refresh(&client).expect("line");
        assert!(third.starts_with('\x07'), "rings on growth: {third:?}");
    }
}
