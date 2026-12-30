use super::*;

#[test]
fn test_default_config_has_theme() {
    let config = ConfigModel::default();
    assert_eq!(config.theme, "dark");
}

#[test]
fn test_default_tool_arg_preview() {
    let preview = ToolArgPreviewConfig::default();
    assert!(preview.enabled);
    assert_eq!(preview.max_lines, 5);
    assert_eq!(preview.max_chars, 100);
    assert_eq!(preview.max_items, 10);
}

#[test]
fn test_config_deserialize_with_new_fields() {
    let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
temperature: 0.7
prompt_style: "🚀"
theme: light
auto_suggest: true
auto_detect_nl: true
output_language: zh-CN
tool_arg_preview:
  enabled: false
  max_lines: 3
  max_chars: 80
  max_items: 5
"#;
    let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
    assert_eq!(config.model, "gpt-4");
    assert_eq!(config.prompt_style.as_deref(), Some("🚀"));
    assert_eq!(config.theme, "light");
    assert!(config.auto_suggest);
    assert!(config.auto_detect_nl);
    assert_eq!(config.output_language.as_deref(), Some("zh-CN"));
    assert!(!config.tool_arg_preview.enabled);
    assert_eq!(config.tool_arg_preview.max_lines, 3);
    assert_eq!(config.tool_arg_preview.max_chars, 80);
    assert_eq!(config.tool_arg_preview.max_items, 5);
}

#[test]
fn test_temperature_deserialization_preserves_decimal_precision() {
    let config: ConfigModel =
        serde_yaml::from_str("temperature: 0.3").expect("failed to parse YAML");

    assert_eq!(config.temperature, 0.3_f64);
    assert_eq!(config.temperature.to_string(), "0.3");
}

#[test]
fn test_api_protocol_defaults_to_auto_and_round_trips() {
    let config: ConfigModel = serde_yaml::from_str("model: gpt-4\n").unwrap();
    assert_eq!(config.api, ApiProtocol::Auto);
    let yaml = serde_yaml::to_string(&config).unwrap();
    assert!(!yaml.contains("api:"), "yaml was: {yaml}");

    let config: ConfigModel = serde_yaml::from_str("api: google-generative-ai\n").unwrap();
    assert_eq!(config.api, ApiProtocol::GoogleGenerativeAi);
    let yaml = serde_yaml::to_string(&config).unwrap();
    assert!(
        yaml.contains("api: google-generative-ai"),
        "yaml was: {yaml}"
    );
}

#[test]
fn test_reasoning_effort_defaults_to_auto_and_round_trips() {
    let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("failed to parse YAML");
    assert_eq!(config.reasoning_effort, ReasoningEffort::Auto);

    let config: ConfigModel =
        serde_yaml::from_str("reasoning_effort: xhigh").expect("failed to parse xhigh");
    assert_eq!(config.reasoning_effort, ReasoningEffort::XHigh);

    // `auto` is the default: it must not be written back into the file,
    // otherwise every save would add a noisy field to existing configs.
    let yaml = serde_yaml::to_string(&ConfigModel::default()).unwrap();
    assert!(!yaml.contains("reasoning_effort"), "yaml was: {yaml}");

    let mut config = ConfigModel::default();
    config.reasoning_effort = ReasoningEffort::Low;
    let yaml = serde_yaml::to_string(&config).unwrap();
    assert!(yaml.contains("reasoning_effort: low"), "yaml was: {yaml}");
}

#[test]
fn test_config_defaults_without_new_fields() {
    let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
"#;
    let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
    assert_eq!(config.theme, "dark");
    assert!(!config.auto_suggest);
    assert!(!config.auto_detect_nl);
    assert!(config.prompt_style.is_none());
    assert!(config.output_language.is_none());
    assert!(config.tool_arg_preview.enabled);
    assert_eq!(config.tool_arg_preview.max_lines, 5);
    assert_eq!(config.tool_arg_preview.max_chars, 100);
    assert_eq!(config.tool_arg_preview.max_items, 10);
}

#[test]
fn test_new_fields_default_values() {
    let config = ConfigModel::default();
    assert!(config.codex_auth_path.is_none());
    assert!(!config.is_free_key);
    assert!(!config.enable_langfuse);
    assert!(config.approved_ai_commands.is_empty());
    assert_eq!(config.max_llm_messages, 50);
    assert_eq!(config.max_shell_messages, 20);
    assert!(config.context_token_budget.is_none());
    assert!(config.enable_token_estimation);
    assert!(config.context_auto_compact.enabled);
    assert!(config.context_auto_compact.full_compact_enabled);
    assert_eq!(config.context_auto_compact.micro_keep_recent_messages, 6);
    assert_eq!(config.context_auto_compact.shell_keep_recent_commands, 8);
    assert!(config.enable_scripts);
    assert_eq!(config.history_size, 1000);
    assert_eq!(config.terminal_resize_mode, "full");
}

