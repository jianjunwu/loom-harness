use std::sync::Arc;

use futures::future::Either;
use tracing::Instrument;

use crate::agent::AgentConfig;
use crate::cancellation::CancellationToken;
use crate::error::ErrorKind;
use crate::guard::{guard_hook, guarded};
use crate::hooks::{HookDecision, HookRegistry, ToolCallContext};
use crate::message::ToolResult;
use crate::middleware::MiddlewareRegistry;
use crate::permission::{PermissionBroker, PermissionDecision, PermissionRequest};
use crate::tool::{Tool, ToolContext, ToolUpdateSender};
use crate::tool_validate::validate_tool_arguments;

/// Owned snapshot of everything a tool call needs so concurrent calls can each
/// own an independent future.
#[derive(Clone)]
pub(crate) struct ToolExec {
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) hooks: HookRegistry,
    pub(crate) middlewares: MiddlewareRegistry,
    pub(crate) config: AgentConfig,
    pub(crate) cancel: CancellationToken,
}

pub(crate) enum ToolOutcome {
    Done { result: ToolResult },
    Cancelled,
}

/// Result of the sequential preflight phase for one tool call.
pub(crate) enum PreflightOutcome {
    Execute {
        tool: Arc<dyn Tool>,
        call: ToolCallContext,
    },
    Result {
        result: ToolResult,
    },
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

fn denied(reason: impl AsRef<str>) -> ToolResult {
    ToolResult::error_kind(
        ErrorKind::Permission,
        format!("tool call denied: {}", reason.as_ref()),
    )
}

fn approval_required(reason: &str) -> ToolResult {
    denied(format!("approval required: {reason}"))
}

fn unknown_tool(name: &str) -> ToolResult {
    ToolResult::error_kind(ErrorKind::InvalidRequest, format!("unknown tool: {name}"))
}

/// Coerce and validate the arguments against the tool's JSON Schema. The
/// coercion pass writes its result back into `arguments` so hooks, permission
/// checks, and execution all observe the same normalized value.
fn coerce_and_validate(
    tool: &Arc<dyn Tool>,
    tool_name: &str,
    arguments: &mut serde_json::Value,
) -> Option<ToolResult> {
    let schema = tool.parameters();
    match validate_tool_arguments(tool_name, &schema, arguments.clone()) {
        Ok(coerced) => {
            *arguments = coerced;
            None
        }
        Err(error) => Some(ToolResult::with_error(error.clone(), error.message)),
    }
}

async fn broker_decision(
    broker: &Arc<dyn PermissionBroker>,
    request: &PermissionRequest,
    cancel: &CancellationToken,
) -> Result<(), PreflightOutcome> {
    match await_broker(broker.as_ref(), request, cancel).await {
        BrokerOutcome::Allow => Ok(()),
        BrokerOutcome::Deny(reason) => Err(PreflightOutcome::Result {
            result: denied(&reason),
        }),
        BrokerOutcome::Ask(reason) => Err(PreflightOutcome::Result {
            result: approval_required(&reason),
        }),
        BrokerOutcome::Cancelled => {
            cancel.cancel();
            Err(PreflightOutcome::Cancelled)
        }
    }
}

/// Preflight one tool call in assistant source order: resolve the tool,
/// validate and coerce arguments, then run `before_tool_call` hooks and the
/// permission policy/broker. No tool body runs here. Preflight failures become
/// error `ToolResult`s and never invoke `after_tool_call` (that hook only sees
/// calls whose tool body actually returned).
pub(crate) async fn preflight_tool_call(
    exec: &ToolExec,
    call_id: String,
    tool_name: String,
    arguments: serde_json::Value,
) -> PreflightOutcome {
    let ToolExec {
        tools,
        hooks,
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

    // (1) Unknown tools fail before hooks or validation.
    let Some(initial_tool) = tools
        .iter()
        .find(|tool| tool.name() == ctx.tool_name)
        .cloned()
    else {
        return PreflightOutcome::Result {
            result: unknown_tool(&ctx.tool_name),
        };
    };

    // (2) Validate and coerce before any hook or approval can observe the call.
    if let Some(result) = coerce_and_validate(&initial_tool, &ctx.tool_name, &mut ctx.arguments) {
        return PreflightOutcome::Result { result };
    }
    let original_name = ctx.tool_name.clone();
    let original_arguments = ctx.arguments.clone();

    // (3) Sequentially gate in source order so approvals cannot race.
    match guard_hook(hooks.before_tool_call(&mut ctx)).await {
        Err(error) => {
            return PreflightOutcome::Result {
                result: ToolResult::with_error(error.clone(), format!("tool hook error: {error}")),
            };
        }
        Ok(HookDecision::Deny(reason)) => {
            return PreflightOutcome::Result {
                result: denied(&reason),
            };
        }
        Ok(HookDecision::Ask(reason)) => {
            let is_read_only = tools
                .iter()
                .find(|tool| tool.name() == ctx.tool_name)
                .is_some_and(|tool| tool.is_read_only());
            let request = permission_request(&ctx, config, is_read_only);
            let Some(broker) = &config.permission_broker else {
                return PreflightOutcome::Result {
                    result: approval_required(&reason),
                };
            };
            if let Err(outcome) = broker_decision(broker, &request, &tool_cancel).await {
                return outcome;
            }
        }
        Ok(HookDecision::Continue) => {}
    }

    // A hook may rewrite the tool name or arguments. Resolve the effective
    // tool and validate again when either changed so the tool body still only
    // sees schema-valid arguments.
    let effective_tool = if ctx.tool_name == original_name {
        initial_tool
    } else {
        match tools
            .iter()
            .find(|tool| tool.name() == ctx.tool_name)
            .cloned()
        {
            Some(tool) => tool,
            None => {
                return PreflightOutcome::Result {
                    result: unknown_tool(&ctx.tool_name),
                };
            }
        }
    };
    if (ctx.tool_name != original_name || ctx.arguments != original_arguments)
        && let Some(result) =
            coerce_and_validate(&effective_tool, &ctx.tool_name, &mut ctx.arguments)
    {
        return PreflightOutcome::Result { result };
    }

    let request = permission_request(&ctx, config, effective_tool.is_read_only());
    let decision = match &config.permission_policy {
        Some(policy) => policy.evaluate(&request),
        None => PermissionDecision::Allow,
    };
    match decision {
        PermissionDecision::Allow => PreflightOutcome::Execute {
            tool: effective_tool,
            call: ctx,
        },
        PermissionDecision::Deny { reason } => PreflightOutcome::Result {
            result: denied(&reason),
        },
        PermissionDecision::Ask { reason } => match &config.permission_broker {
            None => PreflightOutcome::Result {
                result: approval_required(&reason),
            },
            Some(broker) => match broker_decision(broker, &request, &tool_cancel).await {
                Ok(()) => PreflightOutcome::Execute {
                    tool: effective_tool,
                    call: ctx,
                },
                Err(outcome) => outcome,
            },
        },
    }
}

/// Execute a preflighted call through middleware, timeout/cancel, and panic
/// isolation. `after_tool_call` runs only when the tool body actually returned
/// (not on preflight failures, denials, timeouts, panics, or cancellation).
pub(crate) async fn execute_tool_call(
    exec: ToolExec,
    tool: Arc<dyn Tool>,
    ctx: ToolCallContext,
    updates: Option<ToolUpdateSender>,
) -> ToolOutcome {
    // Debug-level span: the library only emits spans and the host decides
    // filtering, so embedding hosts stay quiet unless they opt in.
    let span = tracing::debug_span!(
        "tool.call",
        tool = %ctx.tool_name,
        call_id = %ctx.call_id,
        is_error = tracing::field::Empty,
    );
    let outcome = execute_tool_call_inner(exec, tool, ctx, updates)
        .instrument(span.clone())
        .await;
    if let ToolOutcome::Done { result } = &outcome {
        span.record("is_error", result.is_error);
    }
    outcome
}

async fn execute_tool_call_inner(
    exec: ToolExec,
    tool: Arc<dyn Tool>,
    ctx: ToolCallContext,
    updates: Option<ToolUpdateSender>,
) -> ToolOutcome {
    let ToolExec {
        hooks,
        middlewares,
        cancel,
        ..
    } = &exec;
    let tool_cancel = ctx.cancel.clone();
    let mut result;
    let mut finished = false;

    let timeout = tool.timeout();
    let call = ToolCallContext {
        call_id: ctx.call_id.clone(),
        tool_name: ctx.tool_name.clone(),
        arguments: ctx.arguments.clone(),
        cancel: tool_cancel.clone(),
    };
    let updates_for_call = updates.clone();
    // Timeout and cancellation race the whole middleware onion,
    // not just the inner tool call.
    let exec_fut = middlewares.run_tool_call(call, move |call| {
        Box::pin(async move {
            let tool_ctx = ToolContext {
                call_id: call.call_id,
                tool_name: call.tool_name,
                cancel: call.cancel,
                updates: updates_for_call,
            };
            tool.execute(call.arguments, tool_ctx).await
        })
    });
    let guarded_exec = guarded(crate::error::ErrorPhase::Tool, "tool", exec_fut);
    let mut guarded_exec = Box::pin(guarded_exec);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);

    match timeout {
        Some(d) => {
            let delay = futures_timer::Delay::new(d);
            futures::pin_mut!(delay);
            match futures::future::select(futures::future::select(guarded_exec, delay), cancel_fut)
                .await
            {
                Either::Right(_) => {
                    tool_cancel.cancel();
                    return ToolOutcome::Cancelled;
                }
                Either::Left((Either::Left((Ok(res), _)), _)) => {
                    result = res;
                    finished = true;
                }
                Either::Left((Either::Left((Err(error), _)), _)) => {
                    tool_cancel.cancel();
                    result = ToolResult::with_error(error.clone(), error.message.clone());
                }
                Either::Left((Either::Right((_, _)), _)) => {
                    tool_cancel.cancel();
                    result = ToolResult::error_kind(
                        ErrorKind::ToolTimeout,
                        format!("tool timed out after {}s", d.as_secs_f64()),
                    );
                }
            }
        }
        None => match futures::future::select(guarded_exec.as_mut(), cancel_fut).await {
            Either::Right(_) => {
                tool_cancel.cancel();
                return ToolOutcome::Cancelled;
            }
            Either::Left((Ok(res), _)) => {
                result = res;
                finished = true;
            }
            Either::Left((Err(error), _)) => {
                tool_cancel.cancel();
                result = ToolResult::with_error(error.clone(), error.message.clone());
            }
        },
    }

    if finished {
        match guard_hook(hooks.after_tool_call(&ctx, &mut result)).await {
            Ok(()) => {}
            Err(e) => {
                result = ToolResult::with_error(e.clone(), format!("tool hook error: {e}"));
            }
        }
    }

    ToolOutcome::Done { result }
}
