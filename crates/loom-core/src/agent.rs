use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::future::Either;

use crate::cancellation::CancellationToken;
use crate::error::LoomError;
use crate::event::{AgentEndReason, AgentEvent, ModelEvent};
use crate::hooks::{Hook, HookDecision, HookEvent, HookRegistry, ToolCallContext};
use crate::message::{ContentBlock, Message, ToolResult};
use crate::middleware::{Middleware, MiddlewareRegistry};
use crate::output::{ArtifactStore, OutputBudgetConfig, apply_output_budget};
use crate::permission::{
    PermissionBroker, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
};
use crate::prompt::SystemPrompt;
use crate::provider::{ModelParams, ModelProvider, ModelRequest, ModelStream};
use crate::tool::{ExecutionMode, Tool, ToolContext, ToolDefinition};
use crate::toolkit::Toolkit;

/// Stream of events emitted by an [`Agent`] run.
pub type AgentRun = futures::stream::BoxStream<'static, AgentEvent>;

/// Configuration for an [`Agent`]. `Debug` is omitted because the artifact
/// store is a trait object.
#[derive(Clone, Default)]
pub struct AgentConfig {
    pub model: String,
    pub params: ModelParams,
    pub max_turns: Option<usize>,
    pub system_prompt: SystemPrompt,
    pub artifact_store: Option<Arc<dyn ArtifactStore>>,
    pub output_budget: Option<OutputBudgetConfig>,
    pub permission_mode: PermissionMode,
    pub permission_policy: Option<Arc<dyn PermissionPolicy>>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
}

/// Queue of user messages injected between turns (pi-style steering).
#[derive(Clone, Default)]
pub struct SteeringQueue {
    inner: Arc<Mutex<VecDeque<String>>>,
}

