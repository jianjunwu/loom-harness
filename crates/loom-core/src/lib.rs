//! Core contracts and pi-style agent loop for loom-harness.
//!
//! Libraries in this workspace only *emit* tracing spans and events; they
//! never install a subscriber or exporter. Hosts decide filtering and where
//! spans are exported (e.g. an OTel bridge).

pub mod agent;
pub mod cancellation;
pub mod compaction;
pub mod error;
pub mod event;
mod guard;
pub mod hooks;
pub mod interaction;
pub mod memory;
pub mod message;
pub mod middleware;
pub mod output;
pub mod permission;
pub mod prompt;
pub mod provider;
pub mod retry;
pub mod scheduler;
mod semaphore;
mod structured;
pub mod subagent;
pub mod subagent_runtime;
pub mod testing;
pub mod tool;
mod tool_exec;
pub mod toolkit;
pub mod workspace;

pub use agent::{Agent, AgentBuilder, AgentConfig, AgentRun, SteeringQueue};
pub use cancellation::CancellationToken;
pub use compaction::{
    AUDIO_TOKEN_ESTIMATE, CHARS_PER_TOKEN_ESTIMATE, CompactionHandler, CompactionMiddleware,
    CompactionTrigger, FILE_TOKEN_ESTIMATE, IMAGE_TOKEN_ESTIMATE, VIDEO_TOKEN_ESTIMATE,
    estimate_request_tokens, media_token_estimate,
};
pub use error::{ErrorInfo, ErrorKind, ErrorPhase, LoomError};
pub use event::{
    AgentEndReason, AgentEvent, CompactionOutcome, MessageDelta, ModelEvent, RetryOutcome,
};
pub use hooks::{Hook, HookDecision, HookEvent, HookRegistry, ToolCallContext};
pub use interaction::{
    InteractionKind, InteractionResolution, PendingInteraction, UserInputBroker,
};
pub use memory::{MemoryBackend, MemoryEvent, MemoryItem, MemoryQuery, render_memory_section};
pub use message::{
    AgentInput, ContentBlock, MediaKind, MediaSource, Message, Role, StopReason, ToolResult, Usage,
};
pub use middleware::{
    BoxFuture, CompactionNext, Middleware, MiddlewareRegistry, ModelCallNext, SystemPromptNext,
    ToolCallNext,
};
pub use output::{Artifact, ArtifactRef, BlobStore, OutputBudgetConfig, apply_output_budget};
pub use permission::{
    PermissionBroker, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
};
pub use prompt::{PromptDiff, PromptSection, SystemPrompt};
pub use provider::{ModelParams, ModelProvider, ModelRequest, ModelStream, ThinkingConfig};
pub use retry::{RetryConfig, RetryMiddleware, backoff_delay, parse_http_date, parse_retry_after};
pub use scheduler::{ScheduledTrigger, Scheduler, TriggerEvent, TriggerKind};
pub use subagent::{
    AgentMailbox, AgentMessage, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode,
    ChildSessionSpec, ParentChildRecord, SubAgentEvent,
};
pub use subagent_runtime::{
    ChildAgentRunner, ChildRunResult, SubagentLimits, SubagentOutcome, SubagentProgress,
    SubagentRuntime,
};
pub use testing::ScriptedProvider;
pub use tool::{
    ExecutionMode, Tool, ToolContext, ToolDefinition, ToolSpec, ToolUpdateSender, parse_tool_args,
    schema_for,
};
pub use toolkit::{SearchOutcome, ToolGroup, ToolSearchTool, Toolkit};
pub use workspace::{Workspace, WorkspaceInfo};
