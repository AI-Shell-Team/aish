use std::collections::HashMap;
use std::sync::LazyLock;

use super::env::{
    basic_env_info, floor_char_boundary, os_info, output_language, uname_info, whoami,
};
use super::AiHandler;

impl AiHandler {
    /// Run read-only failure diagnosis via shell-only `command-diagnose` spawn.
    pub async fn handle_failure_diagnose(
        &mut self,
        command: &str,
        exit_code: i32,
        output: &str,
        cwd: &str,
    ) -> aish_core::Result<FailureDiagnoseParseResult> {
        use aish_llm::{spawn_definition, AgentDefinition, LoopStatus};

        let output_trunc = if output.len() > 4096 {
            &output[..floor_char_boundary(output, 4096)]
        } else {
            output
        };

        let query = format!(
            "Investigate why this command failed and put a diagnose_report JSON in your final message.\n\
             Command: {command}\nExit code: {exit_code}\nCWD: {cwd}"
        );

        let system_prompt =
            self.failure_diagnose_system_prompt(command, exit_code, output_trunc, cwd);
        let def = AgentDefinition::command_diagnose(system_prompt);

        let result = spawn_definition(&self.llm_session, &def, &query, |_sub, _specs| {}).await;

        self.persist_token_usage();

        match result.status {
            LoopStatus::Cancelled => Err(aish_core::AishError::Cancelled),
            LoopStatus::Fatal => Err(aish_core::AishError::Llm(format!(
                "command-diagnose failed: {}",
                result.text
            ))),
            LoopStatus::Complete | LoopStatus::Incomplete => {
                Ok(parse_diagnose_report_response(&result.text))
            }
        }
    }

    fn failure_diagnose_system_prompt(
        &mut self,
        command: &str,
        exit_code: i32,
        output: &str,
        cwd: &str,
    ) -> String {
        let role_prompt = self.prompt_manager.get("role").to_string();
        let mut vars = HashMap::new();
        vars.insert("role_prompt".to_string(), role_prompt);
        vars.insert("uname_info".to_string(), uname_info());
        vars.insert("user_nickname".to_string(), whoami());
        vars.insert("os_info".to_string(), os_info());
        vars.insert("basic_env_info".to_string(), basic_env_info());
        vars.insert("output_language".to_string(), output_language());
        vars.insert("failed_command".to_string(), command.to_string());
        vars.insert("exit_code".to_string(), exit_code.to_string());
        vars.insert("cwd".to_string(), cwd.to_string());
        vars.insert("command_output".to_string(), output.to_string());
        self.prompt_manager.render("failure_diagnose", &vars)
    }

    /// Handle error correction: analyze a failed command and suggest a fix.
    ///
    /// Runs as a read-only `command-diagnose` sub-agent (issue #545): the
    /// correction analysis must never execute side-effecting commands
    /// before the user confirms a fix. The suggested fix is returned to the
    /// caller for display + explicit confirmation; only the user executes it.
    pub async fn handle_error_correction(
        &mut self,
        command: &str,
        exit_code: i32,
        stderr: &str,
    ) -> aish_core::Result<ErrorCorrectionResult> {
        use aish_llm::{spawn_request, AgentDefinition, LoopStatus};

        let prompt = format!(
            "Analyze this failed command and put the corrected-command JSON in your final message.\n\
             Command: {command}\nExit code: {exit_code}\n\n\
             The failed command's output is in the diagnosis prompt; the context \
             messages below contain the shell history."
        );
        let context_messages = self.build_context_messages();
        let system_message = self.error_correction_system_message(exit_code, stderr);
        let def = AgentDefinition::command_diagnose(system_message.unwrap_or_default());
        let mut request = aish_llm::SpawnRequest::new(&def, &prompt);
        request.context_messages = context_messages;

        let result = spawn_request(&self.llm_session, request, |_sub, _specs| {}).await;

        self.persist_token_usage();

        match result.status {
            LoopStatus::Cancelled => Err(aish_core::AishError::Cancelled),
            LoopStatus::Fatal => Err(aish_core::AishError::Llm(format!(
                "error correction failed: {}",
                result.text
            ))),
            LoopStatus::Complete | LoopStatus::Incomplete => {
                Ok(parse_error_correction_response(&result.text))
            }
        }
    }

