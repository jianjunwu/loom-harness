use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind,
    LoomError, Message, PromptSection, Role, Tool, ToolDefinition,
};
use loom_policy::PolicyEngine;
use loom_session::{
    EntryKind, MicroCompactionConfig, limit_context_media, microcompact_messages,
    record_prompt_snapshot, record_usage,
};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionSpec, DELEGATE_TOOL_NAME, SubagentProgress, apply_tool_filter,
    ensure_toolset_non_empty,
};
use serde_json::json;

use crate::config::build_catalog;
use crate::session_build::{SteerHandle, tool_names_from_definitions};
use crate::tools::{
    DelegateTool, RESPOND_TO_COORDINATOR_TOOL_NAME, RespondToCoordinatorTool,
    SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME, SendMessageTool, StopSubagentTool,
};

use super::notifications::notifications_for_context;
use super::spawn::child_metadata;
use super::worktree::{
    apply_cleanup_warning, cleanup_warning, worktree_diff_summary, worktree_path_for,
};
use super::{HostInner, SubagentContext, SubagentHost, host_from_inner};

const SUBAGENT_PROMPT: &str = "Complete the delegated task and return a concise final answer.";
const SUBAGENT_PROMPT_LEAF: &str =
    "Complete the delegated task and return a concise final answer; you cannot delegate further.";
const SUBAGENT_EXCLUDED_TOOLS: [&str; 3] = ["ask_user", "enter_plan_mode", "exit_plan_mode"];

enum WorktreeChoice {
    Flag(bool),
    FromChildMetadata,
}

fn upgrade_host(inner: &Weak<HostInner>) -> Result<SubagentHost, LoomError> {
    inner
        .upgrade()
        .map(host_from_inner)
        .ok_or_else(|| LoomError::new(ErrorKind::Internal, "subagent host is not available"))
}

/// Background launcher that references the host weakly so the runtime's
/// child registry cannot form an ownership cycle with the host.
pub(crate) struct HostChildLauncher {
    inner: Weak<HostInner>,
    worktree: bool,
}

#[async_trait]
impl ChildSessionLauncher for HostChildLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        upgrade_host(&self.inner)?
            .spawn_child_with_worktree(spec, self.worktree)
            .await
    }
}

/// Background runner that references the host weakly so finished or stopped
/// children never keep the session host alive.
pub(crate) struct HostChildRunner {
    inner: Weak<HostInner>,
    worktree: bool,
}

#[async_trait]
impl ChildAgentRunner for HostChildRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        upgrade_host(&self.inner)?
            .run_child_with_worktree(&spec, self.worktree, cancel, progress)
            .await
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        upgrade_host(&self.inner)?
            .resume_child_with_worktree(&spec, cancel, progress)
            .await
    }

    fn steer_child(&self, child_session_id: &str, input: &str) -> Result<bool, LoomError> {
        upgrade_host(&self.inner)?.steer_child(child_session_id, input)
    }
}

/// Removes a child's steer handle when the run future ends, including on
/// cancellation or error.
struct SteerGuard {
    inner: Weak<HostInner>,
    child_session_id: String,
}

impl Drop for SteerGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner
                .steers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.child_session_id);
        }
    }
}

impl SubagentHost {
    pub(crate) fn background_launcher(&self, worktree: bool) -> Arc<dyn ChildSessionLauncher> {
        Arc::new(HostChildLauncher {
            inner: Arc::downgrade(&self.inner),
            worktree,
        })
    }

    pub(crate) fn background_runner(&self, worktree: bool) -> Arc<dyn ChildAgentRunner> {
        Arc::new(HostChildRunner {
            inner: Arc::downgrade(&self.inner),
            worktree,
        })
    }

