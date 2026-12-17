use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use loom_core::{AgentEvent, AgentInput, CancellationToken, Role};
use loom_protocol::SessionEvent;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::runtime::{ActiveTurnState, RuntimeShared, SessionRuntime};
use crate::translate::Translator;

/// Emits the user message start/end pair for a prompt or queued follow-up.
pub async fn emit_user_message(shared: &Arc<RuntimeShared>, turn_id: &str, input: &AgentInput) {
    let message_id = Uuid::new_v4().simple().to_string();
    shared
        .emit(SessionEvent::MessageStart {
            message_id: message_id.clone(),
            role: Role::User,
            turn_id: turn_id.to_string(),
        })
        .await;
    shared
        .emit(SessionEvent::MessageEnd {
            message_id,
            message: input.to_user_message(),
        })
        .await;
}

/// Spawns the turn task into the runtime outside the async helper so awaiting
/// `spawn_turn` from `run_turn_task` does not create a recursive future type.
fn spawn_turn_task(
    runtime: Arc<SessionRuntime>,
    turn_id: String,
    input: AgentInput,
    cancel: CancellationToken,
    index: Arc<AtomicUsize>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_turn_task(runtime, turn_id, input, cancel, index))
}

/// Spawns the turn task and records its handle on the matching active turn.
/// The runtime state lock prevents `session/delete` from missing a task that
/// is starting concurrently.
pub async fn spawn_turn(
    runtime: Arc<SessionRuntime>,
    turn_id: String,
    input: AgentInput,
    cancel: CancellationToken,
    index: Arc<AtomicUsize>,
) {
    let shared = runtime.shared.clone();
    let mut state = shared.state.lock().await;
    if shared.is_deleted() {
        return;
    }
    let Some(active) = state.active.as_mut() else {
        return;
    };
    if active.turn_id != turn_id {
        return;
    }
    let handle = spawn_turn_task(runtime, turn_id, input, cancel, index);
    active.task = Some(handle);
}

async fn run_turn_task(
    runtime: Arc<SessionRuntime>,
    turn_id: String,
    input: AgentInput,
    cancel: CancellationToken,
    index: Arc<AtomicUsize>,
) {
    let shared = runtime.shared.clone();
    if shared.is_deleted() {
        return;
    }
    let mut backend = runtime.backend.lock().await;
    if shared.is_deleted() {
        return;
    }
    let commands = backend.list_commands(&shared.session_id).await;
    let extensions = backend.list_extensions(&shared.session_id).await;
    let models = backend.models();
    {
        let mut state = shared.state.lock().await;
        state.commands = Some(commands);
        state.extensions = Some(extensions);
        state.models = Some(models);
    }
    let steer = backend.steering_handle();
    {
        let mut state = shared.state.lock().await;
        if let Some(active) = state.active.as_mut()
            && active.turn_id == turn_id
        {
            let ActiveTurnState {
                steer: slot,
                pending_steers,
                ..
            } = active;
            *slot = Some(steer);
            if let Some(steer_ref) = slot.as_ref() {
                for pending_input in pending_steers.drain(..) {
                    steer_ref.steer(pending_input);
                }
            }
        }
    }
    let mut translator = Translator::new(turn_id.clone(), index);
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
    let mut saw_agent_end = false;
    let result = {
        let mut on_event = |event: &AgentEvent| {
            let _ = tx.send(event.clone());
        };
        let run_fut = backend.run_turn(input, cancel, &mut on_event);
        tokio::pin!(run_fut);
        loop {
            tokio::select! {
                biased;
                maybe_event = rx.recv() => {
                    match maybe_event {
                        Some(event) => {
                            if matches!(event, AgentEvent::AgentEnd { .. }) {
                                saw_agent_end = true;
                            }
                            emit_translated(&shared, &mut translator, &turn_id, &event).await
                        }
                        None => break (&mut run_fut).await,
                    }
                }
                result = &mut run_fut => {
                    while let Ok(event) = rx.try_recv() {
                        if matches!(event, AgentEvent::AgentEnd { .. }) {
                            saw_agent_end = true;
                        }
                        emit_translated(&shared, &mut translator, &turn_id, &event).await;
                    }
                    break result;
                }
            }
        }
    };
    if shared.is_deleted() {
        drop(backend);
        return;
    }
    // The backend turn is over even if no AgentEnd event was emitted; stop
    // accepting steers for it before any failure/promotion cleanup runs.
    {
        let mut state = shared.state.lock().await;
        if let Some(active) = state.active.as_mut()
            && active.turn_id == turn_id
        {
            active.accepting_steer = false;
        }
    }
    match &result {
        Err(error) => {
            for event in translator.fail(error.clone()) {
                shared.emit(event).await;
            }
        }
        // A backend contract may return the end reason without emitting the
        // terminal AgentEnd event; synthesize it so clients always observe a
        // closing turn_end/agent_end pair.
        Ok(reason) if !saw_agent_end => {
            for event in translator.translate(&AgentEvent::AgentEnd {
                reason: reason.clone(),
            }) {
                shared.emit(event).await;
            }
        }
        Ok(_) => {}
    }
    let usage = backend.usage_summary();
    // Promote a queued follow-up atomically with clearing the active turn so a
    // concurrent prompt cannot start a second turn in the gap.
    let next = {
        let mut state = shared.state.lock().await;
        if shared.is_deleted() {
            state.active = None;
            state.follow_ups.clear();
            None
        } else {
            state.usage = usage;
            let is_current = state
                .active
                .as_ref()
                .is_some_and(|active| active.turn_id == turn_id);
            if is_current {
                if let Some(queued) = state.follow_ups.pop_front() {
                    let active = ActiveTurnState::new(queued.turn_id.clone());
                    let next_cancel = active.cancel.clone();
                    let next_index = active.index.clone();
                    state.active = Some(active);
                    Some((queued.turn_id, queued.input, next_cancel, next_index))
                } else {
                    state.active = None;
                    None
                }
            } else {
                None
            }
        }
    };
    let _ = crate::broker::resolve_all_pending(&shared, "cancelled").await;
    drop(backend);
    if let Some((next_turn_id, next_input, next_cancel, next_index)) = next
        && !shared.is_deleted()
    {
        emit_user_message(&shared, &next_turn_id, &next_input).await;
        spawn_turn(runtime, next_turn_id, next_input, next_cancel, next_index).await;
    }
}

async fn emit_translated(
    shared: &Arc<RuntimeShared>,
    translator: &mut Translator,
    turn_id: &str,
    event: &AgentEvent,
) {
    if matches!(event, AgentEvent::AgentEnd { .. }) {
        // Clear steer acceptance before emitting the terminal events; outbound
        // backpressure may keep the task (and active slot) alive afterwards.
        let mut state = shared.state.lock().await;
        if let Some(active) = state.active.as_mut()
            && active.turn_id == turn_id
        {
            active.accepting_steer = false;
        }
    }
    for protocol_event in translator.translate(event) {
        shared.emit(protocol_event).await;
    }
}
