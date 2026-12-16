use std::sync::Arc;

use futures::future::Either;
use tracing::Instrument;

use crate::agent::AgentConfig;
use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase};
use crate::guard::{guard_hook, guarded};
use crate::hooks::{HookDecision, HookRegistry, ToolCallContext};
use crate::message::ToolResult;
use crate::middleware::MiddlewareRegistry;
use crate::output::apply_output_budget;
use crate::permission::{PermissionBroker, PermissionDecision, PermissionRequest};
use crate::tool::{Tool, ToolContext, ToolUpdateSender};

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

fn denied(reason: impl AsRef<str>) -> ToolResult {
    ToolResult::error_kind(
        ErrorKind::Permission,
        format!("tool call denied: {}", reason.as_ref()),
    )
}

fn approval_required(reason: &str) -> ToolResult {
    denied(format!("approval required: {reason}"))
}

async fn gate_tool_call(
    exec: &ToolExec,
    ctx: &mut ToolCallContext,
    tool_cancel: &CancellationToken,
) -> GateOutcome {
    let ToolExec {
        tools,
        hooks,
        config,
        ..
    } = exec;
    match guard_hook(hooks.before_tool_call(ctx)).await {
        Err(e) => {
            return GateOutcome::Result(ToolResult::with_error(
                e.clone(),
                format!("tool hook error: {e}"),
            ));
        }
        Ok(HookDecision::Deny(reason)) => {
            return GateOutcome::Result(denied(&reason));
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
                return GateOutcome::Result(approval_required(&reason));
            };
            match await_broker(broker.as_ref(), &request, tool_cancel).await {
                BrokerOutcome::Allow => {}
                BrokerOutcome::Deny(reason) => {
                    return GateOutcome::Result(denied(&reason));
                }
                BrokerOutcome::Ask(reason) => {
                    return GateOutcome::Result(approval_required(&reason));
                }
                BrokerOutcome::Cancelled => return GateOutcome::Cancelled,
            }
        }
        Ok(HookDecision::Continue) => {}
    }

    let Some(tool) = tools.iter().find(|t| t.name() == ctx.tool_name) else {
        return GateOutcome::Result(ToolResult::error_kind(
            ErrorKind::InvalidRequest,
            format!("unknown tool: {}", ctx.tool_name),
        ));
    };
    let tool = tool.clone();
    let request = permission_request(ctx, config, tool.is_read_only());
    let decision = match &config.permission_policy {
        Some(policy) => policy.evaluate(&request),
        None => PermissionDecision::Allow,
    };
    match decision {
        PermissionDecision::Allow => GateOutcome::Execute(tool),
        PermissionDecision::Deny { reason } => GateOutcome::Result(denied(&reason)),
        PermissionDecision::Ask { reason } => match &config.permission_broker {
            None => GateOutcome::Result(approval_required(&reason)),
            Some(broker) => match await_broker(broker.as_ref(), &request, tool_cancel).await {
                BrokerOutcome::Allow => GateOutcome::Execute(tool),
                BrokerOutcome::Deny(reason) => GateOutcome::Result(denied(&reason)),
                BrokerOutcome::Ask(reason) => GateOutcome::Result(approval_required(&reason)),
                BrokerOutcome::Cancelled => GateOutcome::Cancelled,
            },
        },
    }
}

pub(crate) async fn run_tool_call(
    exec: ToolExec,
    call_id: String,
    tool_name: String,
    arguments: serde_json::Value,
    updates: Option<ToolUpdateSender>,
) -> ToolOutcome {
    // Debug-level span: the library only emits spans and the host decides
    // filtering, so embedding hosts stay quiet unless they opt in.
    let span = tracing::debug_span!(
        "tool.call",
        tool = %tool_name,
        call_id = %call_id,
        is_error = tracing::field::Empty,
    );
    let outcome = run_tool_call_inner(exec, call_id, tool_name, arguments, updates)
        .instrument(span.clone())
        .await;
    if let ToolOutcome::Done { result } = &outcome {
        span.record("is_error", result.is_error);
    }
    outcome
}

async fn run_tool_call_inner(
    exec: ToolExec,
    call_id: String,
    tool_name: String,
    arguments: serde_json::Value,
    updates: Option<ToolUpdateSender>,
) -> ToolOutcome {
    let ToolExec {
        hooks,
        middlewares,
        config,
        cancel,
        ..
    } = &exec;
    let tool_cancel = cancel.child_token();
    let mut ctx = ToolCallContext {
        call_id,
        tool_name,
        arguments,
        cancel: tool_cancel.clone(),
    };

    let mut result;
    let mut finished = false;

    match gate_tool_call(&exec, &mut ctx, &tool_cancel).await {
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
            let guarded_exec = guarded(ErrorPhase::Tool, "tool", exec_fut);
            let mut guarded_exec = Box::pin(guarded_exec);
            let cancel_fut = cancel.cancelled();
            futures::pin_mut!(cancel_fut);

            match timeout {
                Some(d) => {
                    let delay = futures_timer::Delay::new(d);
                    futures::pin_mut!(delay);
                    match futures::future::select(
                        futures::future::select(guarded_exec, delay),
                        cancel_fut,
                    )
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
            config.blob_store.as_deref(),
        )
        .await;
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
