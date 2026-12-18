use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildNotification, ChildNotificationSink, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, ChildState,
    SendInputOutcome, SubAgentEvent, SubAgentEventSink, SubagentDefinition, SubagentLimits,
    SubagentProgress, SubagentRuntime, TaskSpawner,
};

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct DoneSignal {
    count: Mutex<usize>,
    cv: Condvar,
}

impl DoneSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(0),
            cv: Condvar::new(),
        })
    }

    fn increment(&self) {
        let mut count = self.count.lock().unwrap();
        *count += 1;
        self.cv.notify_all();
    }

    fn wait_for(&self, target: usize) {
        let mut count = self.count.lock().unwrap();
        while *count < target {
            count = self.cv.wait(count).unwrap();
        }
    }
}

struct SignalingSpawner {
    done: Arc<DoneSignal>,
}

impl TaskSpawner for SignalingSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        let done = self.done.clone();
        std::thread::spawn(move || {
            futures::executor::block_on(future);
            done.increment();
        });
    }
}

struct TestLauncher {
    child_id: String,
    spawns: AtomicUsize,
    aborts: Mutex<Vec<String>>,
    spawn_gate: Mutex<Option<oneshot::Receiver<()>>>,
    spawn_entered: Mutex<Option<oneshot::Sender<()>>>,
}

impl TestLauncher {
    fn new(child_id: &str) -> Self {
        Self {
            child_id: child_id.to_string(),
            spawns: AtomicUsize::new(0),
            aborts: Mutex::new(Vec::new()),
            spawn_gate: Mutex::new(None),
            spawn_entered: Mutex::new(None),
        }
    }

    fn with_gate(
        child_id: &str,
        gate: oneshot::Receiver<()>,
        entered: oneshot::Sender<()>,
    ) -> Self {
        Self {
            spawn_gate: Mutex::new(Some(gate)),
            spawn_entered: Mutex::new(Some(entered)),
            ..Self::new(child_id)
        }
    }

    fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }

    fn aborts(&self) -> Vec<String> {
        self.aborts.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChildSessionLauncher for TestLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        self.spawns.fetch_add(1, Ordering::SeqCst);
        if let Some(entered) = self.spawn_entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        let gate = self.spawn_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(ChildSessionHandle {
            child_session_id: self.child_id.clone(),
            mode: spec.mode,
        })
    }

    async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        self.aborts
            .lock()
            .unwrap()
            .push(child_session_id.to_string());
        Ok(())
    }
}

fn runtime_with(limits: SubagentLimits) -> SubagentRuntime {
    SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner))
}

fn fresh_spec() -> ChildSessionSpec {
    ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker")
}

fn completed(text: &str) -> ChildRunResult {
    ChildRunResult {
        final_text: text.to_string(),
        diff_summary: None,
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

async fn recv_event(rx: &mut UnboundedReceiver<SubAgentEvent>) -> SubAgentEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event channel closed")
}

struct WaitingRunner;

#[async_trait]
impl ChildAgentRunner for WaitingRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn duplicate_background_child_id_aborts_launch_and_keeps_existing_entry() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "first",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink.clone()),
            sink.clone(),
        )
        .await
        .unwrap();
    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "second",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap_err();

    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("already tracked"),
        "{}",
        error.message
    );
    assert_eq!(launcher.spawns(), 2);
    assert_eq!(launcher.aborts(), vec!["child-1".to_string()]);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    let recorded = events.lock().unwrap();
    assert_eq!(
        *recorded,
        vec![SubAgentEvent::started("child-1", ChildSessionMode::Fresh)]
    );
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_after_background_launch_aborts_child_and_publishes_nothing() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let launcher = Arc::new(TestLauncher::with_gate("child-race", gate_rx, entered_tx));
    let runner = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    let definition = SubagentDefinition::default();
    let delegate = runtime.delegate_background(
        launcher.clone(),
        runner,
        fresh_spec(),
        "work",
        &definition,
        1,
        None,
        Some(event_sink),
        sink,
    );
    let driver = async {
        entered_rx.await.unwrap();
        runtime.shutdown();
        let _ = gate_tx.send(());
    };
    let (result, ()) = futures::join!(delegate, driver);
    let error = result.unwrap_err();

    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(launcher.aborts(), vec!["child-race".to_string()]);
    assert!(runtime.child_status("child-race").is_none());
    assert!(events.lock().unwrap().is_empty());
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_wakes_background_delegate_waiting_on_semaphore() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();

    let handle = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "first",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink.clone(),
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");

    let definition = SubagentDefinition::default();
    let delegate = runtime.delegate_background(
        launcher.clone(),
        runner.clone(),
        fresh_spec(),
        "second",
        &definition,
        1,
        None,
        None,
        sink,
    );
    let driver = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(launcher.spawns(), 1);
        runtime.shutdown();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        futures::join!(delegate, driver)
    })
    .await
    .expect("shutdown must wake the semaphore waiter");
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(launcher.spawns(), 1);
    assert!(notifications.try_recv().is_err());
}

