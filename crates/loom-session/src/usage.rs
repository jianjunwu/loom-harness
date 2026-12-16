use loom_core::{LoomError, Usage};

use crate::entry::{EntryKind, SessionEntry};
use crate::session::Session;
use crate::store::SessionStore;

/// Latest `Usage` entry on the session's current path that still describes the
/// current context window, if any.
///
/// A `Compaction` entry resets the accounting: usage recorded before the latest
/// compaction reflects a larger, pre-compaction transcript and would otherwise
/// trigger repeated compaction before the model sees the compacted context.
pub fn latest_usage(session: &Session) -> Result<Option<Usage>, LoomError> {
    let path = session.current_path()?;
    let mut latest = None;
    for entry in path {
        match &entry.kind {
            EntryKind::Compaction { .. } => latest = None,
            EntryKind::Usage { usage, .. } => latest = Some(*usage),
            _ => {}
        }
    }
    Ok(latest)
}

/// Append a usage observation at the session's current leaf.
pub fn record_usage(
    store: &dyn SessionStore,
    session_id: &str,
    usage: &Usage,
    model: Option<&str>,
) -> Result<SessionEntry, LoomError> {
    store.append(
        session_id,
        EntryKind::Usage {
            usage: *usage,
            model: model.map(str::to_string),
        },
    )
}
