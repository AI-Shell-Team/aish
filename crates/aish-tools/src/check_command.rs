//! A narrowly scoped command tool for the supervisor's verification turn.
//!
//! The rest of the check profile is read-only (`read_file`, `glob`, `grep`),
//! because a checker that edits files could repair the gap it was sent to find.
//! It still needs to do one kind of execution: re-run the test command a worker
//! claims passed, and run read-only `git` inspections for changed files. This
//! tool accepts only a single recognized test or read-only git command, runs it
//! in an explicit working directory, and rejects shell operators so it cannot
//! chain an edit onto a check.

use std::path::Path;
use std::sync::Arc;

use aish_llm::{CancellationToken, LlmSession, Tool, ToolResult};

use crate::bash::BashTool;

/// Tool that runs one test or read-only git command in a requested directory.
pub struct CheckCommandTool {
    cancellation_token: Option<Arc<CancellationToken>>,
}

impl CheckCommandTool {
    pub fn new() -> Self {
        Self {
            cancellation_token: None,
        }
    }

    fn with_token(token: Arc<CancellationToken>) -> Self {
        Self {
            cancellation_token: Some(token),
        }
    }
}

impl Default for CheckCommandTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for CheckCommandTool {
    fn name(&self) -> &str {
        "run_check"
    }

    fn description(&self) -> &str {
        "Run one test or read-only git command in a project directory and return its exit status and output. Only recognized test runners (python -m unittest/pytest, cargo test, go test, npm test, ctest, ...) and read-only git commands (status, diff, log, show) are accepted. No shell chaining, pipelines, redirection, or edits are allowed. Use this to independently verify a worker's test claim and changed-file scope."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "One recognized test command (for example `python3 -m unittest discover -s tests -v`) or read-only git command (for example `git status --short`). No shell operators."
                },
                "cwd": {
                    "type": "string",
                    "description": "Absolute project directory to run the command in."
                },
                "timeout": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 1800,
                    "description": "Optional timeout in seconds; defaults to 300."
                }
            },
            "required": ["command", "cwd"]
        })
    }

    fn prompt(&self) -> &str {
        "Use run_check to independently rerun a test command the report names and to inspect changed files with read-only git commands. Pass the project directory as cwd. Never use it to modify code."
    }

    fn for_sub_session(&self, sub: &LlmSession) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self::with_token(sub.cancellation_token_arc())))
    }

    fn execute(&self, args: serde_json::Value) -> ToolResult {
        let command = match args
            .get("command")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(command) => command,
            None => return ToolResult::error("run_check needs a non-empty command"),
        };
        let cwd = match args
            .get("cwd")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(cwd) => cwd,
            None => return ToolResult::error("run_check needs an absolute cwd"),
        };
        if !Path::new(cwd).is_dir() {
            return ToolResult::error(format!("run_check cwd is not a directory: {cwd}"));
        }
        if !is_check_command(command) {
            return ToolResult::error(
                "run_check only accepts one recognized test or read-only git command without shell operators",
            );
        }
        let timeout = args
            .get("timeout")
            .and_then(|value| value.as_u64())
            .unwrap_or(300)
            .clamp(1, 1800);
        let wrapped = format!("cd -- {} && {command}", shell_quote(cwd));
        let mut bash = BashTool::new();
        if let Some(token) = &self.cancellation_token {
            bash.set_cancellation_token(Arc::clone(token));
        }
        let mut result = bash.execute(serde_json::json!({
            "command": wrapped,
            "timeout": timeout,
        }));
        result.output = format!("cwd: {cwd}\n{}", result.output);
        result
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Whether `command` is one single test or read-only git command.
pub fn is_check_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().any(|ch| {
        matches!(
            ch,
            ';' | '|' | '&' | '>' | '<' | '`' | '$' | '\\' | '#' | '\n' | '\r'
        )
    }) {
        return false;
    }
    let tokens: Vec<&str> = trimmed
        .split_whitespace()
        .map(|token| token.trim_matches(['"', '\'']))
        .filter(|token| !token.is_empty())
        .collect();
    let Some(first) = tokens.first() else {
        return false;
    };
    let base = first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .to_ascii_lowercase();
    let rest = &tokens[1..];
    let first_arg = rest.first().copied().unwrap_or("");
    let second_arg = rest.get(1).copied().unwrap_or("");

    match base.as_str() {
        "python" | "python3" => {
            rest.first() == Some(&"-m")
                && matches!(rest.get(1).copied(), Some("unittest" | "pytest"))
        }
        "pytest" | "py.test" | "rspec" | "ctest" => true,
        "cargo" => first_arg == "test" || (first_arg.starts_with('+') && second_arg == "test"),
        "go" | "npm" | "yarn" | "pnpm" | "bun" | "deno" | "dotnet" => match base.as_str() {
            "npm" => first_arg == "test" || (first_arg == "run" && second_arg == "test"),
            "go" | "yarn" | "pnpm" | "bun" | "deno" | "dotnet" => first_arg == "test",
            _ => false,
        },
        "node" => rest.contains(&"--test"),
        "mvn" | "mvnw" | "gradle" | "gradlew" | "rake" => rest.contains(&"test"),
        "make" => rest
            .iter()
            .any(|arg| matches!(*arg, "test" | "check" | "verify")),
        "bundle" => first_arg == "exec" && matches!(second_arg, "rspec" | "rake"),
        "git" => {
            matches!(
                first_arg,
                "status" | "diff" | "show" | "log" | "rev-parse" | "ls-files" | "grep" | "blame"
            ) && !rest
                .iter()
                .skip(1)
                .any(|arg| *arg == "--output" || arg.starts_with("--output="))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_test_runners_and_read_only_git_checks() {
        for command in [
            "python3 -m unittest discover -s tests -v",
            "python -m pytest -q",
            "cargo test --package aish-shell",
            "cargo +nightly test",
            "go test ./...",
            "npm test",
            "npm run test",
            "pytest -q",
            "ctest --output-on-failure",
            "node --test",
            "git status --short",
            "git diff --stat",
            "git diff -- tests/",
        ] {
            assert!(is_check_command(command), "{command}");
        }
    }

    #[test]
    fn rejects_mutations_and_shell_chaining() {
        for command in [
            "rm -rf /tmp/x",
            "python3 -m unittest; rm -rf x",
            "python3 -m unittest && touch x",
            "python3 -c 'print(1)'",
            "python3 -c 'open(\"marker\",\"w\").write(\"x\")' -m unittest",
            "python3 -u -m unittest",
            "cargo build",
            "cargo test > out.txt",
            "git commit -m x",
            "git push",
            "git diff --output=marker",
            "git diff --output marker",
            "git show --output=marker HEAD",
            "echo hi | cat",
            "",
        ] {
            assert!(!is_check_command(command), "{command}");
        }
    }

    #[test]
    fn executes_a_test_command_in_the_requested_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        std::fs::write(
            dir.path().join("tests/test_ok.py"),
            "import unittest\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1 + 1, 2)\n",
        )
        .unwrap();
        let tool = CheckCommandTool::new();
        let result = tool.execute(serde_json::json!({
            "command": "python3 -m unittest discover -s tests -v",
            "cwd": dir.path().to_string_lossy(),
            "timeout": 30
        }));
        assert!(result.ok, "{}", result.output);
        assert!(result.output.contains("OK"), "{}", result.output);
    }
}
