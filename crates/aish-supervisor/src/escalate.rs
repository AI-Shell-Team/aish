//! Which worker a ticket goes to, and what happens when that worker fails.
//!
//! The supervisor's job is to dispatch and check, never to do the work. The
//! ladder is:
//!
//! 1. [`Agent::Aish`] — the shell's own model loop. Cheapest, no dependency,
//!    and it is the only one that can talk to the supervisor's own tools.
//! 2. An external coding agent already installed here (`claude`, `codex`,
//!    `omp`, `opencode`, `pi`). Tried in that order once aish has failed, or
//!    immediately when the ticket is marked hard.
//!
//! "Hard" is decided before any work starts, from the ticket text alone, so the
//! decision is testable and does not depend on a model agreeing with itself.
//! Escalation after a failure is decided by the pass, which knows the report.

use std::time::Duration;

use crate::agents::{self, Agent, Availability, Failure};
use crate::domain::{Report, ReportState};

/// How long an external agent gets before it is killed.
///
/// Generous: these tools solve real tasks, and the panel keeps painting while
/// one runs. The point of the budget is that a wedged agent cannot hold a
/// ticket forever, not that the work must be quick.
pub const DEFAULT_BUDGET: Duration = Duration::from_secs(600);

/// Words that mark a ticket as too large for the built-in loop.
///
/// Deliberately conservative: escalating costs a subprocess and a different
/// model, so a ticket only goes external when it names one of these. A false
/// negative costs one retry; a false positive spends an agent on a task aish
/// could have done.
const HARD_MARKERS: [&str; 18] = [
    "refactor",
    "migrate",
    "migration",
    "rewrite",
    "port ",
    "upgrade",
    "architect",
    "redesign",
    "implement the",
    "multiple files",
    "across the codebase",
    "entire",
    "whole module",
    "test suite",
    "benchmark",
    "profile",
    "debug the crash",
    "investigate why",
];

/// Whether a ticket is hard enough to hand straight to an external agent.
///
/// Matched case-insensitively on the whole task text. A short task never
/// escalates: "fix the typo" is not a migration however it is phrased.
pub fn is_hard(task: &str) -> bool {
    let lower = task.to_ascii_lowercase();
    if lower.split_whitespace().count() < 4 {
        return false;
    }
    HARD_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// The worker for one dispatch, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// Where the work goes.
    pub agent: Agent,
    /// Human-readable reason, shown on the panel so the operator can see why a
    /// ticket left the shell.
    pub reason: String,
}

/// Pick a worker for a new ticket.
///
/// `installed` is what the probe found, in escalation order. Nothing installed
/// means everything falls back to aish, which always exists.
pub fn choose(task: &str, installed: &[Availability]) -> Choice {
    let external = installed
        .iter()
        .find(|one| one.available())
        .map(|one| one.agent);
    if is_hard(task) {
        if let Some(agent) = external {
            return Choice {
                agent,
                reason: format!("hard task: escalated to {}", agent.label()),
            };
        }
        return Choice {
            agent: Agent::Aish,
            reason: "hard task, but no external agent is installed".to_string(),
        };
    }
    Choice {
        agent: Agent::Aish,
        reason: "handled by the built-in loop".to_string(),
    }
}

/// Pick a worker after `failed` went wrong.
///
/// Escalation moves one rung down the ladder: aish hands over to the first
/// installed external agent, and an external agent that fails has nothing left
/// to try. `already` records which agents this ticket has used, so a retry
/// never sends the same task to the same refusing agent twice.
pub fn escalate(failed: Agent, already: &[Agent], installed: &[Availability]) -> Option<Choice> {
    // One rung down: never the agent that just failed, never one this ticket
    // already used. Trying a refusing agent twice spends the budget twice for
    // the same refusal.
    let next = installed
        .iter()
        .filter(|one| one.available())
        .map(|one| one.agent)
        .chain(std::iter::once(Agent::AishExec))
        .find(|agent| !already.contains(agent) && *agent != failed)?;
    Some(Choice {
        agent: next,
        reason: format!("{} failed: escalated to {}", failed.label(), next.label()),
    })
}

