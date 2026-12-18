use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::budget::RolloutBudget;
use crate::contracts::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, ChildSessionLauncher,
    ChildSessionSpec, ChildState, ChildStatus, SubAgentEvent, TaskSpawner,
};
use crate::definition::SubagentDefinition;
use crate::semaphore::{Permit, Semaphore, acquire_cancellable};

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
            max_concurrent,
            max_turns,
            max_depth: 1,
        }
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// Sink forwarded to a child runner for structured progress updates.
pub type SubagentProgress = Arc<dyn Fn(Value) + Send + Sync>;

/// Sink receiving lifecycle events for background child runs.
pub type SubAgentEventSink = Arc<dyn Fn(SubAgentEvent) + Send + Sync>;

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
}

/// Successful outcome of a delegation, pairing the spawned child id with its
/// run result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentOutcome {
    pub child_session_id: String,
    pub result: ChildRunResult,
}

/// Handle returned immediately by a background delegation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BackgroundHandle {
    pub child_session_id: String,
    pub state: ChildState,
}

/// Coordinates child-session spawning, bounded concurrent agent runs, and
/// lifecycle event emission for sub-agent delegation.
pub struct SubagentRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    limits: SubagentLimits,
    semaphore: Semaphore,
    spawner: Option<Arc<dyn TaskSpawner>>,
    budget: Option<Arc<RolloutBudget>>,
    children: Mutex<HashMap<String, BackgroundChild>>,
    shutdown: AtomicBool,
    shutdown_cancel: CancellationToken,
}

#[derive(Clone)]
struct BackgroundChildRun {
    spec: ChildSessionSpec,
    runner: Arc<dyn ChildAgentRunner>,
    _launcher: Arc<dyn ChildSessionLauncher>,
    sink: ChildNotificationSink,
    events: Option<SubAgentEventSink>,
    progress: Option<SubagentProgress>,
    max_turns: usize,
    timeout_ms: Option<u64>,
}

struct BackgroundChild {
    state: ChildState,
    run_id: u64,
    run_seq: u64,
    stop_requested: bool,
    finishing: bool,
    cancel: Option<CancellationToken>,
    setup: BackgroundChildRun,
}

enum BackgroundAttempt {
    Initial,
    Resume,
}

enum SendAction {
    Steer(Arc<dyn ChildAgentRunner>),
    Resume {
        setup: Box<BackgroundChildRun>,
        run_id: u64,
        cancel: CancellationToken,
    },
}

impl SubagentRuntime {
    pub fn new(limits: SubagentLimits) -> Self {
        Self::with_optional_spawner(limits, None, None)
    }

    /// Build a runtime that can run background delegations through `spawner`.
    pub fn with_spawner(limits: SubagentLimits, spawner: Arc<dyn TaskSpawner>) -> Self {
        Self::with_optional_spawner(limits, Some(spawner), None)
    }

    /// Build a runtime with a task spawner and a shared rollout budget handle.
    /// The runtime exposes the handle but does not itself cancel siblings or
    /// block spawns when the budget is exhausted.
    pub fn with_spawner_and_budget(
        limits: SubagentLimits,
        spawner: Arc<dyn TaskSpawner>,
        budget: Arc<RolloutBudget>,
    ) -> Self {
        Self::with_optional_spawner(limits, Some(spawner), Some(budget))
    }

    fn with_optional_spawner(
        limits: SubagentLimits,
        spawner: Option<Arc<dyn TaskSpawner>>,
        budget: Option<Arc<RolloutBudget>>,
    ) -> Self {
        let semaphore = Semaphore::new(limits.max_concurrent);
        Self {
            inner: Arc::new(RuntimeInner {
                limits,
                semaphore,
                spawner,
                budget,
                children: Mutex::new(HashMap::new()),
                shutdown: AtomicBool::new(false),
                shutdown_cancel: CancellationToken::new(),
            }),
        }
    }

    pub fn limits(&self) -> &SubagentLimits {
        &self.inner.limits
    }

