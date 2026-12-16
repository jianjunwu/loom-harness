use async_trait::async_trait;
use loom_core::{ContentBlock, LoomError, Message, Role};

use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::session::{Session, effective_messages};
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
            ContentBlock::Image { .. } => 0,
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

pub fn needs_compaction(messages: &[Message], config: &CompactionConfig) -> bool {
    if config.context_window == 0 {
        return false;
    }
    let threshold = (config.context_window as f64 * (1.0 - config.reserve_ratio)).floor();
    let threshold = if threshold <= 0.0 {
        0
    } else {
        threshold as usize
    };
    estimate_tokens(messages) > threshold
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPlan {
    pub replaces_up_to: EntryId,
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

fn plan_compaction_with(
    session: &Session,
    config: &CompactionConfig,
    force: bool,
) -> Result<Option<CompactionPlan>, LoomError> {
    let path = session.current_path()?;
    let effective = effective_messages(&path)?;

    // v2 projection never contains System messages, so an empty effective
    // transcript means there is nothing to compact.
    if effective.is_empty() {
        return Ok(None);
    }

    let projected: Vec<Message> = effective
        .iter()
        .map(|(_, message)| message.clone())
        .collect();
    if !force && !needs_compaction(&projected, config) {
        return Ok(None);
    }

    let mut turns: Vec<Vec<usize>> = Vec::new();
    for (idx, (_, message)) in effective.iter().enumerate() {
        if message.role == Role::User || turns.is_empty() {
            turns.push(vec![idx]);
        } else if let Some(last) = turns.last_mut() {
            last.push(idx);
        }
    }

    if turns.len() <= config.keep_turns {
        return Ok(None);
    }

    let split_at = turns.len() - config.keep_turns;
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
    for turn in &turns[split_at..] {
        for &idx in turn {
            kept_messages.push(effective[idx].1.clone());
        }
    }

    let replaces_up_to = match replaces_up_to {
        Some(entry_id) => entry_id,
        None => {
            // Only synthetic summary messages were summarized: keep pointing at
            // the existing compaction boundary.
            let mut existing_boundary: Option<EntryId> = None;
            for entry in &path {
                if let EntryKind::Compaction { replaces_up_to, .. } = &entry.kind {
                    existing_boundary = Some(replaces_up_to.clone());
                }
            }
            match existing_boundary {
                Some(boundary) => boundary,
                None => return Ok(None),
            }
        }
    };

    let estimated_tokens = estimate_tokens(&projected);
    Ok(Some(CompactionPlan {
        replaces_up_to,
        messages_to_summarize,
        kept_messages,
        estimated_tokens,
    }))
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError>;
}

/// If needed, plan -> summarize -> append a compaction entry.
pub async fn compact_session(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
) -> Result<Option<SessionEntry>, LoomError> {
    compact_session_with(store, session_id, config, summarizer, false).await
}

/// Like [`compact_session`], but compacts whenever there are turns to
/// summarize regardless of the token threshold.
pub async fn compact_session_forced(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
) -> Result<Option<SessionEntry>, LoomError> {
    compact_session_with(store, session_id, config, summarizer, true).await
}

pub async fn compact_session_with(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
    force: bool,
) -> Result<Option<SessionEntry>, LoomError> {
    let session = store.load(session_id)?;
    let Some(plan) = plan_compaction_with(&session, config, force)? else {
        return Ok(None);
    };
    let projected = session.project()?;
    let tokens_before = estimate_tokens(&projected);
    let summary = summarizer.summarize(&plan.messages_to_summarize).await?;
    if summary.trim().is_empty() {
        return Err(LoomError::session("summarizer returned an empty summary"));
    }
    let kind = EntryKind::Compaction {
        summary,
        replaces_up_to: plan.replaces_up_to,
        tokens_before: Some(tokens_before),
        // M1 evolves compaction planning to use inclusive first-kept boundaries.
        first_kept_entry_id: None,
    };
    let entry = store.append(session_id, kind)?;
    Ok(Some(entry))
}
