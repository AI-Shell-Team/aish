mod patterns;
mod scanner;
mod vault;

pub use patterns::{CustomPattern, SecretMatch, SecretPattern, SecretType};
pub use scanner::SecretScanner;
pub use vault::SecretVault;

/// Version tag embedded in exported artifacts so receivers can tell which
/// redaction rule set produced them.
pub const REDACTION_RULES_VERSION: &str = "v1";

/// Marker suffix for a redacted secret type, e.g. `[REDACTED:api_key]`.
pub fn redaction_marker(secret_type: SecretType) -> &'static str {
    match secret_type {
        SecretType::ApiKey => "api_key",
        SecretType::Token => "token",
        SecretType::Password => "password",
        SecretType::Credential => "credential",
    }
}

/// [`redact_secrets`] variant that also reports how many secrets were
/// replaced. Shared by every export path that needs a preview count.
pub fn redact_secrets_with_hits(text: &str, scanner: &SecretScanner) -> (String, usize) {
    let matches = scanner.scan(text);
    if matches.is_empty() {
        return (text.to_string(), 0);
    }
    let mut result = String::with_capacity(text.len());
    let mut last_end = 0;
    for m in &matches {
        result.push_str(&text[last_end..m.start]);
        result.push_str(&format!("[REDACTED:{}]", redaction_marker(m.secret_type)));
        last_end = m.end;
    }
    result.push_str(&text[last_end..]);
    (result, matches.len())
}

/// Replace all detected secrets in `text` with `[REDACTED:type]` markers.
pub fn redact_secrets(text: &str, scanner: &SecretScanner) -> String {
    redact_secrets_with_hits(text, scanner).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_replaces_openai_key() {
        let scanner = SecretScanner::new(&[]);
        let input = "export OPENAI_API_KEY=sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let redacted = redact_secrets(input, &scanner);
        assert!(redacted.contains("[REDACTED:"));
        assert!(!redacted.contains("sk-aaaa"));
    }

    #[test]
    fn redact_preserves_clean_text() {
        let scanner = SecretScanner::new(&[]);
        let input = "ls -la /tmp";
        assert_eq!(redact_secrets(input, &scanner), input);
    }

    #[test]
    fn redact_replaces_anthropic_ah_uuid_and_password_with_typed_markers() {
        let anthropic =
            "sk-ant-api03-t7HRTp4ltd1w68102qn8aQsCmp8IdjWsl-RPKBycx77t47B25GsuWAxnAzKkJUZp66jda0oz221112dsad";
        let ah = "ah-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let uuid = "7f3a1c2d-4b5e-4f60-8a1b-2c3d4e5f6a7b";
        let scanner = SecretScanner::new(&[]);
        let input = format!(
            "providers:\n\
               aitest:\n\
                 apiKey: {uuid}\n\
               deepin:\n\
                 apiKey: {ah}\n\
               mirror:\n\
                 apiKey: {anthropic}\n\
               database_url: postgres://admin:s3cret@db.example.com:5432/app\n\
               session_id: 11111111-2222-4333-8444-555555555555\n\
               device: /dev/disk/by-uuid/11111111-2222-4333-8444-555555555555\n\
               region: east-1\n\
             log_level: info"
        );
        let matches = scanner.scan(&input);
        let found: Vec<(&str, SecretType)> = matches
            .iter()
            .map(|m| (m.pattern_name.as_str(), m.secret_type))
            .collect();
        assert_eq!(
            found,
            vec![
                ("Credential UUID", SecretType::Credential),
                ("AH API Key", SecretType::ApiKey),
                ("Anthropic API Key", SecretType::ApiKey),
                ("URL Embedded Password", SecretType::Password),
            ]
        );
        for (sample, m) in [
            (uuid, &matches[0]),
            (ah, &matches[1]),
            (anthropic, &matches[2]),
        ] {
            assert_eq!(&input[m.start..m.end], sample);
        }
        let (redacted, hits) = redact_secrets_with_hits(&input, &scanner);
        assert_eq!(hits, 4);
        for sample in [anthropic, ah, uuid, "s3cret"] {
            assert!(!redacted.contains(sample), "leaked {sample} in: {redacted}");
        }
        assert!(redacted.contains("apiKey: [REDACTED:credential]"));
        assert_eq!(redacted.matches("apiKey: [REDACTED:api_key]").count(), 2);
        assert!(redacted.contains("[REDACTED:password]"));
        assert!(redacted.contains("session_id: 11111111-2222-4333-8444-555555555555"));
        assert!(redacted.contains("device: /dev/disk/by-uuid/11111111-2222-4333-8444-555555555555"));
        assert!(redacted.contains("region: east-1"));
        assert!(redacted.contains("log_level: info"));
    }

    #[test]
    fn uuid_in_ordinary_log_text_is_not_redacted_without_credential_context() {
        let scanner = SecretScanner::new(&[]);
        let input = "session 11111111-2222-4333-8444-555555555555 device /dev/disk/by-uuid/11111111-2222-4333-8444-555555555555";
        assert!(scanner.scan(input).is_empty());
        assert_eq!(redact_secrets(input, &scanner), input);
    }

    #[test]
    fn credential_uuid_keeps_json_key_and_quotes() {
        let scanner = SecretScanner::new(&[]);
        let input = r#"{"apiKey":"7f3a1c2d-4b5e-4f60-8a1b-2c3d4e5f6a7b"}"#;
        let redacted = redact_secrets(input, &scanner);
        assert_eq!(redacted, r#"{"apiKey":"[REDACTED:credential]"}"#);
    }
}
