# Agent Note: loom-harness core architecture

Status: proposed

## Problem

`loom-harness` starts as an empty Rust scaffold whose aim is to be a reusable
agent harness framework: a foundation on which a pi-style coding agent
(cf. ZCode) and a QwenPaw-style personal assistant can later be built. The
design space is wide — loop shape, transcript state model, message format, tool
contract, extension mechanism, provider boundary, config, testing — and the
reference projects (pi, AgentScope, ZCode, QwenPaw) make different trade-offs.
Without a durable record of the choices and what they beat, future agent
sessions will re-litigate them. This note records the agreed v1 core
architecture. The embedded scripting layer is its own note:
[Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md).

## Proposal

Build `loom-harness` as a library-first Rust workspace with a pi-style minimal
agent loop, an append-only JSONL tree session store, typed content-block
messages, and compile-time trait extension points plus the embedded Lua
scripting layer from the sibling note.

### Positioning

- Five flexibility targets, all required: a minimal injectable core, multiple
  embeddable surfaces, event-driven and replayable execution, runtime-loadable
  hot-reloadable extensions, and provider/UI agnosticism.
- Deliverable shape follows AgentScope: core library crates first, with
  frontends kept in-repo. The first frontend is a line-based coding-agent CLI.
  A server/app layer (`loom-app`: HTTP/SSE, channels, multi-session) is
  deferred; the core must stay embeddable so it can be added later without
  core changes.
- First proving ground: dogfood a pi-style coding agent in this repository. The
  personal-assistant target is a later validation of the abstraction.

### Workspace layout

- `loom-core` — messages/content blocks, `Tool` trait, agent loop, events,
  `ModelProvider` trait, hooks/middleware. No I/O; light dependencies
  (`serde`, `futures`, `thiserror`).
- `loom-providers` — Anthropic Messages and OpenAI-compatible chat completions
  adapters over direct HTTP (`reqwest`, `tokio`).
- `loom-session` — JSONL tree session store and context projection.
- `loom-script` (cargo feature `scripting`) — Lua extension layer.
- `loom-coding-agent` — the dogfood CLI and built-in coding tools.
- Later: `loom-tui`, `loom-app`.

### Core loop and events

- pi-style minimal loop: it depends only on a streaming model function, the
  tool list, and injected callbacks (context transform, request preparation,
  tool hooks, steering/follow-up sources). The loop hard-codes no storage,
  filesystem, or UI. An optional middleware layer sits on the same lifecycle
  points.
- `AgentEvent` is a tagged enum emitted on a stream/channel, immutable once
  emitted: `agent_start`, `turn_start`, `message_start`, `message_update`,
  `message_end`, `tool_execution_start`, `tool_execution_update`,
  `tool_execution_end`, `turn_end`, `agent_end`, `error`, and
  `custom(serde_json::Value)` for extensions.
- `ModelEvent` carries incremental deltas (`TextDelta`, `ThinkingDelta`,
  `ToolCallStart`, `ToolCallArgsDelta`, `BlockEnd`) plus a terminal
  `Message(Message)` carrying the complete assistant message (stop reason,
  usage) and `Error`. The terminal `Message` is the transcript unit; deltas
  exist for streaming UIs.
- Cancellation: a `CancellationToken` interrupts the active model stream or
  tool; the loop ends with `agent_end` reason=cancelled and records the
  interruption.
