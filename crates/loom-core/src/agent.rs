use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use futures::future::Either;
use futures::{FutureExt, StreamExt};
use tracing::Instrument;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorPhase, LoomError};
use crate::event::{AgentEndReason, AgentEvent, ModelEvent};
use crate::guard::{guard_hook, guarded, panic_error};
use crate::hooks::{Hook, HookDecision, HookEvent, HookRegistry};
use crate::message::{AgentInput, ContentBlock, Message, ToolResult};
use crate::middleware::{Middleware, MiddlewareRegistry};
use crate::output::{BlobStore, OutputBudgetConfig};
use crate::permission::{PermissionBroker, PermissionMode, PermissionPolicy};
use crate::prompt::SystemPrompt;
use crate::provider::{ModelParams, ModelProvider, ModelRequest, ModelStream};
use crate::tool::{ExecutionMode, Tool, ToolDefinition, ToolUpdateSender};
use crate::tool_exec::{ToolExec, ToolOutcome, run_tool_call};
use crate::toolkit::Toolkit;

/// Stream of events emitted by an [`Agent`] run.
pub type AgentRun = futures::stream::BoxStream<'static, AgentEvent>;

/// Configuration for an [`Agent`]. `Debug` is omitted because the blob store
/// is a trait object.
#[derive(Clone, Default)]
pub struct AgentConfig {
    pub model: String,
    pub params: ModelParams,
    pub max_turns: Option<usize>,
    pub system_prompt: SystemPrompt,
    pub blob_store: Option<Arc<dyn BlobStore>>,
    pub output_budget: Option<OutputBudgetConfig>,
    pub permission_mode: PermissionMode,
    pub permission_policy: Option<Arc<dyn PermissionPolicy>>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
}

/// Queue of user inputs injected between turns (pi-style steering).
#[derive(Clone, Default)]
pub struct SteeringQueue {
    inner: Arc<Mutex<VecDeque<AgentInput>>>,
}

impl SteeringQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, input: impl Into<AgentInput>) {
        let mut queue = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        queue.push_back(input.into());
    }

    pub fn drain_all(&self) -> Vec<AgentInput> {
        let mut queue = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        queue.drain(..).collect()
    }

    pub fn is_empty(&self) -> bool {
        let queue = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        queue.is_empty()
    }
}

/// A pi-style minimal agent loop: provider stream + tools + hooks + steering.
#[derive(Clone)]
pub struct Agent {
    provider: Arc<dyn ModelProvider>,
    tools: Vec<Arc<dyn Tool>>,
    toolkit: Option<Toolkit>,
    hooks: HookRegistry,
    middlewares: MiddlewareRegistry,
    config: AgentConfig,
    steering: SteeringQueue,
}

/// Builder for [`Agent`].
#[derive(Clone)]
pub struct AgentBuilder {
    provider: Arc<dyn ModelProvider>,
    model: String,
    tools: Vec<Arc<dyn Tool>>,
    toolkit: Option<Toolkit>,
    hooks: HookRegistry,
    middlewares: MiddlewareRegistry,
    params: ModelParams,
    max_turns: Option<usize>,
    system_prompt: SystemPrompt,
    blob_store: Option<Arc<dyn BlobStore>>,
    output_budget: Option<OutputBudgetConfig>,
    permission_mode: PermissionMode,
    permission_policy: Option<Arc<dyn PermissionPolicy>>,
    permission_broker: Option<Arc<dyn PermissionBroker>>,
}

impl AgentBuilder {
    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// When set, the toolkit owns tool visibility and execution and takes
    /// precedence over `tool`/`tools` if both are configured.
    pub fn toolkit(mut self, toolkit: Toolkit) -> Self {
        self.toolkit = Some(toolkit);
        self
    }

    pub fn blob_store(mut self, store: Arc<dyn BlobStore>) -> Self {
        self.blob_store = Some(store);
        self
    }

    pub fn output_budget(mut self, budget: OutputBudgetConfig) -> Self {
        self.output_budget = Some(budget);
        self
    }

