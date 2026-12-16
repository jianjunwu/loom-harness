use loom_core::{InteractionResolution, LoomError, PendingInteraction};

use crate::entry::{EntryKind, SessionEntry};
use crate::session::Session;
use crate::store::SessionStore;

/// Pending interactions on the session's current path, in path order.
///
/// An interaction stays pending until a later `InteractionResolved` entry on
/// the same path resolves it.
pub fn pending_interactions(session: &Session) -> Result<Vec<PendingInteraction>, LoomError> {
    let path = session.current_path()?;
    let mut pending: Vec<PendingInteraction> = Vec::new();
    for entry in path {
        match &entry.kind {
            EntryKind::PendingInteraction { interaction } => {
                pending.push(interaction.clone());
            }
            EntryKind::InteractionResolved { interaction_id, .. } => {
                pending.retain(|interaction| interaction.id != *interaction_id);
            }
            _ => {}
        }
    }
    Ok(pending)
}

/// Resolve an interaction that is currently pending on the session's current
/// path and append the resolution entry.
pub fn resolve_interaction(
    store: &dyn SessionStore,
    session_id: &str,
    interaction_id: &str,
    resolution: InteractionResolution,
) -> Result<SessionEntry, LoomError> {
    let entry = store.append_transaction(session_id, &mut |session| {
        let is_pending = pending_interactions(session)?
            .iter()
            .any(|interaction| interaction.id == interaction_id);
        if !is_pending {
            return Err(LoomError::session(format!(
                "interaction is not pending: {interaction_id}"
            )));
        }
        Ok(Some(EntryKind::InteractionResolved {
            interaction_id: interaction_id.to_string(),
            resolution: resolution.clone(),
        }))
    })?;
    entry.ok_or_else(|| {
        LoomError::session(format!(
            "interaction is not pending: {interaction_id}"
        ))
    })
}
