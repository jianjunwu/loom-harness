use loom_core::{ErrorKind, LoomError, Message};

use crate::compaction::{Summarizer, estimate_message_tokens};
use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::session::{Session, is_synthetic_summary_message, project_entry};
use crate::store::SessionStore;

/// Result of forking a session at an earlier entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ForkOutcome {
    /// The appended branch summary entry, if the abandoned tail had messages.
    pub summary_entry: Option<SessionEntry>,
    /// The session's new leaf: the summary entry when appended, else the fork point.
    pub leaf: EntryId,
}

/// Result of moving the session leaf to another entry.
#[derive(Debug, Clone, PartialEq)]
pub struct LeafSwitchOutcome {
    /// The appended branch summary entry, if summary generation was requested
    /// and the abandoned branch had messages.
    pub summary_entry: Option<SessionEntry>,
    /// The session's new leaf: the summary entry when appended, else the target.
    pub leaf: EntryId,
}

/// Append a branch summary entry. When `from_leaf` is provided it must name an
/// entry that exists in the session. The leaf observed during validation must
/// still be current when the summary is appended, so a concurrent branch
/// switch cannot attach the summary to a different branch.
pub fn append_branch_summary(
    store: &dyn SessionStore,
    session_id: &str,
    summary: &str,
    from_leaf: Option<&str>,
) -> Result<SessionEntry, LoomError> {
    let session = store.load(session_id)?;
    if let Some(leaf) = from_leaf
        && session.get(leaf).is_none()
    {
        return Err(LoomError::session(format!(
            "unknown from_leaf entry: {leaf}"
        )));
    }
    let expected_leaf = session.leaf.clone();
    let entry = store.append_transaction(session_id, &mut |latest| {
        if latest.leaf != expected_leaf {
            return Err(LoomError::session("session branch changed concurrently"));
        }
        if let Some(leaf) = from_leaf
            && latest.get(leaf).is_none()
        {
            return Err(LoomError::session(format!(
                "unknown from_leaf entry: {leaf}"
            )));
        }
        Ok(Some(EntryKind::BranchSummary {
            summary: summary.to_string(),
            from_leaf: from_leaf.map(str::to_string),
        }))
    })?;
    entry.ok_or_else(|| LoomError::session("branch summary transaction produced no entry"))
}

/// Messages projected on the current path strictly after `ancestor_id`.
///
/// Projection follows the same rules as `effective_messages`: System messages
/// and non-message entries are skipped, branch summaries become user messages,
/// and a compaction entry after the ancestor supplies the summary prefix and
/// its boundary filter. Errors when `ancestor_id` is unknown or not on path.
pub fn branch_since(session: &Session, ancestor_id: &str) -> Result<Vec<Message>, LoomError> {
    let path = session.current_path()?;
    let Some(ancestor_pos) = path.iter().position(|entry| entry.id == ancestor_id) else {
        return Err(LoomError::session(format!(
            "branch ancestor {ancestor_id} not on path"
        )));
    };
    branch_messages_after(&path, ancestor_pos + 1)
}

/// Project messages on `path` from `tail_start` onward, applying the last
/// compaction entry inside the tail the same way as `effective_messages`.
fn branch_messages_after(
    path: &[&SessionEntry],
    tail_start: usize,
) -> Result<Vec<Message>, LoomError> {
    let tail = &path[tail_start.min(path.len())..];
    if tail.is_empty() {
        return Ok(Vec::new());
    }

    let mut compaction: Option<(String, bool, String)> = None;
    for entry in tail {
        if let EntryKind::Compaction {
            summary,
            replaces_up_to,
            first_kept_entry_id,
            ..
        } = &entry.kind
        {
            match first_kept_entry_id {
                Some(first_kept) => {
                    compaction = Some((first_kept.clone(), true, summary.clone()));
                }
                None => {
                    compaction = Some((replaces_up_to.clone(), false, summary.clone()));
                }
            }
        }
    }

    let mut start = tail_start.min(path.len());
    let mut out = Vec::new();
    if let Some((boundary_id, inclusive, summary)) = compaction {
        let boundary_pos = path
            .iter()
            .position(|entry| entry.id == boundary_id)
            .ok_or_else(|| {
                LoomError::session(format!("compaction boundary {boundary_id} not on path"))
            })?;
        let keep_from = if inclusive {
            boundary_pos
        } else {
            boundary_pos + 1
        };
        start = start.max(keep_from);
        out.push(Message::user(format!("[compaction summary]\n{summary}")));
    }

    for entry in &path[start..] {
        if let Some(message) = project_entry(entry) {
            out.push(message);
        }
    }
    Ok(out)
}

