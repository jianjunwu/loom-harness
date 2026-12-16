//! Tool-batch orchestration: sequential preflight followed by execution.
//!
//! Preflight resolves, validates, and permission-gates every call in assistant
//! source order before any tool body runs. That keeps approval prompts and
//! hook side effects deterministic even when allowed calls execute in parallel.
//! The stream yields `AgentEvent`s for the loop and terminates with either the
//! tool-result blocks to append to the transcript or a cancellation/error.

use std::sync::Arc;

use futures::future::Either;
use futures::{StreamExt, stream::BoxStream};
use serde_json::Value;
use tracing::Instrument;

use crate::error::{ErrorKind, LoomError};
use crate::event::AgentEvent;
use crate::guard::guard_hook;
use crate::hooks::{HookEvent, ToolCallContext};
use crate::message::{ContentBlock, StopReason, ToolResult};
use crate::tool::{ExecutionMode, Tool, ToolUpdateSender};
use crate::tool_exec::{
    PreflightOutcome, ToolExec, ToolOutcome, execute_tool_call, preflight_tool_call,
};

const TRUNCATED_TOOL_CALL_MESSAGE: &str = "tool call not executed: response was truncated by the token limit; arguments may be incomplete";

#[derive(Debug, Clone)]
pub(crate) struct ToolCallSpec {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: Value,
}

enum PreparedState {
    Execute {
        tool: Arc<dyn Tool>,
        call: ToolCallContext,
    },
    Result(ToolResult),
}

struct PreparedCall {
    call: ToolCallSpec,
    state: PreparedState,
}

pub(crate) enum ToolBatchEvent {
    Event(AgentEvent),
    /// All calls finished; append these tool-result blocks to the transcript.
    Done {
        blocks: Vec<ContentBlock>,
    },
    Cancelled,
    Failed(LoomError),
}

fn tool_result_block(call: &ToolCallSpec, result: &ToolResult) -> ContentBlock {
    ContentBlock::tool_result(
        call.id.clone(),
        Some(call.name.clone()),
        result.content.clone(),
        result.is_error,
    )
}

