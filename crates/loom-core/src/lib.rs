pub mod agent;
pub mod cancellation;
pub mod error;
pub mod event;
pub mod hooks;
pub mod message;
pub mod provider;
pub mod testing;
pub mod tool;

pub use agent::{Agent, AgentBuilder, AgentConfig, AgentRun, SteeringQueue};
pub use cancellation::CancellationToken;
pub use error::LoomError;
pub use event::{AgentEndReason, AgentEvent, MessageDelta, ModelEvent};
pub use hooks::{Hook, HookDecision, HookRegistry, ToolCallContext};
pub use message::{ContentBlock, Message, Role, StopReason, ToolResult, Usage};
pub use provider::{ModelParams, ModelProvider, ModelRequest, ModelStream, ThinkingConfig};
pub use testing::ScriptedProvider;
pub use tool::{
    ExecutionMode, Tool, ToolContext, ToolDefinition, ToolSpec, parse_tool_args, schema_for,
};
