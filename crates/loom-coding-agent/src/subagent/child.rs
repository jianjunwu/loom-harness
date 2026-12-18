use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind,
    LoomError, Message, PromptSection, Role, ToolDefinition,
};
use loom_session::{
    EntryKind, MicroCompactionConfig, limit_context_media, microcompact_messages,
    record_prompt_snapshot, record_usage,
};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionSpec, SubagentProgress,
};
use serde_json::json;

use crate::config::WorktreeCleanup;
use crate::session_build::{SteerHandle, tool_names_from_definitions};

use super::derive::{child_runtime_middlewares, derive_child_context};
use super::notifications::notifications_for_context;
use super::spawn::child_metadata;
use super::worktree::{
    apply_cleanup_warning, cleanup_warning, worktree_diff_summary, worktree_path_for,
};
use super::{HostInner, SubagentContext, SubagentHost, host_from_inner};

const SUBAGENT_PROMPT: &str = "Complete the delegated task and return a concise final answer.";
const SUBAGENT_PROMPT_LEAF: &str =
    "Complete the delegated task and return a concise final answer; you cannot delegate further.";

enum WorktreeChoice {
    Flag(bool),
    FromChildMetadata,
}

struct RawChildRun {
    last_assistant_text: String,
    end_reason: Option<AgentEndReason>,
    stream_error: Option<LoomError>,
}

/// Applies the worktree cleanup policy exactly once: explicit finalization
/// consumes the guard, while Drop handles a run future dropped on timeout or
/// cancellation before it could finalize.
struct WorktreeFinalizer {
    workspace: PathBuf,
    worktree_path: Option<PathBuf>,
    cleanup: WorktreeCleanup,
    active: bool,
}

impl WorktreeFinalizer {
    fn new(workspace: PathBuf, worktree_path: Option<PathBuf>, cleanup: WorktreeCleanup) -> Self {
        Self {
            workspace,
            worktree_path,
            cleanup,
            active: true,
        }
    }

    fn finalize(
        mut self,
        result: Result<ChildRunResult, LoomError>,
    ) -> Result<ChildRunResult, LoomError> {
        self.active = false;
        let success = result.is_ok();
        let warning = cleanup_warning(
            self.cleanup,
            success,
            &self.workspace,
            self.worktree_path.as_deref(),
        );
        apply_cleanup_warning(result, warning)
    }
}

impl Drop for WorktreeFinalizer {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // The run produced no result: apply the failure cleanup policy.
        let _ = cleanup_warning(
            self.cleanup,
            false,
            &self.workspace,
            self.worktree_path.as_deref(),
        );
    }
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

    async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        if let Ok(host) = upgrade_host(&self.inner) {
            host.abort_spawned_child(child_session_id, self.worktree);
        }
        Ok(())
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
        let root = self.context()?;
        let child_session_id = spec.child_session_id.as_str();
        let metadata = {
            let session = root.store.load(child_session_id)?;
            child_metadata(&session).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` has no subagent metadata"),
                )
            })?
        };
        let parent_session_id = metadata
            .parent_session_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "child session `{child_session_id}` metadata is missing parent_session_id"
                    ),
                )
            })?;
        let parent_context = self.context_for(&parent_session_id)?;
        let worktree_path =
            resolve_worktree(&parent_context, &metadata, child_session_id, &worktree)?;
        // The guard covers every exit from here, including a dropped future
        // when the runtime times out or cancels the child run.
        let finalizer = WorktreeFinalizer::new(
            parent_context.workspace.clone(),
            worktree_path.clone(),
            parent_context.config.subagent.resolved_worktree_cleanup(),
        );
        let outcome = self
            .run_child_body(
                spec,
                resume,
                &parent_context,
                worktree_path.as_deref(),
                cancel,
                progress,
            )
            .await;
        let result = match outcome {
            Ok(outcome) => child_run_result(
                worktree_path.as_deref(),
                spec.max_turns,
                outcome.last_assistant_text,
                outcome.end_reason,
                outcome.stream_error,
            ),
            Err(error) => Err(error),
        };
        finalizer.finalize(result)
    }

    async fn run_child_body(
        &self,
        spec: &ChildRunSpec,
        resume: bool,
        parent_context: &SubagentContext,
        worktree_path: Option<&Path>,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<RawChildRun, LoomError> {
        let child_session_id = spec.child_session_id.as_str();
        let prompt = spec.prompt.as_str();
        let max_turns = spec.max_turns;
        let definition = &spec.definition;
        let context = derive_child_context(
            self,
            parent_context,
            child_session_id,
            definition,
            spec.depth,
            worktree_path,
        )?;
        let _context_guard = self.register_child_context(child_session_id, context.clone());
        let child_workspace = context.workspace.clone();
        let child_tools = context.toolkit.active_tools();
        let definitions: Vec<ToolDefinition> = child_tools
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect();
        let tool_names = tool_names_from_definitions(&definitions);
        let max_depth = self.inner.runtime.limits().max_depth;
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
        let policy: Arc<dyn loom_core::PermissionPolicy> =
            Arc::new(context.permission_snapshot.clone());
        let permission_mode = context.permission_snapshot.mode().clone();
        let child_provider = context.provider.clone();
        let child_provider_name = context.provider_name.clone();
        let child_model = context.model.clone();
        let child_params = context.params.clone();
        let mut builder = Agent::builder(child_provider, child_model.clone())
            .tools(child_tools)
            .hooks(context.hooks_for_child_run())
            .params(child_params)
            .max_turns(max_turns)
            .system_prompt(system_prompt.clone())
            .permission_mode(permission_mode)
            .permission_policy(policy);
        for middleware in child_runtime_middlewares(&context) {
            builder = builder.middleware(middleware);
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
        Ok(RawChildRun {
            last_assistant_text,
            end_reason,
            stream_error,
        })
    }
}

fn resolve_worktree(
    parent_context: &SubagentContext,
    metadata: &super::spawn::ChildMetadata,
    child_session_id: &str,
    worktree: &WorktreeChoice,
) -> Result<Option<PathBuf>, LoomError> {
    let path = match worktree {
        WorktreeChoice::Flag(true) => Some(worktree_path_for(
            &parent_context.workspace,
            child_session_id,
        )?),
        WorktreeChoice::Flag(false) => None,
        WorktreeChoice::FromChildMetadata => {
            if let Some(path) = &metadata.worktree_path {
                Some(path.clone())
            } else if metadata.worktree {
                Some(worktree_path_for(
                    &parent_context.workspace,
                    child_session_id,
                )?)
            } else {
                None
            }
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

fn child_run_result(
    worktree_path: Option<&Path>,
    max_turns: usize,
    last_assistant_text: String,
    end_reason: Option<AgentEndReason>,
    stream_error: Option<LoomError>,
) -> Result<ChildRunResult, LoomError> {
    if let Some(error) = stream_error {
        return Err(error);
    }
    match end_reason {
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
    }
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