/// Runs a whole tool batch. `stop_reason` is the assistant message's stop
/// reason; when it is [`StopReason::MaxTokens`] every tool call is answered
/// with a truncation error and neither hooks nor tools run, so the model can
/// recover on the next turn.
pub(crate) fn run_tool_batch(
    exec: ToolExec,
    tool_calls: Vec<ToolCallSpec>,
    stop_reason: Option<StopReason>,
    turn_span: tracing::Span,
) -> BoxStream<'static, ToolBatchEvent> {
    async_stream::stream! {
        if stop_reason == Some(StopReason::MaxTokens) {
            let mut blocks = Vec::with_capacity(tool_calls.len());
            for call in &tool_calls {
                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
                if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                }))
                .instrument(turn_span.clone())
                .await
                {
                    yield ToolBatchEvent::Failed(e);
                    return;
                }
                // Truncated arguments may be semantically broken; neither
                // before_tool_call nor after_tool_call hooks run for this
                // synthetic error result.
                let result = ToolResult::error_kind(
                    ErrorKind::InvalidRequest,
                    TRUNCATED_TOOL_CALL_MESSAGE,
                );
                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    result: result.clone(),
                    is_error: true,
                });
                if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    is_error: true,
                }))
                .instrument(turn_span.clone())
                .await
                {
                    yield ToolBatchEvent::Failed(e);
                    return;
                }
                blocks.push(tool_result_block(call, &result));
            }
            yield ToolBatchEvent::Done { blocks };
            return;
        }

        let mut prepared: Vec<PreparedCall> = Vec::with_capacity(tool_calls.len());
        for call in &tool_calls {
            if exec.cancel.is_cancelled() {
                yield ToolBatchEvent::Cancelled;
                return;
            }
            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
            if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                arguments: call.arguments.clone(),
            }))
            .instrument(turn_span.clone())
            .await
            {
                yield ToolBatchEvent::Failed(e);
                return;
            }
            match preflight_tool_call(
                &exec,
                call.id.clone(),
                call.name.clone(),
                call.arguments.clone(),
            )
            .await
            {
                PreflightOutcome::Cancelled => {
                    yield ToolBatchEvent::Cancelled;
                    return;
                }
                PreflightOutcome::Execute { tool, call: ctx } => {
                    prepared.push(PreparedCall {
                        call: call.clone(),
                        state: PreparedState::Execute { tool, call: ctx },
                    });
                }
                PreflightOutcome::Result { result } => {
                    prepared.push(PreparedCall {
                        call: call.clone(),
                        state: PreparedState::Result(result),
                    });
                }
            }
        }

        let sequential = prepared.iter().any(|item| {
            matches!(
                &item.state,
                PreparedState::Execute { tool, .. }
                    if tool.execution_mode() == ExecutionMode::Sequential
            )
        });

        if sequential {
            let mut blocks = Vec::with_capacity(prepared.len());
            for item in prepared {
                if exec.cancel.is_cancelled() {
                    yield ToolBatchEvent::Cancelled;
                    return;
                }
                let PreparedCall { call, state } = item;
                match state {
                    PreparedState::Result(result) => {
                        yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            result: result.clone(),
                            is_error: result.is_error,
                        });
                        if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            is_error: result.is_error,
                        }))
                        .instrument(turn_span.clone())
                        .await
                        {
                            yield ToolBatchEvent::Failed(e);
                            return;
                        }
                        blocks.push(tool_result_block(&call, &result));
                    }
                    PreparedState::Execute { tool, call: ctx } => {
                        let (tx, mut rx) =
                            futures::channel::mpsc::unbounded::<Value>();
                        let mut call_fut = Box::pin(
                            execute_tool_call(
                                exec.clone(),
                                tool,
                                ctx,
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
                                    yield ToolBatchEvent::Event(
                                        AgentEvent::ToolExecutionUpdate {
                                            tool_call_id: call.id.clone(),
                                            tool_name: call.name.clone(),
                                            update,
                                        },
                                    );
                                }
                                Err(None) => updates_open = false,
                            }
                        };
                        while let Ok(update) = rx.try_recv() {
                            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionUpdate {
                                tool_call_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                update,
                            });
                        }
                        match outcome {
                            ToolOutcome::Cancelled => {
                                yield ToolBatchEvent::Cancelled;
                                return;
                            }
                            ToolOutcome::Done { result } => {
                                if exec.cancel.is_cancelled() {
                                    yield ToolBatchEvent::Cancelled;
                                    return;
                                }
                                yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                                    tool_call_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    result: result.clone(),
                                    is_error: result.is_error,
                                });
                                if let Err(e) =
                                    guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        is_error: result.is_error,
                                    }))
                                    .instrument(turn_span.clone())
                                    .await
                                {
                                    yield ToolBatchEvent::Failed(e);
                                    return;
                                }
                                blocks.push(tool_result_block(&call, &result));
                            }
                        }
                    }
                }
            }
            yield ToolBatchEvent::Done { blocks };
            return;
        }

        let calls_for_events = tool_calls;
        let (update_tx, mut update_rx) =
            futures::channel::mpsc::unbounded::<(usize, Value)>();
        let mut pending = futures::stream::FuturesUnordered::new();
        let mut outcomes: Vec<Option<ToolOutcome>> =
            (0..prepared.len()).map(|_| None).collect();
        let mut pending_count = 0usize;
        for (index, item) in prepared.iter().enumerate() {
            match &item.state {
                PreparedState::Result(result) => {
                    outcomes[index] = Some(ToolOutcome::Done {
                        result: result.clone(),
                    });
                }
                PreparedState::Execute { tool, call } => {
                    pending_count += 1;
                    let exec = exec.clone();
                    let tool = tool.clone();
                    let ctx = call.clone();
                    let shared_tx = update_tx.clone();
                    let call_span = turn_span.clone();
                    pending.push(async move {
                        let (tx, mut rx) =
                            futures::channel::mpsc::unbounded::<Value>();
                        let mut call_fut = Box::pin(
                            execute_tool_call(
                                exec,
                                tool,
                                ctx,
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
            }
        }
        drop(update_tx);

        let mut remaining = pending_count;
        let mut updates_open = true;
        while remaining > 0 {
            let step = if updates_open {
                match futures::future::select(pending.next(), update_rx.next()).await {
                    Either::Left((outcome, _)) => ParallelStep::Outcome(outcome),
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
                    let call = &calls_for_events[index];
                    yield ToolBatchEvent::Event(AgentEvent::ToolExecutionUpdate {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        update,
                    });
                }
                ParallelStep::Update(None) => updates_open = false,
            }
        }
        while let Ok((index, update)) = update_rx.try_recv() {
            let call = &calls_for_events[index];
            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionUpdate {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                update,
            });
        }

        if exec.cancel.is_cancelled()
            || outcomes
                .iter()
                .any(|outcome| matches!(outcome, Some(ToolOutcome::Cancelled)))
        {
            yield ToolBatchEvent::Cancelled;
            return;
        }

        let mut blocks = Vec::with_capacity(prepared.len());
        for (item, outcome) in prepared.iter().zip(outcomes) {
            let result = match outcome {
                Some(ToolOutcome::Done { result }) => result,
                _ => {
                    yield ToolBatchEvent::Cancelled;
                    return;
                }
            };
            yield ToolBatchEvent::Event(AgentEvent::ToolExecutionEnd {
                tool_call_id: item.call.id.clone(),
                tool_name: item.call.name.clone(),
                result: result.clone(),
                is_error: result.is_error,
            });
            if let Err(e) = guard_hook(exec.hooks.emit(&HookEvent::ToolCallEnd {
                tool_call_id: item.call.id.clone(),
                tool_name: item.call.name.clone(),
                is_error: result.is_error,
            }))
            .instrument(turn_span.clone())
            .await
            {
                yield ToolBatchEvent::Failed(e);
                return;
            }
            blocks.push(tool_result_block(&item.call, &result));
        }
        yield ToolBatchEvent::Done { blocks };
    }
    .boxed()
}

enum ParallelStep {
    Outcome(Option<(usize, ToolOutcome)>),
    Update(Option<(usize, Value)>),
}
