use std::sync::Arc;

use async_trait::async_trait;

use crate::cancellation::CancellationToken;
use crate::error::LoomError;
use crate::message::{Message, ToolResult};
use crate::provider::ModelRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Continue,
    Deny(String),
}

#[derive(Debug, Clone)]
pub struct ToolCallContext {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub cancel: CancellationToken,
}

#[async_trait]
pub trait Hook: Send + Sync {
    async fn transform_input(&self, _input: &mut String) -> Result<(), LoomError> {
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

    pub async fn transform_input(&self, input: &mut String) -> Result<(), LoomError> {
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
            if let HookDecision::Deny(reason) = hook.before_model_call(request).await? {
                return Ok(HookDecision::Deny(reason));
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
            if let HookDecision::Deny(reason) = hook.before_tool_call(call).await? {
                return Ok(HookDecision::Deny(reason));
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
}
