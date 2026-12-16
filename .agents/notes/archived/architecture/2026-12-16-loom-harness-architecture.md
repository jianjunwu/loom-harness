# Agent Note: loom-harness core architecture

Status: implemented
Archived: 2026-12-16

## Problem

`loom-harness` is a reusable Rust agent harness framework: a foundation on which
a pi-style coding agent (cf. ZCode) and a QwenPaw-style personal assistant can
be built. The design space is wide — loop shape, transcript state model,
message format, tool contract, extension mechanism, provider boundary, config,
testing — and the reference projects (pi, AgentScope, ZCode, QwenPaw) make
different trade-offs. Without a durable record of the choices and what they
beat, future agent sessions will re-litigate them. This note records the v1
core architecture that ships on `loom-v1`. The embedded scripting layer is its
own note: [Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md).

## Decision

`loom-harness` ships as a library-first Rust workspace with a pi-style minimal
agent loop, an append-only JSONL tree session store, typed content-block
messages, compile-time trait extension points, and the embedded Lua scripting
layer from the sibling note.

### Positioning

- Five flexibility targets, all shipped: a minimal injectable core, multiple
  embeddable surfaces, event-driven and replayable execution, runtime-loadable
  hot-reloadable extensions, and provider/UI agnosticism.
- Deliverable shape follows AgentScope: core library crates first, with
  frontends kept in-repo. The first frontend is a line-based coding-agent CLI
  (`loom`). A server/app layer (`loom-app`: HTTP/SSE, channels, multi-session)
  is deferred; the core stays embeddable so it can be added later without core
  changes.
- First proving ground: dogfooding a pi-style coding agent in this repository.
  The personal-assistant target is a later validation of the abstraction.

### Workspace layout

The root `Cargo.toml` is a virtual workspace with resolver 3,
`members = ["crates/*"]`, and edition 2024:

- `crates/loom-core` — messages/content blocks, `Tool` trait, agent loop,
  events, `ModelProvider` trait, hooks, cancellation, JSONL-free testing
  helpers. No I/O; dependencies are `serde`, `serde_json`, `schemars`,
  `futures`, `futures-timer`, `async-trait`, `async-stream`, and `thiserror`.
- `crates/loom-providers` — Anthropic Messages and OpenAI-compatible chat
  completions adapters over direct HTTP (`reqwest`, `tokio`), retries, SSE
  decoding, and the model catalog.
- `crates/loom-session` — JSONL tree session store, projection, and context
  compaction.
- `crates/loom-script` — Lua extension layer, feature-gated behind
  `scripting` on `loom-coding-agent`.
- `crates/loom-coding-agent` — library plus `loom` binary: built-in coding
  tools, config, session orchestration, renderer, and line REPL.
- Deferred: `crates/loom-tui`, `crates/loom-app`.

### Core loop and events

- The pi-style minimal loop is `Agent` / `AgentBuilder` / `AgentConfig { model,
  params, max_turns }` / `AgentRun = BoxStream<'static, AgentEvent>` /
  `SteeringQueue`. `Agent::run(context, input, cancel)` is lazy and depends
  only on the streaming `ModelProvider`, the tool list, a `HookRegistry`, and
  the steering queue. It hard-codes no storage, filesystem, or UI.
- `ModelEvent` carries incremental deltas — `TextDelta`, `ThinkingDelta`,
  `ToolCallStart { index, id, name }`, `ToolCallArgsDelta { index, delta }`,
  `BlockEnd { index }` — plus a terminal `Message(Message)` carrying the
  complete assistant message (stop reason, usage) and `Error(LoomError)`. The
  terminal `Message` is the transcript unit; `MessageDelta` mirrors the delta
  variants for `AgentEvent::MessageUpdate`.
- `AgentEvent` is `AgentStart`, `TurnStart { turn }`, `MessageStart {
  message }`, `MessageUpdate { delta }`, `MessageEnd { message }`,
  `ToolExecutionStart`, `ToolExecutionUpdate`, `ToolExecutionEnd { ..,
  result, is_error }`, `TurnEnd { turn }`, `AgentEnd { reason }`, `Error {
  error }`, and `Custom(Value)`. `AgentEndReason` is `Completed`, `Cancelled`,
  `Error`, or `MaxTurns`. Events serialize manually with a `"type"` tag in
  snake_case; `custom` flattens object fields into the event or wraps a
  non-object value under `"value"` so Lua extensions and logs share one wire
  shape.