struct RaceRunner {
    gate_tx: Mutex<Option<oneshot::Sender<()>>>,
    gate_rx: Mutex<Option<oneshot::Receiver<()>>>,
    entered_tx: Mutex<Option<UnboundedSender<()>>>,
    done: Arc<DoneSignal>,
    steer_calls: AtomicUsize,
}

impl RaceRunner {
    fn new(done: Arc<DoneSignal>, entered_tx: UnboundedSender<()>) -> Self {
        let (gate_tx, gate_rx) = oneshot::channel();
        Self {
            gate_tx: Mutex::new(Some(gate_tx)),
            gate_rx: Mutex::new(Some(gate_rx)),
            entered_tx: Mutex::new(Some(entered_tx)),
            done,
            steer_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ChildAgentRunner for RaceRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = self.entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let gate = self.gate_rx.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(completed("first"))
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(completed(&format!("resumed:{}", spec.prompt)))
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        self.steer_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = self.gate_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        self.done.wait_for(1);
        Ok(false)
    }
}

#[test]
fn send_input_falls_back_to_resume_when_steer_races_completion() {
    let done = DoneSignal::new();
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done: done.clone() }),
    );
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(RaceRunner::new(done.clone(), entered_tx));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    futures::executor::block_on(runtime.delegate_background(
        launcher.clone(),
        runner.clone(),
        fresh_spec(),
        "first",
        &SubagentDefinition::default(),
        1,
        None,
        Some(event_sink),
        sink,
    ))
    .unwrap();
    futures::executor::block_on(entered_rx.recv()).unwrap();

    let outcome = runtime.send_input_with_outcome("child-1", "late").unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    assert_eq!(runner.steer_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        futures::executor::block_on(notifications.recv())
            .unwrap()
            .text,
        "first"
    );
    assert_eq!(
        futures::executor::block_on(notifications.recv())
            .unwrap()
            .text,
        "resumed:late"
    );
    done.wait_for(2);
    assert_eq!(launcher.spawns(), 1);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("resumed:late".to_string())),
        ]
    );
}

struct PanicSteerRunner;

#[async_trait]
impl ChildAgentRunner for PanicSteerRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        panic!("steer exploded");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn steer_child_panic_becomes_internal_error_without_unwinding() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(PanicSteerRunner);
    let (_notifications, sink) = notification_channel();

    runtime
        .delegate_background(
            launcher,
            runner,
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
    let error = runtime.send_input("child-1", "hi").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("panicked"), "{}", error.message);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
}

struct ScriptedRunner {
    child: Mutex<Option<Result<ChildRunResult, LoomError>>>,
    resume: Mutex<Option<Result<ChildRunResult, LoomError>>>,
    resume_calls: AtomicUsize,
}

