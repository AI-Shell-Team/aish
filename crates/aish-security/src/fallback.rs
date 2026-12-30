use crate::decision::RiskLevel;
use crate::policy::{PolicyRule, SecurityPolicy};
use crate::policy_match::{
    match_rule, normalize_command_name, normalize_path, rule_accepts_command,
};
use crate::sudo::{shell_command_segments, strip_sudo_prefix};
use crate::types::MatchedRuleSummary;

const SHELL_WRAPPERS: &[&str] = &["bash", "sh"];
const WRAPPER_OPTIONS: &[&str] = &["-c", "-lc", "-cl"];
const CONTROL_TOKENS: &[&str] = &[";", "&&", "||", "|", "&", "(", ")", "<", ">", ">>", "<<"];
const META_CHARS: &[char] = &['$', '~', '`'];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackRuleAssessment {
    pub level: RiskLevel,
    pub reasons: Vec<String>,
    pub matched_paths: Vec<String>,
    pub matched_rule: MatchedRuleSummary,
    pub primary_rule: PolicyRule,
}

#[derive(Debug, Clone)]
pub struct FallbackRuleEngine {
    policy: SecurityPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCommand {
    command_name: String,
    paths: Vec<String>,
}

impl FallbackRuleEngine {
    pub fn new(policy: SecurityPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &SecurityPolicy {
        &self.policy
    }

    pub fn assess_disabled_command(&self, command: &str) -> Option<FallbackRuleAssessment> {
        self.assess_single_disabled_command(command)
    }

    /// Evaluate the full command and every simple-command segment (including
    /// nested `sh -c` scripts and command substitutions), returning the
    /// highest-risk assessment. Used where a compound sudo command must not
    /// bypass a static high-risk rule.
    pub fn assess_disabled_command_deep(&self, command: &str) -> Option<FallbackRuleAssessment> {
        let mut best = self.assess_single_disabled_command(command);
        for segment in shell_command_segments(command) {
            if segment == command {
                continue;
            }
            let Some(candidate) = self.assess_single_disabled_command(&segment) else {
                continue;
            };
            if best
                .as_ref()
                .is_none_or(|current| risk_rank(candidate.level) > risk_rank(current.level))
            {
                best = Some(candidate);
            }
        }
        best
    }

    fn assess_single_disabled_command(&self, command: &str) -> Option<FallbackRuleAssessment> {
        let parsed = self.parse_policy_command(command)?;

        let mut hits = Vec::new();
        let operation = operation_for_command(&parsed.command_name);
        for path in &parsed.paths {
            if let Some(rule) =
                match_rule(&self.policy, Some(&parsed.command_name), path, operation)
            {
                hits.push((rule, path.clone()));
            }
        }

        if hits.is_empty() {
            return None;
        }

        let level = highest_risk(hits.iter().map(|(rule, _)| rule.risk))?;
        let selected_hits: Vec<(PolicyRule, String)> = hits
            .into_iter()
            .filter(|(rule, _)| rule.risk == level)
            .collect();

        let primary_rule = selected_hits.first()?.0.clone();
        let preview_paths = selected_hits
            .iter()
            .take(3)
            .map(|(_, path)| path.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let mut reasons = vec![format!(
            "policy fallback rule matched for command '{}' with {} {} risk path(s)",
            parsed.command_name,
            selected_hits.len(),
            level.as_str().to_ascii_lowercase()
        )];
        if !preview_paths.is_empty() {
            reasons.push(format!("matched paths: {}", preview_paths));
        }

        Some(FallbackRuleAssessment {
            level,
            reasons,
            matched_paths: selected_hits.iter().map(|(_, path)| path.clone()).collect(),
            matched_rule: MatchedRuleSummary {
                id: primary_rule.rule_id.clone(),
                name: primary_rule.name.clone(),
                pattern: primary_rule.pattern.clone(),
            },
            primary_rule,
        })
    }

    fn parse_policy_command(&self, command: &str) -> Option<ParsedCommand> {
        let stripped = strip_sudo_prefix(command);
        if !stripped.ok {
            return None;
        }

        let mut argv = split_shell_like(&stripped.command)?;
        if argv.is_empty() {
            return None;
        }

        if let Some(wrapper_script) = extract_wrapper_script(&argv) {
            argv = split_simple_script(&wrapper_script)?;
            if argv.is_empty() {
                return None;
            }
        }

        let command_name = normalize_command_name(argv.first()?)?;
        if !self.policy_supports_command(&command_name) {
            return None;
        }

        let paths = extract_paths(&argv);
        if paths.is_empty() {
            return None;
        }

        Some(ParsedCommand {
            command_name,
            paths,
        })
    }

    fn policy_supports_command(&self, command_name: &str) -> bool {
        self.policy
            .rules
            .iter()
            .any(|rule| rule_accepts_command(Some(command_name), rule.command_list.as_ref()))
    }
}

pub(crate) fn extract_policy_command_name(command: &str) -> Option<String> {
    let stripped = strip_sudo_prefix(command);
    if !stripped.ok {
        return None;
    }

    let mut argv = split_shell_like(&stripped.command)?;
    if argv.is_empty() {
        return None;
    }

    if let Some(wrapper_script) = extract_wrapper_script(&argv) {
        argv = split_simple_script(&wrapper_script)?;
        if argv.is_empty() {
            return None;
        }
    }

    normalize_command_name(argv.first()?)
}

fn risk_rank(level: RiskLevel) -> u8 {
    match level {
        RiskLevel::Low => 1,
        RiskLevel::Medium => 2,
        RiskLevel::High => 3,
    }
}

fn highest_risk(levels: impl IntoIterator<Item = RiskLevel>) -> Option<RiskLevel> {
    levels.into_iter().max_by_key(|level| match level {
        RiskLevel::Low => 1,
        RiskLevel::Medium => 2,
        RiskLevel::High => 3,
    })
}

fn extract_wrapper_script(argv: &[String]) -> Option<String> {
    let command_name = normalize_command_name(argv.first()?)?;
    if !SHELL_WRAPPERS.contains(&command_name.as_str()) {
        return None;
    }

    let mut index = 1;
    while index < argv.len() {
        let arg = &argv[index];
        if WRAPPER_OPTIONS.contains(&arg.as_str()) {
            return argv.get(index + 1).cloned();
        }
        index += 1;
    }

    None
}

fn split_shell_like(command: &str) -> Option<Vec<String>> {
    tokenize_shell(command, false)
}

fn split_simple_script(script: &str) -> Option<Vec<String>> {
    let tokens = tokenize_shell(script, true)?;
    if tokens.is_empty()
        || tokens
            .iter()
            .any(|token| CONTROL_TOKENS.contains(&token.as_str()))
    {
        return None;
    }
    Some(tokens)
}

fn tokenize_shell(input: &str, punctuation_as_tokens: bool) -> Option<Vec<String>> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    let mut in_single_quote = false;
    let mut in_double_quote = false;

    while index < chars.len() {
        let ch = chars[index];

        if !in_single_quote && !in_double_quote {
            if ch.is_whitespace() {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                index += 1;
                continue;
            }

            if punctuation_as_tokens {
                if let Some(operator) = read_operator(&chars, index) {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                    index += operator.chars().count();
                    tokens.push(operator);
                    continue;
                }
            }
        }

        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            index += 1;
            continue;
        }

        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            index += 1;
            continue;
        }