- Loop semantics: turns are 1-based. Each turn emits `AgentStart` once, then
  `TurnStart`, an empty assistant `MessageStart` placeholder, `MessageUpdate`
  per delta, `MessageEnd` with the complete message, `ToolExecutionStart` and
  `ToolExecutionEnd` per tool call (`ToolExecutionUpdate` is reserved and never
  emitted in v1), `TurnEnd`, and finally `AgentEnd`. The agentic loop continues
  while the last assistant message contains tool calls or steered input
  exists.
- Tool batches run in parallel by default; if any tool found in the assistant
  batch declares `ExecutionMode::Sequential`, the whole batch runs
  sequentially. Results are recorded in assistant source order and appended as
  one `Role::Tool` message. Unknown tools, `before_tool_call` denials, and hook
  errors become error tool results (`"unknown tool: {name}"`, `"tool call
  denied: {reason}"`, `"tool hook error: {e}"`) rather than ending the run;
  `after_tool_call` runs only after normal execution.
- Per-tool timeout: when `Tool::timeout()` is `Some`, the loop races execution
  against `futures_timer::Delay` and a child cancel token. Expiry produces an
  error tool result `"tool timed out after {secs}s"` and the loop continues.
- Cancellation: a dependency-free `CancellationToken` supports parent/child
  tokens (`cancel`, `is_cancelled`, `cancelled()`, `child_token()`). The loop
  races the model stream and tool execution against it and ends with
  `AgentEndReason::Cancelled`. Hook errors in input/context/model/message hooks
  emit `AgentEvent::Error` and end with `AgentEndReason::Error`. `max_turns`
  exhaustion ends with `AgentEndReason::MaxTurns`.
