use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_coding_agent::tools::{ToolSearchTool, toolkit_with_tool_search};
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_core::toolkit::{ToolGroup, Toolkit};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

struct TestTool {
    name: &'static str,
    description: &'static str,
    calls: Arc<AtomicUsize>,
}

impl TestTool {
    fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text(format!("{} ok {}", self.name, args))
    }
}

fn names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|tool| tool.name().to_string()).collect()
}

fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn tool_context(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
    }
}

#[test]
fn toolkit_with_tool_search_injects_description_and_parameters() {
    let toolkit = toolkit_with_tool_search(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![
            ToolGroup::new("web", "browse the web", ["fetch", "missing"], false),
            ToolGroup::new("empty", "no tools", Vec::<String>::new(), false),
        ],
    );
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    let description = search.description();
    assert!(description.contains("- web: browse the web (tools: fetch, missing)"));
    assert!(description.contains("on-demand tool groups"));
    assert_eq!(
        search.parameters(),
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords naming a tool group or capability to activate"
                }
            },
            "required": ["query"]
        })
    );
}

#[test]
fn toolkit_without_groups_has_no_tool_search() {
    let toolkit = toolkit_with_tool_search(vec![Arc::new(TestTool::new("echo", "echoes"))], vec![]);
    assert_eq!(names(&toolkit.all_tools()), vec!["echo"]);
    assert_eq!(names(&toolkit.active_tools()), vec!["echo"]);
    assert!(!toolkit.is_tool_active("tool_search"));
}

#[test]
fn existing_tool_search_tool_is_not_replaced() {
    let toolkit = toolkit_with_tool_search(
        vec![
            Arc::new(TestTool::new("tool_search", "custom search")),
            Arc::new(TestTool::new("fetch", "fetch a url")),
        ],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    assert_eq!(names(&toolkit.all_tools()), vec!["tool_search", "fetch"]);
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    assert_eq!(search.description(), "custom search");
}

#[test]
fn tool_search_reports_no_match_and_invalid_arguments() {
    let toolkit = toolkit_with_tool_search(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();

    let no_match = block_on(search.execute(json!({"query": "zzz"}), tool_context("tool_search")));
    assert!(!no_match.is_error);
    assert_eq!(
        text_of(&no_match.content),
        "no tool groups matched; available groups: web"
    );

    let invalid = block_on(search.execute(json!({}), tool_context("tool_search")));
    assert!(invalid.is_error);
    assert!(text_of(&invalid.content).starts_with("invalid arguments:"));
}

#[test]
fn tool_search_activation_is_visible_through_derived_toolkit() {
    let toolkit = toolkit_with_tool_search(
        vec![
            Arc::new(TestTool::new("fetch", "fetch a url")),
            Arc::new(TestTool::new("read_file", "read a file")),
        ],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let derived = toolkit.with_tool(Arc::new(TestTool::new("late", "late tool")));
    let search = derived
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .unwrap();
    let result = block_on(search.execute(json!({"query": "web"}), tool_context("tool_search")));
    assert!(!result.is_error);
    assert!(derived.is_tool_active("fetch"));
    assert!(derived.is_tool_active("late"));
    assert!(names(&derived.active_tools()).contains(&"fetch".to_string()));
}

#[test]
fn agent_tool_search_activates_group_for_next_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "tool_search", json!({"query": "web"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c2", "fetch", json!({"url": "x"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let fetch = Arc::new(TestTool::new("fetch", "fetch a url"));
    let toolkit = toolkit_with_tool_search(
        vec![
            fetch.clone(),
            Arc::new(TestTool::new("read_file", "read a file")),
        ],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit)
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
    assert_eq!(fetch.calls(), 1);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let tools_for = |index: usize| -> Vec<String> {
        requests[index]
            .tools
            .iter()
            .map(|definition| definition.name.clone())
            .collect()
    };
    assert_eq!(tools_for(0), vec!["read_file", "tool_search"]);
    assert_eq!(tools_for(1), vec!["fetch", "read_file", "tool_search"]);
    assert_eq!(tools_for(2), vec!["fetch", "read_file", "tool_search"]);

    let search_result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                ..
            } if name == "tool_search" => Some(text_of(content)),
            _ => None,
        })
        .expect("tool_search result present in second request");
    assert!(search_result.contains("matched groups: web"));
    assert!(search_result.contains("newly activated tools: fetch"));
}

#[test]
fn tool_search_tool_constructed_directly() {
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![ToolGroup::new("web", "browse the web", ["fetch"], false)],
    );
    let search = ToolSearchTool::new(toolkit);
    let result = block_on(search.execute(json!({"query": "web"}), tool_context("tool_search")));
    assert!(!result.is_error);
    assert!(text_of(&result.content).contains("matched groups: web"));
}