impl ScriptedRunner {
    fn new(
        child: Result<ChildRunResult, LoomError>,
        resume: Result<ChildRunResult, LoomError>,
    ) -> Self {
        Self {
            child: Mutex::new(Some(child)),
            resume: Mutex::new(Some(resume)),
            resume_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ChildAgentRunner for ScriptedRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.child.lock().unwrap().take().unwrap()
    }

    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.resume_calls.fetch_add(1, Ordering::SeqCst);
        self.resume.lock().unwrap().take().unwrap()
    }
}

#[test]
fn send_input_refuses_resume_while_finishing_until_notification_published() {
    let done = DoneSignal::new();
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done: done.clone() }),
    );
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let (events, event_sink) = event_recorder();
    let (notif_tx, mut notif_rx) = unbounded_channel::<ChildNotification>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let block_first = Arc::new(AtomicBool::new(true));
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let first = block_first.swap(false, Ordering::SeqCst);
        let _ = notif_tx.send(notification);
        if first {
            let _ = release_rx.lock().unwrap().recv();
        }
    });

    futures::executor::block_on(runtime.delegate_background(
        launcher,
        runner.clone(),
        fresh_spec(),
        "first",
        &SubagentDefinition::default(),
        1,
        None,
        Some(event_sink),
        sink,
    ))
    .unwrap();
    let first = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(first.text, "first");

    let error = runtime.send_input("child-1", "too early").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("still stopping"),
        "{}",
        error.message
    );

    release_tx.send(()).unwrap();
    done.wait_for(1);

    let outcome = runtime
        .send_input_with_outcome("child-1", "resume now")
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    let second = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(second.text, "resumed");
    done.wait_for(2);
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 1);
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

struct IgnoresCancelRunner {
    entered_tx: Mutex<Option<UnboundedSender<()>>>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl ChildAgentRunner for IgnoresCancelRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = self.entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(completed("finished after stop"))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stopped_run_returning_ok_emits_failed_and_suppresses_notification() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (gate_tx, gate_rx) = oneshot::channel();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(IgnoresCancelRunner {
        entered_tx: Mutex::new(Some(entered_tx)),
        gate: Mutex::new(Some(gate_rx)),
    });
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher,
            runner,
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
    tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );

    runtime.stop_child("child-1").unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
    gate_tx.send(()).unwrap();

    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed {
            child_session_id,
            error,
        } => {
            assert_eq!(child_session_id, "child-1");
            assert!(error.contains("cancel"), "{error}");
        }
        other => panic!("expected failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
}

struct ResumeCancelRunner {
    resume_entered: Mutex<Option<UnboundedSender<()>>>,
    resume_calls: AtomicUsize,
}

