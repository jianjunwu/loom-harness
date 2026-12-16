import json
import os
import sys

TOOLS = [
    {
        "name": "echo",
        "description": "Echo text",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {"name": "fail", "description": "Always reports an error", "inputSchema": {"type": "object"}},
]
RESOURCES = [
    {
        "uri": "file:///notes.txt",
        "name": "notes",
        "description": "Demo notes",
        "mimeType": "text/plain",
    }
]

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        continue
    if method == "initialize":
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": "fake-mcp", "version": "0.1.0"},
        }
    elif method == "tools/list":
        result = {"tools": TOOLS}
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments") or {}
        if name == "echo":
            result = {
                "content": [{"type": "text", "text": "echo: " + str(args.get("text", ""))}],
                "isError": False,
            }
        elif name == "fail":
            result = {"content": [{"type": "text", "text": "remote failure"}], "isError": True}
        else:
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32602, "message": "unknown tool"},
            }) + "\n")
            sys.stdout.flush()
            continue
    elif method == "resources/list":
        if os.environ.get("MCP_NO_RESOURCES"):
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32601, "message": "resources not supported"},
            }) + "\n")
            sys.stdout.flush()
            continue
        result = {"resources": RESOURCES}
    elif method == "resources/read":
        uri = (msg.get("params") or {}).get("uri")
        if uri == "file:///notes.txt":
            result = {
                "contents": [
                    {"uri": uri, "mimeType": "text/plain", "text": "resource notes body"}
                ]
            }
        else:
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32002, "message": "resource not found"},
            }) + "\n")
            sys.stdout.flush()
            continue
    else:
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": mid,
            "error": {"code": -32601, "message": "method not found"},
        }) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
