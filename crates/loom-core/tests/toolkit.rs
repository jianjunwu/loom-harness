use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::LoomError;
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::testing::ScriptedProvider;
use loom_core::tool::{Tool, ToolContext};
use loom_core::toolkit::{SearchOutcome, ToolGroup, Toolkit};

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

fn definition_names(toolkit: &Toolkit) -> Vec<String> {
    toolkit
        .active_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect()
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
fn grouping_defaults_and_ungrouped_visibility() {
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(TestTool::new("read", "read files")),
        Arc::new(TestTool::new("fetch", "fetch urls")),
        Arc::new(TestTool::new("web_search", "search the web")),
        Arc::new(TestTool::new("edit", "edit files")),
    ];
    let groups = vec![
        ToolGroup::new(
            "web",
            "browse the web",
            ["fetch", "web_search", "missing_tool"],
            true,
        ),
        ToolGroup::new("edit", "modify files", ["edit"], false),
    ];
    let toolkit = Toolkit::new(tools, groups);

    assert_eq!(
        names(&toolkit.all_tools()),
        vec!["read", "fetch", "web_search", "edit", "tool_search"]
    );
    assert_eq!(
        names(&toolkit.active_tools()),
        vec!["read", "fetch", "web_search", "tool_search"]
    );
    assert_eq!(
        definition_names(&toolkit),
        vec!["read", "fetch", "web_search", "tool_search"]
    );
    assert_eq!(toolkit.active_groups(), vec!["web"]);
    assert_eq!(toolkit.groups().len(), 2);
    assert_eq!(toolkit.groups()[0].name, "web");
    assert!(toolkit.is_tool_active("read"));
    assert!(toolkit.is_tool_active("fetch"));
    assert!(toolkit.is_tool_active("tool_search"));
    assert!(!toolkit.is_tool_active("edit"));
    assert!(!toolkit.is_tool_active("missing_tool"));
    assert!(!toolkit.is_tool_active("nope"));
}

#[test]
fn activate_and_deactivate_groups_with_errors() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("read", "read files")),
            Arc::new(TestTool::new("edit", "edit files")),
            Arc::new(TestTool::new("idle", "always on")),
        ],
        vec![ToolGroup::new(
            "files",
            "file access",
            ["read", "edit"],
            false,
        )],
    );
    assert!(!toolkit.is_tool_active("read"));
    assert_eq!(toolkit.activate_group("files"), Ok(true));
    assert_eq!(toolkit.activate_group("files"), Ok(false));
    assert!(toolkit.is_tool_active("read"));
    assert!(toolkit.is_tool_active("edit"));
    assert_eq!(toolkit.active_groups(), vec!["files"]);

    assert_eq!(toolkit.deactivate_group("files"), Ok(true));
    assert_eq!(toolkit.deactivate_group("files"), Ok(false));
    assert!(!toolkit.is_tool_active("read"));
    assert!(toolkit.is_tool_active("idle"));
    assert!(toolkit.is_tool_active("tool_search"));

    assert_eq!(
        toolkit.activate_group("missing"),
        Err(LoomError::config("unknown tool group: missing"))
    );
    assert_eq!(
        toolkit.deactivate_group("missing"),
        Err(LoomError::config("unknown tool group: missing"))
    );
}

#[test]
fn tool_in_multiple_groups_stays_active_while_any_group_is_active() {
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("shared", "shared tool"))],
        vec![
            ToolGroup::new("a", "group a", ["shared"], false),
            ToolGroup::new("b", "group b", ["shared"], false),
        ],
    );
    toolkit.activate_group("a").unwrap();
    assert!(toolkit.is_tool_active("shared"));
    toolkit.activate_group("b").unwrap();
    toolkit.deactivate_group("a").unwrap();
    assert!(toolkit.is_tool_active("shared"));
    toolkit.deactivate_group("b").unwrap();
    assert!(!toolkit.is_tool_active("shared"));
}

