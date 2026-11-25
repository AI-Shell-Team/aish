//! The shell-side seam to the supervisor: one trait, two hosts.
//!
//! [`SupervisorClient`] is everything the UI (panel, window, `/delegate`)
//! needs from a supervisor. Two implementations:
//!
//! - [`InProcessClient`] — the supervisor lives in this process (today's
//!   behavior, unchanged). Used when the daemon is off or unreachable.
//! - [`DaemonClientHost`] — forwards every call to the resident daemon over
//!   its socket. The shell holds no supervisor state and never opens the
//!   store file: the daemon is the single writer.
//!
//! Switching between them happens once, at shell startup (see
//! `AishShell::build_supervisor_client`); everything downstream is the trait.

use aish_supervisor::daemon::DaemonClient as IpcClient;
use aish_supervisor::domain::Trigger;
use aish_supervisor::stage::Stage;
use aish_supervisor::{Refusal, Supervisor, View};

/// Errors a UI action can hit. `Daemon(String)` carries the reason so the
/// panel can show it the same way a local `Refusal` would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Daemon(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Daemon(e) => write!(f, "{e}"),
        }
    }
}

impl From<Refusal> for ClientError {
    fn from(refusal: Refusal) -> Self {
        ClientError::Daemon(format!("{refusal:?}"))
    }
}

impl From<aish_supervisor::daemon::ClientError> for ClientError {
    fn from(err: aish_supervisor::daemon::ClientError) -> Self {
        ClientError::Daemon(err.to_string())
    }
}

/// The supervisor as the UI sees it.
///
/// `view` returns the local projection type [`View`] in both hosts: the daemon
/// wire shape is converted before it reaches a caller, so no UI code knows
/// there is a socket anywhere.
pub trait SupervisorClient: Send + Sync {
    /// Whether this host forwards to the resident daemon. The HUD caches only
    /// daemon reads (2s TTL); the in-process supervisor is a memory read.
    fn is_daemon(&self) -> bool;
    fn receive(&self, trigger: &Trigger) -> Result<Option<String>, ClientError>;
    /// Register a periodic task (daemon mode only; local mode refuses).
    fn schedule(&self, timer: &aish_supervisor::TimerSpec) -> Result<(), ClientError>;
    /// Remove a periodic task by id; unknown ids are fine.
    fn unschedule(&self, timer_id: &str) -> Result<(), ClientError>;
    fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError>;
    fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError>;
    fn retry(&self, ticket: &str) -> Result<(), ClientError>;
    fn stop(&self, ticket: &str) -> Result<(), ClientError>;
    fn view(&self) -> Result<View, ClientError>;
    /// Recent worker output for `ticket`, newest last. In-process this is the
    /// shared ring; against the daemon it is whatever the last `View` carried.
    fn output_tail(&self, ticket: &str, max_lines: usize) -> Vec<String>;
}

/// The supervisor inside this process. Every call maps 1:1 onto the crate API,
/// which is what the UI did before the daemon existed.
pub struct InProcessClient {
    supervisor: std::sync::Arc<Supervisor>,
    output: aish_supervisor_exec::WorkerOutput,
}

impl InProcessClient {
    pub fn new(
        supervisor: std::sync::Arc<Supervisor>,
        output: aish_supervisor_exec::WorkerOutput,
    ) -> Self {
        Self { supervisor, output }
    }
}

impl SupervisorClient for InProcessClient {
    fn is_daemon(&self) -> bool {
        false
    }
    fn receive(&self, trigger: &Trigger) -> Result<Option<String>, ClientError> {
        Ok(self
            .supervisor
            .receive(trigger)
            .map(|decision| format!("{decision:?}")))
    }

    fn schedule(&self, _timer: &aish_supervisor::TimerSpec) -> Result<(), ClientError> {
        // The in-process supervisor has no clock: its passes run when the user
        // types, so a timer would never fire. Refusing beats accepting a task
        // that silently does nothing.
        Err(ClientError::Daemon(
            "timers need the resident supervisor daemon".into(),
        ))
    }

