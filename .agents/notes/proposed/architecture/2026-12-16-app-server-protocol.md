# Agent Note: JSON-RPC app-server protocol

Status: proposed

## Problem

Loom has no protocol boundary: the only JSON-RPC implementation in the tree is
the MCP client, and the coding agent is a REPL that renders `AgentEvent`s in
process. A frontend (TUI, desktop, web shell) cannot drive a loom session,
observe streaming thinking/text/tool events, answer permission approvals, or
resume after disconnect. The v2 baseline deferred a runtime-first protocol
boundary; this note defines it. It builds on the structured errors from
[Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md), the media
and attachment contract from
[Multimodal media contract](2026-12-16-multimodal-media-contract.md), and the
framework baseline in
[Loom harness v2 architecture](../../implemented/architecture/2026-12-16-loom-harness-v2.md).

## Proposal

### Crate split

- **`loom-protocol`**: wire-only layer — JSON-RPC 2.0 envelope, LF-only line
  codec, method names, error codes and all params/result/event serde types.
  No domain-crate dependencies (serde/serde_json/thiserror only; optional tokio
  behind an `io` feature). Wire fields are **snake_case** throughout, matching
  core serde output so core types (`Message`, `ContentBlock`, `LoomError`) can
  be embedded without duplicate DTOs.
- **`loom-app-server`**: host library — session registry, request dispatch,
  translation of core events to protocol events, permission-broker bridge,
  attachment/blob plumbing, `session/event` emission. It does not depend on
  `loom-coding-agent`.
- **Reference binary**: `loom --app-server` in `loom-coding-agent` (which
  depends on `loom-app-server`), reusing the existing config, session, tools,
  permissions and compaction. One workspace per process (`--workspace <dir>` or
  cwd); shares `.loom/sessions` (`FileSessionStore`) and layered TOML config
  with the REPL so sessions are mutually resumable. `session/create { model? }`
  uses the config-resolved model when omitted and validates explicit models
  against the catalog.

### Transport and framing

- Strict JSON-RPC 2.0 over stdin/stdout with the `"jsonrpc":"2.0"` member.
- LF-only line framing: split on `0x0A`, strip only a trailing `\r`. Maximum
  frame size default 4 MiB (configurable; a 512 KiB base64 attachment chunk is
  ~700 KiB).
- Invalid UTF-8/JSON → `-32700 parse error` and keep reading; oversized frame →
  error response then close the connection; blank/whitespace lines skipped;
  batch arrays rejected with `-32600`; unknown notifications ignored; request
  `id` values (number or string) preserved in responses.
- Error codes: standard `-32700/-32600/-32601/-32602/-32603` plus domain
  `-32001 not_initialized`, `-32002 session_not_found`, `-32003 invalid_state`,
  `-32004 cancelled`, `-32005 timed_out`, `-32006 unsupported_media`,
  `-32007 attachment_error`, `-32008 storage_error`; `error.data` is the
  structured `ErrorInfo`. Runtime agent/model/tool failures are events, not
  JSON-RPC error responses.

### Handshake

`initialize` must be the first request (anything earlier returns
`-32001 not_initialized`). Params `{ client_info: { name, version },
protocol_version: u32, capabilities? }`; result `{ server_info: { name,
version }, protocol_version: 1, capabilities: { attachments, streaming,
media, steering, compaction_events, retry_events } }`. A mismatched version
returns `invalid_request` with `details.supported_protocol_versions: [1]`;
a duplicate `initialize` returns `invalid_state`; absent capability fields mean
false.

### Session events

One server notification method, `session/event`, with params
`{ session_id, seq, event_id, timestamp, event: { type, ... } }`. The
protocol owns a `SessionEvent` enum (decoupled from core `AgentEvent` but with
core emitting the missing facts). Event types, snake_case:

- lifecycle: `agent_start`, `agent_end { reason }`
- turn: `turn_start { turn_id, index }`, `turn_end { turn_id, index, usage?, stop_reason? }`
- message: `message_start { message_id, role, turn_id }`,
  `message_delta { message_id, delta }`, `message_end { message_id, message }`
- tools: `tool_start { tool_call_id, tool_name, arguments }`,
  `tool_update { tool_call_id, tool_name, update }`,
  `tool_end { tool_call_id, tool_name, result, is_error, error?, duration_ms?, truncated? }`
- interactions: `interaction_pending { interaction }`,
  `interaction_resolved { interaction_id, resolution }`
- retry: `retry_start { attempt, delay_ms, reason, status_code?, provider_code? }`,
  `retry_end { attempt, outcome: succeeded | exhausted | cancelled }`
- compaction: `compaction_start { trigger }`,
  `compaction_end { trigger, outcome: compacted | skipped | failed, error? }`
- failure: `error { error, turn_id? }`

Deltas are block-indexed: `text_delta { index, delta }`,
`thinking_delta { index, delta }`, `thinking_signature_delta { index, delta }`,
`tool_call_start { index, id, name }`, `tool_call_args_delta { index, delta }`,
`block_end { index }`. Core `MessageDelta` is updated to the same shape plus
`SignatureDelta`. `turn_id` and `message_id` are protocol-level UUIDs (not
stored in core `Message`); `usage` appears on assistant `message_end` and
`turn_end`; `tool_update` (`stdout_delta` / `stderr_delta` / `progress`) is
transient and never persisted or replayed; compaction trigger includes
`manual`.

### Resume, replay and snapshots

- Per-process in-memory event journal, `log_epoch` and per-session monotonic
  `seq`. Subscribe/resume with `{ after_seq, log_epoch }` replays missing
  events when the epoch matches and the sequence is contiguous; a gap or stale
  epoch yields a fresh snapshot and a new epoch.
