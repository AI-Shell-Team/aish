//! Provider-specific reasoning fields for the OpenAI-compatible dialect.
//!
//! The de-facto standard is the top-level `reasoning_effort` field, but a few
//! widely used gateways predate it and expose their own toggle instead:
//!
//! - Qwen3 (DashScope / vLLM): `enable_thinking` and
//!   `chat_template_kwargs.enable_thinking`; Qwen3.5+ also understands
//!   `reasoning_effort`.
//! - Z.AI GLM: `thinking: {type: "enabled" | "disabled"}` (per-turn control).
//! - Moonshot Kimi K2.6: `thinking: {type: "enabled" | "disabled"}`.
//! - Moonshot Kimi K3 / K2.7-code: top-level `reasoning_effort` with
//!   `low | high | max`; thinking is always on, so `off` maps to `low`.
//!
//! Detection is intentionally conservative: we only add a vendor field when
//! the model name or endpoint clearly identifies that vendor. OpenAI and
//! generic gateways therefore keep receiving only `reasoning_effort`.

use serde_json::{json, Map, Value};

use aish_core::ReasoningEffort;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vendor {
    Generic,
    Qwen,
    Glm,
    KimiK26,
    KimiK3,
}

fn detect_vendor(model: &str, api_base: &str) -> Vendor {
    let model = model.to_ascii_lowercase();
    let base = api_base.to_ascii_lowercase();

    // Aggregators (OpenRouter, OpenCode Go, Vercel, ...) already translate the
    // standard `reasoning_effort` field for whatever upstream model is behind
    // a `vendor/model` name. Sending vendor toggles through them risks a 400
    // because the gateway, not the upstream, validates the body.
    const AGGREGATORS: &[&str] = &[
        "openrouter.ai",
        "opencode.ai",
        "gateway.vercel.ai",
        "api.kilocode.ai",
        "api.together.xyz",
        "api-inference.huggingface.co",
    ];
    if AGGREGATORS.iter().any(|host| base.contains(host)) {
        return Vendor::Generic;
    }

    if model.contains("kimi-k2.6") || model.contains("kimi-k2-6") {
        return Vendor::KimiK26;
    }
    if model.contains("kimi-k3") || model.contains("kimi-k2.7") || model.contains("kimi-k2-7") {
        return Vendor::KimiK3;
    }
    if model.contains("glm") || base.contains("bigmodel.cn") || base.contains("api.z.ai") {
        return Vendor::Glm;
    }
    if model.contains("qwen") || base.contains("dashscope.aliyuncs.com") {
        return Vendor::Qwen;
    }
    Vendor::Generic
}

/// Does this Qwen model support the newer `reasoning_effort` field?
fn qwen_supports_effort(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("qwen3.5")
        || model.contains("qwen3.6")
        || model.contains("qwen3.7")
        || model.contains("qwen3-5")
        || model.contains("qwen3-6")
        || model.contains("qwen3-7")
}

/// Qwen3.5+ documents `reasoning_effort` but the widely deployed ladder is
/// `low | medium | high`. Clamp the richer cross-provider values so an
/// unsupported `xhigh`/`max` does not turn into a 400.
fn qwen_effort(reasoning: ReasoningEffort) -> Option<&'static str> {
    match reasoning {
        ReasoningEffort::Auto | ReasoningEffort::Off => None,
        ReasoningEffort::Minimal | ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => Some("high"),
    }
}

/// Kimi K3 / K2.7-code accept only `low`, `high`, `max`. Map the richer
/// cross-provider ladder onto those three rungs; `off` is impossible on an
/// always-thinking model and degrades to the lowest effort.
fn kimi_effort(reasoning: ReasoningEffort) -> Option<&'static str> {
    match reasoning {
        ReasoningEffort::Auto => None,
        ReasoningEffort::Off | ReasoningEffort::Minimal | ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium | ReasoningEffort::High => Some("high"),
        ReasoningEffort::XHigh | ReasoningEffort::Max => Some("max"),
    }
}

/// The minimal, provider-neutral reasoning extras: only `reasoning_effort`.
///
/// Used as the middle rung of the fallback ladder when a vendor-specific
/// toggle (`enable_thinking`, `thinking`, ...) is rejected: retry with the
/// standard field before dropping reasoning entirely.
pub(crate) fn openai_standard_extras(reasoning: ReasoningEffort) -> Map<String, Value> {
    let mut extras = Map::new();
    if let Some(level) = reasoning.as_openai() {
        extras.insert("reasoning_effort".into(), json!(level));
    }
    extras
}

