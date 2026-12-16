mod common;

use std::sync::{Arc, Mutex};

use common::{MockTransport, initialize_result};
use loom_core::{
    CancellationToken, ContentBlock, ExecutionMode, LoomError, Tool, ToolContext, ToolResult,
};
use loom_mcp::{McpClient, McpTool, McpToolAdapter, adapt_tools, select_tools};
use serde_json::{Value, json};

fn tool(name: &str, description: Option<&str>, schema: Value) -> McpTool {
    McpTool {
        name: name.to_string(),
        description: description.map(str::to_string),
        input_schema: schema,
    }
}

async fn mock_client(calls: Arc<Mutex<Vec<(String, Value)>>>) -> Arc<McpClient> {
    let transport = Arc::new(MockTransport::new(move |method, params| match method {
        "initialize" => Ok(initialize_result("mock", "0.1.0")),
        "tools/call" => {
            calls.lock().unwrap().push((
                params["name"].as_str().unwrap().to_string(),
                params["arguments"].clone(),
            ));
            if params["name"] == "fails" {
                Err(LoomError::Tool("mcp error -32000: failure".into()))
            } else {
                Ok(json!({
                    "content": [{"type": "text", "text": "result from server"}],
                    "isError": false
                }))
            }
        }
        other => panic!("unexpected method {other}"),
    }));
    Arc::new(McpClient::from_transport(transport).await.unwrap())
}

fn ctx() -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: "adapter".into(),
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn metadata_forwarding_and_prefix() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let client = mock_client(calls.clone()).await;
    let schema = json!({"type": "object", "properties": {"q": {"type": "string"}}});

    let adapter = McpToolAdapter::new(
        client.clone(),
        tool("search", Some("Search docs"), schema.clone()),
    );
    assert_eq!(adapter.name(), "search");
    assert_eq!(adapter.description(), "Search docs");
    assert_eq!(adapter.parameters(), schema);
    assert_eq!(adapter.execution_mode(), ExecutionMode::Sequential);

    let prefixed = McpToolAdapter::new(
        client.clone(),
        tool("search", Some("Search docs"), schema.clone()),
    )
    .with_name_prefix("srv__");
    assert_eq!(prefixed.name(), "srv__search");
    assert_eq!(prefixed.parameters(), schema);

    let missing = McpToolAdapter::new(client, tool("bare", None, json!({})));
    assert_eq!(missing.description(), "");
    assert_eq!(missing.name(), "bare");
}

#[tokio::test]
async fn execute_forwards_remote_name_and_maps_results() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let client = mock_client(calls.clone()).await;

    let adapter = McpToolAdapter::new(client.clone(), tool("echo", None, json!({})))
        .with_name_prefix("srv__");
    let result = adapter.execute(json!({"text": "hi"}), ctx()).await;
    assert_eq!(
        result,
        ToolResult {
            content: vec![ContentBlock::text("result from server")],
            is_error: false,
        }
    );
    // Prefix applies to the exposed name only; the remote name is unprefixed.
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("echo".to_string(), json!({"text": "hi"}))]
    );

    let failing = McpToolAdapter::new(client, tool("fails", None, json!({})));
    let result = failing.execute(json!({}), ctx()).await;
    assert!(result.is_error);
    assert_eq!(
        result.content,
        vec![ContentBlock::text(
            "mcp tool error: tool error: mcp error -32000: failure"
        )]
    );
}

#[tokio::test]
async fn adapt_and_select_tools() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let client = mock_client(calls).await;
    let tools = vec![
        tool("alpha", Some("A"), json!({})),
        tool("beta", None, json!({"type": "object"})),
        tool("gamma", Some("G"), json!({})),
    ];

    let allow = vec!["gamma".to_string(), "alpha".to_string()];
    let selected = select_tools(tools.clone(), Some(&allow));
    let names: Vec<&str> = selected.iter().map(|t| t.name.as_str()).collect();
    // Allow-list order does not reorder tools; server order is preserved.
    assert_eq!(names, vec!["alpha", "gamma"]);
    assert_eq!(select_tools(tools.clone(), None).len(), 3);

    let adapted = adapt_tools(client, selected);
    let names: Vec<&str> = adapted.iter().map(|t| t.name()).collect();
    assert_eq!(names, vec!["alpha", "gamma"]);
    assert_eq!(adapted[0].description(), "A");
    assert_eq!(adapted[0].parameters(), json!({}));
    assert_eq!(adapted[0].execution_mode(), ExecutionMode::Sequential);
}
