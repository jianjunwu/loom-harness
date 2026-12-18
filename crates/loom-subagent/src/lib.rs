//! Bounded sub-agent delegation contracts and runtime.

mod contracts;
mod runtime;
mod semaphore;

pub use contracts::{
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec,
    ParentChildRecord, SubAgentEvent,
};
pub use runtime::{
    ChildAgentRunner, ChildRunResult, SubagentLimits, SubagentOutcome, SubagentProgress,
    SubagentRuntime,
};
