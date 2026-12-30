use super::parse::{truncate_chars, MAX_RAW_LINE_CHARS};
use super::probe::{fallback_dirs, home_dir};
use super::run::{acp_capable_with, read_capped_line, MAX_LINE_BYTES};
use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Which agents this build drives as a live session.
///
/// A session is tried first and a binary that cannot be driven as one falls
/// back to the one-shot form, so a wrapper script or an older build still
/// works. `codex` stays one-shot: its `app-server` is not ACP.
#[test]
fn the_session_capable_agents_are_the_ones_with_an_acp_mode() {
    assert!(acp_capable_with(Agent::Omp, true), "omp has `omp acp`");
    assert!(
        acp_capable_with(Agent::Opencode, true),
        "opencode has `opencode acp`"
    );
    for agent in [
        Agent::Aish,
        Agent::AishExec,
        Agent::Claude,
        Agent::Codex,
        Agent::Pi,
    ] {
        assert!(
            !acp_capable_with(agent, true),
            "{agent:?} has no ACP mode this build drives"
        );
    }
}

/// ACP is opt-in: the environment is what opens the gate, not the agent.
///
/// An ACP session ignores `--approval-mode`, so driving one without an
/// explicit choice would grant write and execute authority that the
/// one-shot form denies.
#[test]
fn a_session_needs_the_environment_to_opt_in() {
    assert!(!acp_capable_with(Agent::Omp, false));
    assert!(!acp_capable_with(Agent::Opencode, false));
}

/// An agent's ACP argv carries no prompt: it is a `session/prompt` request.
#[test]
fn the_acp_argv_carries_the_consent_and_no_prompt() {
    for (consent, expected) in [
        (Consent::ReadOnly, "always-ask"),
        (Consent::Workspace, "write"),
        (Consent::Exec, "yolo"),
    ] {
        let argv = Agent::Omp.acp_argv(consent).expect("omp has an ACP mode");
        assert_eq!(argv[0], "acp", "it is a subcommand: {argv:?}");
        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "--approval-mode" && pair[1] == expected),
            "the consent rides in argv: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg == "--no-session"),
            "a live session is the point: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg == "-p" || arg == "--mode"),
            "the prompt is a request, not a flag: {argv:?}"
        );
    }
    // opencode's ACP takes no permission flag at all: its tools ask over the
    // protocol, which is the channel `crate::acp` answers.
    let opencode = Agent::Opencode
        .acp_argv(Consent::Workspace)
        .expect("opencode has an ACP mode");
    assert_eq!(opencode, vec!["acp".to_string()], "{opencode:?}");
    assert!(
        Agent::Codex.acp_argv(Consent::Workspace).is_none(),
        "no ACP client path for codex in this build"
    );
}