    /// Build the `cmd_error` system message. `output` is the failed
    /// command's captured output (already redacted by the caller and
    /// truncated here) — script failures never reach the shell context
    /// (`execute_script` only updates `state.last_output`), so the prompt
    /// must carry the evidence itself.
    fn error_correction_system_message(&mut self, exit_code: i32, output: &str) -> Option<String> {
        let output_trunc = if output.len() > 4096 {
            &output[..floor_char_boundary(output, 4096)]
        } else {
            output
        };
        let role_prompt = self.prompt_manager.get("role").to_string();
        let mut vars = HashMap::new();
        vars.insert("role_prompt".to_string(), role_prompt);
        vars.insert("uname_info".to_string(), uname_info());
        vars.insert("user_nickname".to_string(), whoami());
        vars.insert("os_info".to_string(), os_info());
        vars.insert("basic_env_info".to_string(), basic_env_info());
        vars.insert("output_language".to_string(), output_language());
        vars.insert("exit_code".to_string(), exit_code.to_string());
        vars.insert("command_output".to_string(), output_trunc.to_string());
        vars.insert("remote_env_info".to_string(), String::new());
        Some(self.prompt_manager.render("cmd_error", &vars))
    }
}

/// Confidence level in a failure diagnosis report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnoseConfidence {
    High,
    Medium,
    Low,
}

/// Structured failure diagnosis report from the LLM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDiagnoseReport {
    pub root_cause: String,
    pub evidence: Vec<String>,
    pub suggested_fix: Option<String>,
    pub verify_commands: Vec<String>,
    pub risk_notes: Option<String>,
    pub has_alternatives: bool,
    pub confidence: DiagnoseConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    Passed,
    Failed,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyStepResult {
    pub command: String,
    pub output: String,
    pub exit_code: i32,
    pub outcome: VerifyOutcome,
    pub block_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureDiagnoseConclusion {
    Fixed,
    PartialFailure,
    CannotDetermine,
}

/// How the LLM diagnose output was parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnoseParseOutcome {
    /// Structured JSON report.
    Structured,
    /// Plain-text fallback when the model did not return JSON.
    ProseFallback,
    /// JSON-like output that could not be parsed into a report.
    FormatError,
}

/// Parsed failure diagnosis report and parse metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDiagnoseParseResult {
    pub report: FailureDiagnoseReport,
    pub outcome: DiagnoseParseOutcome,
}

/// Parse LLM output into a failure diagnosis report.
pub(crate) fn parse_diagnose_report_response(response: &str) -> FailureDiagnoseParseResult {
    if let Some(json) = extract_diagnose_report_json(response) {
        if let Some(report) = parse_diagnose_report_json(&json) {
            return FailureDiagnoseParseResult {
                report,
                outcome: DiagnoseParseOutcome::Structured,
            };
        }
    }

    let trimmed = response.trim();
    if looks_like_malformed_diagnose_report(trimmed) {
        return FailureDiagnoseParseResult {
            report: empty_diagnose_report(),
            outcome: DiagnoseParseOutcome::FormatError,
        };
    }

    FailureDiagnoseParseResult {
        report: FailureDiagnoseReport {
            root_cause: trimmed.to_string(),
            evidence: vec![],
            suggested_fix: None,
            verify_commands: vec![],
            risk_notes: None,
            has_alternatives: false,
            confidence: DiagnoseConfidence::Low,
        },
        outcome: DiagnoseParseOutcome::ProseFallback,
    }
}