/// Build the extra request fields for the OpenAI-compatible dialect.
///
/// An empty map means "send the plain request body" (`Auto`).
pub(crate) fn openai_compatible_extras(
    model: &str,
    api_base: &str,
    reasoning: ReasoningEffort,
) -> Map<String, Value> {
    let mut extras = Map::new();
    if reasoning.is_auto() {
        return extras;
    }

    match detect_vendor(model, api_base) {
        Vendor::Generic => {
            if let Some(level) = reasoning.as_openai() {
                extras.insert("reasoning_effort".into(), json!(level));
            }
        }
        Vendor::KimiK26 => {
            // K2.6 uses a thinking toggle and does not document effort levels.
            extras.insert(
                "thinking".into(),
                json!({ "type": if reasoning == ReasoningEffort::Off { "disabled" } else { "enabled" } }),
            );
        }
        Vendor::KimiK3 => {
            if let Some(level) = kimi_effort(reasoning) {
                extras.insert("reasoning_effort".into(), json!(level));
            }
        }
        Vendor::Glm => {
            // GLM exposes per-turn on/off, not graded effort.
            extras.insert(
                "thinking".into(),
                json!({ "type": if reasoning == ReasoningEffort::Off { "disabled" } else { "enabled" } }),
            );
        }
        Vendor::Qwen => {
            let enabled = !matches!(reasoning, ReasoningEffort::Off);
            extras.insert("enable_thinking".into(), json!(enabled));
            extras.insert(
                "chat_template_kwargs".into(),
                json!({ "enable_thinking": enabled }),
            );
            if enabled && qwen_supports_effort(model) {
                if let Some(level) = qwen_effort(reasoning) {
                    extras.insert("reasoning_effort".into(), json!(level));
                }
            }
        }
    }

    extras
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extras(model: &str, base: &str, effort: ReasoningEffort) -> Map<String, Value> {
        openai_compatible_extras(model, base, effort)
    }

    #[test]
    fn auto_sends_nothing() {
        assert!(extras(
            "gpt-5.1",
            "https://api.openai.com/v1",
            ReasoningEffort::Auto
        )
        .is_empty());
    }

    #[test]
    fn openai_and_deepseek_use_reasoning_effort() {
        let e = extras("gpt-5.1", "https://api.openai.com/v1", ReasoningEffort::Low);
        assert_eq!(e["reasoning_effort"], "low");
        assert_eq!(e.len(), 1);

        let e = extras(
            "deepseek-v4-pro",
            "https://api.deepseek.com/v1",
            ReasoningEffort::Off,
        );
        assert_eq!(e["reasoning_effort"], "none");
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn qwen_gets_template_toggle_and_effort_when_supported() {
        let e = extras(
            "qwen3.5-plus",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ReasoningEffort::High,
        );
        assert_eq!(e["enable_thinking"], true);
        assert_eq!(e["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(e["reasoning_effort"], "high");

        // Qwen uses a three-rung ladder; rich values clamp instead of 400.
        let e = extras(
            "qwen3.5-plus",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ReasoningEffort::Max,
        );
        assert_eq!(e["reasoning_effort"], "high");

        // Older Qwen3: toggle only, no effort field.
        let e = extras(
            "qwen3-coder-plus",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ReasoningEffort::Off,
        );
        assert_eq!(e["enable_thinking"], false);
        assert_eq!(e["chat_template_kwargs"]["enable_thinking"], false);
        assert!(e.get("reasoning_effort").is_none());
    }

    #[test]
    fn glm_uses_thinking_toggle() {
        let e = extras(
            "glm-5.2",
            "https://open.bigmodel.cn/api/paas/v4",
            ReasoningEffort::Off,
        );
        assert_eq!(e["thinking"]["type"], "disabled");
        assert!(e.get("reasoning_effort").is_none());

        let e = extras(
            "glm-5.2",
            "https://open.bigmodel.cn/api/paas/v4",
            ReasoningEffort::Max,
        );
        assert_eq!(e["thinking"]["type"], "enabled");
    }

    #[test]
    fn kimi_k26_toggles_and_k3_uses_effort_ladder() {
        let e = extras(
            "kimi-k2.6",
            "https://api.moonshot.cn/v1",
            ReasoningEffort::Off,
        );
        assert_eq!(e["thinking"]["type"], "disabled");

        let e = extras(
            "kimi-k3",
            "https://api.moonshot.cn/v1",
            ReasoningEffort::Off,
        );
        assert_eq!(e["reasoning_effort"], "low");
        let e = extras(
            "kimi-k3",
            "https://api.moonshot.cn/v1",
            ReasoningEffort::Medium,
        );
        assert_eq!(e["reasoning_effort"], "high");
        let e = extras(
            "kimi-k3",
            "https://api.moonshot.cn/v1",
            ReasoningEffort::Max,
        );
        assert_eq!(e["reasoning_effort"], "max");
    }

    #[test]
    fn aggregators_use_the_standard_effort_field_not_vendor_toggles() {
        // OpenCode Go routes many upstream vendors; the gateway expects the
        // OpenAI-compatible field, not Qwen's `enable_thinking` or GLM's
        // `thinking`.
        let e = extras(
            "opencode-go/glm-5.2",
            "https://opencode.ai/inference/go/openai/v1",
            ReasoningEffort::Off,
        );
        assert_eq!(e["reasoning_effort"], "none");
        assert!(e.get("thinking").is_none());

        let e = extras(
            "opencode-go/kimi-k3",
            "https://opencode.ai/inference/go/openai/v1",
            ReasoningEffort::Low,
        );
        assert_eq!(e["reasoning_effort"], "low");

        let e = extras(
            "qwen/qwen3.5-plus",
            "https://openrouter.ai/api/v1",
            ReasoningEffort::High,
        );
        assert_eq!(e["reasoning_effort"], "high");
        assert!(e.get("enable_thinking").is_none());
    }
}