fn stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    // Write-through a unique staged name and rename into place: writing
    // straight to `path` can race on the same inode when a prior child
    // from another test is still executing it, which Linux reports as
    // ETXTBSY ("Text file busy").
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staged = dir.join(format!(
        "{name}.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&staged, body).unwrap();
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.join(name);
    std::fs::rename(&staged, &path).unwrap();
    path
}

#[test]
fn aish_has_no_binary_and_no_argv() {
    // aish is this process: dispatching "to aish" must never spawn anything.
    assert!(Agent::Aish.binary().is_none());
    assert!(Agent::Aish
        .argv("do it", Path::new("/tmp"), Consent::Workspace)
        .is_empty());
}

#[test]
fn every_external_agent_runs_headless() {
    // The regression this guards: an interactive invocation would take the
    // terminal from the panel. Each of these must ask for a one-shot run.
    let dir = Path::new("/work");
    let consent = Consent::Workspace;
    assert!(Agent::Claude
        .argv("p", dir, consent)
        .contains(&"-p".to_string()));
    assert_eq!(Agent::Codex.argv("p", dir, consent)[0], "exec");
    assert!(Agent::Omp
        .argv("p", dir, consent)
        .contains(&"-p".to_string()));
    assert_eq!(Agent::Opencode.argv("p", dir, consent)[0], "run");
    assert!(Agent::Pi
        .argv("p", dir, consent)
        .contains(&"-p".to_string()));
    for agent in Agent::EXTERNAL {
        assert!(
            agent.argv("p", dir, consent).iter().any(|arg| arg == "p"),
            "{agent:?} must carry the prompt"
        );
    }
}

#[test]
fn the_permission_flags_follow_the_configured_consent() {
    // The permission a worker runs with is decided before it starts: these
    // processes cannot ask the gate, so an argv without the mode would run
    // with the agent's own default (for omp, that is provider-dependent).
    let dir = Path::new("/work/tk");
    let flags = |agent: Agent, consent: Consent| agent.argv("p", dir, consent);

    // Read-only is a real level, not a missing flag.
    assert!(flags(Agent::Claude, Consent::ReadOnly).contains(&"plan".to_string()));
    assert!(flags(Agent::Codex, Consent::ReadOnly).contains(&"read-only".to_string()));
    assert!(flags(Agent::Omp, Consent::ReadOnly).contains(&"always-ask".to_string()));
    // The workspace level writes but never executes.
    assert!(flags(Agent::Claude, Consent::Workspace).contains(&"acceptEdits".to_string()));
    assert!(flags(Agent::Codex, Consent::Workspace).contains(&"workspace-write".to_string()));
    assert!(flags(Agent::Omp, Consent::Workspace).contains(&"write".to_string()));
    // The exec level is the one a supervisor dispatch uses by default: the
    // worker gets the same tools a person would by opening the agent.
    assert!(flags(Agent::Claude, Consent::Exec).contains(&"bypassPermissions".to_string()));
    assert!(flags(Agent::Codex, Consent::Exec).contains(&"danger-full-access".to_string()));
    assert!(flags(Agent::Omp, Consent::Exec).contains(&"yolo".to_string()));
    // Only the exec level may say yolo; read/write tickets stay gated.
    for consent in [Consent::ReadOnly, Consent::Workspace] {
        for agent in Agent::EXTERNAL {
            assert!(
                !agent.argv("p", dir, consent).iter().any(|a| a == "yolo"),
                "{agent:?} must not run in yolo at {consent:?}"
            );
        }
    }
    // And an agent that cannot express either level in the *one-shot* form
    // says so instead of silently accepting the flag set it happens to
    // have. Over ACP it is usable: `opencode acp` takes no permission flag
    // because its tools ask over the protocol, which this build answers.
    assert!(!Agent::Opencode.support(Consent::ReadOnly));
    assert_eq!(
        Agent::Opencode.unsupported_reason(Consent::Workspace),
        None,
        "opencode is dispatchable as a session"
    );
    assert!(
        Agent::Pi.unsupported_reason(Consent::Workspace).is_some(),
        "pi has no ACP mode and no permission flag"
    );
}

#[test]
fn a_daemon_finds_an_agent_installed_in_the_user_prefix() {
    // The regression: a supervisor daemon started from a session whose PATH
    // predates the user's installers (`~/.local/bin`) reported "no coding
    // agent installed" on a machine where `omp` runs all day.
    let dirs = fallback_dirs();
    assert!(
        dirs.iter().any(|dir| dir.ends_with(".local/bin")),
        "the per-user prefix must be searched: {dirs:?}"
    );
    // PATH wins when it can answer: the fallback is a fallback.
    let tmp = tempfile::tempdir().unwrap();
    stub(tmp.path(), "omp", "#!/bin/sh\necho hi\n");
    let found = probe_in(tmp.path().as_os_str());
    let omp = found.iter().find(|one| one.agent == Agent::Omp).unwrap();
    assert_eq!(omp.path.as_deref(), Some(tmp.path().join("omp").as_path()));
    // …and the strict variant does not consult them at all, so a test can
    // assert "nothing installed" on a machine that has agents.
    let exact = probe_exact_in(std::ffi::OsStr::new(""));
    assert!(exact.iter().all(|one| !one.available()), "{exact:?}");
}

#[test]
fn an_agent_that_refuses_its_first_run_is_not_usable() {
    // A file with an execute bit is not an agent. Discovery says "present";
    // the preflight is what says whether dispatching is worth a ticket.
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(
        tmp.path(),
        "omp",
        "#!/bin/sh\necho 'not logged in' >&2\nexit 7\n",
    );
    let readiness = preflight(&program, Agent::Omp);
    match &readiness {
        Readiness::Refused(reason) => assert!(
            reason.contains("not logged in"),
            "the refusal must carry the agent's own words: {reason}"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let one = Availability {
        agent: Agent::Omp,
        path: Some(program.clone()),
        readiness,
    };
    assert!(one.available(), "the file is still there");
    assert!(!one.usable(), "but it must not be dispatched to");
}

#[test]
fn a_path_only_probe_starts_nothing_and_is_still_usable() {
    // The shipped behaviour: discovery must not spend the person's model
    // quota. `Unknown` means "present, not proven", and dispatch accepts it
    // — a broken agent then fails one ticket instead of costing a request
    // per roster.
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("ran");
    stub(
        tmp.path(),
        "omp",
        &format!("#!/bin/sh\n: > '{}'\necho READY\n", marker.display()),
    );
    let found = probe_in(tmp.path().as_os_str());
    let omp = found.iter().find(|one| one.agent == Agent::Omp).unwrap();
    assert_eq!(omp.readiness, Readiness::Unknown);
    assert!(omp.usable(), "unknown readiness is not a refusal");
    assert!(!marker.exists(), "the probe must not start the agent");
}

#[test]
fn a_preflight_that_answers_marks_the_agent_usable() {
    let tmp = tempfile::tempdir().unwrap();
    // The stub ignores its arguments and answers; a real one takes a few
    // seconds, which is why `PREFLIGHT_BUDGET` is generous.
    let program = stub(tmp.path(), "claude", "#!/bin/sh\necho READY\n");
    assert_eq!(preflight(&program, Agent::Claude), Readiness::Verified);
    let one = Availability {
        agent: Agent::Claude,
        path: Some(program),
        readiness: Readiness::Verified,
    };
    assert!(one.usable());
}

#[test]
fn a_prompt_that_starts_with_a_dash_is_never_read_as_a_flag() {
    // A ticket prompt quoting a command ("-p is how you…") made omp answer
    // `unknown flag: -p …` and exit 2 — the agent never saw the task, and
    // the ticket reported a refusal that looked like a missing login.
    let dir = Path::new("/work/tk");
    let prompt = "--help me fix the parser";
    for agent in Agent::EXTERNAL {
        let argv = agent.argv(prompt, dir, Consent::Workspace);
        let at = argv
            .iter()
            .position(|arg| arg == prompt)
            .unwrap_or_else(|| panic!("{agent:?} must carry the prompt: {argv:?}"));
        assert!(
            argv[..at].iter().any(|arg| arg == "--") || argv.join(" ").contains("=--help"),
            "{agent:?} must stop option parsing before the prompt: {argv:?}"
        );
    }
    // `aish --exec` takes the prompt as a value, so it needs `=` instead.
    let exec = Agent::AishExec.argv(prompt, dir, Consent::Workspace);
    assert_eq!(exec[0], format!("--exec={prompt}"));
}

#[test]
fn agents_with_a_directory_flag_receive_the_ticket_directory() {
    let dir = Path::new("/work/tk-1");
    let consent = Consent::Workspace;
    assert!(Agent::Codex
        .argv("p", dir, consent)
        .contains(&"/work/tk-1".to_string()));
    assert!(Agent::Omp
        .argv("p", dir, consent)
        .contains(&"/work/tk-1".to_string()));
    // Agents without one rely on the child's cwd, set by `invoke_program`.
    assert!(!Agent::Claude
        .argv("p", dir, consent)
        .iter()
        .any(|a| a.contains("/work")));
}

#[test]
fn a_ticket_under_home_is_not_relocated_by_omp() {
    // omp moves out of `~` into a temp dir unless told otherwise; a ticket
    // directory lives under the data dir, so without the flag the work would
    // land somewhere else than the ticket.
    let home = home_dir();
    let under_home = home.join(".local/share/aish/work/tk-1");
    assert!(Agent::Omp
        .argv("p", &under_home, Consent::Workspace)
        .contains(&"--allow-home".to_string()));
    // Outside home the flag is pointless noise, so it is not passed.
    let outside = Path::new("/tmp/tk-1");
    assert!(!Agent::Omp
        .argv("p", outside, Consent::Workspace)
        .contains(&"--allow-home".to_string()));
}

#[test]
fn the_streaming_argv_differs_from_the_text_argv_only_by_its_output_flags() {
    let dir = Path::new("/work/tk-1");
    let consent = Consent::Workspace;
    for agent in [Agent::Omp, Agent::Codex, Agent::Claude] {
        let text = agent.argv("do it", dir, consent);
        let stream = agent
            .stream_argv("do it", dir, consent)
            .unwrap_or_else(|| panic!("{agent:?} has a stream mode here"));
        // The prompt is carried identically, and so is every policy flag:
        // the streaming form must not be a way to run with other authority.
        assert!(
            stream.iter().any(|arg| arg == "do it"),
            "{agent:?} must carry the prompt: {stream:?}"
        );
        assert!(
            text.iter()
                .filter(|arg| *arg != "-p" && **arg != "--")
                .all(|arg| { stream.iter().any(|candidate| candidate == arg) }),
            "{agent:?} dropped a text-mode argument: {text:?} -> {stream:?}"
        );
    }

    // omp: `--mode json`, before the `--` that ends option parsing.
    let omp = Agent::Omp
        .stream_argv("do it", dir, Consent::Workspace)
        .expect("omp streams");
    let mode = omp.iter().position(|arg| arg == "--mode").expect("--mode");
    assert_eq!(omp.get(mode + 1).map(String::as_str), Some("json"));
    let dash = omp.iter().position(|arg| arg == "--").expect("--");
    assert!(mode < dash, "{omp:?}");
    assert_eq!(omp.last().map(String::as_str), Some("do it"));

    // codex: `--json` right after the subcommand.
    let codex = Agent::Codex
        .stream_argv("do it", dir, Consent::Workspace)
        .expect("codex streams");
    assert_eq!(codex.first().map(String::as_str), Some("exec"));
    assert_eq!(codex.get(1).map(String::as_str), Some("--json"));
    assert!(codex.contains(&"-C".to_string()), "{codex:?}");
    assert!(codex.contains(&"workspace-write".to_string()), "{codex:?}");

    // `[INFERENCE]` claude: documented stream flags, text-mode policy tail.
    let claude = Agent::Claude
        .stream_argv("do it", dir, Consent::Workspace)
        .expect("claude streams");
    assert_eq!(claude.first().map(String::as_str), Some("-p"));
    assert!(claude.contains(&"stream-json".to_string()), "{claude:?}");
    assert!(claude.contains(&"--verbose".to_string()), "{claude:?}");
    assert!(
        claude.contains(&"--permission-mode".to_string())
            && claude.contains(&"acceptEdits".to_string()),
        "{claude:?}"
    );

    // The read-only policy reaches the stream argv too.
    let read_only = Agent::Omp
        .stream_argv("do it", dir, Consent::ReadOnly)
        .expect("omp streams");
    assert!(
        read_only.contains(&"always-ask".to_string()),
        "{read_only:?}"
    );

    // No JSON mode: the text form is what runs.
    for agent in [Agent::Aish, Agent::AishExec, Agent::Opencode, Agent::Pi] {
        assert!(agent
            .stream_argv("do it", dir, Consent::Workspace)
            .is_none());
    }
}

#[test]
fn a_prompt_that_starts_with_a_dash_stays_a_prompt_in_stream_mode() {
    let prompt = "--help me fix the parser";
    for agent in [Agent::Omp, Agent::Codex, Agent::Claude] {
        let argv = agent
            .stream_argv(prompt, Path::new("/work/tk"), Consent::Workspace)
            .unwrap_or_else(|| panic!("{agent:?} streams"));
        let at = argv
            .iter()
            .position(|arg| arg == prompt)
            .unwrap_or_else(|| panic!("{agent:?} must carry the prompt: {argv:?}"));
        assert!(
            argv[..at].iter().any(|arg| arg == "--"),
            "{agent:?} must stop option parsing before the prompt: {argv:?}"
        );
    }
}

#[test]
fn probe_reports_what_is_installed() {
    let tmp = tempfile::tempdir().unwrap();
    stub(tmp.path(), "codex", "#!/bin/sh\nexit 0\n");
    let found = probe_exact_in(tmp.path().as_os_str());

    let codex = found.iter().find(|one| one.agent == Agent::Codex).unwrap();
    assert!(codex.available(), "codex stub is on PATH");
    let claude = found.iter().find(|one| one.agent == Agent::Claude).unwrap();
    assert!(!claude.available(), "nothing else is on PATH");
    // Order is the escalation order, so a caller can take the first.
    assert_eq!(
        found.iter().map(|one| one.agent).collect::<Vec<_>>(),
        Agent::EXTERNAL.to_vec()
    );
}

#[test]
fn a_non_executable_file_is_not_an_agent() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("claude"), "not a program").unwrap();
    // A file without an execute bit is not runnable, so it must not be
    // offered as an agent.
    assert!(which_in("claude", tmp.path().as_os_str()).is_none());
}

#[test]
fn clean_simulates_redraws_instead_of_deleting_them() {
    // `\x1b[2K` erases the line, then `done` is written over it; the
    // operator only ever saw `done`.
    // `OK` with colour, then a progress line erased by `ESC[2K` and
    // rewritten as `done`: only `OK` and `done` were ever on screen.
    let raw = "\x1b[1;32mOK\x1b[0m\r\nprogress\r\x1b[2Kdone\n";
    assert_eq!(clean(raw), "OK\ndone");
}

#[test]
fn answer_skips_the_progress_banner() {
    // This is what `omp -p` really prints.
    assert_eq!(answer_of("Working...\nEXTAGENT\n"), "EXTAGENT");
    assert_eq!(answer_of("thinking...\nthe answer\n"), "the answer");
}

#[test]
fn answer_keeps_a_multi_line_result() {
    assert_eq!(
        answer_of("Working...\nline one\nline two\n"),
        "line one\nline two"
    );
}

#[test]
fn an_invoked_agent_answers_from_its_own_directory() {
    // End to end against a stub: argv shape, cwd, capture and cleanup.
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("ticket");
    std::fs::create_dir_all(&work).unwrap();
    let program = stub(
        tmp.path(),
        "claude",
        "#!/bin/sh\nprintf 'pwd: '; pwd\nprintf 'args: %s\\n' \"$*\"\n",
    );
    let answer = invoke_program(
        &program,
        Agent::Claude,
        "do the thing",
        &work,
        Duration::from_secs(10),
        Consent::Workspace,
    );

    let answer = answer.expect("stub answers");
    assert!(
        answer.contains(&format!("pwd: {}", work.display())),
        "{answer}"
    );
    assert!(answer.contains("do the thing"), "{answer}");
    assert!(
        !work.join(".aish-claude.log").exists(),
        "the log must not be left behind"
    );
}

#[test]
fn a_diagnostic_quotes_the_error_not_the_prompt_echo() {
    // What `codex exec` really printed on a logged-out machine.
    let raw = "stub-session -------- user refactor the whole module and migrate every call site \
warning: Model metadata for `example-model` not found. Defaulting to fallback metadata
Error: not logged in. Run `codex login` first.";
    let prompt = "refactor the whole module and migrate every call site";
    let said = diagnostic(&clean(raw), prompt);
    assert!(said.contains("not logged in"), "{said:?}");
    assert!(!said.contains("refactor the whole module"), "{said:?}");
    assert!(!said.contains("Model metadata"), "{said:?}");
}

#[test]
fn a_diagnostic_with_nothing_to_say_is_empty() {
    // An exit with no explanation must not invent one.
    assert_eq!(diagnostic("", "do it"), "");
    assert_eq!(
        diagnostic(
            "warning: something
",
            "do it"
        ),
        ""
    );
}

#[test]
fn a_refusing_agent_reports_its_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(
        tmp.path(),
        "codex",
        "#!/bin/sh\necho 'access denied: not logged in' >&2\nexit 3\n",
    );
    match invoke_program(
        &program,
        Agent::Codex,
        "x",
        tmp.path(),
        Duration::from_secs(10),
        Consent::ReadOnly,
    ) {
        Err(Failure::Exited { code, stderr }) => {
            assert_eq!(code, Some(3));
            assert!(stderr.contains("not logged in"), "{stderr}");
        }
        other => panic!("expected Exited, got {other:?}"),
    }
}

