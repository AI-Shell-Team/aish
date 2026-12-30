//! The one-line prompt HUD: what still needs a person.
//!
//! Two rules, both learned from the noise this module used to make:
//!
//! - **Only actionable work reaches the prompt.** A running ticket is not a
//!   request for anything, so it prints nothing: progress belongs in the panel,
//!   and a line above every prompt is a line nobody reads.
//! - **Each item is announced once.** The reminder is keyed by what is being
//!   asked, so the same question never repeats, while a new question on the
//!   same ticket is a new event and warns again.
//!
//! The line names the one real way to act on it — the panel (`Shift+Tab`), and
//! for an approval card the keys that decide it. A reminder that named a
//! prompt-level key which does not exist would be worse than silence.
//!
//! Everything goes through the [`SupervisorClient`] seam, so local and daemon
//! mode share one code path.

use std::collections::HashSet;
use std::sync::LazyLock;

use aish_supervisor::decision::Decision;
use aish_supervisor::stage::{PersonAction, Stage};
use aish_supervisor::{TicketRow, View};
use parking_lot::Mutex;

use crate::supervisor_client::SupervisorClient;

/// Items already announced in this process, so one item warns once.
static ANNOUNCED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// The longest title the one-line HUD carries.
///
/// A long title would push the action off screen, and the action is the part
/// that makes the line worth printing.
const MAX_TITLE: usize = 40;

/// What a person has to do.
///
/// The kinds are not interchangeable: answering a question, deciding a risky
/// tool call, reviewing finished work and retrying a failed turn are different
/// tasks, and a reminder that lumped them together would leave the person
/// guessing which one it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A worker asked a question and is parked on the answer.
    Answer,
    /// A worker wants to run a risky tool, or the supervisor proposes a
    /// monitor: both arrive as approval cards.
    Approval,
    /// A finished turn is waiting for review.
    Review,
    /// A turn failed or is blocked; retrying is the way forward.
    Retry,
    /// A turn ran out of its model-turn budget with the work unfinished.
    ///
    /// Reported apart from [`Kind::Retry`] because the person's decision is
    /// different in kind: nothing failed, so there is nothing to fix — the right
    /// move is usually to resume with a narrower instruction, and a line that
    /// said "failed" would send them looking for a fault that is not there.
    OutOfBudget,
}

/// One thing a person has to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reminder {
    /// Identity across prompts: the ticket or card plus what is being asked.
    key: String,
    /// The ticket or card, as the line names it.
    what: String,
    /// What kind of action it is.
    kind: Kind,
}

/// Shorten a title for the HUD line.
fn short_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.chars().count() <= MAX_TITLE {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_TITLE).collect();
    out.push('…');
    out
}

/// A ticket row as the line names it: the panel's short label, then the title.
///
/// The short label is what the fullscreen panel stamps on the same card, so
/// the reminder and the panel agree on the name; the raw ticket id stays in
/// the label map, not on the line.
fn ticket_what(row: &TicketRow, labels: &mut crate::supervisor_client::SessionLabels) -> String {
    format!("{} {}", labels.assign(&row.id), short_title(&row.title))
}

/// An approval card as the line names it: the panel's short label for its
/// ticket (when it has one), then tool and args.
///
/// A watch proposal carries no ticket (it is board-level), so the condition's
/// name is the whole subject there.
fn decision_what(
    decision: &Decision,
    labels: &mut crate::supervisor_client::SessionLabels,
) -> String {
    let subject = if decision.args_summary.is_empty() {
        decision.tool.clone()
    } else {
        format!("{} {}", decision.tool, decision.args_summary)
    };
    if decision.ticket.is_empty() {
        short_title(&subject)
    } else {
        format!(
            "{} {}",
            labels.assign(&decision.ticket),
            short_title(&subject)
        )
    }
}

