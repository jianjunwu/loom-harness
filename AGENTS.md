# loom-harness

Library-first Rust agent harness framework serving coding agents and personal
assistants: a pi-style minimal agent loop plus provider-agnostic message, tool,
event, hook, middleware, permission, and context contracts. Core owns the loop
and contracts; apps own persistence, providers, tools, and UI. Reference
consumers are `loom-coding-agent` and `loom-pa`.

The current design baseline is the v2 architecture generation (the workspace
crate version remains `0.1.0`; v2 is not a semver bump).

Read first: [loom-harness v2 architecture](.agents/notes/implemented/architecture/2026-12-16-loom-harness-v2.md), then subsystem notes [Session v2 schema](.agents/notes/implemented/architecture/2026-12-16-session-v2-schema.md), [Compaction and tool context](.agents/notes/implemented/architecture/2026-12-16-compaction-and-tool-context.md), [Permission model](.agents/notes/implemented/architecture/2026-12-16-permission-model.md), [Lua extension v2](.agents/notes/implemented/architecture/2026-12-16-lua-extension-v2.md), [PA contracts and reference](.agents/notes/implemented/architecture/2026-12-16-pa-contracts-and-reference.md), [MCP client](.agents/notes/implemented/feature/2026-12-16-mcp-client.md), [Multimodal media contract](.agents/notes/implemented/architecture/2026-12-16-multimodal-media-contract.md), [Error taxonomy and retry](.agents/notes/implemented/architecture/2026-12-16-error-taxonomy-and-retry.md), [JSON-RPC app-server protocol](.agents/notes/implemented/architecture/2026-12-16-app-server-protocol.md), and [harness completion](.agents/notes/implemented/architecture/2026-12-16-harness-completion.md) (permission rules, user input, context files, MCP wiring, model configuration, structured output, subagent delegation, headless mode, evals, tracing). The user-facing protocol reference is [docs/protocol.md](docs/protocol.md). The archived [loom-harness core architecture](.agents/notes/archived/architecture/2026-12-16-loom-harness-architecture.md) records v1 history.

## Repository layout