- Steering: user input typed while a turn is running is queued and injected as
  the next user message after the current turn (pi's steering/follow-up).
  Interrupting is a separate cancel operation.

### Messages and system prompt

- Provider-agnostic typed content blocks: `Text`, `Thinking`, `ToolCall`,
  `ToolResult`, `Image/Data`, …; each provider adapter has a formatter
  translating blocks to its wire format.
- Roles include `System`. Following pi, the application (the coding agent)
  builds a sectioned system prompt and stores it as a `System` message in the
  session transcript; the loop has no separate `system` field, and
  `ModelRequest` carries only the message sequence. Formatters place the
  system message where each provider expects it.

### Tool contract

- Object-safe `Tool` trait: `name`, `description`, `parameters` (JSON Schema
  derived with `schemars` from an args struct), and async
  `execute(args, ctx) -> ToolResult`. Tools receive the cancel token.
- `ToolSpec` metadata:
  - `timeout: Option<Duration>` — no global default. The loop enforces it:
    fires the cancel token, produces an `is_error` tool result ("tool timed
    out after Xs"), and continues the loop. The bash tool exposes an optional
    `timeout` argument.
  - `execution_mode: sequential | parallel` — default `parallel` (pi). If any
    call in an assistant batch declares `sequential`, the whole batch runs
    sequentially. Tool results are recorded in assistant source order.
- `ToolResult` is one-shot content blocks in v1 (no streaming tool output).
  Argument deserialization failure is returned to the model as an error tool
  result rather than crashing the loop.

### Session and compaction

- One JSONL file is one session; entries (`message`, `model_change`,
  `compaction`, `custom`, …) carry `id`/`parentId` forming a tree with a
  recorded leaf pointer. Resume projects root→leaf; `fork(entry_id)` adds a
  branch in the same file, sharing the history prefix. `SessionStore` is a
  trait with a file-backed implementation.
- Context compaction: a pluggable strategy seam plus a session `compaction`
  entry that preserves history. The v1 built-in estimates tokens as chars/4
  plus a conservative margin against the model catalog's context window; when
  over threshold it summarizes via the current provider, appends a compaction
  entry, and keeps the last N turns (threshold and N configurable). Offloading
  large tool outputs to files is deferred.

### Providers, config, errors, tests

- `ModelRequest`: model, messages, tools, optional params (max_tokens,
  temperature, thinking, …), cancel token. `ModelProvider` is an object-safe
  streaming trait returning `Stream<ModelEvent>`. First adapters: Anthropic
  Messages and OpenAI-compatible chat completions, direct HTTP via `reqwest`.
- Retries live in the provider adapters: 429/5xx exponential backoff honoring
  `Retry-After`, configurable and abortable. `LoomError` classifies Provider,
  Tool, Session, Cancel, and Config errors. A non-recoverable model error emits
  `AgentEvent::Error` and ends the turn; tool failures are error tool results,
  not loop failures.
- Config in TOML: project `.loom/config.toml`, falling back to
  `~/.config/loom/config.toml`; secrets come from environment variables
  (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`); custom `base_url` supports
  OpenAI-compatible endpoints. Built-in model catalog (context window, max
  output) with user overrides.
- Tests: a scripted mock `ModelProvider` for loop/hooks/compaction/cancellation
  tests; provider fixture/snapshot and wiremock tests (no live API in CI);
  session JSONL golden tests; coding-agent end-to-end tests driven by the mock
  model.

### Coding agent v1

- Line-based REPL streaming text/thinking/tool calls and truncated results.
- Tools: `read`, `write`, `edit`, `bash`, `glob`, `grep` (bash takes an optional
  `timeout`).
- Slash commands `/model`, `/new`, `/sessions`, `/fork`, `/compact`, `/quit`;
  `--resume <id>`.
- Model/provider chosen via config/env. No permission-approval engine (hooks
  only), no sub-agents, no plan mode, no TUI in v1.
- Scope split: core owns the loop, messages/transcript, streaming provider
  trait, tools, events, and cancellation (thin: persistence, compaction,
  permission/approval hooks). Apps own memory, channels/IM, scheduling, coding
  tools, sandbox, UI, sub-agent topologies, and the MCP client.

### Milestones

1. Workspace scaffold + `loom-core` (types, events, provider/tool traits, loop,
   hooks, cancellation, timeout) + mock-provider tests.
2. `loom-providers` (streaming adapters, retries) + `loom-session` (JSONL tree,
   projection, compaction).
3. `loom-coding-agent` (REPL, six tools, model config).
4. Middleware/hooks polish + `loom-script` (Lua extension layer, reload).
5. Polish: compaction strategy, steering queue, CLI commands, end-to-end mock
   tests.

## Alternatives considered

**AgentScope-style single `Agent` with onion middleware as the core shape.**
Rejected: the baked-in ReAct loop and async-generator onion fit Python better
than Rust; pi's injected-policy loop is more portable and is the stated
flexibility learning target. The middleware *concept* is kept as an optional
layer on the same lifecycle points.

**ZCode-style fully event-sourced session store (append-only session events →
reducers/projections).** Rejected for v1: a huge event-type surface and
recovery complexity for benefits resume/fork/rewind already gets from the JSONL
tree.

**Flat message list snapshotted as session state (AgentScope short-term memory
style).** Rejected: loses natural fork/rewind and compacts history
destructively.

**Complete `Message` only as the stream unit (no delta events).** Rejected:
streaming UIs need incremental text/thinking/tool-args deltas; the terminal
`Message` variant still carries the complete transcript unit.

**Separate `system` field on `ModelRequest` (not stored in the transcript).**
Rejected: diverges from pi, where system prompt sections live in the transcript
and are diffed when the tool/loadout changes; keeping the system prompt in the
transcript makes sessions self-contained.

**Runtime-first daemon with a protocol boundary (pi RPC/server style).**
Deferred, not rejected: the library core must stay embeddable, and a
server/`loom-app` surface comes after the coding agent proves the core.

**Monolithic single crate (or a coarser three-crate split).** Rejected: the
five crates keep the core free of I/O and let consumers depend on only what
they use, with feature gating for scripting.

**Wrapping an external LLM client crate instead of direct HTTP.** Rejected:
provider streaming semantics (`ModelEvent`, retries, cancellation) are central
to the harness; direct `reqwest` adapters keep that seam owned.

**`read_only: bool` for tool concurrency (safe-by-default serial).** Rejected in
favor of pi's explicit `execution_mode: sequential|parallel`, default
`parallel`. Mutating tools must declare `sequential`; the default matches pi's
behavior.

**Global default tool timeout (e.g. 60s).** Rejected: pi has no core timeout and
no default; `ToolSpec.timeout` is `Option` with no global default, while the
loop still enforces per-tool timeouts when declared.

**JSON config (`models.json`) instead of TOML.** Rejected: TOML suits
human-edited layered config (project `.loom/config.toml` → user config).

## Acceptance criteria

- `cargo test` passes for `loom-core` with a scripted mock provider covering:
  multi-turn loop, parallel and sequential tool batches, per-tool timeout,
  cancellation, steering injection, hook invocation, and
  system-prompt-as-transcript-message handling.
- `loom-providers` adapters stream `ModelEvent`s, normalize to the same message
  model, and retry 429/5xx; tested without live APIs.
- `loom-session` round-trips JSONL trees, projects context from a leaf, and
  forks at an arbitrary entry; golden tests cover these.
- The coding agent REPL completes an end-to-end mock-model task using the six
  tools and persists, resumes, and forks a session.
- `python tools/verify_agent_notes.py` passes.

## Risks

- **Default-parallel tool execution** can interleave mutating tools if they do
  not declare `sequential`; docs and built-in tools must treat `parallel` as an
  explicit claim.
- **No default timeout** leaves a hung tool unless its spec declares one; bash's
  own timeout argument is the escape hatch, and users can add timeouts in
  `ToolSpec`.
- **System prompt in the transcript** can bloat the session when tools/loadout
  change; section diffing (pi-style) must be implemented carefully.
- **chars/4 token estimation** is approximate; mis-estimation can trigger
  compaction too late or too early, mitigated by a conservative margin and
  provider usage calibration.
- **Abstraction risk before consumers exist**: the framework could be guessed
  wrong. Mitigated by dogfooding the coding agent in milestone 3 and the
  deferred personal-assistant validation.
- **Scope creep toward ZCode/AgentScope heaviness** (event sourcing, permission
  engines, MCP) — keep v1 items explicitly out as listed.