/// Whether a refusal is worth escalating, as opposed to retrying.
///
/// A worker that could not be started, timed out, or refused for lack of auth
/// has told us nothing about the task; another agent may still do it. A worker
/// that ran and answered has done the task, however unhappy the answer.
pub fn should_escalate(failure: &Failure) -> bool {
    match failure {
        Failure::NotInstalled | Failure::Spawn(_) | Failure::Timeout(_) | Failure::Empty => true,
        // A refusal is about credentials or policy, which differ per agent.
        Failure::Exited { .. } => true,
    }
}

/// A report for an external agent's answer.
///
/// The answer becomes the summary; the panel shows it as the ticket's detail.
/// An agent that answered is `ready` even if its answer is a description of
/// work it could not do: only the worker can say "blocked", so the summary is
/// kept verbatim for the person rather than guessed at.
pub fn report_for(answer: &str) -> Report {
    Report {
        state: ReportState::Ready,
        summary: answer.to_string(),
        question: None,
    }
}

/// A report for a worker that could not run.
pub fn failure_report(agent: Agent, failure: &Failure) -> Report {
    Report {
        state: ReportState::Failed,
        summary: format!("{} {}", agent.label(), failure),
        question: None,
    }
}

/// What an executor should do with a ticket.
///
/// Computed from the ticket text and what has already been tried, so the
/// decision itself is testable without a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Run the shell's own model loop.
    BuiltIn,
    /// Run this external agent.
    External(Agent),
    /// Nothing can run it; report so the ticket reaches a person.
    GiveUp(String),
}

/// Resolve the plan for a ticket.
///
/// `attempted` lists the agents that already refused, oldest first. When it is
/// empty this is a first dispatch and [`choose`] decides; otherwise the ticket
/// is escalated one rung.
pub fn plan(task: &str, attempted: &[Agent], installed: &[Availability]) -> Plan {
    match attempted.last() {
        None => match choose(task, installed) {
            Choice {
                agent: Agent::Aish, ..
            } => Plan::BuiltIn,
            Choice { agent, .. } => Plan::External(agent),
        },
        Some(&failed) => match escalate(failed, attempted, installed) {
            Some(Choice { agent, .. }) => Plan::External(agent),
            None => Plan::GiveUp(format!(
                "{} failed and every other worker was already tried",
                failed.label()
            )),
        },
    }
}

/// An executor that dispatches to external agents and never does the work.
///
/// The shell wraps this: a ticket the plan sends to aish is run by the shell's
/// own session, which is the only thing that can, and one the plan sends
/// external is run here.
pub struct EscalatingExecutor {
    /// What the probe found, in escalation order.
    installed: Vec<Availability>,
    /// The directory tickets work in.
    work_root: Option<std::path::PathBuf>,
    /// How long an external agent gets.
    budget: Duration,
}

impl EscalatingExecutor {
    /// Build with the machine's installed agents.
    pub fn probe(work_root: Option<std::path::PathBuf>) -> Self {
        Self {
            installed: agents::probe(),
            work_root,
            budget: DEFAULT_BUDGET,
        }
    }

