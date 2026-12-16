use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEvent, CancellationToken, ContentBlock, ExecutionMode, Message, ModelEvent, Tool,
    ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct ConcurrencyProbe {
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

impl ConcurrencyProbe {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                active: active.clone(),
                max_active: max_active.clone(),
            }),
            active,
            max_active,
        )
    }
}

#[async_trait]
impl Tool for ConcurrencyProbe {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "concurrency probe"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(current, Ordering::SeqCst);
        futures_timer::Delay::new(Duration::from_millis(20)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        ToolResult::text("probe done")
    }
}

#[test]
fn concurrency_unsafe_parallel_tool_forces_sequential_batch() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "probe", json!({})),
            ContentBlock::tool_call("c2", "probe", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let (probe, _active, max_active) = ConcurrencyProbe::new();
    let agent = Agent::builder(provider, "m").tool(probe).build();

    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.run(vec![], "go", cancel).collect());

    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "a tool reporting is_concurrency_safe() == false must serialize the batch"
    );
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
}