#[test]
fn a_failure_reason_reads_as_a_sentence_not_a_debug_dump() {
    // Observed on the shipped binary through a real daemon: a logged-out
    // CLI's refusal reached the board as `codex exited Some(7): access
    // denied: not logged in` — the number a person needs was wrapped in a
    // Rust `Option` rendering. A signal death is the other half: there is
    // no code, and `None` is not a fact either.
    let refused = Failure::Exited {
        code: Some(7),
        stderr: "access denied: not logged in".to_string(),
    };
    assert_eq!(
        refused.to_string(),
        "exited with code 7: access denied: not logged in"
    );
    assert!(!refused.to_string().contains("Some("), "{refused}");

    let signalled = Failure::Exited {
        code: None,
        stderr: String::new(),
    };
    assert_eq!(signalled.to_string(), "was killed by a signal");
    assert!(!signalled.to_string().contains("None"), "{signalled}");
}

#[test]
fn an_oversized_stdout_line_is_capped_and_the_next_line_still_parses() {
    // The reader's contract: a line longer than the cap is truncated and
    // the rest is skipped up to the next newline, so the following event is
    // not glued onto the tail of the long one.
    let mut raw: Vec<u8> = vec![b'x'; MAX_LINE_BYTES + 500];
    raw.push(b'\n');
    raw.extend_from_slice(b"next\n");
    let mut reader = std::io::BufReader::new(&raw[..]);
    let mut buf: Vec<u8> = Vec::new();
    assert_eq!(
        read_capped_line(&mut reader, &mut buf).unwrap(),
        MAX_LINE_BYTES
    );
    assert_eq!(buf.len(), MAX_LINE_BYTES);
    assert_eq!(read_capped_line(&mut reader, &mut buf).unwrap(), 4);
    assert_eq!(buf, b"next");
    // End of input is a zero-byte read, not an error.
    assert_eq!(read_capped_line(&mut reader, &mut buf).unwrap(), 0);
}

