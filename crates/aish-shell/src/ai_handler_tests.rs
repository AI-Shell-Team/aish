use super::*;
use aish_skills::SkillManager;
use chrono::TimeZone;

// Execution counter shared by CountingProbeTool (see the #572 e2e test).
static EXECUTIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[tokio::test]
async fn handle_question_persists_usage_when_provider_returns_empty_response() {
    use std::io::{Read, Write};

    let dir = tempfile::tempdir().unwrap();
    let usage_path = dir.path().join("token_stats.json");
    let response_body = concat!(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":5}}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("provider request");
        let mut request = [0u8; 8192];
        let _ = stream.read(&mut request);
        let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
        stream
            .write_all(response.as_bytes())
            .expect("send empty provider response");
    });
    let mut handler = test_handler();
    handler.llm_session = LlmSession::new(&format!("http://{addr}/v1"), "key", "model", None, None);
    handler.token_store = crate::token_store::TokenUsageStore::open(usage_path.clone());

    let result = handler.handle_question("return a short answer").await;
    server.join().expect("mock provider server");

    assert!(matches!(result, Err(aish_core::AishError::EmptyResponse)));
    let stats = handler.token_stats();
    assert_eq!(stats.total_input, 17);
    assert_eq!(stats.total_output, 5);
    assert_eq!(stats.request_count, 1);

    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(usage_path).unwrap()).unwrap();
    let daily = persisted.as_object().unwrap().values().next().unwrap();
    assert_eq!(daily["input"], 17);
    assert_eq!(daily["output"], 5);
    assert_eq!(daily["requests"], 1);
}

/// Regression: the HashSet refactor dropped the empty-refs early
/// return, so questions without any `@skill` reference got a stray
/// blank-line prefix prepended when at least one skill was installed.
#[test]
fn inject_skills_sees_reloads_of_the_shared_manager() {
    let mut handler = test_handler();
    let shared = Arc::clone(&handler.skill_manager);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("SKILL.md");
    std::fs::write(&path, "---\nname: demo\ndescription: before\n---\nbody\n").unwrap();
    shared.lock().unwrap().reload_skill(&path).unwrap();
    handler.inject_skills();
    let first = handler
        .context_manager
        .knowledge_cache()
        .get("skills")
        .cloned()
        .expect("skills injected");
    assert!(first.contains("before"));

    std::fs::write(&path, "---\nname: demo\ndescription: after\n---\nbody\n").unwrap();
    shared.lock().unwrap().reload_skill(&path).unwrap();
    handler.inject_skills();
    let second = handler
        .context_manager
        .knowledge_cache()
        .get("skills")
        .cloned()
        .expect("skills injected");
    assert!(second.contains("after"));
    assert!(!second.contains("before"));
}

#[test]
fn inject_skill_prefix_without_references_keeps_text_verbatim() {
    let handler = test_handler();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("SKILL.md");
    std::fs::write(
        &path,
        "---\nname: grep\ndescription: Grep skill\n---\nDo grep things\n",
    )
    .unwrap();
    handler
        .skill_manager
        .lock()
        .unwrap()
        .reload_skill(&path)
        .unwrap();

    let question = "plain question with no @reference";
    assert_eq!(handler.inject_skill_prefix(question), question);
}

#[test]
fn inject_skill_prefix_with_reference_adds_prefix_once() {
    let handler = test_handler();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("SKILL.md");
    std::fs::write(
        &path,
        "---\nname: grep\ndescription: Grep skill\n---\nDo grep things\n",
    )
    .unwrap();
    handler
        .skill_manager
        .lock()
        .unwrap()
        .reload_skill(&path)
        .unwrap();

    let out = handler.inject_skill_prefix("@grep find the config");
    assert_eq!(out, "use grep skill to do this.\n\n@grep find the config");
}

#[test]
fn inject_skill_prefix_supports_hyphenated_names_case_insensitively() {
    let handler = test_handler();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("SKILL.md");
    std::fs::write(
        &path,
        "---\nname: My-Skill\ndescription: Hyphen skill\n---\nDo things\n",
    )
    .unwrap();
    handler
        .skill_manager
        .lock()
        .unwrap()
        .reload_skill(&path)
        .unwrap();

    let out = handler.inject_skill_prefix("@my-skill do the thing");
    assert_eq!(
        out,
        "use My-Skill skill to do this.\n\n@my-skill do the thing"
    );
}

#[test]
fn temporal_context_at_formats_fixed_clock() {
    // Fixed offset directly (NOT the runner's local zone) so the
    // assertion is TZ-independent — CI runs in UTC and would otherwise
    // shift the local fields.
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let now = tz.with_ymd_and_hms(2026, 8, 31, 16, 20, 0).unwrap();
    let ctx = temporal_context_at(now);
    assert_eq!(ctx.local_date, "2026-08-31");
    assert_eq!(ctx.local_time, "16:20");
    assert_eq!(ctx.utc_offset, "UTC+08:00");
    assert_eq!(ctx.utc_time, "2026-08-31T08:20Z");
}

#[test]
fn temporal_context_truncates_to_minute() {
    // Two instants in the same minute must produce identical context so
    // the env block dedupe stays byte-stable within a minute. Fixed
    // offset again: TZ-independent assertions.
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let a = tz.with_ymd_and_hms(2026, 8, 31, 16, 20, 0).unwrap();
    let b = tz.with_ymd_and_hms(2026, 8, 31, 16, 20, 59).unwrap();
    assert_eq!(temporal_context_at(a), temporal_context_at(b));
}

#[test]
fn system_message_parts_includes_temporal_context() {
    let mut handler = test_handler();
    let (_core, env) = handler.system_message_parts();
    assert!(env.contains("Current local date: "));
    assert!(env.contains("Time zone: "));
    assert!(env.contains("Current UTC time: "));
}