impl SteeringQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, input: impl Into<String>) {
        let mut queue = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        queue.push_back(input.into());
    }

    pub fn drain_all(&self) -> Vec<String> {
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
    artifact_store: Option<Arc<dyn ArtifactStore>>,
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

    pub fn artifact_store(mut self, store: Arc<dyn ArtifactStore>) -> Self {
        self.artifact_store = Some(store);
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
                artifact_store: self.artifact_store,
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
            artifact_store: None,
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
        mut config: AgentConfig,
    ) -> Self {
        config.permission_mode = PermissionMode::default();
        config.permission_policy = None;
        config.permission_broker = None;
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

    pub fn steer(&self, input: impl Into<String>) {
        self.steering.push(input);
    }

    /// Lazily runs the loop; the returned stream drives execution when polled.
    pub fn run(
        &self,
        context: Vec<Message>,
        input: impl Into<String>,
        cancel: CancellationToken,
    ) -> AgentRun {
        let agent = self.clone();
        let mut input: String = input.into();
        Box::pin(async_stream::stream! {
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
            if let Err(e) = hooks.emit(&HookEvent::AgentStart).await {
                yield AgentEvent::Error { error: e };
                yield AgentEvent::AgentEnd { reason: AgentEndReason::Error };
                return;
            }

            if let Err(e) = hooks.transform_input(&mut input).await {
                let _ = hooks
                    .emit(&HookEvent::AgentEnd {
                        reason: AgentEndReason::Error,
                    })
                    .await;
                yield AgentEvent::Error { error: e };
                yield AgentEvent::AgentEnd { reason: AgentEndReason::Error };
                return;
            }

            let mut messages = context;
            messages.push(Message::user(input));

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

                if let Err(e) = hooks.transform_context(&mut messages).await {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }

                // System prompt is assembled fresh per turn: config sections,
                // hook mutation, middleware wrapping, then rendered for the wire.
                let mut prompt = config.system_prompt.clone();
                if let Err(e) = hooks.on_system_prompt(&mut prompt.sections).await {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                let prompt = middlewares
                    .run_system_prompt(prompt, |prompt| Box::pin(async move { prompt }))
                    .await;
                let rendered_system = prompt.render();
                if let Err(e) = hooks
                    .emit(&HookEvent::SystemPromptAssembled {
                        prompt: rendered_system.clone(),
                    })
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

                match hooks.before_model_call(&mut request).await {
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
                if let Err(e) = hooks.emit(&HookEvent::TurnStart { turn }).await {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                yield AgentEvent::MessageStart {
                    message: Message::assistant(Vec::new()),
                };
                if let Err(e) = hooks
                    .emit(&HookEvent::ModelCallStart {
                        model: request.model.clone(),
                    })
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }

                let provider_for_call = provider.clone();
                let call_fut = middlewares.run_model_call(request, move |req| {
                    let provider = provider_for_call.clone();
                    Box::pin(async move { provider.stream(req) })
                });
                futures::pin_mut!(call_fut);
                let cancel_fut = cancel.cancelled();
                futures::pin_mut!(cancel_fut);
                let mut model_stream = match futures::future::select(call_fut, cancel_fut).await {
                    Either::Left((stream, _)) => stream,
                    Either::Right((_, _)) => break 'run AgentEndReason::Cancelled,
                };

                let assistant = 'stream: loop {
                    match next_or_cancel(&mut model_stream, &cancel).await {
                        NextEvent::Cancelled => break 'run AgentEndReason::Cancelled,
                        NextEvent::Ended => {
                            yield AgentEvent::Error {
                                error: LoomError::provider(
                                    "model stream ended without terminal message",
                                ),
                            };
                            break 'run AgentEndReason::Error;
                        }
                        NextEvent::Event(event) => match event {
                            ModelEvent::Message(mut msg) => {
                                if let Err(e) = hooks.after_model_call(&mut msg).await {
                                    yield AgentEvent::Error { error: e };
                                    break 'run AgentEndReason::Error;
                                }
                                if let Err(e) = hooks
                                    .emit(&HookEvent::ModelCallEnd {
                                        message: msg.clone(),
                                    })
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
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                            other => {
                                if let Some(delta) = other.to_delta() {
                                    yield AgentEvent::MessageUpdate { delta };
                                }
                            }
                        },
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
                    let exec = ToolExec {
                        tools: &active_tools,
                        hooks: &hooks,
                        middlewares: &middlewares,
                        config: &config,
                        cancel: &cancel,
                    };
                    let sequential = tool_calls.iter().any(|(_, name, _)| {
                        active_tools
                            .iter()
                            .find(|t| t.name() == name)
                            .map(|t| t.execution_mode() == ExecutionMode::Sequential)
                            .unwrap_or(false)
                    });

                    if sequential {
                        let mut results: Vec<(String, String, ToolResult)> = Vec::new();
                        let mut cancelled = false;
                        for (id, name, arguments) in &tool_calls {
                            yield AgentEvent::ToolExecutionStart {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                arguments: arguments.clone(),
                            };
                            if let Err(e) = hooks
                                .emit(&HookEvent::ToolCallStart {
                                    tool_call_id: id.clone(),
                                    tool_name: name.clone(),
                                    arguments: arguments.clone(),
                                })
                                .await
                            {
                                yield AgentEvent::Error { error: e };
                                break 'run AgentEndReason::Error;
                            }
                            let outcome = run_tool_call(
                                exec,
                                id.clone(),
                                name.clone(),
                                arguments.clone(),
                            )
                            .await;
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
                                    if let Err(e) = hooks
                                        .emit(&HookEvent::ToolCallEnd {
                                            tool_call_id: id.clone(),
                                            tool_name: name.clone(),
                                            is_error: result.is_error,
                                        })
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
                            if let Err(e) = hooks
                                .emit(&HookEvent::ToolCallStart {
                                    tool_call_id: id.clone(),
                                    tool_name: name.clone(),
                                    arguments: arguments.clone(),
                                })
                                .await
                            {
                                yield AgentEvent::Error { error: e };
                                break 'run AgentEndReason::Error;
                            }
                        }

                        let futures: Vec<_> = tool_calls
                            .iter()
                            .map(|(id, name, arguments)| {
                                run_tool_call(exec, id.clone(), name.clone(), arguments.clone())
                            })
                            .collect();
                        let outcomes = futures::future::join_all(futures).await;

                        if cancel.is_cancelled()
                            || outcomes
                                .iter()
                                .any(|o| matches!(o, ToolOutcome::Cancelled))
                        {
                            break 'run AgentEndReason::Cancelled;
                        }

                        let mut blocks = Vec::with_capacity(tool_calls.len());
                        for ((id, name, _), outcome) in tool_calls.iter().zip(outcomes) {
                            let result = match outcome {
                                ToolOutcome::Done { result } => result,
                                ToolOutcome::Cancelled => {
                                    break 'run AgentEndReason::Cancelled;
                                }
                            };
                            yield AgentEvent::ToolExecutionEnd {
                                tool_call_id: id.clone(),
                                tool_name: name.clone(),
                                result: result.clone(),
                                is_error: result.is_error,
                            };
                            if let Err(e) = hooks
                                .emit(&HookEvent::ToolCallEnd {
                                    tool_call_id: id.clone(),
                                    tool_name: name.clone(),
                                    is_error: result.is_error,
                                })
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
                    messages.push(Message::user(input.clone()));
                }

                if let Err(e) = hooks.emit(&HookEvent::TurnEnd { turn }).await {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                yield AgentEvent::TurnEnd { turn };

                if has_tool_calls || !steered.is_empty() {
                    continue 'run;
                }

                break 'run AgentEndReason::Completed;
            };

            match hooks
                .emit(&HookEvent::AgentEnd {
                    reason: end_reason.clone(),
                })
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
        })
    }
}

enum NextEvent {
    Event(ModelEvent),
    Ended,
    Cancelled,
}

async fn next_or_cancel(stream: &mut ModelStream, cancel: &CancellationToken) -> NextEvent {
    let next_fut = stream.next();
    futures::pin_mut!(next_fut);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(next_fut, cancel_fut).await {
        Either::Left((event, _)) => match event {
            Some(event) => NextEvent::Event(event),
            None => NextEvent::Ended,
        },
        Either::Right((_, _)) => NextEvent::Cancelled,
    }
}

enum ToolOutcome {
    Done { result: ToolResult },
    Cancelled,
}

#[derive(Clone, Copy)]
struct ToolExec<'a> {
    tools: &'a [Arc<dyn Tool>],
    hooks: &'a HookRegistry,
    middlewares: &'a MiddlewareRegistry,
    config: &'a AgentConfig,
    cancel: &'a CancellationToken,
}

enum GateOutcome {
    Execute(Arc<dyn Tool>),
    Result(ToolResult),
    Cancelled,
}

enum BrokerOutcome {
    Allow,
    Deny(String),
    Ask(String),
    Cancelled,
}

fn permission_request(
    ctx: &ToolCallContext,
    config: &AgentConfig,
    is_read_only: bool,
) -> PermissionRequest {
    PermissionRequest::new(
        ctx.call_id.clone(),
        ctx.tool_name.clone(),
        ctx.arguments.clone(),
        config.permission_mode.clone(),
        is_read_only,
    )
}

async fn await_broker(
    broker: &dyn PermissionBroker,
    request: &PermissionRequest,
    cancel: &CancellationToken,
) -> BrokerOutcome {
    let approval = broker.request_approval(request);
    futures::pin_mut!(approval);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(approval, cancel_fut).await {
        Either::Left((decision, _)) => match decision {
            PermissionDecision::Allow => BrokerOutcome::Allow,
            PermissionDecision::Deny { reason } => BrokerOutcome::Deny(reason),
            PermissionDecision::Ask { reason } => BrokerOutcome::Ask(reason),
        },
        Either::Right((_, _)) => BrokerOutcome::Cancelled,
    }
}

async fn gate_tool_call(
    exec: ToolExec<'_>,
    ctx: &mut ToolCallContext,
    tool_cancel: &CancellationToken,
) -> GateOutcome {
    let ToolExec {
        tools,
        hooks,
        config,
        ..
    } = exec;
    match hooks.before_tool_call(ctx).await {
        Err(e) => {
            return GateOutcome::Result(ToolResult::error(format!("tool hook error: {e}")));
        }
        Ok(HookDecision::Deny(reason)) => {
            return GateOutcome::Result(ToolResult::error(format!("tool call denied: {reason}")));
        }
        Ok(HookDecision::Ask(reason)) => {
            // The tool may not exist, but the broker still gets a request;
            // the unknown-tool error wins only if approval is granted.
            let is_read_only = tools
                .iter()
                .find(|t| t.name() == ctx.tool_name)
                .is_some_and(|t| t.is_read_only());
            let request = permission_request(ctx, config, is_read_only);
            let Some(broker) = &config.permission_broker else {
                return GateOutcome::Result(ToolResult::error(format!(
                    "tool call denied: approval required: {reason}"
                )));
            };
            match await_broker(broker.as_ref(), &request, tool_cancel).await {
                BrokerOutcome::Allow => {}
                BrokerOutcome::Deny(reason) => {
                    return GateOutcome::Result(ToolResult::error(format!(
                        "tool call denied: {reason}"
                    )));
                }
                BrokerOutcome::Ask(reason) => {
                    return GateOutcome::Result(ToolResult::error(format!(
                        "tool call denied: approval required: {reason}"
                    )));
                }
                BrokerOutcome::Cancelled => return GateOutcome::Cancelled,
            }
        }
        Ok(HookDecision::Continue) => {}
    }

    let Some(tool) = tools.iter().find(|t| t.name() == ctx.tool_name) else {
        return GateOutcome::Result(ToolResult::error(format!(
            "unknown tool: {}",
            ctx.tool_name
        )));
    };
    let tool = tool.clone();
    let request = permission_request(ctx, config, tool.is_read_only());
    let decision = match &config.permission_policy {
        Some(policy) => policy.evaluate(&request),
        None => PermissionDecision::Allow,
    };
    match decision {
        PermissionDecision::Allow => GateOutcome::Execute(tool),
        PermissionDecision::Deny { reason } => {
            GateOutcome::Result(ToolResult::error(format!("tool call denied: {reason}")))
        }
        PermissionDecision::Ask { reason } => match &config.permission_broker {
            None => GateOutcome::Result(ToolResult::error(format!(
                "tool call denied: approval required: {reason}"
            ))),
            Some(broker) => match await_broker(broker.as_ref(), &request, tool_cancel).await {
                BrokerOutcome::Allow => GateOutcome::Execute(tool),
                BrokerOutcome::Deny(reason) => {
                    GateOutcome::Result(ToolResult::error(format!("tool call denied: {reason}")))
                }
                BrokerOutcome::Ask(reason) => GateOutcome::Result(ToolResult::error(format!(
                    "tool call denied: approval required: {reason}"
                ))),
                BrokerOutcome::Cancelled => GateOutcome::Cancelled,
            },
        },
    }
}

async fn run_tool_call(
    exec: ToolExec<'_>,
    call_id: String,
    tool_name: String,
    arguments: serde_json::Value,
) -> ToolOutcome {
    let ToolExec {
        hooks,
        middlewares,
        config,
        cancel,
        ..
    } = exec;
    let tool_cancel = cancel.child_token();
    let mut ctx = ToolCallContext {
        call_id,
        tool_name,
        arguments,
        cancel: tool_cancel.clone(),
    };

    let mut result;
    let mut finished = false;

    match gate_tool_call(exec, &mut ctx, &tool_cancel).await {
        GateOutcome::Cancelled => {
            tool_cancel.cancel();
            return ToolOutcome::Cancelled;
        }
        GateOutcome::Result(gated) => {
            result = gated;
        }
        GateOutcome::Execute(tool) => {
            let timeout = tool.timeout();
            let call = ToolCallContext {
                call_id: ctx.call_id.clone(),
                tool_name: ctx.tool_name.clone(),
                arguments: ctx.arguments.clone(),
                cancel: tool_cancel.clone(),
            };
            // Timeout and cancellation race the whole middleware onion,
            // not just the inner tool call.
            let exec = middlewares.run_tool_call(call, move |call| {
                Box::pin(async move {
                    let tool_ctx = ToolContext {
                        call_id: call.call_id,
                        tool_name: call.tool_name,
                        cancel: call.cancel,
                    };
                    tool.execute(call.arguments, tool_ctx).await
                })
            });
            futures::pin_mut!(exec);
            let cancel_fut = cancel.cancelled();
            futures::pin_mut!(cancel_fut);

            match timeout {
                Some(d) => {
                    let delay = futures_timer::Delay::new(d);
                    futures::pin_mut!(delay);
                    match futures::future::select(futures::future::select(exec, delay), cancel_fut)
                        .await
                    {
                        Either::Right(_) => {
                            tool_cancel.cancel();
                            return ToolOutcome::Cancelled;
                        }
                        Either::Left((Either::Left((res, _)), _)) => {
                            result = res;
                            finished = true;
                        }
                        Either::Left((Either::Right((_, _)), _)) => {
                            tool_cancel.cancel();
                            result = ToolResult::error(format!(
                                "tool timed out after {}s",
                                d.as_secs_f64()
                            ));
                        }
                    }
                }
                None => match futures::future::select(exec, cancel_fut).await {
                    Either::Right(_) => {
                        tool_cancel.cancel();
                        return ToolOutcome::Cancelled;
                    }
                    Either::Left((res, _)) => {
                        result = res;
                        finished = true;
                    }
                },
            }
        }
    }

    if let Some(budget) = &config.output_budget
        && budget.max_output_chars > 0
    {
        result = apply_output_budget(
            result,
            &ctx.call_id,
            &ctx.tool_name,
            budget.max_output_chars,
            config.artifact_store.as_deref(),
        )
        .await;
    }

    if finished && let Err(e) = hooks.after_tool_call(&ctx, &mut result).await {
        result = ToolResult::error(format!("tool hook error: {e}"));
    }

    ToolOutcome::Done { result }
}
