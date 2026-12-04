//! Live check of the external-agent argv against a real, installed CLI.
//!
//! Everything the unit tests assert about these agents is a claim about another
//! program's command line: that `omp -p --cwd DIR --no-session
//! --approval-mode always-ask -- PROMPT` is a valid invocation, that it can
//! answer a read-only prompt, and that it writes nothing outside the directory
//! it was given. Those claims can only be checked against the real binary,
//! because a stub accepts every argv a mistake can produce.
//!
//! The test is opt-in — it starts a real coding agent and therefore spends real
//! model quota — and it is skipped unless `AISH_LIVE_AGENT` names the agent
//! (`omp`, `claude`, `codex`). Example:
//!
//! ```text
//! AISH_LIVE_AGENT=omp cargo test -p aish-supervisor --test live_external_agent
//! ```
//!
//! It runs the *shipped* dispatch path: the same discovery, the same argv
//! builder and the same capture code the supervisor uses for a ticket, with the
//! read-only consent and a prompt that asks for one word and forbids commands.
//! A red test here means the ladder would have failed on a real machine.

use std::path::Path;
use std::time::Duration;

use aish_supervisor::agents::{probe_exact_in, Agent, Availability};
use aish_supervisor::{Consent, Readiness};

/// The agent named by `AISH_LIVE_AGENT`, if any.
fn live_agent() -> Option<Agent> {
    let name = std::env::var("AISH_LIVE_AGENT").ok()?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Agent::EXTERNAL
        .iter()
        .copied()
        .find(|agent| agent.label() == name)
        .or_else(|| panic!("AISH_LIVE_AGENT names an unknown agent: {name}"))
}

/// A short, side-effect-free task: one word, no tools.
const PROMPT: &str = "Reply with exactly one word: READY. Do not run any command, \
                      do not read or write any file.";

#[test]
fn the_shipped_read_only_argv_works_against_the_real_agent() {
    let Some(agent) = live_agent() else {
        eprintln!("skipped: set AISH_LIVE_AGENT=omp|claude|codex to run the live check");
        return;
    };
    // The real discovery, with no fallback leakage: the agent must be on PATH.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found: Vec<Availability> = probe_exact_in(&path);
    let some = found
        .iter()
        .find(|one| one.agent == agent)
        .unwrap_or_else(|| panic!("{agent:?} is not on PATH; install it or pick another"));
    let program = some
        .path
        .clone()
        .unwrap_or_else(|| panic!("{agent:?} has no resolved program"));
    assert!(program.is_file(), "{program:?}");

    // A ticket directory of its own, so "wrote nothing here" is checkable.
    let work = tempfile::tempdir().expect("tempdir");
    let answer = aish_supervisor::agents::invoke_program(
        &program,
        agent,
        PROMPT,
        work.path(),
        Duration::from_secs(180),
        Consent::ReadOnly,
    )
    .unwrap_or_else(|failure| panic!("{agent:?} refused the shipped read-only argv: {failure}"));

    // The raw answer is short and is exactly what the agent said: the progress
    // banner is stripped, the words are not rewritten.
    assert!(!answer.trim().is_empty(), "{agent:?} answered nothing");
    assert!(
        answer.chars().count() < 400,
        "a one-word task produced {} chars: {answer}",
        answer.chars().count()
    );
    assert!(
        answer.to_ascii_uppercase().contains("READY"),
        "the answer must be the word asked for: {answer:?}"
    );

    // Read-only means read-only: no new files in the ticket directory (the
    // capture log is removed by `invoke_program`).
    let leftovers: Vec<String> = std::fs::read_dir(work.path())
        .expect("read work dir")
        .filter_map(|entry| {
            entry
                .ok()
                .map(|e| e.file_name().to_string_lossy().into_owned())
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "{agent:?} left files behind for a read-only prompt: {leftovers:?}"
    );
}

#[test]
fn a_path_only_probe_reports_the_agent_as_usable() {
    // What dispatch actually sees: `Unknown` readiness is not a refusal, so the
    // shipped probe can select this agent without having spent a model request.
    let Some(agent) = live_agent() else {
        return;
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = probe_exact_in(&path);
    let some = found.iter().find(|one| one.agent == agent).expect("found");
    assert_eq!(some.readiness, Readiness::Unknown);
    assert!(some.usable());
    assert!(some.agent.support(Consent::ReadOnly), "read-only supported");
    assert!(
        !some.agent.support(Consent::ReadOnly)
            || some.agent.unsupported_reason(Consent::ReadOnly).is_none(),
        "a supported agent has no refusal reason"
    );
    let _ = Path::new("/");
}