#[test]
fn a_raw_line_is_truncated_for_display() {
    let long = "y".repeat(MAX_RAW_LINE_CHARS + 10);
    let short = truncate_chars(&long, MAX_RAW_LINE_CHARS);
    assert_eq!(short.chars().count(), MAX_RAW_LINE_CHARS + 1);
    assert!(short.ends_with('…'));
    // Text under the cap is untouched, CJK characters included.
    let cjk = "中文提示";
    assert_eq!(truncate_chars(cjk, MAX_RAW_LINE_CHARS), cjk);
}

#[test]
fn a_hanging_agent_is_killed_at_the_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(tmp.path(), "pi", "#!/bin/sh\nsleep 30\n");
    let started = Instant::now();
    let outcome = invoke_program(
        &program,
        Agent::Pi,
        "x",
        tmp.path(),
        Duration::from_millis(300),
        Consent::ReadOnly,
    );

    assert!(matches!(outcome, Err(Failure::Timeout(_))), "{outcome:?}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "killed promptly"
    );
}

#[test]
fn a_stopped_agent_is_killed_with_its_whole_process_group() {
    // An external agent has no channel back, so a stop can only reach it by
    // killing it. The grandchild is the assertion: killing the pid alone
    // leaves whatever the launcher started running, and that is the process
    // a person sees still burning time after the board says "idle".
    let tmp = tempfile::tempdir().unwrap();
    let proof = tmp.path().join("sleeping.pid");
    let program = stub(
        tmp.path(),
        "omp",
        &format!(
            "#!/bin/sh\n\
                 sleep 120 &\n\
                 echo $! > '{}'\n\
                 wait\n",
            proof.display()
        ),
    );
    let cancel = crate::runtime::CancelToken::new();
    let stopper = cancel.clone();
    let watchdog = std::thread::spawn(move || {
        // Give the child time to start its own child, then stop the turn.
        std::thread::sleep(Duration::from_millis(700));
        stopper.cancel();
    });
    let started = Instant::now();
    let outcome = invoke_cancellable(
        &program,
        Agent::Omp,
        "x",
        tmp.path(),
        Duration::from_secs(120),
        Consent::Workspace,
        Some(&cancel),
    );
    watchdog.join().unwrap();

    assert_eq!(outcome, Err(Failure::Cancelled), "{outcome:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "a stop must not wait out the budget: {:?}",
        started.elapsed()
    );

    // The grandchild must be gone too. A zombie still answers `kill(pid,0)`,
    // so the state is read from `/proc` and the check waits for the signal
    // to land and for the reaper to run.
    let grandchild: u32 = std::fs::read_to_string(&proof)
        .expect("the launcher wrote its child's pid")
        .trim()
        .parse()
        .expect("pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut alive = true;
    while Instant::now() < deadline {
        alive = std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(") ")
                    .map(|(_, rest)| !rest.starts_with('Z'))
            })
            .unwrap_or(false);
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !alive,
        "the agent's group must be killed, not only its pid ({grandchild} still ran)"
    );
}

