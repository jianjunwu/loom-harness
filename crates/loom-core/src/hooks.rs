use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cancellation::CancellationToken;
use crate::error::LoomError;
use crate::event::AgentEndReason;
use crate::message::{AgentInput, Message, ToolResult};
use crate::prompt::PromptSection;
use crate::provider::ModelRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Continue,
    Deny(String),
    /// Approval request. `before_tool_call` may resolve it via a
    /// [`PermissionBroker`](crate::permission::PermissionBroker);
    /// `before_model_call` fails closed because there is no approval path.
    Ask(String),
}

#[derive(Debug, Clone)]
pub struct ToolCallContext {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub cancel: CancellationToken,
}

/// Lifecycle notification delivered to hooks via [`HookRegistry::emit`].
/// `Custom` is a notification-only escape hatch and is never intercepted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookEvent {
    AgentStart,
    TurnStart {
        turn: usize,
    },
    TurnEnd {
        turn: usize,
    },
    AgentEnd {
        reason: AgentEndReason,
    },
    ModelCallStart {
        model: String,
    },
    ModelCallEnd {
        message: Message,
    },
    ToolCallStart {
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolCallEnd {
        tool_call_id: String,
        tool_name: String,
        is_error: bool,
    },
    SystemPromptAssembled {
        prompt: String,
    },
    Custom {
        name: String,
        payload: Value,
    },
}

#[async_trait]
pub trait Hook: Send + Sync {
    async fn transform_input(&self, _input: &mut AgentInput) -> Result<(), LoomError> {
        Ok(())
    }

    async fn transform_context(&self, _messages: &mut Vec<Message>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn before_model_call(
        &self,
        _request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        Ok(HookDecision::Continue)
    }

    async fn after_model_call(&self, _message: &mut Message) -> Result<(), LoomError> {
        Ok(())
    }

    async fn before_tool_call(
        &self,
        _call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        Ok(HookDecision::Continue)
    }

    async fn after_tool_call(
        &self,
        _call: &ToolCallContext,
        _result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_system_prompt(&self, _sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_event(&self, _event: &HookEvent) -> Result<(), LoomError> {
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct HookRegistry {
    hooks: Vec<Arc<dyn Hook>>,
}

impl HookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, hook: Arc<dyn Hook>) {
        self.hooks.push(hook);
    }

    pub fn with(mut self, hook: Arc<dyn Hook>) -> Self {
        self.add(hook);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    pub async fn transform_input(&self, input: &mut AgentInput) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.transform_input(input).await?;
        }
        Ok(())
    }

    pub async fn transform_context(&self, messages: &mut Vec<Message>) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.transform_context(messages).await?;
        }
        Ok(())
    }

    pub async fn before_model_call(
        &self,
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        for hook in &self.hooks {
            match hook.before_model_call(request).await? {
                HookDecision::Continue => {}
                decision => return Ok(decision),
            }
        }
        Ok(HookDecision::Continue)
    }

    pub async fn after_model_call(&self, message: &mut Message) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.after_model_call(message).await?;
        }
        Ok(())
    }

    pub async fn before_tool_call(
        &self,
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        for hook in &self.hooks {
            match hook.before_tool_call(call).await? {
                HookDecision::Continue => {}
                decision => return Ok(decision),
            }
        }
        Ok(HookDecision::Continue)
    }

    pub async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.after_tool_call(call, result).await?;
        }
        Ok(())
    }

    pub async fn on_system_prompt(
        &self,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.on_system_prompt(sections).await?;
        }
        Ok(())
    }

    pub async fn emit(&self, event: &HookEvent) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.on_event(event).await?;
        }
        Ok(())
    }
}
