//! Provider-agnostic reasoning effort control.
//!
//! This is the single "make the model think less / answer faster" knob that
//! the config, session and API-dialect layers share. Each dialect translates
//! a [`ReasoningEffort`] into its native wire field (OpenAI
//! `reasoning_effort`, Responses `reasoning.effort`, Anthropic `thinking` /
//! `output_config.effort`, Qwen/vLLM `enable_thinking`, ...).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// How much internal reasoning effort the model should spend before answering.
///
/// `Auto` is the default and means **send nothing**, preserving whatever
/// default the provider/model applies. This keeps the feature backward
/// compatible: an untouched config never gains new request fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Do not send a reasoning field; keep the provider's default behavior.
    #[default]
    Auto,
    /// Disable thinking/reasoning where the provider supports it.
    ///
    /// `none` / `disabled` are accepted as config aliases because they are the
    /// wire names used by OpenAI and Anthropic respectively.
    #[serde(rename = "off", alias = "none", alias = "disabled")]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    /// Renamed explicitly so serde accepts `xhigh` rather than `x_high`.
    #[serde(rename = "xhigh", alias = "x-high")]
    XHigh,
    Max,
}

impl ReasoningEffort {
    /// All values in display order, for pickers and validation.
    pub const ALL: &'static [ReasoningEffort] = &[
        Self::Auto,
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    /// Stable string forms of [`Self::ALL`], for static UI option lists that
    /// cannot call `as_str()` at compile time.
    pub const ALL_STR: &'static [&'static str] = &[
        "auto", "off", "minimal", "low", "medium", "high", "xhigh", "max",
    ];

    /// Stable lowercase identifier used in YAML config and the settings UI.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// `true` when no reasoning field should be sent at all.
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }

    /// Wire value for OpenAI Chat Completions `reasoning_effort` and
    /// Responses `reasoning.effort`.
    ///
    /// `Auto` → `None` (omit the field); `Off` → `"none"`.
    pub fn as_openai(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Off => Some("none"),
            Self::Minimal => Some("minimal"),
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
            Self::Max => Some("max"),
        }
    }

    /// Wire value for Anthropic `output_config.effort`.
    ///
    /// Anthropic has no `none` effort: `Auto` and `Off` return `None` (the
    /// latter is represented by `thinking.type = "disabled"`). `Minimal` is
    /// mapped to `low` because Anthropic's lowest effort is `low`.
    pub fn as_anthropic(self) -> Option<&'static str> {
        match self {
            Self::Auto | Self::Off => None,
            Self::Minimal | Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
            Self::Max => Some("max"),
        }
    }

    /// Fraction of the output-token budget to reserve for Anthropic thinking
    /// when using the legacy `thinking.type = "enabled"` mode.
    ///
    /// Mirrors the ratios used by OpenRouter (low 20%, medium 50%, high 80%,
    /// xhigh/max 95%).
    pub fn budget_fraction(self) -> Option<f64> {
        match self {
            Self::Auto | Self::Off => None,
            Self::Minimal | Self::Low => Some(0.20),
            Self::Medium => Some(0.50),
            Self::High => Some(0.80),
            Self::XHigh | Self::Max => Some(0.95),
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "auto" | "" => Ok(Self::Auto),
            "off" | "none" | "disabled" => Ok(Self::Off),
            "minimal" | "min" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "x-high" | "extra-high" => Ok(Self::XHigh),
            "max" | "maximum" => Ok(Self::Max),
            other => Err(format!(
                "unknown reasoning effort `{other}`; expected one of auto, off, none, minimal, low, medium, high, xhigh, max"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_auto() {
        assert_eq!(ReasoningEffort::default(), ReasoningEffort::Auto);
    }

    #[test]
    fn serde_round_trips_lowercase_names() {
        for value in ReasoningEffort::ALL {
            let json = serde_json::to_string(value).unwrap();
            let parsed: ReasoningEffort = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, *value, "round trip failed for {value}");
        }
    }

    #[test]
    fn all_str_matches_the_enum_order() {
        let derived: Vec<&str> = ReasoningEffort::ALL.iter().map(|e| e.as_str()).collect();
        assert_eq!(derived, ReasoningEffort::ALL_STR);
    }

    #[test]
    fn serde_accepts_wire_aliases() {
        for (raw, expected) in [
            ("\"none\"", ReasoningEffort::Off),
            ("\"disabled\"", ReasoningEffort::Off),
            ("\"x-high\"", ReasoningEffort::XHigh),
        ] {
            let parsed: ReasoningEffort = serde_json::from_str(raw).unwrap();
            assert_eq!(parsed, expected, "alias {raw} must parse");
        }
    }

    #[test]
    fn xhigh_uses_compact_name() {
        let parsed: ReasoningEffort = serde_json::from_str("\"xhigh\"").unwrap();
        assert_eq!(parsed, ReasoningEffort::XHigh);
        assert_eq!(
            serde_json::to_string(&ReasoningEffort::XHigh).unwrap(),
            "\"xhigh\""
        );
    }

    #[test]
    fn from_str_accepts_aliases_and_is_case_insensitive() {
        assert_eq!(
            " AUTO ".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::Auto
        );
        assert_eq!(
            "none".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::Off
        );
        assert_eq!(
            "None".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::Off
        );
        assert_eq!(
            "X-HIGH".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::XHigh
        );
        assert!("turbo".parse::<ReasoningEffort>().is_err());
    }

    #[test]
    fn auto_sends_no_wire_field() {
        assert_eq!(ReasoningEffort::Auto.as_openai(), None);
        assert_eq!(ReasoningEffort::Auto.as_anthropic(), None);
        assert_eq!(ReasoningEffort::Auto.budget_fraction(), None);
    }

    #[test]
    fn off_maps_to_openai_none_and_anthropic_disabled() {
        assert_eq!(ReasoningEffort::Off.as_openai(), Some("none"));
        assert_eq!(ReasoningEffort::Off.as_anthropic(), None);
        assert_eq!(ReasoningEffort::Off.budget_fraction(), None);
    }
}
