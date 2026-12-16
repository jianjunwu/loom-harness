use std::fs;

use loom_core::{ContentBlock, LoomError};
use loom_mcp::{McpClient, StdioConfig, StdioTransport, Transport};
use serde_json::json;

const PY_SERVER: &str = r#"
import json
import sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        # Notifications (e.g. notifications/initialized) need no reply.
        continue
    # Emit noise first: a blank line, a notification, and another id.
    sys.stdout.write("\n")
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}}) + "\n")
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": 999, "result": {"stale": True}}) + "\n")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "py-mcp", "version": "0.1.0"}}
    elif method == "tools/list":
        cursor = (msg.get("params") or {}).get("cursor")
        if cursor is None:
            result = {
                "tools": [
                    {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                    {"name": "fail"},
                ],
                "nextCursor": "page-2",
            }
        else:
            result = {"tools": [{"name": "late", "description": "Second page"}]}
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments") or {}
        if name == "echo":
            result = {"content": [{"type": "text", "text": str(args.get("text", ""))}], "isError": False}
        elif name == "fail":
            result = {"content": [{"type": "text", "text": "boom"}], "isError": True}
        elif name == "late":
            result = {"content": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}]}
        else:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "unknown tool"}}) + "\n")
            sys.stdout.flush()
            continue
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#;

#[tokio::test]
async fn stdio_roundtrip_initialize_list_and_call() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mcp_server.py");
    fs::write(&script, PY_SERVER).unwrap();

    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    assert_eq!(client.server_info().name, "py-mcp");
    assert_eq!(client.server_info().version.as_deref(), Some("0.1.0"));

    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["echo", "fail", "late"]);
    assert_eq!(tools[0].description.as_deref(), Some("Echo text"));
    assert_eq!(tools[0].input_schema["type"], "object");
    // Missing inputSchema defaults to an empty object schema.
    assert_eq!(tools[1].input_schema, json!({}));

    let echo = client
        .call_tool("echo", json!({"text": "hi"}))
        .await
        .unwrap();
    assert!(!echo.is_error);
    assert_eq!(echo.content, vec![ContentBlock::text("hi")]);

    let fail = client.call_tool("fail", json!({})).await.unwrap();
    assert!(fail.is_error);
    assert_eq!(fail.content, vec![ContentBlock::text("boom")]);

    let late = client.call_tool("late", json!({})).await.unwrap();
    assert_eq!(
        late.content,
        vec![ContentBlock::Image {
            media_type: "image/png".into(),
            data: "aGk=".into(),
        }]
    );

    let err = client.call_tool("missing", json!({})).await.unwrap_err();
    assert_eq!(
        err,
        LoomError::Tool("mcp error -32602: unknown tool".into())
    );

    drop(client);
    // The temp dir owns the script; dropping the client triggers kill_on_drop.
    drop(dir);
}

#[tokio::test]
async fn stdio_closed_stdout_reports_error() {
    let config = StdioConfig::new("python3", vec!["-c".to_string(), "pass".to_string()]);
    let transport = StdioTransport::connect(config).await.unwrap();
    let err = transport
        .request("initialize", json!({}))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        LoomError::Tool("mcp stdio server closed stdout".into())
    );
}

#[tokio::test]
async fn stdio_propagates_json_rpc_errors() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mcp_server.py");
    fs::write(&script, PY_SERVER).unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let transport = StdioTransport::connect(config).await.unwrap();
    let result = transport.request("resources/list", json!({})).await;
    let err = result.unwrap_err();
    assert_eq!(
        err,
        LoomError::Tool("mcp error -32601: method not found".into())
    );
}

#[tokio::test]
async fn stdio_reports_non_json_stdout_as_error() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("garbage.py");
    fs::write(
        &script,
        "import sys\nsys.stdout.write('not json at all\\n')\nsys.stdout.flush()\n",
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let transport = StdioTransport::connect(config).await.unwrap();
    let err = transport
        .request("initialize", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, LoomError::Tool(ref m) if m.contains("invalid JSON from mcp stdio server")),
        "unexpected error: {err}"
    );
}
