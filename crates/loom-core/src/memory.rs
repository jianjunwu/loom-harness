use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LoomError;
use crate::prompt::PromptSection;

/// One recalled or stored memory unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

impl MemoryItem {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            id: None,
            text: text.into(),
            tags: Vec::new(),
            metadata: Value::Null,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }
}

/// Recall request; `limit` is an optional cap on returned items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryQuery {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl MemoryQuery {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            limit: None,
        }
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// Observation fed to a memory backend for durable recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEvent {
    pub kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

impl MemoryEvent {
    pub fn new(kind: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            text: text.into(),
            metadata: Value::Null,
        }
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }
}

/// Storage boundary for assistant memory. Apps provide persistence; core stays
/// I/O-free and only depends on this trait.
#[async_trait]
pub trait MemoryBackend: Send + Sync {
    /// Record an observation.
    async fn observe(&self, event: MemoryEvent) -> Result<(), LoomError>;

    /// Recall items relevant to a query.
    async fn recall(&self, query: MemoryQuery) -> Result<Vec<MemoryItem>, LoomError>;

    /// Optional proactive recall, e.g. at session start before any user query.
    async fn proactive(&self, _context: &str) -> Result<Vec<MemoryItem>, LoomError> {
        Ok(Vec::new())
    }
}

/// Render recalled items as a prompt section; empty transcripts produce no
/// section so the system prompt stays stable when memory is unused.
pub fn render_memory_section(items: &[MemoryItem]) -> Option<PromptSection> {
    if items.is_empty() {
        return None;
    }
    let body = items
        .iter()
        .map(|item| format!("- {}", item.text))
        .collect::<Vec<_>>()
        .join("\n");
    Some(PromptSection::new("memory", "Memory", body))
}
