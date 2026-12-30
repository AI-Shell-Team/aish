use super::*;

pub(super) fn llm_session_from_config(config: &ConfigModel) -> LlmSession {
    let mut session = LlmSession::with_context(
        stream_context_from_config(config),
        Some(config.temperature),
        config.max_tokens,
    );
    session.set_reasoning_effort(config.reasoning_effort);

    // Multi-account quota rotation + model fallback. The top-level api_key is
    // account #0 (the primary); configured api_accounts extend the pool.
    let accounts = rotation_accounts_from_config(config);
    if !config.fallback_models.is_empty() || accounts.len() > 1 {
        let mut policy = aish_llm::RetryPolicy::default();
        policy.revert_on_cooldown = config.fallback_revert_on_cooldown;
        let state = aish_llm::RotationState::new(
            config.model.clone(),
            accounts,
            config.fallback_models.clone(),
            policy,
        );
        if state.is_active() {
            session.set_rotation(state);
        }
    }
    session
}

/// Build the rotation account pool from config. The primary `api_key` is always
/// index 0; each entry in `config.api_accounts` follows. Disabled when the key
/// is empty so rotation skips it instead of wasting an attempt.
pub(super) fn rotation_accounts_from_config(config: &ConfigModel) -> Vec<aish_llm::ApiAccount> {
    let mut accounts = vec![aish_llm::ApiAccount {
        name: PRIMARY_ACCOUNT_NAME.to_string(),
        api_key: config.api_key.clone(),
        api_base: None,
        model: None,
        weight: 1,
        disabled: config.api_key.trim().is_empty(),
    }];
    for acct in &config.api_accounts {
        accounts.push(aish_llm::ApiAccount {
            name: acct.name.clone(),
            api_key: acct.api_key.clone(),
            api_base: acct.api_base.clone(),
            model: acct.model.clone(),
            weight: acct.weight.max(1),
            disabled: acct.disabled,
        });
    }
    accounts
}

/// Reserved name of the synthetic top-level credential in the rotation pool
/// (index 0, built from `config.api_key`). `/accounts add` rejects it
/// case-insensitively, so it can never collide with a user account.
pub(super) const PRIMARY_ACCOUNT_NAME: &str = "primary";

/// One switchable endpoint identity in the `/model` picker: the rotation
/// account it belongs to plus the base URL and key its requests would use.
pub(super) struct EndpointSource {
    pub(super) name: String,
    pub(super) base: String,
    pub(super) key: String,
}

/// Encode a picker item's identity as `model\0base\0account`. NUL keeps the
/// three fields unambiguous (model names and account names cannot contain it
/// and URLs are validated upstream).
pub(super) fn picker_value(model: &str, base: &str, account: &str) -> String {
    format!("{}\u{0}{}\u{0}{}", model, base, account)
}

/// Split a picker value back into its identity triple. Legacy two-field
/// values (`model\0base`, written by earlier versions into `recent_models`)
/// resolve to the primary account.
pub(super) fn parse_picker_value(val: &str) -> Option<(&str, &str, &str)> {
    match val.split('\u{0}').collect::<Vec<_>>()[..] {
        [model, base, account] => Some((model, base, account)),
        [model, base] => Some((model, base, PRIMARY_ACCOUNT_NAME)),
        _ => None,
    }
}

/// Derive a readable account label from an endpoint URL (its host) or, failing
/// a parseable host, the model name. Used when an outgoing primary account is
/// auto-preserved on an endpoint switch.
pub(super) fn account_label(base: &str, model: &str) -> String {
    let host = base
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', ':']).next())
        .filter(|h| !h.is_empty() && h.contains('.'));
    host.map(str::to_string)
        .unwrap_or_else(|| model.to_string())
}

/// Append a numeric suffix so `label` does not collide with an existing
/// account name — the manage panel and delete-by-name path key on `name`.
pub(super) fn unique_account_name(
    accounts: &[aish_config::ApiAccountConfig],
    label: &str,
) -> String {
    if !accounts.iter().any(|a| a.name == label) {
        return label.to_string();
    }
    let mut n = 2;
    loop {
        let candidate = format!("{label}-{n}");
        if !accounts.iter().any(|a| a.name == candidate) {
            return candidate;
        }
        n += 1;
    }
}

#[cfg(test)]
mod account_helpers_tests {
    use super::*;

