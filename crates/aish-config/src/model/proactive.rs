use serde::{Deserialize, Serialize};

/// Whether proactive supervisor behavior is off, simulated, or live
/// (`supervisor.proactive.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorProactiveMode {
    /// Only the existing reactive behavior.
    Legacy,
    /// Evaluate proactively but never raise user-visible actions.
    Shadow,
    /// Evaluate proactively and act within the configured depth limits.
    #[default]
    Active,
}

impl SupervisorProactiveMode {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            SupervisorProactiveMode::Legacy => "legacy",
            SupervisorProactiveMode::Shadow => "shadow",
            SupervisorProactiveMode::Active => "active",
        }
    }
}

impl std::str::FromStr for SupervisorProactiveMode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "legacy" => Ok(SupervisorProactiveMode::Legacy),
            "shadow" => Ok(SupervisorProactiveMode::Shadow),
            "active" => Ok(SupervisorProactiveMode::Active),
            other => Err(format!(
                "unknown supervisor proactive mode: {other} (legacy|shadow|active)"
            )),
        }
    }
}

/// How far a proactive category may escalate (`supervisor.proactive.categories.*.max_depth`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorProactiveDepth {
    /// Record observations only. Default.
    #[default]
    Observe,
    /// Send notifications.
    Notify,
    /// Ask a person before acting.
    Ask,
    /// Act automatically within the configured limits.
    Act,
}

impl SupervisorProactiveDepth {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            SupervisorProactiveDepth::Observe => "observe",
            SupervisorProactiveDepth::Notify => "notify",
            SupervisorProactiveDepth::Ask => "ask",
            SupervisorProactiveDepth::Act => "act",
        }
    }
}

impl std::str::FromStr for SupervisorProactiveDepth {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "observe" => Ok(SupervisorProactiveDepth::Observe),
            "notify" => Ok(SupervisorProactiveDepth::Notify),
            "ask" => Ok(SupervisorProactiveDepth::Ask),
            "act" => Ok(SupervisorProactiveDepth::Act),
            other => Err(format!(
                "unknown supervisor proactive depth: {other} (observe|notify|ask|act)"
            )),
        }
    }
}

/// Limits for one proactive category (`supervisor.proactive.categories.*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorProactiveCategoryConfig {
    /// Whether this category is evaluated at all. Default: false.
    pub enabled: bool,
    /// Maximum escalation depth for this category.
    pub max_depth: SupervisorProactiveDepth,
    /// Minimum seconds between two actions in this category.
    pub cooldown_secs: u64,
    /// Maximum actions per hour.
    pub hourly_cap: u32,
    /// Maximum actions per day.
    pub daily_cap: u32,
    /// Whether this category may open tickets on its own.
    pub allow_auto_ticket: bool,
}

impl Default for SupervisorProactiveCategoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_depth: SupervisorProactiveDepth::Notify,
            cooldown_secs: 300,
            hourly_cap: 4,
            daily_cap: 20,
            allow_auto_ticket: false,
        }
    }
}

/// Per-category proactive configuration (`supervisor.proactive.categories`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SupervisorProactiveCategories {
    /// Watching signals for anomalies.
    pub watch: SupervisorProactiveCategoryConfig,
    /// Exploring the workspace for opportunities.
    pub explore: SupervisorProactiveCategoryConfig,
    /// Scheduled/timer-triggered work.
    pub timer: SupervisorProactiveCategoryConfig,
    /// Reviewing completed or stalled work.
    pub review: SupervisorProactiveCategoryConfig,
}

impl<'de> Deserialize<'de> for SupervisorProactiveCategories {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// Partial category map: absent fields inherit the category's own defaults.
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct CategoryPatch {
            enabled: Option<bool>,
            max_depth: Option<SupervisorProactiveDepth>,
            cooldown_secs: Option<u64>,
            hourly_cap: Option<u32>,
            daily_cap: Option<u32>,
            allow_auto_ticket: Option<bool>,
        }

