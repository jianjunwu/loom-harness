use std::future::Future;
use std::task::Poll;

use async_trait::async_trait;
use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, media_token_estimate};
use loom_core::{CancellationToken, ContentBlock, LoomError, Message, Role};

use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::session::{Session, effective_messages, is_synthetic_summary_message};
use crate::store::SessionStore;

#[derive(Debug, Clone)]
pub struct CompactionConfig {
    /// Context window size in tokens.
    pub context_window: usize,
    /// Fraction of the context reserved (unused for input), default 0.2.
    pub reserve_ratio: f64,
    /// Recent user turns to keep verbatim, default 2.
    pub keep_turns: usize,
}

impl CompactionConfig {
    pub fn new(context_window: usize) -> Self {
        Self {
            context_window,
            reserve_ratio: 0.2,
            keep_turns: 2,
        }
    }
}

fn count_block_chars(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                let args = serde_json::to_string(arguments).unwrap_or_default();
                name.chars().count() + args.chars().count()
            }
            ContentBlock::ToolResult { content, .. } => count_block_chars(content),
            // Media payloads are base64 and wildly overstate token usage; use
            // the same flat per-kind token budget as core's request estimator.
            ContentBlock::Media { kind, .. } => {
                media_token_estimate(kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
            }
            ContentBlock::Hint { hint } => hint.chars().count(),
            ContentBlock::Custom { kind, data } => {
                let data = serde_json::to_string(data).unwrap_or_default();
                kind.chars().count() + data.chars().count()
            }
        })
        .sum()
}

pub fn estimate_message_tokens(message: &Message) -> usize {
    count_block_chars(&message.content).div_ceil(4)
}