fn empty_diagnose_report() -> FailureDiagnoseReport {
    FailureDiagnoseReport {
        root_cause: String::new(),
        evidence: vec![],
        suggested_fix: None,
        verify_commands: vec![],
        risk_notes: None,
        has_alternatives: false,
        confidence: DiagnoseConfidence::Low,
    }
}

fn looks_like_malformed_diagnose_report(text: &str) -> bool {
    let t = text.trim();
    t.starts_with('{')
        || t.starts_with("```")
        || t.contains("\"root_cause\"")
        || t.contains("\"type\"")
        || t.contains("\"diagnose_report\"")
}

fn extract_diagnose_report_json(response: &str) -> Option<serde_json::Value> {
    let code_block_re = regex::Regex::new(r"(?s)```(?:json)?\s*\n?(.*?)```").unwrap();
    for caps in code_block_re.captures_iter(response) {
        let content = caps.get(1)?.as_str().trim();
        if let Some(json) = diagnose_report_from_parsed_json(content) {
            return Some(json);
        }
    }

    if let Some(json) = extract_json_object_from_text(response) {
        if let Some(report) = diagnose_report_from_value(&json) {
            return Some(report);
        }
    }

    diagnose_report_from_parsed_json(response.trim())
}

fn diagnose_report_from_parsed_json(text: &str) -> Option<serde_json::Value> {
    let json = serde_json::from_str::<serde_json::Value>(text).ok()?;
    diagnose_report_from_value(&json)
}

fn diagnose_report_from_value(json: &serde_json::Value) -> Option<serde_json::Value> {
    if is_diagnose_report_candidate(json) {
        return Some(json.clone());
    }
    if let Some(answer) = json.get("answer").and_then(|v| v.as_str()) {
        return diagnose_report_from_parsed_json(answer.trim());
    }
    None
}

fn is_diagnose_report_candidate(json: &serde_json::Value) -> bool {
    let Some(obj) = json.as_object() else {
        return false;
    };
    match obj.get("type").and_then(|v| v.as_str()) {
        Some("diagnose_report") | None => {}
        Some(_) => return false,
    }
    obj.get("root_cause")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// Brute-force scan: iterate every `{` × `}` combination and return the first
/// slice that parses as a valid JSON object. Used to recover JSON from prose-
/// wrapped or non-fenced model output.
pub(crate) fn extract_json_object_from_text(text: &str) -> Option<serde_json::Value> {
    for (start, _) in text.match_indices('{') {
        let slice = &text[start..];
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(slice) {
            return Some(value);
        }
        for (end, _) in slice.match_indices('}') {
            let candidate = &slice[..=end];
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(candidate) {
                return Some(value);
            }
        }
    }
    None
}

/// Whether `suggested_fix` is safe to offer as confirm-and-execute.
///
/// Must be a single pasteable shell command. Multi-option menus and instructional
/// prose are rejected so Workflow never feeds them to `execute_external_command`.
pub(crate) fn is_auto_executable_suggested_fix(cmd: &str) -> bool {
    static NUMBERED_ITEM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(^|[\s；;。])\d+[\.\)、]\s").expect("numbered-item regex")
    });

    let cmd = cmd.trim();
    if cmd.is_empty() {
        return false;
    }
    if cmd.contains('\n') || cmd.contains('\r') {
        return false;
    }
    if NUMBERED_ITEM.is_match(cmd) {
        return false;
    }

    let lower = cmd.to_ascii_lowercase();
    const PROSE_MARKERS: &[&str] = &[
        "执行以下",
        "以下命令之一",
        "one of the following",
        "choose one of",
        "或者：",
        "或：",
    ];
    if PROSE_MARKERS
        .iter()
        .any(|m| cmd.contains(m) || lower.contains(m))
    {
        return false;
    }
    if (cmd.contains("临时") && cmd.contains("永久"))
        || (lower.contains("temporary") && lower.contains("permanent"))
    {
        return false;
    }
    true
}

