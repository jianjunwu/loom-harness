use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use loom_core::{
    AgentInput, CancellationToken, InteractionResolution, LoomError, PermissionDecision,
};
use loom_protocol::methods;
use loom_protocol::{
    ActiveTurn, Notification, SessionEvent, SessionEventParams, SessionStatus, Snapshot,
};
use loom_session::SessionStore;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use uuid::Uuid;

use crate::backend::{SessionBackend, SteerSink};
use crate::server::Outbound;

/// Process-global epoch source; every newly registered session runtime gets a
/// unique epoch so clients can detect a restarted server (and reset journals).
static NEXT_LOG_EPOCH: AtomicU64 = AtomicU64::new(1);

fn next_log_epoch() -> u64 {
    NEXT_LOG_EPOCH.fetch_add(1, Ordering::SeqCst)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// State shared between the runtime handle and the permission broker (the
/// broker must not hold the runtime itself, which owns the backend that owns
/// the broker).
pub struct RuntimeShared {
    pub session_id: String,
    pub store: Arc<dyn SessionStore>,
    outbound: mpsc::Sender<Outbound>,
    pub state: AsyncMutex<RuntimeState>,
    /// Serializes all interaction resolution paths (client resolve, cancel,
    /// turn cleanup) so a persisted pending interaction is resolved once and
    /// events stay ordered. Lock order is `interaction_lock` then `state`.
    pub interaction_lock: AsyncMutex<()>,
    max_journal_events: usize,
}

pub struct RuntimeState {
    /// Fixed for the lifetime of this runtime. A process restart (or a new
    /// runtime for a reloaded session) yields a fresh epoch, which makes
    /// clients fall back to a snapshot instead of a stale cursor.
    pub log_epoch: u64,
    pub seq: u64,
    pub journal: VecDeque<SessionEventParams>,
    pub active: Option<ActiveTurnState>,
    pub follow_ups: VecDeque<QueuedTurn>,
    pub waiters: HashMap<String, oneshot::Sender<PermissionDecision>>,
    pub compacting: bool,
}

pub struct ActiveTurnState {
    pub turn_id: String,
    pub cancel: CancellationToken,
    pub index: Arc<AtomicUsize>,
    pub steer: Option<Box<dyn SteerSink>>,
    pub pending_steers: Vec<AgentInput>,
}

impl ActiveTurnState {
    pub fn new(turn_id: String) -> Self {
        Self {
            turn_id,
            cancel: CancellationToken::new(),
            index: Arc::new(AtomicUsize::new(0)),
            steer: None,
            pending_steers: Vec::new(),
        }
    }
}

pub struct QueuedTurn {
    pub turn_id: String,
    pub input: AgentInput,
}

pub struct SessionRuntime {
    pub(crate) shared: Arc<RuntimeShared>,
    pub(crate) backend: AsyncMutex<Box<dyn SessionBackend>>,
    pub(crate) model: Option<String>,
}

impl RuntimeShared {
    pub fn new(
        session_id: String,
        store: Arc<dyn SessionStore>,
        outbound: mpsc::Sender<Outbound>,
        max_journal_events: usize,
    ) -> Self {
        Self {
            session_id,
            store,
            outbound,
            state: AsyncMutex::new(RuntimeState {
                log_epoch: next_log_epoch(),
                seq: 0,
                journal: VecDeque::new(),
                active: None,
                follow_ups: VecDeque::new(),
                waiters: HashMap::new(),
                compacting: false,
            }),
            interaction_lock: AsyncMutex::new(()),
            max_journal_events: max_journal_events.max(1),
        }
    }

    /// Assigns the next `seq`, records the event in the bounded journal, and
    /// enqueues the `session/event` notification while holding the state lock.
    /// Holding the lock across the awaited enqueue keeps seq order, journal
    /// order, and outbound order identical and applies backpressure without
    /// dropping events.
    pub async fn emit(&self, event: SessionEvent) {
        let mut state = self.state.lock().await;
        state.seq += 1;
        let params = SessionEventParams {
            session_id: self.session_id.clone(),
            seq: state.seq,
            event_id: Uuid::new_v4().simple().to_string(),
            timestamp: now_unix_ms(),
            event,
        };
        state.journal.push_back(params.clone());
        while state.journal.len() > self.max_journal_events {
            state.journal.pop_front();
        }
        let value = serde_json::to_value(&params).expect("session event params serialize");
        let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
        let _ = self
            .outbound
            .send(Outbound::Notification(notification))
            .await;
    }
}

impl SessionRuntime {
    /// Builds a snapshot from the locked runtime state; callers hold the state
    /// lock so the snapshot is consistent with journal/seq.
    pub fn snapshot_locked(&self, state: &RuntimeState) -> Result<Snapshot, LoomError> {
        let session = self.shared.store.load(&self.shared.session_id)?;
        let messages = session.project()?;
        let pending_interactions = loom_session::pending_interactions(&session)?;
        Ok(Snapshot {
            session_id: self.shared.session_id.clone(),
            log_epoch: state.log_epoch,
            seq: state.seq,
            status: if state.active.is_some() {
                SessionStatus::Running
            } else {
                SessionStatus::Idle
            },
            active_turn: state.active.as_ref().map(|active| ActiveTurn {
                turn_id: active.turn_id.clone(),
                index: active.index.load(Ordering::SeqCst),
            }),
            messages,
            pending_interactions,
            model: self.model.clone(),
        })
    }
}

/// Resolves every persisted pending interaction as denied when a session is
/// loaded/resumed after an interruption. No historical events are emitted for
/// these resolutions; the client only observes them through the snapshot.
pub fn resolve_stale_pending(
    store: &dyn SessionStore,
    session_id: &str,
) -> Result<usize, LoomError> {
    let session = store.load(session_id)?;
    let pending = loom_session::pending_interactions(&session)?;
    let mut resolved = 0;
    for interaction in pending {
        loom_session::resolve_interaction(
            store,
            session_id,
            &interaction.id,
            InteractionResolution::denied(Some("session resumed after interruption".into())),
        )?;
        resolved += 1;
    }
    Ok(resolved)
}