    fn unschedule(&self, timer_id: &str) -> Result<(), ClientError> {
        self.supervisor.unschedule(timer_id);
        Ok(())
    }

    fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.answer(ticket, text)?)
    }

    fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.say(ticket, text)?)
    }

    fn retry(&self, ticket: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.retry(ticket)?)
    }

    fn stop(&self, ticket: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.stop(ticket)?)
    }

    fn view(&self) -> Result<View, ClientError> {
        Ok(self.supervisor.view())
    }

    fn output_tail(&self, ticket: &str, max_lines: usize) -> Vec<String> {
        let guard = self.output.lock();
        guard
            .get(ticket)
            .map(|buf| buf.iter().rev().take(max_lines).rev().cloned().collect())
            .unwrap_or_default()
    }
}

/// The resident daemon, seen from the shell. State stays on the other side of
/// the socket; `view` converts the wire projection into the local [`View`].
pub struct DaemonClientHost {
    ipc: IpcClient,
    /// The last `View`, cached so `output_tail` can name the rows without a
    /// second round trip. Refreshed on every `view()`.
    last_view: parking_lot::Mutex<Option<ViewWire>>,
}

use aish_supervisor::daemon::ViewWire;

impl DaemonClientHost {
    pub fn new(ipc: IpcClient) -> Self {
        Self {
            ipc,
            last_view: parking_lot::Mutex::new(None),
        }
    }

    pub fn inner(&self) -> &IpcClient {
        &self.ipc
    }
}

impl SupervisorClient for DaemonClientHost {
    fn is_daemon(&self) -> bool {
        true
    }
    fn receive(&self, trigger: &Trigger) -> Result<Option<String>, ClientError> {
        self.ipc.delegate(trigger)?;
        Ok(None)
    }

    fn schedule(&self, timer: &aish_supervisor::TimerSpec) -> Result<(), ClientError> {
        self.ipc.schedule(timer)?;
        Ok(())
    }

    fn unschedule(&self, timer_id: &str) -> Result<(), ClientError> {
        self.ipc.unschedule(timer_id)?;
        Ok(())
    }

    fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        Ok(self.ipc.answer(ticket, text)?)
    }

    fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        Ok(self.ipc.say(ticket, text)?)
    }

    fn retry(&self, ticket: &str) -> Result<(), ClientError> {
        Ok(self.ipc.retry(ticket)?)
    }

    fn stop(&self, ticket: &str) -> Result<(), ClientError> {
        Ok(self.ipc.stop(ticket)?)
    }

    fn view(&self) -> Result<View, ClientError> {
        let wire: ViewWire = self.ipc.view()?;
        let view = wire_to_view(&wire);
        *self.last_view.lock() = Some(wire);
        Ok(view)
    }

    fn output_tail(&self, ticket: &str, max_lines: usize) -> Vec<String> {
        // The daemon carries each row's output tail in the ViewWire (read
        // from its shared output ring), so the cached last_view is the source.
        let guard = self.last_view.lock();
        guard
            .as_ref()
            .and_then(|wire| wire.rows.iter().find(|row| row.id == ticket))
            .map(|row| {
                if max_lines == 0 {
                    Vec::new()
                } else {
                    let skip = row.output_tail.len().saturating_sub(max_lines);
                    row.output_tail[skip..].to_vec()
                }
            })
            .unwrap_or_default()
    }
}

/// Convert the wire projection into the local [`View`].
fn wire_to_view(wire: &ViewWire) -> View {
    let rows = wire
        .rows
        .iter()
        .map(|row| aish_supervisor::TicketRow {
            id: row.id.clone(),
            title: row.title.clone(),
            stage: parse_stage(&row.stage),
            retryable: row.retryable,
            detail: row.detail.clone(),
            question: row.question.clone(),
            thread: row.thread.clone(),
            worker: row.worker.clone(),
            goal: row.goal.clone(),
        })
        .collect();
    View::from_parts(rows, wire.pending_effects)
}

