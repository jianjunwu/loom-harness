use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use serde_json::Value;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::contracts::{ChildSessionLauncher, ChildSessionSpec, SubAgentEvent};
use crate::definition::SubagentDefinition;
use crate::semaphore::{Semaphore, acquire_cancellable};

/// Bounds applied to a [`SubagentRuntime`]: how many child delegations may run
/// concurrently, how many turns each child run may take by default, and how
/// deep nested delegation may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentLimits {
    pub max_concurrent: usize,
    pub max_turns: usize,
    /// Maximum allowed child depth. Root is 0, a direct child is 1.
    pub max_depth: usize,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_turns: 20,
            max_depth: 1,
        }
    }
}

impl SubagentLimits {
    pub fn new(max_concurrent: usize, max_turns: usize) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
            max_turns: max_turns.max(1),
            max_depth: 1,
        }
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth.max(1);
        self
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

/// Resolved inputs for one child run, assembled by the runtime from the
/// definition and call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRunSpec {
    pub child_session_id: String,
    pub definition: SubagentDefinition,
    pub depth: usize,
    pub prompt: String,
    pub max_turns: usize,
    pub timeout_ms: Option<u64>,
}

/// Host implementation that actually runs a child agent loop. The host
/// assembles the child from `spec.definition`; nested delegation is bounded by
/// depth and the framework tool filter removes `delegate` at the depth limit.
#[async_trait]
pub trait ChildAgentRunner: Send + Sync {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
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
        let limits = SubagentLimits::new(limits.max_concurrent, limits.max_turns)
            .with_max_depth(limits.max_depth);
        let semaphore = Semaphore::new(limits.max_concurrent);
        Self { limits, semaphore }
    }

    pub fn limits(&self) -> &SubagentLimits {
        &self.limits
    }

    /// Run one single-level delegation end to end with the default definition
    /// at depth 1. The permit is held from before `spawn_child` until after the
    /// terminal event is emitted, so concurrent callers are serialized by
    /// `limits.max_concurrent`. A spawn error returns before any `Started`
    /// event because no child id exists yet.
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
        let definition = SubagentDefinition::default();
        self.delegate_with_definition(
            launcher,
            runner,
            spec,
            prompt,
            &definition,
            1,
            cancel,
            progress,
            events,
        )
        .await
    }

    /// Run one delegation at `depth` using the default definition.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_with_depth(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        spec: ChildSessionSpec,
        prompt: &str,
        depth: usize,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = SubagentDefinition::default();
        self.delegate_with_definition(
            launcher,
            runner,
            spec,
            prompt,
            &definition,
            depth,
            cancel,
            progress,
            events,
        )
        .await
    }

    /// Run one delegation using a resolved definition.
    ///
    /// The definition is validated and `depth` is checked against
    /// `limits.max_depth` before acquiring a permit. The definition's
    /// `max_turns` overrides the runtime default and its `timeout_ms` races
    /// the child run against a timer; on timeout the child's cancellation token
    /// fires, a `Failed` event is emitted, and a `ToolTimeout` error returns.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_with_definition(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        mut spec: ChildSessionSpec,
        prompt: &str,
        definition: &SubagentDefinition,
        depth: usize,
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
        definition.validate()?;
        if depth > self.limits.max_depth {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent depth {depth} exceeds max_depth {}",
                    self.limits.max_depth
                ),
            ));
        }
        let max_turns = definition.max_turns.unwrap_or(self.limits.max_turns).max(1);
        let timeout_ms = definition.timeout_ms;
        let permit = acquire_cancellable(&self.semaphore, &cancel).await?;
        if cancel.is_cancelled() {
            drop(permit);
            return Err(LoomError::cancel());
        }
        spec.definition = definition.clone();
        spec.depth = depth;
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
        let child_cancel = cancel.child_token();
        let run_spec = ChildRunSpec {
            child_session_id: handle.child_session_id.clone(),
            definition: definition.clone(),
            depth,
            prompt: prompt.to_string(),
            max_turns,
            timeout_ms,
        };
        let run_result = {
            let run = AssertUnwindSafe(runner.run_child(run_spec, child_cancel.clone(), progress))
                .catch_unwind();
            futures::pin_mut!(run);
            match timeout_ms {
                Some(timeout_ms) => {
                    let delay = futures_timer::Delay::new(Duration::from_millis(timeout_ms));
                    futures::pin_mut!(delay);
                    match futures::future::select(run, delay).await {
                        futures::future::Either::Left((result, _)) => result,
                        futures::future::Either::Right(_) => {
                            child_cancel.cancel();
                            Ok(Err(LoomError::new(
                                ErrorKind::ToolTimeout,
                                format!("subagent timed out after {timeout_ms}ms"),
                            )))
                        }
                    }
                }
                None => run.await,
            }
        };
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
