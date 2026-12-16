mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, prompt_params};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message,
    PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest,
};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Notify;

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) {}
}

enum Behavior {
    ApprovalThenRelease {
        release: Arc<Notify>,
    },
    BlockForever {
        started: Arc<Notify>,
        aborted: Arc<AtomicBool>,
    },
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct GateState {
    behaviors: Mutex<VecDeque<Behavior>>,
    finished_turns: AtomicUsize,
}

struct GateBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    broker: Option<Arc<dyn PermissionBroker>>,
    state: Arc<GateState>,
}

#[async_trait]
impl SessionBackend for GateBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("gate-model".to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.broker = broker;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let behavior = self
            .state
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .expect("behavior configured");
        match behavior {
            Behavior::ApprovalThenRelease { release } => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                }
                let broker = self.broker.clone().expect("broker installed");
                let request = PermissionRequest::new(
                    "call-1".to_string(),
                    "write".to_string(),
                    json!({"path": "x"}),
                    PermissionMode::default(),
                    false,
                );
                let decision = broker.request_approval(&request).await;
                assert!(
                    matches!(decision, PermissionDecision::Deny { .. }),
                    "delete must cancel pending approval: {decision:?}"
                );
                release.notified().await;
                // Simulate the in-flight turn appending after resolution.
                self.store.append(
                    &self.session_id,
                    EntryKind::Message {
                        message: Message::assistant_text("late append"),
                    },
                )?;
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentEnd {
                        reason: AgentEndReason::Completed,
                    });
                }
                self.state.finished_turns.fetch_add(1, Ordering::SeqCst);
                Ok(AgentEndReason::Completed)
            }
            Behavior::BlockForever { started, aborted } => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                }
                let _guard = DropFlag(aborted);
                started.notify_one();
                std::future::pending::<Result<AgentEndReason, LoomError>>().await
            }
        }
    }

    async fn compact(&mut self) -> Result<bool, LoomError> {
        Ok(false)
    }
}

struct GateEnv {
    _tmp: TempDir,
    store: Arc<dyn SessionStore>,
    state: Arc<GateState>,
    factory: BackendFactory,
    blobs: Arc<MemoryBlobStore>,
}

impl GateEnv {
    fn new(behaviors: Vec<Behavior>) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().join("sessions");
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let state = Arc::new(GateState {
            behaviors: Mutex::new(VecDeque::from(behaviors)),
            finished_turns: AtomicUsize::new(0),
        });
        let factory_state = state.clone();
        let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
            let store = Arc::new(FileSessionStore::new(root.clone()));
            let session_id = match &request.session_id {
                Some(id) => {
                    store.load(id)?;
                    id.clone()
                }
                None => store.create()?.id,
            };
            Ok(Box::new(GateBackend {
                session_id,
                store,
                broker: None,
                state: factory_state.clone(),
            }))
        });
        Self {
            _tmp: tmp,
            store,
            state,
            factory,
            blobs: Arc::new(MemoryBlobStore::default()),
        }
    }

    fn spawn(&self) -> (TestClient, tokio::task::JoinHandle<Result<(), LoomError>>) {
        let config = ServerConfig::new(self.blobs.clone());
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let factory = self.factory.clone();
        let handle =
            tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
        (TestClient::new(client_io), handle)
    }
}

#[tokio::test]
async fn delete_emits_interaction_resolved_and_awaits_turn_before_removing_store() {
    let release = Arc::new(Notify::new());
    let env = GateEnv::new(vec![Behavior::ApprovalThenRelease {
        release: release.clone(),
    }]);
    let (mut client, _handle) = env.spawn();
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "needs approval", "follow_up"),
        )
        .await;
    client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;

    let delete_id = client
        .request_id("session/delete", json!({"session_id": session_id}))
        .await;
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        client.events_until(|params| {
            matches!(params.event, SessionEvent::InteractionResolved { .. })
        }),
    )
    .await
    .expect("delete must emit interaction_resolved before suppressing events");
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::InteractionResolved { resolution, .. }
            if resolution == &loom_core::InteractionResolution::denied(Some("cancelled".into()))
    )));

    release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(3), client.wait_response(delete_id))
        .await
        .expect("delete must finish once the cancelled turn completes")
        .expect("delete response");
    assert_eq!(response["deleted"], true);
    assert_eq!(
        env.state.finished_turns.load(Ordering::SeqCst),
        1,
        "delete must await the active turn before deleting storage"
    );
    assert!(
        env.store.load(&session_id).is_err(),
        "session must be removed after the in-flight turn append"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        env.store.load(&session_id).is_err(),
        "late turn append must not recreate the deleted session"
    );
    assert!(env.store.list().expect("list").is_empty());
}

#[tokio::test]
async fn delete_bounds_blocking_turn_and_aborts_its_task() {
    let started = Arc::new(Notify::new());
    let aborted = Arc::new(AtomicBool::new(false));
    let env = GateEnv::new(vec![Behavior::BlockForever {
        started: started.clone(),
        aborted: aborted.clone(),
    }]);
    let (mut client, _handle) = env.spawn();
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "block", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");

    let response = tokio::time::timeout(
        Duration::from_secs(3),
        client.call("session/delete", json!({"session_id": session_id})),
    )
    .await
    .expect("delete must return within its bounded turn shutdown window");
    assert_eq!(response["deleted"], true);
    assert!(
        aborted.load(Ordering::SeqCst),
        "blocked turn task must be aborted before delete returns"
    );
    assert!(
        env.store.load(&session_id).is_err(),
        "session file must stay deleted after abort"
    );
    assert_eq!(env.state.finished_turns.load(Ordering::SeqCst), 0);
}