pub fn estimate_tokens(messages: &[Message]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

fn compaction_threshold(config: &CompactionConfig) -> usize {
    let threshold = (config.context_window as f64 * (1.0 - config.reserve_ratio)).floor();
    if threshold <= 0.0 {
        0
    } else {
        threshold as usize
    }
}

pub fn needs_compaction(messages: &[Message], config: &CompactionConfig) -> bool {
    needs_compaction_with_usage(messages, config, None)
}

/// Usage-driven compaction trigger. A provider-reported input token count wins
/// over the local character estimate because it reflects the real request.
pub fn needs_compaction_with_usage(
    messages: &[Message],
    config: &CompactionConfig,
    last_input_tokens: Option<u64>,
) -> bool {
    if config.context_window == 0 {
        return false;
    }
    let threshold = compaction_threshold(config);
    match last_input_tokens {
        Some(tokens) => tokens as usize > threshold,
        None => estimate_tokens(messages) > threshold,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPlan {
    pub replaces_up_to: EntryId,
    /// Backing entry id of the first kept message. Synthetic summary messages
    /// have no entry id and are skipped; `None` when no kept message is backed.
    pub first_kept_entry_id: Option<EntryId>,
    pub messages_to_summarize: Vec<Message>,
    pub kept_messages: Vec<Message>,
    pub estimated_tokens: usize,
}

/// Plan compaction for the session's current leaf. Returns `Ok(None)` if not
/// needed or if there are no older turns to summarize.
pub fn plan_compaction(
    session: &Session,
    config: &CompactionConfig,
) -> Result<Option<CompactionPlan>, LoomError> {
    plan_compaction_with(session, config, false)
}

/// Like [`plan_compaction`], but plans even when the estimated token count is
/// below the threshold (used by an explicit `/compact` command).
pub fn plan_compaction_forced(
    session: &Session,
    config: &CompactionConfig,
) -> Result<Option<CompactionPlan>, LoomError> {
    plan_compaction_with(session, config, true)
}

fn build_turns(effective: &[(Option<EntryId>, Message)]) -> Vec<Vec<usize>> {
    let mut turns: Vec<Vec<usize>> = Vec::new();
    let mut preamble: Vec<usize> = Vec::new();
    for (idx, (_, message)) in effective.iter().enumerate() {
        if is_synthetic_summary_message(message) {
            // Summaries attach to the surrounding turn instead of starting a
            // new user turn; leading summaries form the first turn's preamble.
            if let Some(last) = turns.last_mut() {
                last.push(idx);
            } else {
                preamble.push(idx);
            }
            continue;
        }
        if message.role == Role::User || turns.is_empty() {
            let mut turn = std::mem::take(&mut preamble);
            turn.push(idx);
            turns.push(turn);
        } else if let Some(last) = turns.last_mut() {
            last.push(idx);
        }
    }
    if !preamble.is_empty() {
        turns.push(preamble);
    }
    turns
}

fn build_plan(
    effective: &[(Option<EntryId>, Message)],
    path: &[&SessionEntry],
    turns: &[Vec<usize>],
    split_at: usize,
) -> Result<Option<CompactionPlan>, LoomError> {
    let mut messages_to_summarize = Vec::new();
    let mut replaces_up_to: Option<EntryId> = None;
    for turn in &turns[..split_at] {
        for &idx in turn {
            let (entry_id, message) = &effective[idx];
            if let Some(entry_id) = entry_id {
                replaces_up_to = Some(entry_id.clone());
            }
            messages_to_summarize.push(message.clone());
        }
    }

    let mut kept_messages = Vec::new();
    let mut first_kept_entry_id: Option<EntryId> = None;
    for turn in &turns[split_at..] {
        for &idx in turn {
            let (entry_id, message) = &effective[idx];
            if first_kept_entry_id.is_none()
                && let Some(entry_id) = entry_id
            {
                first_kept_entry_id = Some(entry_id.clone());
            }
            kept_messages.push(message.clone());
        }
    }

    let replaces_up_to = match replaces_up_to {
        Some(entry_id) => entry_id,
        None => {
            // Only synthetic summary messages were summarized: keep pointing at
            // the existing compaction boundary.
            let existing_boundary = path.iter().rev().find_map(|entry| match &entry.kind {
                EntryKind::Compaction { replaces_up_to, .. } => Some(replaces_up_to.clone()),
                _ => None,
            });
            match existing_boundary {
                Some(boundary) => boundary,
                None => return Ok(None),
            }
        }
    };

    let estimated_tokens: usize = effective
        .iter()
        .map(|(_, message)| estimate_message_tokens(message))
        .sum();
    Ok(Some(CompactionPlan {
        replaces_up_to,
        first_kept_entry_id,
        messages_to_summarize,
        kept_messages,
        estimated_tokens,
    }))
}

fn split_at_plan(
    session: &Session,
    config: &CompactionConfig,
    split_at: impl FnOnce(&[(Option<EntryId>, Message)], &[Vec<usize>]) -> usize,
) -> Result<Option<CompactionPlan>, LoomError> {
    let path = session.current_path()?;
    let effective = effective_messages(&path)?;

    // v2 projection never contains System messages, so an empty effective
    // transcript means there is nothing to compact.
    if effective.is_empty() {
        return Ok(None);
    }

    let turns = build_turns(&effective);
    if turns.len() <= config.keep_turns {
        return Ok(None);
    }
    let split_at = split_at(&effective, &turns);
    build_plan(&effective, &path, &turns, split_at)
}

fn plan_compaction_with(
    session: &Session,
    config: &CompactionConfig,
    force: bool,
) -> Result<Option<CompactionPlan>, LoomError> {
    let projected = session.project()?;
    if !force && !needs_compaction(&projected, config) {
        return Ok(None);
    }
    split_at_plan(session, config, |_, turns| turns.len() - config.keep_turns)
}

/// Plan a partial compaction: summarize the fewest oldest whole turns so the
/// remaining transcript estimate is at or below `target_tokens`. Always
/// summarizes at least one older turn and never touches the newest
/// `keep_turns` turns.
pub fn plan_partial_compaction(
    session: &Session,
    config: &CompactionConfig,
    target_tokens: usize,
) -> Result<Option<CompactionPlan>, LoomError> {
    split_at_plan(session, config, |effective, turns| {
        let max_summable = turns.len() - config.keep_turns;
        let turn_tokens: Vec<usize> = turns
            .iter()
            .map(|turn| {
                turn.iter()
                    .map(|&idx| estimate_message_tokens(&effective[idx].1))
                    .sum()
            })
            .collect();
        for candidate in 1..=max_summable {
            let remaining: usize = turn_tokens[candidate..].iter().sum();
            if remaining <= target_tokens {
                return candidate;
            }
        }
        // Keeping only `keep_turns` is still over target: summarize every turn
        // older than `keep_turns`.
        max_summable
    })
}

/// Race a fallible future against cancellation, polling cancellation first so
/// an already-cancelled token wins even when the future is also ready.
async fn race_cancel<T>(
    future: impl Future<Output = Result<T, LoomError>>,
    cancel: &CancellationToken,
) -> Result<T, LoomError> {
    let mut future = std::pin::pin!(future);
    let mut cancelled = std::pin::pin!(cancel.cancelled());
    std::future::poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(LoomError::cancel()));
        }
        future.as_mut().poll(cx)
    })
    .await
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError>;

    async fn summarize_with_instructions(
        &self,
        messages: &[Message],
        _instructions: Option<&str>,
    ) -> Result<String, LoomError> {
        self.summarize(messages).await
    }

    /// Cancellation-aware summarization. Implementations that do not override
    /// this still return promptly because the default races the future against
    /// the token.
    async fn summarize_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        race_cancel(self.summarize(messages), cancel).await
    }

    async fn summarize_with_instructions_and_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        race_cancel(
            self.summarize_with_instructions(messages, instructions),
            cancel,
        )
        .await
    }
}