/// Every item that needs a person, oldest first.
///
/// `view` carries the ticket stages; `decisions` carries the approval cards,
/// which are not part of the ticket projection. Both come from one snapshot so
/// the line and the announced set describe the same instant. `labels` is the
/// panel's own ticket→`s1` map: a line that named raw ticket ids while the
/// panel showed short labels would send the person hunting for a card they
/// cannot find, so the HUD primes and reuses the same table.
fn reminders(
    view: &View,
    decisions: &[Decision],
    labels: &mut crate::supervisor_client::SessionLabels,
) -> Vec<Reminder> {
    for row in view.rows() {
        labels.assign(&row.id);
    }
    for decision in decisions.iter().filter(|decision| decision.is_pending()) {
        // A watch proposal carries no ticket: it is board-level, so it must
        // not take a session label and shift the numbers of real sessions.
        if !decision.ticket.is_empty() {
            labels.assign(&decision.ticket);
        }
    }
    let mut out = Vec::new();
    for row in view.rows() {
        let kind = match row.stage {
            Stage::Person(PersonAction::Answer) => Kind::Answer,
            Stage::Person(PersonAction::Review) => Kind::Review,
            // A blocked ticket whose retry is not offered is held by a
            // dependency: the action belongs to the dependency's own row, which
            // is the one that reports itself retryable.
            Stage::Person(PersonAction::Blocked | PersonAction::Failed) if row.retryable => {
                // The budget case is recognisable from the report itself: the
                // summary that says "out of turn budget" is the one an
                // incomplete turn leaves behind, on every worker rung.
                if aish_llm::is_incomplete_summary(&row.detail) {
                    Kind::OutOfBudget
                } else {
                    Kind::Retry
                }
            }
            _ => continue,
        };
        // What is being asked is part of the identity: a new question on the
        // same ticket must warn again, the same one must not.
        let subject = row.question.as_deref().unwrap_or(row.detail.as_str());
        out.push(Reminder {
            key: format!("{kind:?}:{}:{subject}", row.id),
            what: ticket_what(row, labels),
            kind,
        });
    }
    for decision in decisions.iter().filter(|decision| decision.is_pending()) {
        out.push(Reminder {
            key: format!("approval:{}", decision.id),
            what: decision_what(decision, labels),
            kind: Kind::Approval,
        });
    }
    out
}

/// Render one reminder.
fn render(reminder: &Reminder) -> String {
    let kind = match reminder.kind {
        Kind::Answer => aish_i18n::t("shell.hud.kind_answer"),
        Kind::Approval => aish_i18n::t("shell.hud.kind_approval"),
        Kind::Review => aish_i18n::t("shell.hud.kind_review"),
        Kind::Retry => aish_i18n::t("shell.hud.kind_retry"),
        Kind::OutOfBudget => aish_i18n::t("shell.hud.kind_out_of_budget"),
    };
    // Only paths that exist today: the panel is the only front end that shows a
    // question or a result card, and `y`/`n` are its approval keys.
    let action = match reminder.kind {
        Kind::Approval => aish_i18n::t("shell.hud.action_approval"),
        _ => aish_i18n::t("shell.hud.action_panel"),
    };
    let mut args = std::collections::HashMap::new();
    args.insert("what".to_string(), reminder.what.clone());
    args.insert("kind".to_string(), kind);
    args.insert("action".to_string(), action);
    aish_i18n::t_with_args("shell.hud.remind", &args)
}

/// The reminder to print at the prompt, or `None` when nothing new needs a
/// person.
///
/// One item per prompt: announcing a batch would be the summary line this
/// module exists to avoid, and every item is still announced exactly once.
///
/// `labels` is the shell's ticket→`s1` table, shared with the fullscreen
/// panel: priming here keeps the prompt line and the panel card naming the
/// same work identically, whichever front saw the ticket first.
pub(crate) fn refresh(
    client: &dyn SupervisorClient,
    labels: &parking_lot::Mutex<crate::supervisor_client::SessionLabels>,
) -> Option<String> {
    let mut announced = ANNOUNCED.lock();
    refresh_with(&mut announced, client, labels)
}