/// Offer confirm-execute only for a unique, pasteable suggested fix.
pub(crate) fn should_offer_confirm_execute(
    suggested_fix: Option<&str>,
    has_alternatives: bool,
) -> bool {
    let Some(fix) = suggested_fix.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if has_alternatives {
        return false;
    }
    is_auto_executable_suggested_fix(fix)
}

fn parse_diagnose_report_json(json: &serde_json::Value) -> Option<FailureDiagnoseReport> {
    if !is_diagnose_report_candidate(json) {
        return None;
    }
    let root_cause = json.get("root_cause")?.as_str()?.trim().to_string();
    if root_cause.is_empty() {
        return None;
    }
    let evidence: Vec<String> = json
        .get("evidence")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let suggested_fix = json
        .get("suggested_fix")
        .and_then(|v| {
            if v.is_null() {
                None
            } else {
                v.as_str().map(|s| s.trim().to_string())
            }
        })
        .filter(|s| !s.is_empty());
    let verify_commands: Vec<String> = json
        .get("verify_commands")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let risk_notes = json
        .get("risk_notes")
        .and_then(|v| {
            if v.is_null() {
                None
            } else {
                v.as_str().map(|s| s.trim().to_string())
            }
        })
        .filter(|s| !s.is_empty());
    let has_alternatives = json
        .get("has_alternatives")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let confidence = json
        .get("confidence")
        .and_then(|v| v.as_str())
        .map(parse_diagnose_confidence)
        .unwrap_or(DiagnoseConfidence::Medium);
    Some(FailureDiagnoseReport {
        root_cause,
        evidence,
        suggested_fix,
        verify_commands,
        risk_notes,
        has_alternatives,
        confidence,
    })
}

fn parse_diagnose_confidence(s: &str) -> DiagnoseConfidence {
    match s.to_ascii_lowercase().as_str() {
        "high" => DiagnoseConfidence::High,
        "low" => DiagnoseConfidence::Low,
        _ => DiagnoseConfidence::Medium,
    }
}

/// Map a verification command's exit code and output to pass/fail.
pub(crate) fn verify_outcome_from_execution(exit_code: i32, output: &str) -> VerifyOutcome {
    let effective = aish_pty::exit_code::infer_exit_code_from_output(exit_code, output);
    if effective == 0 {
        VerifyOutcome::Passed
    } else {
        VerifyOutcome::Failed
    }
}

pub(crate) fn effective_verify_exit_code(exit_code: i32, output: &str) -> i32 {
    aish_pty::exit_code::infer_exit_code_from_output(exit_code, output)
}

pub(crate) fn summarize_verification_conclusion(
    steps: &[VerifyStepResult],
) -> FailureDiagnoseConclusion {
    if steps.is_empty() {
        return FailureDiagnoseConclusion::CannotDetermine;
    }
    let mut any_ran = false;
    let mut any_failed = false;
    for step in steps {
        match step.outcome {
            VerifyOutcome::Passed => any_ran = true,
            VerifyOutcome::Failed => {
                any_ran = true;
                any_failed = true;
            }
            VerifyOutcome::Blocked => {}
        }
    }
    if !any_ran {
        FailureDiagnoseConclusion::CannotDetermine
    } else if any_failed {
        FailureDiagnoseConclusion::PartialFailure
    } else {
        FailureDiagnoseConclusion::Fixed
    }
}

