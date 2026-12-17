use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode,
    ChildSessionSpec, SubAgentEvent, SubagentLimits, SubagentProgress, SubagentRuntime,
};

struct MockLauncher {
    spawns: AtomicUsize,
    specs: Mutex<Vec<ChildSessionSpec>>,
    fail: Option<LoomError>,
    child_id: String,
}

impl MockLauncher {
    fn new(child_id: &str) -> Self {
        Self {
            spawns: AtomicUsize::new(0),
            specs: Mutex::new(Vec::new()),
            fail: None,
            child_id: child_id.to_string(),
        }
    }

    fn failing(error: LoomError) -> Self {
        Self {
            fail: Some(error),
            ..Self::new("unused")
        }
    }

    fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChildSessionLauncher for MockLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let mode = spec.mode;
        self.specs.lock().unwrap().push(spec);
        if let Some(error) = &self.fail {
            return Err(error.clone());
        }
        Ok(ChildSessionHandle {
            child_session_id: self.child_id.clone(),
            mode,
        })
    }
}

struct CallRecord {
    child_session_id: String,
    prompt: String,
    max_turns: usize,
    saw_progress: bool,
}

struct MockRunner {
    results: Mutex<VecDeque<Result<ChildRunResult, LoomError>>>,
    calls: Mutex<Vec<CallRecord>>,
}

impl MockRunner {
    fn ok(result: ChildRunResult) -> Self {
        Self {
            results: Mutex::new(VecDeque::from([Ok(result)])),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn scripted(results: Vec<Result<ChildRunResult, LoomError>>) -> Self {
        Self {
            results: Mutex::new(results.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<CallRecord> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl ChildAgentRunner for MockRunner {
    async fn run_child(
        &self,
        child_session_id: &str,
        prompt: &str,
        max_turns: usize,
        _cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let saw_progress = progress.is_some();
        if let Some(progress) = &progress {
            progress(json!({"step": 1}));
        }
        self.calls.lock().unwrap().push(CallRecord {
            child_session_id: child_session_id.to_string(),
            prompt: prompt.to_string(),
            max_turns,
            saw_progress,
        });
        self.results.lock().unwrap().pop_front().unwrap_or_else(|| {
            Err(LoomError::new(
                ErrorKind::Internal,
                "runner script exhausted",
            ))
        })
    }
}

fn ok_result(final_text: &str, diff_summary: Option<&str>) -> ChildRunResult {
    ChildRunResult {
        final_text: final_text.to_string(),
        diff_summary: diff_summary.map(str::to_string),
    }
}

fn event_sink(events: &Arc<Mutex<Vec<SubAgentEvent>>>) -> impl Fn(SubAgentEvent) + Send + Sync {
    let events = events.clone();
    move |event| events.lock().unwrap().push(event)
}

fn fresh_spec() -> ChildSessionSpec {
    ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("researcher")
}

#[test]
fn single_delegation_succeeds_with_events_and_forwarded_inputs() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(2, 7));
    assert_eq!(
        *runtime.limits(),
        SubagentLimits {
            max_concurrent: 2,
            max_turns: 7
        }
    );

    let launcher = MockLauncher::new("child-1");
    let runner = MockRunner::ok(ok_result("done", Some("changed x")));
    let progress_count = Arc::new(AtomicUsize::new(0));
    let counter = progress_count.clone();
    let progress: SubagentProgress = Arc::new(move |value: Value| {
        assert_eq!(value, json!({"step": 1}));
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = event_sink(&events);

    let outcome = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "find the bug",
        CancellationToken::new(),
        Some(progress),
        Some(&sink),
    ))
    .unwrap();

    assert_eq!(outcome.child_session_id, "child-1");
    assert_eq!(outcome.result, ok_result("done", Some("changed x")));

    assert_eq!(launcher.spawns(), 1);
    let specs = launcher.specs.lock().unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0], fresh_spec());

    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].child_session_id, "child-1");
    assert_eq!(calls[0].prompt, "find the bug");
    assert_eq!(calls[0].max_turns, 7);
    assert!(calls[0].saw_progress);
    assert_eq!(progress_count.load(Ordering::SeqCst), 1);

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("done".to_string())),
        ]
    );
}

