//! Explicit selection of the HTTP API protocol (dialect) used to talk to an
//! LLM endpoint.
//!
//! This is deliberately separate from the *provider* (the service behind an
//! endpoint) and from the *model*. A third-party gateway can expose several
//! protocols on the same host, so the protocol cannot always be inferred from
//! the base URL alone.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// User-facing protocol selection for an LLM endpoint.
///
/// `Auto` preserves the historical behaviour: infer the dialect from the model
/// name and endpoint host. Every other value pins the wire protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ApiProtocol {
    /// Infer the protocol from the model and endpoint host.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// OpenAI Chat Completions (`POST {base}/chat/completions`).
    #[serde(rename = "openai-completions")]
    OpenAiCompletions,
    /// OpenAI Responses (`POST {base}/responses`).
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// Anthropic Messages (`POST {base}/v1/messages`).
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    /// Google Gemini API (`POST {base}/v1beta/models/{model}:generateContent`).
    #[serde(rename = "google-generative-ai")]
    GoogleGenerativeAi,
}

impl ApiProtocol {
    /// All values in display order.
    pub const ALL: &'static [ApiProtocol] = &[
        Self::Auto,
        Self::OpenAiCompletions,
        Self::OpenAiResponses,
        Self::AnthropicMessages,
        Self::GoogleGenerativeAi,
    ];

    /// Canonical lowercase identifiers, for CLI validation and help text.
    pub const ALL_STR: &'static [&'static str] = &[
        "auto",
        "openai-completions",
        "openai-responses",
        "anthropic-messages",
        "google-generative-ai",
    ];

    /// Canonical lowercase identifier used in config and CLI output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::OpenAiCompletions => "openai-completions",
            Self::OpenAiResponses => "openai-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GoogleGenerativeAi => "google-generative-ai",
        }
    }

    /// `true` when the protocol should be inferred from model/host.
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

impl fmt::Display for ApiProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApiProtocol {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "auto" | "" => Ok(Self::Auto),
            "openai-completions" => Ok(Self::OpenAiCompletions),
            "openai-responses" => Ok(Self::OpenAiResponses),
            "anthropic-messages" => Ok(Self::AnthropicMessages),
            "google-generative-ai" => Ok(Self::GoogleGenerativeAi),
            other => Err(format!(
                "unknown api protocol `{other}`; expected one of {}",
                Self::ALL_STR.join(", ")
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_auto() {
        assert_eq!(ApiProtocol::default(), ApiProtocol::Auto);
        assert!(ApiProtocol::default().is_auto());
    }

    #[test]
    fn canonical_names_round_trip() {
        for (protocol, name) in ApiProtocol::ALL.iter().zip(ApiProtocol::ALL_STR) {
            assert_eq!(protocol.as_str(), *name);
            assert_eq!(protocol.to_string(), *name);
            assert_eq!(name.parse::<ApiProtocol>().unwrap(), *protocol);
            let json = format!(r#"{{"api":"{name}"}}"#);
            #[derive(serde::Deserialize)]
            struct Wrapper {
                api: ApiProtocol,
            }
            let parsed: Wrapper = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.api, *protocol);
        }
    }

    #[test]
    fn unknown_value_lists_valid_options() {
        let err = "bogus".parse::<ApiProtocol>().unwrap_err();
        assert!(err.contains("unknown api protocol `bogus`"));
        assert!(err.contains("openai-completions"));
        assert!(err.contains("google-generative-ai"));
    }

    #[test]
    fn yaml_accepts_auto() {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            api: ApiProtocol,
        }
        let parsed: Wrapper = serde_json::from_str(r#"{"api":"auto"}"#).unwrap();
        assert_eq!(parsed.api, ApiProtocol::Auto);
    }
}
