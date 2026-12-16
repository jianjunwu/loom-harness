use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::LoomError;
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::output::{
    Artifact, ArtifactRef, ArtifactStore, OutputBudgetConfig, apply_output_budget,
};
use loom_core::testing::ScriptedProvider;
use loom_core::tool::{Tool, ToolContext};

#[derive(Default)]
struct MemoryStore {
    artifacts: Mutex<Vec<Artifact>>,
    refs: Mutex<Vec<ArtifactRef>>,
}

#[async_trait]
impl ArtifactStore for MemoryStore {
    async fn store(&self, artifact: Artifact) -> Result<ArtifactRef, LoomError> {
        let bytes = serde_json::to_vec(&artifact.content).unwrap().len();
        let mut artifacts = self.artifacts.lock().unwrap();
        let id = format!("art-{}", artifacts.len() + 1);
        artifacts.push(artifact);
        let reference = ArtifactRef {
            id: id.clone(),
            location: format!("memory://{id}"),
            bytes,
        };
        self.refs.lock().unwrap().push(reference.clone());
        Ok(reference)
    }
}

struct FailingStore;

#[async_trait]
impl ArtifactStore for FailingStore {
    async fn store(&self, _artifact: Artifact) -> Result<ArtifactRef, LoomError> {
        Err(LoomError::session("disk full"))
    }
}

fn top_texts(blocks: &[ContentBlock]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn under_or_at_budget_is_unchanged() {
    let original = ToolResult::text("hello");
    let out = block_on(apply_output_budget(original.clone(), "c1", "echo", 5, None));
    assert_eq!(out, original);
    let out = block_on(apply_output_budget(
        original.clone(),
        "c1",
        "echo",
        50,
        None,
    ));
    assert_eq!(out, original);
}

#[test]
fn over_budget_truncates_on_char_boundary_and_appends_note() {
    let original = ToolResult::text("😀é汉字abc");
    assert_eq!(
        original.content[0].clone(),
        ContentBlock::text("😀é汉字abc")
    );
    let out = block_on(apply_output_budget(original, "c1", "echo", 4, None));
    assert!(!out.is_error);
    assert_eq!(out.content.len(), 2);
    let kept = match &out.content[0] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    };
    assert_eq!(kept, "😀é汉字");
    assert_eq!(kept.chars().count(), 4);
    assert_eq!(
        out.content[1],
        ContentBlock::text("\n[output truncated: showing 4 of 7 chars]")
    );
}

#[test]
fn truncation_spans_blocks_head_first_and_drops_trailing_text() {
    let result = ToolResult {
        content: vec![
            ContentBlock::text("abc"),
            ContentBlock::hint("defgh"),
            ContentBlock::text("ignored"),
        ],
        is_error: false,
    };
    let out = block_on(apply_output_budget(result, "c1", "echo", 5, None));
    assert_eq!(out.content.len(), 3);
    assert_eq!(out.content[0], ContentBlock::text("abc"));
    assert_eq!(out.content[1], ContentBlock::hint("de"));
    assert_eq!(
        out.content[2],
        ContentBlock::text("\n[output truncated: showing 5 of 15 chars]")
    );
}

#[test]
fn over_budget_stores_original_content_and_reports_artifact() {
    let store = MemoryStore::default();
    let original = ToolResult::text("0123456789");
    let out = block_on(apply_output_budget(
        original.clone(),
        "call-1",
        "big",
        4,
        Some(&store),
    ));

    let artifacts = store.artifacts.lock().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(
        artifacts[0],
        Artifact {
            tool_call_id: "call-1".to_string(),
            tool_name: "big".to_string(),
            content: original.content.clone(),
        }
    );
    let reference = store.refs.lock().unwrap()[0].clone();
    assert_eq!(reference.id, "art-1");
    assert_eq!(reference.location, "memory://art-1");
    assert!(reference.bytes > 0);

    assert_eq!(out.content[0], ContentBlock::text("0123"));
    assert_eq!(
        out.content[1],
        ContentBlock::text(format!(
            "\n[output truncated: showing 4 of 10 chars; full output stored as artifact art-1 at memory://art-1 ({} bytes)]",
            reference.bytes
        ))
    );
}

