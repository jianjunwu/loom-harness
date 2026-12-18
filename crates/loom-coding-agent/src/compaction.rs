use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use loom_artifacts::BlobStore;
use loom_compaction::CompactionHandler;
use loom_core::CancellationToken;
use loom_core::{
    CompactionTrigger, ContentBlock, LoomError, MediaKind, Message, ModelEvent, ModelParams,
    ModelProvider, ModelRequest, Role, StopReason, Usage,
};

use crate::media::resolve_messages;
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionConfig, CompactionOptions, EntryKind, Session, SessionStore, Summarizer,
    needs_compaction_with_usage,
};
use loom_subagent::RolloutBudget;

/// Usage reported after the last compaction on the current path. Usage entries
/// older than the last compaction describe a pre-compaction transcript and must
/// not retrigger compaction.
pub fn latest_relevant_usage(session: &Session) -> Result<Option<Usage>, LoomError> {
    let path = session.current_path()?;
    let mut usage = None;
    for entry in path {
        match &entry.kind {
            EntryKind::Usage {
                usage: observed, ..
            } => usage = Some(*observed),
            EntryKind::Compaction { .. } => usage = None,
            _ => {}
        }
    }
    Ok(usage)
}

/// True when the most recent transcript boundary on the current path is a
/// compaction with no assistant reply yet. Re-compacting before the provider
/// has seen the compacted context would summarize the fresh summary again.
fn has_unattempted_compaction(session: &Session) -> Result<bool, LoomError> {
    for entry in session.current_path()?.iter().rev() {
        match &entry.kind {
            EntryKind::Message { message } if message.role == Role::Assistant => return Ok(false),
            EntryKind::Compaction { .. } => return Ok(true),
            _ => {}
        }
    }
    Ok(false)
}

/// Session-backed compaction handler for the core compaction middleware.
/// Compacted transcripts are projected from the session log, where media
/// blocks still carry `Artifact` sources; the handler materializes them via
/// the blob store so a compacted request is directly provider-ready.
pub struct CodingCompactionHandler {
    store: Arc<dyn SessionStore>,
    session_id: String,
    config: CompactionConfig,
    summarizer: Arc<dyn Summarizer>,
    blob_store: Arc<dyn BlobStore>,
}

impl CodingCompactionHandler {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: String,
        config: CompactionConfig,
        summarizer: Arc<dyn Summarizer>,
        blob_store: Arc<dyn BlobStore>,
    ) -> Self {
        Self {
            store,
            session_id,
            config,
            summarizer,
            blob_store,
        }
    }

    pub fn config(&self) -> &CompactionConfig {
        &self.config
    }

    async fn compact_forced(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let options = CompactionOptions {
            force: true,
            instructions: None,
            partial_target_tokens: None,
        };
        let entry = compact_session_with_options_and_cancel(
            self.store.as_ref(),
            &self.session_id,
            &self.config,
            self.summarizer.as_ref(),
            &options,
            cancel,
        )
        .await?;
        if entry.is_none() {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let session = self.store.load(&self.session_id)?;
        let mut messages = session.project()?;
        resolve_messages(&mut messages, self.blob_store.as_ref()).await?;
        Ok(Some(messages))
    }
}

const SUMMARIZER_SYSTEM_PROMPT: &str = "You summarize conversations for context compaction. Do not continue the conversation or answer questions in it; reply with the structured summary text only.

Use this exact format:

## Goal
[What the user is trying to accomplish]

## Constraints & Preferences
- [Constraints, preferences, or requirements mentioned by user]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Data, paths, examples, or references needed to continue]

Keep each section concise. Preserve exact file paths, function names, and error messages.";

const TURN_PREFIX_SYSTEM_PROMPT: &str = "You summarize the earlier context of an ongoing conversation for context compaction. Later messages are stored separately and do not need to be reconstructed. Do not continue the conversation or answer questions in it; reply with the checkpoint text only.

Use this exact format:

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

Only summarize information explicitly present above. Do not infer or recreate later messages.";

pub struct ProviderSummarizer {
    provider: Arc<dyn ModelProvider>,
    model: String,
    params: ModelParams,
    cancel: Option<CancellationToken>,
    budget: Option<Arc<RolloutBudget>>,
}

/// Summarization is a plain text completion: tool selection, structured
/// output, stop sequences, and provider-specific extras from the main agent
/// request can break or truncate it, so only sampling controls pass through.
fn summarizer_params(params: &ModelParams) -> ModelParams {
    ModelParams {
        max_tokens: params.max_tokens,
        temperature: params.temperature,
        thinking: params.thinking.clone(),
        response_schema: None,
        top_p: params.top_p,
        stop: None,
        tool_choice: None,
        extra: None,
    }
}

