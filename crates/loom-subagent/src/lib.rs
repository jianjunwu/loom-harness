//! Bounded sub-agent delegation contracts and runtime.

mod budget;
mod contracts;
mod definition;
mod runner;
mod runtime;
mod semaphore;
mod tools;

pub use budget::{RolloutBudget, RolloutBudgetConfig};
pub use contracts::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, ChildSessionHandle,
    ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, ChildState, ChildStatus,
    ParentChildRecord, SubAgentEvent, TaskSpawner,
};
pub use definition::{SubagentDefinition, SubagentRegistry, validate_definition};
pub use runner::{
    ChildAgentRunner, ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildRunSpec,
    SubagentProgress,
};
pub use runtime::{
    BackgroundHandle, SendInputOutcome, SubAgentEventSink, SubagentLimits, SubagentOutcome,
    SubagentRuntime,
};
pub use tools::{DELEGATE_TOOL_NAME, apply_tool_filter, ensure_toolset_non_empty};
