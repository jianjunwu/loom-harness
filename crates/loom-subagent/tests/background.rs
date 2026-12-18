use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildNotification, ChildNotificationKind, ChildNotificationSink,
    ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode,
    ChildSessionSpec, ChildState, ChildStatus, SubAgentEvent, SubAgentEventSink,
    SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRuntime, TaskSpawner,
};

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

fn runtime_with(limits: SubagentLimits) -> SubagentRuntime {
    SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner))
}

struct IdLauncher {
    spawns: AtomicUsize,
    specs: Mutex<Vec<ChildSessionSpec>>,
}

impl IdLauncher {
    fn new() -> Self {
        Self {
            spawns: AtomicUsize::new(0),
            specs: Mutex::new(Vec::new()),
        }
    }

    fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChildSessionLauncher for IdLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let index = self.spawns.fetch_add(1, Ordering::SeqCst) + 1;
        let mode = spec.mode;
        self.specs.lock().unwrap().push(spec);
        Ok(ChildSessionHandle {
            child_session_id: format!("child-{index}"),
            mode,
        })
    }
}

#[derive(Clone, Debug)]
struct CallRecord {
    resumed: bool,
    child_session_id: String,
    prompt: String,
    definition: SubagentDefinition,
    depth: usize,
    max_turns: usize,
    timeout_ms: Option<u64>,
}

impl CallRecord {
    fn from_spec(spec: &ChildRunSpec, resumed: bool) -> Self {
        Self {
            resumed,
            child_session_id: spec.child_session_id.clone(),
            prompt: spec.prompt.clone(),
            definition: spec.definition.clone(),
            depth: spec.depth,
            max_turns: spec.max_turns,
            timeout_ms: spec.timeout_ms,
        }
    }
}

struct ControlledRunner {
    child_results: Mutex<VecDeque<Result<ChildRunResult, LoomError>>>,
    resume_results: Mutex<VecDeque<Result<ChildRunResult, LoomError>>>,
    child_calls: Mutex<Vec<CallRecord>>,
    resume_calls: Mutex<Vec<CallRecord>>,
    steers: Mutex<Vec<(String, String)>>,
    steer_ok: bool,
    gates: Mutex<VecDeque<oneshot::Receiver<()>>>,
    tokens: Mutex<Vec<CancellationToken>>,
    entered_tx: Option<UnboundedSender<CallRecord>>,
    wait_for_cancel: bool,
}

impl ControlledRunner {
    fn new() -> Self {
        Self {
            child_results: Mutex::new(VecDeque::new()),
            resume_results: Mutex::new(VecDeque::new()),
            child_calls: Mutex::new(Vec::new()),
            resume_calls: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            steer_ok: true,
            gates: Mutex::new(VecDeque::new()),
            tokens: Mutex::new(Vec::new()),
            entered_tx: None,
            wait_for_cancel: false,
        }
    }

    fn child_result(mut self, result: Result<ChildRunResult, LoomError>) -> Self {
        self.child_results.get_mut().unwrap().push_back(result);
        self
    }

    fn resume_result(mut self, result: Result<ChildRunResult, LoomError>) -> Self {
        self.resume_results.get_mut().unwrap().push_back(result);
        self
    }

    fn gate(mut self, gate: oneshot::Receiver<()>) -> Self {
        self.gates.get_mut().unwrap().push_back(gate);
        self
    }

    fn steer_returns(mut self, ok: bool) -> Self {
        self.steer_ok = ok;
        self
    }

    fn waiting_cancel(mut self) -> Self {
        self.wait_for_cancel = true;
        self
    }

    fn with_entered(mut self, tx: UnboundedSender<CallRecord>) -> Self {
        self.entered_tx = Some(tx);
        self
    }

    fn token(&self, index: usize) -> CancellationToken {
        self.tokens.lock().unwrap()[index].clone()
    }
}

#[async_trait]
impl ChildAgentRunner for ControlledRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let record = CallRecord::from_spec(&spec, false);
        self.tokens.lock().unwrap().push(cancel.clone());
        self.child_calls.lock().unwrap().push(record.clone());
        if let Some(tx) = &self.entered_tx {
            let _ = tx.send(record);
        }
        if self.wait_for_cancel {
            cancel.cancelled().await;
            return Err(LoomError::cancel());
        }
        let gate = self.gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        self.child_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(LoomError::new(
                    ErrorKind::Internal,
                    "runner script exhausted",
                ))
            })
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let record = CallRecord::from_spec(&spec, true);
        self.tokens.lock().unwrap().push(cancel);
        self.resume_calls.lock().unwrap().push(record.clone());
        if let Some(tx) = &self.entered_tx {
            let _ = tx.send(record);
        }
        let gate = self.gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        self.resume_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(LoomError::new(
                    ErrorKind::Internal,
                    "runner script exhausted",
                ))
            })
    }

    fn steer_child(&self, child_session_id: &str, input: &str) -> Result<bool, LoomError> {
        self.steers
            .lock()
            .unwrap()
            .push((child_session_id.to_string(), input.to_string()));
        Ok(self.steer_ok)
    }
}