    /// Build with an explicit probe result, for tests.
    pub fn with_installed(
        installed: Vec<Availability>,
        work_root: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            installed,
            work_root,
            budget: DEFAULT_BUDGET,
        }
    }

    /// The agents this machine can dispatch to.
    pub fn installed(&self) -> &[Availability] {
        &self.installed
    }

    /// Which agents are actually present, for the panel's roster.
    pub fn roster(&self) -> Vec<(Agent, bool)> {
        self.installed
            .iter()
            .map(|one| (one.agent, one.available()))
            .collect()
    }

    /// Run one external agent for a ticket.
    ///
    /// The program is the one the probe already resolved rather than a fresh
    /// `PATH` lookup: `PATH` is process-global, so resolving by name again could
    /// launch a different binary than the roster names — most dangerously, a
    /// real agent where a test meant to run its stub.
    pub fn run_external(&self, agent: Agent, ticket_id: &str, prompt: &str) -> Report {
        let Some(root) = self.work_root.as_ref() else {
            return failure_report(agent, &Failure::Spawn("no work root".to_string()));
        };
        let Some(program) = self.program_for(agent) else {
            return failure_report(agent, &Failure::NotInstalled);
        };
        let dir = root.join(crate::sanitize_for_path(ticket_id));
        if let Err(err) = std::fs::create_dir_all(&dir) {
            return failure_report(agent, &Failure::Spawn(err.to_string()));
        }
        match agents::invoke_program(&program, agent, prompt, &dir, self.budget) {
            Ok(answer) => report_for(&answer),
            Err(failure) => failure_report(agent, &failure),
        }
    }

    /// The binary that runs `agent`.
    ///
    /// The probe result is used for the agents it probed: resolving by name
    /// again could launch a different binary than the roster names — most
    /// dangerously, a real agent where a test meant to run its stub. `aish-exec`
    /// is not in the probe because it is never missing, so it resolves to this
    /// process's own binary. That lookup is what makes the last rung real: it
    /// used to come back `NotInstalled` every time, so a machine with no coding
    /// agent had no worker at all.
    fn program_for(&self, agent: Agent) -> Option<std::path::PathBuf> {
        match agent {
            // aish's own loop is the caller's job, not a subprocess.
            Agent::Aish => None,
            Agent::AishExec => Agent::self_executable(),
            other => self
                .installed
                .iter()
                .find(|one| one.agent == other)
                .and_then(|one| one.path.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn installed(agents: &[Agent]) -> Vec<Availability> {
        Agent::EXTERNAL
            .iter()
            .map(|&agent| Availability {
                agent,
                path: agents
                    .contains(&agent)
                    .then(|| PathBuf::from(format!("/usr/bin/{agent:?}"))),
            })
            .collect()
    }

    #[test]
    fn an_ordinary_ticket_stays_in_the_shell() {
        // The common case must not pay for a subprocess.
        let choice = choose(
            "fix the failing assertion in parser_test",
            &installed(&[Agent::Claude]),
        );
        assert_eq!(choice.agent, Agent::Aish);
    }

    #[test]
    fn a_hard_ticket_goes_to_the_first_installed_agent() {
        let choice = choose(
            "migrate the parser to the new tokenizer across the codebase",
            &installed(&[Agent::Codex, Agent::Omp]),
        );
        assert_eq!(
            choice.agent,
            Agent::Codex,
            "escalation order, not alphabetical"
        );
        assert!(choice.reason.contains("hard task"), "{}", choice.reason);
    }

    #[test]
    fn a_hard_ticket_with_nothing_installed_still_runs() {
        let choice = choose(
            "refactor the whole module into separate files",
            &installed(&[]),
        );
        assert_eq!(choice.agent, Agent::Aish);
        assert!(
            choice.reason.contains("no external agent"),
            "{}",
            choice.reason
        );
    }

    #[test]
    fn a_three_word_ticket_is_never_hard() {
        // "rewrite" alone must not escalate: length is part of the signal.
        assert!(!is_hard("rewrite the parser"));
        assert!(is_hard("rewrite the parser so it handles nested generics"));
    }

    #[test]
    fn escalation_moves_one_rung_and_remembers_who_failed() {
        let found = installed(&[Agent::Claude, Agent::Omp]);
        let next = escalate(Agent::Aish, &[Agent::Aish], &found).unwrap();
        assert_eq!(next.agent, Agent::Claude);
        // Claude already refused, so the next attempt skips it.
        let next = escalate(Agent::Claude, &[Agent::Aish, Agent::Claude], &found).unwrap();
        assert_eq!(next.agent, Agent::Omp);
        // Past the last installed agent the ladder ends at aish itself, run as
        // a subprocess: a fresh machine with nothing but aish still has a
        // worker, so an exhausted install list must not mean "give up".
        let next = escalate(
            Agent::Omp,
            &[Agent::Aish, Agent::Claude, Agent::Omp],
            &found,
        )
        .unwrap();
        assert_eq!(next.agent, Agent::AishExec);
        // Once aish-exec has run too, there is genuinely nothing left.
        assert!(escalate(
            Agent::AishExec,
            &[Agent::Aish, Agent::Claude, Agent::Omp, Agent::AishExec],
            &found
        )
        .is_none());
    }

    #[test]
    fn a_first_dispatch_on_a_hard_ticket_plans_the_external_agent() {
        let found = installed(&[Agent::Omp]);
        assert_eq!(
            plan("migrate every call site to the new API", &[], &found),
            Plan::External(Agent::Omp)
        );
        assert_eq!(plan("fix the typo", &[], &found), Plan::BuiltIn);
    }

    #[test]
    fn a_fresh_machine_escalates_to_aish_itself_not_to_giving_up() {
        // The machine has nothing installed, and the built-in turn failed. The
        // next worker is `aish --exec` as a child process, which exists
        // wherever the shell exists.
        let found = installed(&[]);
        assert_eq!(
            plan("fix it", &[Agent::Aish], &found),
            Plan::External(Agent::AishExec)
        );
    }

    #[test]
    fn an_exhausted_ladder_reports_instead_of_looping() {
        // Only after aish-exec has also failed is there nothing left to try.
        let found = installed(&[]);
        match plan("fix it", &[Agent::Aish, Agent::AishExec], &found) {
            Plan::GiveUp(reason) => assert!(reason.contains("aish-exec"), "{reason}"),
            other => panic!("expected GiveUp, got {other:?}"),
        }
    }

    #[test]
    fn any_failure_is_worth_trying_another_agent() {
        // None of these say anything about whether the task is doable.
        assert!(should_escalate(&Failure::NotInstalled));
        assert!(should_escalate(&Failure::Timeout(Duration::from_secs(5))));
        assert!(should_escalate(&Failure::Empty));
        assert!(should_escalate(&Failure::Spawn("boom".into())));
        assert!(should_escalate(&Failure::Exited {
            code: Some(1),
            stderr: "not logged in".into()
        }));
    }

    #[test]
    fn an_external_agent_runs_in_the_ticket_directory_and_names_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let stub = agents_dir.join("omp");
        std::fs::write(&stub, "#!/bin/sh\npwd\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let executor = EscalatingExecutor::with_installed(
            vec![Availability {
                agent: Agent::Omp,
                path: Some(stub),
            }],
            Some(work.clone()),
        );
        // The executor runs the binary the probe resolved (`stub`), so the
        // ticket's work lands there without touching the process `PATH`.
        let report = executor.run_external(Agent::Omp, "tk-1", "do it");

        assert_eq!(report.state, ReportState::Ready);
        assert!(
            report
                .summary
                .contains(&work.join("tk-1").display().to_string()),
            "{}",
            report.summary
        );
    }

    #[test]
    fn aish_exec_resolves_to_this_binary_even_though_it_is_never_probed() {
        // The regression: the last rung looked itself up in the probe results,
        // where it never appears, so every exhausted ladder ended in
        // "aish-exec not installed" and a fresh machine had no worker.
        let executor = EscalatingExecutor::with_installed(installed(&[]), None);
        let program = executor.program_for(Agent::AishExec).expect("self");
        assert!(program.is_absolute(), "{program:?}");
        assert!(program.exists(), "{program:?}");
        // The built-in loop is never a subprocess.
        assert!(executor.program_for(Agent::Aish).is_none());
        // An unprobed external agent has no program.
        assert!(executor.program_for(Agent::Claude).is_none());
    }

    #[test]
    fn a_missing_agent_becomes_a_failed_report_not_a_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let executor =
            EscalatingExecutor::with_installed(installed(&[]), Some(tmp.path().to_path_buf()));
        // No agent in the roster resolved a path, so this is `NotInstalled`
        // without consulting `PATH` at all.
        let report = executor.run_external(Agent::Claude, "tk-2", "do it");
        assert_eq!(report.state, ReportState::Failed);
        assert!(report.summary.contains("claude"), "{}", report.summary);
    }

    #[test]
    fn the_roster_says_which_agents_are_present() {
        let executor = EscalatingExecutor::with_installed(installed(&[Agent::Omp]), None);
        let roster = executor.roster();
        assert_eq!(roster.len(), Agent::EXTERNAL.len());
        assert_eq!(roster.iter().filter(|(_, present)| *present).count(), 1);
    }
}