#[test]
fn search_and_activate_matches_and_reports_new_tools() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("fetch", "fetch a url")),
            Arc::new(TestTool::new("web_search", "search the web")),
            Arc::new(TestTool::new("read_file", "read a file")),
            Arc::new(TestTool::new("always", "ungrouped helper")),
        ],
        vec![
            ToolGroup::new("web", "browse web pages", ["fetch", "web_search"], false),
            ToolGroup::new("files", "local file access", ["read_file"], false),
        ],
    );

    let blank = toolkit.search_and_activate("   ");
    assert_eq!(
        blank,
        SearchOutcome {
            matched_groups: vec![],
            newly_active_tools: vec![],
        }
    );

    // Case-insensitive group name match.
    let by_name = toolkit.search_and_activate("WEB");
    assert_eq!(by_name.matched_groups, vec!["web"]);
    assert_eq!(by_name.newly_active_tools, vec!["fetch", "web_search"]);
    assert!(toolkit.is_tool_active("fetch"));
    assert!(!toolkit.is_tool_active("read_file"));

    let again = toolkit.search_and_activate("web");
    assert_eq!(again.matched_groups, vec!["web"]);
    assert!(again.newly_active_tools.is_empty());

    // Group description match.
    let by_description = toolkit.search_and_activate("local");
    assert_eq!(by_description.matched_groups, vec!["files"]);
    assert_eq!(by_description.newly_active_tools, vec!["read_file"]);

    // Tool name match (already active group, nothing newly activated).
    let by_tool_name = toolkit.search_and_activate("read_file");
    assert_eq!(by_tool_name.matched_groups, vec!["files"]);
    assert!(by_tool_name.newly_active_tools.is_empty());

    // Tool description match.
    let by_tool_description = toolkit.search_and_activate("url");
    assert_eq!(by_tool_description.matched_groups, vec!["web"]);
    assert!(by_tool_description.newly_active_tools.is_empty());

    let none = toolkit.search_and_activate("zzz");
    assert!(none.matched_groups.is_empty());
    assert!(none.newly_active_tools.is_empty());
}

#[test]
fn groups_metadata_and_tool_search_description_are_deterministic() {
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![
            ToolGroup::new("web", "browse the web", ["fetch", "missing"], false),
            ToolGroup::new("empty", "no tools", Vec::<String>::new(), false),
        ],
    );
    assert_eq!(
        toolkit.groups_metadata(),
        "- web: browse the web (tools: fetch, missing)\n- empty: no tools (tools: )"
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
    let toolkit = Toolkit::new(vec![Arc::new(TestTool::new("echo", "echoes"))], vec![]);
    assert_eq!(names(&toolkit.all_tools()), vec!["echo"]);
    assert_eq!(names(&toolkit.active_tools()), vec!["echo"]);
    assert_eq!(definition_names(&toolkit), vec!["echo"]);
    assert!(!toolkit.is_tool_active("tool_search"));
    assert!(toolkit.groups_metadata().is_empty());
}

#[test]
fn existing_tool_search_tool_is_not_replaced() {
    let toolkit = Toolkit::new(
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
    let toolkit = Toolkit::new(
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
    let toolkit = Toolkit::new(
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
fn agent_inactive_tool_call_yields_unknown_tool_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "fetch", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let fetch = Arc::new(TestTool::new("fetch", "fetch a url"));
    let toolkit = Toolkit::new(
        vec![fetch.clone()],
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
        AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error: true,
            result,
            ..
        } if tool_name == "fetch" && text_of(&result.content) == "unknown tool: fetch"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        }
    )));
    assert_eq!(fetch.calls(), 0);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                is_error,
                ..
            } if name == "fetch" => Some((text_of(content), *is_error)),
            _ => None,
        })
        .expect("unknown tool result present in second request");
    assert_eq!(result.0, "unknown tool: fetch");
    assert!(result.1);
}

#[test]
fn toolkit_takes_precedence_over_plain_tools() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let toolkit = Toolkit::new(
        vec![Arc::new(TestTool::new("fetch", "fetch a url"))],
        vec![],
    );
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(TestTool::new("plain", "plain tool")))
        .toolkit(toolkit)
        .build();

    let _ = block_on(
        agent
            .run(vec![], "go", CancellationToken::new())
            .collect::<Vec<_>>(),
    );
    let tools_for: Vec<String> = provider.requests()[0]
        .tools
        .iter()
        .map(|definition| definition.name.clone())
        .collect();
    assert_eq!(tools_for, vec!["fetch"]);
}

#[test]
fn with_tool_adds_ungrouped_tool_and_preserves_active_groups() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(TestTool::new("always", "always on")),
            Arc::new(TestTool::new("gated", "gated tool")),
        ],
        vec![
            ToolGroup::new("files", "file access", ["gated", "late"], false),
            ToolGroup::new("idle", "never on", ["late"], false),
        ],
    );
    assert_eq!(toolkit.activate_group("files"), Ok(true));
    let late = Arc::new(TestTool::new("late", "late arriving tool"));
    let derived = toolkit.with_tool(late);

    assert_eq!(
        names(&derived.all_tools()),
        vec!["always", "gated", "tool_search", "late"]
    );
    assert_eq!(
        names(&derived.active_tools()),
        vec!["always", "gated", "tool_search", "late"]
    );
    assert_eq!(derived.active_groups(), vec!["files"]);
    assert_eq!(derived.groups(), toolkit.groups());
    assert!(derived.is_tool_active("late"));
    assert!(derived.is_tool_active("gated"));
}
