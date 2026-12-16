use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    InteractionResolution, LoomError, PendingInteraction, PermissionBroker, PermissionDecision,
    PermissionRequest,
};
use loom_protocol::SessionEvent;
use loom_protocol::results::InteractionResolveStatus;
use loom_session::EntryKind;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::error::is_session_not_found;
use crate::runtime::RuntimeShared;

/// Permission broker that turns approval requests into `interaction_pending`
/// notifications and waits for a client `interaction/resolve`. Persisting the
/// pending interaction happens before the notification so a reconnect can
/// recover; any persistence failure denies (fail closed).
pub struct ProtocolPermissionBroker {
    shared: Arc<RuntimeShared>,
}

impl ProtocolPermissionBroker {
    pub fn new(shared: Arc<RuntimeShared>) -> Self {
        Self { shared }
    }
}

#[async_trait]
impl PermissionBroker for ProtocolPermissionBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        let interaction_id = Uuid::new_v4().simple().to_string();
        let interaction = PendingInteraction::tool_approval(
            interaction_id.clone(),
            request.call_id.clone(),
            request.tool_name.clone(),
            request.arguments.clone(),
            None,
        );
        let (tx, rx) = oneshot::channel();
        // Register the waiter and persist the pending entry under the
        // interaction lock so resolution paths cannot miss the waiter or
        // observe a resolution before the pending event.
        let interaction_lock = self.shared.interaction_lock.lock().await;
        {
            let mut state = self.shared.state.lock().await;
            state.waiters.insert(interaction_id.clone(), tx);
        }
        if let Err(error) = self.shared.store.append(
            &self.shared.session_id,
            EntryKind::PendingInteraction {
                interaction: interaction.clone(),
            },
        ) {
            let mut state = self.shared.state.lock().await;
            state.waiters.remove(&interaction_id);
            drop(state);
            drop(interaction_lock);
            return PermissionDecision::deny(format!(
                "failed to persist pending interaction: {error}"
            ));
        }
        self.shared
            .emit(SessionEvent::InteractionPending { interaction })
            .await;
        drop(interaction_lock);
        match rx.await {
            Ok(decision) => decision,
            Err(_) => PermissionDecision::deny("approval waiter dropped"),
        }
    }
}

pub fn decision_from_resolution(resolution: &InteractionResolution) -> PermissionDecision {
    match resolution {
        InteractionResolution::Approved => PermissionDecision::allow(),
        InteractionResolution::Denied { reason } => {
            PermissionDecision::deny(reason.clone().unwrap_or_else(|| "denied".to_string()))
        }
        InteractionResolution::Answered { .. } => {
            PermissionDecision::deny("unexpected answer for tool approval")
        }
    }
}

/// Attempts to resolve `interaction_id` within one runtime. Returns `None`
/// when the runtime has no waiter, pending interaction, or prior resolution
/// with that id.
pub async fn try_resolve_interaction(
    shared: &Arc<RuntimeShared>,
    interaction_id: &str,
    resolution: InteractionResolution,
) -> Result<Option<InteractionResolveStatus>, LoomError> {
    let _guard = shared.interaction_lock.lock().await;
    let waiter = {
        let mut state = shared.state.lock().await;
        state.waiters.remove(interaction_id)
    };
    let session = match shared.store.load(&shared.session_id) {
        Ok(session) => session,
        Err(error) => {
            if let Some(tx) = waiter {
                let _ = tx.send(PermissionDecision::deny("failed to load session"));
            }
            if is_session_not_found(&error) {
                return Ok(None);
            }
            return Err(error);
        }
    };
    let already_resolved = session.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::InteractionResolved { interaction_id: resolved_id, .. }
                if resolved_id == interaction_id
        )
    });
    let is_pending = loom_session::pending_interactions(&session)?
        .iter()
        .any(|interaction| interaction.id == interaction_id);

    if waiter.is_some() || is_pending {
        loom_session::resolve_interaction(
            shared.store.as_ref(),
            &shared.session_id,
            interaction_id,
            resolution.clone(),
        )?;
        shared
            .emit(SessionEvent::InteractionResolved {
                interaction_id: interaction_id.to_string(),
                resolution: resolution.clone(),
            })
            .await;
        if let Some(tx) = waiter {
            let _ = tx.send(decision_from_resolution(&resolution));
        }
        return Ok(Some(InteractionResolveStatus::Resolved));
    }
    if already_resolved {
        return Ok(Some(InteractionResolveStatus::AlreadyResolved));
    }
    Ok(None)
}

/// Denies every pending interaction for a session (cancel, turn failure, or
/// shutdown), notifying waiters and emitting `interaction_resolved`.
pub async fn resolve_all_pending(
    shared: &Arc<RuntimeShared>,
    reason: &str,
) -> Result<(), LoomError> {
    let _guard = shared.interaction_lock.lock().await;
    let session = shared.store.load(&shared.session_id)?;
    let pending = loom_session::pending_interactions(&session)?;
    for interaction in pending {
        let resolution = InteractionResolution::denied(Some(reason.to_string()));
        let waiter = {
            let mut state = shared.state.lock().await;
            state.waiters.remove(&interaction.id)
        };
        let resolved = loom_session::resolve_interaction(
            shared.store.as_ref(),
            &shared.session_id,
            &interaction.id,
            resolution.clone(),
        );
        if let Err(_error) = resolved {
            // Already resolved through another path: still unblock the waiter
            // fail-closed instead of leaving the tool call hanging.
            if let Some(tx) = waiter {
                let _ = tx.send(PermissionDecision::deny(reason));
            }
            continue;
        }
        shared
            .emit(SessionEvent::InteractionResolved {
                interaction_id: interaction.id.clone(),
                resolution: resolution.clone(),
            })
            .await;
        if let Some(tx) = waiter {
            let _ = tx.send(decision_from_resolution(&resolution));
        }
    }
    Ok(())
}