#[test]
fn empty_or_whitespace_prompt_is_rejected_before_any_work() {
    let runtime = SubagentRuntime::new(SubagentLimits::default());
    let launcher = MockLauncher::new("child-1");
    let runner = MockRunner::ok(ok_result("unused", None));
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = event_sink(&events);

    for prompt in ["", "   ", "\n\t  \r\n"] {
        let error = block_on(runtime.delegate(
            &launcher,
            &runner,
            fresh_spec(),
            prompt,
            CancellationToken::new(),
            None,
            Some(&sink),
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert_eq!(error.message, "delegation prompt must not be empty");
    }

    assert_eq!(launcher.spawns(), 0);
    assert!(runner.calls().is_empty());
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn spawn_failure_returns_error_without_runner_or_events() {
    let runtime = SubagentRuntime::new(SubagentLimits::default());
    let launcher = MockLauncher::failing(LoomError::session("storage down"));
    let runner = MockRunner::ok(ok_result("unused", None));
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = event_sink(&events);

    let error = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "work",
        CancellationToken::new(),
        None,
        Some(&sink),
    ))
    .unwrap_err();

    assert_eq!(error, LoomError::session("storage down"));
    assert_eq!(launcher.spawns(), 1);
    assert!(runner.calls().is_empty());
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn runner_failure_emits_failed_and_releases_permit() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = MockLauncher::new("child-1");
    let runner = MockRunner::scripted(vec![
        Err(LoomError::tool("child crashed")),
        Ok(ok_result("recovered", None)),
    ]);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = event_sink(&events);

    let error = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "first",
        CancellationToken::new(),
        None,
        Some(&sink),
    ))
    .unwrap_err();

    assert_eq!(error, LoomError::tool("child crashed"));
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::failed("child-1", "child crashed"),
        ]
    );

    events.lock().unwrap().clear();
    let outcome = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "second",
        CancellationToken::new(),
        None,
        Some(&sink),
    ))
    .unwrap();
    assert_eq!(outcome.result, ok_result("recovered", None));
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("recovered".to_string())),
        ]
    );
    assert_eq!(launcher.spawns(), 2);
    assert_eq!(runner.calls().len(), 2);
}

struct GatedRunner {
    entered: Arc<AtomicUsize>,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

impl GatedRunner {
    fn new(gate: Option<oneshot::Receiver<()>>) -> Self {
        Self {
            entered: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            max_active: Arc::new(AtomicUsize::new(0)),
            gate: Mutex::new(gate),
        }
    }
}

#[async_trait]
impl ChildAgentRunner for GatedRunner {
    async fn run_child(
        &self,
        child_session_id: &str,
        prompt: &str,
        max_turns: usize,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
        self.entered.fetch_add(1, Ordering::SeqCst);
        let gate = self.gate.lock().unwrap().take();
        if let Some(receiver) = gate {
            let _ = receiver.await;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ok_result(
            &format!("{child_session_id}:{prompt}:{max_turns}"),
            None,
        ))
    }
}

#[test]
fn concurrency_limit_runs_second_delegation_only_after_first_releases() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = MockLauncher::new("child-1");
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let runner = GatedRunner::new(Some(release_rx));
    let entered = runner.entered.clone();
    let active = runner.active.clone();
    let max_active = runner.max_active.clone();

    let first = runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "first",
        CancellationToken::new(),
        None,
        None,
    );
    let second = runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "second",
        CancellationToken::new(),
        None,
        None,
    );
    let driver = async {
        // First delegation reached the runner and is blocked; the second must
        // still be waiting on the concurrency permit.
        assert_eq!(entered.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 1);
        release_tx.send(()).unwrap();
    };

    let (first_result, second_result, ()) =
        block_on(async { futures::join!(first, second, driver) });
    let first_outcome = first_result.unwrap();
    let second_outcome = second_result.unwrap();
    assert_eq!(first_outcome.result.final_text, "child-1:first:5");
    assert_eq!(second_outcome.result.final_text, "child-1:second:5");
    assert_eq!(entered.load(Ordering::SeqCst), 2);
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
    assert_eq!(launcher.spawns(), 2);
}

#[test]
fn cancellation_while_waiting_returns_cancelled_without_spawning_or_leaking() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = MockLauncher::new("child-1");
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let runner = GatedRunner::new(Some(release_rx));
    let entered = runner.entered.clone();
    let waiting_cancel = CancellationToken::new();
    let waiting_token = waiting_cancel.clone();

    let first = runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "first",
        CancellationToken::new(),
        None,
        None,
    );
    let second = runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "cancelled",
        waiting_cancel,
        None,
        None,
    );
    let driver = async {
        assert_eq!(entered.load(Ordering::SeqCst), 1);
        // Cancel the waiter before releasing the holder so both orderings
        // (still queued, or granted-then-cancelled) are exercised.
        waiting_token.cancel();
        release_tx.send(()).unwrap();
    };

    let (first_result, second_result, ()) =
        block_on(async { futures::join!(first, second, driver) });
    first_result.unwrap();
    let error = second_result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert_eq!(launcher.spawns(), 1);
    assert_eq!(entered.load(Ordering::SeqCst), 1);

    // The cancelled waiter must not have leaked the permit.
    let third = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "third",
        CancellationToken::new(),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(third.result.final_text, "child-1:third:5");
    assert_eq!(launcher.spawns(), 2);
    assert_eq!(entered.load(Ordering::SeqCst), 2);
}

struct CancelAwareRunner {
    entered: Arc<AtomicUsize>,
    seen_cancel: Mutex<Option<CancellationToken>>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl ChildAgentRunner for CancelAwareRunner {
    async fn run_child(
        &self,
        _child_session_id: &str,
        _prompt: &str,
        _max_turns: usize,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        *self.seen_cancel.lock().unwrap() = Some(cancel.clone());
        let gate = self.gate.lock().unwrap().take();
        if let Some(receiver) = gate {
            let _ = receiver.await;
        }
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        Ok(ok_result("finished", None))
    }
}

#[test]
fn cancellation_mid_run_propagates_to_runner_and_emits_failed() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = MockLauncher::new("child-1");
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let runner = CancelAwareRunner {
        entered: Arc::new(AtomicUsize::new(0)),
        seen_cancel: Mutex::new(None),
        gate: Mutex::new(Some(release_rx)),
    };
    let entered = runner.entered.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = event_sink(&events);
    let cancel = CancellationToken::new();
    let runner_cancel = cancel.clone();

