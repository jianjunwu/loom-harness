//! Session turns, compaction, and branching.

use futures::StreamExt;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, LoomError, Message,
};
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionOptions, EntryKind, SessionEntry, limit_context_media, needs_compaction_with_usage,
    record_prompt_snapshot, record_usage,
};

use crate::compaction::latest_relevant_usage;
use crate::config;
use crate::prompt::system_prompt_for;
use crate::session_build::tool_names_from_definitions;

use super::{CodingSession, ProviderSummarizer};

impl CodingSession {
    /// Drive one user turn.
    pub async fn run_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let input: AgentInput = input.into();
        // MCP connections may have completed since the last turn; pick up new
        // tools/groups before building the prompt snapshot and model request.
        let mcp_changed = {
            let mut manager = self.mcp.lock().await;
            manager.ensure_ready().await
        };
        if mcp_changed {
            let _ = self.rebuild_current();
        }

        let compaction_config = config::compaction_config(&self.resolved, &self.config);
        let session = self.load_session()?;
        let relevant_usage = latest_relevant_usage(&session)?;
        let projected = session.project()?;
        if needs_compaction_with_usage(
            &projected,
            &compaction_config,
            relevant_usage.map(|usage| usage.prompt_tokens()),
        ) {
            // A usage-based trigger can fire while the local character estimate
            // is still under threshold, so compact forcefully once triggered.
            self.compact_with_cancel(true, cancel.clone()).await?;
        }
        let mut context = self.project()?;
        // Truncate older large tool results in the request projection only; the
        // session log keeps the original entries.
        context = loom_session::microcompact_messages(
            &context,
            &loom_session::MicroCompactionConfig::default(),
        );
        // Cap older images in the model-visible request only; the session log
        // keeps every original media block.
        limit_context_media(
            &mut context,
            self.config.media.resolved_max_context_images(),
        );

        let definitions = self.toolkit.active_definitions();
        let sections =
            system_prompt_for(&self.workspace, &definitions, &self.resources, &self.plan);
        record_prompt_snapshot(
            self.store.as_ref(),
            &self.session_id,
            &sections.render(),
            &sections.sections,
            &tool_names_from_definitions(&definitions),
        )?;

        let store = self.store.clone();
        let session_id = self.session_id.clone();
        store.append(
            &session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        )?;

        let agent = self.agent.clone();
        let pending = self.pending_steering.clone();
        let mut stream = agent.run(context, input, cancel);
        let mut turn_tool_results: Vec<ContentBlock> = Vec::new();
        let mut end_reason: Option<AgentEndReason> = None;

        while let Some(event) = stream.next().await {
            match &event {
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error,
                } => {
                    turn_tool_results.push(ContentBlock::tool_result(
                        tool_call_id.clone(),
                        Some(tool_name.clone()),
                        result.content.clone(),
                        *is_error,
                    ));
                }
                AgentEvent::MessageEnd { message } => {
                    store.append(
                        &session_id,
                        EntryKind::Message {
                            message: message.clone(),
                        },
                    )?;
                    if let Some(usage) = message.usage {
                        record_usage(
                            store.as_ref(),
                            &session_id,
                            &usage,
                            Some(self.resolved.model.as_str()),
                        )?;
                    }
                }
                AgentEvent::TurnEnd { .. } => {
                    if !turn_tool_results.is_empty() {
                        let blocks = std::mem::take(&mut turn_tool_results);
                        store.append(
                            &session_id,
                            EntryKind::Message {
                                message: Message::tool_results(blocks),
                            },
                        )?;
                    }
                    let steered: Vec<AgentInput> = {
                        let mut queue = pending.lock().unwrap_or_else(|e| e.into_inner());
                        queue.drain(..).collect()
                    };
                    for s in steered {
                        store.append(
                            &session_id,
                            EntryKind::Message {
                                message: s.to_user_message(),
                            },
                        )?;
                    }
                }
                AgentEvent::AgentEnd { reason } => {
                    end_reason = Some(reason.clone());
                }
                _ => {}
            }
            on_event(&event);
        }

        end_reason.ok_or_else(|| LoomError::session("agent stream ended without agent_end"))
    }

    pub async fn compact(&mut self, force: bool) -> Result<Option<SessionEntry>, LoomError> {
        self.compact_with_cancel(force, CancellationToken::new())
            .await
    }

    pub async fn compact_with_cancel(
        &mut self,
        force: bool,
        cancel: CancellationToken,
    ) -> Result<Option<SessionEntry>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let compaction_config = config::compaction_config(&self.resolved, &self.config);
        let summarizer = ProviderSummarizer::new(
            self.provider.clone(),
            self.resolved.model.clone(),
            self.resolved.params.clone(),
        )
        .with_cancel(cancel.clone());
        let options = CompactionOptions {
            force,
            ..CompactionOptions::default()
        };
        compact_session_with_options_and_cancel(
            self.store.as_ref(),
            &self.session_id,
            &compaction_config,
            &summarizer,
            &options,
            &cancel,
        )
        .await
    }

    pub async fn fork(&mut self, entry_id: &str) -> Result<Option<String>, LoomError> {
        self.fork_with_cancel(entry_id, CancellationToken::new())
            .await
    }

    pub async fn fork_with_cancel(
        &mut self,
        entry_id: &str,
        cancel: CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let summarizer = ProviderSummarizer::new(
            self.provider.clone(),
            self.resolved.model.clone(),
            self.resolved.params.clone(),
        )
        .with_cancel(cancel);
        let outcome = loom_session::fork_with_summary(
            self.store.as_ref(),
            &self.session_id,
            entry_id,
            &summarizer,
        )
        .await?;
        Ok(outcome.summary_entry.and_then(|entry| match entry.kind {
            EntryKind::BranchSummary { summary, .. } => Some(summary),
            _ => None,
        }))
    }
}
