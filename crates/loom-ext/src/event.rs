//! Lifecycle events, event kinds, and generation identifiers.

use std::fmt;

use async_trait::async_trait;
use loom_core::{AgentEndReason, LoomError, Message};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context::ExtensionContext;

/// Why a session lifecycle started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartReason {
    Initial,
    Reload,
}

/// Why a session lifecycle ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionShutdownReason {
    Shutdown,
    Reload,
    Error,
}

/// Monotonic extension set generation. Handles and contexts carry the
/// generation that created them so writes from a replaced generation fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Generation(u64);

impl Generation {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u64> for Generation {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<Generation> for u64 {
    fn from(value: Generation) -> Self {
        value.0
    }
}

/// Notification event category used for handler registration and dispatch.
/// Snake-case names match the wire and Lua event names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    SessionStart,
    SessionShutdown,
    AgentStart,
    AgentEnd,
    TurnStart,
    TurnEnd,
    ModelCallStart,
    ModelCallEnd,
    ToolCallStart,
    ToolCallEnd,
    SystemPrompt,
    Custom,
}

impl EventKind {
    pub const ALL: [EventKind; 12] = [
        EventKind::SessionStart,
        EventKind::SessionShutdown,
        EventKind::AgentStart,
        EventKind::AgentEnd,
        EventKind::TurnStart,
        EventKind::TurnEnd,
        EventKind::ModelCallStart,
        EventKind::ModelCallEnd,
        EventKind::ToolCallStart,
        EventKind::ToolCallEnd,
        EventKind::SystemPrompt,
        EventKind::Custom,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::SessionShutdown => "session_shutdown",
            Self::AgentStart => "agent_start",
            Self::AgentEnd => "agent_end",
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::ModelCallStart => "model_call_start",
            Self::ModelCallEnd => "model_call_end",
            Self::ToolCallStart => "tool_call_start",
            Self::ToolCallEnd => "tool_call_end",
            Self::SystemPrompt => "system_prompt",
            Self::Custom => "custom",
        }
    }

    /// Parses a snake-case event name; unknown names return `None`.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Notification-only extension event.
///
/// Extension events never rewrite agent inputs or tool calls; transforming
/// behavior belongs to [`loom_core::Hook`] and [`loom_core::Middleware`]
/// registrations, whose fail-closed rules live in core. `Custom` is the open
/// escape hatch and is matched by handlers registered for [`EventKind::Custom`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExtensionEvent {
    SessionStart {
        reason: SessionStartReason,
    },
    SessionShutdown {
        reason: SessionShutdownReason,
    },
    AgentStart,
    AgentEnd {
        reason: AgentEndReason,
    },
    TurnStart {
        turn: usize,
    },
    TurnEnd {
        turn: usize,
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
    SystemPrompt {
        prompt: String,
    },
    Custom {
        name: String,
        payload: Value,
    },
}

impl ExtensionEvent {
    pub fn kind(&self) -> EventKind {
        match self {
            Self::SessionStart { .. } => EventKind::SessionStart,
            Self::SessionShutdown { .. } => EventKind::SessionShutdown,
            Self::AgentStart => EventKind::AgentStart,
            Self::AgentEnd { .. } => EventKind::AgentEnd,
            Self::TurnStart { .. } => EventKind::TurnStart,
            Self::TurnEnd { .. } => EventKind::TurnEnd,
            Self::ModelCallStart { .. } => EventKind::ModelCallStart,
            Self::ModelCallEnd { .. } => EventKind::ModelCallEnd,
            Self::ToolCallStart { .. } => EventKind::ToolCallStart,
            Self::ToolCallEnd { .. } => EventKind::ToolCallEnd,
            Self::SystemPrompt { .. } => EventKind::SystemPrompt,
            Self::Custom { .. } => EventKind::Custom,
        }
    }
}

/// Callback registered with [`crate::ExtensionApi::on`].
#[async_trait]
pub trait EventHandler: Send + Sync {
    async fn handle(&self, event: &ExtensionEvent, ctx: &ExtensionContext)
    -> Result<(), LoomError>;
}
