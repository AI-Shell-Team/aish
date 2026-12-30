use super::*;

/// Legacy ReAct sub-sessions tagged events with `source=react_agent`.
/// Kept so leftover events (if any) do not break the main thinking spinner.
pub(super) fn react_agent_llm_event(event: &LlmEvent) -> bool {
    event
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("source"))
        .and_then(|value| value.as_str())
        == Some("react_agent")
}

pub(super) fn context_compaction_notice(event: &LlmEvent) -> Option<String> {
    let changed = event
        .data
        .get("changed")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if !changed {
        return None;
    }

    Some(t("shell.compaction.completed"))
}

pub(super) fn inline_completion_supported_for(
    config: &ConfigModel,
    model: &str,
    api_base: &str,
    api_key: &str,
) -> bool {
    if api_key.trim().is_empty() {
        return false;
    }
    let mut ctx = aish_llm::StreamContext::new(api_base, api_key, model, None);
    ctx.set_api(config.api);
    ctx.resolve_dialect() == aish_llm::ApiDialect::OpenAiCompletions
}

pub(super) fn inline_completion_supported(config: &ConfigModel) -> bool {
    inline_completion_supported_for(config, &config.model, &config.api_base, &config.api_key)
}

pub(super) fn stream_context_from_config(config: &ConfigModel) -> StreamContext {
    let mut ctx = StreamContext::new(
        &config.api_base,
        &config.api_key,
        &config.model,
        config.codex_auth_path.as_ref().map(PathBuf::from),
    );
    ctx.set_api(config.api);
    ctx
}

// --- /setting panel helpers (see settings_panel module) --------------------

pub(super) fn setting_label(def: &crate::settings_panel::SettingDef) -> String {
    t(&format!("shell.setting.k.{}.label", def.key.name()))
}

pub(super) fn setting_desc(def: &crate::settings_panel::SettingDef) -> String {
    t(&format!("shell.setting.k.{}.desc", def.key.name()))
}

/// Human-readable current value for the setting-list row.
pub(super) fn setting_display_current(
    cfg: &ConfigModel,
    def: &crate::settings_panel::SettingDef,
    raw: &str,
) -> String {
    use crate::settings_panel::{SettingKey, SettingKind};
    match def.kind {
        SettingKind::Bool => {
            let label = if raw == "true" {
                t("shell.setting.on")
            } else {
                t("shell.setting.off")
            };
            // For skill_auto_search, append the configured registry names
            // so the user can see which sources are active at a glance.
            if def.key == SettingKey::SkillAutoSearch {
                let names: Vec<&str> = cfg
                    .skills
                    .registries
                    .iter()
                    .filter(|r| r.enabled)
                    .map(|r| r.name.as_str())
                    .collect();
                if !names.is_empty() {
                    return format!("{} · [{}]", label, names.join(", "));
                }
            }
            label
        }
        SettingKind::Secret => {
            if raw.is_empty() {
                t("shell.setting.not_set")
            } else {
                mask_secret(&raw)
            }
        }
        _ => {
            // SkillRegistries: show count and names as a summary.
            if def.key == SettingKey::SkillRegistries {
                let enabled: Vec<&str> = cfg
                    .skills
                    .registries
                    .iter()
                    .filter(|r| r.enabled)
                    .map(|r| r.name.as_str())
                    .collect();
                let disabled: Vec<&str> = cfg
                    .skills
                    .registries
                    .iter()
                    .filter(|r| !r.enabled)
                    .map(|r| r.name.as_str())
                    .collect();
                let mut parts = Vec::new();
                if !enabled.is_empty() {
                    parts.push(format!("[ON]  {}", enabled.join(", ")));
                }
                if !disabled.is_empty() {
                    parts.push(format!("[OFF] {}", disabled.join(", ")));
                }
                if parts.is_empty() {
                    return "(none)".to_string();
                }
                return parts.join(" · ");
            }
            if raw.is_empty() {
                t("shell.setting.not_set")
            } else {
                raw.to_string()
            }
        }
    }
}

/// Mask a secret, keeping the first 2 and last 2 chars; fully masked when short.
pub(super) fn mask_secret(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    if n <= 8 {
        return "*".repeat(n.max(4));
    }
    let head: String = chars[..2].iter().collect();
    let tail: String = chars[n - 2..].iter().collect();
    format!("{head}{}{tail}", "*".repeat(n - 4))
}

/// Accent color per setting category — used by the chips and row icons in
/// the new `/setting` panel.
pub(super) fn category_color_for(
    c: crate::settings_panel::SettingCategory,
) -> ratatui::style::Color {
    use crate::settings_panel::SettingCategory;
    use ratatui::style::Color;
    match c {
        SettingCategory::Model => Color::Cyan,
        SettingCategory::Appearance => Color::Magenta,
        SettingCategory::Ai => Color::LightGreen,
        SettingCategory::Security => Color::LightRed,
        SettingCategory::Context => Color::LightBlue,
        SettingCategory::Remote => Color::LightMagenta,
        SettingCategory::Advanced => Color::Gray,
    }
}

/// Free-text/number editor for a single setting value.
///
/// Uses a cliclack input (prefilled with `current` for direct in-place editing)
/// for text/number fields, and a masked password input for secrets. Returns
/// the trimmed value, or `None` when the user cancels (Esc / Ctrl+C).
pub(super) fn prompt_edit_value(
    label: &str,
    desc: &str,
    current: &str,
    secret: bool,
) -> Option<String> {
    let _guard = aish_tools::bash::acquire_interactive_input_guard();
    let prompt = if desc.is_empty() {
        label.to_string()
    } else {
        format!("{label}\n{}", theme::faint(desc))
    };
    if secret {
        let result: std::io::Result<String> = cliclack::password(&prompt).mask('•').interact();
        match result {
            Ok(v) => Some(v.trim().to_string()),
            Err(_) => None,
        }
    } else {
        let mut input = cliclack::input(&prompt);
        if !current.is_empty() {
            input = input.default_input(current);
        }
        let result: std::io::Result<String> = input.interact();
        match result {
            Ok(v) => Some(v.trim().to_string()),
            Err(_) => None,
        }
    }
}

/// Like [`prompt_edit_value`], but accepts an empty answer.
///
/// `/mcp add` asks for a few optional fields (extra arguments, an API token);
/// cliclack's input is required by default, which would trap the wizard on an
/// empty `<Enter>`.
pub(super) fn prompt_edit_optional(label: &str, desc: &str) -> Option<String> {
    let _guard = aish_tools::bash::acquire_interactive_input_guard();
    let prompt = if desc.is_empty() {
        label.to_string()
    } else {
        format!("{label}\n{}", theme::faint(desc))
    };
    let result: std::io::Result<String> = cliclack::input(&prompt).required(false).interact();
    match result {
        Ok(value) => Some(value.trim().to_string()),
        Err(_) => None,
    }
}