    pub fn permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    pub fn permission_policy(mut self, policy: Arc<dyn PermissionPolicy>) -> Self {
        self.permission_policy = Some(policy);
        self
    }

    pub fn permission_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.permission_broker = Some(broker);
        self
    }

    pub fn hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.add(hook);
        self
    }

    pub fn hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.middlewares.add(middleware);
        self
    }

    pub fn middlewares(mut self, middlewares: MiddlewareRegistry) -> Self {
        self.middlewares = middlewares;
        self
    }

    pub fn params(mut self, params: ModelParams) -> Self {
        self.params = params;
        self
    }

    pub fn max_turns(mut self, max_turns: usize) -> Self {
        self.max_turns = Some(max_turns);
        self
    }

    pub fn system_prompt(mut self, system_prompt: SystemPrompt) -> Self {
        self.system_prompt = system_prompt;
        self
    }

    pub fn build(self) -> Agent {
        Agent {
            provider: self.provider,
            tools: self.tools,
            toolkit: self.toolkit,
            hooks: self.hooks,
            middlewares: self.middlewares,
            config: AgentConfig {
                model: self.model,
                params: self.params,
                max_turns: self.max_turns,
                system_prompt: self.system_prompt,
                blob_store: self.blob_store,
                output_budget: self.output_budget,
                permission_mode: self.permission_mode,
                permission_policy: self.permission_policy,
                permission_broker: self.permission_broker,
            },
            steering: SteeringQueue::new(),
        }
    }
}

impl Agent {
    pub fn builder(provider: Arc<dyn ModelProvider>, model: impl Into<String>) -> AgentBuilder {
        AgentBuilder {
            provider,
            model: model.into(),
            tools: Vec::new(),
            toolkit: None,
            hooks: HookRegistry::new(),
            middlewares: MiddlewareRegistry::new(),
            params: ModelParams::default(),
            max_turns: None,
            system_prompt: SystemPrompt::default(),
            blob_store: None,
            output_budget: None,
            permission_mode: PermissionMode::default(),
            permission_policy: None,
            permission_broker: None,
        }
    }

