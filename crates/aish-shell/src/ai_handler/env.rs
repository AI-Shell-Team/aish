//! Environment and prompt-variable helpers for the AI handler.

/// Get the current username.
pub(crate) fn whoami() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".to_string())
}

/// Get OS information string.
pub(crate) fn os_info() -> String {
    format!(
        "{} {} ({})",
        sysinfo::System::name().unwrap_or_default(),
        sysinfo::System::os_version().unwrap_or_default(),
        std::env::consts::ARCH
    )
}

/// Find the nearest valid UTF-8 char boundary at or before `i`.
/// Prevents panics from slicing multi-byte characters.
pub(super) fn floor_char_boundary(s: &str, i: usize) -> usize {
    if i >= s.len() {
        s.len()
    } else {
        let mut j = i;
        while !s.is_char_boundary(j) {
            j -= 1;
        }
        j
    }
}

/// Get current working directory.
pub(super) fn cwd() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "/".to_string())
}

/// Build the temporal context from a given local timestamp.
///
/// Generic over the time zone: the real path passes `DateTime<Local>`
/// (via `temporal_context()`), tests pass a `DateTime<FixedOffset>` so
/// assertions never depend on the runner's TZ (CI runs in UTC). Pure
/// function of its argument; time is truncated to minute granularity so
/// two calls within the same minute render byte-identical env blocks
/// (the caller dedupes on that) and blocks cannot accumulate one per
/// turn. A missing IANA name degrades to `None` which the prompt layer
/// renders as an explicit unknown; the UTC offset is still shown.
pub(super) fn temporal_context_at<Z>(now: chrono::DateTime<Z>) -> aish_prompts::TemporalContext
where
    Z: chrono::TimeZone,
    Z::Offset: std::fmt::Display,
{
    let offset = now.format("%:z").to_string();
    aish_prompts::TemporalContext {
        local_date: now.format("%Y-%m-%d").to_string(),
        local_time: now.format("%H:%M").to_string(),
        tz_name: iana_time_zone::get_timezone().ok(),
        utc_offset: format!("UTC{}", offset),
        utc_time: now
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%MZ")
            .to_string(),
    }
}

/// Read the system clock and build the current temporal context.
pub(super) fn temporal_context() -> aish_prompts::TemporalContext {
    temporal_context_at(chrono::Local::now())
}

/// Get uname info (kernel version, architecture, etc.).
/// Result is cached for the process lifetime since it doesn't change.
pub(crate) fn uname_info() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            std::process::Command::new("uname")
                .arg("-a")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|| "unknown".to_string())
        })
        .clone()
}

/// Get basic environment info (package managers, etc.).
/// Result is cached for the process lifetime since it doesn't change.
pub(crate) fn basic_env_info() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut parts = Vec::new();
            for (cmd, label) in [
                (["apt", "--version"].as_slice(), "APT"),
                (["dnf", "--version"].as_slice(), "DNF"),
                (["pacman", "--version"].as_slice(), "Pacman"),
                (["zypper", "--version"].as_slice(), "Zypper"),
            ] {
                if let Ok(output) = std::process::Command::new(cmd[0]).args(&cmd[1..]).output() {
                    if output.status.success() {
                        let ver = String::from_utf8_lossy(&output.stdout);
                        if let Some(line) = ver.lines().next() {
                            parts.push(format!("{}: {}", label, line));
                        }
                    }
                }
            }
            parts.join("\n")
        })
        .clone()
}

/// Process-wide override for the AI output language, sourced from
/// `config.output_language`. When `Some(non-empty)`, it takes precedence
/// over the LANG-derived default. Set once at startup.
static OUTPUT_LANG_OVERRIDE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Install a config-driven override for the AI response language.
/// Pass `None` to fall back to the locale-derived default.
pub(crate) fn set_output_language_override(lang: Option<String>) {
    let _ = OUTPUT_LANG_OVERRIDE.set(lang);
}

/// Map a locale/language code to a friendly name the model understands.
fn friendly_language_name(code: &str) -> String {
    let lower = code.to_lowercase();
    let primary = lower.split(['_', '-']).next().unwrap_or("");
    match primary {
        "zh" => "Chinese".to_string(),
        "ja" => "Japanese".to_string(),
        "ko" => "Korean".to_string(),
        "fr" => "French".to_string(),
        "de" => "German".to_string(),
        "es" => "Spanish".to_string(),
        "ru" => "Russian".to_string(),
        // English or anything unrecognized: return as-is (models handle
        // codes like "en-US", "pt-BR" fine).
        _ => code.to_string(),
    }
}

/// Get output language for AI responses.
/// Honors `config.output_language` when set; otherwise derives from `LANG`.
/// Result is cached for the process lifetime since it doesn't change.
pub(crate) fn output_language() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            if let Some(Some(lang)) = OUTPUT_LANG_OVERRIDE.get() {
                if !lang.is_empty() {
                    return friendly_language_name(lang);
                }
            }
            let locale = std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".to_string());
            let lang = locale.split('.').next().unwrap_or("en");
            friendly_language_name(lang)
        })
        .clone()
}