#[test]
fn test_new_fields_deserialize() {
    let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
codex_auth_path: /tmp/auth.json
is_free_key: true
enable_langfuse: true
approved_ai_commands:
  - "ls"
  - "git status"
max_llm_messages: 30
max_shell_messages: 10
context_token_budget: 8000
enable_token_estimation: false
context_auto_compact:
    enabled: true
    full_compact_enabled: false
    context_window_tokens: 32000
    model_context_windows:
      openai/glm-5.1: 128000
    reserved_output_tokens: 4000
    auto_compact_buffer_tokens: 3000
    warning_buffer_tokens: 2000
    blocking_buffer_tokens: 500
    micro_keep_recent_messages: 4
    shell_keep_recent_commands: 3
    max_consecutive_failures: 2
    summary_max_tokens: 1200
enable_scripts: false
history_size: 500
terminal_resize_mode: pty_only
"#;
    let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
    assert_eq!(config.codex_auth_path.as_deref(), Some("/tmp/auth.json"));
    assert!(config.is_free_key);
    assert!(config.enable_langfuse);
    assert_eq!(config.approved_ai_commands, vec!["ls", "git status"]);
    assert_eq!(config.max_llm_messages, 30);
    assert_eq!(config.max_shell_messages, 10);
    assert_eq!(config.context_token_budget, Some(8000));
    assert!(!config.enable_token_estimation);
    assert!(config.context_auto_compact.enabled);
    assert!(!config.context_auto_compact.full_compact_enabled);
    assert_eq!(
        config.context_auto_compact.context_window_tokens,
        Some(32000)
    );
    assert_eq!(
        config
            .context_auto_compact
            .model_context_windows
            .get("openai/glm-5.1"),
        Some(&128000)
    );
    assert_eq!(
        config.context_auto_compact.reserved_output_tokens,
        Some(4000)
    );
    assert_eq!(
        config.context_auto_compact.auto_compact_buffer_tokens,
        Some(3000)
    );
    assert_eq!(
        config.context_auto_compact.warning_buffer_tokens,
        Some(2000)
    );
    assert_eq!(
        config.context_auto_compact.blocking_buffer_tokens,
        Some(500)
    );
    assert_eq!(config.context_auto_compact.micro_keep_recent_messages, 4);
    assert_eq!(config.context_auto_compact.shell_keep_recent_commands, 3);
    assert_eq!(config.context_auto_compact.max_consecutive_failures, 2);
    assert_eq!(config.context_auto_compact.summary_max_tokens, 1200);
    assert!(!config.enable_scripts);
    assert_eq!(config.history_size, 500);
    assert_eq!(config.terminal_resize_mode, "pty_only");
}

#[test]
fn test_new_fields_missing_means_defaults() {
    let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
"#;
    let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
    assert!(config.codex_auth_path.is_none());
    assert!(!config.is_free_key);
    assert!(!config.enable_langfuse);
    assert!(config.approved_ai_commands.is_empty());
    assert_eq!(config.max_llm_messages, 50);
    assert_eq!(config.max_shell_messages, 20);
    assert!(config.context_token_budget.is_none());
    assert!(config.enable_token_estimation);
    assert!(config.context_auto_compact.enabled);
    assert!(config.context_auto_compact.full_compact_enabled);
    assert!(config.context_auto_compact.context_window_tokens.is_none());
    assert!(config.context_auto_compact.model_context_windows.is_empty());
    assert!(config.enable_scripts);
    assert_eq!(config.history_size, 1000);
    assert_eq!(config.terminal_resize_mode, "full");
}

#[test]
fn test_terminal_resize_mode_parse_and_predicates() {
    assert_eq!(TerminalResizeMode::parse("full"), TerminalResizeMode::Full);
    assert_eq!(
        TerminalResizeMode::parse(" PTY_ONLY "),
        TerminalResizeMode::PtyOnly
    );
    assert_eq!(TerminalResizeMode::parse("off"), TerminalResizeMode::Off);
    // Unknown values fall back to the documented default.
    assert_eq!(
        TerminalResizeMode::parse("nonsense"),
        TerminalResizeMode::Full
    );

    assert!(TerminalResizeMode::Full.follows_pty_commands());
    assert!(TerminalResizeMode::PtyOnly.follows_pty_commands());
    assert!(!TerminalResizeMode::Off.follows_pty_commands());
}

