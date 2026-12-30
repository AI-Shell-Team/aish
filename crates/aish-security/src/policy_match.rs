use std::collections::BTreeSet;
use std::path::{Component, Path};

use crate::policy::{PolicyRule, SecurityPolicy};

/// Normalize a command token to its lowercase basename for policy command
/// matching.
pub(crate) fn normalize_command_name(value: &str) -> Option<String> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }

    let name = Path::new(text)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(text);

    Some(name.to_ascii_lowercase())
}

/// True when a rule's command list is absent/empty or contains the given
/// command name.
pub(crate) fn rule_accepts_command(
    command_name: Option<&str>,
    command_list: Option<&BTreeSet<String>>,
) -> bool {
    let Some(command_list) = command_list else {
        return true;
    };
    if command_list.is_empty() {
        return true;
    }
    let Some(command_name) = command_name else {
        return false;
    };

    command_list.iter().any(|command| {
        normalize_command_name(command)
            .as_ref()
            .is_some_and(|normalized| normalized == command_name)
    })
}

/// Normalize a filesystem path for policy matching: resolve `.` and `..`
/// lexically and always expose a leading `/`.
pub(crate) fn normalize_path(value: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(value).components() {
        match component {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(segment) => parts.push(segment.to_string_lossy().into_owned()),
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().into_owned())
            }
        }
    }

    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; text_chars.len() + 1]; pattern_chars.len() + 1];
    dp[0][0] = true;

    for i in 1..=pattern_chars.len() {
        if pattern_chars[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }

    for i in 1..=pattern_chars.len() {
        for j in 1..=text_chars.len() {
            dp[i][j] = match pattern_chars[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                ch => dp[i - 1][j - 1] && ch == text_chars[j - 1],
            };
        }
    }

    dp[pattern_chars.len()][text_chars.len()]
}

pub(crate) fn path_matches(path: &str, pattern: &str) -> bool {
    if wildcard_match(pattern, path) {
        return true;
    }

    if let Some(prefix) = pattern.strip_suffix("/**") {
        return path == prefix || path.starts_with(&format!("{}/", prefix));
    }

    false
}

/// Find the first policy rule matching the command, path, and filesystem
/// operation. This is the single source of truth for rule matching shared by
/// the static fallback engine and sandbox result assessment.
///
/// `operation` is `None` when the caller cannot determine the concrete
/// filesystem operation from the invocation (for example static fallback for
/// commands such as `mv`/`find`); in that case `operations` does not narrow
/// the match, preserving fail-closed policy behavior.
pub(crate) fn match_rule(
    policy: &SecurityPolicy,
    command_name: Option<&str>,
    path: &str,
    operation: Option<&str>,
) -> Option<PolicyRule> {
    for rule in &policy.rules {
        if !rule_accepts_command(command_name, rule.command_list.as_ref()) {
            continue;
        }
        if !path_matches(path, &rule.pattern) {
            continue;
        }
        if rule
            .exclude
            .as_ref()
            .is_some_and(|patterns| patterns.iter().any(|pattern| path_matches(path, pattern)))
        {
            continue;
        }
        if let Some(operation) = operation {
            if rule
                .operations
                .as_ref()
                .is_some_and(|ops| !ops.contains(operation))
            {
                continue;
            }
        }
        return Some(rule.clone());
    }

    None
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{match_rule, normalize_path, path_matches};
    use crate::decision::RiskLevel;
    use crate::policy::{PolicyRule, SecurityPolicy};

    fn rule(pattern: &str, operations: Option<&[&str]>) -> PolicyRule {
        PolicyRule {
            pattern: pattern.to_string(),
            risk: RiskLevel::High,
            description: None,
            operations: operations.map(|ops| {
                ops.iter()
                    .map(|value| value.to_string())
                    .collect::<BTreeSet<_>>()
            }),
            command_list: Some(BTreeSet::from(["rm".to_string()])),
            exclude: None,
            rule_id: Some("H-001".to_string()),
            name: None,
            reason: None,
            confirm_message: None,
            suggestion: None,
        }
    }

    #[test]
    fn normalize_path_resolves_dot_segments_and_leading_slash() {
        assert_eq!(normalize_path("/etc/./aish"), "/etc/aish");
        assert_eq!(
            normalize_path("/etc/aish/../aish/config.yaml"),
            "/etc/aish/config.yaml"
        );
        assert_eq!(normalize_path("etc/aish"), "/etc/aish");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("/../../etc"), "/etc");
    }

    #[test]
    fn path_matches_glob_and_directory_prefix() {
        assert!(path_matches("/etc/aish/config.yaml", "/etc/**"));
        assert!(path_matches("/etc", "/etc/**"));
        assert!(!path_matches("/etcetera", "/etc/**"));
        assert!(path_matches(
            "/home/lixin/testdir/*",
            "/home/lixin/testdir/*"
        ));
        assert!(path_matches("/tmp/a?.txt", "/tmp/a?.txt"));
        assert!(!path_matches("/tmp/abc.txt", "/tmp/a?.txt"));
    }

    #[test]
    fn match_rule_filters_by_operation() {
        let policy = SecurityPolicy {
            rules: vec![rule("/etc/**", Some(&["DELETE"]))],
            ..SecurityPolicy::default()
        };

        assert!(match_rule(&policy, Some("rm"), "/etc/aish", Some("DELETE")).is_some());
        assert!(match_rule(&policy, Some("rm"), "/etc/aish", Some("WRITE")).is_none());
        assert!(match_rule(&policy, Some("cp"), "/etc/aish", Some("DELETE")).is_none());
        assert!(
            match_rule(&policy, Some("rm"), "/etc/aish", None).is_some(),
            "unknown operation must not narrow the match"
        );
    }

    #[test]
    fn match_rule_skips_excluded_paths() {
        let mut rule = rule("/etc/**", Some(&["DELETE"]));
        rule.exclude = Some(vec!["/etc/ssl/**".to_string()]);
        let policy = SecurityPolicy {
            rules: vec![rule],
            ..SecurityPolicy::default()
        };

        assert!(match_rule(&policy, Some("rm"), "/etc/aish", Some("DELETE")).is_some());
        assert!(match_rule(&policy, Some("rm"), "/etc/ssl/key.pem", Some("DELETE")).is_none());
    }
}