/// Parse the `format!("{stage:?}")` the wire carries back into a [`Stage`].
fn parse_stage(text: &str) -> Stage {
    match text {
        "Ended" => Stage::Ended,
        "Idle" => Stage::Idle,
        "Person(Answer)" => Stage::Person(aish_supervisor::stage::PersonAction::Answer),
        "Person(Review)" => Stage::Person(aish_supervisor::stage::PersonAction::Review),
        "Person(Blocked)" => Stage::Person(aish_supervisor::stage::PersonAction::Blocked),
        "Person(Failed)" => Stage::Person(aish_supervisor::stage::PersonAction::Failed),
        "Working { queued: true }" => Stage::Working { queued: true },
        "Working { queued: false }" => Stage::Working { queued: false },
        other => {
            // `format!("{:?}")` is stable within a build, but never guess on a
            // mismatch: a stage the parser does not know reads as working, the
            // safest middle state (retryable/stop still address it).
            tracing::debug!(%other, "unknown wire stage");
            Stage::Working { queued: false }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_supervisor::domain::{Actor, ThreadKey, TriggerKind};

    fn trigger(id: &str) -> Trigger {
        Trigger {
            id: id.into(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "task".into(),
            thread: ThreadKey("s".into()),
            at: 0,
        }
    }

    #[test]
    fn in_process_client_creates_a_ticket_via_receive() {
        let client = InProcessClient::new(
            std::sync::Arc::new(Supervisor::new()),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        client.receive(&trigger("t-1")).unwrap();
        let view = client.view().unwrap();
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].id, "tk-t-1");
        assert!(matches!(view.rows()[0].stage, Stage::Working { .. }));
    }

    #[test]
    fn wire_stage_parsing_covers_every_variant() {
        assert!(matches!(parse_stage("Ended"), Stage::Ended));
        assert!(matches!(parse_stage("Idle"), Stage::Idle));
        assert!(matches!(
            parse_stage("Person(Answer)"),
            Stage::Person(aish_supervisor::stage::PersonAction::Answer)
        ));
        assert!(matches!(
            parse_stage("Working { queued: true }"),
            Stage::Working { queued: true }
        ));
        assert!(matches!(
            parse_stage("Working { queued: false }"),
            Stage::Working { queued: false }
        ));
        assert!(matches!(parse_stage("??"), Stage::Working { .. }));
    }

    #[test]
    fn wire_to_view_keeps_fields_and_counts() {
        let wire = ViewWire {
            rows: vec![aish_supervisor::daemon::TicketRowWire {
                id: "tk-x".into(),
                title: "T".into(),
                stage: "Working { queued: false }".into(),
                retryable: false,
                detail: "d".into(),
                question: None,
                thread: "s".into(),
                worker: "aish".into(),
                goal: String::new(),
                output_tail: vec!["[worker] start: t".into()],
            }],
            pending_effects: 2,
            waiting_count: 0,
            open_count: 1,
            summary: "s".into(),
        };
        let view = wire_to_view(&wire);
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].worker, "aish");
        assert_eq!(view.pending_effects(), 2);
    }

    #[test]
    fn daemon_client_output_tail_reads_the_cached_wire() {
        let ipc = aish_supervisor::daemon::DaemonClient::new("nonexistent.sock".into());
        let host = DaemonClientHost::new(ipc);
        let wire = ViewWire {
            rows: vec![aish_supervisor::daemon::TicketRowWire {
                id: "tk-1".into(),
                title: "T".into(),
                stage: "Idle".into(),
                retryable: false,
                detail: "d".into(),
                question: None,
                thread: "s".into(),
                worker: "aish".into(),
                goal: String::new(),
                output_tail: vec!["a".into(), "b".into(), "c".into()],
            }],
            pending_effects: 0,
            waiting_count: 0,
            open_count: 1,
            summary: "s".into(),
        };
        *host.last_view.lock() = Some(wire);
        assert_eq!(host.output_tail("tk-1", 10), vec!["a", "b", "c"]);
        assert_eq!(host.output_tail("tk-1", 2), vec!["b", "c"]);
        assert!(host.output_tail("tk-missing", 5).is_empty());
    }
}
