use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LoomError;

/// Timing semantics for a registered trigger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TriggerKind {
    /// Repeats every `seconds`.
    Interval { seconds: u64 },
    /// Fires once `after_seconds` after registration.
    OneShot { after_seconds: u64 },
}

/// Trigger definition handed to [`Scheduler::register`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTrigger {
    pub name: String,
    pub kind: TriggerKind,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

impl ScheduledTrigger {
    pub fn new(name: impl Into<String>, kind: TriggerKind) -> Self {
        Self {
            name: name.into(),
            kind,
            payload: Value::Null,
        }
    }

    pub fn with_payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }
}

/// A due trigger delivered by [`Scheduler::next`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggerEvent {
    pub trigger_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

/// Scheduling boundary consumed by apps; core defines only the contract and
/// does not own timers or runtime tasks.
#[async_trait]
pub trait Scheduler: Send + Sync {
    /// Register a trigger and return its stable id.
    async fn register(&self, trigger: ScheduledTrigger) -> Result<String, LoomError>;

    /// Cancel by id. Unknown ids return `Ok(())` so cancellation is idempotent
    /// and callers need not distinguish "never existed" from "already fired".
    async fn cancel(&self, trigger_id: &str) -> Result<(), LoomError>;

    /// Await the next due trigger; `None` once the scheduler is shut down.
    async fn next(&self) -> Option<TriggerEvent>;
}