        if ch == '\\' && !in_single_quote {
            index += 1;
            let next = chars.get(index)?;
            current.push(*next);
            index += 1;
            continue;
        }

        current.push(ch);
        index += 1;
    }

    if in_single_quote || in_double_quote {
        return None;
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    Some(tokens)
}

fn read_operator(chars: &[char], index: usize) -> Option<String> {
    let ch = *chars.get(index)?;
    match ch {
        '&' | '|' | '>' | '<' => {
            let next = chars.get(index + 1).copied();
            if matches!(
                (ch, next),
                ('&', Some('&')) | ('|', Some('|')) | ('>', Some('>')) | ('<', Some('<'))
            ) {
                return Some([ch, next.expect("checked above")].iter().collect());
            }
            Some(ch.to_string())
        }
        ';' | '(' | ')' => Some(ch.to_string()),
        _ => None,
    }
}

fn extract_paths(argv: &[String]) -> Vec<String> {
    if argv.is_empty() {
        return Vec::new();
    }

    let mut paths = Vec::new();
    let mut options_ended = false;

    for token in argv.iter().skip(1) {
        if !options_ended && token == "--" {
            options_ended = true;
            continue;
        }

        if !options_ended && token.starts_with('-') {
            continue;
        }

        if is_explicit_absolute_path(token) {
            paths.push(normalize_path(token));
        }
    }

    paths
}

fn is_explicit_absolute_path(token: &str) -> bool {
    token.starts_with('/') && !token.chars().any(|ch| META_CHARS.contains(&ch))
}

fn operation_for_command(command_name: &str) -> Option<&'static str> {
    match command_name {
        "rm" | "rmdir" | "unlink" | "shred" => Some("DELETE"),
        // Static fallback cannot reliably know whether an arbitrary command
        // modifies or deletes paths (e.g. `mv`, `find -delete`, wrappers).
        // Skipping the operations filter for those commands keeps fallback
        // fail-closed instead of guessing WRITE and missing DELETE rules.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::FallbackRuleEngine;
    use crate::decision::RiskLevel;
    use crate::policy::{PolicyRule, SecurityPolicy};

    #[test]
    fn matches_simple_delete_command_against_policy_rule() {
        let engine = FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: Some(BTreeSet::from(["rm".to_string()])),
                exclude: None,
                rule_id: Some("H-001".to_string()),
                name: Some("protect etc".to_string()),
                description: None,
                reason: Some("system config is protected".to_string()),
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        });