```
crates/                Cargo workspace members (crates/*, edition 2024, resolver 3; version 0.1.0)
  loom-core/           Core contracts library; no I/O, light deps only
    src/
      agent.rs         pi-style loop, steering queue, AgentConfig/AgentBuilder, run_structured, tool/permission gating, debug spans
      guard.rs         Panic isolation helpers (catch_unwind wrappers, panic -> Internal LoomError)
      tool_exec.rs     Tool execution: permission gate, timeout/cancel, update stream, panic/output budget, debug span
      retry.rs         RetryConfig, RetryMiddleware, backoff/Retry-After parsing (single retry owner)
      event.rs         AgentEvent, ModelEvent + indexed MessageDelta, RetryStart/End, CompactionStart/End
      message.rs       Role, ContentBlock (Text/Thinking/ToolCall/ToolResult/Media/Hint/Custom), MediaKind, MediaSource, AgentInput, Message, Usage, StopReason, ToolResult (with error)
      prompt.rs        PromptSection, SystemPrompt, PromptDiff
      provider.rs      ModelProvider trait, ModelRequest (request-time system), ModelParams, ThinkingConfig
      hooks.rs         Hook trait (transform_input on AgentInput), HookEvent, HookDecision, HookRegistry
      middleware.rs    Middleware trait + MiddlewareRegistry (model_call/tool_call/compaction/system_prompt)
      permission.rs    PermissionMode, PermissionRequest/Decision/Policy/Broker
      interaction.rs   PendingInteraction, InteractionKind, InteractionResolution, UserInputBroker
      structured.rs    Agent::run_structured schema validation loop (final_answer tool + text fallback, 3 attempts)
      subagent_runtime.rs  SubagentRuntime bounded delegation, ChildAgentRunner, child run result/progress
      subagent.rs      Sub-agent contract types (child sessions, mailbox, events)
      semaphore.rs     Private cancel-aware async semaphore (executor-agnostic)
      tool.rs          Object-safe Tool trait, ToolSpec, ToolContext (+ updates/ToolUpdateSender), ToolDefinition, schema_for
      toolkit.rs       ToolGroup, Toolkit, ToolSearchTool
      output.rs        OutputBudgetConfig, Artifact/ArtifactRef/BlobStore, apply_output_budget
      compaction.rs    CompactionTrigger/Handler, CompactionMiddleware, media token estimates, estimate_request_tokens
      memory.rs        MemoryBackend/MemoryItem/MemoryQuery/MemoryEvent, render_memory_section
      scheduler.rs     Scheduler, TriggerKind, ScheduledTrigger, TriggerEvent
      workspace.rs     Workspace trait, WorkspaceInfo
      cancellation.rs  CancellationToken (parent/child tree, wakers)
      error.rs         Structured LoomError + ErrorKind + ErrorPhase, is_context_overflow
      testing.rs       ScriptedProvider mock for offline tests
    tests/
      agent_loop.rs    Loop behavior: multi-turn, tools, hooks, cancel, steering
      contract.rs      Serde round-trips and trait contracts
      v2_contract.rs, middleware.rs, compaction_middleware.rs, compaction_events.rs, output_budget.rs,
      toolkit.rs, permission.rs, pa_contracts.rs, error_taxonomy.rs, event_protocol.rs,
      media_input.rs, panic_isolation.rs, retry_middleware.rs, tool_streaming.rs,
      structured_output.rs, subagent_runtime.rs
  loom-protocol/       Wire-only JSON-RPC 2.0 app-server protocol (envelope, LF codec, 22 methods incl. model/session control, error codes, params/results, SessionEvent)
  loom-app-server/     App-server host library (dispatch, runtime snapshots, durable journal, event translation, broker bridge, attachments, handlers/control.rs)
  loom-providers/      Anthropic/OpenAI Chat/OpenAI Responses HTTP adapters (single-attempt classified errors, SSE, debug spans), media matrix/capability gating, capability catalog, pricing
  loom-session/        JSONL schema v2 store (create/load/list/append/fork/delete) + migration, projection, compaction v2, context media budget, prompt snapshots, interactions, usage/totals, microcompact, branch summaries
  loom-script/         Lua extension layer v2, behind the `scripting` feature
  loom-coding-agent/   Dogfood CLI (REPL, headless --print, --app-server) and built-in tools (read/write/edit/bash/glob/grep, plan mode, ask_user, delegate)
    src/               config, session/session_build, repl, headless, prompt, context_files, approval, permission, subagent, cost, app_server,
                       mcp/ (config, manager, connect, commands), extensions, artifacts (FileBlobStore), media, compaction, render, tools/
  loom-policy/         Permission rule engine (command/path globs, escape_glob), dangerous-command heuristic, GuardedTool
  loom-resources/      SKILL.md / prompt template discovery with project trust, template render/render_args, SkillTool
  loom-mcp/            MCP client (stdio + streamable HTTP, OAuth token-store trait, request timeouts, progress, tool adapters)
  loom-pa/             Personal-assistant reference implementations + pa_demo example
  loom-evals/          Offline eval scenario runner (`loom-eval` binary) with scripted responses, echo/fail test tools, TOML expectations
evals/                 Shipped eval scenarios (*.toml)
docs/protocol.md       User-facing app-server protocol reference
.agents/notes/         Durable design records (see Agent Notes below)
docs/agents/           Skill-facing workflow docs (issue tracker, triage, domain)
tools/                 new_agent_note.py, verify_agent_notes.py,
                       check_file_size.py, tests/ (gate self-tests)
.github/workflows/     checks.yml (Agent Notes + file-size gates)
```

Still planned (see the architecture note): later `loom-tui`, `loom-app`.

## Toolchain

- Rust workspace: edition 2024, resolver 3, no `rust-toolchain.toml` pin yet.
- Python 3.10+ for `tools/` scripts (CI uses 3.10).
- No system deps; I/O dependencies (HTTP, filesystem, tokio runtime) stay in
  provider/app crates, never in `loom-core`.

## Commands

```sh
cargo build
cargo test                         # all workspace tests
cargo test -p loom-core
cargo test -p loom-protocol
cargo test -p loom-app-server
cargo test --test agent_loop       # loop behavior
cargo test --test contract         # type/serde contracts
cargo test -p loom-coding-agent --features scripting
cargo run -p loom-pa --example pa_demo
cargo run -p loom-coding-agent -- --app-server [--workspace DIR]
cargo run -p loom-coding-agent -- -p "prompt" [--output-format text|json]
cargo run -p loom-evals -- evals/

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

python tools/check_file_size.py        # 1000-line Rust file ratchet
python tools/check_file_size.py --report   # per-file production/test counts
python -m unittest discover -s tools/tests -p 'test_*.py'

python tools/verify_agent_notes.py
python tools/new_agent_note.py proposed architecture my-topic
python tools/verify_agent_notes.py --seal-archive
```

Run only the checks that match the surface you changed.

## CI gates

`.github/workflows/checks.yml` runs two jobs:

- `agent-notes`: `python tools/verify_agent_notes.py` — notes structure,
  required sections, relative links, and frozen archive seals.
- `file-size`: `python tools/check_file_size.py` and the tool self-tests — the
  1000-line Rust file-size ratchet.

## File size

