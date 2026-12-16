use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PermissionBroker,
};
use loom_session::SessionStore;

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
}