fn completed(text: &str, diff: Option<&str>) -> ChildRunResult {
    ChildRunResult {
        final_text: text.to_string(),
        diff_summary: diff.map(str::to_string),
    }
}

fn notification_channel() -> (UnboundedReceiver<ChildNotification>, ChildNotificationSink) {
    let (tx, rx) = unbounded_channel();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let _ = tx.send(notification);
    });
    (rx, sink)
}

fn event_channel() -> (UnboundedReceiver<SubAgentEvent>, SubAgentEventSink) {
    let (tx, rx) = unbounded_channel();
    let sink: SubAgentEventSink = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    (rx, sink)
}

fn event_recorder() -> (Arc<Mutex<Vec<SubAgentEvent>>>, SubAgentEventSink) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let sink: SubAgentEventSink = Arc::new(move |event| recorded.lock().unwrap().push(event));
    (events, sink)
}

async fn recv_notification(rx: &mut UnboundedReceiver<ChildNotification>) -> ChildNotification {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for notification")
        .expect("notification channel closed")
}

async fn recv_event(rx: &mut UnboundedReceiver<SubAgentEvent>) -> SubAgentEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event channel closed")
}

fn fresh_spec() -> ChildSessionSpec {
    ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker")
}

#[test]
fn notification_contract_serde_uses_snake_case() {
    let notification = ChildNotification {
        child_session_id: "child-1".to_string(),
        kind: ChildNotificationKind::Completed,
        text: "done".to_string(),
        definition: Some("worker".to_string()),
        diff_summary: Some("1 file changed".to_string()),
    };
    let value = serde_json::to_value(&notification).unwrap();
    assert_eq!(value["child_session_id"], "child-1");
    assert_eq!(value["kind"], "completed");
    assert_eq!(value["definition"], "worker");
    assert_eq!(value["diff_summary"], "1 file changed");
    let decoded: ChildNotification = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, notification);

    for (state, expected) in [
        (ChildState::Running, "running"),
        (ChildState::Completed, "completed"),
        (ChildState::Failed, "failed"),
        (ChildState::Stopped, "stopped"),
    ] {
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!(expected)
        );
    }
    assert_eq!(
        serde_json::to_value(ChildNotificationKind::Message).unwrap(),
        serde_json::json!("message")
    );
    let status = ChildStatus {
        child_session_id: "child-1".to_string(),
        state: ChildState::Running,
    };
    assert_eq!(
        serde_json::to_value(&status).unwrap(),
        serde_json::json!({"child_session_id": "child-1", "state": "running"})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_delegate_returns_handle_and_completes_with_events_and_notification() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("background done", Some("1 file changed"))))
            .gate(release_rx)
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();
    let definition = SubagentDefinition::named("worker").with_timeout_ms(5_000);

    let handle = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "do work",
            &definition,
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");
    assert_eq!(handle.state, ChildState::Running);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![SubAgentEvent::started("child-1", ChildSessionMode::Fresh)]
    );

    // The child is still blocked on its gate when the handle was returned.
    let call = entered_rx.recv().await.unwrap();
    assert_eq!(call.child_session_id, "child-1");
    assert_eq!(call.prompt, "do work");
    assert_eq!(call.definition, definition);
    assert_eq!(call.depth, 1);
    assert_eq!(call.max_turns, 5);
    assert_eq!(call.timeout_ms, Some(5_000));
    assert_eq!(launcher.spawns(), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );

    release_tx.send(()).unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(
        notification,
        ChildNotification {
            child_session_id: "child-1".to_string(),
            kind: ChildNotificationKind::Completed,
            text: "background done".to_string(),
            definition: Some("worker".to_string()),
            diff_summary: Some("1 file changed".to_string()),
        }
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("background done".to_string())),
        ]
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Completed
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_and_foreground_runs_share_the_concurrency_limit() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let background_runner = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("bg done", None)))
            .gate(release_rx)
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();

    let handle = runtime
        .delegate_background(
            launcher.clone(),
            background_runner.clone(),
            fresh_spec(),
            "background",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink,
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");
    let _ = entered_rx.recv().await.unwrap();

    let foreground_runner =
        Arc::new(ControlledRunner::new().child_result(Ok(completed("fg done", None))));
    let foreground_probe = foreground_runner.clone();
    let foreground = runtime.delegate(
        launcher.as_ref(),
        foreground_runner.as_ref(),
        fresh_spec(),
        "foreground",
        CancellationToken::new(),
        None,
        None,
    );
    let driver = async {
        tokio::task::yield_now().await;
        assert!(
            foreground_probe.child_calls.lock().unwrap().is_empty(),
            "foreground delegation must wait while the background child holds the permit"
        );
        release_tx.send(()).unwrap();
    };
    let (foreground_outcome, ()) = futures::join!(foreground, driver);
    let foreground_outcome = foreground_outcome.unwrap();
    assert_eq!(foreground_outcome.result.final_text, "fg done");
    assert_eq!(foreground_runner.child_calls.lock().unwrap().len(), 1);

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.child_session_id, "child-1");
    assert_eq!(notification.text, "bg done");
    assert_eq!(background_runner.child_calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn failed_runner_emits_failed_notification_and_state() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner =
        Arc::new(ControlledRunner::new().child_result(Err(LoomError::tool("child crashed"))));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            &SubagentDefinition::named("worker"),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(
        notification,
        ChildNotification {
            child_session_id: "child-1".to_string(),
            kind: ChildNotificationKind::Failed,
            text: "child crashed".to_string(),
            definition: Some("worker".to_string()),
            diff_summary: None,
        }
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Failed
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::failed("child-1", "child crashed"),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn timeout_cancels_child_token_and_emits_failed_notification() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .waiting_cancel()
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();
    let definition = SubagentDefinition::named("slow").with_timeout_ms(50);

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "slow work",
            &definition,
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Failed);
    assert!(
        notification.text.contains("timed out"),
        "{}",
        notification.text
    );
    assert!(notification.text.contains("50ms"), "{}", notification.text);
    assert!(token.is_cancelled(), "timeout must cancel the child token");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Failed
    );
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { error, .. } => {
            assert!(error.contains("timed out"), "{error}");
        }
        other => panic!("expected failed event, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stop_child_cancels_silently_errors_on_unknown_and_finished() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .waiting_cancel()
            .resume_result(Ok(completed("resumed", None)))
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            &SubagentDefinition::named("worker"),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );

    runtime.stop_child("child-1").unwrap();
    assert!(token.is_cancelled(), "stop must cancel the child token");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { .. } => {}
        other => panic!("expected terminal failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(
        notifications.try_recv().is_err(),
        "stopped child must not emit a parent notification"
    );

    // A stopped child is finished and can be resumed with input.
    runtime
        .send_input("child-1", "continue after stop")
        .unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.text, "resumed");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Completed
    );

    let error = runtime.stop_child("child-1").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("not running"), "{}", error.message);

    let error = runtime.stop_child("missing-child").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("missing-child"), "{}", error.message);
}