    pub fn new(
        provider: Arc<dyn ModelProvider>,
        tools: Vec<Arc<dyn Tool>>,
        hooks: HookRegistry,
        config: AgentConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            toolkit: None,
            hooks,
            middlewares: MiddlewareRegistry::new(),
            config,
            steering: SteeringQueue::new(),
        }
    }

    pub fn steer(&self, input: impl Into<AgentInput>) {
        self.steering.push(input);
    }

    /// Runs the agent and deserializes the final answer into `T`. The schema is
    /// sent natively when the provider supports it, and a `final_answer` tool
    /// carries the schema as a fallback for providers that do not.
    pub async fn run_structured<T>(
        &self,
        context: Vec<Message>,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
    ) -> Result<T, LoomError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema,
    {
        crate::structured::run_structured(self, context, input.into(), cancel).await
    }

    pub(crate) fn with_structured_output(
        &self,
        tool: Arc<dyn Tool>,
        schema: serde_json::Value,
    ) -> Agent {
        let mut derived = self.clone();
        derived.config.params.response_schema = Some(schema);
        match &mut derived.toolkit {
            Some(toolkit) => derived.toolkit = Some(toolkit.with_tool(tool)),
            None => derived.tools.push(tool),
        }
        derived
    }

    /// Lazily runs the loop; the returned stream drives execution when polled.
    pub fn run(
        &self,
        context: Vec<Message>,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
    ) -> AgentRun {
        let agent = self.clone();
        let mut input: AgentInput = input.into();
        // Libraries only emit spans; the host installs any subscriber/exporter.
        // `debug_span!` keeps default filtering quiet so embedding hosts are
        // not flooded unless they opt in.
        let run_span = tracing::debug_span!(
            "agent.run",
            model = %agent.config.model,
            provider = %agent.provider.name(),
        );
        let mut inner = Box::pin(async_stream::stream! {
            let Agent {
                provider,
                tools,
                toolkit,
                hooks,
                middlewares,
                config,
                steering,
            } = agent;

            yield AgentEvent::AgentStart;
            if let Err(e) = guard_hook(hooks.emit(&HookEvent::AgentStart)).await {
                yield AgentEvent::Error { error: e };
                yield AgentEvent::AgentEnd { reason: AgentEndReason::Error };
                return;
            }

            if let Err(e) = guard_hook(hooks.transform_input(&mut input)).await {
                let _ = guard_hook(
                    hooks.emit(&HookEvent::AgentEnd {
                        reason: AgentEndReason::Error,
                    }),
                )
                .await;
                yield AgentEvent::Error { error: e };
                yield AgentEvent::AgentEnd { reason: AgentEndReason::Error };
                return;
            }

            let mut messages = context;
            if !input.is_empty() {
                messages.push(input.to_user_message());
            }

            let mut turn: usize = 0;

            let end_reason = 'run: loop {
                if cancel.is_cancelled() {
                    break 'run AgentEndReason::Cancelled;
                }
                if let Some(max) = config.max_turns
                    && turn >= max
                {
                    break 'run AgentEndReason::MaxTurns;
                }
                turn += 1;
                let turn_span = tracing::debug_span!("agent.turn", turn);

                if let Err(e) = guard_hook(hooks.transform_context(&mut messages))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }

                // System prompt is assembled fresh per turn: config sections,
                // hook mutation, middleware wrapping, then rendered for the wire.
                let mut prompt = config.system_prompt.clone();
                if let Err(e) = guard_hook(hooks.on_system_prompt(&mut prompt.sections))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                let prompt = match guarded(
                    ErrorPhase::Middleware,
                    "middleware",
                    middlewares.run_system_prompt(prompt, |prompt| Box::pin(async move { prompt })),
                )
                .instrument(turn_span.clone())
                .await
                {
                    Ok(prompt) => prompt,
                    Err(error) => {
                        yield AgentEvent::Error { error };
                        break 'run AgentEndReason::Error;
                    }
                };
                let rendered_system = prompt.render();
                if let Err(e) = guard_hook(
                    hooks.emit(&HookEvent::SystemPromptAssembled {
                        prompt: rendered_system.clone(),
                    }),
                )
                .instrument(turn_span.clone())
                .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }

                let mut request = ModelRequest {
                    model: config.model.clone(),
                    system: if rendered_system.is_empty() {
                        None
                    } else {
                        Some(rendered_system)
                    },
                    messages: messages.clone(),
                    tools: match &toolkit {
                        Some(toolkit) => toolkit.active_definitions(),
                        None => tools
                            .iter()
                            .map(|t| {
                                let spec = t.spec();
                                ToolDefinition::from(&spec)
                            })
                            .collect(),
                    },
                    params: config.params.clone(),
                    cancel: cancel.clone(),
                };

                match guard_hook(hooks.before_model_call(&mut request))
                    .instrument(turn_span.clone())
                    .await
                {
                    Ok(HookDecision::Continue) => {}
                    Ok(HookDecision::Deny(reason)) => {
                        yield AgentEvent::Error {
                            error: LoomError::provider(format!("model call denied: {reason}")),
                        };
                        break 'run AgentEndReason::Error;
                    }
                    // Model calls have no approval channel; fail closed.
                    Ok(HookDecision::Ask(reason)) => {
                        yield AgentEvent::Error {
                            error: LoomError::provider(format!("model call denied: {reason}")),
                        };
                        break 'run AgentEndReason::Error;
                    }
                    Err(e) => {
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                }

                yield AgentEvent::TurnStart { turn };
                if let Err(e) = guard_hook(hooks.emit(&HookEvent::TurnStart { turn }))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                yield AgentEvent::MessageStart {
                    message: Message::assistant(Vec::new()),
                };
                if let Err(e) = guard_hook(hooks.emit(&HookEvent::ModelCallStart {
                    model: request.model.clone(),
                }))
                .instrument(turn_span.clone())
                .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }

                let assistant = {
                    let model_span = tracing::debug_span!(
                        parent: &turn_span,
                        "model.call",
                        model = %request.model,
                        error = tracing::field::Empty,
                    );
                    let provider_for_call = provider.clone();
                let call_fut = middlewares.run_model_call(request, move |req| {
                    let provider = provider_for_call.clone();
                    Box::pin(async move {
                        // Provider panics are contained here (sync construction)
                        // or in next_or_cancel (stream polling) and surface as a
                        // terminal stream error with phase Stream.
                        match guarded(
                            ErrorPhase::Stream,
                            "model provider",
                            async move { provider.stream(req) },
                        )
                        .await
                        {
                            Ok(stream) => stream,
                            Err(error) => {
                                let stream: ModelStream = Box::pin(futures::stream::once(
                                    async move { ModelEvent::Error(error) },
                                ));
                                stream
                            }
                        }
                    })
                });
                let guarded_call = guarded(ErrorPhase::Middleware, "middleware", call_fut);
                let mut guarded_call = Box::pin(guarded_call);
                let cancel_fut = cancel.cancelled();
                futures::pin_mut!(cancel_fut);
                let mut model_stream = match futures::future::select(
                    guarded_call.as_mut().instrument(model_span.clone()),
                    cancel_fut,
                )
                .await
                {
                    Either::Left((Ok(stream), _)) => stream,
                    Either::Left((Err(error), _)) => {
                        record_model_error(&model_span, &error);
                        yield AgentEvent::Error { error };
                        break 'run AgentEndReason::Error;
                    }
                    Either::Right((_, _)) => break 'run AgentEndReason::Cancelled,
                };

                'stream: loop {
                    match next_or_cancel(&mut model_stream, &cancel)
                        .instrument(model_span.clone())
                        .await
                    {
                        NextEvent::Cancelled => break 'run AgentEndReason::Cancelled,
                        NextEvent::Panicked(error) => {
                            record_model_error(&model_span, &error);
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                        NextEvent::Ended => {
                            let error = LoomError::provider(
                                "model stream ended without terminal message",
                            );
                            record_model_error(&model_span, &error);
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                        NextEvent::Event(event) => match event {
                            ModelEvent::Message(mut msg) => {
                                if let Err(e) = guard_hook(hooks.after_model_call(&mut msg))
                                    .instrument(turn_span.clone())
                                    .await
                                {
                                    yield AgentEvent::Error { error: e };
                                    break 'run AgentEndReason::Error;
                                }
                                if let Err(e) = guard_hook(hooks.emit(&HookEvent::ModelCallEnd {
                                    message: msg.clone(),
                                }))
                                .instrument(turn_span.clone())
                                .await
                                {
                                    yield AgentEvent::Error { error: e };
                                    break 'run AgentEndReason::Error;
                                }
                                messages.push(msg.clone());
                                yield AgentEvent::MessageEnd {
                                    message: msg.clone(),
                                };
                                break 'stream msg;
                            }
                            ModelEvent::Error(error) => {
                                record_model_error(&model_span, &error);
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                            ModelEvent::RetryStart {
                                attempt,
                                delay_ms,
                                reason,
                            } => {
                                yield AgentEvent::RetryStart {
                                    attempt,
                                    delay_ms,
                                    reason,
                                };
                            }
                            ModelEvent::RetryEnd { attempt, outcome } => {
                                yield AgentEvent::RetryEnd { attempt, outcome };
                            }
                            ModelEvent::CompactionStart { trigger } => {
                                yield AgentEvent::CompactionStart { trigger };
                            }
                            ModelEvent::CompactionEnd {
                                trigger,
                                outcome,
                                error,
                            } => {
                                yield AgentEvent::CompactionEnd {
                                    trigger,
                                    outcome,
                                    error,
                                };
                            }
                            other => {
                                if let Some(delta) = other.to_delta() {
                                    yield AgentEvent::MessageUpdate { delta };
                                }
                            }
                        },
                    }
                }
                };

                if cancel.is_cancelled() {
                    break 'run AgentEndReason::Cancelled;
                }

                let tool_calls: Vec<(String, String, serde_json::Value)> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => Some((id.clone(), name.clone(), arguments.clone())),
                        _ => None,
                    })
                    .collect();
                let has_tool_calls = !tool_calls.is_empty();

                if has_tool_calls {
                    // Snapshot active tools once per batch so every call sees a
                    // consistent set; tool_search activations apply next turn.
                    let active_tools: Vec<Arc<dyn Tool>> = match &toolkit {
                        Some(toolkit) => toolkit.active_tools(),
                        None => tools.clone(),
                    };
                    let sequential = tool_calls.iter().any(|(_, name, _)| {
                        active_tools
                            .iter()
                            .find(|t| t.name() == name)
                            .map(|t| t.execution_mode() == ExecutionMode::Sequential)
                            .unwrap_or(false)
                    });
                    let exec = ToolExec {
                        tools: active_tools,
                        hooks: hooks.clone(),
                        middlewares: middlewares.clone(),
                        config: config.clone(),
                        cancel: cancel.clone(),
                    };

                    if sequential {
                        let mut results: Vec<(String, String, ToolResult)> = Vec::new();
                        let mut cancelled = false;
                        for (id, name, arguments) in &tool_calls {
                            yield AgentEvent::ToolExecutionStart {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                arguments: arguments.clone(),
                            };
                            if let Err(e) = guard_hook(hooks.emit(&HookEvent::ToolCallStart {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                arguments: arguments.clone(),
                            }))
                            .instrument(turn_span.clone())
                            .await
                            {
                                yield AgentEvent::Error { error: e };
                                break 'run AgentEndReason::Error;
                            }
                            let (tx, mut rx) =
                                futures::channel::mpsc::unbounded::<serde_json::Value>();
                            let mut call_fut = Box::pin(
                                run_tool_call(
                                    exec.clone(),
                                    id.clone(),
                                    name.clone(),
                                    arguments.clone(),
                                    Some(ToolUpdateSender::new(tx)),
                                )
                                .instrument(turn_span.clone()),
                            );
                            let mut updates_open = true;
                            let outcome = loop {
                                if !updates_open {
                                    break call_fut.as_mut().await;
                                }
                                let step = {
                                    let next_update = rx.next();
                                    futures::pin_mut!(next_update);
                                    match futures::future::select(call_fut.as_mut(), next_update)
                                        .await
                                    {
                                        Either::Left((outcome, _)) => Ok(outcome),
                                        Either::Right((update, _)) => Err(update),
                                    }
                                };
                                match step {
                                    Ok(outcome) => break outcome,
                                    Err(Some(update)) => {
                                        yield AgentEvent::ToolExecutionUpdate {
                                            tool_call_id: id.clone(),
                                            tool_name: name.clone(),
                                            update,
                                        };
                                    }
                                    Err(None) => updates_open = false,
                                }
                            };
                            while let Ok(update) = rx.try_recv() {
                                yield AgentEvent::ToolExecutionUpdate {
                                    tool_call_id: id.clone(),
                                    tool_name: name.clone(),
                                    update,
                                };
                            }
                            match outcome {
                                ToolOutcome::Cancelled => {
                                    cancelled = true;
                                    break;
                                }
                                ToolOutcome::Done { result } => {
                                    yield AgentEvent::ToolExecutionEnd {
                                        tool_call_id: id.clone(),
                                        tool_name: name.clone(),
                                        result: result.clone(),
                                        is_error: result.is_error,
                                    };
                                    if let Err(e) =
                                        guard_hook(hooks.emit(&HookEvent::ToolCallEnd {
                                            tool_call_id: id.clone(),
                                            tool_name: name.clone(),
                                            is_error: result.is_error,
                                        }))
                                        .instrument(turn_span.clone())
                                        .await
                                    {
                                        yield AgentEvent::Error { error: e };
                                        break 'run AgentEndReason::Error;
                                    }
                                    results.push((id.clone(), name.clone(), result));
                                }
                            }
                        }
                        if cancelled {
                            break 'run AgentEndReason::Cancelled;
                        }

                        let blocks = results
                            .iter()
                            .map(|(id, name, result)| {
                                ContentBlock::tool_result(
                                    id.clone(),
                                    Some(name.clone()),
                                    result.content.clone(),
                                    result.is_error,
                                )
                            })
                            .collect();
                        messages.push(Message::tool_results(blocks));
                    } else {
                        for (id, name, arguments) in &tool_calls {
                            yield AgentEvent::ToolExecutionStart {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                arguments: arguments.clone(),
                            };
                            if let Err(e) = guard_hook(hooks.emit(&HookEvent::ToolCallStart {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                arguments: arguments.clone(),
                            }))
                            .instrument(turn_span.clone())
                            .await
                            {
                                yield AgentEvent::Error { error: e };
                                break 'run AgentEndReason::Error;
                            }
                        }

                        let (update_tx, mut update_rx) = futures::channel::mpsc::unbounded::<(
                            usize,
                            serde_json::Value,
                        )>();
                        let mut pending = futures::stream::FuturesUnordered::new();
                        for (index, (id, name, arguments)) in tool_calls.iter().enumerate() {
                            let exec = exec.clone();
                            let id = id.clone();
                            let name = name.clone();
                            let arguments = arguments.clone();
                            let shared_tx = update_tx.clone();
                            let call_span = turn_span.clone();
                            pending.push(async move {
                                let (tx, mut rx) =
                                    futures::channel::mpsc::unbounded::<serde_json::Value>();
                                let mut call_fut = Box::pin(
                                    run_tool_call(
                                        exec,
                                        id,
                                        name,
                                        arguments,
                                        Some(ToolUpdateSender::new(tx)),
                                    )
                                    .instrument(call_span),
                                );
                                let mut updates_open = true;
                                let outcome = loop {
                                    if !updates_open {
                                        break call_fut.as_mut().await;
                                    }
                                    let step = {
                                        let next_update = rx.next();
                                        futures::pin_mut!(next_update);
                                        match futures::future::select(
                                            call_fut.as_mut(),
                                            next_update,
                                        )
                                        .await
                                        {
                                            Either::Left((outcome, _)) => Ok(outcome),
                                            Either::Right((update, _)) => Err(update),
                                        }
                                    };
                                    match step {
                                        Ok(outcome) => break outcome,
                                        Err(Some(update)) => {
                                            let _ = shared_tx.unbounded_send((index, update));
                                        }
                                        Err(None) => updates_open = false,
                                    }
                                };
                                while let Ok(update) = rx.try_recv() {
                                    let _ = shared_tx.unbounded_send((index, update));
                                }
                                (index, outcome)
                            });
                        }
                        drop(update_tx);

                        let mut outcomes: Vec<Option<ToolOutcome>> =
                            (0..tool_calls.len()).map(|_| None).collect();
                        let mut remaining = tool_calls.len();
                        let mut updates_open = true;
                        while remaining > 0 {
                            let step = if updates_open {
                                match futures::future::select(pending.next(), update_rx.next())
                                    .await
                                {
                                    Either::Left((outcome, _)) => {
                                        ParallelStep::Outcome(outcome)
                                    }
                                    Either::Right((update, _)) => ParallelStep::Update(update),
                                }
                            } else {
                                ParallelStep::Outcome(pending.next().await)
                            };
                            match step {
                                ParallelStep::Outcome(Some((index, outcome))) => {
                                    outcomes[index] = Some(outcome);
                                    remaining -= 1;
                                }
                                ParallelStep::Outcome(None) => break,
                                ParallelStep::Update(Some((index, update))) => {
                                    let (id, name, _) = &tool_calls[index];
                                    yield AgentEvent::ToolExecutionUpdate {
                                        tool_call_id: id.clone(),
                                        tool_name: name.clone(),
                                        update,
                                    };
                                }
                                ParallelStep::Update(None) => updates_open = false,
                            }
                        }
                        while let Ok((index, update)) = update_rx.try_recv() {
                            let (id, name, _) = &tool_calls[index];
                            yield AgentEvent::ToolExecutionUpdate {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                update,
                            };
                        }

                        if cancel.is_cancelled()
                            || outcomes
                                .iter()
                                .any(|o| matches!(o, Some(ToolOutcome::Cancelled)))
                        {
                            break 'run AgentEndReason::Cancelled;
                        }

                        let mut blocks = Vec::with_capacity(tool_calls.len());
                        for ((id, name, _), outcome) in tool_calls.iter().zip(outcomes) {
                            let result = match outcome {
                                Some(ToolOutcome::Done { result }) => result,
                                _ => break 'run AgentEndReason::Cancelled,
                            };
                            yield AgentEvent::ToolExecutionEnd {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                result: result.clone(),
                                is_error: result.is_error,
                            };
                            if let Err(e) = guard_hook(hooks.emit(&HookEvent::ToolCallEnd {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                is_error: result.is_error,
                            }))
                            .instrument(turn_span.clone())
                            .await
                            {
                                yield AgentEvent::Error { error: e };
                                break 'run AgentEndReason::Error;
                            }
                            blocks.push(ContentBlock::tool_result(
                                id.clone(),
                                Some(name.clone()),
                                result.content.clone(),
                                result.is_error,
                            ));
                        }
                        messages.push(Message::tool_results(blocks));
                    }
                }

                let steered = steering.drain_all();
                for input in &steered {
                    messages.push(input.to_user_message());
                }

                if let Err(e) = guard_hook(hooks.emit(&HookEvent::TurnEnd { turn }))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                yield AgentEvent::TurnEnd { turn };

                if has_tool_calls || !steered.is_empty() {
                    continue 'run;
                }

                break 'run AgentEndReason::Completed;
            };

            match guard_hook(hooks.emit(&HookEvent::AgentEnd {
                reason: end_reason.clone(),
            }))
            .await
            {
                Ok(()) => yield AgentEvent::AgentEnd { reason: end_reason },
                Err(e) => {
                    yield AgentEvent::Error { error: e };
                    yield AgentEvent::AgentEnd {
                        reason: AgentEndReason::Error,
                    };
                }
            }
        });

        // The loop body is an `async_stream::stream!`; instrument the boxed
        // stream at each poll instead of holding a span guard across awaits.
        Box::pin(async_stream::stream! {
            while let Some(event) = inner.next().instrument(run_span.clone()).await {
                yield event;
            }
        })
    }
}

fn record_model_error(span: &tracing::Span, error: &LoomError) {
    span.record("error", true);
    let _enter = span.enter();
    tracing::debug!(error = %error, "model call failed");
}

enum ParallelStep {
    Outcome(Option<(usize, ToolOutcome)>),
    Update(Option<(usize, serde_json::Value)>),
}

enum NextEvent {
    Event(ModelEvent),
    Ended,
    Cancelled,
    Panicked(LoomError),
}

async fn next_or_cancel(stream: &mut ModelStream, cancel: &CancellationToken) -> NextEvent {
    let next_fut = AssertUnwindSafe(stream.next()).catch_unwind();
    futures::pin_mut!(next_fut);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(next_fut, cancel_fut).await {
        Either::Left((result, _)) => match result {
            Ok(Some(event)) => NextEvent::Event(event),
            Ok(None) => NextEvent::Ended,
            Err(payload) => {
                NextEvent::Panicked(panic_error(ErrorPhase::Stream, "model provider", payload))
            }
        },
        Either::Right((_, _)) => NextEvent::Cancelled,
    }
}
