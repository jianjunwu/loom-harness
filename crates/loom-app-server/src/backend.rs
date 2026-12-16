use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    PermissionBroker, UserInputBroker,
};
use loom_protocol::SessionUsageSummary;
use loom_protocol::results::ModelSummary;
use loom_session::SessionStore;

/// Result of a plan-mode query or transition. `contents` is the persisted plan
/// text when one is loaded.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanState {
    pub active: bool,
    pub contents: Option<String>,
}

/// Control surface for injecting steering input into a running turn.
pub trait SteerSink: Send + Sync {
    fn steer(&self, input: AgentInput);
}

/// Parameters for constructing or resuming a backend. `session_id: None`
/// creates a new session; `Some` resumes an existing one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendRequest {
    pub session_id: Option<String>,
    pub model: Option<String>,
}

pub type BackendFactory =
    Arc<dyn Fn(BackendRequest) -> Result<Box<dyn SessionBackend>, LoomError> + Send + Sync>;

/// Host session driven by the app-server. One backend owns one session; the
/// server serializes turns through `run_turn` and owns persistence of
/// interactions via the provided store.
#[async_trait]
pub trait SessionBackend: Send {
    fn session_id(&self) -> String;
    fn model(&self) -> Option<String>;
    fn store(&self) -> Arc<dyn SessionStore>;
    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>);

    /// Installs the broker used for user-input interactions (for example an
    /// `ask_user` tool). Backends without interactive input can ignore it.
    fn set_user_input_broker(&mut self, _broker: Option<Arc<dyn UserInputBroker>>) {}
    fn steering_handle(&self) -> Box<dyn SteerSink>;

    // The explicit `for<'a>` binder is required: `async_trait` hoists elided
    // lifetimes into method generics otherwise, producing a fixed-lifetime
    // callback that implementations cannot invoke with stack-local events.
    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError>;

    async fn compact(&mut self) -> Result<bool, LoomError>;

    /// Switch the session's active model. Backends that cannot switch models
    /// keep the default error.
    async fn set_model(&mut self, _model: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support model selection",
        ))
    }

    /// Switch the session's permission mode.
    async fn set_permission_mode(&mut self, _mode: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support permission modes",
        ))
    }

    /// Move the session leaf to `from_entry_id` (or fork at the current leaf
    /// when `None`).
    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support fork",
        ))
    }

    /// Query or transition plan mode: `Some(true)` enters, `Some(false)` exits,
    /// `None` queries.
    async fn plan(&mut self, _active: Option<bool>) -> Result<PlanState, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support plan control",
        ))
    }

    /// Models selectable through `session/set_model` for this backend.
    fn models(&self) -> Vec<ModelSummary> {
        Vec::new()
    }

    /// Aggregate usage included in session snapshots when available. Called at
    /// runtime creation and after each completed turn.
    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        None
    }
}