Every `.rs` file under `crates/*/{src,tests,benches,examples}` stays at or
below 1000 non-comment, non-blank lines; comments and blank lines do not
count, inline `#[cfg(test)] mod tests` lines report separately but count
toward the limit. A file already over the limit needs an entry in
`tools/file-size-baseline.json` with `lines`, `owner`, and an `expires`
workspace version; the baseline only ratchets down and the entry must be
removed once the file fits. Split a module rather than extending its baseline.

## Architecture invariants

- `loom-core` stays pure: no filesystem, network, storage, or UI. Persistence,
  providers, apps, and frontends depend on it, not the reverse.
- The loop hard-codes no storage, filesystem, or UI: it runs on an injected
  streaming `ModelProvider`, the tool list/toolkit, hooks, middleware,
  permission policy/broker, and steering.
- The system prompt is assembled at request time: `PromptSection`/`SystemPrompt`
  are built each turn from config sections, `Hook::on_system_prompt`, and the
  system-prompt middleware chain, rendered into `ModelRequest.system`, and never
  stored as `Role::System` transcript messages in v2; `PromptSnapshot` session
  entries record prompt/sections/tools only on change.
- `AgentEvent` is immutable once emitted. `ModelEvent` deltas are
  block-indexed for streaming (including `SignatureDelta`); the terminal
  `ModelEvent::Message(Message)` is the transcript unit. Retry and compaction
  lifecycle events (`RetryStart`/`RetryEnd`, `CompactionStart`/`CompactionEnd`)
  flow through `ModelEvent`/`AgentEvent`, and `AgentEvent::ToolExecutionUpdate`
  is emitted for sequential and parallel tool calls while terminal results
  stay in assistant source order.
- `Tool` stays object-safe. `ToolSpec.timeout` is `Option` with no global
  default; `execution_mode` defaults to `parallel`, and if any call in an
  assistant batch declares `sequential`, the whole batch runs sequentially with
  results recorded in assistant source order. `is_read_only` defaults false and
  `is_concurrency_safe` defaults true; `tool_search` is sequential.
- `LoomError` is a structured struct `{ kind, message, retryable,
  retry_after_ms, http_status, provider_code, phase, details }` in
  `crates/loom-core/src/error.rs` with `ErrorKind` (16 snake_case variants,
  default-retryable RateLimit/Upstream/Network/Timeout) and `ErrorPhase`;
  `is_context_overflow()` checks the explicit kind plus a message heuristic.
  `ToolResult.error: Option<LoomError>` carries structured tool failures.
- Bad tool arguments and timeouts become `is_error` tool results and the loop
  continues; a non-recoverable model error emits `AgentEvent::Error` and ends
  the turn.
- Panics are isolated in `loom-core/src/guard.rs` (`catch_unwind` +
  `AssertUnwindSafe`): a panicking tool becomes an `is_error` result with kind
  `internal` phase `tool` and the loop continues (its `after_tool_call` hook is
  skipped); a panicking hook, middleware or provider emits
  `AgentEvent::Error` with kind `internal` and ends the run with reason `error`.
- `RetryMiddleware` (`crates/loom-core/src/retry.rs`) is the sole retry owner
  around `model_call`, outer to `CompactionMiddleware` and inner to media
  resolution; providers/MCP make a single attempt and classify failures. Retry
  happens only when the first non-metadata event is a retryable error with no
  content emitted; backoff is exponential with ±25% jitter, `retry_after_ms`
  (int/fractional seconds or HTTP-date) is honored without jitter, and
  cancellation during backoff yields `RetryEnd(cancelled)` + cancelled error.
- Media uses one block across core, session, providers and wire:
  `ContentBlock::Media { kind: MediaKind, media_type, source: MediaSource, name }`
  with `MediaSource::{Base64, Url, Artifact(ArtifactRef)}`; legacy `image` JSON
  deserializes and normalizes to it. `AgentInput` carries content blocks into
  `Agent::run`, steering, `Hook::transform_input`, and `CodingSession::run_turn`.
  Core defines `BlobStore` (`put`/`read`) and `ArtifactRef.sha256`;
  `loom-coding-agent::FileBlobStore` stores content-addressed blobs under
  `.loom/blobs/<sha256>`. Providers accept only `Base64`/`Url` (URLs are never
  fetched); coding-agent `MediaMiddleware` resolves `Artifact` via `BlobStore`
  and capability-gates with `validate_request_capabilities` before retry and
  compaction. Unsupported media is a non-retryable `UnsupportedMedia` error,
  never a silent drop or placeholder.
- Cancellation flows through `CancellationToken` into model streams, tools, and
  approval requests; cancel ends with `agent_end` reason=cancelled.
- Core has two extension layers: `Hook` (intercept/transform plus
  notification-only `HookEvent`, including `on_system_prompt`) and `Middleware`
  (onion chain at `model_call`, `tool_call`, `compaction`, `system_prompt`).
  Hooks run in registration order; use middleware for wrapping.
