use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_core::{ContentBlock, ErrorKind, ErrorPhase, MediaKind, MediaSource};
use loom_mcp::{McpClient, ProgressSink, StdioConfig, StdioTransport, Transport};
use serde_json::{Value, json};

const PY_SERVER: &str = r#"
import json
import sys
import time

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
        elif name == "progress":
            token = ((msg.get("params") or {}).get("_meta") or {}).get("progressToken")
            # A notification for another token must be ignored by the client.
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": "wrong-token", "progress": 99}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": 1, "total": 2, "message": "half"}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": 2, "total": 2}}) + "\n")
            sys.stdout.flush()
            result = {"content": [{"type": "text", "text": "done"}], "isError": False}
        elif name == "notify":
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {"reason": "test"}}) + "\n")
            sys.stdout.flush()
            result = {"content": [{"type": "text", "text": "notified"}], "isError": False}
        elif name == "sleepy":
            time.sleep(5)
            result = {"content": [{"type": "text", "text": "finally"}], "isError": False}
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

fn write_server(dir: &tempfile::TempDir) -> StdioConfig {
    let script = dir.path().join("mcp_server.py");
    fs::write(&script, PY_SERVER).unwrap();
    StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()])
}

#[tokio::test]
async fn stdio_roundtrip_initialize_list_and_call() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    assert_eq!(
        config.request_timeout,
        Duration::from_millis(loom_mcp::DEFAULT_REQUEST_TIMEOUT_MS)
    );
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
        vec![ContentBlock::media(
            MediaKind::Image,
            "image/png",
            MediaSource::Base64 {
                data: "aGk=".into()
            }
        )]
    );

    let err = client.call_tool("missing", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32602: unknown tool");
    assert_eq!(err.provider_code.as_deref(), Some("-32602"));
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));

    drop(client);
    // The temp dir owns the script; dropping the client triggers kill_on_drop.
    drop(dir);
}

#[tokio::test]
async fn stdio_progress_notifications_forwarded_to_sink() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink: ProgressSink = {
        let seen = seen.clone();
        Arc::new(move |params| seen.lock().unwrap().push(params))
    };
    let result = client
        .call_tool_with_progress("progress", json!({}), Some(sink))
        .await
        .unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("done")]);

    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        2,
        "only matching progress notifications: {seen:?}"
    );
    assert_eq!(seen[0]["progress"], 1);
    assert_eq!(seen[0]["total"], 2);
    assert_eq!(seen[0]["message"], "half");
    assert_eq!(seen[1]["progress"], 2);
    assert!(seen[0]["progressToken"].is_string());
    assert_ne!(seen[0]["progressToken"], "wrong-token");
}

#[tokio::test]
async fn stdio_request_timeout_returns_timeout_without_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir).with_request_timeout(Duration::from_millis(200));
    assert_eq!(config.request_timeout, Duration::from_millis(200));
    let client = McpClient::connect_stdio(config).await.unwrap();
    let started = Instant::now();
    let err = client.call_tool("sleepy", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert!(err.message.contains("timed out"), "{}", err.message);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout should fire promptly, took {:?}",
        started.elapsed()
    );
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_forwards_server_notifications_to_receiver() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let mut notifications = client
        .take_notifications()
        .expect("stdio transport exposes notification stream");
    assert!(
        client.take_notifications().is_none(),
        "notification receiver is handed out once"
    );
    let result = client.call_tool("notify", json!({})).await.unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("notified")]);

    let mut methods = Vec::new();
    loop {
        let notification = tokio::time::timeout(Duration::from_millis(500), notifications.recv())
            .await
            .expect("notification should arrive")
            .expect("notification channel open");
        methods.push(notification.method.clone());
        if notification.method == "notifications/tools/list_changed" {
            assert_eq!(notification.params, json!({"reason": "test"}));
            break;
        }
    }
    assert!(
        methods.contains(&"notifications/tools/list_changed".to_string()),
        "{methods:?}"
    );
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_closed_stdout_reports_network_error() {
    let config = StdioConfig::new("python3", vec!["-c".to_string(), "pass".to_string()]);
    let transport = StdioTransport::connect(config).await.unwrap();
    let err = transport
        .request("initialize", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Network);
    assert!(err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert_eq!(err.message, "mcp stdio server closed stdout");
}

#[tokio::test]
async fn stdio_propagates_json_rpc_errors() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    let transport = StdioTransport::connect(config).await.unwrap();
    let result = transport.request("resources/list", json!({})).await;
    let err = result.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32601: method not found");
    assert_eq!(err.provider_code.as_deref(), Some("-32601"));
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
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(!err.retryable);
    assert!(
        err.message.contains("invalid JSON from mcp stdio server"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn stdio_idle_notifications_arrive_without_an_inflight_request() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("idle.py");
    fs::write(
        &script,
        r#"
import json
import sys
import time

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "idle", "version": "1.0"}}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
    time.sleep(0.05)
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {"reason": "idle"}}) + "\n")
    sys.stdout.flush()
    time.sleep(5)
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let mut notifications = client
        .take_notifications()
        .expect("stdio transport exposes notification stream");
    let notification = tokio::time::timeout(Duration::from_millis(500), notifications.recv())
        .await
        .expect("idle notification should arrive without a request")
        .expect("notification channel open");
    assert_eq!(notification.method, "notifications/tools/list_changed");
    assert_eq!(notification.params, json!({"reason": "idle"}));
    drop(client);
    drop(dir);
}