#[test]
fn test_parse_json_code_block() {
    let response = r#"```json
{"type": "corrected_command", "command": "ls -la", "description": "Added -la flag"}
```"#;
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, Some("ls -la".to_string()));
    assert_eq!(result.description, Some("Added -la flag".to_string()));
}

#[test]
fn test_parse_multiline_json_code_block() {
    let response = r#"```json
{
  "type": "corrected_command",
  "command": "ls -la",
  "description": "Added -la flag for detailed listing"
}
```"#;
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, Some("ls -la".to_string()));
    assert_eq!(
        result.description,
        Some("Added -la flag for detailed listing".to_string())
    );
}

#[test]
fn test_parse_json_with_braces_in_value() {
    let response = r#"```json
{
  "type": "corrected_command",
  "command": "echo ${HOME}",
  "description": "Variable expansion fix"
}
```"#;
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, Some("echo ${HOME}".to_string()));
    assert_eq!(
        result.description,
        Some("Variable expansion fix".to_string())
    );
}

#[test]
fn test_parse_json_bare() {
    let response = r#"{"type": "corrected_command", "command": "ls -la", "description": "fix"}"#;
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, Some("ls -la".to_string()));
}

#[test]
fn test_parse_json_empty_command() {
    let response = r#"```json
{"type": "corrected_command", "command": "", "description": "No fix available"}
```"#;
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, None);
    assert_eq!(result.description, Some("No fix available".to_string()));
}

#[test]
fn test_parse_fallback_bash_block() {
    let response = "Here is the fix:\n```bash\nls -la\n```\nTry that.";
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, Some("ls -la".to_string()));
    assert_eq!(result.description, None);
}

#[test]
fn test_parse_fallback_zsh_block() {
    let response = "```zsh\necho hello\n```";
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, Some("echo hello".to_string()));
}

#[test]
fn test_parse_none() {
    let response = "I don't see a command to fix here.";
    let result = parse_error_correction_response(response);
    assert_eq!(result.command, None);
    assert_eq!(result.description, None);
}

#[test]
fn test_categorize_preference() {
    assert!(matches!(
        categorize_fact("user prefers dark theme"),
        MemoryCategory::Preference
    ));
    assert!(matches!(
        categorize_fact("I always use vim"),
        MemoryCategory::Preference
    ));
}

#[test]
fn test_categorize_environment() {
    assert!(matches!(
        categorize_fact("database port is 5432"),
        MemoryCategory::Environment
    ));
    assert!(matches!(
        categorize_fact("API endpoint at /v1/chat"),
        MemoryCategory::Environment
    ));
}

#[test]
fn test_categorize_environment_beats_preference_cues() {
    // Generic durability words must not override environment indicators:
    // otherwise this volatile fact would get a permanent Preference TTL
    // instead of the 7-day Environment default.
    assert!(matches!(
        categorize_fact("the server is always 10.0.0.1"),
        MemoryCategory::Environment
    ));
    assert!(matches!(
        categorize_fact("I never store passwords in plain text files under config"),
        MemoryCategory::Environment
    ));
    // Pure preference phrasing without environment cues stays Preference.
    assert!(matches!(
        categorize_fact("I always use vim"),
        MemoryCategory::Preference
    ));
}

#[test]
fn test_categorize_solution() {
    assert!(matches!(
        categorize_fact("fixed the connection error by restarting"),
        MemoryCategory::Solution
    ));
}

#[test]
fn test_categorize_pattern() {
    assert!(matches!(
        categorize_fact("follow the convention of using snake_case"),
        MemoryCategory::Pattern
    ));
}

#[test]
fn test_categorize_other() {
    assert!(matches!(
        categorize_fact("the weather is nice today"),
        MemoryCategory::Other
    ));
}

#[test]
fn test_extract_keywords_basic() {
    let keywords = extract_keywords("How do I configure the database connection?");
    assert!(!keywords.is_empty());
    assert!(keywords.contains(&"configure".to_string()));
    assert!(keywords.contains(&"database".to_string()));
    assert!(keywords.contains(&"connection".to_string()));
    assert!(!keywords.contains(&"how".to_string()));
    assert!(!keywords.contains(&"do".to_string()));
}

#[test]
fn test_extract_keywords_short() {
    let keywords = extract_keywords("ls");
    // Single char words (len < 2) are filtered out
    assert!(keywords.is_empty() || keywords.contains(&"ls".to_string()));
}

#[test]
fn test_extract_keywords_dedup() {
    let keywords = extract_keywords("test test test");
    // Should deduplicate
    let count = keywords.iter().filter(|k| *k == "test").count();
    assert!(count <= 1);
}

#[test]
fn test_extract_retainable_facts_preference() {
    let facts = extract_retainable_facts("I prefer dark mode for all editors");
    assert!(!facts.is_empty());
    assert!(facts[0].contains("dark mode"));
}

#[test]
fn test_extract_retainable_facts_remember() {
    let facts = extract_retainable_facts("Please remember that the API key expires in June");
    assert!(!facts.is_empty());
    assert!(facts[0].contains("API key"));
}

#[test]
fn test_extract_retainable_facts_none() {
    let facts = extract_retainable_facts("What is the weather today?");
    assert!(facts.is_empty());
}

#[test]
fn test_extract_retainable_facts_environment() {
    let facts = extract_retainable_facts("the database port is 5432");
    assert!(!facts.is_empty());
}

#[test]
fn test_parse_diagnose_report_json() {
    let response = r#"```json
{
  "type": "diagnose_report",
  "root_cause": "command not found",
  "evidence": ["which foo returned empty"],
  "suggested_fix": "sudo apt install foo",
  "verify_commands": ["which foo"],
  "confidence": "high"
}
```"#;
    let parsed = parse_diagnose_report_response(response);
    assert_eq!(parsed.outcome, DiagnoseParseOutcome::Structured);
    assert_eq!(parsed.report.root_cause, "command not found");
    assert_eq!(parsed.report.evidence.len(), 1);
    assert_eq!(
        parsed.report.suggested_fix.as_deref(),
        Some("sudo apt install foo")
    );
    assert_eq!(parsed.report.confidence, DiagnoseConfidence::High);
}

#[test]
fn test_parse_diagnose_report_empty_evidence_accepted() {
    let response = r#"{"type":"diagnose_report","root_cause":"x","evidence":[]}"#;
    let parsed = parse_diagnose_report_response(response);
    assert_eq!(parsed.outcome, DiagnoseParseOutcome::Structured);
    assert_eq!(parsed.report.root_cause, "x");
    assert!(parsed.report.evidence.is_empty());
}

#[test]
fn test_parse_diagnose_report_without_type_field() {
    let response = r#"{"root_cause":"service inactive","evidence":["systemctl status"]}"#;
    let parsed = parse_diagnose_report_response(response);
    assert_eq!(parsed.outcome, DiagnoseParseOutcome::Structured);
    assert_eq!(parsed.report.root_cause, "service inactive");
}

#[test]
fn test_parse_diagnose_report_from_answer_wrapper() {
    let response =
        r#"{"answer":"{\"root_cause\":\"missing binary\",\"evidence\":[\"which missing\"]}"}"#;
    let parsed = parse_diagnose_report_response(response);
    assert_eq!(parsed.outcome, DiagnoseParseOutcome::Structured);
    assert_eq!(parsed.report.root_cause, "missing binary");
}

#[test]
fn test_parse_diagnose_report_malformed_json_is_format_error() {
    let response = r#"{"type":"diagnose_report","root_cause":"","evidence":["x"]}"#;
    let parsed = parse_diagnose_report_response(response);
    assert_eq!(parsed.outcome, DiagnoseParseOutcome::FormatError);
}

#[test]
fn test_parse_diagnose_report_prose_fallback() {
    let response = "The command failed because foo is not installed.";
    let parsed = parse_diagnose_report_response(response);
    assert_eq!(parsed.outcome, DiagnoseParseOutcome::ProseFallback);
    assert_eq!(parsed.report.root_cause, response);
}

#[test]
fn test_is_auto_executable_suggested_fix_accepts_single_command() {
    assert!(is_auto_executable_suggested_fix("sudo apt install foo"));
    assert!(is_auto_executable_suggested_fix(
        "sed -i \"s/#alias ll=/alias ll=/\" ~/.bashrc && source ~/.bashrc"
    ));
    assert!(is_auto_executable_suggested_fix("alias ll='ls -l'"));
}

#[test]
fn test_is_auto_executable_suggested_fix_rejects_menus_and_prose() {
    assert!(!is_auto_executable_suggested_fix(""));
    assert!(!is_auto_executable_suggested_fix("line1\nline2"));
    assert!(!is_auto_executable_suggested_fix(
        "执行以下命令之一：1. 临时启用 alias ll='ls -l' 2. 永久取消注释 ~/.bashrc"
    ));
    assert!(!is_auto_executable_suggested_fix(
        "1. 临时: alias ll='ls -l'；2. 永久: edit bashrc"
    ));
    assert!(!is_auto_executable_suggested_fix(
        "Choose one of: apt install foo or yum install foo"
    ));
    assert!(!is_auto_executable_suggested_fix(
        "Temporary: alias ll='ls -l'; permanent: uncomment in bashrc"
    ));
}

#[test]
fn test_should_offer_confirm_execute_skips_when_has_alternatives() {
    let fix = "sed -i \"s/#alias ll='ls -l'/alias ll='ls -l'/\" ~/.bashrc && source ~/.bashrc";
    assert!(is_auto_executable_suggested_fix(fix));
    assert!(!should_offer_confirm_execute(Some(fix), true));
    assert!(should_offer_confirm_execute(
        Some("sudo apt install foo"),
        false
    ));
    assert!(!should_offer_confirm_execute(None, false));
}

#[test]
fn test_parse_diagnose_report_has_alternatives() {
    let response = r#"{"root_cause":"x","evidence":["y"],"has_alternatives":true}"#;
    let parsed = parse_diagnose_report_response(response);
    assert!(parsed.report.has_alternatives);
}

#[test]
fn test_readonly_mode_reminder_switches_with_policy() {
    use aish_llm::WritePolicy;

    let mut handler = test_handler();
    handler.set_write_policy(WritePolicy::ReadOnly);
    handler.sync_write_mode_notice();
    let messages = handler.context_manager.messages_snapshot();
    assert!(
        messages
            .iter()
            .any(|m| { m.role == "system" && m.content == aish_llm::READ_ONLY_MODE_REMINDER }),
        "entering read-only mode must append the prompt reminder"
    );

    handler.set_write_policy(WritePolicy::Allow);
    handler.sync_write_mode_notice();
    let messages = handler.context_manager.messages_snapshot();
    let last_mode = messages
        .iter()
        .rev()
        .find(|m| m.role == "system" && m.content.contains("**Mode Update:**"))
        .expect("mode reminder present");
    assert_eq!(last_mode.content, aish_llm::WRITABLE_MODE_REMINDER);
    assert!(
        last_mode.content.contains("INACTIVE"),
        "leaving read-only mode must supersede the stale ACTIVE block"
    );

    handler.sync_write_mode_notice();
    let mode_count = handler
        .context_manager
        .messages_snapshot()
        .iter()
        .filter(|m| m.role == "system" && m.content.contains("**Mode Update:**"))
        .count();
    assert_eq!(mode_count, 2, "identical mode notices must dedupe");
}

#[test]
fn test_verify_outcome_infers_failure_from_output() {
    let out = "Failed to restart foo.service: Unit foo.service not found.\n";
    assert_eq!(verify_outcome_from_execution(0, out), VerifyOutcome::Failed);
    assert_eq!(effective_verify_exit_code(0, out), 1);
    assert_eq!(
        verify_outcome_from_execution(0, "active (running)\n"),
        VerifyOutcome::Passed
    );
}

#[test]
fn test_summarize_verification_conclusion() {
    use VerifyOutcome::*;
    let fixed = summarize_verification_conclusion(&[VerifyStepResult {
        command: "true".into(),
        output: String::new(),
        exit_code: 0,
        outcome: Passed,
        block_reason: None,
    }]);
    assert_eq!(fixed, FailureDiagnoseConclusion::Fixed);

    let partial = summarize_verification_conclusion(&[VerifyStepResult {
        command: "false".into(),
        output: String::new(),
        exit_code: 1,
        outcome: Failed,
        block_reason: None,
    }]);
    assert_eq!(partial, FailureDiagnoseConclusion::PartialFailure);

    let unknown = summarize_verification_conclusion(&[VerifyStepResult {
        command: "rm x".into(),
        output: String::new(),
        exit_code: -1,
        outcome: Blocked,
        block_reason: Some("blocked".into()),
    }]);
    assert_eq!(unknown, FailureDiagnoseConclusion::CannotDetermine);
}

fn test_handler() -> AiHandler {
    AiHandler::new(
        LlmSession::new("http://localhost", "key", "model", None, None),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(SkillManager::new())),
        MemoryConfig::default(),
        50,
        50,
        None,
        ContextBudgetPolicy::default(),
        false,
    )
}

// ---- project instruction injection --------------------------------

/// Serialize tests that mutate process-global state (`set_current_dir`,
/// `AISH_CONFIG_DIR`): cargo runs tests in parallel threads and the
/// reconciler compares the *process* cwd, so concurrent tests would
/// observe each other's directories.
///
/// The same crate-wide lock as `app.rs`'s EnvGuard tests: these suites
/// repoint one shared variable, so two locks would still let a PI test
/// and an app test race (`session_override_never_leaks…` read a config
/// path this module had just redirected).
static PROJECT_INSTRUCTIONS_LOCK: LazyLock<&'static Mutex<()>> =
    LazyLock::new(|| crate::env_test_lock());

/// The wire view of the PI block: the rendered block that the send path
/// appends as a context message when it changed.
fn pi_block(handler: &AiHandler) -> String {
    handler.project_instructions.rendered()
}

/// Simulate the send-path PI append (dedupe against the last PI message
/// in the context), mirroring the inline logic in `process_question`.
fn send_append_pi(handler: &mut AiHandler) {
    let block = pi_block(handler);
    let block = if block.is_empty() {
        let had_instructions = handler.context_manager.messages_snapshot().iter().any(|m| {
            m.role == "system"
                && (m.content.contains("<repo-rules>") || m.content.contains("<dir-context>"))
        });
        if had_instructions {
            aish_prompts::NO_INSTRUCTIONS_NOTICE.to_string()
        } else {
            return;
        }
    } else {
        block
    };
    handler
        .context_manager
        .append_dedupe_system("<project-instructions>", &block);
}

/// Count PI block messages currently in the context.
fn pi_msg_count(handler: &AiHandler) -> usize {
    handler
        .context_manager
        .messages_snapshot()
        .iter()
        .filter(|m| m.content.contains("<project-instructions>"))
        .count()
}

#[test]
fn project_instructions_reconcile_discover_and_stay_stable() {
    let _guard = PROJECT_INSTRUCTIONS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "always run cargo test").unwrap();
    let sub = repo.join("src");
    std::fs::create_dir_all(&sub).unwrap();

    // Isolate the user-level AGENTS.md lookup via AISH_CONFIG_DIR.
    let cfg = tempfile::tempdir().expect("cfg");
    std::env::set_var("AISH_CONFIG_DIR", cfg.path());

    let mut handler = test_handler();
    handler.project_instructions.discovery_cwd = String::new();

    // First turn at `sub`: discovery runs and the send path appends the
    // block as a context message. The system message stays STATIC —
    // the block never enters it (prefix-cache contract).
    std::env::set_current_dir(&sub).unwrap();
    handler.inject_project_instructions();
    let static_core = handler.system_message_parts().0;
    send_append_pi(&mut handler);
    let msgs = handler.context_manager.messages_snapshot();
    assert!(msgs
        .iter()
        .any(|m| m.content.contains("<project-instructions>")
            && m.content.contains("always run cargo test")));
    assert!(
        !static_core.contains("<project-instructions>"),
        "the block must never enter the system message"
    );
    assert_eq!(
        handler.project_instructions.discovery_cwd,
        sub.to_string_lossy()
    );
    assert_eq!(pi_msg_count(&handler), 1);

    // Same cwd, unchanged files: reconciliation is a no-op and the
    // send-path dedupe does not append a second copy.
    handler.inject_project_instructions();
    send_append_pi(&mut handler);
    assert_eq!(
        pi_msg_count(&handler),
        1,
        "unchanged block must not append a duplicate message"
    );

    // Same cwd but the file changed on disk: the probe signature flips,
    // re-discovery runs, and the send path APPENDS the new block — the
    // old messages stay untouched (prefix cache preserved).
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(repo.join("AGENTS.md"), "updated rule: use make check").unwrap();
    handler.inject_project_instructions();
    send_append_pi(&mut handler);
    let msgs = handler.context_manager.messages_snapshot();
    assert!(msgs.iter().any(|m| m.content.contains("updated rule")));
    assert!(
        msgs.iter()
            .any(|m| m.content.contains("always run cargo test")),
        "the old block message stays in history (append-only)"
    );
    assert_eq!(pi_msg_count(&handler), 2);

    // cd into a sibling without its own AGENTS.md: boundary is still
    // the repo root, so the same file applies — the block is
    // byte-identical and the send-path dedupe appends nothing new.
    let docs = repo.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::env::set_current_dir(&docs).unwrap();
    handler.inject_project_instructions();
    send_append_pi(&mut handler);
    assert_eq!(
        handler.project_instructions.discovery_cwd,
        docs.to_string_lossy()
    );
    assert_eq!(
        pi_msg_count(&handler),
        2,
        "identical block across sibling dirs must not append a copy"
    );
    // System message stays byte-identical across the whole test.
    assert_eq!(handler.system_message_parts().0, static_core);

    std::env::remove_var("AISH_CONFIG_DIR");
    std::env::set_current_dir(tmp.path()).unwrap();
}

#[test]
fn project_instructions_created_after_entering_dir_is_discovered() {
    let _guard = PROJECT_INSTRUCTIONS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let deep = repo.join("a/b");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&deep).unwrap();
    let cfg = tempfile::tempdir().expect("cfg");
    std::env::set_var("AISH_CONFIG_DIR", cfg.path());

    let mut handler = test_handler();
    handler.project_instructions.discovery_cwd = String::new();

    // Enter the deep dir FIRST (no AGENTS.md anywhere).
    std::env::set_current_dir(&deep).unwrap();
    handler.inject_project_instructions();
    assert!(handler.project_instructions.files.is_empty());
    assert!(!pi_block(&handler).contains("<project-instructions>"));

    // Create AGENTS.md at the repo root NOW, same cwd.
    std::fs::write(repo.join("AGENTS.md"), "late rule: use make build").unwrap();
    handler.inject_project_instructions();
    let block = pi_block(&handler);
    assert!(
        block.contains("late rule: use make build"),
        "same-cwd creation must be discovered without a cwd round-trip"
    );

    // Deleting it under the same cwd drops the block again.
    std::fs::remove_file(repo.join("AGENTS.md")).unwrap();
    handler.inject_project_instructions();
    assert!(
        !pi_block(&handler).contains("<project-instructions>"),
        "same-cwd deletion must clear the block"
    );

    std::env::remove_var("AISH_CONFIG_DIR");
    std::env::set_current_dir(tmp.path()).unwrap();
}

#[test]
fn project_instructions_leaving_project_clears_block() {
    let _guard = PROJECT_INSTRUCTIONS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "project rules").unwrap();
    let outside = tmp.path().join("plain");
    std::fs::create_dir_all(&outside).unwrap();

    let cfg = tempfile::tempdir().expect("cfg");
    std::env::set_var("AISH_CONFIG_DIR", cfg.path());

    let mut handler = test_handler();
    handler.project_instructions.discovery_cwd = String::new();

    std::env::set_current_dir(&repo).unwrap();
    handler.inject_project_instructions();
    assert!(pi_block(&handler).contains("project rules"));
    send_append_pi(&mut handler);
    assert_eq!(pi_msg_count(&handler), 1);

    // cd outside the repo: state resets and the send path appends the
    // explicit no-instructions notice so stale rules from the old
    // project do not stay the newest block in history.
    std::env::set_current_dir(&outside).unwrap();
    handler.inject_project_instructions();
    assert!(handler.project_instructions.files.is_empty());
    assert!(
        !pi_block(&handler).contains("<project-instructions>"),
        "leaving the project must drop the block for new turns"
    );
    send_append_pi(&mut handler);
    let msgs = handler.context_manager.messages_snapshot();
    assert!(
        msgs.iter()
            .any(|m| m.content.contains("No project instruction files apply")),
        "leaving a loaded project must append the no-instructions notice"
    );
    assert_eq!(pi_msg_count(&handler), 2);

    // cd back into the repo: the real block replaces the notice (the
    // dedupe compares against the last PI message, which is the notice).
    std::env::set_current_dir(&repo).unwrap();
    handler.inject_project_instructions();
    send_append_pi(&mut handler);
    assert_eq!(pi_msg_count(&handler), 3);
    let msgs = handler.context_manager.messages_snapshot();
    assert!(
        msgs.iter()
            .last()
            .is_some_and(|m| m.content.contains("project rules")),
        "re-entering the project must re-append the real block"
    );

    std::env::remove_var("AISH_CONFIG_DIR");
    std::env::set_current_dir(tmp.path()).unwrap();
}

#[test]
fn project_instructions_session_switch_disables_clears_and_reenables() {
    // Issue #562: the session-level switch must disable loading, clear
    // the discovered state AND every PI block from the context, and
    // re-enable with re-discovery on the next turn.
    let _guard = PROJECT_INSTRUCTIONS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "project rules").unwrap();
    let cfg = tempfile::tempdir().expect("cfg");
    std::env::set_var("AISH_CONFIG_DIR", cfg.path());

    let mut handler = test_handler();
    std::env::set_current_dir(&repo).unwrap();
    handler.inject_project_instructions();
    send_append_pi(&mut handler);
    assert_eq!(pi_msg_count(&handler), 1);
    assert!(handler.project_instructions_enabled());

    // Disable for the session: state cleared, every PI block removed
    // from the context, loading gated off.
    assert!(!handler.set_project_instructions_session_enabled(false));
    assert!(handler.project_instructions.files.is_empty());
    assert!(handler.project_instructions.discovery_cwd.is_empty());
    assert_eq!(
        pi_msg_count(&handler),
        0,
        "disabling must clear every PI block from the context"
    );
    // The gate holds: reconcile does nothing while disabled.
    handler.inject_project_instructions();
    assert!(handler.project_instructions.files.is_empty());

    // Re-enable: the next turn re-discovers and the send path appends
    // the block again.
    assert!(handler.set_project_instructions_session_enabled(true));
    handler.inject_project_instructions();
    send_append_pi(&mut handler);
    assert_eq!(pi_msg_count(&handler), 1);
    let msgs = handler.context_manager.messages_snapshot();
    assert!(msgs.iter().any(|m| m.content.contains("project rules")));

    std::env::remove_var("AISH_CONFIG_DIR");
    std::env::set_current_dir(tmp.path()).unwrap();
}

#[test]
fn project_instructions_disabled_config_resets_state() {
    let _guard = PROJECT_INSTRUCTIONS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tmp");
    let cfg = tempfile::tempdir().expect("cfg");
    std::env::set_var("AISH_CONFIG_DIR", cfg.path());

    let mut handler = test_handler();
    handler.project_instructions_limits.enabled = false;
    // Simulate a previously loaded state.
    handler.project_instructions.discovery_cwd = "/somewhere".to_string();

    handler.inject_project_instructions();
    assert!(handler.project_instructions.files.is_empty());
    assert!(handler.project_instructions.discovery_cwd.is_empty());
    assert!(
        !pi_block(&handler).contains("<project-instructions>"),
        "disabled config must drop the block for new turns"
    );

    std::env::remove_var("AISH_CONFIG_DIR");
    std::env::set_current_dir(tmp.path()).unwrap();
}

#[test]
fn project_instructions_redactor_sanitizes_content() {
    let _guard = PROJECT_INSTRUCTIONS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        repo.join("AGENTS.md"),
        "token: sk-proj-abcdefghijklmnopqrstuvwx",
    )
    .unwrap();
    let cfg = tempfile::tempdir().expect("cfg");
    std::env::set_var("AISH_CONFIG_DIR", cfg.path());

    let mut handler = test_handler();
    handler.project_instructions.discovery_cwd = String::new();
    handler.project_instructions_redactor = Some(Arc::new(|text: &str| {
        aish_security::secret::redact_secrets(text, &aish_security::secret::SecretScanner::new(&[]))
    }));

    std::env::set_current_dir(&repo).unwrap();
    handler.inject_project_instructions();
    let block = pi_block(&handler);
    assert!(
        !block.contains("sk-proj-abcdefghijklmnopqrstuvwx"),
        "secret must be redacted before entering the AI context"
    );
    assert!(block.contains("<project-instructions>"));

    std::env::remove_var("AISH_CONFIG_DIR");
    std::env::set_current_dir(tmp.path()).unwrap();
}

fn turn_with_tool_call() -> Vec<ChatMessage> {
    let mut assistant = ChatMessage::assistant("");
    // Live streaming turns produce null content on tool-call messages.
    assistant.content = None;
    assistant.tool_calls = Some(vec![aish_llm::ToolCall {
        id: "call_1".to_string(),
        name: "bash".to_string(),
        arguments: r#"{"command":"printf '__AISH_TOOL_CONTEXT__\\n'}"#.to_string(),
        provider_metadata: None,
    }]);
    vec![
        assistant,
        ChatMessage::tool_result("call_1", "__AISH_TOOL_CONTEXT__\nSECRET_TOKEN"),
    ]
}

/// Issue #491 core scenario: after a tool turn, the next turn's context
/// messages must contain the assistant tool_call and its paired tool
/// result — redacted — so the model can see what it just executed.
#[test]
fn tool_turn_round_trips_into_next_context() {
    let mut handler = test_handler();
    handler.set_secret_redactor(Arc::new(|text: &str| {
        text.replace("SECRET_TOKEN", "[REDACTED]")
    }));

    // Persist the turn exactly like handle_question does.
    handler
        .context_manager
        .add_message("user", "run the marker command", MemoryType::Llm);
    for msg in handler.redact_turn_messages(&turn_with_tool_call()) {
        handler.context_manager.add_memory(MemoryType::Llm, msg);
    }

    let context = handler.build_context_messages();
    let roles: Vec<&str> = context.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool"]);

    let calls = context[1]
        .tool_calls
        .as_ref()
        .expect("tool_calls preserved");
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(calls[0].name, "bash");
    assert_eq!(context[2].tool_call_id.as_deref(), Some("call_1"));
    assert!(context[2]
        .text_content()
        .unwrap()
        .contains("__AISH_TOOL_CONTEXT__"));
    assert!(context[2].text_content().unwrap().contains("[REDACTED]"));
    assert!(!context[2].text_content().unwrap().contains("SECRET_TOKEN"));
}

/// The marketplace injection must route ordinary system tasks to the OS
/// package-manager workflow instead of the skill registry (issue #456):
/// the prompt must forbid `skill_search` for regular installs and reserve
/// it for explicit skill requests.
#[test]
fn marketplace_prompt_forbids_registry_search_for_regular_tasks() {
    let mut handler = test_handler();
    handler.auto_search = true;
    handler.inject_skills();
    let content = handler
        .context_manager
        .knowledge_cache()
        .get("skills")
        .expect("skills knowledge injected")
        .clone();

    assert!(content.contains("<skill-marketplace>"));
    assert!(content.contains("ROUTING RULES"));
    assert!(
        content.contains("Do NOT call `skill_search`"),
        "regular system tasks must be routed away from skill_search"
    );
    assert!(
        content.contains("ONLY when the user explicitly asks"),
        "registry search must be reserved for explicit skill requests"
    );
    // The step-by-step workflow (search -> ask_user -> install -> vet)
    // must survive the rewrite for the cases where a search IS warranted.
    assert!(content.contains("`skill_search`"));
    assert!(content.contains("`ask_user`"));
    assert!(content.contains("`skill_install`"));
    assert!(content.contains("`skill-vetter`"));
}

#[test]
fn marketplace_prompt_absent_when_auto_search_disabled() {
    let mut handler = test_handler();
    handler.auto_search = false;
    handler.inject_skills();
    let content = handler
        .context_manager
        .knowledge_cache()
        .get("skills")
        .cloned()
        .unwrap_or_default();
    assert!(
        !content.contains("<skill-marketplace>"),
        "auto_search=false must not inject the marketplace block"
    );
}

#[test]
fn marketplace_prompt_absent_when_no_skills_and_auto_search_disabled() {
    // Both injections empty -> no knowledge message at all.
    let mut handler = test_handler();
    handler.auto_search = false;
    handler.inject_skills();
    assert!(
        handler
            .context_manager
            .knowledge_cache()
            .get("skills")
            .is_none_or(|c| c.is_empty()),
        "empty content must not be injected"
    );
}

#[test]
fn oversized_tool_output_is_truncated_before_persisting() {
    let handler = test_handler();
    let messages = vec![
        turn_with_tool_call()[0].clone(),
        ChatMessage::tool_result("call_1", "x".repeat(10 * 1024)),
    ];
    let persisted = handler.redact_turn_messages(&messages);
    assert!(persisted[1].content.len() <= 4 * 1024 + 32);
    assert!(persisted[1].content.ends_with("...(truncated)"));
}

#[test]
fn session_snapshot_preserves_tool_call_pairing() {
    let mut handler = test_handler();
    handler
        .context_manager
        .add_message("user", "run the marker command", MemoryType::Llm);
    for msg in handler.redact_turn_messages(&turn_with_tool_call()) {
        handler.context_manager.add_memory(MemoryType::Llm, msg);
    }

    // Export → restore → rebuild, as /resume does.
    let snapshot = handler.export_session_context_snapshot();
    let mut restored = test_handler();
    restored.restore_session_context_snapshot(snapshot);
    let context = restored.build_context_messages();

    assert!(context[1].tool_calls.is_some());
    assert_eq!(context[2].tool_call_id.as_deref(), Some("call_1"));
}

/// Prompt-cache invariant: the replayed turn must serialize to the
/// exact bytes the provider already saw during the live turn (no
/// redactor set, output under the construction-time cap). Any
/// divergence here busts the provider prefix cache at that point.
#[test]
fn replayed_turn_is_byte_identical_to_wire() {
    let mut handler = test_handler();
    let user = ChatMessage::user("run the marker command");
    let turn = turn_with_tool_call();

    // What process_input actually sent during the live tool loop.
    let wire: Vec<ChatMessage> = vec![user.clone(), turn[0].clone(), turn[1].clone()];

    // Persist exactly like handle_question (final assistant text
    // appended after the replayed prefix, as turn N+1 sends it), then
    // rebuild and compare the replayed turn-N prefix.
    handler
        .context_manager
        .add_message("user", "run the marker command", MemoryType::Llm);
    for msg in handler.redact_turn_messages(&turn) {
        handler.context_manager.add_memory(MemoryType::Llm, msg);
    }
    handler
        .context_manager
        .add_message("assistant", "CHECK_DONE", MemoryType::Llm);
    let replayed = handler.build_context_messages();
    let replayed_prefix: Vec<ChatMessage> = replayed[..wire.len()].to_vec();

    assert_eq!(
        serde_json::to_string(&wire).unwrap(),
        serde_json::to_string(&replayed_prefix).unwrap(),
        "replayed turn-N prefix must be byte-identical to the wire bytes"
    );
    assert_eq!(replayed[wire.len()].text_content(), Some("CHECK_DONE"));
}

/// Large outputs are capped at construction, so even oversized tool
/// results replay byte-identically (no persist-time re-truncation).
#[test]
fn oversized_tool_output_replays_byte_identically() {
    let mut handler = test_handler();
    let mut turn = turn_with_tool_call();
    turn[1] = ChatMessage::tool_result("call_1", "y".repeat(64 * 1024));

    let wire: Vec<ChatMessage> = turn.clone();
    for msg in handler.redact_turn_messages(&turn) {
        handler.context_manager.add_memory(MemoryType::Llm, msg);
    }
    let replayed = handler.build_context_messages();

    assert!(wire[1].text_content().unwrap().len() <= 4 * 1024 + 32);
    assert_eq!(
        serde_json::to_string(&wire).unwrap(),
        serde_json::to_string(&replayed).unwrap()
    );
}

#[test]
fn tool_call_arguments_are_redacted_before_persisting() {
    let mut handler = test_handler();
    handler.set_secret_redactor(Arc::new(|text: &str| {
        text.replace("SECRET_TOKEN", "[REDACTED]")
    }));
    let mut messages = turn_with_tool_call();
    messages[0].tool_calls.as_mut().unwrap()[0].arguments =
        r#"{"command":"curl -H 'Authorization: Bearer SECRET_TOKEN' http://x"}"#.to_string();

    let persisted = handler.redact_turn_messages(&messages);
    let args = persisted[0].tool_calls.as_ref().unwrap()[0]
        .arguments
        .clone();
    assert!(args.contains("[REDACTED]"));
    assert!(!args.contains("SECRET_TOKEN"));
    // String-preserving redaction keeps the JSON arguments valid.
    assert!(serde_json::from_str::<serde_json::Value>(&args).is_ok());
}

#[test]
fn write_time_persists_only_paired_tool_calls() {
    let handler = test_handler();
    let mut messages = turn_with_tool_call();
    // Second declared call never received a result.
    messages[0]
        .tool_calls
        .as_mut()
        .unwrap()
        .push(aish_llm::ToolCall {
            id: "call_never".to_string(),
            name: "read".to_string(),
            arguments: "{}".to_string(),
            provider_metadata: None,
        });
    // Orphan result without any assistant call.
    messages.push(ChatMessage::tool_result("call_orphan", "stray"));

    let persisted = handler.redact_turn_messages(&messages);
    let roles: Vec<&str> = persisted.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["assistant", "tool"]);
    let calls = persisted[0].tool_calls.as_ref().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(persisted[1].tool_call_id.as_deref(), Some("call_1"));
}

#[test]
fn empty_assistant_with_only_unanswered_calls_is_dropped() {
    let handler = test_handler();
    let mut messages = turn_with_tool_call();
    messages.pop(); // remove the tool result
    let persisted = handler.redact_turn_messages(&messages);
    assert!(persisted.is_empty());
}

#[test]
fn env_block_persists_once_for_unchanged_cwd() {
    // Two turns with identical env blocks must append only one block.
    let mut handler = test_handler();
    let env = "\n**Environment Update:**\n- Current directory: /w";

    let count_env = |h: &AiHandler| {
        h.context_manager
            .messages_snapshot()
            .iter()
            .filter(|m| m.content.contains("**Environment Update:**"))
            .count()
    };

    for _ in 0..2 {
        let last_unchanged = handler
            .context_manager
            .messages_snapshot()
            .iter()
            .rev()
            .find(|m| m.role == "system" && m.content.contains("**Environment Update:**"))
            .is_some_and(|m| m.content == env);
        if !last_unchanged {
            handler.context_manager.add_memory(
                MemoryType::Llm,
                ContextMessage {
                    role: "system".to_string(),
                    content: env.to_string(),
                    memory_type: MemoryType::Llm,
                    name: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
            );
        }
        handler
            .context_manager
            .add_message("user", "q", MemoryType::Llm);
    }
    assert_eq!(count_env(&handler), 1);
}

/// Reasoning models (DeepSeek-style) require reasoning_content to be
/// echoed back; persisting and replaying it verbatim keeps the prefix
/// cache intact (observed busting every turn otherwise).
#[test]
fn reasoning_content_round_trips_byte_identically() {
    let mut handler = test_handler();
    let mut turn = turn_with_tool_call();
    turn[0].reasoning_content = Some("用户想执行标记命令，我先调用 bash。".to_string());

    let wire: Vec<ChatMessage> = turn.clone();
    for msg in handler.redact_turn_messages(&turn) {
        handler.context_manager.add_memory(MemoryType::Llm, msg);
    }
    let replayed = handler.build_context_messages();

    assert_eq!(
        serde_json::to_string(&wire).unwrap(),
        serde_json::to_string(&replayed).unwrap(),
        "replayed reasoning must be byte-identical to wire bytes"
    );
    assert_eq!(
        replayed[0].reasoning_content.as_deref(),
        Some("用户想执行标记命令，我先调用 bash。")
    );
}
/// Issue #452: after a mid-turn provider failure, commit_partial_turn
/// must persist the user message, the completed tool call/result pairs
/// (redacted, self-consistent), and a synthetic interruption note —
/// so the next request replays the evidence instead of losing it.
#[test]
fn commit_partial_turn_persists_tool_evidence_after_failure() {
    let mut handler = test_handler();
    handler.set_secret_redactor(Arc::new(|text: &str| {
        text.replace("SECRET_TOKEN", "[REDACTED]")
    }));

    // Simulate what process_input left behind: user msg + one completed
    // tool round (assistant tool_call + tool result with a secret).
    let partial = [
        ChatMessage::user("run the marker command"),
        {
            let mut a = ChatMessage::assistant("");
            a.content = None;
            a.tool_calls = Some(vec![aish_llm::ToolCall {
                id: "call_p1".to_string(),
                name: "bash".to_string(),
                arguments: r#"{"command":"echo SECRET_TOKEN"}"#.to_string(),
                provider_metadata: None,
            }]);
            a
        },
        ChatMessage::tool_result("call_p1", "out SECRET_TOKEN"),
    ];
    handler.commit_partial_messages(
        "run the marker command",
        &partial,
        PartialTurnStop::ProviderError,
    );

    let context = handler.build_context_messages();
    let roles: Vec<&str> = context.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    // Pairing is self-consistent: the tool_call has its result.
    let calls = context[1].tool_calls.as_ref().expect("calls kept");
    assert_eq!(calls[0].id, "call_p1");
    assert_eq!(context[2].tool_call_id.as_deref(), Some("call_p1"));
    // Redaction applied on the failure path too.
    let tool_text = context[2].text_content().unwrap();
    assert!(tool_text.contains("[REDACTED]"));
    assert!(!tool_text.contains("SECRET_TOKEN"));
    // The synthetic note explains the interruption.
    assert!(context[3].text_content().unwrap().contains("interrupted"));
}

/// Issue #748: a completed tool round is already in `ai_messages` and the
/// context snapshot before the provider await. The final partial commit
/// must add the synthetic note without duplicating the checkpointed rows.
#[test]
fn checkpointed_turn_commit_does_not_duplicate_transcript_rows() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("sessions.db");
    let store = aish_session::SessionStore::open(Some(&db_path)).unwrap();
    let uuid = store.create_session("model", None).unwrap().session_uuid;
    let handle = crate::session_transcript::TranscriptSessionHandle::new(uuid.clone());
    let redactor: crate::turn_checkpoint::SecretRedactor =
        Arc::new(|text: &str| text.replace("TOKEN", "[R]"));
    let mut handler = test_handler();
    handler.set_secret_redactor(redactor.clone());
    crate::session_transcript::SessionTranscriptRecorder::open(Some(&db_path), handle.clone())
        .install(&mut handler);
    let checkpoint = Arc::new(crate::turn_checkpoint::DurableTurnCheckpoint::new(
        Some(&db_path),
        handle,
        Some(redactor),
    ));
    handler.set_turn_checkpoint(checkpoint.clone());

    let partial = [
        ChatMessage::user("run marker"),
        {
            let mut a = ChatMessage::assistant("");
            a.content = None;
            a.tool_calls = Some(vec![aish_llm::ToolCall {
                id: "call_cp".to_string(),
                name: "bash".to_string(),
                arguments: r#"{"command":"printf TOKEN"}"#.to_string(),
                provider_metadata: None,
            }]);
            a
        },
        ChatMessage::tool_result("call_cp", "TOKEN"),
    ];
    checkpoint.begin_turn(Vec::new(), "run marker".to_string());
    checkpoint.checkpoint_round(&partial[1..]);
    let user_ctx = handler.redact_turn_messages(&partial[..1]);
    assert!(checkpoint.persisted_flags(&user_ctx)[0]);
    let after_checkpoint = store.get_ai_messages(&uuid).unwrap();
    let roles: Vec<&str> = after_checkpoint.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool"]);

    // A later batch that never reached its checkpoint callback (the
    // cancelled/partial path) must still be recorded once by the final
    // commit, while the checkpointed prefix is skipped.
    let mut committed = partial.to_vec();
    committed.push({
        let mut a = ChatMessage::assistant("");
        a.content = None;
        a.tool_calls = Some(vec![aish_llm::ToolCall {
            id: "call_cp2".to_string(),
            name: "bash".to_string(),
            arguments: r#"{"command":"printf second"}"#.to_string(),
            provider_metadata: None,
        }]);
        a
    });
    committed.push(ChatMessage::tool_result("call_cp2", "second OUT"));

    handler.commit_partial_messages("run marker", &committed, PartialTurnStop::ProviderError);
    let rows = store.get_ai_messages(&uuid).unwrap();
    let roles: Vec<&str> = rows.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        vec![
            "user",
            "assistant",
            "tool",
            "assistant",
            "tool",
            "assistant"
        ],
        "only the uncheckpointed suffix may be recorded by the final commit"
    );
    assert!(rows[4].content.contains("second OUT"));
    assert!(rows[5].content.contains("provider error"));
    assert!(!serde_json::to_string(&rows).unwrap().contains("TOKEN"));
    assert!(!checkpoint.persisted_flags(&user_ctx)[0]);
}

/// Issue #748: resuming a snapshot whose final message is a completed
/// tool result appends an explicit interruption note.
#[test]
fn resume_recovery_annotates_interrupted_tool_turn() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("sessions.db");
    let store = aish_session::SessionStore::open(Some(&db_path)).unwrap();
    let uuid = store.create_session("model", None).unwrap().session_uuid;
    let handle = crate::session_transcript::TranscriptSessionHandle::new(uuid.clone());
    let mut handler = test_handler();
    crate::session_transcript::SessionTranscriptRecorder::open(Some(&db_path), handle)
        .install(&mut handler);
    handler.restore_context_messages(vec![
        ContextMessage {
            role: "user".into(),
            content: "run marker".into(),
            memory_type: MemoryType::Llm,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        },
        ContextMessage {
            role: "tool".into(),
            content: "marker output".into(),
            memory_type: MemoryType::Llm,
            name: None,
            tool_call_id: Some("call_i".into()),
            tool_calls: None,
            reasoning_content: None,
        },
    ]);
    handler.recover_interrupted_turn();
    let context = handler.build_context_messages();
    let last = context.last().unwrap();
    assert_eq!(last.role, "assistant");
    assert!(last
        .text_content()
        .unwrap()
        .contains("interrupted before completion"));
    let rows = store.get_ai_messages(&uuid).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].role, "assistant");
    assert!(rows[0].content.contains("interrupted before completion"));
}

/// Issue #572: committing a partial turn that stopped at the iteration
/// limit must use the limit-specific synthetic note (not the
/// provider-error wording) and record the stopped-at-limit state for
/// the shell hint. `commit_partial_messages` is exercised directly —
/// the session-side buffer round-trip is covered by aish-llm unit
/// tests (partial_turn_saved_when_iteration_limit_stops).
#[test]
fn commit_partial_messages_uses_limit_note_when_stopped_by_limit() {
    let mut handler = test_handler();

    // One completed tool round, as the session would have retained it.
    let partial = [
        ChatMessage::user("do the task"),
        {
            let mut a = ChatMessage::assistant("");
            a.content = None;
            a.tool_calls = Some(vec![aish_llm::ToolCall {
                id: "call_l1".to_string(),
                name: "bash".to_string(),
                arguments: r#"{"command":"make build"}"#.to_string(),
                provider_metadata: None,
            }]);
            a
        },
        ChatMessage::tool_result("call_l1", "build finished"),
    ];

    handler.commit_partial_messages("do the task", &partial, PartialTurnStop::IterationLimit);

    // The flag the shell hint reads is set.
    assert!(handler.last_partial_turn_stopped_at_limit());
    assert!(!handler.last_partial_turn_stopped_by_cancel());
    assert_eq!(handler.last_partial_turn_step_count(), 1);

    let context = handler.build_context_messages();
    let roles: Vec<&str> = context.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    // The note describes a deliberate stop, not a provider error.
    let note = context[3].text_content().unwrap();
    assert!(note.contains("iteration limit"), "{note}");
    assert!(!note.contains("provider error"), "{note}");
    // Pairing stayed self-consistent.
    assert_eq!(context[2].tool_call_id.as_deref(), Some("call_l1"));
}

/// Every stop reason must produce a note the prefix test recognises, or
/// `/report` would export an instruction to the model as the user's answer.
#[test]
fn every_partial_turn_stop_writes_a_recognised_turn_note() {
    for stop in [
        PartialTurnStop::ProviderError,
        PartialTurnStop::EmptyResponse,
        PartialTurnStop::IncompleteResponse,
        PartialTurnStop::IterationLimit,
        PartialTurnStop::Cancelled,
    ] {
        let mut handler = test_handler();
        let partial = [
            ChatMessage::user("q"),
            {
                let mut a = ChatMessage::assistant("");
                a.content = None;
                a.tool_calls = Some(vec![aish_llm::ToolCall {
                    id: "c".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                    provider_metadata: None,
                }]);
                a
            },
            ChatMessage::tool_result("c", "done"),
        ];
        handler.commit_partial_messages("q", &partial, stop);
        let context = handler.build_context_messages();
        let last = context
            .last()
            .and_then(|m| m.text_content())
            .unwrap_or_default();
        assert!(is_turn_note(last), "{stop:?} note not recognised: {last}");
    }
}

/// The predicate is a prefix test, so it must not swallow prose that the
/// model wrote starting with a bracket.
#[test]
fn a_real_answer_is_not_a_turn_note() {
    assert!(!is_turn_note("## 磁盘分析\n\n根分区 82% 已用。"));
    assert!(!is_turn_note("[1] 第 1 条建议重跑验证"));
    assert!(is_turn_note("  [turn status: inconclusive]"));
}

/// The provider-failure path keeps its original wording and clears the
/// limit flag, so a later stop-hint cannot leak into a failure turn.
#[test]
fn commit_partial_messages_keeps_provider_note_on_failure() {
    let mut handler = test_handler();

    let partial = [
        ChatMessage::user("do the task"),
        {
            let mut a = ChatMessage::assistant("");
            a.content = None;
            a.tool_calls = Some(vec![aish_llm::ToolCall {
                id: "call_f1".to_string(),
                name: "grep".to_string(),
                arguments: "{}".to_string(),
                provider_metadata: None,
            }]);
            a
        },
        ChatMessage::tool_result("call_f1", "match found"),
    ];

    handler.commit_partial_messages("do the task", &partial, PartialTurnStop::ProviderError);

    assert!(!handler.last_partial_turn_stopped_at_limit());
    let context = handler.build_context_messages();
    let note = context
        .last()
        .and_then(|m| m.text_content())
        .unwrap_or_default();
    assert!(note.contains("provider error"), "{note}");
}

#[test]
fn commit_partial_messages_records_empty_response_as_inconclusive() {
    let mut handler = test_handler();
    let partial = [
        ChatMessage::user("run the task"),
        {
            let mut assistant = ChatMessage::assistant("");
            assistant.content = None;
            assistant.tool_calls = Some(vec![aish_llm::ToolCall {
                id: "call_empty".to_string(),
                name: "bash".to_string(),
                arguments: r#"{"command":"touch marker"}"#.to_string(),
                provider_metadata: None,
            }]);
            assistant
        },
        ChatMessage::tool_result("call_empty", "marker created"),
    ];

    handler.commit_partial_messages("run the task", &partial, PartialTurnStop::EmptyResponse);

    let context = handler.build_context_messages();
    let note = context
        .last()
        .and_then(|message| message.text_content())
        .unwrap_or_default();
    assert!(note.contains("status: inconclusive"), "{note}");
    assert!(note.contains("reason: empty_response"), "{note}");
    assert!(
        note.contains("do not re-run completed side effects"),
        "{note}"
    );
    assert_eq!(context[2].tool_call_id.as_deref(), Some("call_empty"));
}

/// Bind a loopback server that replies to POST /v1/chat/completions with
/// a canned OpenAI JSON completion (401 -> immediate, non-retryable
/// failure; used to drive the manual-compact failure path fast).
fn spawn_compact_mock(status: u16, body: String) -> (String, Arc<std::sync::atomic::AtomicBool>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_clone = shutdown.clone();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !shutdown_clone.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 8192];
                    let _ = stream.read(&mut buf);
                    let http = format!(
                            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            status,
                            body.len(),
                            body
                        );
                    let _ = stream.write_all(http.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}/v1"), shutdown)
}

fn compact_test_handler() -> AiHandler {
    let mut handler = test_handler();
    handler
        .context_manager
        .set_budget_policy(ContextBudgetPolicy {
            micro_keep_recent_messages: 2,
            ..ContextBudgetPolicy::default()
        });
    handler
}

fn seed_context(handler: &mut AiHandler) {
    // Long enough that the canned summary is strictly smaller than the
    // seeded history, so `after_tokens < before_tokens` holds.
    for i in 0..6 {
        handler.context_manager.add_message(
                "user",
                &format!(
                    "step {i}: deploy the nginx service on host alpha, check config at /etc/nginx/nginx.conf, \
                     tail logs under /var/log/nginx, verify upstream health on port 8080 and 8081, \
                     then compare the checksum of the deployed artifact with the release manifest"
                ),
                MemoryType::Llm,
            );
        handler.context_manager.add_message(
                "assistant",
                &format!(
                    "step {i} acknowledged: I inspected the nginx config, rotated the upstream, \
                     verified both health endpoints returned 200, and recorded the artifact checksum"
                ),
                MemoryType::Llm,
            );
    }
    handler.context_manager.add_message(
        "user",
        "remember the rollback command is systemctl revert nginx",
        MemoryType::Llm,
    );
    handler
        .context_manager
        .add_message("assistant", "Noted. Rolling out now.", MemoryType::Llm);
}

fn context_fingerprint(handler: &AiHandler) -> String {
    serde_json::to_string(&handler.context_manager.as_messages()).unwrap()
}

fn summary_response(text: &str) -> String {
    serde_json::json!({
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": format!(
                    "<conversation-summary source=\"model_auto_compact\">\n{text}\n</conversation-summary>"
                )},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20},
        })
        .to_string()
}

#[tokio::test]
async fn manual_compact_success_rewrites_context_and_reports_tokens() {
    let body = summary_response("Summary: deploy finished; rollback = systemctl revert nginx");
    let (url, shutdown) = spawn_compact_mock(200, body);
    let mut handler = AiHandler::new(
        LlmSession::new(&url, "key", "model", None, None),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(SkillManager::new())),
        MemoryConfig::default(),
        50,
        50,
        None,
        ContextBudgetPolicy {
            micro_keep_recent_messages: 2,
            ..ContextBudgetPolicy::default()
        },
        false,
    );
    seed_context(&mut handler);

    let report = handler
        .compact_manual(Some("keep the rollback command"))
        .await
        .unwrap();
    assert!(report.full_compact.is_some(), "full compact must run");
    assert!(
        report.after_tokens < report.before_tokens,
        "tokens must drop"
    );
    assert!(report.after_tokens > 0);
    // Manual compact must NOT run microcompact first: the summarizer has
    // to see the original content, not "[cleared]" placeholders.
    assert_eq!(
        report.microcompact.changed_messages, 0,
        "manual compact skips microcompact"
    );

    let messages = handler.context_manager.messages_snapshot();
    // Summary block injected, recent tail kept, and the focus text reached
    // the summary the model produced (driven by the mock's canned text).
    assert!(messages
        .iter()
        .any(|m| m.role == "system" && m.content.contains("systemctl revert nginx")));
    // Tool-call pairing stays intact: no assistant tool_call without its
    // tool result and vice versa (none here, but the boundary snap is
    // covered by the aish-context tests).
    let summary_count = messages
        .iter()
        .filter(|m| m.content.starts_with("<conversation-summary"))
        .count();
    assert_eq!(summary_count, 1);

    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test]
async fn manual_compact_failure_keeps_context_unchanged() {
    let (_url, shutdown) =
        spawn_compact_mock(401, "{\"error\": {\"message\": \"bad key\"}}".to_string());
    let mut handler = compact_test_handler();
    seed_context(&mut handler);
    let before = context_fingerprint(&handler);

    let err = handler.compact_manual(None).await.unwrap_err();
    assert!(
        matches!(err, aish_core::AishError::Llm(_)),
        "unexpected: {err}"
    );

    // Byte-identical context after the failure: microcompact rewrote
    // messages in place before the summary failed, and the rollback
    // restored the snapshot.
    assert_eq!(context_fingerprint(&handler), before);
    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test]
async fn manual_compact_cancel_keeps_context_unchanged() {
    // The mock accepts the connection and never answers, so the summary
    // request parks mid-flight; cancelling the token then aborts the
    // request deterministically through the same path an Esc takes.
    let (url, shutdown) = spawn_compact_mock_stall();
    let mut handler = AiHandler::new(
        LlmSession::new(&url, "key", "model", None, None),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(SkillManager::new())),
        MemoryConfig::default(),
        50,
        50,
        None,
        ContextBudgetPolicy {
            micro_keep_recent_messages: 2,
            ..ContextBudgetPolicy::default()
        },
        false,
    );
    seed_context(&mut handler);
    let before = context_fingerprint(&handler);

    // Reproduce the production cancellation exactly: app.rs races the
    // compaction against the cancellation token in a tokio::select! —
    // the losing future is DROPPED at its await point, so the rollback
    // must come from the scope's Drop impl, not from code after await.
    // Pre-cancel the token so the poll branch wins immediately, exactly
    // like an Esc arriving while the request is in flight.
    handler.llm_session.cancellation_token().cancel();
    let token = handler.llm_session.cancellation_token_arc();
    let result = tokio::select! {
        r = handler.compact_manual(None) => r,
        _ = poll_cancelled_token(&token) => Err(aish_core::AishError::Cancelled),
    };
    match result {
        Err(aish_core::AishError::Cancelled) => {}
        other => panic!(
            "expected Cancelled, got: {:?}",
            other.as_ref().map(|r| r.before_tokens)
        ),
    }
    // The dropped future must not leave a partially rewritten context.
    assert_eq!(context_fingerprint(&handler), before);
    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Capturing variant of [`spawn_compact_mock`]: records every request
/// body so tests can assert what the summarizer actually received.
fn spawn_compact_mock_capturing(
    body: String,
) -> (
    String,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<Mutex<Vec<String>>>,
) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = captured.clone();
    let shutdown_clone = shutdown.clone();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !shutdown_clone.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 16384];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    // Read Content-Length-delimited body.
                                    let text = String::from_utf8_lossy(&buf).to_string();
                                    if let Some(cl) = text
                                        .lines()
                                        .find_map(|l| {
                                            l.split_once(':').filter(|(k, _)| {
                                                k.eq_ignore_ascii_case("content-length")
                                            })
                                        })
                                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                                    {
                                        let header_end = text.find("\r\n\r\n").unwrap() + 4;
                                        if buf.len() >= header_end + cl {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(pos) = text.find("\r\n\r\n") {
                        captured_clone
                            .lock()
                            .unwrap()
                            .push(text[pos + 4..].to_string());
                    }
                    let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                    let _ = stream.write_all(http.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}/v1"), shutdown, captured)
}

/// Regression for the manual `/compact` quality bug: microcompact used
/// to clear old low-value tool outputs BEFORE the summarizer ran, so the
/// summary described the missing content instead of the content. The
/// manual path must skip microcompact and let the summarizer see the
/// original tool output.
#[tokio::test]
async fn manual_compact_summarizer_sees_original_tool_output() {
    let body = summary_response("Summary: canned");
    let (url, shutdown, captured) = spawn_compact_mock_capturing(body);
    let mut handler = AiHandler::new(
        LlmSession::new(&url, "key", "model", None, None),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(SkillManager::new())),
        MemoryConfig::default(),
        50,
        50,
        None,
        // Only the last 2 messages stay recent: everything before is a
        // full-compact candidate, including the low-value tool output.
        ContextBudgetPolicy {
            micro_keep_recent_messages: 2,
            ..ContextBudgetPolicy::default()
        },
        false,
    );
    let marker_cmd = "systemctl status nginx --no-pager";
    for i in 0..3 {
        handler.context_manager.add_message(
            "user",
            &format!("run check {i} on the nginx service"),
            MemoryType::Llm,
        );
        let assistant = ContextMessage {
            role: "assistant".into(),
            content: String::new(),
            memory_type: MemoryType::Llm,
            name: None,
            tool_call_id: None,
            reasoning_content: None,
            tool_calls: Some(vec![aish_core::ContextToolCall {
                id: format!("call_{i}"),
                name: "bash".into(),
                arguments: format!(r#"{{"command":"{marker_cmd} round {i}"}}"#),
                provider_metadata: None,
            }]),
        };
        handler
            .context_manager
            .add_memory(MemoryType::Llm, assistant);
        handler.context_manager.add_message(
                "tool",
                &format!(
                    "<stdout>round {i}: nginx active running pid {i}000</stdout>\n<return_code>0</return_code>"
                ),
                MemoryType::Shell,
            );
    }

    handler.compact_manual(None).await.unwrap();

    let requests = captured.lock().unwrap();
    assert!(!requests.is_empty(), "summarizer request must be captured");
    let prompt = requests
        .iter()
        .find(|r| r.contains("Summarize the older persistent AI Shell context"))
        .expect("compact summary request");
    // The summarizer saw the ORIGINAL tool output, not placeholders.
    assert!(
        prompt.contains("nginx active running pid"),
        "summary prompt must contain the original tool output"
    );
    assert!(
        !prompt.contains("[old shell/tool output cleared"),
        "summary prompt must not contain microcompact placeholders"
    );
    assert!(
        !prompt.contains("[cleared]"),
        "summary prompt must not contain transient-system placeholders"
    );
    drop(requests);
    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
}
/// Test-local stand-in for app.rs's `poll_cancelled` (raw-pointer based
/// there); same polling semantics on an owned token handle.
async fn poll_cancelled_token(token: &aish_llm::CancellationToken) {
    while !token.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Same as [`spawn_compact_mock`] but the server accepts the connection,
/// returns response headers, and never sends a body: the client parks on
/// the read until the shutdown flag closes the socket.
fn spawn_compact_mock_stall() -> (String, Arc<std::sync::atomic::AtomicBool>) {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_clone = shutdown.clone();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !shutdown_clone.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
                    let _ = stream.flush();
                    while !shutdown_clone.load(std::sync::atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}/v1"), shutdown)
}

/// Issue #572 end-to-end over real HTTP: a scripted OpenAI-compatible
/// server returns 20 tool-call rounds, the user (no callback wired →
/// default stop) declines to continue, and handle_question's error path
/// must leave the completed user+assistant/tool evidence in the
/// persistent context, with the iteration-limit note — not the
/// provider-error note — describing the stop.
#[tokio::test]
async fn handle_question_iteration_limit_stop_persists_evidence_end_to_end() {
    use std::io::{Read, Write};

    // Scripted server (SSE, matching the real streaming path that
    // handle_question always takes): 20 tool-call deltas, then a
    // plain-text delta for turn 2.
    fn sse(body: serde_json::Value) -> String {
        format!("data: {}\n\ndata: [DONE]\n\n", body)
    }
    fn tool_call_chunk(id: &str) -> String {
        sse(serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {"name": "grep", "arguments": "{}"},
                    }],
                },
                "finish_reason": null,
            }],
        }))
    }
    let bodies: Vec<String> = (0..20)
        .map(|i| tool_call_chunk(&format!("c{}", i)))
        .collect();
    let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served_c = served.clone();
    let bodies_c = bodies.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_c = shutdown.clone();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !shutdown_c.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf);
                    let n = served_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = bodies_c.get(n).cloned().unwrap_or_else(|| {
                        // Turn 2: a content delta, then the stream ends.
                        sse(serde_json::json!({
                            "choices": [{"index": 0, "delta": {
                                "content": "done"
                            }, "finish_reason": "stop"}],
                        }))
                    });
                    let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                    let _ = stream.write_all(http.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let mut handler = AiHandler::new(
        LlmSession::new(&format!("http://{addr}/v1"), "key", "model", None, None),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(SkillManager::new())),
        MemoryConfig::default(),
        400,
        400,
        None,
        ContextBudgetPolicy {
            enabled: false,
            ..Default::default()
        },
        false,
    );
    // Real tool: a probe that logs execution so we can prove turn 2 does
    // not re-run it.
    handler.register_tool(Box::new(CountingProbeTool));

    // Turn 1: 20 rounds complete, then the stop branch fires.
    let result = handler.handle_question("do the task").await;
    assert!(
        matches!(result, Err(aish_core::AishError::IterationLimit)),
        "expected IterationLimit, got {:?}",
        result.err()
    );
    assert_eq!(
        served.load(std::sync::atomic::Ordering::SeqCst),
        20,
        "20 scripted rounds served"
    );

    // Evidence must be in the persistent context now.
    let context = handler.build_context_messages();
    let tool_msgs = context.iter().filter(|m| m.role == "tool").count();
    assert_eq!(tool_msgs, 20, "20 completed tool results persisted");
    let note = context
        .iter()
        .rfind(|m| m.role == "assistant")
        .and_then(|m| m.text_content())
        .unwrap_or_default();
    assert!(
        note.contains("iteration limit"),
        "stop note must describe the deliberate stop, got: {note}"
    );
    assert!(
        !note.contains("provider error"),
        "stop note must not claim a provider error, got: {note}"
    );

    // Turn 2: the next request replays the evidence; the model answers
    // from it and no tool re-executes.
    let second = handler.handle_question("continue").await;
    assert_eq!(second.expect("turn 2 must succeed"), "done");
    assert_eq!(
        served.load(std::sync::atomic::Ordering::SeqCst),
        21,
        "exactly one more request on turn 2"
    );
    assert_eq!(
        CountingProbeTool::executions(),
        20,
        "no tool re-executed when the evidence was replayed"
    );

    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Issue #779 end-to-end: the shell races `handle_question` against a
/// cancellation poll and drops the losing future while it waits on the
/// provider. After the first tool round completed and the second request
/// was in flight, committing the dropped turn must persist the original
/// question, the paired tool evidence, and a cancellation note so the
/// next turn can answer from what already ran.
#[tokio::test]
async fn handle_question_dropped_by_cancel_commits_tool_evidence_end_to_end() {
    use std::io::{Read, Write};

    struct LocalProbe {
        executions: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Tool for LocalProbe {
        fn name(&self) -> &str {
            "grep"
        }
        fn description(&self) -> &str {
            "local counting probe"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn execute(&self, _args: serde_json::Value) -> aish_llm::ToolResult {
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            aish_llm::ToolResult::success("host is offline")
        }
    }

    let tool_chunk = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_779",
                        "type": "function",
                        "function": {"name": "grep", "arguments": "{}"},
                    }],
                },
                "finish_reason": null,
            }],
        })
    );
    let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served_c = served.clone();
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_c = shutdown.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !shutdown_c.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf);
                    let n = served_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        let http = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                tool_chunk.len(),
                                tool_chunk
                            );
                        let _ = stream.write_all(http.as_bytes());
                    } else {
                        // Hold the second request open: the future is
                        // dropped here by the cancellation branch.
                        while !shutdown_c.load(std::sync::atomic::Ordering::SeqCst) {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handler = AiHandler::new(
        LlmSession::new(&format!("http://{addr}/v1"), "key", "model", None, None),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(SkillManager::new())),
        MemoryConfig::default(),
        100,
        100,
        None,
        ContextBudgetPolicy {
            enabled: false,
            ..Default::default()
        },
        false,
    );
    handler.register_tool(Box::new(LocalProbe {
        executions: executions.clone(),
    }));

    let token = handler.llm_session.cancellation_token_arc();
    let token_c = token.clone();
    let served_wait = served.clone();
    let result = tokio::select! {
        r = handler.handle_question("investigate why the host is offline") => r,
        _ = async {
            while served_wait.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            token_c.cancel();
        } => Err(aish_core::AishError::Cancelled),
    };
    assert!(
        matches!(result, Err(aish_core::AishError::Cancelled)),
        "expected Cancelled after dropping the stalled request"
    );
    assert_eq!(
        executions.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the first tool round really executed once"
    );

    handler.commit_cancelled_turn();
    assert!(handler.last_partial_turn_stopped_by_cancel());
    assert_eq!(handler.last_partial_turn_step_count(), 1);

    let context = handler.build_context_messages();
    let turn: Vec<&ChatMessage> = context.iter().filter(|m| m.role != "system").collect();
    let roles: Vec<&str> = turn.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    assert_eq!(
        turn[0].text_content(),
        Some("investigate why the host is offline")
    );
    assert_eq!(
        turn[2].tool_call_id.as_deref(),
        Some("call_779"),
        "tool result stays paired with the assistant call"
    );
    let note = turn[3].text_content().unwrap_or_default();
    assert!(note.contains("user cancellation"), "{note}");
    assert!(!note.contains("provider error"), "{note}");
    assert!(is_turn_note(&note));

    // A second call after the turn was already committed is a no-op and
    // keeps the recorded step count for the shell hint.
    handler.commit_cancelled_turn();
    assert_eq!(handler.last_partial_turn_step_count(), 1);
    assert!(handler.last_partial_turn_stopped_by_cancel());

    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Shared probe used by the #572 end-to-end test: counts executions in
/// a process-wide static so turn 2 can be proven not to re-run tools.
struct CountingProbeTool;

impl CountingProbeTool {
    fn executions() -> usize {
        EXECUTIONS.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Tool for CountingProbeTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "counting probe"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn execute(&self, _args: serde_json::Value) -> aish_llm::ToolResult {
        EXECUTIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        aish_llm::ToolResult::success("probe ran")
    }
}

/// The reported defect: a worker turn that ran out of its model-turn budget
/// returned its last progress line as the answer, so `aish --exec` printed
/// half a task on stdout and exited 0. The turn must fail with a sentence a
/// caller can act on instead.
///
/// The budget is zero so the loop stops before its first request: what is
/// under test here is the classification `run_worker_turn` applies to the
/// loop's outcome, not the loop itself (`aish-llm` covers that, including
/// the text a real exhausted budget carries).
#[tokio::test]
async fn run_worker_turn_reports_an_exhausted_budget_instead_of_a_partial_answer() {
    let mut handler = test_handler();
    handler.register_tool(Box::new(CountingProbeTool));

    let result = handler.run_worker_turn("port the workspace", 0, None).await;

    let err = result.expect_err("an exhausted budget is not an answer");
    assert!(
        aish_llm::is_incomplete_summary(&err),
        "the failure must name the budget: {err}"
    );
    assert!(err.to_lowercase().contains("budget"), "{err}");
    assert!(
        !err.contains("[incomplete:"),
        "no machine marker reaches the caller: {err}"
    );
}

/// The worker's first request must carry the shared worker contract as its
/// system turn. The bug this pins: `system_message` was the memory block
/// alone, so an empty store left a dispatched worker with no system prompt
/// at all and it behaved like a chat partner.
#[tokio::test]
async fn a_worker_turn_sends_the_shared_contract_as_its_system_message() {
    let body = summary_response("canned");
    let (url, shutdown, captured) = spawn_compact_mock_capturing(body);
    let handler = AiHandler::new(
        LlmSession::new(&url, "key", "model", None, None),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(SkillManager::new())),
        MemoryConfig::default(),
        50,
        50,
        None,
        ContextBudgetPolicy::default(),
        false,
    );

    let _ = handler
        .run_worker_turn("probe the workspace", 1, None)
        .await;

    let requests = captured.lock().unwrap().clone();
    let request = requests.first().expect("one worker request");
    let parsed: serde_json::Value = serde_json::from_str(request).expect("request JSON");
    let system = parsed["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .expect("the worker sends a system message");
    let head: String = aish_supervisor::card::WORKER_SYSTEM
        .chars()
        .take(40)
        .collect();
    assert!(
        system.contains(&head),
        "the worker contract must be the system prompt: {system}"
    );
    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
}