#[tokio::test(flavor = "current_thread")]
async fn send_input_steers_running_child_and_queues_resume_when_not_steerable() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("steered", None)))
            .gate(release_rx)
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink.clone(),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    runtime.send_input("child-1", "more detail").unwrap();
    assert_eq!(
        *runner.steers.lock().unwrap(),
        vec![("child-1".to_string(), "more detail".to_string())]
    );
    release_tx.send(()).unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);

    // Runner that refuses steering queues a resume after the active run ends.
    let (release_tx2, release_rx2) = oneshot::channel::<()>();
    let (entered_tx2, mut entered_rx2) = unbounded_channel();
    let refusing = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("done", None)))
            .resume_result(Ok(completed("resumed-after-refusal", None)))
            .gate(release_rx2)
            .steer_returns(false)
            .with_entered(entered_tx2),
    );
    runtime
        .delegate_background(
            launcher.clone(),
            refusing.clone(),
            fresh_spec(),
            "run",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink,
        )
        .await
        .unwrap();
    let _ = entered_rx2.recv().await.unwrap();
    runtime.send_input("child-2", "nope").unwrap();
    assert_eq!(
        *refusing.steers.lock().unwrap(),
        vec![("child-2".to_string(), "nope".to_string())]
    );
    assert_eq!(
        runtime.child_status("child-2").unwrap().state,
        ChildState::Running
    );
    assert!(refusing.resume_calls.lock().unwrap().is_empty());
    release_tx2.send(()).unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.child_session_id, "child-2");
    let resumed = recv_notification(&mut notifications).await;
    assert_eq!(resumed.text, "resumed-after-refusal");
    assert_eq!(refusing.resume_calls.lock().unwrap()[0].prompt, "nope");

    let error = runtime.send_input("missing-child", "input").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("missing-child"), "{}", error.message);
}