- Tool execution goes through one fail-closed permission point: hook
  `before_tool_call` → `PermissionPolicy` → `PermissionBroker`. `Ask` without a
  broker (or a broker returning `Ask`/failing) is denied. The coding agent's
  `permission_mode` config defaults to `bypass` when omitted for backward
  compatibility; configured values must be builtin modes.
- The JSONL session log is the source of truth. Schema v2 entries migrate v1
  `System` messages to `PromptSnapshot` at load; projection is System-free;
  compaction only changes the model-visible chain, using inclusive
  `first_kept_entry_id` in v2 (legacy `replaces_up_to` is exclusive).
- Compaction is split: algorithms live in `loom-session`, the trigger and
  overflow-retry loop live in core `CompactionMiddleware`, and the app supplies
  a `CompactionHandler`; overflow errors are classified via
  `LoomError::is_context_overflow` (`ErrorKind::ContextOverflow` plus message
  heuristics). Triggers are `Threshold`, `Overflow`, and `Manual`; the
  middleware emits `CompactionStart`/`CompactionEnd` with outcomes
  `Compacted`/`Skipped`/`Failed`.
- Coding-agent `CodingSession::run_turn` applies request-time microcompaction
  (`loom_session::MicroCompactionConfig` defaults keep 2 turns and truncate
  tool-result text over 2000 chars with `\n[truncated]`), the media budget,
  and prompt snapshot recording before the model call; microcompaction is
  request-only and never persisted. `fork_with_summary` computes a branch
  summary over the abandoned tail before moving the leaf and appending a
  `BranchSummary` entry.
- Media accounting uses core per-kind token estimates (Image 1200, Audio 2000,
  Video 4000, File 1000); the coding agent caps model-visible context at
  `[media] max_context_images` (default 5) via `loom_session::limit_context_media`,
  replacing the oldest images with a `[image omitted: ...]` text placeholder in
  the request projection only — raw session entries keep every media block.
- Runtime extension is Lua via `mlua` in `loom-script` behind the `scripting`
  cargo feature; WASM plugin runtimes are ruled out. Scripts are trusted code
  (no sandbox); `manifest.toml` `requires` are gated by
  `ExtensionCapabilities`, and `append_entry` uses a session-backed
  `EntrySink` with a reload-generation stale-write guard.
- Skills are metadata-first (`SKILL.md` frontmatter, body loaded by the `Skill`
  tool); project resources under `.loom/` load only when `trust_project` is
  enabled (trust is monotonic across config layers). Prompt templates support
  whitespace-split positional `$1`/`${N}`/`${N:-default}` args and run as
  `/<name> [args]`; `/init` asks the model to create or update workspace
  `AGENTS.md`.
- Context instruction files are assembled into request-time prompt sections
  by coding-agent `context_files.rs`: `AGENTS.md` from the user resource dir
  then workspace ancestors outermost to innermost (combined 32 KiB cap,
  `[context truncated]` marker), nearest `SYSTEM.md` overrides the default
  role/guidelines sections, nearest `APPEND_SYSTEM.md` appends
  `system_append`; `ContextPromptHook` re-reads them every model call and
  symlinks/non-regular files are ignored.
- Tool groups are configured by `[tools] active_groups` (builtin `files`,
  `search`, `shell`, `planning`; omitted means default-active groups; unknown
  names are a config error). `tool_search` activates matching groups for the
  current session only, shared across derived toolkits (`with_tool`).
- MCP lives in `loom-mcp`, not core; adapters default to sequential execution,
  expose a configurable request timeout (default 120 s) as `Tool::timeout()`,
  classify JSON-RPC/transport/HTTP errors, forward `notifications/progress` as
  tool updates, and OAuth token persistence is an app-provided
  `OAuthTokenStore`.
- Coding-agent MCP wiring (`src/mcp/`): user `<config_dir>/mcp.json` is always
  loaded and project `<workspace>/.loom/mcp.json` only when `trust_project`
  (project entries override user by name); entries set exactly one of `command`
  (stdio) or `url` (streamable HTTP) plus optional `disabled`. Tools are named
  `mcp__<server>__<tool>`, each server gets a deferred `mcp:<server>` group
  activated by `tool_search`, and resource-exposing servers add
  `mcp__<server>__read_resource`. The manager connects with a 10 s timeout in
  the background or lazily via `ensure_ready()`; `/mcp
  [list|add|remove|disable|enable|reload]` edits the user `mcp.json`
  atomically, and HTTP OAuth tokens persist in `<config_dir>/mcp-auth.json`.
