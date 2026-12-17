use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use serde_json::Value;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::contracts::{ChildSessionLauncher, ChildSessionSpec, SubAgentEvent};
use crate::semaphore::{Semaphore, acquire_cancellable};

/// Bounds applied to a [`SubagentRuntime`]: how many child delegations may run
/// concurrently and how many turns each child run may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentLimits {
    pub max_concurrent: usize,
    pub max_turns: usize,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_turns: 20,
        }
    }
}

impl SubagentLimits {
    pub fn new(max_concurrent: usize, max_turns: usize) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
            max_turns: max_turns.max(1),
        }
    }
}

/// Sink forwarded to a child runner for structured progress updates.
pub type SubagentProgress = Arc<dyn Fn(Value) + Send + Sync>;

/// What a child run produced when it finished normally.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChildRunResult {
    pub final_text: String,
    pub diff_summary: Option<String>,
}

/// Host implementation that actually runs a child agent loop. Single-level:
/// the child is not given delegation tools again.
#[async_trait]
pub trait ChildAgentRunner: Send + Sync {
    async fn run_child(
        &self,
        child_session_id: &str,
        prompt: &str,
        max_turns: usize,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError>;
}

/// Successful outcome of a delegation, pairing the spawned child id with its
/// run result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentOutcome {
    pub child_session_id: String,
    pub result: ChildRunResult,
}

/// Coordinates child-session spawning, bounded concurrent agent runs, and
/// lifecycle event emission for sub-agent delegation.
pub struct SubagentRuntime {
    limits: SubagentLimits,
    semaphore: Semaphore,
}

impl SubagentRuntime {
    pub fn new(limits: SubagentLimits) -> Self {
        // Public fields allow constructing zero values directly; normalize
        // through the clamping constructor so limits and semaphore agree.
        let limits = SubagentLimits::new(limits.max_concurrent, limits.max_turns);
        let semaphore = Semaphore::new(limits.max_concurrent);
        Self { limits, semaphore }
    }

    pub fn limits(&self) -> &SubagentLimits {
        &self.limits
    }

    /// Run one delegation end to end. The permit is held from before
    /// `spawn_child` until after the terminal event is emitted, so concurrent
    /// callers are serialized by `limits.max_concurrent`. A spawn error
    /// returns before any `Started` event because no child id exists yet.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        let permit = acquire_cancellable(&self.semaphore, &cancel).await?;
        if cancel.is_cancelled() {
            drop(permit);
            return Err(LoomError::cancel());
        }
        let handle = match AssertUnwindSafe(launcher.spawn_child(spec))
            .catch_unwind()
            .await
        {
            Ok(result) => result?,
            Err(_) => {
                drop(permit);
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "subagent launcher panicked",
                ));
            }
        };
        if let Some(emit) = events {
            emit(SubAgentEvent::started(
                handle.child_session_id.clone(),
                handle.mode,
            ));
        }
        let run_result = AssertUnwindSafe(runner.run_child(
            &handle.child_session_id,
            prompt,
            self.limits.max_turns,
            cancel.clone(),
            progress,
        ))
        .catch_unwind()
        .await;
        let outcome = match run_result {
            Ok(Ok(result)) => {
                if let Some(emit) = events {
                    emit(SubAgentEvent::completed(
                        handle.child_session_id.clone(),
                        Some(result.final_text.clone()),
                    ));
                }
                Ok(SubagentOutcome {
                    child_session_id: handle.child_session_id,
                    result,
                })
            }
            Ok(Err(error)) => {
                if let Some(emit) = events {
                    emit(SubAgentEvent::failed(
                        handle.child_session_id.clone(),
                        error.to_string(),
                    ));
                }
                Err(error)
            }
            Err(_) => {
                let error = LoomError::new(ErrorKind::Internal, "subagent runner panicked");
                if let Some(emit) = events {
                    emit(SubAgentEvent::failed(
                        handle.child_session_id.clone(),
                        error.to_string(),
                    ));
                }
                Err(error)
            }
        };
        drop(permit);
        outcome
    }
}