#[async_trait]
impl ChildAgentRunner for ResumeCancelRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(completed("first"))
    }

    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.resume_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = self.resume_entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_during_resumed_run_cancels_it_silently() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(ResumeCancelRunner {
        resume_entered: Mutex::new(Some(entered_tx)),
        resume_calls: AtomicUsize::new(0),
    });
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher,
            runner.clone(),
            fresh_spec(),
            "first",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    let first = notifications.recv().await.unwrap();
    assert_eq!(first.text, "first");

    let outcome = runtime
        .send_input_with_outcome("child-1", "resume")
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if events.lock().unwrap().len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("shutdown must cancel the resumed run");
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
    assert!(notifications.try_recv().is_err());
    let recorded = events.lock().unwrap();
    assert_eq!(
        recorded[2],
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );
    match &recorded[3] {
        SubAgentEvent::Failed { error, .. } => assert!(error.contains("cancel"), "{error}"),
        other => panic!("expected failed event, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_wakes_resumed_run_waiting_on_semaphore() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher_one = Arc::new(TestLauncher::new("child-1"));
    let launcher_two = Arc::new(TestLauncher::new("child-2"));
    let launcher_three = Arc::new(TestLauncher::new("child-3"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let waiting = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher_one.clone(),
            runner.clone(),
            fresh_spec(),
            "first",
            &SubagentDefinition::default(),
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
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::completed("child-1", Some("first".to_string()))
    );
    assert_eq!(notifications.recv().await.unwrap().text, "first");

    let (_n2, sink2) = notification_channel();
    runtime
        .delegate_background(
            launcher_two,
            waiting.clone(),
            fresh_spec(),
            "hold one",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink2,
        )
        .await
        .unwrap();
    let (_n3, sink3) = notification_channel();
    runtime
        .delegate_background(
            launcher_three,
            waiting,
            fresh_spec(),
            "hold two",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink3,
        )
        .await
        .unwrap();

    let outcome = runtime
        .send_input_with_outcome("child-1", "resume")
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );
    tokio::task::yield_now().await;
    assert_eq!(
        runner.resume_calls.load(Ordering::SeqCst),
        0,
        "resumed run must wait for a permit"
    );
    runtime.shutdown();
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { error, .. } => assert!(error.contains("cancel"), "{error}"),
        other => panic!("expected failed event, got {other:?}"),
    }
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
    assert!(notifications.try_recv().is_err());
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 0);
    assert_eq!(launcher_one.spawns(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_rejects_resumed_send_and_resumable_registration() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();
    runtime
        .delegate_background(
            launcher,
            runner.clone(),
            fresh_spec(),
            "first",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    assert_eq!(notifications.recv().await.unwrap().text, "first");
    assert_eq!(events.lock().unwrap().len(), 2);
    runtime.shutdown();
    let error = runtime
        .send_input_with_outcome("child-1", "resume")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 0);
    assert_eq!(events.lock().unwrap().len(), 2);
    assert!(notifications.try_recv().is_err());

    let other = runtime_with(SubagentLimits::new(1, 5));
    other.shutdown();
    let launcher = Arc::new(TestLauncher::new("child-9"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("unused")),
        Ok(completed("unused")),
    ));
    let (_notifications, sink) = notification_channel();
    let error = other
        .register_resumable_child("child-9", fresh_spec(), launcher, runner, None, None, sink)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert!(other.child_status("child-9").is_none());
}

struct ShutdownSteerRunner {
    runtime: Mutex<Option<Weak<SubagentRuntime>>>,
    entered: Mutex<Option<UnboundedSender<()>>>,
}

#[async_trait]
impl ChildAgentRunner for ShutdownSteerRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        if let Some(runtime) = self
            .runtime
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
        {
            runtime.shutdown();
        }
        Ok(false)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn steer_triggers_shutdown_and_under_lock_recheck_rejects_send() {
    let runtime = Arc::new(runtime_with(SubagentLimits::new(1, 5)));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(ShutdownSteerRunner {
        runtime: Mutex::new(Some(Arc::downgrade(&runtime))),
        entered: Mutex::new(Some(entered_tx)),
    });
    let (_notifications, sink) = notification_channel();
    runtime
        .delegate_background(
            launcher,
            runner,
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
    tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let error = runtime
        .send_input_with_outcome("child-1", "hi")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert!(
        !error.message.contains("not steerable"),
        "{}",
        error.message
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Stopped
    );
}

#[tokio::test(flavor = "current_thread")]
async fn stop_from_completed_event_sink_is_rejected_and_completion_publishes() {
    let runtime = Arc::new(runtime_with(SubagentLimits::new(1, 5)));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let (mut notifications, sink) = notification_channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let stop_result = Arc::new(Mutex::new(None));
    let recorded = events.clone();
    let stop_slot = stop_result.clone();
    let sink_runtime = runtime.clone();
    let event_sink: SubAgentEventSink = Arc::new(move |event| {
        if matches!(event, SubAgentEvent::Completed { .. }) {
            *stop_slot.lock().unwrap() = Some(sink_runtime.stop_child("child-1"));
        }
        recorded.lock().unwrap().push(event);
    });
    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "first",
            &SubagentDefinition::default(),
            1,
            None,
            Some(event_sink),
            sink,
        )
        .await
        .unwrap();
    let notification = notifications.recv().await.unwrap();
    assert_eq!(notification.text, "first");
    let error = stop_result
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .expect_err("completion decision must make stop fail");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("not running"), "{}", error.message);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Completed
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
        ]
    );
}