    pub fn budget(&self) -> Option<Arc<RolloutBudget>> {
        self.inner.budget.clone()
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
        validate_limits(&self.inner.limits)?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        definition.validate()?;
        validate_depth(&self.inner.limits, depth)?;
        let max_turns = definition.max_turns.unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = definition.timeout_ms;
        let permit = acquire_cancellable(&self.inner.semaphore, &cancel).await?;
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

    /// Start a delegation that runs on the configured task spawner and
    /// returns as soon as the child session has been launched and `Started`
    /// emitted. Only background children are tracked in the registry and
    /// controllable through [`Self::send_input`], [`Self::stop_child`], and
    /// [`Self::child_status`]; foreground delegations are not registered.
    ///
    /// The child holds a concurrency permit until its terminal state. The
    /// detached task uses its own cancellation token so parent-turn
    /// cancellation does not stop background children; use
    /// [`Self::stop_child`], [`Self::cancel_all_background`], or
    /// [`Self::shutdown`].
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_background(
        &self,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        mut spec: ChildSessionSpec,
        prompt: &str,
        definition: &SubagentDefinition,
        depth: usize,
        progress: Option<SubagentProgress>,
        events: Option<SubAgentEventSink>,
        notification_sink: ChildNotificationSink,
    ) -> Result<BackgroundHandle, LoomError> {
        validate_limits(&self.inner.limits)?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        definition.validate()?;
        validate_depth(&self.inner.limits, depth)?;
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let spawner = self
            .inner
            .spawner
            .clone()
            .ok_or_else(spawner_missing_error)?;
        let max_turns = definition.max_turns.unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = definition.timeout_ms;
        let permit = acquire_cancellable(&self.inner.semaphore, &self.inner.shutdown_cancel)
            .await
            .map_err(|_| shutdown_error())?;
        if self.inner.shutdown.load(Ordering::SeqCst) {
            drop(permit);
            return Err(shutdown_error());
        }
        spec.definition = definition.clone();
        spec.depth = depth;
        let handle = match AssertUnwindSafe(launcher.spawn_child(spec.clone()))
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
        let child_session_id = handle.child_session_id.clone();
        let setup = BackgroundChildRun {
            spec,
            runner,
            _launcher: launcher.clone(),
            sink: notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        let cancel = CancellationToken::new();
        let rollback = {
            let mut children = self.inner.lock_children();
            if self.inner.shutdown.load(Ordering::SeqCst) {
                Some(shutdown_error())
            } else if children.contains_key(&child_session_id) {
                Some(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("background child session `{child_session_id}` is already tracked"),
                ))
            } else {
                children.insert(
                    child_session_id.clone(),
                    BackgroundChild {
                        state: ChildState::Running,
                        run_id: 1,
                        run_seq: 1,
                        stop_requested: false,
                        finishing: false,
                        cancel: Some(cancel.clone()),
                        setup: setup.clone(),
                    },
                );
                None
            }
        };
        if let Some(error) = rollback {
            drop(permit);
            let _ = AssertUnwindSafe(launcher.abort_child(&child_session_id))
                .catch_unwind()
                .await;
            return Err(error);
        }
        if let Some(emit) = &setup.events {
            emit(SubAgentEvent::started(
                child_session_id.clone(),
                handle.mode,
            ));
        }
        let inner = self.inner.clone();
        let task_child_id = child_session_id.clone();
        let task_prompt = prompt.to_string();
        spawner.spawn(Box::pin(async move {
            run_background_attempt(
                inner,
                task_child_id,
                1,
                task_prompt,
                cancel,
                setup,
                BackgroundAttempt::Initial,
                Some(permit),
            )
            .await;
        }));
        Ok(BackgroundHandle {
            child_session_id,
            state: ChildState::Running,
        })
    }

    /// Register an existing finished child session so a later
    /// [`Self::send_input`] cold-resumes it without spawning a new session.
    ///
    /// The entry starts in `Stopped` with no cancellation token and zeroed run
    /// ids; the first `send_input` starts a resume run via
    /// [`ChildAgentRunner::resume_child`]. Duplicate ids are rejected.
    #[allow(clippy::too_many_arguments)]
    pub fn register_resumable_child(
        &self,
        child_session_id: &str,
        spec: ChildSessionSpec,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        progress: Option<SubagentProgress>,
        events: Option<SubAgentEventSink>,
        notification_sink: ChildNotificationSink,
    ) -> Result<(), LoomError> {
        validate_limits(&self.inner.limits)?;
        if child_session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child session id must not be empty",
            ));
        }
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        spec.definition.validate()?;
        let depth = spec.depth;
        validate_depth(&self.inner.limits, depth)?;
        let max_turns = spec
            .definition
            .max_turns
            .unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = spec.definition.timeout_ms;
        let setup = BackgroundChildRun {
            spec,
            runner,
            _launcher: launcher,
            sink: notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        if children.contains_key(child_session_id) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("background child session `{child_session_id}` is already tracked"),
            ));
        }
        children.insert(
            child_session_id.to_string(),
            BackgroundChild {
                state: ChildState::Stopped,
                run_id: 0,
                run_seq: 0,
                stop_requested: false,
                finishing: false,
                cancel: None,
                setup,
            },
        );
        Ok(())
    }

    /// Send input to a tracked background child.
    ///
    /// A running child receives the input through [`ChildAgentRunner::steer_child`].
    /// A finished child (completed, failed, or stopped) starts a new background
    /// run for the same child session via [`ChildAgentRunner::resume_child`]
    /// without launching a new session; `Started` is emitted again for each
    /// resumed run.
    pub fn send_input(&self, child_session_id: &str, text: &str) -> Result<(), LoomError> {
        validate_limits(&self.inner.limits)?;
        if text.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let mut action = self.prepare_send_action(child_session_id)?;
        let steer_runner = match &action {
            SendAction::Steer(runner) => Some(runner.clone()),
            SendAction::Resume { .. } => None,
        };
        if let Some(runner) = steer_runner {
            let steered = std::panic::catch_unwind(AssertUnwindSafe(|| {
                runner.steer_child(child_session_id, text)
            }));
            match steered {
                Ok(Ok(true)) => return Ok(()),
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        "subagent runner panicked while steering child",
                    ));
                }
                Ok(Ok(false)) => {
                    // The run may have finished in the race; recheck state
                    // before deciding whether resume is now legal.
                    action = self.prepare_send_action(child_session_id)?;
                    if matches!(action, SendAction::Steer(_)) {
                        return Err(LoomError::new(
                            ErrorKind::InvalidRequest,
                            format!("child session `{child_session_id}` is not steerable"),
                        ));
                    }
                }
            }
        }
        let SendAction::Resume {
            setup,
            run_id,
            cancel,
        } = action
        else {
            unreachable!();
        };
        let spawner = self
            .inner
            .spawner
            .clone()
            .ok_or_else(spawner_missing_error)?;
        if let Some(emit) = &setup.events {
            emit(SubAgentEvent::started(
                child_session_id.to_string(),
                setup.spec.mode,
            ));
        }
        let inner = self.inner.clone();
        let task_child_id = child_session_id.to_string();
        let task_text = text.to_string();
        spawner.spawn(Box::pin(async move {
            run_background_attempt(
                inner,
                task_child_id,
                run_id,
                task_text,
                cancel,
                *setup,
                BackgroundAttempt::Resume,
                None,
            )
            .await;
        }));
        Ok(())
    }

    fn prepare_send_action(&self, child_session_id: &str) -> Result<SendAction, LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let child = children.get_mut(child_session_id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        if child.finishing {
            return Err(still_stopping_error(child_session_id));
        }
        if child.state == ChildState::Running {
            return Ok(SendAction::Steer(child.setup.runner.clone()));
        }
        if child.cancel.is_some() {
            // A stopped run has not finished unwinding yet; resuming now would
            // write the same child session concurrently.
            return Err(still_stopping_error(child_session_id));
        }
        if self.inner.spawner.is_none() {
            return Err(spawner_missing_error());
        }
        child.run_seq = child.run_seq.wrapping_add(1);
        let run_id = child.run_seq;
        child.run_id = run_id;
        let cancel = CancellationToken::new();
        child.state = ChildState::Running;
        child.stop_requested = false;
        child.cancel = Some(cancel.clone());
        Ok(SendAction::Resume {
            setup: Box::new(child.setup.clone()),
            run_id,
            cancel,
        })
    }

    /// Stop a running background child by cancelling its token and marking the
    /// terminal result silent: state becomes `Stopped` and no parent
    /// notification is emitted. Returns immediately without waiting for the
    /// child task to unwind.
    pub fn stop_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        let token = {
            let mut children = self.inner.lock_children();
            let child = children.get_mut(child_session_id).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                )
            })?;
            if child.state != ChildState::Running {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` is not running"),
                ));
            }
            child.stop_requested = true;
            child.state = ChildState::Stopped;
            child.cancel.clone()
        };
        if let Some(token) = token {
            token.cancel();
        }
        Ok(())
    }

    /// Current state of a tracked background child, or `None` for an unknown id.
    pub fn child_status(&self, child_session_id: &str) -> Option<ChildStatus> {
        let children = self.inner.lock_children();
        children.get(child_session_id).map(|child| ChildStatus {
            child_session_id: child_session_id.to_string(),
            state: child.state,
        })
    }

    /// Cancel every running background child silently and refuse future
    /// background launches and sends.
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.shutdown_cancel.cancel();
        self.inner.cancel_all_background();
    }

    /// Cancel every running background child without shutting the runtime down.
    pub fn cancel_all_background(&self) {
        self.inner.cancel_all_background();
    }
}

impl Drop for SubagentRuntime {
    fn drop(&mut self) {
        self.inner.cancel_all_background();
    }
}

impl RuntimeInner {
    fn lock_children(&self) -> std::sync::MutexGuard<'_, HashMap<String, BackgroundChild>> {
        self.children.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancel_all_background(&self) {
        let tokens = {
            let mut children = self.lock_children();
            let mut tokens = Vec::new();
            for child in children.values_mut() {
                if child.finishing {
                    continue;
                }
                if let Some(token) = child.cancel.clone() {
                    child.stop_requested = true;
                    child.state = ChildState::Stopped;
                    tokens.push(token);
                }
            }
            tokens
        };
        for token in tokens {
            token.cancel();
        }
    }
}

fn validate_limits(limits: &SubagentLimits) -> Result<(), LoomError> {
    for (name, value) in [
        ("max_concurrent", limits.max_concurrent),
        ("max_turns", limits.max_turns),
        ("max_depth", limits.max_depth),
    ] {
        if value == 0 {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!("subagent {name} must be at least 1"),
            ));
        }
    }
    Ok(())
}

fn validate_depth(limits: &SubagentLimits, depth: usize) -> Result<(), LoomError> {
    if depth == 0 {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "subagent depth must be at least 1",
        ));
    }
    if depth > limits.max_depth {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent depth {depth} exceeds max_depth {}",
                limits.max_depth
            ),
        ));
    }
    Ok(())
}

fn still_stopping_error(child_session_id: &str) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("child session `{child_session_id}` is still stopping"),
    )
}

fn shutdown_error() -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, "subagent runtime is shut down")
}

fn spawner_missing_error() -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        "background delegation requires a task spawner; construct SubagentRuntime::with_spawner",
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_background_attempt(
    inner: Arc<RuntimeInner>,
    child_session_id: String,
    run_id: u64,
    prompt: String,
    cancel: CancellationToken,
    setup: BackgroundChildRun,
    attempt: BackgroundAttempt,
    permit: Option<Permit>,
) {
    let permit = match permit {
        Some(permit) => Some(permit),
        None => match acquire_cancellable(&inner.semaphore, &cancel).await {
            Ok(permit) => Some(permit),
            Err(error) => {
                finish_background_run(&inner, &child_session_id, run_id, &setup, Err(error), None);
                return;
            }
        },
    };
    let result = if cancel.is_cancelled() {
        Err(LoomError::cancel())
    } else {
        let run_spec = ChildRunSpec {
            child_session_id: child_session_id.clone(),
            definition: setup.spec.definition.clone(),
            depth: setup.spec.depth,
            prompt,
            max_turns: setup.max_turns,
            timeout_ms: setup.timeout_ms,
        };
        let runner = setup.runner.clone();
        let progress = setup.progress.clone();
        let run_cancel = cancel.clone();
        let run = async move {
            match attempt {
                BackgroundAttempt::Initial => {
                    runner.run_child(run_spec, run_cancel, progress).await
                }
                BackgroundAttempt::Resume => {
                    runner.resume_child(run_spec, run_cancel, progress).await
                }
            }
        };
        let guarded = AssertUnwindSafe(run).catch_unwind();
        futures::pin_mut!(guarded);
        match setup.timeout_ms {
            Some(timeout_ms) => {
                let delay = futures_timer::Delay::new(Duration::from_millis(timeout_ms));
                futures::pin_mut!(delay);
                match futures::future::select(guarded, delay).await {
                    futures::future::Either::Left((Ok(result), _)) => result,
                    futures::future::Either::Left((Err(_), _)) => Err(LoomError::new(
                        ErrorKind::Internal,
                        "subagent runner panicked",
                    )),
                    futures::future::Either::Right(_) => {
                        cancel.cancel();
                        Err(LoomError::new(
                            ErrorKind::ToolTimeout,
                            format!("subagent timed out after {timeout_ms}ms"),
                        ))
                    }
                }
            }
            None => match guarded.await {
                Ok(result) => result,
                Err(_) => Err(LoomError::new(
                    ErrorKind::Internal,
                    "subagent runner panicked",
                )),
            },
        }
    };
    finish_background_run(&inner, &child_session_id, run_id, &setup, result, permit);
}

fn finish_background_run(
    inner: &RuntimeInner,
    child_session_id: &str,
    run_id: u64,
    setup: &BackgroundChildRun,
    mut result: Result<ChildRunResult, LoomError>,
    permit: Option<Permit>,
) {
    let known;
    let stopped;
    {
        let mut children = inner.lock_children();
        match children.get_mut(child_session_id) {
            Some(child) if child.run_id == run_id => {
                known = true;
                stopped = child.stop_requested || inner.shutdown.load(Ordering::SeqCst);
                if stopped && result.is_ok() {
                    result = Err(LoomError::cancel());
                }
                child.state = if stopped {
                    ChildState::Stopped
                } else if result.is_ok() {
                    ChildState::Completed
                } else {
                    ChildState::Failed
                };
                child.finishing = true;
            }
            // A stale completion must stay silent.
            _ => {
                known = false;
                stopped = true;
            }
        }
    }
    if stopped && result.is_ok() {
        result = Err(LoomError::cancel());
    }
    match &result {
        Ok(run_result) => {
            if let Some(emit) = &setup.events {
                emit(SubAgentEvent::completed(
                    child_session_id.to_string(),
                    Some(run_result.final_text.clone()),
                ));
            }
        }
        Err(error) => {
            if let Some(emit) = &setup.events {
                emit(SubAgentEvent::failed(
                    child_session_id.to_string(),
                    error.to_string(),
                ));
            }
        }
    }
    drop(permit);
    if !stopped && !inner.shutdown.load(Ordering::SeqCst) {
        let definition = {
            let name = setup.spec.definition.name.trim();
            (!name.is_empty()).then(|| setup.spec.definition.name.clone())
        };
        match result {
            Ok(run_result) => (setup.sink)(ChildNotification {
                child_session_id: child_session_id.to_string(),
                kind: ChildNotificationKind::Completed,
                text: run_result.final_text,
                definition,
                diff_summary: run_result.diff_summary,
            }),
            Err(error) => (setup.sink)(ChildNotification {
                child_session_id: child_session_id.to_string(),
                kind: ChildNotificationKind::Failed,
                text: error.to_string(),
                definition,
                diff_summary: None,
            }),
        }
    }
    if known {
        let mut children = inner.lock_children();
        if let Some(child) = children.get_mut(child_session_id)
            && child.run_id == run_id
            && child.finishing
        {
            child.finishing = false;
            child.cancel = None;
        }
    }
}
