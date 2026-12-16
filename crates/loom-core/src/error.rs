use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Provider error substrings that indicate the request exceeded the model's
/// context window. Kept lowercase because matching is case-insensitive.
const CONTEXT_OVERFLOW_INDICATORS: &[&str] = &[
    "context_length_exceeded",
    "context length exceeded",
    "maximum context length",
    "context window",
    "too many tokens",
    "prompt is too long",
    "input length and `max_tokens` exceed context limit",
    "request too large",
];

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum LoomError {
    #[error("provider error: {0}")]
    Provider(String),
    #[error("tool error: {0}")]
    Tool(String),
    #[error("session error: {0}")]
    Session(String),
    #[error("cancelled")]
    Cancel,
    #[error("config error: {0}")]
    Config(String),
    #[error("context overflow: {0}")]
    ContextOverflow(String),
}

impl LoomError {
    pub fn provider(msg: impl Into<String>) -> Self {
        Self::Provider(msg.into())
    }

    pub fn tool(msg: impl Into<String>) -> Self {
        Self::Tool(msg.into())
    }

    pub fn session(msg: impl Into<String>) -> Self {
        Self::Session(msg.into())
    }

    pub fn config(msg: impl Into<String>) -> Self {
        Self::Config(msg.into())
    }

    pub fn context_overflow(msg: impl Into<String>) -> Self {
        Self::ContextOverflow(msg.into())
    }

    /// True for an explicit overflow variant or a provider message carrying a
    /// known overflow indicator; providers report this condition in ad-hoc
    /// error strings rather than a structured code.
    pub fn is_context_overflow(&self) -> bool {
        match self {
            Self::ContextOverflow(_) => true,
            Self::Provider(msg) => {
                let lowered = msg.to_lowercase();
                CONTEXT_OVERFLOW_INDICATORS
                    .iter()
                    .any(|indicator| lowered.contains(indicator))
            }
            _ => false,
        }
    }
}