#[test]
fn a_missing_binary_is_an_error_not_a_panic() {
    // An empty search path: whatever is installed on this machine, a probe
    // here finds nothing, and that must be a clean error.
    let found = probe_exact_in(std::ffi::OsStr::new(""));
    assert!(found.iter().all(|one| !one.available()), "{found:?}");
}

#[test]
fn an_agent_that_says_nothing_is_not_an_answer() {
    let tmp = tempfile::tempdir().unwrap();
    // A dedicated stub name: sibling tests spawn agents in their own
    // tempdirs, but `invoke_program_with` writes its log into `dir`, and
    // two concurrent tests that shared a dir would race the file. A unique
    // program name keeps this test's dir self-contained.
    let program = stub(tmp.path(), "opencode-quiet", "#!/bin/sh\nexit 0\n");
    let outcome = invoke_program(
        &program,
        Agent::Opencode,
        "x",
        tmp.path(),
        Duration::from_secs(10),
        Consent::Workspace,
    );
    assert_eq!(outcome, Err(Failure::Empty));
}

#[test]
fn the_first_directory_on_path_wins_when_two_agents_shadow_each_other() {
    // A person with two `omp` installs — a stale shim earlier on `PATH` and
    // the working one later — must get the first, because `PATH` is an
    // explicit ordering. Resolving to the last would run a binary the
    // person had deliberately overridden.
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let shadowed = stub(first.path(), "omp", "#!/bin/sh\necho first\n");
    let later = stub(second.path(), "omp", "#!/bin/sh\necho second\n");
    let path = std::env::join_paths([first.path(), second.path()]).unwrap();
    let found = probe_exact_in(path.as_os_str());

    let omp = found.iter().find(|one| one.agent == Agent::Omp).unwrap();
    assert_eq!(
        omp.path.as_deref(),
        Some(shadowed.as_path()),
        "the earlier directory must shadow the later one"
    );
    assert_ne!(omp.path.as_deref(), Some(later.as_path()));
    // …and only one entry exists per agent: a shadowed copy is not a second
    // rung, so the ladder cannot try the same tool twice.
    assert_eq!(
        found.iter().filter(|one| one.agent == Agent::Omp).count(),
        1
    );
    // A non-executable file in the earlier directory is not a shadow: the
    // search skips it and keeps looking rather than reporting "installed".
    let shadow = tempfile::tempdir().unwrap();
    std::fs::write(shadow.path().join("codex"), "not a program").unwrap();
    let path = std::env::join_paths([shadow.path(), second.path()]).unwrap();
    let with_codex = stub(second.path(), "codex", "#!/bin/sh\necho second\n");
    let found = probe_exact_in(path.as_os_str());
    let codex = found.iter().find(|one| one.agent == Agent::Codex).unwrap();
    assert_eq!(codex.path.as_deref(), Some(with_codex.as_path()));
}