#[test]
fn store_error_is_reported_in_note() {
    let out = block_on(apply_output_budget(
        ToolResult::text("0123456789"),
        "c1",
        "big",
        4,
        Some(&FailingStore),
    ));
    assert_eq!(
        out.content[1],
        ContentBlock::text(
            "\n[output truncated: showing 4 of 10 chars; artifact store error: session error: disk full]"
        )
    );
}

#[test]
fn nested_tool_result_truncates_recursively() {
    let result = ToolResult {
        content: vec![
            ContentBlock::text("abc"),
            ContentBlock::tool_result(
                "nested-call",
                Some("inner".to_string()),
                vec![
                    ContentBlock::text("defghij"),
                    ContentBlock::hint("klm"),
                    ContentBlock::text("trailing-inner"),
                ],
                true,
            ),
            ContentBlock::text("trailing"),
        ],
        is_error: false,
    };
    let out = block_on(apply_output_budget(result, "c1", "outer", 5, None));
    assert_eq!(out.content.len(), 3);
    assert_eq!(out.content[0], ContentBlock::text("abc"));
    match &out.content[1] {
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            content,
            is_error,
        } => {
            assert_eq!(tool_call_id, "nested-call");
            assert_eq!(tool_name.as_deref(), Some("inner"));
            assert!(is_error);
            assert_eq!(content, &vec![ContentBlock::text("de")]);
        }
        other => panic!("expected nested tool result, got {other:?}"),
    }
    match &out.content[2] {
        ContentBlock::Text { text } => {
            assert!(text.starts_with("\n[output truncated: showing 5 of "));
            assert!(text.ends_with(" chars]"));
        }
        other => panic!("expected note block, got {other:?}"),
    }
}

#[test]
fn is_error_is_preserved() {
    let original = ToolResult::error("0123456789");
    let out = block_on(apply_output_budget(original, "c1", "failing", 4, None));
    assert!(out.is_error);
    assert_eq!(out.content[0], ContentBlock::text("0123"));
}

#[test]
fn custom_blocks_are_kept_and_count_toward_budget() {
    let result = ToolResult {
        content: vec![
            ContentBlock::custom("citation", json!({"a": 1})),
            ContentBlock::text("0123456789"),
        ],
        is_error: false,
    };
    // "citation" = 8 chars + `{"a":1}` = 7 chars => 15 chars consumed.
    let out = block_on(apply_output_budget(result, "c1", "custom", 17, None));
    assert_eq!(out.content.len(), 3);
    assert_eq!(
        out.content[0],
        ContentBlock::custom("citation", json!({"a": 1}))
    );
    assert_eq!(out.content[1], ContentBlock::text("01"));
    assert_eq!(
        out.content[2],
        ContentBlock::text("\n[output truncated: showing 17 of 25 chars]")
    );
}

struct BigTool;

#[async_trait]
impl Tool for BigTool {
    fn name(&self) -> &str {
        "big"
    }

    fn description(&self) -> &str {
        "returns a large payload"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("x".repeat(100))
    }
}

#[test]
fn agent_truncates_tool_output_and_records_artifact() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-1", "big", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let store = Arc::new(MemoryStore::default());
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(BigTool))
        .output_budget(OutputBudgetConfig::new(20))
        .artifact_store(store.clone())
        .build();

    let events = block_on(
        agent
            .run(vec![], "go", CancellationToken::new())
            .collect::<Vec<_>>(),
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        }
    )));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let tool_result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                is_error,
                ..
            } if name == "big" => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("tool result present in second request");
    assert!(!tool_result.1);
    assert_eq!(top_texts(&tool_result.0).len(), 2);
    assert_eq!(tool_result.0[0], ContentBlock::text("x".repeat(20)));

    let artifacts = store.artifacts.lock().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].tool_call_id, "call-1");
    assert_eq!(artifacts[0].tool_name, "big");
    assert_eq!(
        artifacts[0].content,
        vec![ContentBlock::text("x".repeat(100))]
    );
    let reference = store.refs.lock().unwrap()[0].clone();
    assert_eq!(
        tool_result.0[1],
        ContentBlock::text(format!(
            "\n[output truncated: showing 20 of 100 chars; full output stored as artifact art-1 at memory://art-1 ({} bytes)]",
            reference.bytes
        ))
    );
}