- The JSONL session log remains the single source of truth for transcripts; no
  second durable event journal is written.
- Snapshot: `{ session_id, log_epoch, seq, status: idle | running,
  active_turn?, messages, pending_interactions, model? }`, where `messages` is
  the projected model-visible transcript (system-free, post-compaction).

### Methods

Minimal set: `initialize`, `session/create { model? }`, `session/load`,
`session/subscribe`, `session/resume`, `session/prompt { session_id, content:
[{ type: "text", text } | { type: "attachment", ref }], streaming_behavior:
"steer" | "follow_up" }`, `session/cancel`, `session/compact`,
`interaction/resolve`, `attachment/begin`, `attachment/chunk`,
`attachment/commit`, `attachment/abort`, `artifact/read`, plus `session/event`
notifications. Model/mode/plan/fork/slash-command control methods are deferred.

### Concurrency and cancel semantics

- Multiple sessions may be active per connection; one active turn per session;
  mutating requests for a session are serialized by a per-session lock while
  other requests are handled concurrently.
- A prompt received while a turn is running uses `streaming_behavior`: `steer`
  injects into the steering queue, `follow_up` queues the next user message.
- `session/cancel` returns an acknowledgement `{ status: "cancelling" |
  "no_active_turn" }` immediately; terminal state is authoritative via the
  `turn_end` event (reason cancelled).

### Approvals

- Pending interactions are a persisted, projected queue; clients call
  `interaction/resolve { interaction_id, resolution }` reusing core
  `InteractionResolution` (`Approved | Denied | Answered`). Result
  `{ interaction_id, status: "resolved" | "already_resolved" | "unknown" }` is
  idempotent and never a JSON-RPC error.
- No automatic timeout for tool approvals. Snapshot includes
  `pending_interactions`; changes emit `interaction_pending` and
  `interaction_resolved`.
- On cancel or a turn ending in error/cancel, pending interactions are
  persisted as `Denied { reason: "cancelled" }` and resolved events emitted. On
  load/resume, stale pending interactions persisted by a previous process are
  resolved as `Denied { reason: "session resumed after interruption" }` before
  the snapshot is returned (no historical events replayed).

### Backpressure

Each connection has a bounded outbound queue (default 1024 events); when full,
the session event producer is backpressured rather than dropping events.
High-frequency tool updates are coalesced on the producer side (Bash output in
~30 ms windows).

## Alternatives considered

**ZCode V4 snapshot/delta row-projection state machine.** Topic subscriptions
with snapshot/delta frames and a closed set of row/state patch operations are a
heavy frontend state machine with no loom client yet attached. Ordered events
with `seq` plus snapshot replay give the same reconnect guarantees with a
fraction of the surface.

**ZCode envelope without `jsonrpc` or pi's custom `{id?,type}` RPC lines.**
Both are JSON-RPC-shaped but non-standard, so standard tooling, error codes and
JSON-RPC clients do not apply. Strict JSON-RPC 2.0 with domain codes in
`error.data` keeps interoperability while preserving a business fault channel.

**Reverse-RPC approval requests (ZCode legacy).** A server→client request dies
with the connection or process; approvals are volatile. Projecting the pending
queue from session state and resolving via a client request is reconnect-safe
and matches loom's persisted `PendingInteraction` / `InteractionResolved`
entries.

**Durable separate event journal.** A second append-only stream beside the
JSONL session log creates two sources of truth for what happened. An
in-memory journal plus `log_epoch` and snapshot fallback is sufficient for the
one-process stdio model; the session log stays the transcript truth.

**camelCase wire with duplicate DTOs.** ZCode-style camelCase requires a second
set of message/content/error types and a lossy translation layer. snake_case
matches core serde output and lets protocol types embed core types directly.

**One process per session / workspace switching at runtime.** A frontend
managing several sessions would spawn and track many processes and cannot
follow a session across workspaces. One connection with a session registry over
a single workspace is simpler; multi-workspace routing stays deferred.

## Acceptance criteria

- `loom-protocol` types round-trip the documented envelope, params, results and
  every `SessionEvent` variant as snake_case JSON; the LF codec enforces frame
  limits and the documented malformed-input behaviors with unit tests.
- `initialize` handshake enforces ordering, version and duplicate rules.
- `loom-app-server` drives `ScriptedProvider`-backed sessions over in-memory
  pipes: prompt → streamed thinking/text/tool events, tool approval via
  `interaction/resolve`, cancel, replay from `after_seq`, snapshot fallback on
  stale epoch, attachment upload and `artifact/read`.
- `loom --app-server` starts a stdio server on a workspace and shares sessions
  with the REPL store.
- Stale pending interactions are cleared on load/resume; pending interactions
  resolve as denied on cancel/error.
- Bounded outbound queue applies backpressure without dropping events.
- `loom-core` stays free of I/O and protocol types; `loom-protocol` has no
  domain-crate dependencies; `loom-app-server` does not depend on
  `loom-coding-agent`.

## Risks

- stdio is single-client: two frontends cannot attach to the same server
  process; multi-client transport is out of scope.
- No mid-stream stream recovery: a provider failure after partial output ends
  the turn with an error event.
- Snapshot replay is process-scoped; after a process restart only a snapshot is
  available, not the exact historical delta stream.
- Session-mutating requests are serialized per session, so a very slow
  permission wait blocks that session's mutations until resolved or cancelled.
- Coalescing tool updates delays fine-grained stdout visibility by up to the
  coalescing window.
- New crates add files subject to the 1000-line Rust ratchet; protocol and host
  modules will need early splitting.
