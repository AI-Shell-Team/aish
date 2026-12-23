use aish_config::ConfigModel;
use aish_context::{
    context_window_hard_min_tokens, context_window_warn_below_tokens,
    effective_reserved_output_tokens, resolve_context_window_tokens, ContextBudgetPolicy,
};

/// Build the effective context budget and compaction policy from user config.
///
/// Shared by the interactive shell and the daemon turn executor so both resolve
/// the same context window, threshold, and full-compaction availability.
pub fn context_budget_policy_from_config(config: &ConfigModel) -> ContextBudgetPolicy {
    let compact = &config.context_auto_compact;
    let model_config_tokens = compact.model_context_windows.get(&config.model).copied();
    let context_window = resolve_context_window_tokens(
        compact.context_window_tokens,
        model_config_tokens,
        config.context_token_budget,
    );
    let mut policy =
        ContextBudgetPolicy::from_optional_budget(None, config.enable_token_estimation);
    policy.enabled = compact.enabled;
    policy.full_compact_enabled = compact.full_compact_enabled;
    policy.context_window_tokens = context_window.tokens;
    policy.context_window_source = context_window.source;
    if let Some(value) = compact.reserved_output_tokens {
        policy.reserved_output_tokens = value;
    }
    if let Some(value) = compact.auto_compact_buffer_tokens {
        policy.auto_compact_buffer_tokens = value;
    }
    if let Some(value) = compact.warning_buffer_tokens {
        policy.warning_buffer_tokens = value;
    }
    if let Some(value) = compact.blocking_buffer_tokens {
        policy.blocking_buffer_tokens = value;
    }
    policy.micro_keep_recent_messages = compact.micro_keep_recent_messages.max(1);
    policy.shell_keep_recent_commands = compact.shell_keep_recent_commands.max(1);
    policy.max_consecutive_failures = compact.max_consecutive_failures.max(1);
    policy.summary_max_tokens = compact.summary_max_tokens.max(256);
    if policy.context_window_tokens < context_window_hard_min_tokens() {
        if policy.full_compact_enabled {
            tracing::warn!(
                model = %config.model,
                context_window_tokens = policy.context_window_tokens,
                source = policy.context_window_source.as_str(),
                hard_min_tokens = context_window_hard_min_tokens(),
                "context window is too small for model-generated full compact; falling back to microcompact-only"
            );
        }
        policy.full_compact_enabled = false;
    } else if policy.context_window_tokens < context_window_warn_below_tokens() {
        tracing::warn!(
            model = %config.model,
            context_window_tokens = policy.context_window_tokens,
            source = policy.context_window_source.as_str(),
            warn_below_tokens = context_window_warn_below_tokens(),
            "context window is small; context compaction may trigger early"
        );
    }
    let thresholds = policy.thresholds();
    tracing::info!(
        model = %config.model,
        context_window_tokens = policy.context_window_tokens,
        context_window_source = policy.context_window_source.as_str(),
        reserved_output_tokens = policy.reserved_output_tokens,
        effective_reserved_output_tokens = effective_reserved_output_tokens(
            policy.context_window_tokens,
            policy.reserved_output_tokens,
        ),
        effective_context_window = thresholds.effective_context_window,
        warning_threshold = thresholds.warning_threshold,
        auto_compact_threshold = thresholds.auto_compact_threshold,
        blocking_threshold = thresholds.blocking_threshold,
        full_compact_enabled = policy.full_compact_enabled,
        "resolved context auto-compact budget"
    );
    policy
}
