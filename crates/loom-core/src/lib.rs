pub mod agent;
pub mod cancellation;
pub mod compaction;
pub mod error;
pub mod event;
pub mod hooks;
pub mod interaction;
pub mod message;
pub mod middleware;
pub mod output;
pub mod permission;
pub mod prompt;
pub mod provider;
pub mod testing;
pub mod tool;
pub mod toolkit;

pub use agent::{Agent, AgentBuilder, AgentConfig, AgentRun, SteeringQueue};
pub use cancellation::CancellationToken;
pub use compaction::{
    CompactionHandler, CompactionMiddleware, CompactionTrigger, estimate_request_tokens,
};
pub use error::LoomError;
pub use event::{AgentEndReason, AgentEvent, MessageDelta, ModelEvent};
pub use hooks::{Hook, HookDecision, HookEvent, HookRegistry, ToolCallContext};
pub use interaction::{InteractionKind, InteractionResolution, PendingInteraction};
pub use message::{ContentBlock, Message, Role, StopReason, ToolResult, Usage};
pub use middleware::{
    BoxFuture, CompactionNext, Middleware, MiddlewareRegistry, ModelCallNext, SystemPromptNext,
    ToolCallNext,
};
pub use output::{Artifact, ArtifactRef, ArtifactStore, OutputBudgetConfig, apply_output_budget};
pub use permission::{
    PermissionBroker, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
};
pub use prompt::{PromptDiff, PromptSection, SystemPrompt};
pub use provider::{ModelParams, ModelProvider, ModelRequest, ModelStream, ThinkingConfig};
pub use testing::ScriptedProvider;
pub use tool::{
    ExecutionMode, Tool, ToolContext, ToolDefinition, ToolSpec, parse_tool_args, schema_for,
};
pub use toolkit::{SearchOutcome, ToolGroup, ToolSearchTool, Toolkit};