    /// Run a child agent loop in the parent workspace or a fresh git worktree.
    pub async fn run_child_with_worktree(
        &self,
        spec: &ChildRunSpec,
        worktree: bool,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::Flag(worktree),
            cancel,
            progress,
            false,
        )
        .await
    }

    /// Resume a finished child session by running another turn on its existing
    /// transcript and workspace without creating a new session or link record.
    pub async fn resume_child_with_worktree(
        &self,
        spec: &ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::FromChildMetadata,
            cancel,
            progress,
            true,
        )
        .await
    }

    async fn run_child_attempt(
        &self,
        spec: &ChildRunSpec,
        worktree: WorktreeChoice,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        resume: bool,
    ) -> Result<ChildRunResult, LoomError> {
        let context = self.context()?;
        let child_session_id = spec.child_session_id.as_str();
        let prompt = spec.prompt.as_str();
        let max_turns = spec.max_turns;
        let definition = &spec.definition;
        let worktree_path = resolve_worktree(&context, child_session_id, &worktree)?;
        let child_workspace = worktree_path
            .clone()
            .unwrap_or_else(|| context.workspace.clone());
        let max_image_bytes = context.config.media.resolved_read_max_image_bytes();
        let parent_tools = context.toolkit.active_tools();
        let mut assembled_tools = Vec::with_capacity(parent_tools.len() + 2);
        let delegate_tool: Arc<dyn Tool> = wrap_child_tool(
            Arc::new(
                DelegateTool::at_depth(self.clone(), spec.depth)
                    .with_parent_session(child_session_id.to_string()),
            ),
            &context.config,
        );
        let send_message_tool: Arc<dyn Tool> = wrap_child_tool(
            Arc::new(
                SendMessageTool::new(self.clone())
                    .with_caller_session(child_session_id.to_string()),
            ),
            &context.config,
        );
        let stop_subagent_tool: Arc<dyn Tool> = wrap_child_tool(
            Arc::new(
                StopSubagentTool::new(self.clone())
                    .with_caller_session(child_session_id.to_string()),
            ),
            &context.config,
        );
        let mut delegate_placed = false;
        let mut send_placed = false;
        let mut stop_placed = false;
        for tool in &parent_tools {
            if tool.name() == DELEGATE_TOOL_NAME {
                if !delegate_placed {
                    assembled_tools.push(delegate_tool.clone());
                    delegate_placed = true;
                }
                continue;
            }
            if tool.name() == SEND_MESSAGE_TOOL_NAME {
                if !send_placed {
                    assembled_tools.push(send_message_tool.clone());
                    send_placed = true;
                }
                continue;
            }
            if tool.name() == STOP_SUBAGENT_TOOL_NAME {
                if !stop_placed {
                    assembled_tools.push(stop_subagent_tool.clone());
                    stop_placed = true;
                }
                continue;
            }
            if worktree_path.is_some()
                && let Some(rebound) = workspace_tool(
                    tool.name(),
                    &child_workspace,
                    max_image_bytes,
                    &context.config,
                )
            {
                assembled_tools.push(rebound);
            } else {
                assembled_tools.push(tool.clone());
            }
        }
        if !delegate_placed {
            assembled_tools.push(delegate_tool);
        }
        if !send_placed {
            assembled_tools.push(send_message_tool);
        }
        if !stop_placed {
            assembled_tools.push(stop_subagent_tool);
        }
        let max_depth = self.inner.runtime.limits().max_depth;
        let mut framework_excluded: Vec<&str> = SUBAGENT_EXCLUDED_TOOLS.to_vec();
        if spec.depth >= max_depth {
            framework_excluded.extend([SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME]);
        }
        let mut child_tools = apply_tool_filter(
            assembled_tools,
            definition,
            spec.depth,
            max_depth,
            &framework_excluded,
        );
        ensure_toolset_non_empty(definition, &child_tools)?;
        // Injected after the definition filter so allowlists cannot remove the
        // child's only way to report progress to its coordinator.
        if !child_tools
            .iter()
            .any(|tool| tool.name() == RESPOND_TO_COORDINATOR_TOOL_NAME)
        {
            let respond: Arc<dyn Tool> = Arc::new(RespondToCoordinatorTool::new(
                self.clone(),
                child_session_id.to_string(),
            ));
            child_tools.push(wrap_child_tool(respond, &context.config));
        }
        let definitions: Vec<ToolDefinition> = child_tools
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect();
        let tool_names = tool_names_from_definitions(&definitions);
        let mut system_prompt = crate::prompt::build_system_prompt_sections_with_trust(
            &child_workspace,
            &definitions,
            &context.resources,
            context.config.trust_project,
        );
        let subagent_prompt = if spec.depth < max_depth {
            SUBAGENT_PROMPT
        } else {
            SUBAGENT_PROMPT_LEAF
        };
        system_prompt.push(PromptSection::new("subagent", "Subagent", subagent_prompt));
        if let Some(definition_prompt) = definition
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
        {
            system_prompt.push(PromptSection::new(
                "subagent_definition",
                "Subagent Definition",
                definition_prompt,
            ));
        }
        let restriction: Option<Arc<dyn loom_core::PermissionPolicy>> =
            definition.permission_mode.as_ref().map(|mode| {
                Arc::new(PolicyEngine::new(mode.clone())) as Arc<dyn loom_core::PermissionPolicy>
            });
        let policy = Arc::new(context.permission_snapshot.narrowed(restriction));
        let permission_mode = definition
            .permission_mode
            .clone()
            .unwrap_or_else(|| context.permission_snapshot.mode().clone());
        let (child_provider, child_provider_name, child_model, child_params) =
            match definition.model.as_deref() {
                Some(reference) => {
                    let catalog = build_catalog(&context.config);
                    let resolved = crate::config::resolve_subagent_model(
                        &context.config,
                        &catalog,
                        &context.provider_name,
                        reference,
                    )?;
                    let provider = if resolved.provider == context.provider_name {
                        context.provider.clone()
                    } else if let Some(resolver) = &context.provider_resolver {
                        resolver(&resolved)?
                    } else {
                        crate::config::build_provider_with_config(&context.config, &resolved)?
                    };
                    let mut params = context.params.clone();
                    if params.max_tokens.is_none() && resolved.params.max_tokens.is_some() {
                        params.max_tokens = resolved.params.max_tokens;
                    }
                    (provider, resolved.provider, resolved.model, params)
                }
                None => (
                    context.provider.clone(),
                    logical_provider_name(&context),
                    context.model.clone(),
                    context.params.clone(),
                ),
            };
        let mut builder = Agent::builder(child_provider, child_model.clone())
            .tools(child_tools)
            .hooks(context.hooks.clone())
            .params(child_params)
            .max_turns(max_turns)
            .system_prompt(system_prompt.clone())
            .permission_mode(permission_mode)
            .permission_policy(policy);
        for middleware in &context.middlewares {
            builder = builder.middleware(Arc::clone(middleware));
        }
        let agent = builder.build();
        let pending_steering = Arc::new(StdMutex::new(Vec::<AgentInput>::new()));
        self.inner
            .steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                child_session_id.to_string(),
                SteerHandle {
                    agent: agent.clone(),
                    pending: pending_steering.clone(),
                },
            );
        let _steer_guard = SteerGuard {
            inner: Arc::downgrade(&self.inner),
            child_session_id: child_session_id.to_string(),
        };

        let store = context.store.clone();
        let agent_context = if resume {
            let session = store.load(child_session_id)?;
            let mut projected = session.project()?;
            projected = microcompact_messages(&projected, &MicroCompactionConfig::default());
            limit_context_media(
                &mut projected,
                context.config.media.resolved_max_context_images(),
            );
            projected
        } else {
            Vec::new()
        };
        store.append(
            child_session_id,
            EntryKind::ModelChange {
                model: child_model.clone(),
                provider: Some(child_provider_name),
            },
        )?;
        record_prompt_snapshot(
            store.as_ref(),
            child_session_id,
            &system_prompt.render(),
            &system_prompt.sections,
            &tool_names,
        )?;
        store.append(
            child_session_id,
            EntryKind::Message {
                message: Message::user(prompt),
            },
        )?;

        let notifications = notifications_for_context(&context);
        let mut stream = agent.run(agent_context, prompt, cancel);
        let mut tool_results: Vec<ContentBlock> = Vec::new();
        let mut result_ids: HashSet<String> = HashSet::new();
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let mut last_assistant_text = String::new();
        let mut end_reason: Option<AgentEndReason> = None;
        let mut stream_error: Option<LoomError> = None;
        let mut expect_initial_echo = !prompt.is_empty();
        while let Some(event) = stream.next().await {
            notifications.emit_child_event(child_session_id, &event);
            match &event {
                AgentEvent::MessageEnd { message } => {
                    if message.role == Role::User {
                        // The host persists the initial prompt itself; later
                        // user messages are materialized steer input and stay
                        // only when actually delivered.
                        if expect_initial_echo {
                            expect_initial_echo = false;
                        } else {
                            let delivered = {
                                let mut queue = pending_steering
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner());
                                if queue
                                    .first()
                                    .is_some_and(|steer| steer.to_user_message() == *message)
                                {
                                    queue.remove(0);
                                    true
                                } else {
                                    false
                                }
                            };
                            if delivered && !loom_session::is_subagent_notification_message(message)
                            {
                                store.append(
                                    child_session_id,
                                    EntryKind::Message {
                                        message: message.clone(),
                                    },
                                )?;
                            }
                        }
                    } else {
                        if message.role == Role::Assistant {
                            let text = assistant_text(message);
                            if !text.is_empty() {
                                last_assistant_text = text;
                            }
                            for block in &message.content {
                                if let ContentBlock::ToolCall { id, name, .. } = block {
                                    pending_calls.push((id.clone(), name.clone()));
                                }
                            }
                        }
                        if message.role == Role::Tool {
                            let mut delivered = Vec::new();
                            for block in &message.content {
                                if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                                    result_ids.insert(tool_call_id.clone());
                                    delivered.push(tool_call_id.clone());
                                }
                            }
                            if !delivered.is_empty() {
                                tool_results.retain(|block| match block {
                                    ContentBlock::ToolResult { tool_call_id, .. } => {
                                        !delivered.contains(tool_call_id)
                                    }
                                    _ => true,
                                });
                            }
                        }
                        store.append(
                            child_session_id,
                            EntryKind::Message {
                                message: message.clone(),
                            },
                        )?;
                        if let Some(usage) = message.usage {
                            record_usage(
                                store.as_ref(),
                                child_session_id,
                                &usage,
                                Some(child_model.as_str()),
                            )?;
                        }
                    }
                }
                AgentEvent::ToolExecutionUpdate {
                    tool_name, update, ..
                } => {
                    if let Some(progress) = &progress {
                        progress(json!({
                            "kind": "subagent_tool_update",
                            "tool": tool_name,
                            "update": update,
                        }));
                    }
                }
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error,
                } => {
                    if let Some(progress) = &progress {
                        progress(json!({
                            "kind": "subagent_tool_end",
                            "tool": tool_name,
                            "is_error": is_error,
                        }));
                    }
                    if result_ids.insert(tool_call_id.clone()) {
                        tool_results.push(ContentBlock::tool_result(
                            tool_call_id.clone(),
                            Some(tool_name.clone()),
                            result.content.clone(),
                            *is_error,
                        ));
                    }
                }
                AgentEvent::TurnEnd { .. } => {
                    if !tool_results.is_empty() {
                        let blocks = std::mem::take(&mut tool_results);
                        store.append(
                            child_session_id,
                            EntryKind::Message {
                                message: Message::tool_results(blocks),
                            },
                        )?;
                    }
                    pending_calls.retain(|(id, _)| !result_ids.contains(id));
                }
                AgentEvent::AgentEnd { reason } => {
                    end_reason = Some(reason.clone());
                }
                AgentEvent::Error { error } if stream_error.is_none() => {
                    stream_error = Some(error.clone());
                }
                _ => {}
            }
        }
        // Finalize any pending tool calls so the persisted child session
        // remains provider-valid and can be inspected after delegation returns.
        if !tool_results.is_empty() {
            let blocks = std::mem::take(&mut tool_results);
            store.append(
                child_session_id,
                EntryKind::Message {
                    message: Message::tool_results(blocks),
                },
            )?;
        }
        let synthetic_reason = match end_reason {
            Some(AgentEndReason::Cancelled) => "tool call cancelled",
            Some(AgentEndReason::Error) => "tool call aborted: agent run ended with error",
            Some(AgentEndReason::MaxTurns) => "tool call not completed: maximum turns reached",
            Some(AgentEndReason::Completed) | None => "tool call ended without a result",
        };
        let synthetic: Vec<ContentBlock> = pending_calls
            .into_iter()
            .filter(|(id, _)| !result_ids.contains(id))
            .map(|(id, name)| {
                ContentBlock::tool_result(
                    id,
                    Some(name),
                    vec![ContentBlock::text(synthetic_reason)],
                    true,
                )
            })
            .collect();
        if !synthetic.is_empty() {
            store.append(
                child_session_id,
                EntryKind::Message {
                    message: Message::tool_results(synthetic),
                },
            )?;
        }
        finish_child_run(
            &context,
            worktree_path.as_deref(),
            max_turns,
            last_assistant_text,
            end_reason,
            stream_error,
        )
    }
}

