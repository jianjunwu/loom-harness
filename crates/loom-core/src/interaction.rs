use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::LoomError;

/// Stateless interaction vocabulary: describe a pending interaction and its
/// resolution without owning any runtime waiting state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionKind {
    ToolApproval {
        call_id: String,
        tool_name: String,
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    UserInput {
        prompt: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingInteraction {
    pub id: String,
    pub kind: InteractionKind,
}

impl PendingInteraction {
    pub fn new(id: impl Into<String>, kind: InteractionKind) -> Self {
        Self {
            id: id.into(),
            kind,
        }
    }

    pub fn tool_approval(
        id: impl Into<String>,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: serde_json::Value,
        reason: Option<String>,
    ) -> Self {
        Self::new(
            id,
            InteractionKind::ToolApproval {
                call_id: call_id.into(),
                tool_name: tool_name.into(),
                arguments,
                reason,
            },
        )
    }

    pub fn user_input(id: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self::new(
            id,
            InteractionKind::UserInput {
                prompt: prompt.into(),
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionResolution {
    Approved,
    ApprovedAlways,
    Denied {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Answered {
        answer: String,
    },
}

impl InteractionResolution {
    pub fn approved() -> Self {
        Self::Approved
    }

    pub fn approved_always() -> Self {
        Self::ApprovedAlways
    }

    pub fn denied(reason: Option<String>) -> Self {
        Self::Denied { reason }
    }

    pub fn answered(answer: impl Into<String>) -> Self {
        Self::Answered {
            answer: answer.into(),
        }
    }
}

/// Broker that asks a connected client for free-form input (for example the
/// `ask_user` tool). Implementations own persistence of the pending
/// interaction and must fail closed when no client can answer.
#[async_trait]
pub trait UserInputBroker: Send + Sync {
    async fn request_user_input(&self, prompt: &str) -> Result<String, LoomError>;
}