/// Selects the newest branch messages that fit within `token_budget`, kept in
/// chronological order. A summary message is retained past the cutoff while
/// the accumulated total is below 90% of the budget because earlier summaries
/// carry context that is expensive to lose. `None` or zero means no limit.
pub fn branch_messages_within_budget(
    messages: &[Message],
    token_budget: Option<usize>,
) -> Vec<Message> {
    let Some(budget) = token_budget.filter(|budget| *budget > 0) else {
        return messages.to_vec();
    };
    let mut selected = Vec::new();
    let mut total = 0usize;
    for message in messages.iter().rev() {
        let tokens = estimate_message_tokens(message);
        if total.saturating_add(tokens) > budget {
            if is_synthetic_summary_message(message)
                && total.saturating_mul(10) < budget.saturating_mul(9)
            {
                selected.push(message.clone());
            }
            break;
        }
        total = total.saturating_add(tokens);
        selected.push(message.clone());
    }
    selected.reverse();
    selected
}

/// Summarize the messages on the current path strictly after `ancestor_id`.
pub async fn summarize_branch(
    store: &dyn SessionStore,
    session_id: &str,
    ancestor_id: &str,
    summarizer: &dyn Summarizer,
) -> Result<String, LoomError> {
    summarize_branch_with_budget(store, session_id, ancestor_id, None, summarizer).await
}

/// Placeholder summary used when an abandoned branch has messages but the
/// token budget excludes all of them. Returning this instead of dropping the
/// summary preserves the fact that a branch was abandoned before switching.
const NO_BRANCH_CONTENT_SUMMARY: &str = "No content to summarize";

/// Like [`summarize_branch`] but limits the summarized transcript to the newest
/// messages fitting within `token_budget`. A non-empty branch whose messages
/// all exceed the budget yields [`NO_BRANCH_CONTENT_SUMMARY`] without calling
/// the summarizer.
pub async fn summarize_branch_with_budget(
    store: &dyn SessionStore,
    session_id: &str,
    ancestor_id: &str,
    token_budget: Option<usize>,
    summarizer: &dyn Summarizer,
) -> Result<String, LoomError> {
    let session = store.load(session_id)?;
    let raw_messages = branch_since(&session, ancestor_id)?;
    if raw_messages.is_empty() {
        return Err(LoomError::session("no branch messages to summarize"));
    }
    let messages = branch_messages_within_budget(&raw_messages, token_budget);
    if messages.is_empty() {
        return Ok(NO_BRANCH_CONTENT_SUMMARY.to_string());
    }
    summarize_non_empty(summarizer, &messages).await
}

async fn summarize_non_empty(
    summarizer: &dyn Summarizer,
    messages: &[Message],
) -> Result<String, LoomError> {
    let summary = summarizer.summarize(messages).await?;
    if summary.trim().is_empty() {
        return Err(LoomError::session("summarizer returned an empty summary"));
    }
    Ok(summary)
}

/// Fork the session at `from_entry_id`, summarizing the abandoned tail first.
///
/// Messages strictly after `from_entry_id` on the current path are summarized
/// before the leaf moves, so an unknown entry or empty summary leaves the
/// session unchanged. When the fork point is already the leaf or the tail has
/// no messages, this behaves like a plain `SessionStore::fork` with no summary.
/// Otherwise the summary is appended at the fork point with `from_leaf` set to
/// the previous leaf and becomes the new leaf.
pub async fn fork_with_summary(
    store: &dyn SessionStore,
    session_id: &str,
    from_entry_id: &str,
    summarizer: &dyn Summarizer,
) -> Result<ForkOutcome, LoomError> {
    fork_with_summary_with_budget(store, session_id, from_entry_id, None, summarizer).await
}

/// Like [`fork_with_summary`] but limits the summarized abandoned branch to
/// the newest messages fitting within `token_budget`. When the abandoned tail
/// has messages but the budget excludes all of them, a branch summary with
/// [`NO_BRANCH_CONTENT_SUMMARY`] is attached instead of dropping the context.
pub async fn fork_with_summary_with_budget(
    store: &dyn SessionStore,
    session_id: &str,
    from_entry_id: &str,
    token_budget: Option<usize>,
    summarizer: &dyn Summarizer,
) -> Result<ForkOutcome, LoomError> {
    let session = store.load(session_id)?;
    let fork_entry_id = from_entry_id.to_string();
    if session.get(&fork_entry_id).is_none() {
        return Err(LoomError::session(format!(
            "unknown fork entry: {from_entry_id}"
        )));
    }
    let old_leaf = session.leaf.clone();
    if old_leaf.as_deref() == Some(from_entry_id) || old_leaf.is_none() {
        store.fork_checked(session_id, old_leaf.as_ref(), &fork_entry_id, None)?;
        return Ok(ForkOutcome {
            summary_entry: None,
            leaf: fork_entry_id,
        });
    }
    let raw_messages = branch_since(&session, from_entry_id)?;
    let had_messages = !raw_messages.is_empty();
    let messages = branch_messages_within_budget(&raw_messages, token_budget);
    let summary = if messages.is_empty() {
        had_messages.then(|| NO_BRANCH_CONTENT_SUMMARY.to_string())
    } else {
        Some(summarize_non_empty(summarizer, &messages).await?)
    };

    let Some(summary) = summary else {
        store.fork_checked(session_id, old_leaf.as_ref(), &fork_entry_id, None)?;
        return Ok(ForkOutcome {
            summary_entry: None,
            leaf: fork_entry_id,
        });
    };
    let summary_entry = store
        .fork_checked(
            session_id,
            old_leaf.as_ref(),
            &fork_entry_id,
            Some(EntryKind::BranchSummary {
                summary,
                from_leaf: old_leaf.clone(),
            }),
        )?
        .ok_or_else(|| LoomError::session("session fork produced no summary entry"))?;
    Ok(ForkOutcome {
        leaf: summary_entry.id.clone(),
        summary_entry: Some(summary_entry),
    })
}