#[derive(Debug, Clone, Default)]
pub struct CompactionOptions {
    pub force: bool,
    pub instructions: Option<String>,
    pub partial_target_tokens: Option<usize>,
}

/// If needed, plan -> summarize -> append a compaction entry.
pub async fn compact_session(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
) -> Result<Option<SessionEntry>, LoomError> {
    compact_session_with_options(
        store,
        session_id,
        config,
        summarizer,
        &CompactionOptions::default(),
    )
    .await
}

/// Like [`compact_session`], but compacts whenever there are turns to
/// summarize regardless of the token threshold.
pub async fn compact_session_forced(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
) -> Result<Option<SessionEntry>, LoomError> {
    let options = CompactionOptions {
        force: true,
        ..CompactionOptions::default()
    };
    compact_session_with_options(store, session_id, config, summarizer, &options).await
}

pub async fn compact_session_with(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
    force: bool,
) -> Result<Option<SessionEntry>, LoomError> {
    let options = CompactionOptions {
        force,
        ..CompactionOptions::default()
    };
    compact_session_with_options(store, session_id, config, summarizer, &options).await
}

/// Compaction with explicit options: forced planning, summarizer instructions,
/// or a partial compaction target token budget.
pub async fn compact_session_with_options(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
    options: &CompactionOptions,
) -> Result<Option<SessionEntry>, LoomError> {
    compact_session_with_options_and_cancel(
        store,
        session_id,
        config,
        summarizer,
        options,
        &CancellationToken::new(),
    )
    .await
}

/// Cancellation-aware variant of [`compact_session_with_options`]: aborts
/// planning and summarization promptly and never appends a compaction entry
/// after the token is cancelled.
pub async fn compact_session_with_options_and_cancel(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
    options: &CompactionOptions,
    cancel: &CancellationToken,
) -> Result<Option<SessionEntry>, LoomError> {
    if cancel.is_cancelled() {
        return Err(LoomError::cancel());
    }
    let session = store.load(session_id)?;
    let plan = match options.partial_target_tokens {
        Some(target_tokens) => plan_partial_compaction(&session, config, target_tokens)?,
        None => plan_compaction_with(&session, config, options.force)?,
    };
    let Some(plan) = plan else {
        return Ok(None);
    };
    let projected = session.project()?;
    let tokens_before = estimate_tokens(&projected);
    let summary = race_cancel(
        summarizer.summarize_with_instructions_and_cancel(
            &plan.messages_to_summarize,
            options.instructions.as_deref(),
            cancel,
        ),
        cancel,
    )
    .await?;
    if cancel.is_cancelled() {
        return Err(LoomError::cancel());
    }
    if summary.trim().is_empty() {
        return Err(LoomError::session("summarizer returned an empty summary"));
    }
    // Revalidate the branch under the store's mutation lock so a concurrent
    // leaf switch cannot slip between the check and the append.
    let expected_leaf = session.leaf.clone();
    let boundary = plan
        .first_kept_entry_id
        .as_deref()
        .unwrap_or(plan.replaces_up_to.as_str())
        .to_string();
    let replaces_up_to = plan.replaces_up_to;
    let first_kept_entry_id = plan.first_kept_entry_id;
    let entry = store.append_transaction(session_id, &mut |latest| {
        if latest.leaf != expected_leaf {
            return Err(LoomError::session(
                "session changed during compaction; retry compaction",
            ));
        }
        let boundary_on_path = latest
            .current_path()?
            .iter()
            .any(|entry| entry.id == boundary);
        if !boundary_on_path {
            return Err(LoomError::session(
                "compaction boundary is no longer on the session path",
            ));
        }
        Ok(Some(EntryKind::Compaction {
            summary: summary.clone(),
            replaces_up_to: replaces_up_to.clone(),
            tokens_before: Some(tokens_before),
            first_kept_entry_id: first_kept_entry_id.clone(),
        }))
    })?;
    entry
        .map(Some)
        .ok_or_else(|| LoomError::session("compaction transaction produced no entry"))
}