#[test]
fn an_agent_that_cannot_run_headless_is_visible_but_never_dispatched() {
    // The roster answers "what exists"; dispatch answers "what may run".
    // `opencode` and `pi` are real programs with no non-interactive
    // permission flag, so they are found, listed, and refused — showing
    // them as runnable would send a ticket to a tool that cannot obey the
    // policy.
    let tmp = tempfile::tempdir().unwrap();
    stub(tmp.path(), "opencode", "#!/bin/sh\necho hi\n");
    stub(tmp.path(), "pi", "#!/bin/sh\necho hi\n");
    let found = probe_exact_in(tmp.path().as_os_str());
    for agent in [Agent::Opencode, Agent::Pi] {
        let one = found.iter().find(|entry| entry.agent == agent).unwrap();
        assert!(one.available(), "{agent:?} is installed");
        assert!(
            one.usable(),
            "{agent:?} was found and did not refuse a probe"
        );
        for consent in [Consent::ReadOnly, Consent::Workspace] {
            assert!(
                !agent.support(consent),
                "{agent:?} cannot honour {consent:?} in the one-shot form"
            );
            // opencode is usable as a session (`opencode acp` asks over the
            // protocol); pi has neither form.
            let session_capable = agent.acp_argv(consent).is_some();
            assert_eq!(
                agent.unsupported_reason(consent).is_none(),
                session_capable,
                "{agent:?}: a session mode is the only thing that makes it usable"
            );
        }
    }
    // The rest of the roster is not implied: a stub for one agent does not
    // make the others appear.
    for agent in [Agent::Claude, Agent::Codex] {
        let one = found.iter().find(|entry| entry.agent == agent).unwrap();
        assert!(!one.available(), "{agent:?} is not installed here");
        assert!(!one.usable());
    }
}