impl ProviderSummarizer {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        model: impl Into<String>,
        params: ModelParams,
    ) -> Self {
        Self {
            provider,
            model: model.into(),
            params,
            cancel: None,
            budget: None,
        }
    }

    /// Attach a cancellation token used by the plain `summarize` entry point,
    /// such as branch summaries that do not accept an explicit token.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Charge summarizer usage to the shared rollout budget.
    pub fn with_budget(mut self, budget: Option<Arc<RolloutBudget>>) -> Self {
        self.budget = budget;
        self
    }

    async fn summarize_inner(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        base_prompt: &str,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let system = match instructions.map(str::trim) {
            Some(instructions) if !instructions.is_empty() => {
                format!("{base_prompt}\n\n{instructions}")
            }
            _ => base_prompt.to_string(),
        };
        let request = ModelRequest {
            model: self.model.clone(),
            system: Some(system),
            messages: vec![Message::user(render_transcript(messages))],
            tools: Vec::new(),
            params: summarizer_params(&self.params),
            cancel: cancel.clone(),
        };
        let mut stream = self.provider.stream(request);
        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(LoomError::cancel()),
                event = stream.next() => event,
            };
            match event {
                Some(ModelEvent::Message(message)) => {
                    if let Some(usage) = &message.usage
                        && let Some(budget) = &self.budget
                    {
                        budget.record_usage(usage);
                    }
                    match message.stop_reason {
                        Some(StopReason::MaxTokens) => {
                            return Err(LoomError::provider(
                                "summarizer response was truncated (max_tokens)",
                            ));
                        }
                        Some(StopReason::Cancelled) => return Err(LoomError::cancel()),
                        Some(StopReason::Error) => {
                            return Err(LoomError::provider(
                                "summarizer response ended with an error",
                            ));
                        }
                        _ => {}
                    }
                    if message
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
                    {
                        return Err(LoomError::provider(
                            "summarizer returned a tool call instead of a summary",
                        ));
                    }
                    let text: String = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if text.trim().is_empty() {
                        return Err(LoomError::provider("summarizer returned no text"));
                    }
                    return Ok(text);
                }
                Some(ModelEvent::Error(error)) => return Err(error),
                Some(_) => {}
                None => {
                    return Err(LoomError::provider(
                        "summarizer stream ended without a message",
                    ));
                }
            }
        }
    }
}

#[async_trait]
impl Summarizer for ProviderSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        let cancel = self.cancel.clone().unwrap_or_default();
        self.summarize_inner(messages, None, SUMMARIZER_SYSTEM_PROMPT, &cancel)
            .await
    }

    async fn summarize_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_inner(messages, None, SUMMARIZER_SYSTEM_PROMPT, cancel)
            .await
    }

    async fn summarize_with_instructions_and_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_inner(messages, instructions, SUMMARIZER_SYSTEM_PROMPT, cancel)
            .await
    }

    async fn summarize_turn_prefix_with_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_inner(messages, instructions, TURN_PREFIX_SYSTEM_PROMPT, cancel)
            .await
    }
}

/// Upper bound for each tool result in the summarizer transcript so one huge
/// command output cannot overflow the summarization request.
const SUMMARY_TOOL_RESULT_CHARS: usize = 2000;

/// Plain-text transcript for summarizing.
pub fn render_transcript(messages: &[Message]) -> String {
    messages
        .iter()
        .map(render_message)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_message(message: &Message) -> String {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut lines = vec![format!("[{role}]")];
    for block in &message.content {
        // Thinking is internal reasoning and would bloat or leak into the
        // summary prompt.
        if matches!(block, ContentBlock::Thinking { .. }) {
            continue;
        }
        lines.push(render_block(block));
    }
    lines.join("\n")
}

fn truncate_summary_text(text: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str(&format!(
        "\n\n[... {} more characters truncated]",
        total_chars - max_chars
    ));
    truncated
}

fn render_block(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { text } => text.clone(),
        ContentBlock::Thinking { .. } => String::new(),
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } => {
            let args = serde_json::to_string(arguments).unwrap_or_else(|_| arguments.to_string());
            format!("tool_call {name}({id}): {args}")
        }
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            let text = content
                .iter()
                .filter_map(|inner| match inner {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let text = truncate_summary_text(&text, SUMMARY_TOOL_RESULT_CHARS);
            let marker = if *is_error { " [error]" } else { "" };
            format!("tool_result {tool_call_id}{marker}: {text}")
        }
        ContentBlock::Media { kind, .. } => match kind {
            MediaKind::Image => "[image]".to_string(),
            MediaKind::Audio => "[audio]".to_string(),
            MediaKind::Video => "[video]".to_string(),
            MediaKind::File => "[file]".to_string(),
        },
        ContentBlock::Hint { hint } => format!("[hint] {hint}"),
        ContentBlock::Custom { kind, .. } => format!("[custom {kind}]"),
    }
}

#[async_trait]
impl CompactionHandler for CodingCompactionHandler {
    async fn compact(&self, trigger: CompactionTrigger) -> Result<Option<Vec<Message>>, LoomError> {
        self.compact_with_cancel(trigger, &CancellationToken::new())
            .await
    }

    async fn compact_with_cancel(
        &self,
        trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        match trigger {
            CompactionTrigger::Threshold { .. } => {
                let session = self.store.load(&self.session_id)?;
                let usage = latest_relevant_usage(&session)?;
                if usage.is_none() && has_unattempted_compaction(&session)? {
                    return Ok(None);
                }
                let projected = session.project()?;
                if !needs_compaction_with_usage(
                    &projected,
                    &self.config,
                    usage.map(|usage| usage.prompt_tokens()),
                ) {
                    return Ok(None);
                }
                self.compact_forced(cancel).await
            }
            CompactionTrigger::Overflow { .. } => self.compact_forced(cancel).await,
            CompactionTrigger::Manual => self.compact_forced(cancel).await,
        }
    }
}