    #[test]
    fn picker_value_round_trips_triple() {
        let val = picker_value("model-b", "https://api.x.com/v1", "acct-2");
        assert_eq!(
            parse_picker_value(&val),
            Some(("model-b", "https://api.x.com/v1", "acct-2"))
        );
    }

    #[test]
    fn parse_picker_value_resolves_legacy_pair_to_primary() {
        // recent_models entries written before account-aware values carry
        // only model\0base; they must keep resolving instead of being dropped.
        assert_eq!(
            parse_picker_value("model-a\0https://api.x.com/v1"),
            Some(("model-a", "https://api.x.com/v1", PRIMARY_ACCOUNT_NAME))
        );
    }

    #[test]
    fn parse_picker_value_rejects_garbage() {
        assert_eq!(parse_picker_value("no-nul-at-all"), None);
    }

    #[test]
    fn account_label_extracts_dotted_host() {
        assert_eq!(
            account_label("https://api.openai.com/v1", "gpt-4"),
            "api.openai.com"
        );
    }

    #[test]
    fn account_label_falls_back_to_model_for_non_fqdn_or_garbage() {
        // No dot in host → not a usable label.
        assert_eq!(account_label("http://localhost:8080", "llama"), "llama");
        // No scheme/host → model fallback.
        assert_eq!(account_label("not-a-url", "my-model"), "my-model");
        assert_eq!(account_label("", "my-model"), "my-model");
    }

    #[test]
    fn unique_account_name_appends_suffix_only_on_collision() {
        let existing = aish_config::ApiAccountConfig {
            name: "api.openai.com".into(),
            api_key: "k".into(),
            api_base: None,
            model: None,
            weight: 1,
            disabled: false,
        };
        let accts = vec![existing];
        assert_eq!(unique_account_name(&accts, "free"), "free");
        assert_eq!(
            unique_account_name(&accts, "api.openai.com"),
            "api.openai.com-2"
        );
    }
}

pub(super) fn stream_context_from_parts(
    api_base: &str,
    api_key: &str,
    model: &str,
    codex_auth_path: Option<&str>,
    api: aish_core::ApiProtocol,
) -> StreamContext {
    let mut ctx = StreamContext::new(api_base, api_key, model, codex_auth_path.map(PathBuf::from));
    ctx.set_api(api);
    ctx
}

/// Resolve the current user's name via `getuid()` + `getpwuid_r()`.
/// Unlike `$USER`, this cannot be spoofed by setting an environment variable.
/// Falls back to the numeric UID string if the name cannot be resolved.
pub(super) fn current_user_name() -> Option<String> {
    // SAFETY: [Category 8 — FFI] `getuid()` never fails (always returns the
    // real UID of the calling process) and has no side effects.
    let uid = unsafe { libc::getuid() };
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 4096];
    // SAFETY: [Category 8 — FFI] `getpwuid_r` writes into `pwd` and `buffer`;
    // both are valid mutable buffers of the expected sizes.
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        )
    };
    if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() {
        let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
            .to_string_lossy()
            .into_owned();
        Some(name)
    } else {
        // Fallback: numeric UID is still more reliable than $USER
        Some(uid.to_string())
    }
}

#[cfg(test)]
mod context_budget_tests {
    use super::*;

    #[test]
    fn model_context_window_mapping_sets_source() {
        let mut config = ConfigModel::default();
        config.model = "openai/glm-5.1".to_string();
        config.context_token_budget = Some(8_000);
        config
            .context_auto_compact
            .model_context_windows
            .insert(config.model.clone(), 128_000);

        let policy = context_budget_policy_from_config(&config);

        assert_eq!(policy.context_window_tokens, 128_000);
        assert_eq!(
            policy.context_window_source,
            aish_context::ContextWindowSource::ModelConfig
        );
        assert!(policy.full_compact_enabled);
    }

    #[test]
    fn tiny_context_window_disables_model_full_compact() {
        let mut config = ConfigModel::default();
        config.context_auto_compact.context_window_tokens = Some(2_000);
        config.context_auto_compact.full_compact_enabled = true;

        let policy = context_budget_policy_from_config(&config);

        assert_eq!(policy.context_window_tokens, 2_000);
        assert_eq!(
            policy.context_window_source,
            aish_context::ContextWindowSource::AutoCompactOverride
        );
        assert!(!policy.full_compact_enabled);
    }
}