/// Move the active leaf to `target_entry_id` without generating a summary.
///
/// The log is append-only: the leaf pointer changes by appending a leaf record
/// and no earlier entries are edited or removed. Unknown targets are rejected
/// with [`ErrorKind::InvalidRequest`].
pub fn switch_leaf(
    store: &dyn SessionStore,
    session_id: &str,
    target_entry_id: &str,
) -> Result<LeafSwitchOutcome, LoomError> {
    let session = store.load(session_id)?;
    ensure_target(session.get(target_entry_id), target_entry_id)?;
    let old_leaf = session.leaf.clone();
    store.fork_checked(
        session_id,
        old_leaf.as_ref(),
        &target_entry_id.to_string(),
        None,
    )?;
    Ok(LeafSwitchOutcome {
        summary_entry: None,
        leaf: target_entry_id.to_string(),
    })
}

/// Move the active leaf to `target_entry_id`, summarizing the abandoned branch.
///
/// Messages on the previous active path after its lowest common ancestor with
/// the target path are summarized before the leaf moves. When the target is on
/// the current path this matches [`fork_with_summary`]; when it lies on another
/// branch the abandoned branch is summarized and attached as a child of the
/// target. A target that is already the leaf, is a descendant of it, or has no
/// abandoned messages is switched without a summary and without calling the
/// summarizer.
pub async fn switch_leaf_with_summary(
    store: &dyn SessionStore,
    session_id: &str,
    target_entry_id: &str,
    summarizer: &dyn Summarizer,
) -> Result<LeafSwitchOutcome, LoomError> {
    switch_leaf_with_summary_with_budget(store, session_id, target_entry_id, None, summarizer).await
}

/// Like [`switch_leaf_with_summary`] but limits the summarized branch to the
/// newest messages fitting within `token_budget`. A non-empty abandoned branch
/// whose messages all exceed the budget yields a placeholder summary.
pub async fn switch_leaf_with_summary_with_budget(
    store: &dyn SessionStore,
    session_id: &str,
    target_entry_id: &str,
    token_budget: Option<usize>,
    summarizer: &dyn Summarizer,
) -> Result<LeafSwitchOutcome, LoomError> {
    let session = store.load(session_id)?;
    ensure_target(session.get(target_entry_id), target_entry_id)?;
    let old_leaf = session.leaf.clone();
    let old_path = session.current_path()?;
    let target_path = session.path(target_entry_id)?;
    let shared = old_path
        .iter()
        .zip(target_path.iter())
        .take_while(|(left, right)| left.id == right.id)
        .count();
    let raw_messages = branch_messages_after(&old_path, shared)?;
    let had_messages = !raw_messages.is_empty();
    let messages = branch_messages_within_budget(&raw_messages, token_budget);
    let summary = if messages.is_empty() {
        had_messages.then(|| NO_BRANCH_CONTENT_SUMMARY.to_string())
    } else {
        Some(summarize_non_empty(summarizer, &messages).await?)
    };

    let Some(summary) = summary else {
        store.fork_checked(
            session_id,
            old_leaf.as_ref(),
            &target_entry_id.to_string(),
            None,
        )?;
        return Ok(LeafSwitchOutcome {
            summary_entry: None,
            leaf: target_entry_id.to_string(),
        });
    };
    let summary_entry = store
        .fork_checked(
            session_id,
            old_leaf.as_ref(),
            &target_entry_id.to_string(),
            Some(EntryKind::BranchSummary {
                summary,
                from_leaf: old_leaf.clone(),
            }),
        )?
        .ok_or_else(|| LoomError::session("session leaf switch produced no summary entry"))?;
    Ok(LeafSwitchOutcome {
        leaf: summary_entry.id.clone(),
        summary_entry: Some(summary_entry),
    })
}

fn ensure_target(entry: Option<&SessionEntry>, target_entry_id: &str) -> Result<(), LoomError> {
    if entry.is_some() {
        Ok(())
    } else {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown session entry: {target_entry_id}"),
        ))
    }
}
