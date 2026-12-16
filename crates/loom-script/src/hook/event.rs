//! Lifecycle and notification event dispatch through `loom_ext` handlers.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, Hook, HookEvent as CoreHookEvent, LoomError};
use loom_ext::{EventHandler, ExtensionContext, ExtensionEvent, ExtensionSnapshot};
use serde_json::Value as JsonValue;

use crate::actor::ActorHandle;

pub(crate) struct LuaEventHandler {
    pub(crate) actor: ActorHandle,
    pub(crate) event_name: String,
    pub(crate) callback_key: String,
}

impl LuaEventHandler {
    fn fail(&self, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.actor
            .record_error(format!("hook:{}", self.event_name), message.clone());
        LoomError::new(
            ErrorKind::Internal,
            format!("extension hook `{}` failed: {message}", self.event_name),
        )
        .with_phase(ErrorPhase::Hook)
    }
}

#[async_trait]
impl EventHandler for LuaEventHandler {
    async fn handle(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        let mut json = serde_json::to_value(event)
            .map_err(|error| self.fail(format!("failed to serialize hook event: {error}")))?;
        // The Lua event type keeps the name the script registered under, so
        // aliases like `system_prompt_assembled` match existing scripts.
        if let JsonValue::Object(map) = &mut json {
            map.insert(
                "type".to_string(),
                JsonValue::String(self.event_name.clone()),
            );
        }
        self.actor
            .invoke(self.callback_key.clone(), json, ctx.clone())
            .await
            .map(|_| ())
            .map_err(|message| self.fail(message))
    }
}

/// Adapter that forwards core hook lifecycle notifications into the
/// generation snapshot's `loom_ext` event handlers.
pub(crate) struct EventDispatchHook {
    snapshot: Arc<ExtensionSnapshot>,
}

impl EventDispatchHook {
    pub(crate) fn new(snapshot: Arc<ExtensionSnapshot>) -> Self {
        Self { snapshot }
    }
}

fn extension_event(event: &CoreHookEvent) -> ExtensionEvent {
    match event {
        CoreHookEvent::AgentStart => ExtensionEvent::AgentStart,
        CoreHookEvent::TurnStart { turn } => ExtensionEvent::TurnStart { turn: *turn },
        CoreHookEvent::TurnEnd { turn } => ExtensionEvent::TurnEnd { turn: *turn },
        CoreHookEvent::AgentEnd { reason } => ExtensionEvent::AgentEnd {
            reason: reason.clone(),
        },
        CoreHookEvent::ModelCallStart { model } => ExtensionEvent::ModelCallStart {
            model: model.clone(),
        },
        CoreHookEvent::ModelCallEnd { message } => ExtensionEvent::ModelCallEnd {
            message: message.clone(),
        },
        CoreHookEvent::ToolCallStart {
            tool_call_id,
            tool_name,
            arguments,
        } => ExtensionEvent::ToolCallStart {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            arguments: arguments.clone(),
        },
        CoreHookEvent::ToolCallEnd {
            tool_call_id,
            tool_name,
            is_error,
        } => ExtensionEvent::ToolCallEnd {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            is_error: *is_error,
        },
        CoreHookEvent::SystemPromptAssembled { prompt } => ExtensionEvent::SystemPrompt {
            prompt: prompt.clone(),
        },
        CoreHookEvent::Custom { name, payload } => ExtensionEvent::Custom {
            name: name.clone(),
            payload: payload.clone(),
        },
    }
}

#[async_trait]
impl Hook for EventDispatchHook {
    async fn on_event(&self, event: &CoreHookEvent) -> Result<(), LoomError> {
        self.snapshot.notify_event(&extension_event(event)).await
    }
}