/// Print a failure diagnosis report to stdout.
pub(crate) fn print_failure_diagnose_report(result: &FailureDiagnoseParseResult) {
    use aish_i18n::t;
    if result.outcome == DiagnoseParseOutcome::FormatError {
        println!(
            "{}",
            crate::theme::warning(&t("shell.failure_diagnose.parse_format_error"))
        );
        return;
    }
    let report = &result.report;
    println!("{}", t("shell.failure_diagnose.report_title"));
    if result.outcome == DiagnoseParseOutcome::ProseFallback {
        println!(
            "{}",
            crate::theme::warning(&t("shell.failure_diagnose.parse_prose_fallback"))
        );
    }
    println!(
        "{} {}",
        t("shell.failure_diagnose.root_cause"),
        report.root_cause
    );
    println!(
        "{} {}",
        t("shell.failure_diagnose.confidence"),
        match report.confidence {
            DiagnoseConfidence::High => t("shell.failure_diagnose.confidence_high"),
            DiagnoseConfidence::Medium => t("shell.failure_diagnose.confidence_medium"),
            DiagnoseConfidence::Low => t("shell.failure_diagnose.confidence_low"),
        }
    );
    println!("{}", t("shell.failure_diagnose.evidence"));
    if report.evidence.is_empty() {
        println!("  {}", t("shell.failure_diagnose.no_evidence"));
    } else {
        for (i, item) in report.evidence.iter().enumerate() {
            println!("  {}. {}", i + 1, item);
        }
    }
    if let Some(ref fix) = report.suggested_fix {
        println!("{} {}", t("shell.failure_diagnose.suggested_fix"), fix);
    } else {
        println!("{}", t("shell.failure_diagnose.no_suggested_fix"));
    }
    if !report.verify_commands.is_empty() {
        println!("{}", t("shell.failure_diagnose.verify_commands"));
        for cmd in &report.verify_commands {
            println!("  · {}", cmd);
        }
    }
    if let Some(ref notes) = report.risk_notes {
        println!("{} {}", t("shell.failure_diagnose.risk_notes"), notes);
    }
}

/// Format a model/API error from failure diagnosis for display.
pub(crate) fn format_failure_diagnose_error(error: &aish_core::AishError) -> String {
    use aish_i18n::t_with_args;
    let mut args = std::collections::HashMap::new();
    args.insert("error".to_string(), error.to_string());
    t_with_args("shell.failure_diagnose.error", &args)
}

/// Result of error correction analysis from the LLM.
pub struct ErrorCorrectionResult {
    /// The corrected command, if any.
    pub command: Option<String>,
    /// Description of the fix or why no fix is available.
    pub description: Option<String>,
}

/// Parse the LLM response for error correction, preferring JSON format.
/// Falls back to extracting a ```bash code block if JSON parsing fails.
pub(crate) fn parse_error_correction_response(response: &str) -> ErrorCorrectionResult {
    // Strategy: regex extracts the full content between ```...``` fences,
    // then serde_json handles actual JSON parsing. This avoids the fragility
    // of trying to match { brace boundaries } with regex (which breaks on
    // nested braces in string values like "use ${VAR}").
    let code_block_re =
        regex::Regex::new(r"(?s)```(?:json|bash|sh|shell|zsh)?\s*\n(.*?)\n```").unwrap();

    // Phase 1: Try each code block as JSON, then as a raw command.
    for caps in code_block_re.captures_iter(response) {
        let content = caps.get(1).unwrap().as_str().trim();

        // Try parsing as JSON
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(content) {
            if json.get("type").and_then(|v| v.as_str()) == Some("corrected_command") {
                let command = json
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let description = json
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .filter(|s| !s.trim().is_empty());
                return ErrorCorrectionResult {
                    command,
                    description,
                };
            }
        }

        // If not JSON, treat as a raw command (first line only)
        if !content.is_empty() {
            let first_line = content.lines().next().unwrap_or(content).to_string();
            return ErrorCorrectionResult {
                command: Some(first_line),
                description: None,
            };
        }
    }

    // Phase 2: Try parsing the entire response as bare JSON (no fence).
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(response.trim()) {
        if json.get("type").and_then(|v| v.as_str()) == Some("corrected_command") {
            let command = json
                .get("command")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let description = json
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty());
            return ErrorCorrectionResult {
                command,
                description,
            };
        }
    }

    ErrorCorrectionResult {
        command: None,
        description: None,
    }
}
