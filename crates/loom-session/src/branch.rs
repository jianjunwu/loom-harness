use loom_core::{LoomError, Message};

use crate::compaction::Summarizer;
use crate::entry::{EntryKind, SessionEntry};
use crate::session::{Session, project_entry};
use crate::store::SessionStore;

/// Append a branch summary entry. When `from_leaf` is provided it must name an
/// entry that exists in the session.
pub fn append_branch_summary(
    store: &dyn SessionStore,
    session_id: &str,
    summary: &str,
    from_leaf: Option<&str>,
) -> Result<SessionEntry, LoomError> {
    if let Some(leaf) = from_leaf {
        let session = store.load(session_id)?;
        if session.get(leaf).is_none() {
            return Err(LoomError::session(format!(
                "unknown from_leaf entry: {leaf}"
            )));
        }
    }
    store.append(
        session_id,
        EntryKind::BranchSummary {
            summary: summary.to_string(),
            from_leaf: from_leaf.map(str::to_string),
        },
    )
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
    let tail = &path[ancestor_pos + 1..];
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

    let mut start = ancestor_pos + 1;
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

/// Summarize the messages on the current path strictly after `ancestor_id`.
pub async fn summarize_branch(
    store: &dyn SessionStore,
    session_id: &str,
    ancestor_id: &str,
    summarizer: &dyn Summarizer,
) -> Result<String, LoomError> {
    let session = store.load(session_id)?;
    let messages = branch_since(&session, ancestor_id)?;
    if messages.is_empty() {
        return Err(LoomError::session("no branch messages to summarize"));
    }
    let summary = summarizer.summarize(&messages).await?;
    if summary.trim().is_empty() {
        return Err(LoomError::session("summarizer returned an empty summary"));
    }
    Ok(summary)
}
