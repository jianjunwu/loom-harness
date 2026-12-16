# Agent Note: Structured errors, panic isolation and single-owner retry

Status: proposed

## Problem

Error handling in the v2 baseline collapses almost everything into six stringly
`LoomError` variants (`Provider`, `Tool`, `Session`, `Cancel`, `Config`,
`ContextOverflow`). Auth failures, rate limits, network faults, malformed
streams and timeouts are indistinguishable except by parsing message text;
provider retries live inside adapters and cover only the send phase; a
panicking tool, hook or provider unwinds the whole run; MCP errors are
unclassified; and the event stream carries no retry, compaction or tool-update
signals. The surrounding design baseline is
[Loom harness v2 architecture](../../implemented/architecture/2026-12-16-loom-harness-v2.md);
media-specific errors are described in
[Multimodal media contract](2026-12-16-multimodal-media-contract.md) and the
wire-level error codes in
[App-server protocol](2026-12-16-app-server-protocol.md).

## Proposal

### Structured error type

Restructure `LoomError` (0.1.0 v2 baseline permits the breaking migration):

```rust
pub struct LoomError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub http_status: Option<u16>,
    pub provider_code: Option<String>,
    pub phase: Option<ErrorPhase>,
    pub details: Option<serde_json::Value>,
}
```

- `ErrorKind = auth | permission | invalid_request | not_found | rate_limit |
  upstream | network | timeout | context_overflow | unsupported_media |
  tool_error | tool_timeout | cancelled | config | session | internal`.
- `ErrorPhase = setup | transport | stream | tool | hook | middleware |
  compaction | session | protocol | unknown`.
- `is_context_overflow()` keeps the explicit `ContextOverflow` kind and retains
  the adapter-boundary message heuristic as a fallback classifier.
- Existing constructor shims (`provider`, `tool`, `session`, `config`,
  `context_overflow`, `cancel`) map onto the new fields; the whole workspace is
  migrated.

### Panic isolation

Wrap tool, hook, middleware and provider future polls with
`futures::FutureExt::catch_unwind` + `AssertUnwindSafe` (core stays tokio-free).

- A panicking tool becomes an `is_error` tool result with `internal` kind; the
  loop continues to the next turn.
- A panicking hook, middleware or provider becomes `AgentEvent::Error` with
  `internal` kind and ends the turn.

### Single-owner retry

- New core `RetryMiddleware` at `model_call`, installed outer to
  `CompactionMiddleware`.
- Retries only when the **first** `ModelEvent` is an `Error` with `retryable`
  and no content/delta has been emitted; once any content is emitted the error
  is forwarded and never retried.
- Exponential backoff with jitter (defaults: `max_retries = 3`,
  `initial_backoff_ms = 500`, `max_backoff_ms = 30000`, `jitter = true`);
  honors `retry_after` (integer and fractional seconds, plus HTTP-date);
  backoff sleep is cancellation-aware.
- Emits `ModelEvent::RetryStart { attempt, delay_ms, reason }` and
  `ModelEvent::RetryEnd { attempt, outcome: succeeded | exhausted | cancelled }`,
  mapped to `AgentEvent::RetryStart` / `RetryEnd`.
- Provider adapters drop their internal `send_with_retry` loop: each request is
  attempted once and errors are classified with `retryable`,
  `retry_after_ms`, `http_status`, `provider_code` and `phase`.
- Coding-agent layered TOML gains a `[retry]` section with the defaults above.

### Tool errors, timeouts and streaming updates

- `ToolResult` carries `error: Option<ErrorInfo>` (skipped when `None`); the
  model still sees the text content. Protocol `tool_end` exposes the structured
  error (`tool_timeout`, `tool_error`, `permission`, ...).
- Timeout configuration: coding-agent `[tools] default_timeout_ms` plus
  per-tool overrides; built-in tools follow config and `Bash` keeps its
  argument timeout; MCP adds `request_timeout_ms` (default 120000) exposed via
  `Tool::timeout()` so the loop's existing timeout path applies.
- MCP error classification: JSON-RPC protocol/tool errors → `tool_error`
  non-retryable; transport and timeout failures → `network`, `timeout`, or
  `tool_timeout`.
