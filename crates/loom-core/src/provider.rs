use serde::{Deserialize, Serialize};

use crate::cancellation::CancellationToken;
use crate::event::ModelEvent;
use crate::message::Message;
use crate::tool::ToolDefinition;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ThinkingConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
}

#[derive(Debug, Clone)]
pub struct ModelRequest {
    pub model: String,
    /// Rendered request-time system prompt; canonical in v2. Legacy callers
    /// may still carry a `Role::System` message in `messages`.
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub params: ModelParams,
    pub cancel: CancellationToken,
}

pub type ModelStream = futures::stream::BoxStream<'static, ModelEvent>;

pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &str;

    fn stream(&self, request: ModelRequest) -> ModelStream;
}