        let assessment = engine
            .assess_disabled_command("rm -rf /etc")
            .expect("should match");

        assert_eq!(assessment.level, RiskLevel::High);
        assert_eq!(assessment.matched_rule.id.as_deref(), Some("H-001"));
        assert_eq!(assessment.matched_paths, vec!["/etc"]);
    }

    #[test]
    fn matches_shell_wrapper_simple_script() {
        let engine = test_engine();

        let assessment = engine
            .assess_disabled_command("bash -lc 'rm -rf /etc'")
            .expect("should match wrapped script");

        assert_eq!(assessment.level, RiskLevel::High);
        assert_eq!(assessment.matched_paths, vec!["/etc"]);
    }

    #[test]
    fn rejects_complex_shell_control_flow() {
        let engine = test_engine();

        let assessment = engine.assess_disabled_command("bash -lc 'echo ok; rm -rf /etc'");

        assert!(assessment.is_none());
    }

    #[test]
    fn supports_sudo_prefixed_wrapper_commands() {
        let engine = test_engine();

        let assessment = engine
            .assess_disabled_command("sudo -E -u root bash -lc 'rm -rf /etc'")
            .expect("should match sudo wrapper command");

        assert_eq!(assessment.level, RiskLevel::High);
        assert_eq!(assessment.matched_paths, vec!["/etc"]);
    }

    #[test]
    fn matches_policy_command_list_without_hardcoding_rm() {
        let engine = FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/home/**".to_string(),
                risk: RiskLevel::Medium,
                operations: Some(BTreeSet::from(["WRITE".to_string()])),
                command_list: Some(BTreeSet::from(["cp".to_string()])),
                exclude: None,
                rule_id: Some("M-001".to_string()),
                name: Some("protect home".to_string()),
                description: None,
                reason: None,
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        });

        let assessment = engine
            .assess_disabled_command("cp /tmp/a.txt /home/lixin/a.txt")
            .expect("should match cp target path");

        assert_eq!(assessment.level, RiskLevel::Medium);
        assert_eq!(assessment.matched_paths, vec!["/home/lixin/a.txt"]);
    }

    #[test]
    fn preserves_wildcard_absolute_paths() {
        let engine = FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/home/**".to_string(),
                risk: RiskLevel::Medium,
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: Some(BTreeSet::from(["rm".to_string()])),
                exclude: None,
                rule_id: Some("M-002".to_string()),
                name: None,
                description: None,
                reason: None,
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        });

        let assessment = engine
            .assess_disabled_command("rm -rf /home/lixin/testdir/*")
            .expect("should match wildcard path");

        assert_eq!(assessment.level, RiskLevel::Medium);
        assert_eq!(assessment.matched_paths, vec!["/home/lixin/testdir/*"]);
    }

    #[test]
    fn respects_exclude_patterns() {
        let engine = FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: Some(BTreeSet::from(["rm".to_string()])),
                exclude: Some(vec!["/etc/ssl/**".to_string()]),
                rule_id: Some("H-002".to_string()),
                name: None,
                description: None,
                reason: None,
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        });

        let assessment = engine.assess_disabled_command("rm -rf /etc/ssl/private/key.pem");

        assert!(assessment.is_none());
    }

    #[test]
    fn matches_rule_without_command_list() {
        let engine = FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                operations: Some(BTreeSet::from(["WRITE".to_string(), "DELETE".to_string()])),
                command_list: None,
                exclude: None,
                rule_id: Some("H-SEC-001".to_string()),
                name: Some("protect etc".to_string()),
                description: None,
                reason: Some("system config is protected".to_string()),
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        });

        let assessment = engine
            .assess_disabled_command(
                "sudo rm -f /etc/aish/security_policy.yaml && ls -l /etc/aish/",
            )
            .expect("a rule without command_list applies to every command");

        assert_eq!(assessment.level, RiskLevel::High);
        assert_eq!(assessment.matched_rule.id.as_deref(), Some("H-SEC-001"));
        assert!(assessment
            .matched_paths
            .contains(&"/etc/aish/security_policy.yaml".to_string()));
    }

    #[test]
    fn deep_assessment_matches_sudo_after_compound_operator_and_nested_shell() {
        let engine = test_engine();

        for command in [
            "echo hi && sudo rm -rf /etc/aish",
            "echo hi; sudo rm -rf /etc/aish",
            "echo hi | sudo rm -rf /etc/aish",
            "bash -lc 'echo hi && sudo rm -rf /etc/aish'",
        ] {
            let assessment = engine
                .assess_disabled_command_deep(command)
                .unwrap_or_else(|| panic!("expected deep match for: {command}"));
            assert_eq!(assessment.level, RiskLevel::High, "command={command}");
            assert_eq!(
                assessment.matched_paths,
                vec!["/etc/aish"],
                "command={command}"
            );
        }
    }

    #[test]
    fn deep_assessment_does_not_match_quoted_mentions() {
        let engine = test_engine();

        assert!(engine
            .assess_disabled_command_deep("echo 'sudo rm -rf /etc/aish'")
            .is_none());
        assert!(engine
            .assess_disabled_command_deep("git commit -m 'fix sudo rm /etc/aish'")
            .is_none());
    }

    #[test]
    fn normalizes_dot_segments_in_matched_paths() {
        let engine = test_engine();

        let assessment = engine
            .assess_disabled_command("rm -rf /etc/./aish/../aish")
            .expect("should match normalized path");

        assert_eq!(assessment.level, RiskLevel::High);
        assert_eq!(assessment.matched_paths, vec!["/etc/aish"]);
    }

    #[test]
    fn respects_operations_restriction() {
        let engine = FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                operations: Some(BTreeSet::from(["WRITE".to_string()])),
                command_list: Some(BTreeSet::from(["rm".to_string()])),
                exclude: None,
                rule_id: Some("H-WRITE".to_string()),
                name: None,
                description: None,
                reason: None,
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        });

        assert!(engine.assess_disabled_command("rm -rf /etc").is_none());
    }

    #[test]
    fn ambiguous_delete_commands_still_match_delete_rules() {
        let engine = FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: Some(BTreeSet::from(["mv".to_string(), "find".to_string()])),
                exclude: None,
                rule_id: Some("H-DEL".to_string()),
                name: None,
                description: None,
                reason: None,
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        });

        assert!(engine.assess_disabled_command("mv /etc/a /tmp/a").is_some());
        assert!(engine
            .assess_disabled_command("find /etc -name x -delete")
            .is_some());
    }

    fn test_engine() -> FallbackRuleEngine {
        FallbackRuleEngine::new(SecurityPolicy {
            rules: vec![PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: Some(BTreeSet::from(["rm".to_string()])),
                exclude: None,
                rule_id: Some("H-001".to_string()),
                name: Some("protect etc".to_string()),
                description: None,
                reason: None,
                confirm_message: None,
                suggestion: None,
            }],
            ..SecurityPolicy::default()
        })
    }
}