#[tokio::test(flavor = "current_thread")]
async fn send_input_resumes_finished_child_without_relaunching() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        ControlledRunner::new()
            .resume_result(Ok(completed("resumed", None)))
            .child_result(Ok(completed("first", None))),
    );
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();
    let definition = SubagentDefinition::named("worker")
        .with_max_turns(3)
        .with_timeout_ms(5_000);

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "first task",
            &definition,
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.kind, ChildNotificationKind::Completed);
    assert_eq!(first.text, "first");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Completed
    );
    assert_eq!(launcher.spawns(), 1);

    runtime.send_input("child-1", "second task").unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    let second = recv_notification(&mut notifications).await;
    assert_eq!(
        second,
        ChildNotification {
            child_session_id: "child-1".to_string(),
            kind: ChildNotificationKind::Completed,
            text: "resumed".to_string(),
            definition: Some("worker".to_string()),
            diff_summary: None,
        }
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Completed
    );
    assert_eq!(launcher.spawns(), 1);

    let resume_calls = runner.resume_calls.lock().unwrap().clone();
    assert_eq!(resume_calls.len(), 1);
    let call = &resume_calls[0];
    assert!(call.resumed);
    assert_eq!(call.child_session_id, "child-1");
    assert_eq!(call.prompt, "second task");
    assert_eq!(call.definition, definition);
    assert_eq!(call.depth, 1);
    assert_eq!(call.max_turns, 3);
    assert_eq!(call.timeout_ms, Some(5_000));
    assert_eq!(runner.child_calls.lock().unwrap().len(), 1);

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("resumed".to_string())),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_cancels_running_children_and_rejects_new_work() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .waiting_cancel()
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink),
            sink.clone(),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);
    let _ = recv_event(&mut events_rx).await;

    runtime.shutdown();
    assert!(token.is_cancelled());
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { .. } => {}
        other => panic!("expected terminal failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "new work",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(launcher.spawns(), 1);

    let error = runtime.send_input("child-1", "more").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_all_background_cancels_without_shutting_down() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .waiting_cancel()
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);
    let _ = recv_event(&mut events_rx).await;

    runtime.cancel_all_background();
    assert!(token.is_cancelled());
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { .. } => {}
        other => panic!("expected terminal failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn background_delegate_without_spawner_errors_clearly() {
    let runtime = SubagentRuntime::new(SubagentLimits::default());
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(ControlledRunner::new().child_result(Ok(completed("unused", None))));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("spawner"), "{}", error.message);
    assert_eq!(launcher.spawns(), 0);
    assert!(runner.child_calls.lock().unwrap().is_empty());
    assert!(events.lock().unwrap().is_empty());
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn background_delegate_validates_before_spawning() {
    let runtime = runtime_with(SubagentLimits::new(1, 5).with_max_depth(1));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(ControlledRunner::new().child_result(Ok(completed("unused", None))));
    let (_notifications, sink) = notification_channel();

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "   ",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    let mut bad = SubagentDefinition::named("bad");
    bad.permission_mode = Some(loom_core::PermissionMode::new("custom"));
    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            &bad,
            1,
            None,
            None,
            sink.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("permission_mode"),
        "{}",
        error.message
    );

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            &SubagentDefinition::default(),
            2,
            None,
            None,
            sink,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("depth 2"), "{}", error.message);
    assert_eq!(launcher.spawns(), 0);
    assert!(runner.child_calls.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn send_input_rejects_resume_while_a_stopped_child_is_still_unwinding() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let runner = Arc::new(
        ControlledRunner::new()
            .gate(release_rx)
            .child_result(Ok(completed("initial", None)))
            .resume_result(Ok(completed("resumed", None))),
    );
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            &SubagentDefinition::named("worker"),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );

    runtime.stop_child("child-1").unwrap();
    let error = runtime.send_input("child-1", "too early").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("still stopping"),
        "{}",
        error.message
    );

    let _ = release_tx.send(());
    let _ = recv_event(&mut events_rx).await;
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());

    runtime.send_input("child-1", "after unwind").unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.text, "resumed");
}

#[tokio::test]
async fn registered_resumable_child_resumes_on_send_input() {
    let rt = runtime_with(SubagentLimits::default());
    let runner = Arc::new(ControlledRunner::new().resume_result(Ok(completed("ok", None))));
    let (mut rx, sink) = notification_channel();
    let spec = fresh_spec();
    let launch = Arc::new(IdLauncher::new());
    rt.register_resumable_child("c1", spec, launch, runner.clone(), None, None, sink)
        .unwrap();
    rt.send_input("c1", "next").unwrap();
    let note = recv_notification(&mut rx).await;
    assert_eq!(
        (note.kind, note.text.as_str()),
        (ChildNotificationKind::Completed, "ok")
    );
    assert_eq!(note.child_session_id, "c1");
    let calls = runner.resume_calls.lock().unwrap();
    assert_eq!((calls.len(), calls[0].prompt.as_str()), (1, "next"));
}
