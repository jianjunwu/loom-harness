use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::definition::SubagentDefinition;

/// Sink forwarded to a child runner for structured progress updates.
pub type SubagentProgress = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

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

/// Why a child run ended, passed to [`ChildAgentRunner::finalize_child`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildRunEndKind {
    /// The run returned a result and was not stopped.
    Completed,
    /// The run returned an error.
    Failed,
    /// The per-run timeout fired.
    TimedOut,
    /// The run was stopped, cancelled, or shut down.
    Cancelled,
    /// The runtime task or future was dropped before the run finished.
    Abandoned,
}

/// Finalization context handed to [`ChildAgentRunner::finalize_child`].
#[derive(Debug, Clone, Copy)]
pub struct ChildFinalizeContext<'a> {
    pub child_session_id: &'a str,
    pub definition: &'a SubagentDefinition,
    pub depth: usize,
    pub kind: ChildRunEndKind,
    /// The successful run result when one exists; `None` on failure, timeout,
    /// cancellation, or abandonment.
    pub result: Option<&'a ChildRunResult>,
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

    /// Resume a previously finished child session with a new prompt. Hosts
    /// that do not support resuming keep the default error.
    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "subagent runner does not support resume",
        ))
    }

    /// Queue steer input into a running child. Returns `true` when the input
    /// was queued, `false` when the child cannot be steered.
    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        Ok(false)
    }

    /// Finalize host-owned resources for one child run.
    ///
    /// The runtime calls this exactly once per run on every exit path:
    /// completion, failure, timeout, cancellation, and an abandoned run whose
    /// runtime future was dropped before finishing. The callback runs outside
    /// the runtime's children lock, before the concurrency permit is released,
    /// and before any terminal notification is delivered. Panics are caught and
    /// treated as returning `None`.
    ///
    /// Returning `Some(diff_summary)` fills an absent
    /// [`ChildRunResult::diff_summary`] on success and supplies the
    /// `diff_summary` of a failure notification.
    fn finalize_child(&self, _context: ChildFinalizeContext<'_>) -> Option<String> {
        None
    }
}

pub(crate) fn invoke_finalize_child(
    runner: &dyn ChildAgentRunner,
    child_session_id: &str,
    definition: &SubagentDefinition,
    depth: usize,
    kind: ChildRunEndKind,
    result: Option<&ChildRunResult>,
) -> Option<String> {
    let context = ChildFinalizeContext {
        child_session_id,
        definition,
        depth,
        kind,
        result,
    };
    std::panic::catch_unwind(AssertUnwindSafe(|| runner.finalize_child(context))).unwrap_or(None)
}