- Steering: user input typed while a turn is running is pushed onto the
  `SteeringQueue` and drained after each turn into separate `Role::User`
  messages (pi's steering/follow-up). Interrupting is a separate cancel
  operation.
- `testing::ScriptedProvider` is a mock provider that replays canned
  `Vec<ModelEvent>` responses and records every `ModelRequest` it receives.

### Messages and system prompt

- Provider-agnostic typed content blocks in `message.rs`: `Text { text }`,
  `Thinking { thinking, signature: Option<String> }`, `ToolCall { id, name,
  arguments }`, `ToolResult { tool_call_id, tool_name: Option<String>, content,
  is_error }`, and `Image { media_type, data }`. `Role` is `System`, `User`,
  `Assistant`, `Tool`. `StopReason` is `EndTurn`, `ToolUse`, `MaxTokens`,
  `StopSequence`, `Cancelled`, `Error`. `Usage` carries input/output tokens and
  optional cache read/creation tokens. `Message { role, content, stop_reason,
  usage }` has constructors `system`, `user`, `assistant`, `assistant_text`,
  and `tool_results`; `ToolResult { content, is_error }` has `text` and `error`
  helpers.
- Each provider adapter formats blocks to its wire format. Following pi, the
  application (the coding agent) builds a sectioned system prompt and stores it
  as a `System` message in the session transcript; the loop has no separate
  `system` field, and `ModelRequest` carries only the message sequence.
  Formatters place the system message where each provider expects it.

### Tool contract

- Object-safe async `Tool` trait: `name`, `description`, `parameters` (JSON
  Schema), `timeout() -> Option<Duration>` (default `None`),
  `execution_mode() -> ExecutionMode` (default `Parallel`), `spec() ->
  ToolSpec`, and `async execute(args, ctx) -> ToolResult`. `ToolSpec` carries
  the metadata; `ToolContext { call_id, tool_name, cancel }` gives tools the
  cancel token; `ToolDefinition` is the provider-facing schema envelope.
- Helpers derive schemas with `schemars`: `schema_for::<T>()` and
  `parse_tool_args::<T>()` (returns an error `ToolResult` on deserialization
  failure rather than crashing the loop).
- `ToolResult` is one-shot content blocks in v1 (no streaming tool output).
- `LoomError` classifies `Provider`, `Tool`, `Session`, `Cancel`, and `Config`
  errors. A non-recoverable model error emits `AgentEvent::Error` and ends the
  turn; tool failures are error tool results, not loop failures.

### Hooks

- `Hook` is an async trait with default no-op methods for `transform_input`,
  `transform_context`, `before_model_call`, `after_model_call`,
  `before_tool_call`, and `after_tool_call`. `before_model_call` and
  `before_tool_call` return `HookDecision::Continue` or `HookDecision::Deny
  (String)`; transforms receive mutable state to rewrite in place.
- `HookRegistry` chains hooks in registration order and stops on the first
  `Deny`.

### Session and compaction

- One JSONL file is one session. Each line is either an entry `{ id,
  parentId?, type, ... }` (with `EntryKind` flattened: `Message { message }`,
  `ModelChange { model, provider? }`, `Compaction { summary, replaces_up_to,
  tokens_before? }`, `Custom { data }`) or an explicit leaf pointer
  `{"type":"leaf","leafId":"..."}`. Entries form a tree via `id`/`parentId`;
  ids are simple UUID v4 strings. The file is append-only: appending writes the
  entry line followed by a new leaf line.
- `SessionStore` is a trait with `FileSessionStore` implementation (`create`,
  `load`, `list`, `append`, `append_from`, `set_leaf`, `fork`); session ids are
  validated before path construction. `fork(entry_id)` verifies the entry,
  moves the leaf to it, and returns the reloaded session — a branch in the
  same file sharing the history prefix.
- `Session { id, entries, leaf }` exposes `path`, `current_path`, `project`,
  `project_at`, and `project_messages`. Projection resolves root→leaf and
  detects cycles, dangling parents, unknown leaf pointers, and bad compaction
  boundaries as `LoomError::Session`. It retains all `System` messages in path
  order, then, if a compaction exists on the path, a `Message::user("[compaction
  summary]\n{summary}")` plus non-system messages strictly after the boundary
  entry (latest compaction wins), skipping `ModelChange` and `Custom` entries.
- Context compaction: `estimate_tokens` estimates chars/4 per message (Text,
  Thinking, ToolCall name+args, nested ToolResult content), and
  `CompactionConfig { context_window, reserve_ratio: 0.2, keep_turns: 2 }`
  drives `needs_compaction` (over `(1 - reserve_ratio) * window`).
  `plan_compaction` / `plan_compaction_forced` treat user messages as turn
  starts, summarize older turns, and keep the last `keep_turns` verbatim.
  `Summarizer` is an async trait; `compact_session` /
  `compact_session_forced` call it and append a `Compaction` entry (never
  truncating history). Offloading large tool outputs to files is deferred.

### Providers, config, and tests

- `ModelRequest { model, messages, tools, params, cancel }`; `ModelParams {
  max_tokens, temperature, thinking }` and `ThinkingConfig { enabled,
  budget_tokens }`. `ModelProvider { name(), stream(ModelRequest) ->
  ModelStream }` is object-safe.
- `loom-providers`: `AnthropicProvider` posts to
  `https://api.anthropic.com/v1/messages` with `x-api-key` and
  `anthropic-version: 2023-06-01`; `from_env` reads `ANTHROPIC_API_KEY`;
  builders `with_base_url`, `with_retry`, `with_client`. `OpenAiProvider` posts
  to `https://api.openai.com/v1/chat/completions` with a Bearer token;
  `from_env` reads `OPENAI_API_KEY`; streaming requests set
  `stream_options.include_usage` and `reasoning_content` deltas map to
  `ThinkingDelta`. `SseDecoder` provides chunk/UTF-8-safe SSE decoding.
  `RetryConfig { max_retries: 3, initial_backoff: 500ms, max_backoff: 30s }`
  retries 429, 5xx, and network errors with exponential backoff, honoring
  integer-seconds `Retry-After`, abortable by cancel. `ModelCatalog::builtin()`
  ships `claude-sonnet-4-5`, `claude-haiku-4-5`, `claude-opus-4-1`, `gpt-4o`,
  `gpt-4o-mini`, and `gpt-4.1` with `insert`/`remove`/`get` overrides. Request
  builders `build_anthropic_request` and `build_openai_request` merge
  consecutive same-role Anthropic messages, place system top-level, skip
  unsigned `Thinking` blocks, and map OpenAI `Tool` role to `role: "tool"`
  messages. Provider tests use wiremock and fixtures, with no live API calls.
- Config in TOML is layered: user `~/.config/loom/config.toml` then project
  `<cwd>/.loom/config.toml`, overlaid field-by-field. `Config { model,
  provider, base_url, params, models: BTreeMap<String, ModelOverride {
  provider, context_window, max_output_tokens }>, compaction:
  Option<CompactionSettings { reserve_ratio, keep_turns }> }`. Secrets come
  from environment variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`);
  `build_provider` constructs the matching adapter and returns
  `LoomError::Config` for unknown providers. `LOOM_MODEL`, `LOOM_PROVIDER`,
  and `LOOM_BASE_URL` override config; `DEFAULT_MODEL` is
  `"claude-sonnet-4-5"`. `ModelCatalog` is built from `builtin()` plus config
  overrides, with fallback 128000 context window / 8192 max output tokens for
  unknown models; provider inference maps `claude*` to anthropic and
  `gpt*`/`o1`/`o3`/`o4`/`chatgpt*` to openai via `resolve_model_with_env` /
  `resolve_model`.

### Coding agent v1

- `loom-coding-agent` is a library plus the `loom` binary. `session.rs`
  provides `CodingSession`: creates sessions under `<workspace>/.loom/sessions/`
  and on a new session appends a deterministic sectioned system prompt
  (Role/Workspace/Tools/Guidelines) as a `System` message plus a
  `ModelChange`. `run_turn(input, cancel, on_event)` auto-compacts when
  projected tokens exceed the threshold using `ProviderSummarizer` (summarizer
  system prompt plus `render_transcript`, collecting `Text` from the terminal
  message), persists the user input entry, streams agent events (persisting
  assistant messages at `MessageEnd` and appending one `Role::Tool` message
  from collected `ToolExecutionEnd` results at `TurnEnd`), drains steered
  inputs into user entries at `TurnEnd`, invokes the callback after
  persistence, and returns the `AgentEndReason`. It also exposes
  `compact(force)`, `switch_model` (explicit model not shadowed by `LOOM_MODEL`;
  persists `ModelChange`; rebuilds the agent; state unchanged on failure),
  `new_session`, `fork`, accessors, and `SteerHandle` over the shared steering
  queue and pending list.
- Built-in tools bound to the workspace root: `read`, `write`, `edit`, `bash`,
  `glob`, `grep`. `read` is line-numbered with offset/limit (default 2000
  lines); `edit` enforces a unique match with optional `replace_all`; `bash`
  runs `sh -c` with an optional `timeout` argument in seconds, kills the child
  on timeout or cancel via `kill_on_drop`, and truncates output at 30k chars;
  `glob` escapes the workspace base and caps at 1000 results; `grep` is a
  recursive regex search skipping `.git`/`target`/`node_modules` with an
  optional glob filter and cap of 200 matches. `write`, `edit`, and `bash`
  declare `Sequential`; `read`, `glob`, and `grep` declare `Parallel`.
- `render.rs` is a plain-text streaming renderer: raw text deltas, `[thinking]
  ` prefix for thinking, `● tool args` (200-char truncation) on tool start,
  `  ✓/✗ output` (2000 chars / 30 lines truncation) on tool end, `error: ...`,
  and `[cancelled]` / `[stopped: max turns]` endings.
- `repl.rs` runs a line REPL on a background stdin thread with `CliArgs` /
  `parse_cli_args` (`--resume <id>`, `-h/--help`, `-V/--version`), slash
  commands `/model [id]`, `/new`, `/sessions`, `/fork <entry-id>`, `/compact`,
  and `/quit`, and a testable `run_repl_with_lines` loop. Unknown slash commands
  fall back to Lua-registered extension commands. While a turn runs, typed
  lines are queued as steering input; `/quit` or Ctrl+C cancels. `main.rs` is
  thin CLI wiring above this, exiting 2 on bad args and 1 on runtime errors.
- Extension integration (feature `scripting`): extension tools are appended
  after built-in tools, extension hooks are added to the agent, Lua commands
  are reachable via `/name`, extension load/runtime errors are printed at
  startup/input/turn boundaries, and a Lua-registered provider serves as the
  model provider when the configured provider name matches. See
  [Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md).
- Model/provider are chosen via config/env. No permission-approval engine
  (hooks only), no sub-agents, no plan mode, no TUI in v1. Scope split: core
  owns the loop, messages/transcript, streaming provider trait, tools, events,
  and cancellation; apps own memory, channels/IM, scheduling, coding tools,
  sandbox, UI, sub-agent topologies, and the MCP client.

## Verification

- `cargo test --workspace` runs offline against `ScriptedProvider` and
  wiremock fixtures, covering `loom-core` loop and contract suites,
  `loom-providers` request mapping, streaming, retries, errors, cancellation,
  SSE decoding, and catalog behavior, `loom-session` entry serde golden lines,
  store, projection, and compaction (including forced), and
  `loom-coding-agent` tools, config, session, REPL, and end-to-end suites.
- `cargo test -p loom-coding-agent --features scripting` runs the feature-gated
  scripting integration tests; `crates/loom-script` has its own extension
  suite. `loom-core` and other crates build and test without `scripting`.
- `cargo clippy --workspace --all-targets -- -D warnings` is clean.
- `python3 tools/verify_agent_notes.py` passes.

## Deferred

- `loom-tui` and `loom-app` (HTTP/SSE, channels, multi-session).
- Tool-output offloading to files.
- pi-style system-prompt section diffing.
- Permission/approval engine, sub-agents, plan mode, and MCP client.
- Virtual models, MCP registration, TUI renderer registration, and an extension
  package manager.
- Non-integer `Retry-After` HTTP-date handling.
- Input-token calibration of the chars/4 token estimate.
- Personal-assistant validation of the framework abstractions.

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

## Consequences

- The library-first split keeps `loom-core` free of I/O and lets consumers
  depend on only what they use, at the cost of five crates to keep in step and
  feature-gated scripting wiring in the coding agent.
- Provider streaming semantics (`ModelEvent`, retries, cancellation) stay owned
  through direct `reqwest` adapters, at the cost of maintaining request
  mapping, SSE decoding, and retry logic ourselves.
- **Default-parallel tool execution** can interleave mutating tools if they do
  not declare `sequential`; built-in tools and extension authors must treat
  `parallel` as an explicit claim.
- **No default timeout** leaves a hung tool unless its spec declares one;
  bash's own `timeout` argument is the escape hatch, and users or extension
  authors can add `ToolSpec.timeout`.
- **System prompt in the transcript** makes sessions self-contained and matches
  pi, but can bloat the session when tools/loadout change; pi-style section
  diffing is deferred and must be implemented carefully if added.
- **chars/4 token estimation** is approximate; mis-estimation can trigger
  compaction too late or too early, mitigated by a conservative reserve ratio
  and a compacted-summary boundary. Provider-usage calibration is deferred.
- **Abstraction risk before consumers exist**: the framework has been validated
  only by dogfooding the coding agent; the deferred personal-assistant build is
  the next check. The v1 scope explicitly excludes permission engines,
  event-sourced sessions, MCP, sub-agents, plan mode, and TUI to resist scope
  creep toward ZCode/AgentScope heaviness.
- **Trusted, unsandboxed execution**: tools, bash, and Lua extensions run with
  the host user's full permissions; there is no approval engine or sandbox.
- Compaction preserves history by appending a `Compaction` entry rather than
  deleting messages, so session files grow and projection depends on the leaf
  path and latest compaction boundary being consistent; corrupted files surface
  as `LoomError::Session` rather than being repaired.