#[test]
fn test_context_auto_compact_defaults() {
    let compact = ContextAutoCompactConfig::default();
    assert!(compact.enabled);
    assert!(compact.full_compact_enabled);
    assert!(compact.context_window_tokens.is_none());
    assert!(compact.model_context_windows.is_empty());
    assert_eq!(compact.micro_keep_recent_messages, 6);
    assert_eq!(compact.shell_keep_recent_commands, 8);
    assert_eq!(compact.max_consecutive_failures, 3);
    assert_eq!(compact.summary_max_tokens, 4000);
}

#[test]
fn test_enable_remote_git_prompt_defaults_to_true() {
    let cfg: ConfigModel = serde_yaml::from_str("model: test\n").unwrap();
    assert!(
        cfg.enable_remote_git_prompt,
        "enable_remote_git_prompt must default to true"
    );
}

#[test]
fn test_enable_remote_git_prompt_can_be_disabled() {
    let yaml = "model: test\nenable_remote_git_prompt: false\n";
    let cfg: ConfigModel = serde_yaml::from_str(yaml).unwrap();
    assert!(!cfg.enable_remote_git_prompt);
}

#[test]
fn test_remote_danger_patterns_defaults_nonempty() {
    let cfg = ConfigModel::default();
    assert!(
        !cfg.remote_danger_patterns.is_empty(),
        "must ship sensible defaults"
    );
    // Must catch common prod naming.
    let any_matches = cfg
        .remote_danger_patterns
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .any(|re| re.is_match("prod-web-03"));
    assert!(any_matches, "defaults must match prod-web-03");
}

#[test]
fn test_remote_rich_prompt_defaults_true() {
    assert!(ConfigModel::default().remote_rich_prompt);
}

#[test]
fn test_remote_show_flags_default_true() {
    let cfg = ConfigModel::default();
    assert!(cfg.remote_show_venv);
    assert!(cfg.remote_show_container);
    assert!(cfg.remote_show_kube);
}

#[test]
fn test_remote_danger_patterns_empty_stays_empty() {
    // Explicit empty list must NOT fall back to defaults — it means
    // "disable danger escalation entirely". Locks the serde semantic
    // so future "fixes" don't silently reintroduce fallback behavior.
    let yaml = "model: test\nremote_danger_patterns: []\n";
    let cfg: ConfigModel = serde_yaml::from_str(yaml).expect("parse");
    assert!(
        cfg.remote_danger_patterns.is_empty(),
        "explicit empty must stay empty, no fallback"
    );
}

#[test]
fn test_remote_config_overrides_apply() {
    let yaml = "model: test\nremote_rich_prompt: false\nremote_danger_patterns: ['^my-prod-']\nremote_show_venv: false\nremote_show_container: false\nremote_show_kube: false\n";
    let cfg: ConfigModel = serde_yaml::from_str(yaml).expect("parse");
    assert!(!cfg.remote_rich_prompt);
    assert!(!cfg.remote_show_venv);
    assert!(!cfg.remote_show_container);
    assert!(!cfg.remote_show_kube);
    assert_eq!(cfg.remote_danger_patterns, vec!["^my-prod-".to_string()]);
}

#[test]
fn test_legacy_yaml_without_remote_config_loads() {
    let yaml = "model: test\napi_base: https://x\napi_key: k\n";
    let cfg: ConfigModel = serde_yaml::from_str(yaml).expect("parse");
    assert!(cfg.remote_rich_prompt);
    assert!(!cfg.remote_danger_patterns.is_empty());
}

#[test]
fn test_compile_remote_danger_patterns_skips_invalid() {
    // Valid patterns compile; invalid ones are skipped without panic.
    let patterns = vec![
        "^prod-".to_string(),
        "".to_string(),  // empty skipped silently
        "[".to_string(), // invalid regex skipped with warn
        "-prod\\.".to_string(),
    ];
    let compiled = compile_remote_danger_patterns(&patterns);
    // 2 valid + 1 empty-skipped + 1 invalid-skipped => 2 compiled.
    assert_eq!(
        compiled.len(),
        2,
        "invalid and empty patterns must be skipped"
    );
    assert!(compiled[0].is_match("prod-web-03"));
}

#[test]
fn test_compile_remote_danger_patterns_empty_input() {
    let compiled = compile_remote_danger_patterns(&[]);
    assert!(compiled.is_empty());
}
