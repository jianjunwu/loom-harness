# Agent Note: MCP client

Status: implemented

## Problem

Downstream agents need tools served by external Model Context Protocol servers
without putting transport, HTTP, and OAuth concerns into `loom-core`. v1
deferred MCP registration entirely. The v2 architecture adds a standalone MCP
client crate covering the mainstream local and remote transports. This note is
a subsystem record of the
[loom-harness v2 architecture](../architecture/2026-12-16-loom-harness-v2.md).

## Decision

`crates/loom-mcp` ships an independent MCP client (no dependency from
`loom-core`, `loom-session`, or `loom-coding-agent`).

### Transports and protocol

- Protocol version is `"2025-06-18"`. `McpClient::from_transport` performs the
  `initialize` handshake with client info name `loom-mcp` and the crate
  version, empty capabilities, sends `notifications/initialized`, and parses
  server info (`name` defaults to `"unknown"`, optional `version`).
- `StdioTransport` spawns a child process via tokio with piped stdin/stdout,
  stderr to null, and kill-on-drop. Messages are newline-delimited JSON-RPC;
  requests are serialized with a mutex and ignore notifications or responses
  with other ids.
- `HttpTransport` POSTs JSON-RPC with `Content-Type: application/json`,
  `Accept: application/json, text/event-stream`, and
  `MCP-Protocol-Version: 2025-06-18`. It captures the
  `mcp-session-id` response header and propagates it on subsequent requests,
  supports custom headers, applies OAuth bearer authorization, truncates
  non-success HTTP error bodies to 500 characters, and uses a 120-second
  request timeout. If the response content type contains `text/event-stream`,
  it parses `data:` lines until the blank-line delimiter, skips comments and
  non-matching ids, and returns the matching response; otherwise it parses the
  JSON body.
- JSON-RPC errors surface as `mcp error {code}: {message}` with optional data
  truncated to 200 characters and classify as a non-retryable tool-kind
  `LoomError` (`ErrorKind::ToolError`, `provider_code` = server code, details
  with code/data). Transport and HTTP failures classify structurally: HTTP
  401/403 auth, 404 not found, 408/429 timeout/rate limit (with
  `retry_after_ms`), other 4xx invalid request, 5xx upstream retryable; stdio
  pipe/read failures are network retryable, malformed framing is internal.
- Every request is wrapped in a configurable timeout (default
  `DEFAULT_REQUEST_TIMEOUT_MS = 120_000`, `with_request_timeout` on the client
  and `StdioConfig`/`HttpConfig`); a timeout is a retryable timeout-kind
  `LoomError`. `McpToolAdapter::timeout()` exposes the configured duration to
  the agent loop.
- Progress: `Transport::request_with_progress(method, params, Option<ProgressSink>)`
  forwards matching `notifications/progress` messages; `McpToolAdapter`
  attaches a progress token when the `ToolContext` has an update sender and
  emits `{"kind": "progress", "data": params}` updates as
  `AgentEvent::ToolExecutionUpdate`.
- `HttpConfig { url, oauth, headers }` supports `with_oauth` and
  `with_header`; `StdioConfig { command, args, env }` supports `env`.

### OAuth token store

`OAuthTokenStore` is an app-provided async trait (`load`, `save`, `clear`,
keyed by server name; default implementations are no-ops). `OAuthToken` carries
access/refresh tokens, optional expiry, and token type; `OAuthConfig` builds
the `Authorization` header (default scheme `Bearer`, or the token's
`token_type`). No credential persistence backend is chosen inside the crate,
and the browser authorization flow is deferred.

### Tools and adapters

- `McpClient::list_tools()` calls `tools/list` with cursor pagination and
  guards against repeated or empty cursors. `call_tool(name, arguments)` calls
  `tools/call`, returning `McpCallResult { content: Vec<ContentBlock>,
  is_error }`: text items map to `Text`, image items to `Image` (requiring
  data and MIME type), other items become compact JSON text, and missing or
  null content is an empty list.
- `McpTool { name, description: Option<String>, input_schema }` deserializes
  MCP `inputSchema` (default empty object).
- `McpToolAdapter` implements `Tool` over a client and tool: it exposes a
  configurable name (with optional literal `with_name_prefix`) while calling
  the remote name, maps client errors to `ToolResult::error("mcp tool error:
  ...")`, and declares `ExecutionMode::Sequential` because remote tools may
  mutate server state.
- `adapt_tools(client, tools)` builds adapters; `select_tools(tools, allow)`
  filters by optional allowed names preserving server order.

### Not included

No legacy SSE transport, no connection-pool tuning, and no MCP marketplace.
The coding agent does not bundle an MCP configuration surface yet; adapters
plug into any app's tool list. The crate has its own HTTP/tokio dependencies so
`loom-core` stays light.

## Verification

- `crates/loom-mcp/tests/client_mock.rs` covers initialize, tool listing
  pagination, calls, and error mapping against a mock transport.
- `http_transport.rs` (wiremock) covers session-id propagation, SSE response
  parsing, OAuth headers, and HTTP error handling.
- `stdio_transport.rs` covers newline-delimited JSON-RPC over a child process.
- `tool_adapter.rs` covers naming, schema mapping, result conversion, tool
  filtering, and sequential execution metadata. All tests are offline.

## Alternatives considered

**Support legacy HTTP+SSE MCP transports as well.** Rejected: streamable HTTP
plus stdio covers current local and remote mainstream cases without
compatibility baggage; legacy SSE stays out.

**Only stdio transport.** Rejected: remote MCP servers and hosted tool
providers need streamable HTTP with session ids and OAuth; supporting both
from the start avoids a second client design later.

**Put MCP types and transport in `loom-core`.** Rejected: MCP brings HTTP,
process, and auth dependencies; keeping it in a separate crate preserves the
I/O-free core and lets apps opt in.

**Choose a credential storage backend inside the crate.** Rejected: secret
persistence is app-specific; the trait lets hosts plug keychains, files, or
in-memory stores while the client only builds the header.

## Consequences

- Apps get a reusable MCP client and tool adapters without changing core
  contracts; remote tools enter an agent through the same object-safe `Tool`
  surface as built-ins.
- Adapters are sequential by default, trading parallel tool throughput for
  safety against remote state mutation; callers can classify individual tools
  later if needed.
- The client does not manage server lifecycle beyond stdio child kill-on-drop
  or refresh OAuth tokens automatically; those remain host responsibilities.
- Token persistence, browser OAuth, connection pooling, and any MCP config or
  marketplace UX stay deferred.