        impl CategoryPatch {
            fn apply(
                self,
                mut base: SupervisorProactiveCategoryConfig,
            ) -> SupervisorProactiveCategoryConfig {
                if let Some(enabled) = self.enabled {
                    base.enabled = enabled;
                }
                if let Some(max_depth) = self.max_depth {
                    base.max_depth = max_depth;
                }
                if let Some(cooldown_secs) = self.cooldown_secs {
                    base.cooldown_secs = cooldown_secs;
                }
                if let Some(hourly_cap) = self.hourly_cap {
                    base.hourly_cap = hourly_cap;
                }
                if let Some(daily_cap) = self.daily_cap {
                    base.daily_cap = daily_cap;
                }
                if let Some(allow_auto_ticket) = self.allow_auto_ticket {
                    base.allow_auto_ticket = allow_auto_ticket;
                }
                base
            }
        }

        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct RawCategories {
            watch: CategoryPatch,
            explore: CategoryPatch,
            timer: CategoryPatch,
            review: CategoryPatch,
        }

        let raw = RawCategories::deserialize(deserializer)?;
        let defaults = Self::default();
        Ok(Self {
            watch: raw.watch.apply(defaults.watch),
            explore: raw.explore.apply(defaults.explore),
            timer: raw.timer.apply(defaults.timer),
            review: raw.review.apply(defaults.review),
        })
    }
}

impl Default for SupervisorProactiveCategories {
    fn default() -> Self {
        Self {
            watch: SupervisorProactiveCategoryConfig {
                enabled: true,
                max_depth: SupervisorProactiveDepth::Notify,
                ..SupervisorProactiveCategoryConfig::default()
            },
            explore: SupervisorProactiveCategoryConfig {
                max_depth: SupervisorProactiveDepth::Ask,
                ..SupervisorProactiveCategoryConfig::default()
            },
            timer: SupervisorProactiveCategoryConfig {
                enabled: true,
                max_depth: SupervisorProactiveDepth::Notify,
                ..SupervisorProactiveCategoryConfig::default()
            },
            review: SupervisorProactiveCategoryConfig {
                max_depth: SupervisorProactiveDepth::Observe,
                ..SupervisorProactiveCategoryConfig::default()
            },
        }
    }
}

/// Quiet-hours window during which proactive actions are suppressed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorQuietHours {
    /// Window start, `HH:MM`. Default: `22:00`.
    pub start: String,
    /// Window end, `HH:MM`. Default: `08:00`.
    pub end: String,
    /// Timezone name or `local`. Default: `local`.
    pub timezone: String,
}

impl Default for SupervisorQuietHours {
    fn default() -> Self {
        Self {
            start: "22:00".to_string(),
            end: "08:00".to_string(),
            timezone: "local".to_string(),
        }
    }
}

/// Slow-judge model settings for proactive evaluation (`supervisor.proactive.slow_judge`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorSlowJudgeConfig {
    /// Whether the slow judge runs. Default: true.
    pub enabled: bool,
    /// Maximum judge calls per hour. Default: 10.
    pub budget_per_hour: u32,
    /// Sampling temperature. Default: 0.2.
    pub temperature: f64,
    /// Maximum output tokens per judge call. Default: 4096.
    pub max_tokens: u32,
}

impl Default for SupervisorSlowJudgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            budget_per_hour: 10,
            temperature: 0.2,
            max_tokens: 4096,
        }
    }
}

/// Proactive supervisor settings (`supervisor.proactive`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorProactiveConfig {
    /// Off, shadow, or active. Default: active.
    pub mode: SupervisorProactiveMode,
    /// Maximum proactive cards open at once. Default: 1.
    pub max_open_cards: usize,
    /// Optional quiet-hours window. Default: none.
    pub quiet_hours: Option<SupervisorQuietHours>,
    /// Per-category limits.
    pub categories: SupervisorProactiveCategories,
    /// Slow-judge model settings.
    pub slow_judge: SupervisorSlowJudgeConfig,
    /// When non-zero, proactive notices wait this many seconds and arrive as
    /// one digest instead of separate lines. Default: 0 (immediate).
    pub digest_window_secs: u64,
    /// Most pending notices before a digest flushes early. Default: 8.
    pub digest_max_items: usize,
}