- Permission rules live in the user config layer only as ordered
  `[[permissions.rules]]` entries (`action`, `tool`, optional `command`/`path`
  globs, `argument_contains`, `reason`); the first matching rule wins, then the
  mode fallback and dangerous-command escalation. REPL `a`/`always` answers
  create an allow rule whose `command`/`path` is literalized with `escape_glob`,
  auto-allow matching calls in the same turn, and persist to the user config
  after the turn.
- User input is a fail-closed broker seam: core defines `UserInputBroker` and
  `PendingInteraction::user_input`; the `ask_user` tool errors without a
  broker; `ChannelUserInputBroker` persists the pending/resolved interaction
  like approvals, and app-server's `ProtocolPermissionBroker` serves both
  permission and user-input requests over `interaction_pending` /
  `interaction/resolve`.
- Model configuration is layered: `[providers.<name>]` defines custom backends
  with `kind` `anthropic`, `openai`, `openai-compatible`, or
  `openai-responses`, optional `base_url`, `api_key_env`, `prompt_cache`, and
  model capability/pricing entries that join the catalog; `[models.<id>]`
  overrides built-ins. `thinking` levels map `off`/`low` (1024)/`medium`
  (4096)/`high` (8192) and clamp the budget below `max_tokens`; prompt caching
  for Anthropic follows explicit `prompt_cache` (provider then top-level
  config) and otherwise the model's catalog `prompt_caching` capability; OpenAI
  kinds do not consume the flag. `/cost` and app-server snapshot `usage` price
  `loom_session::usage_totals` via catalog pricing.