/// [`refresh`] against a caller-owned announced set.
///
/// Split out so a test never shares state with a parallel one: the set is the
/// whole memory of this module, and a test that raced another over it would
/// assert on the other test's tickets.
fn refresh_with(
    announced: &mut HashSet<String>,
    client: &dyn SupervisorClient,
    labels: &parking_lot::Mutex<crate::supervisor_client::SessionLabels>,
) -> Option<String> {
    let (view, console) = client.console_state().ok()?;
    let pending = {
        let mut labels = labels.lock();
        reminders(&view, &console.decisions, &mut labels)
    };
    let current: HashSet<&str> = pending
        .iter()
        .map(|reminder| reminder.key.as_str())
        .collect();
    // Forget what no longer needs a person: a later re-occurrence is a new
    // event and must warn again, and the set must not grow for the life of the
    // process.
    announced.retain(|key| current.contains(key.as_str()));
    let reminder = pending
        .iter()
        .find(|reminder| !announced.contains(&reminder.key))?;
    announced.insert(reminder.key.clone());
    // The bell is the one non-text signal: it reaches a person looking at a
    // different window, and it rings once per item because the line does.
    Some(format!("\x07{}", render(reminder)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor_client::InProcessClient;
    use aish_supervisor::decision::{NewDecision, RiskTier};
    use aish_supervisor::domain::{Actor, Report, ReportState, ThreadKey, Trigger, TriggerKind};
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
            acceptance: Vec::new(),
            at: 0,
        }
    }

    fn row(id: &str, stage: Stage) -> TicketRow {
        TicketRow {
            id: id.to_string(),
            title: "rotate tokens".to_string(),
            stage,
            retryable: false,
            detail: String::new(),
            question: None,
            thread: format!("t-{id}"),
            worker: String::new(),
            goal: String::new(),
            acceptance: Vec::new(),
            review_body: String::new(),
            priority: 0,
            started_at: 0,

            blocked_by: String::new(),
            dependency_held: false,
            waiting_on: Vec::new(),
            workdir: String::new(),
        }
    }

    fn view(rows: Vec<TicketRow>) -> View {
        View::from_parts(rows, 0)
    }

    /// A fresh label table per call, so a test never races another's map.
    fn labels() -> crate::supervisor_client::SessionLabels {
        crate::supervisor_client::SessionLabels::default()
    }

    fn label_table() -> parking_lot::Mutex<crate::supervisor_client::SessionLabels> {
        parking_lot::Mutex::new(crate::supervisor_client::SessionLabels::default())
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
                Report {
                    state: ReportState::Progress,
                    summary: "stuck".to_string(),
                    question: Some(question.to_string()),
                    reviewed: false,
                },
            )
            .expect("report accepted");
    }

    #[test]
    fn hud_and_panel_share_one_label_table() {
        // The regression this pins: the HUD printed raw ticket ids while the
        // panel minted `s1`-style labels for the same card, so a prompt line
        // named a card the person could not find on the board.
        let (supervisor, client) = client();
        supervisor.receive(&trigger("1", "rotate tokens"));
        raise_question(&supervisor, "1", "which tokens?");

        let shared = parking_lot::Mutex::new(crate::supervisor_client::SessionLabels::default());
        let line = refresh_with(&mut HashSet::new(), &client, &shared).expect("reminder");
        assert!(line.contains("s1"), "panel label on the line: {line:?}");

        // The panel side sees the same ticket through the same table and
        // mints the same label — a second front must not renumber.
        let label = shared.lock().assign("tk-1");
        assert_eq!(label, "s1", "{label}");
    }

    #[test]
    fn running_work_is_silent() {
        // The regression this pins: a running ticket used to print a spinner
        // line above every prompt, so the one line that ever mattered was
        // buried under a status summary nobody asked for.
        let rows = vec![
            row("tk-1", Stage::Working { queued: false }),
            row("tk-2", Stage::Working { queued: true }),
            row("tk-3", Stage::Idle),
            row("tk-4", Stage::Interrupted),
        ];
        assert!(reminders(&view(rows), &[], &mut labels()).is_empty());
    }

    #[test]
    fn no_tickets_render_nothing() {
        assert!(reminders(&View::default(), &[], &mut labels()).is_empty());
    }

    #[test]
    fn a_question_names_the_ticket_and_the_panel() {
        aish_i18n::set_locale("en-US");
        let mut ticket = row("tk-1", Stage::Person(PersonAction::Answer));
        ticket.question = Some("which tokens?".to_string());
        let pending = reminders(&view(vec![ticket]), &[], &mut labels());
        assert_eq!(pending.len(), 1);
        let line = render(&pending[0]);
        assert!(
            line.contains("s1"),
            "names the ticket by the panel's short label: {line:?}"
        );
        assert!(!line.contains("tk-1"), "no raw id on the line: {line:?}");
        assert!(line.contains("rotate tokens"), "names the work: {line:?}");
        assert!(
            line.contains(&aish_i18n::t("shell.hud.kind_answer")),
            "answer kind: {line:?}"
        );
        assert!(
            line.contains(&aish_i18n::t("shell.hud.action_panel")),
            "names the real way to act: {line:?}"
        );
    }

    #[test]
    fn review_and_retry_are_distinct_kinds() {
        aish_i18n::set_locale("en-US");
        let mut review = row("tk-1", Stage::Person(PersonAction::Review));
        review.detail = "38/38 tests pass".to_string();
        let mut failed = row("tk-2", Stage::Person(PersonAction::Failed));
        failed.retryable = true;
        let pending = reminders(&view(vec![review, failed]), &[], &mut labels());
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].kind, Kind::Review);
        assert_eq!(pending[1].kind, Kind::Retry);
        let review_line = render(&pending[0]);
        let retry_line = render(&pending[1]);
        assert!(
            review_line.contains(&aish_i18n::t("shell.hud.kind_review")),
            "review kind: {review_line:?}"
        );
        assert!(
            retry_line.contains(&aish_i18n::t("shell.hud.kind_retry")),
            "retry kind: {retry_line:?}"
        );
        assert_ne!(review_line, retry_line, "the kinds must read differently");
    }

    #[test]
    fn an_exhausted_budget_reads_as_unfinished_not_failed() {
        // A person seeing "failed" goes looking for a fault. Nothing failed
        // here: the worker was still working when its turn budget ran out, so
        // the line has to say that, and it has to be a different line from the
        // retry reminder.
        aish_i18n::set_locale("en-US");
        let mut out_of_budget = row("tk-1", Stage::Person(PersonAction::Blocked));
        out_of_budget.retryable = true;
        out_of_budget.detail =
            aish_llm::incomplete_summary(60, "[incomplete: max turns reached]\nanalyzing crate 3");
        let mut failed = row("tk-2", Stage::Person(PersonAction::Failed));
        failed.retryable = true;
        failed.detail = "the provider rejected the key".to_string();

        let pending = reminders(&view(vec![out_of_budget, failed]), &[], &mut labels());
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].kind, Kind::OutOfBudget);
        assert_eq!(pending[1].kind, Kind::Retry);
        let budget_line = render(&pending[0]);
        let failed_line = render(&pending[1]);
        assert!(
            budget_line.contains(&aish_i18n::t("shell.hud.kind_out_of_budget")),
            "budget kind: {budget_line:?}"
        );
        assert!(
            failed_line.contains(&aish_i18n::t("shell.hud.kind_retry")),
            "retry kind: {failed_line:?}"
        );
        assert_ne!(budget_line, failed_line);
    }

    #[test]
    fn a_blocked_ticket_held_by_a_dependency_is_silent() {
        // Its own retry would run work whose input never arrived; the action
        // belongs to the dependency, which reports itself retryable.
        let mut held = row("tk-1", Stage::Person(PersonAction::Blocked));
        held.retryable = false;
        held.blocked_by = "tk-0".to_string();
        assert!(reminders(&view(vec![held]), &[], &mut labels()).is_empty());
    }

    #[test]
    fn a_pending_approval_names_the_decide_keys() {
        aish_i18n::set_locale("en-US");
        let (supervisor, _client) = client();
        let id = supervisor.request_decision(
            NewDecision::tool("tk-1", "bash", RiskTier::High).with_args("rm -rf build"),
        );
        let pending = reminders(&supervisor.view(), &supervisor.decisions(), &mut labels());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, Kind::Approval);
        let line = render(&pending[0]);
        assert!(
            line.contains("s1"),
            "names the ticket by the panel's short label: {line:?}"
        );
        assert!(!line.contains("tk-1"), "no raw id on the line: {line:?}");
        assert!(line.contains("bash"), "names the tool: {line:?}");
        assert!(
            line.contains(&aish_i18n::t("shell.hud.action_approval")),
            "names the approval keys: {line:?}"
        );
        // A decided card is not a request any more.
        supervisor.decide(&id, true).expect("approved");
        assert!(reminders(&supervisor.view(), &supervisor.decisions(), &mut labels()).is_empty());
    }

    /// A watch proposal is board-level, so it has no session label to take:
    /// minting one for its empty ticket shifted every real session after it.
    #[test]
    fn a_watch_proposal_takes_no_session_label() {
        aish_i18n::set_locale("en-US");
        let (supervisor, _client) = client();
        supervisor.receive(&trigger("1", "rotate tokens"));
        supervisor.request_decision(NewDecision::watch(
            aish_supervisor::watch::WatchSpec::new(
                "disk",
                "disk usage",
                aish_supervisor::watch::WatchKind::Disk,
                "%",
                90.0,
                true,
            ),
            "the disk is filling up",
        ));

        let mut labels = labels();
        let pending = reminders(&supervisor.view(), &supervisor.decisions(), &mut labels);
        assert!(
            pending
                .iter()
                .any(|reminder| reminder.kind == Kind::Approval),
            "the watch proposal is still announced: {pending:?}"
        );
        // The first real ticket keeps `s1`; the next one must be `s2`, not
        // `s3` shifted by a label the proposal never deserved.
        assert_eq!(labels.assign("tk-1"), "s1");
        assert_eq!(labels.assign("tk-2"), "s2");
    }

    #[test]
    fn refresh_announces_each_item_once() {
        let (supervisor, client) = client();
        let mut announced = HashSet::new();
        supervisor.receive(&trigger("1", "rotate tokens"));
        // Queued work is not a request for anything.
        assert!(refresh_with(&mut announced, &client, &label_table()).is_none());
        raise_question(&supervisor, "1", "which tokens?");
        let first = refresh_with(&mut announced, &client, &label_table()).expect("reminder");
        assert!(first.starts_with('\x07'), "rings once: {first:?}");
        assert!(
            first.contains("s1"),
            "names the ticket by the panel's short label: {first:?}"
        );
        // The same question is never announced twice.
        assert!(refresh_with(&mut announced, &client, &label_table()).is_none());
    }

    #[test]
    fn a_new_question_on_the_same_ticket_warns_again() {
        let (supervisor, client) = client();
        let mut announced = HashSet::new();
        supervisor.receive(&trigger("1", "rotate tokens"));
        raise_question(&supervisor, "1", "which tokens?");
        assert!(refresh_with(&mut announced, &client, &label_table()).is_some());

        // Answer, then ask again: the new question is a new event.
        supervisor
            .answer("tk-1", "the staging ones")
            .expect("answer accepted");
        let _ = supervisor.next_effect();
        assert!(supervisor.assignment_started("tk-1", false), "slot taken");
        supervisor
            .report(
                "tk-1",
                Report {
                    state: ReportState::Progress,
                    summary: "stuck again".to_string(),
                    question: Some("and prod?".to_string()),
                    reviewed: false,
                },
            )
            .expect("report accepted");
        let again =
            refresh_with(&mut announced, &client, &label_table()).expect("a new question reminds");
        assert!(
            again.contains("s1"),
            "names the ticket by the panel's short label: {again:?}"
        );
    }

    #[test]
    fn an_answered_item_is_forgotten_so_a_later_occurrence_warns() {
        let (supervisor, client) = client();
        let mut announced = HashSet::new();
        supervisor.receive(&trigger("1", "rotate tokens"));
        raise_question(&supervisor, "1", "which tokens?");
        assert!(refresh_with(&mut announced, &client, &label_table()).is_some());
        // Answering clears the attention; the key must not linger, or the same
        // question asked again after a resume would be silent.
        supervisor
            .answer("tk-1", "the staging ones")
            .expect("answer accepted");
        assert!(refresh_with(&mut announced, &client, &label_table()).is_none());
        assert!(
            announced.is_empty(),
            "a resolved item leaves no key behind: {announced:?}"
        );
    }
}