impl Default for SupervisorProactiveConfig {
    fn default() -> Self {
        Self {
            mode: SupervisorProactiveMode::Active,
            max_open_cards: 1,
            quiet_hours: None,
            categories: SupervisorProactiveCategories::default(),
            slow_judge: SupervisorSlowJudgeConfig::default(),
            digest_window_secs: 0,
            digest_max_items: 8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ConfigModel;

    #[test]
    fn proactive_defaults_to_active_self_decision_for_old_config() {
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old config parses");
        assert_eq!(
            config.supervisor.proactive.mode,
            SupervisorProactiveMode::Active
        );
        assert_eq!(config.supervisor.proactive.max_open_cards, 1);
        assert!(config.supervisor.proactive.quiet_hours.is_none());
        assert!(
            config.supervisor.proactive.categories.watch.enabled,
            "watch self-decision is on by default"
        );
        assert!(
            config.supervisor.proactive.categories.timer.enabled,
            "timer self-decision is on by default"
        );
        assert!(
            !config.supervisor.proactive.categories.explore.enabled,
            "other categories stay opt-in"
        );
        assert_eq!(
            config.supervisor.proactive.categories.watch.max_depth,
            SupervisorProactiveDepth::Notify
        );
        assert_eq!(
            config.supervisor.proactive.categories.explore.max_depth,
            SupervisorProactiveDepth::Ask
        );
        assert_eq!(
            config.supervisor.proactive.categories.timer.max_depth,
            SupervisorProactiveDepth::Notify
        );
        assert_eq!(
            config.supervisor.proactive.categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
        assert_eq!(
            config.supervisor.proactive.categories.watch.cooldown_secs,
            300
        );
        assert_eq!(config.supervisor.proactive.categories.watch.hourly_cap, 4);
        assert_eq!(config.supervisor.proactive.categories.watch.daily_cap, 20);
        assert!(
            !config
                .supervisor
                .proactive
                .categories
                .watch
                .allow_auto_ticket
        );
        assert!(config.supervisor.proactive.slow_judge.enabled);
        assert_eq!(config.supervisor.proactive.slow_judge.budget_per_hour, 10);
        assert_eq!(config.supervisor.proactive.slow_judge.temperature, 0.2);
        assert_eq!(config.supervisor.proactive.slow_judge.max_tokens, 4096);
    }

    #[test]
    fn proactive_old_config_without_proactive_section_keeps_defaults() {
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old config parses");
        assert_eq!(
            config.supervisor.proactive.mode,
            SupervisorProactiveMode::Active
        );
        assert!(config.supervisor.proactive.categories.watch.enabled);
        assert!(config.supervisor.proactive.categories.timer.enabled);
        assert!(!config.supervisor.proactive.categories.explore.enabled);
    }

    #[test]
    fn proactive_partial_watch_category_inherits_category_defaults() {
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  proactive:\n    categories:\n      watch:\n        max_depth: notify\n",
        )
        .expect("partial watch YAML parses");
        let watch = &config.supervisor.proactive.categories.watch;
        assert!(watch.enabled, "watch defaults to enabled");
        assert_eq!(watch.max_depth, SupervisorProactiveDepth::Notify);
        assert_eq!(watch.cooldown_secs, 300);
        assert_eq!(watch.hourly_cap, 4);
        assert_eq!(watch.daily_cap, 20);
        assert!(!watch.allow_auto_ticket);
        let categories = &config.supervisor.proactive.categories;
        assert!(!categories.explore.enabled);
        assert_eq!(categories.explore.max_depth, SupervisorProactiveDepth::Ask);
        assert!(categories.timer.enabled, "timer defaults to enabled");
        assert_eq!(categories.timer.max_depth, SupervisorProactiveDepth::Notify);
        assert_eq!(
            categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
    }

    #[test]
    fn proactive_partial_explore_category_inherits_category_defaults() {
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  proactive:\n    categories:\n      explore:\n        enabled: true\n",
        )
        .expect("partial explore YAML parses");
        let explore = &config.supervisor.proactive.categories.explore;
        assert!(explore.enabled);
        assert_eq!(explore.max_depth, SupervisorProactiveDepth::Ask);
        assert_eq!(explore.cooldown_secs, 300);
        assert_eq!(explore.hourly_cap, 4);
        assert_eq!(explore.daily_cap, 20);
        assert!(!explore.allow_auto_ticket);
    }

    #[test]
    fn proactive_full_categories_yaml_preserves_values() {
        let yaml = r#"
supervisor:
  proactive:
    categories:
      watch:
        enabled: true
        max_depth: act
        cooldown_secs: 60
        hourly_cap: 2
        daily_cap: 10
        allow_auto_ticket: true
      explore:
        enabled: true
        max_depth: ask
        cooldown_secs: 120
        hourly_cap: 3
        daily_cap: 15
        allow_auto_ticket: true
      timer:
        enabled: true
        max_depth: notify
        cooldown_secs: 180
        hourly_cap: 5
        daily_cap: 25
        allow_auto_ticket: false
      review:
        enabled: true
        max_depth: observe
        cooldown_secs: 240
        hourly_cap: 6
        daily_cap: 30
        allow_auto_ticket: true
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("full categories YAML parses");
        let categories = &config.supervisor.proactive.categories;
        assert_eq!(categories.watch.max_depth, SupervisorProactiveDepth::Act);
        assert_eq!(categories.watch.cooldown_secs, 60);
        assert_eq!(categories.watch.hourly_cap, 2);
        assert_eq!(categories.watch.daily_cap, 10);
        assert!(categories.watch.allow_auto_ticket);
        assert_eq!(categories.explore.max_depth, SupervisorProactiveDepth::Ask);
        assert_eq!(categories.explore.cooldown_secs, 120);
        assert_eq!(categories.explore.hourly_cap, 3);
        assert_eq!(categories.explore.daily_cap, 15);
        assert!(categories.explore.allow_auto_ticket);
        assert_eq!(categories.timer.max_depth, SupervisorProactiveDepth::Notify);
        assert_eq!(categories.timer.cooldown_secs, 180);
        assert_eq!(categories.timer.hourly_cap, 5);
        assert_eq!(categories.timer.daily_cap, 25);
        assert!(!categories.timer.allow_auto_ticket);
        assert_eq!(
            categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
        assert_eq!(categories.review.cooldown_secs, 240);
        assert_eq!(categories.review.hourly_cap, 6);
        assert_eq!(categories.review.daily_cap, 30);
        assert!(categories.review.allow_auto_ticket);
    }

    #[test]
    fn proactive_config_parses_full_yaml() {
        let yaml = r#"
supervisor:
  proactive:
    mode: active
    max_open_cards: 3
    quiet_hours:
      start: "23:00"
      end: "07:30"
      timezone: UTC
    categories:
      watch:
        enabled: true
        max_depth: act
        cooldown_secs: 60
        hourly_cap: 2
        daily_cap: 10
        allow_auto_ticket: true
      explore:
        enabled: true
        max_depth: ask
      timer:
        enabled: true
        max_depth: notify
      review:
        enabled: true
        max_depth: observe
    slow_judge:
      enabled: true
      budget_per_hour: 5
      temperature: 0.5
      max_tokens: 1024
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("full proactive YAML parses");
        let proactive = &config.supervisor.proactive;
        assert_eq!(proactive.mode, SupervisorProactiveMode::Active);
        assert_eq!(proactive.mode.as_str(), "active");
        assert_eq!(proactive.max_open_cards, 3);
        let quiet = proactive.quiet_hours.as_ref().expect("quiet hours");
        assert_eq!(quiet.start, "23:00");
        assert_eq!(quiet.end, "07:30");
        assert_eq!(quiet.timezone, "UTC");
        assert!(proactive.categories.watch.enabled);
        assert_eq!(
            proactive.categories.watch.max_depth,
            SupervisorProactiveDepth::Act
        );
        assert_eq!(proactive.categories.watch.cooldown_secs, 60);
        assert_eq!(proactive.categories.watch.hourly_cap, 2);
        assert_eq!(proactive.categories.watch.daily_cap, 10);
        assert!(proactive.categories.watch.allow_auto_ticket);
        assert_eq!(
            proactive.categories.explore.max_depth,
            SupervisorProactiveDepth::Ask
        );
        assert_eq!(
            proactive.categories.timer.max_depth,
            SupervisorProactiveDepth::Notify
        );
        assert_eq!(
            proactive.categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
        assert!(proactive.slow_judge.enabled);
        assert_eq!(proactive.slow_judge.budget_per_hour, 5);
        assert_eq!(proactive.slow_judge.temperature, 0.5);
        assert_eq!(proactive.slow_judge.max_tokens, 1024);
        assert_eq!(
            "shadow".parse::<SupervisorProactiveMode>(),
            Ok(SupervisorProactiveMode::Shadow)
        );
        assert_eq!(
            "act".parse::<SupervisorProactiveDepth>(),
            Ok(SupervisorProactiveDepth::Act)
        );
    }
}