- Structured output is opt-in through `ModelParams.response_schema` and
  `Agent::run_structured<T>`: the schema is sent natively where supported
  (OpenAI Chat `response_format`, OpenAI Responses `text.format`) and ignored
  by Anthropic, while a derived agent always adds the schema-carrying
  `final_answer` tool as fallback; validation retries up to 3 attempts total
  with schema feedback, accepting a `final_answer` call or parseable assistant
  text (raw JSON, fenced ```json, or first `{` to last `}`).
- App-server protocol invariants: strict JSON-RPC 2.0 with snake_case fields
  over LF-only line framing (4 MiB default frame limit, no batches); domain
  error codes `-32001..-32008` with `error.data = LoomError`; runtime failures
  travel as `session/event` notifications (`{session_id, seq, event_id,
  timestamp, event}`, monotonic per-session `seq`, in-memory journal +
  `log_epoch` + snapshot fallback) — never as JSON-RPC error responses.
  `loom-protocol` depends only on `loom-core` contracts (+ serde/thiserror and
  optional tokio `io`); `loom-app-server` depends on core/protocol/session, not
  on the coding agent.
- App-server control methods (`model/list`, `session/list`, `session/set_model`,
  `session/set_permission_mode`, `session/fork`, `session/plan`,
  `session/set_name`, `session/delete`) go through default `SessionBackend`
  hooks and require an idle session for mutations; `initialize` capabilities
  advertise `methods` (all 22 methods) and `durable_journal`, and snapshots
  carry `usage: Option<SessionUsageSummary>` refreshed from the backend.
- App-server durable journal is opt-in via `ServerConfig::with_journal_dir`
  (`<dir>/<session_id>.jsonl` + `<session_id>.epoch`, bounded by
  `max_journal_events` with atomic rewrite, malformed tail truncated and
  rewritten); `session/subscribe`/`session/resume` replay only when
  `log_epoch` matches and the journal covers `after_seq+1` contiguously,
  otherwise return a fresh snapshot with `replayed: false`. The reference CLI
  `--app-server` enables the journal under `.loom/sessions/journal` together
  with the file session store and model catalog.
- Headless `--print`/`-p` runs one turn with fail-closed approvals, defaults to
  `--output-format text`, emits one `SessionEventParams` JSON line per event in
  `json` mode, resumes an existing session via `--session`, and exits 0 only on
  `completed` (1 for runtime/config/other end reasons, 2 for CLI usage
  errors); it cannot be combined with `--app-server` or `--resume`.
- Subagent delegation is single-level: core `SubagentRuntime` bounds
  concurrency (`SubagentLimits` default 4 concurrent, 20 max turns, cancel-aware
  semaphore) around `ChildSessionLauncher` + `ChildAgentRunner`; the
  coding-agent `delegate` tool creates a fresh persisted child session
  (`subagent`-namespaced custom entry) with only read/write/edit/bash/glob/grep,
  no middleware or toolkit groups, and bypass mode plus the parent's user
  permission rules. Optional `worktree: true` runs the child in a detached git
  worktree at `.loom/worktrees/<child_session_id>` and appends a 4 KiB-capped
  `git diff --stat` summary; child sessions cannot delegate further.
- Libraries only emit `tracing` debug spans (`agent.run`, `agent.turn`,
  `model.call`, `tool.call`, `provider.request`); hosts install any
  subscriber or exporter. `loom-evals` scenarios under `evals/` run offline
  through `ScriptedProvider` and built-in `echo`/`fail` tools with TOML
  expectations (`final_text_equals`, `final_text_contains`, `tool_calls`,
  `tool_error_count`, `request_count`, `end_reason`).
- App-server approvals are persisted pending interactions, not reverse-RPC:
  the broker persists `PendingInteraction` before emitting
  `interaction_pending` (persistence failure denies); `interaction/resolve` is
  idempotent (`resolved`/`already_resolved`/`unknown`); cancel/turn-end denies
  pending interactions with reason `"cancelled"`; load/resume resolves stale
  pending interactions from a prior process with reason `"session resumed after
  interruption"` before returning the snapshot.
- Attachments upload in bounded base64 chunks (20 MiB max, 512 KiB decoded per
  chunk, ≤64 chunks, sha256 verified, idempotent begin/chunk) and commit into
  the blob store; every wire `ref` field carries the full `ArtifactRef` object.
- Backpressure never drops events: the connection has one bounded outbound
  queue (default 1024) shared by responses and notifications; the session event
  producer holds its state lock across the awaited enqueue, and the turn task
  stops polling the agent future while awaiting enqueue space.
- PA contracts (`Workspace`, `MemoryBackend`, `Scheduler`, sub-agent minimal
  types/traits) live in core; local reference backends live in `loom-pa`. Plan
  mode is a coding-agent feature built from `CodingPermissionPolicy`,
  `enter_plan_mode`/`exit_plan_mode`, and a persisted `.loom/plans/` file.

## Conventions

- Tests first: every fix ships a regression test that fails without it.
- Code, comments, and docs are English.
- Comments state why and the constraint, not what the next line does; durable
  rationale lives in `.agents/notes/`.
- Provider and agent tests are offline: drive the loop with
  `ScriptedProvider`; provider/MCP crates add fixture/wiremock tests, never live
  API calls in CI.
- Config is layered TOML: project `.loom/config.toml` over
  `~/.config/loom/config.toml` (`LOOM_CONFIG_DIR` changes the resource
  directory only, not the config path); secrets come from env vars
  (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or `[providers.<name>].api_key_env`);
  env overrides `LOOM_MODEL`, `LOOM_PROVIDER`, `LOOM_BASE_URL`. Coding-agent
  config includes `model`/`provider`/`base_url`, `[params]`, `thinking`,
  `prompt_cache`, `[models.<id>]`, `[providers.<name>]`, `[permissions]`
  (user layer only), `[retry]`, `[tools]` (`default_timeout_ms`, per-tool
  `timeouts`, `active_groups`), `[media]`, `[subagent]`, `[compaction]`,
  `permission_mode` (user layer only), `trust_project` (user layer only),
  `max_turns`, `output_budget_chars`. MCP servers use `mcp.json` (user
  `<config_dir>/mcp.json` plus trusted project `.loom/mcp.json`); instruction
  files are `AGENTS.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`.
- Commits do not list Claude as collaborator or co-author.

## Testing policy

- Tests are deterministic and offline. `ScriptedProvider` scripts
  `Vec<ModelEvent>` responses and records received `ModelRequest`s; use
  wiremock and tempfile for transport/filesystem tests.
- `crates/loom-core/tests/` covers loop behavior (`agent_loop.rs`),
  contracts (`contract.rs`, `v2_contract.rs`), and the v2 surfaces
  (`middleware.rs`, `compaction_middleware.rs`, `compaction_events.rs`,
  `output_budget.rs`, `toolkit.rs`, `permission.rs`, `pa_contracts.rs`,
  `error_taxonomy.rs`, `event_protocol.rs`, `media_input.rs`,
  `panic_isolation.rs`, `retry_middleware.rs`, `tool_streaming.rs`,
  `structured_output.rs`, `subagent_runtime.rs`).
- Protocol tests: `crates/loom-protocol/tests/wire.rs` (serde round-trips and
  LF codec); `crates/loom-app-server/tests/*` drive `ScriptedProvider`-backed
  sessions over in-memory duplex pipes (handshake, session flow, subscribe/
  resume, steering, approvals, user input, attachments, streaming backpressure,
  control methods, usage summary); coding-agent `app_server_*.rs` cover the
  real `--app-server` entry point.
- Coding-agent tests cover headless CLI/output (`headless.rs`,
  `headless_cli.rs`), permission rules and ask_user (`permission_rules.rs`,
  `ask_user.rs`), context files (`context_files.rs`), MCP wiring
  (`mcp_config.rs`, `mcp_manager.rs`, `mcp_session.rs`), subagent delegation
  (`subagent_delegate.rs`), provider kinds/thinking/cost
  (`custom_providers.rs`, `thinking_cost.rs`, `config_settings.rs`), and the
  REPL/e2e flows.
- Evals: `crates/loom-evals` tests cover scenario parsing and runner
  expectations; `evals/*.toml` are offline scenarios run with
  `cargo run -p loom-evals -- evals/`.
- Feature-gated Lua tests run with
  `cargo test -p loom-coding-agent --features scripting`.
- Prefer the focused test over the full suite while iterating.

## Known pitfalls

- Default-parallel tool execution: any mutating tool must declare
  `ExecutionMode::Sequential` explicitly; `tool_search` mutates shared group
  state and is sequential.
- No default tool timeout: a hung tool stays hung unless its `ToolSpec` sets
  `timeout`.
- Prompt snapshots are change-driven; never store the system prompt in the
  transcript or project `System` messages (v2 projection skips them; a root v1
  `System` entry migrates to a `PromptSnapshot`, mid-transcript reminders become
  `[legacy system]` user messages, and newer schema versions are rejected).
- Compaction boundaries: `first_kept_entry_id` is inclusive while legacy
  `replaces_up_to` is exclusive; prefer the inclusive field when present.
- Permission fail-closed: an `Ask` with no broker, a broker failure/disconnect,
  or a broker returning `Ask` denies the call; coding-agent default
  `permission_mode` is `bypass` when omitted. The dangerous-command heuristic
  is advisory only, not a security boundary, and escalates allow/read-only
  rules to Ask/Deny (explicit deny wins; bypass skips it). `trust_project` and
  `permission_mode` come only from the user config layer, never project config.
- Context-window usage is `Usage::prompt_tokens()` (input plus cache
  read/creation; the OpenAI adapter normalizes its inclusive `prompt_tokens`
  to exclusive input); `latest_usage` resets at compaction and `migrate_entry`
  returns a `Result`.
- Plan mode writes are restricted by lexical path checks to `.loom/plans`;
  resuming starts outside plan mode though an existing plan still appears in
  the system prompt.
- Lua `append_entry` stale-generation callbacks error after reload (the new
  generation is published before scripts execute, so load-time calls succeed);
  extension manifests need matching capability entries (`mode:`, `skill:`,
  `feature:`, `tool:`) or packages are skipped. Resource and extension
  discovery reject symbolic links and fingerprint walks never follow them.
- `CompactionMiddleware` retries overflow only when the first downstream event
  is an error; it never retries after any content was emitted.
  `RetryMiddleware` sees leading `CompactionStart`/`CompactionEnd` metadata
  from an inner compaction pass, buffers it while inspecting the first real
  event, retries a retryable leading error, and discards the failed attempt's
  metadata (only the final attempt's compaction events are forwarded).
- Legacy image compatibility: `{"type":"image","media_type","data"}` JSON is
  accepted by the custom `ContentBlock` deserializer everywhere (including
  nested `ToolResult` content) and normalized to `ContentBlock::Media`; never
  re-introduce an `Image` variant or write the legacy shape.
- Provider tool-result media quirks: Anthropic preserves nested tool-result
  media but splits media out of an error tool result into a following user
  message; OpenAI hoists tool-result media into a trailing user message (using
  the literal `(see attached image)` placeholder when there is no text). Audio
  and video are unsupported in both adapters and return `UnsupportedMedia`.
- `ToolContext.updates` is optional and `emit_update` is best-effort; tool
  updates (`stdout_delta`/`stderr_delta`/`progress`) are transient on the wire
  and never persisted or replayed. Bash coalesces output over ~30 ms windows.
- App-server `tool_end` previews oversized tool text blocks to a 32 KiB
  head+tail (`TOOL_PREVIEW_BYTES`) so a frame stays under the 4 MiB limit; the
  session transcript and artifact store keep the full text, and `truncated` is
  parsed from the output-budget artifact note text.
- `--app-server` reserves stdout for protocol frames only; all diagnostics go
  to stderr, and `--resume` cannot be combined with `--app-server`.
- Blob store has no GC: `.loom/blobs/<sha256>` files persist after session
  deletion; `FileBlobStore` writes through a temp file + rename and only accepts
  64-hex blob ids. Attachment `begin`/`chunk` are idempotent/resumable; commit
  verifies the declared sha256 before storing.
- The 1000-line ratchet counts non-comment lines across `src/` and `tests/`;
  growing a baselined file or shrinking one without lowering the baseline both
  fail the gate.
- Permission rules come only from the user config layer; project
  `.loom/config.toml` cannot define `permissions`, `permission_mode`, or
  `trust_project` (merge preserves the user layer). Always-allow rules from the
  REPL escape glob metacharacters in `command` (bash) and `path` arguments and
  are written to the user config after the turn; they auto-allow matching calls
  in the same turn. First matching rule wins, so an earlier deny rule beats a
  later allow.
- User input is fail-closed: `ask_user` without a broker returns a tool error;
  persistence failure, disconnect, dropped waiter, or a non-answer resolution
  becomes an error, and a stale pending interaction from a prior process is
  denied on load/subscribe/resume with reason
  `"session resumed after interruption"`. `interaction/resolve` searches loaded
  runtimes only.
- Child agents inherit the parent's user permission rules under `bypass` mode,
  use only read/write/edit/bash/glob/grep with no compaction/media/retry
  middleware or toolkit groups, cannot delegate further, and share the
  workspace unless `worktree: true` creates `.loom/worktrees/<child_session_id>`
  (kept on disk after the run). The worktree diff stages with `git add -A` and
  reports `git diff --stat HEAD` truncated past 4000 chars; child cancel,
  max-turns, and errors surface as tool errors.
- Durable journal is opt-in on `ServerConfig` (`with_journal_dir`; the reference
  CLI enables it under `.loom/sessions/journal`): `<session>.jsonl`
  plus `<session>.epoch`; malformed journal lines are treated as a truncated
  tail and rewritten atomically; once persisted events reach
  `max_journal_events` each record rewrites the bounded tail atomically; journal
  write errors are ignored. Replay requires matching `log_epoch` and a
  contiguous journal, otherwise the server returns `replayed: false` with a
  fresh snapshot.
- `session/prompt`, `session/cancel`, and `session/compact` require the session
  to be registered on the connection first (create/load/subscribe/resume);
  set_model/set_permission_mode/fork/plan load on demand, and mutations require
  an idle session. Snapshot `usage` is lifetime branch totals, not the
  context-window usage used for compaction.
- Headless `--print` approvals fail closed (no interactive broker);
  `--output-format` and `--session` require `--print`; `--print` cannot be
  combined with `--app-server` or `--resume`; `--model` and
  `--permission-mode` cannot be combined with `--app-server`, and `--session`
  and `--output-format` require `--print`. Exit 0 only on `completed`, 1 on
  runtime/config or other end reasons, 2 on usage errors.
- Structured output retries schema validation at most 3 attempts total and
  only retries validation failures; Anthropic ignores `response_schema` and
  relies on the `final_answer` tool (or parseable assistant text fallback).
  The tool fallback and text fallback accept raw JSON, fenced ```json blocks,
  or the span from the first `{` to the last `}`.
- Microcompaction is request-only and never persisted: it protects the last
  `keep_turns` user-initiated turns and truncates oversized nested tool-result
  text to `max_tool_result_chars` plus `\n[truncated]`, preserving media
  blocks. Session entries keep the original content.
- MCP project config loads only with `trust_project`; entries must set exactly
  one of `command` or `url` (unknown/disabled servers report status in `/mcp`).
  `/mcp remove` edits only the user file (a project entry may still apply);
  `/mcp disable|enable` writes the user file and copies the effective fallback
  entry when absent. Tools are named `mcp__<server>__<tool>` and server groups
  `mcp:<server>` are deferred until `tool_search` activates them.
- Context instruction files ignore symlinks and non-regular files; the combined
  `AGENTS.md` body is capped at 32 KiB on a char boundary with a
  `[context truncated]` marker, and a present `SYSTEM.md` removes the default
  `role` and `guidelines` sections. Files are re-read on every model call.
- `[providers.<name>].kind` must be `anthropic`, `openai`,
  `openai-compatible` (requires `base_url`), or `openai-responses`; unknown
  kinds fail config loading. `openai-compatible` uses the OpenAI Chat adapter.
  OpenAI Chat maps `response_schema` to `response_format`; OpenAI Responses maps
  it to `text.format`; neither OpenAI kind consumes `prompt_cache`.
- `CLAUDE.md` is a symlink to this file and `.claude` points at `.agents`; edit
  through the real paths.

## Editing these instructions

Keep each rule one line and link to the authoritative file. Update this file
when commands, gates, or invariants change; do not duplicate the architecture
notes here.

## Agent Notes

Durable design records (proposals, decisions, rejected alternatives) live under
`.agents/notes/`. Read `.agents/notes/AGENTS.md` and `.agents/notes/README.md`
before creating or moving one. `.claude` is a symlink to `.agents`; `CLAUDE.md`
is a symlink to this file.

## Agent skills

### Issue tracker

GitHub Issues in this repo's GitHub repository (via the `gh` CLI). See `docs/agents/issue-tracker.md`.

### Triage labels

Default canonical vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout: one `GLOSSARY.md` at the repo root and ADRs in `docs/adr/`. See `docs/agents/domain.md`.