- `ToolContext` gains an update emitter (`emit_update`); `AgentEvent::ToolExecutionUpdate`
  is actually emitted by the loop. Bash streams stdout/stderr deltas and MCP
  progress is mapped. Protocol `tool_update` events are transient (not
  persisted, not replayed); terminal tool output passes through the output
  budget with a head+tail preview (32 KiB each) and
  `truncated { total_bytes, ref }` retrievable via `artifact/read`.

### Compaction lifecycle events

`ModelEvent::CompactionStart/End { trigger, outcome: compacted | skipped | failed, error? }`
mapped to `AgentEvent::CompactionStart` / `CompactionEnd`; `CompactionTrigger`
gains a `manual` variant. Overflow recovery remains the existing one
compact-and-retry attempt in `CompactionMiddleware`.

### Wire error codes

- Standard JSON-RPC: `-32700 parse error`, `-32600 invalid request`,
  `-32601 method not found`, `-32602 invalid params`, `-32603 internal error`.
- Domain codes: `-32001 not_initialized`, `-32002 session_not_found`,
  `-32003 invalid_state`, `-32004 cancelled`, `-32005 timed_out`,
  `-32006 unsupported_media`, `-32007 attachment_error`, `-32008 storage_error`.
- `error.data = ErrorInfo`. Runtime agent/model/tool failures travel as session
  events (`error`, `tool_end`), not as JSON-RPC error responses.

## Alternatives considered

**Keep the six stringly variants and wrap at the protocol boundary.** The core
library would keep its untyped errors while every adapter and consumer
re-classified strings, duplicating heuristics and making retry decisions depend
on message text. Restructuring once at the source gives one taxonomy for core
events, session persistence and the wire.

**Two-layer retries (provider adapter plus agent middleware), as in pi.**
Independent retry budgets compound (e.g. 3 × 3 attempts) and make backoff,
cancellation and event reporting impossible to reason about. One owner in core
middleware keeps classification in adapters and policy in one place.

**Safe-anchor mid-stream resume, as in ZCode.** Resuming a partially emitted
model stream requires provider-specific anchors and risks duplicating partial
output. This phase explicitly refuses to retry after any content is emitted;
mid-stream recovery stays deferred.

**Panic = abort the process.** A single buggy tool taking down the whole agent
process is unacceptable for a long-lived app-server. Isolating panics per tool
call converts a crash into a visible error result.

**Per-tool retry inside the loop.** Retrying tool executions generically can
duplicate side effects (writes, shell commands). Tool failures become error
results; only model calls with zero emitted content are retried automatically.

## Acceptance criteria

- `LoomError` carries the structured fields; every crate compiles against it;
  `ErrorKind` and `ErrorPhase` round-trip as snake_case JSON.
- A panicking tool yields an error `ToolResult` with `internal` kind and the run
  continues; a panicking hook/provider yields `AgentEvent::Error` and ends the
  turn. Regression tests cover both.
- `RetryMiddleware` retries a first-event retryable error up to the configured
  budget with `RetryStart/RetryEnd` events, honors `retry_after` formats, stops
  on cancellation, and never retries after a delta event.
- Provider adapters make a single attempt per stream call and populate
  structured classification fields; the coding-agent `[retry]`, `[tools]` and
  `[mcp]` configuration knobs are wired and tested.
- MCP tool errors and timeouts surface as distinct kinds and honor the configured
  request timeout.
- Tool updates flow through `ToolContext` → `AgentEvent::ToolExecutionUpdate`;
  Bash streams output deltas while running.
- Compaction emits start/end events for threshold, overflow and manual triggers.
- Protocol error responses use the documented codes and `error.data` shape.

## Risks

- The workspace-wide `LoomError` migration touches every crate and many tests in
  one change; review must ensure no constructor silently misclassifies a kind.
- String heuristics for overflow remain at the adapter boundary until providers
  expose reliable codes; they can misclassify novel error text.
- Panic catching relies on `UnwindSafe` wrappers; poisoned shared state inside
  a tool is not rolled back and may surface as later errors.
- Removing adapter retries means a custom `ModelProvider` implementation must
  classify errors correctly to be retried at all.
- Coalescing high-frequency tool output (~30 ms windows) trades latency for
  frame volume; slow consumers still exert backpressure up the stream.
- The 1000-line Rust file-size ratchet limits growth in `agent.rs` and core
  tests; new logic must live in new modules.