    let delegation = runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "long task",
        cancel,
        None,
        Some(&sink),
    );
    let driver = async {
        assert_eq!(entered.load(Ordering::SeqCst), 1);
        runner_cancel.cancel();
        release_tx.send(()).unwrap();
    };

    let (result, ()) = block_on(async { futures::join!(delegation, driver) });
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    let seen = runner.seen_cancel.lock().unwrap().as_ref().unwrap().clone();
    assert!(seen.is_cancelled());
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::failed("child-1", "cancelled"),
        ]
    );

    // Permit was released after the failure, so a later run still proceeds.
    events.lock().unwrap().clear();
    let outcome = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "retry",
        CancellationToken::new(),
        None,
        Some(&sink),
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "finished");
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("finished".to_string())),
        ]
    );
}

#[test]
fn limits_defaults_and_new_clamps_to_at_least_one() {
    let default = SubagentLimits::default();
    assert_eq!(default.max_concurrent, 4);
    assert_eq!(default.max_turns, 20);

    let clamped = SubagentLimits::new(0, 0);
    assert_eq!(clamped.max_concurrent, 1);
    assert_eq!(clamped.max_turns, 1);

    let explicit = SubagentLimits::new(3, 12);
    assert_eq!(explicit.max_concurrent, 3);
    assert_eq!(explicit.max_turns, 12);

    // A runtime built with zero limits still runs one at a time and one turn.
    let runtime = SubagentRuntime::new(SubagentLimits::new(0, 0));
    let launcher = MockLauncher::new("child-1");
    let runner = MockRunner::ok(ok_result("ok", None));
    block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "prompt",
        CancellationToken::new(),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(runner.calls()[0].max_turns, 1);

    // Public struct fields allow constructing zero limits without calling
    // `new`; the runtime normalizes them too.
    let literal_zero = SubagentLimits {
        max_concurrent: 0,
        max_turns: 0,
    };
    assert_eq!(
        *SubagentRuntime::new(literal_zero).limits(),
        SubagentLimits {
            max_concurrent: 1,
            max_turns: 1
        }
    );

    let runtime = SubagentRuntime::new(literal_zero);
    let launcher = MockLauncher::new("child-1");
    let runner = MockRunner::ok(ok_result("ok", None));
    block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "prompt",
        CancellationToken::new(),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(runner.calls()[0].max_turns, 1);
}

struct PanicLauncher;

#[async_trait]
impl ChildSessionLauncher for PanicLauncher {
    async fn spawn_child(&self, _spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        panic!("launcher exploded");
    }
}

struct PanicRunner;

#[async_trait]
impl ChildAgentRunner for PanicRunner {
    async fn run_child(
        &self,
        _child_session_id: &str,
        _prompt: &str,
        _max_turns: usize,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        panic!("runner exploded");
    }
}

#[test]
fn cancelled_delegation_does_not_spawn_a_child() {
    let runtime = SubagentRuntime::new(SubagentLimits::default());
    let launcher = MockLauncher::new("child-1");
    let runner = MockRunner::ok(ok_result("unused", None));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error =
        block_on(runtime.delegate(&launcher, &runner, fresh_spec(), "work", cancel, None, None))
            .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert_eq!(launcher.spawns(), 0);
    assert!(runner.calls().is_empty());
}

#[test]
fn launcher_panic_becomes_internal_error_without_events_or_leaked_permit() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = event_sink(&events);
    let runner = MockRunner::ok(ok_result("ok", None));
    let error = block_on(runtime.delegate(
        &PanicLauncher,
        &runner,
        fresh_spec(),
        "work",
        CancellationToken::new(),
        None,
        Some(&sink),
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("panicked"), "{}", error.message);
    assert!(events.lock().unwrap().is_empty());

    let launcher = MockLauncher::new("child-1");
    let outcome = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "recover",
        CancellationToken::new(),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "ok");
}

#[test]
fn runner_panic_emits_failed_and_releases_permit() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = MockLauncher::new("child-1");
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = event_sink(&events);
    let error = block_on(runtime.delegate(
        &launcher,
        &PanicRunner,
        fresh_spec(),
        "work",
        CancellationToken::new(),
        None,
        Some(&sink),
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("panicked"), "{}", error.message);
    let events = events.lock().unwrap().clone();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(matches!(events[0], SubAgentEvent::Started { .. }));
    assert!(matches!(events[1], SubAgentEvent::Failed { .. }));

    let runner = MockRunner::ok(ok_result("ok", None));
    let outcome = block_on(runtime.delegate(
        &launcher,
        &runner,
        fresh_spec(),
        "recover",
        CancellationToken::new(),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "ok");
}