fn resolve_worktree(
    context: &SubagentContext,
    child_session_id: &str,
    worktree: &WorktreeChoice,
) -> Result<Option<PathBuf>, LoomError> {
    let path = match worktree {
        WorktreeChoice::Flag(true) => {
            Some(worktree_path_for(&context.workspace, child_session_id)?)
        }
        WorktreeChoice::Flag(false) => None,
        WorktreeChoice::FromChildMetadata => {
            let session = context.store.load(child_session_id)?;
            let metadata = child_metadata(&session).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` has no subagent metadata"),
                )
            })?;
            metadata.worktree_path
        }
    };
    if let Some(path) = &path
        && !path.is_dir()
    {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("worktree does not exist: {}", path.display()),
        ));
    }
    Ok(path)
}

fn finish_child_run(
    context: &SubagentContext,
    worktree_path: Option<&Path>,
    max_turns: usize,
    last_assistant_text: String,
    end_reason: Option<AgentEndReason>,
    stream_error: Option<LoomError>,
) -> Result<ChildRunResult, LoomError> {
    if let Some(error) = stream_error {
        let cleanup = context.config.subagent.resolved_worktree_cleanup();
        let warning = cleanup_warning(cleanup, false, &context.workspace, worktree_path);
        return apply_cleanup_warning(Err(error), warning);
    }
    let result = match end_reason {
        Some(AgentEndReason::Completed) => {
            let diff_summary = match worktree_path {
                Some(path) => worktree_diff_summary(path).map(|diff| {
                    Some(if diff.is_empty() {
                        format!("worktree: {}", path.display())
                    } else {
                        format!("worktree: {}\n{diff}", path.display())
                    })
                }),
                None => Ok(None),
            };
            diff_summary.map(|diff_summary| ChildRunResult {
                final_text: last_assistant_text,
                diff_summary,
            })
        }
        Some(AgentEndReason::Cancelled) => Err(LoomError::cancel()),
        Some(AgentEndReason::MaxTurns) => Err(LoomError::new(
            ErrorKind::ToolError,
            format!("subagent exceeded max turns ({max_turns})"),
        )),
        Some(AgentEndReason::Error) => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent ended with error",
        )),
        None => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent stream ended without agent_end",
        )),
    };
    let cleanup = context.config.subagent.resolved_worktree_cleanup();
    let success = result.is_ok();
    let warning = cleanup_warning(cleanup, success, &context.workspace, worktree_path);
    apply_cleanup_warning(result, warning)
}

fn wrap_child_tool(tool: Arc<dyn Tool>, config: &crate::config::Config) -> Arc<dyn Tool> {
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        let timeout = config.tools.resolve_timeout(tool.name());
        return Arc::new(crate::tools::TimeoutTool::new(tool, timeout));
    }
    tool
}

fn workspace_tool(
    name: &str,
    workspace: &Path,
    max_image_bytes: usize,
    config: &crate::config::Config,
) -> Option<Arc<dyn Tool>> {
    let tool: Arc<dyn Tool> = match name {
        "read" => Arc::new(crate::tools::ReadTool::with_max_image_bytes(
            workspace.to_path_buf(),
            max_image_bytes,
        )),
        "write" => Arc::new(crate::tools::WriteTool::new(workspace.to_path_buf())),
        "edit" => Arc::new(crate::tools::EditTool::new(workspace.to_path_buf())),
        "bash" => Arc::new(crate::tools::BashTool::new(workspace.to_path_buf())),
        "glob" => Arc::new(crate::tools::GlobTool::new(workspace.to_path_buf())),
        "grep" => Arc::new(crate::tools::GrepTool::new(workspace.to_path_buf())),
        _ => return None,
    };
    Some(wrap_child_tool(tool, config))
}

fn assistant_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn logical_provider_name(context: &SubagentContext) -> String {
    let mut config = context.config.clone();
    config.model = Some(context.model.clone());
    let catalog = crate::config::build_catalog(&config);
    crate::config::resolve_model_with_env(&config, &catalog, &|key| {
        if key == "LOOM_MODEL" {
            None
        } else {
            std::env::var(key).ok()
        }
    })
    .map(|resolved| resolved.provider)
    .unwrap_or_else(|_| context.provider.name().to_string())
}
