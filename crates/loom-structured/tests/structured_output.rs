use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::ErrorKind;
use loom_core::event::ModelEvent;
use loom_core::message::{ContentBlock, Message, Role, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_core::toolkit::{ToolGroup, Toolkit};
use loom_testing::ScriptedProvider;

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Answer {
    answer: i32,
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn message_contains(message: &Message, needle: &str) -> bool {
    message.content.iter().any(|block| match block {
        ContentBlock::Text { text } => text.contains(needle),
        _ => false,
    })
}

struct DummyTool {
    name: &'static str,
    description: &'static str,
}

#[async_trait]
impl Tool for DummyTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[test]
fn native_text_json_returns_value_and_sets_schema() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "{\"answer\": 42}",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 42 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let schema = requests[0]
        .params
        .response_schema
        .as_ref()
        .expect("request carries response schema");
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["answer"]["type"], "integer");

    let final_answer = requests[0]
        .tools
        .iter()
        .find(|tool| tool.name == "final_answer")
        .expect("final_answer tool attached");
    assert_eq!(&final_answer.parameters, schema);
    assert_eq!(provider.remaining_responses(), 0);
}

#[test]
fn fallback_tool_call_returns_value_without_extra_model_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "call_1",
            "final_answer",
            json!({"answer": 7}),
        )]),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 7 });
    assert_eq!(provider.remaining_responses(), 0);
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn invalid_response_retries_with_schema_feedback() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("not json"),
        text_response("{\"answer\": 3}"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 3 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let feedback = "Your previous answer did not match the required JSON schema";
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| { message.role == Role::User && message_contains(message, feedback) })
    );
}

#[test]
fn validation_retries_are_exhausted_after_three_attempts() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("not json"),
        text_response("not json"),
        text_response("not json"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let error = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("validation"));
    assert_eq!(provider.requests().len(), 3);
}

#[test]
fn fenced_json_code_block_is_accepted() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "```json\n{\"answer\": 5}\n```",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 5 });
}

#[test]
fn agent_with_toolkit_keeps_tools_active_groups_and_final_answer() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "{\"answer\": 1}",
    )]));
    let toolkit = Toolkit::new(
        vec![
            Arc::new(DummyTool {
                name: "always",
                description: "always available",
            }),
            Arc::new(DummyTool {
                name: "gated",
                description: "grouped tool",
            }),
        ],
        vec![ToolGroup::new("files", "file access", ["gated"], false)],
    );
    toolkit.activate_group("files").unwrap();
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit)
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 1 });

    let names: Vec<String> = provider.requests()[0]
        .tools
        .iter()
        .map(|definition| definition.name.clone())
        .collect();
    assert!(names.iter().any(|name| name == "final_answer"));
    assert!(names.iter().any(|name| name == "always"));
    assert!(names.iter().any(|name| name == "gated"));
}

#[test]
fn cancelled_token_before_start_returns_cancelled_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let agent = Agent::builder(provider.clone(), "test-model").build();
    let cancel = CancellationToken::new();
    cancel.cancel();

    let error = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        cancel,
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(provider.requests().is_empty());
}
