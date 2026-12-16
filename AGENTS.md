# loom-harness

Library-first Rust agent harness framework: a pi-style minimal agent loop plus
provider-agnostic message, tool, event, hook, middleware, permission, and
context contracts. `loom-core` owns the loop and contracts; support crates own
extensions, packages, artifacts, compaction, structured output, subagents,
providers, session storage, MCP, protocol, and the app-server host; the
reference CLI is `loom-coding-agent`.

The design baseline is recorded in the
[minimal core redesign](.agents/notes/implemented/architecture/2026-12-16-minimal-core-redesign.md)
and the [loom-harness v2 architecture](.agents/notes/implemented/architecture/2026-12-16-loom-harness-v2.md).

Read next: [Session v2 schema](.agents/notes/implemented/architecture/2026-12-16-session-v2-schema.md),
[Compaction and tool context](.agents/notes/implemented/architecture/2026-12-16-compaction-and-tool-context.md),
[Permission model](.agents/notes/implemented/architecture/2026-12-16-permission-model.md),
[Lua extension v2](.agents/notes/implemented/architecture/2026-12-16-lua-extension-v2.md),
[MCP client](.agents/notes/implemented/feature/2026-12-16-mcp-client.md),
[Multimodal media contract](.agents/notes/implemented/architecture/2026-12-16-multimodal-media-contract.md),
[Error taxonomy and retry](.agents/notes/implemented/architecture/2026-12-16-error-taxonomy-and-retry.md),
[JSON-RPC app-server protocol](.agents/notes/implemented/architecture/2026-12-16-app-server-protocol.md),
and [harness completion](.agents/notes/implemented/architecture/2026-12-16-harness-completion.md)
(permission rules, user input, context files, MCP wiring, model configuration,
subagent delegation, headless mode, evals, tracing). The user-facing protocol
reference is [docs/protocol.md](docs/protocol.md). The archived
[loom-harness core architecture](.agents/notes/archived/architecture/2026-12-16-loom-harness-architecture.md)
records v1 history.

## Repository layout

```
crates/                Cargo workspace members (crates/*, edition 2024, resolver 3; version 0.1.0)
  loom-core/           Minimal loop and contracts library; no I/O, light deps only
    src/
      agent.rs         pi-style loop, steering queue, AgentConfig/AgentBuilder, tool/permission gating, debug spans
      tool.rs          Object-safe Tool trait, ToolSpec, ToolContext (+ updates/ToolUpdateSender), ToolDefinition, schema_for
      tool_validate.rs Tool argument coercion and jsonschema validation (returns structured InvalidRequest errors)
      tool_batch.rs    Private sequential preflight + parallel/sequential execution ordering
      tool_exec.rs     Private single tool execution: timeout/cancel, update stream, panic isolation, debug span
      streaming_json.rs Streaming tool-argument JSON parser (StreamingJsonParser, parse_partial_json)
      hooks.rs         Hook trait (transform_input, on_system_prompt, transform_context, convert_to_llm,
                       before_provider_request, after_provider_response, before/after_tool_call, on_event), HookEvent, HookDecision, HookRegistry
      middleware.rs    Middleware trait + MiddlewareRegistry (model_call/tool_call/compaction/system_prompt; system_prompt returns Result)
      retry.rs         RetryConfig, RetryMiddleware, backoff delay (sole retry owner)
      guard.rs         Private panic isolation helpers (catch_unwind wrappers, panic -> Internal LoomError)
      event.rs         AgentEvent, AgentEndReason, ModelEvent + indexed MessageDelta, RetryStart/End, CompactionStart/End
      message.rs       Role, ContentBlock (Text/Thinking/ToolCall/ToolResult/Media/Hint/Custom), MediaKind, MediaSource, AgentInput, Message, Usage, StopReason, ToolResult (with error)
      prompt.rs        PromptSection, SystemPrompt, PromptDiff
      provider.rs      ModelProvider trait, ModelRequest, ModelParams (top_p/stop/tool_choice/extra), ToolChoice, ThinkingConfig
      permission.rs    PermissionMode, PermissionRequest/Decision/Policy/Broker
      interaction.rs   PendingInteraction, InteractionKind, InteractionResolution, UserInputBroker
      artifact.rs      ArtifactRef (opaque artifact/blob reference)
      toolkit.rs       ToolGroup, Toolkit
      cancellation.rs  CancellationToken (parent/child tree, wakers)
      error.rs         Structured LoomError + ErrorKind + ErrorPhase, is_context_overflow
    tests/             agent_loop, context_pipeline, contract, v2_contract, middleware, toolkit, permission,
                       error_taxonomy, event_protocol, media_input, panic_isolation, retry_middleware,
                       streaming_json, tool_streaming, tool_validate, preflight_and_hooks
  loom-artifacts/      Artifact, BlobStore, OutputBudgetConfig/apply_output_budget, OutputBudgetMiddleware;
                       file::FileBlobStore (`.loom/blobs/<sha256>`)
  loom-compaction/     CompactionHandler trait, CompactionMiddleware, token estimators, media token constants
  loom-structured/     run_structured<T> schema loop (final_answer tool + text fallback, 3 attempts)
  loom-subagent/       SubagentRuntime bounded delegation, ChildSessionLauncher/ChildAgentRunner, contract types
  loom-testing/        ScriptedProvider mock for offline tests
  loom-ext/            Extension manifest/api version/capabilities, generation registry, host/api/lifecycle/types
  loom-packages/       Package sources (local/git/archive/registry index), PackageManager, lockfile, consent
  loom-script/         Lua extension layer on loom-ext: per-generation actor VM, hooks/middleware/tools/etc., behind `scripting`
  loom-protocol/       Wire-only JSON-RPC 2.0 app-server protocol (envelope, LF codec, 26 methods, error codes,
                       params/results, SessionEvent, initialize protocol_version/api_version)
  loom-app-server/     App-server host library (dispatch, runtime snapshots, durable journal, event translation,
                       broker bridge, attachments, commands/extensions, handlers/control.rs)
  loom-providers/      Anthropic/OpenAI Chat/OpenAI Responses adapters (single-attempt classified errors, SSE, debug spans),
                       auth/OAuth refresh, catalog refresh, token counters, media matrix/capability gating, Retry-After parsing, pricing
  loom-session/        JSONL schema v2 store (create/load/list/append/fork/delete) + migration, projection, compaction v2,
                       context media budget, prompt snapshots, interactions, usage/totals, microcompact, branch summaries
  loom-coding-agent/   Reference CLI/library (`loom`): runtime/session/config/built-in extension layer/MCP/packages/media/approval,
                       built-in base tools (read/write/edit/bash/glob/grep), REPL, headless --print, --app-server, `loom ext`
  loom-policy/         Permission rule engine (command/path globs, escape_glob), dangerous-command heuristic, GuardedTool
  loom-resources/      SKILL.md / prompt template discovery with project trust, template render/render_args, SkillTool,
                       manifest-bundled package resources (load_package_resources)
  loom-mcp/            MCP client (stdio + streamable HTTP, OAuth token-store trait, request timeouts, progress, tool adapters)
  loom-evals/          Offline eval scenario runner (`loom-eval` binary) with scripted responses, echo/fail test tools, TOML expectations
evals/                 Shipped eval scenarios (*.toml)
docs/protocol.md       User-facing app-server protocol reference
.agents/notes/         Durable design records (see Agent Notes below)
docs/agents/           Skill-facing workflow docs (issue tracker, triage, domain)
tools/                 new_agent_note.py, verify_agent_notes.py,
                       check_file_size.py, tests/ (gate self-tests)
.github/workflows/     checks.yml (Rust checks, Agent Notes, file-size gates)
```

Still planned: later `loom-tui` and `loom-app` frontends.

## Toolchain

- Rust workspace: edition 2024, resolver 3, no `rust-toolchain.toml` pin yet.
- Python 3.10+ for `tools/` scripts (CI uses 3.10).
- No system deps; I/O dependencies (HTTP, filesystem, tokio runtime) stay in
  provider/app/support crates, never in `loom-core`.

## Commands

```sh
cargo build
cargo test --workspace --all-features    # all workspace tests including scripting
cargo test -p loom-core
cargo test -p loom-ext
cargo test -p loom-packages
cargo test -p loom-protocol
cargo test -p loom-app-server
cargo test --test agent_loop              # loop behavior
cargo test --test contract                # type/serde contracts
cargo test -p loom-coding-agent --features scripting
cargo run -p loom-coding-agent -- --app-server [--workspace DIR]
cargo run -p loom-coding-agent -- -p "prompt" [--output-format text|json]
cargo run -p loom-coding-agent -- ext list|search|install|remove|update ...
cargo run -p loom-evals -- evals/

cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

python tools/check_file_size.py        # 1000-line Rust file ratchet
python tools/check_file_size.py --report   # per-file production/test counts
python -m unittest discover -s tools/tests -p 'test_*.py'

python tools/verify_agent_notes.py
python tools/new_agent_note.py proposed architecture my-topic
python tools/verify_agent_notes.py --seal-archive
```

Run only the checks that match the surface you changed.

## CI gates

`.github/workflows/checks.yml` runs three jobs:

- `rust`: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `cargo test --workspace --all-features`.
- `agent-notes`: `python tools/verify_agent_notes.py` — notes structure,
  required sections, relative links, and frozen archive seals.
- `file-size`: `python tools/check_file_size.py` and the tool self-tests
  (`python -m unittest discover -s tools/tests -p 'test_*.py'`) — the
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

- `loom-core` stays pure and minimal: no filesystem, network, storage, or UI.
  It owns the loop, provider/tool/message/event contracts, hooks, middleware,
  permissions, interactions, retry, toolkit, streaming JSON parsing, and error
  taxonomy. Every capability crate depends on it, never the reverse.
- The loop hard-codes no storage, filesystem, or UI: it runs on an injected
  streaming `ModelProvider`, the tool list/toolkit, hooks, middleware,
  permission policy/broker, and steering.
- Context assembly is a two-stage request pipeline. Each turn runs
  `Hook::on_system_prompt` then system-prompt middleware (fallible `Result`,
  fail-closed) to build `SystemPrompt`, and `Hook::transform_context` mutates
  the working transcript (`ContextTransform { messages, system_prompt, tools,
  params }`). A request-only copy then passes through `Hook::convert_to_llm`,
  `Hook::before_provider_request(&mut ModelRequest) -> HookDecision` (`Ask` fails
  closed), and `Hook::after_provider_response(&mut Message)`. `PromptSnapshot`
  session entries record prompt/sections/tools only on change; the system
  prompt is rendered into `ModelRequest.system` and never stored as `Role::System`
  transcript messages in v2.
- `AgentEvent` is immutable once emitted. `ModelEvent` deltas are block-indexed
  for streaming (including `SignatureDelta`); the terminal
  `ModelEvent::Message(Message)` is the transcript unit. Retry and compaction
  lifecycle events (`RetryStart`/`RetryEnd`, `CompactionStart`/`CompactionEnd`)
  flow through `ModelEvent`/`AgentEvent`, and `AgentEvent::ToolExecutionUpdate`
  is emitted for sequential and parallel tool calls while terminal results stay
  in assistant source order.
- Tool execution has a sequential preflight in assistant source order:
  resolve the tool, coerce and validate arguments (`tool_validate.rs` coerces
  schema-typed non-string values from JSON strings and validates with
  `jsonschema`, including local `$ref`/`allOf`; compile/validation failures and
  panics become `InvalidRequest` errors), run `before_tool_call` (it may rewrite
  the name/arguments, which are re-resolved and re-validated), then the
  fail-closed permission gate (`PermissionPolicy` → `PermissionBroker`, where an
  unresolved `Ask` is denied). Calls then run in parallel unless any tool in the
  batch declares `ExecutionMode::Sequential`, in which case the whole batch runs
  sequentially; results stay in source order.
- `Tool` stays object-safe. `ToolSpec.timeout` is `Option` with no global
  default; `execution_mode` defaults to `parallel`. `is_read_only` defaults
  false and `is_concurrency_safe` defaults true. `tool_search` is sequential.
- `Hook::after_tool_call(&ToolCallContext, &mut ToolResult)` runs only when the
  tool body returned a result and can rewrite it; preflight failures, permission
  denials, timeouts, cancellations, and panics skip it. Tool calls in a model
  reply with `StopReason::MaxTokens` are replaced with synthetic
  `InvalidRequest` errors and never executed because their arguments may be
  truncated. Streaming tool arguments go through `streaming_json.rs`; malformed
  or incomplete JSON remains a structured tool error.
- `LoomError` is a structured struct `{ kind, message, retryable,
  retry_after_ms, provider_code, phase, details }` in
  `crates/loom-core/src/error.rs` with `ErrorKind` (16 snake_case variants,
  default-retryable RateLimit/Upstream/Network/Timeout) and `ErrorPhase`.
  There is no HTTP-status field; providers and MCP attach HTTP status under
  `details.http_status` (`loom_providers::HTTP_STATUS_DETAIL_KEY`). Providers
  parse `Retry-After` (`loom_providers::retry_after::{parse_retry_after,
  parse_http_date}`) into `retry_after_ms`; `is_context_overflow()` checks the
  explicit kind plus a message heuristic. `ToolResult.error: Option<LoomError>`
  carries structured tool failures.
- Bad tool arguments and timeouts become `is_error` tool results and the loop
  continues; a non-recoverable model error emits `AgentEvent::Error` and ends
  the turn.
- Panics are isolated in `loom-core/src/guard.rs` (`catch_unwind` +
  `AssertUnwindSafe`): a panicking tool becomes an `is_error` result with kind
  `internal` phase `tool` and the loop continues; a panicking hook, middleware
  or provider emits `AgentEvent::Error` with kind `internal` and ends the run
  with reason `error`.
- `RetryMiddleware` (`crates/loom-core/src/retry.rs`) is the sole retry owner
  around `model_call`, outer to `CompactionMiddleware` and inner to media
  resolution; providers/MCP make a single attempt and classify failures. Retry
  happens only when the first non-metadata event is a retryable error with no
  content emitted; backoff is exponential with ±25% jitter, `retry_after_ms`
  is honored without jitter, and cancellation during backoff yields
  `RetryEnd(cancelled)` + cancelled error.
- `ModelParams` carries `max_tokens`, `temperature`, `thinking`,
  `response_schema`, `top_p`, `stop`, `tool_choice`
  (`Auto`/`None`/`Required`/`Tool{name}`), and `extra` (merged last and wins
  collisions). `Message` optionally carries `provider`/`model` source metadata;
  adapters drop `Thinking` blocks from an assistant message whose provider or
  model differs from the request's source (handoff safety), while messages
  without metadata keep the legacy behavior.
- Media uses one block across core, session, providers and wire:
  `ContentBlock::Media { kind: MediaKind, media_type, source: MediaSource, name }`
  with `MediaSource::{Base64, Url, Artifact(ArtifactRef)}`; legacy `image` JSON
  deserializes and normalizes to it. `AgentInput` carries content blocks into
  `Agent::run`, steering, `Hook::transform_input`, and `CodingSession::run_turn`.
  `ArtifactRef` lives in core; `BlobStore`, `Artifact`, output-budget
  application, `OutputBudgetMiddleware`, and `FileBlobStore` live in
  `loom-artifacts` (`.loom/blobs/<sha256>`). Providers accept only
  `Base64`/`Url` (URLs are never fetched); coding-agent `MediaMiddleware`
  resolves `Artifact` via `BlobStore` and capability-gates with
  `validate_request_capabilities` before retry and compaction. Unsupported
  media is a non-retryable `UnsupportedMedia` error, never a silent drop or
  placeholder.
- Media accounting constants (Image 1200, Audio 2000, Video 4000, File 1000)
  and token estimators live in `loom-compaction`; the coding agent caps
  model-visible context at `[media] max_context_images` (default 5) via
  `loom_session::limit_context_media`, replacing older images with a
  `[image omitted: ...]` text placeholder in the request projection only —
  raw session entries keep every media block.
- Cancellation flows through `CancellationToken` into model streams, tools,
  compaction/summarizer calls, and approval requests; cancel ends with
  `agent_end` reason=cancelled.
- Core has two extension layers: `Hook` (intercept/transform plus
  notification-only `HookEvent`, including `on_system_prompt`) and `Middleware`
  (onion chain at `model_call`, `tool_call`, `compaction`, `system_prompt`;
  first added is outermost, error or panic fails closed). Hooks run in
  registration order; use middleware for wrapping.
- Tool execution goes through one fail-closed permission point:
  `before_tool_call` → `PermissionPolicy` → `PermissionBroker`. `Ask` without a
  broker (or a broker returning `Ask`/failing) is denied. The coding agent's
  `permission_mode` config defaults to `bypass` when omitted; configured values
  must be builtin modes.
- The JSONL session log is the source of truth. Schema v2 entries migrate v1
  `System` messages to `PromptSnapshot` at load; projection is System-free;
  compaction only changes the model-visible chain, using inclusive
  `first_kept_entry_id` in v2 (legacy `replaces_up_to` is exclusive).
- Compaction is split: algorithms live in `loom-session`, `CompactionHandler`,
  `CompactionMiddleware`, and token estimators live in `loom-compaction`, while
  `CompactionTrigger`/`CompactionOutcome` and compaction events stay in core.
  Overflow errors are classified via `LoomError::is_context_overflow`;
  triggers are `Threshold`, `Overflow`, and `Manual`; the middleware emits
  `CompactionStart`/`CompactionEnd` with outcomes
  `Compacted`/`Skipped`/`Failed`. The coding agent supplies
  `CodingCompactionHandler`/`ProviderSummarizer` and contributes
  `CompactionMiddleware` through its built-in extension layer.
- Coding-agent `CodingSession::run_turn` applies request-time microcompaction
  (`loom_session::MicroCompactionConfig` defaults keep 2 turns and truncate
  tool-result text over 2000 chars with `\n[truncated]`), the media budget,
  and prompt snapshot recording before the model call; microcompaction is
  request-only and never persisted. `fork_with_summary` computes a branch
  summary over the abandoned tail before moving the leaf and appending a
  `BranchSummary` entry.
- Structured output lives in `loom-structured` (`run_structured<T>`,
  `MAX_ATTEMPTS = 3`); `ModelParams.response_schema` is sent natively where
  supported (OpenAI Chat `response_format`, OpenAI Responses `text.format`) and
  ignored by Anthropic, while a derived agent always adds the schema-carrying
  `final_answer` tool as fallback; validation retries accept a `final_answer`
  call or parseable assistant text (raw JSON, fenced `json`, or first `{` to
  last `}`).
- Subagent delegation lives in `loom-subagent`: `SubagentRuntime` bounds
  concurrency (`SubagentLimits` default 4 concurrent, 20 max turns, cancel-aware
  semaphore) around `ChildSessionLauncher` + `ChildAgentRunner`; contract types
  (`ChildSessionMode::{Fresh,Fork}`, `ChildSessionSpec`, `AgentMailbox`,
  `SubAgentEvent`) live in `loom-subagent::contracts`. The coding-agent
  `delegate` tool creates a fresh persisted child session with only
  read/write/edit/bash/glob/grep, no middleware or toolkit groups, bypass mode
  plus the parent's user permission rules; optional `worktree: true` runs in a
  detached git worktree at `.loom/worktrees/<child_session_id>` and appends a
  4 KiB-capped `git diff --stat` summary; children cannot delegate further.
- Runtime extensions are defined by `loom-ext`: `manifest.toml` with `name`,
  `version`, optional `api_version` range, `entry` (default `main.lua`),
  `requires`, `sha256`, `description`, `skills`, `prompts`;
  `EXTENSION_API_VERSION = 1`. Capability tokens are `session:write`,
  `event:subscribe`, `tool:register`, `command:register`, `provider:register`,
  `hook:register`, `middleware:register`, `resource:register`, `skill:register`,
  `template:register`; host compatibility kinds are added as `mode:*`,
  `skill:*`, `feature:*`, `tool:*` requirements. Missing requirements fail
  closed at load; unauthorized API calls return `Permission` errors. The host
  publishes immutable generations (`ExtensionHost::current/generation`), and
  callbacks carrying a stale generation fail with `stale extension generation`.
- Lua scripts run in `loom-script` (`mlua`) behind the `scripting` cargo
  feature: each generation owns one actor OS thread with a `!Send` Lua state
  and local task set, communicating over JSON actor messages; scripts are
  trusted code (no sandbox). WASM runtimes are deferred. Extension directories
  are `<config_dir>/extensions`, then `<workspace>/.loom/extensions` only when
  `trust_project` (sorted; symlinks rejected), plus installed package
  directories. Loose top-level `*.lua` files are user-trusted synthesized
  extensions. Reload fingerprints
  regular files, runs `session_shutdown(reload)` on the old generation, builds,
  validates and publishes the new generation (load-time registrations and
  `append_entry` succeed on the active generation), then runs
  `session_start(reload)`. Transform hooks and middleware fail closed on
  runtime errors; notification/lifecycle callback errors are recorded on the
  extension and swallowed. Canonical hook events include `transform_input`,
  `transform_context`, `convert_to_llm`, `before_provider_request`,
  `after_provider_response`, `before_tool_call`, `after_tool_call`,
  `on_system_prompt`, `session_start`, `session_shutdown`, and agent/turn/model/
  tool lifecycle notifications.
- Packages live in `loom-packages`: sources are local directories, git
  repositories, sha256-verified `.tar.gz` archives (direct or via a static JSON
  registry index), and `[packages].registry` points at an HTTP(S) URL or a
  `file://`/`local:`/plain path index. Installed layouts are
  `<config_dir>/packages/<name>/<version>` (user) and
  `<workspace>/.loom/packages/<name>/<version>` (project; only usable and
  discovered when `trust_project` is enabled). A deterministic sorted
  `packages.lock` is written atomically per scope. Fresh installs
  auto-grant declared capabilities after host-capability validation;
  install-over-existing and updates that add capabilities fail closed unless
  consent approves exactly the added tokens (REPL `/ext` prompts; CLI
  `--approve-added-capabilities` requires the exact list). Package management
  never modifies permission rules. Discovery validates installed manifests
  (api version, requirements, entry containment, sha256) before admitting
  bundled resources and selects one active version per package (lockfile
  version, else highest semantic version).
- Coding-agent built-in capabilities (plan mode, delegation, `tool_search`, MCP
  wiring, compaction middleware, and other default surface) are exposed through
  a built-in extension layer backed by `loom-ext` (`builtin:*` names, source
  `"builtin"`); the base tools are read/write/edit/bash/glob/grep. Merged with
  Lua/package registrations, later same-name tools/commands/providers replace
  built-ins deterministically, built-in hooks run before Lua hooks, built-in
  middlewares keep the established order ahead of Lua middlewares, and resource
  precedence is disk < package-bundled < extension-registered. The library
  runtime modules are embeddable; frontend modules under `frontend/` (`repl`,
  `headless`, `cli`, `ext_cli`, `ext_commands`, `render`, `app_server`) and
  `main.rs` are thin frontends over the runtime API.
- Skills are metadata-first (`SKILL.md` frontmatter, body loaded by the `Skill`
  tool); project resources under `.loom/` load only when `trust_project` is
  enabled (trust is monotonic across config layers). Prompt templates support
  whitespace-split positional `$1`/`${N}`/`${N:-default}` args and run as
  `/<name> [args]`; `/init` asks the model to create or update workspace
  `AGENTS.md`. Installed packages may bundle skills/prompts declared in their
  manifest (`load_package_resources`, rejecting symlinks and path escapes).
- Context instruction files are assembled into request-time prompt sections
  by coding-agent `context_files.rs`: `AGENTS.md` from the user resource dir
  then workspace ancestors outermost to innermost (combined 32 KiB cap,
  `[context truncated]` marker), nearest `SYSTEM.md` overrides the default
  role/guidelines sections, nearest `APPEND_SYSTEM.md` appends
  `system_append`; `ContextPromptHook` re-reads them every model call and
  symlinks/non-regular files are ignored. Workspace/ancestor `SYSTEM.md` and
  `APPEND_SYSTEM.md` load only when `trust_project`; user config-dir files and
  `AGENTS.md` follow the hierarchy regardless.
- Tool groups are configured by `[tools] active_groups` (builtin `files`,
  `search`, `shell`, `planning`; omitted means default-active groups; unknown
  names are a config error). `tool_search` activates matching groups for the
  current session only, shared across derived toolkits (`with_tool`).
- MCP lives in `loom-mcp`, not core; adapters default to sequential execution,
  expose a configurable request timeout (default 120 s) as `Tool::timeout()`,
  classify JSON-RPC/transport/HTTP errors, forward `notifications/progress` as
  tool updates, stream SSE responses incrementally (returning on the matching
  response without waiting for EOF), run a background stdio reader so idle
  notifications arrive, and use the server-negotiated `protocolVersion` on
  HTTP; OAuth token persistence is an app-provided `OAuthTokenStore`.
- Coding-agent MCP wiring: user `<config_dir>/mcp.json` is always loaded and
  project `<workspace>/.loom/mcp.json` only when `trust_project` (project
  entries override user by name); entries set exactly one of `command` (stdio)
  or `url` (streamable HTTP) plus optional `disabled`; non-loopback URLs must
  use HTTPS and OAuth tokens are bound to the endpoint URL. Tools are named
  `mcp__<server>__<tool>`, each server gets a deferred `mcp:<server>` group
  activated by `tool_search`, and resource-exposing servers add
  `mcp__<server>__read_resource`. The manager connects with a 10 s timeout in
  the background or lazily via `ensure_ready()`; `/mcp
  [list|add|remove|disable|enable|reload]` edits the user `mcp.json`
  atomically, and HTTP OAuth tokens persist in `<config_dir>/mcp-auth.json`
  (mode 0600 on Unix).
- Permission rules live in the user config layer only as ordered
  `[[permissions.rules]]` entries (`action`, `tool`, optional `command`/`path`
  globs, `argument_contains`, `reason`); the first matching rule wins, then the
  mode fallback and dangerous-command escalation. REPL `a`/`always` answers
  create an allow rule whose `command`/`path` is literalized with `escape_glob`,
  auto-allow matching calls in the same turn, and persist to the user config
  after the turn. `trust_project`, `permission_mode`, and `[packages].registry`
  are user-layer only.
- User input is a fail-closed broker seam: core defines `UserInputBroker` and
  `PendingInteraction::user_input`; the `ask_user` tool errors without a
  broker; `ChannelUserInputBroker` persists the pending/resolved interaction
  like approvals, and app-server's `ProtocolPermissionBroker` serves both
  permission and user-input requests over `interaction_pending` /
  `interaction/resolve`.
- Providers (`loom-providers`) make one attempt per request and classify
  failures, attach HTTP status under `details.http_status`, support Anthropic
  and OpenAI Chat/Responses streaming SSE, media capability gating, model
  catalog/pricing, `ProviderAuth` (`ApiKey` or `OAuth` with `CredentialStore`
  and OAuth token refresh), conditional catalog refresh
  (`refresh_from_url` with ETag/Last-Modified and 304 handling), and token
  counters (`TokenCounter`/`HeuristicTokenCounter`, plus Anthropic
  `count_tokens`). `Retry-After` parsing lives in `loom-providers::retry_after`.
  Anthropic clamps thinking below `max_tokens`, omits `temperature` with
  thinking, and round-trips `redacted_thinking`; OpenAI adapters derive
  reasoning effort from the thinking budget and subtract `cache_write_tokens`
  from inclusive input usage. Streaming block indices match final content
  order, incomplete Responses never execute tool calls, and cancellation
  interrupts header/OAuth refresh and error-body reads.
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
- App-server protocol invariants: strict JSON-RPC 2.0 with snake_case fields
  over LF-only line framing (4 MiB default frame limit, no batches); domain
  error codes `-32001..-32008` with `error.data = LoomError`; runtime failures
  travel as `session/event` notifications (`{session_id, seq, event_id,
  timestamp, event}`, monotonic per-session `seq`, in-memory journal +
  `log_epoch` + snapshot fallback) — never as JSON-RPC error responses.
  `loom-protocol` depends only on `loom-core` contracts (+ serde/thiserror and
  optional tokio `io`); `loom-app-server` depends on core/protocol/session, not
  on the coding agent.
- App-server has 26 request methods, including control (`model/list`,
  `session/list`, `session/set_model`, `session/set_permission_mode`,
  `session/fork`, `session/plan`, `session/set_name`, `session/delete`),
  commands (`command/list`, `command/run`), and extensions (`extension/list`,
  `extension/reload`). Control and command/extension mutations go through
  default `SessionBackend` hooks and require an idle session;
  `command/list`/`extension/list` are read-only and load on demand.
  `command/list` kinds are `extension`, `skill`, `template`, `builtin`;
  `command/run` returns text output; `extension/list` returns the generation
  and extension metadata/errors; `extension/reload` reports `reloaded`.
  `initialize` advertises `protocol_version` (1), `api_version`
  (`loom_protocol::EXTENSION_API_VERSION`, 1) in its result, `capabilities.methods`
  (all 26 methods), and `durable_journal`; snapshots carry
  `usage: Option<SessionUsageSummary>` refreshed from the backend.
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
  errors); it cannot be combined with `--app-server` or `--resume`. A prompt
  starting with `/` runs the session command path without calling the model:
  text output is the command output plus newline, JSON output is one
  `{"type":"command_result","name","output"}` line.
- Packages are managed from the REPL with
  `/ext list|search|install|remove|update ... [--project]` and from the CLI
  with `loom ext list|search|install|remove|update ... [--project]
  [--workspace DIR] [--approve-added-capabilities <tok,...>]`. Interactive
  consent approves exact added capabilities; non-interactive calls fail closed
  unless the exact added tokens are approved.
- Libraries only emit `tracing` debug spans (`agent.run`, `agent.turn`,
  `model.call`, `tool.call`, `provider.request`); hosts install any
  subscriber or exporter. `loom-evals` scenarios under `evals/` run offline
  through `loom_testing::ScriptedProvider` and built-in `echo`/`fail` tools with
  TOML expectations (`final_text_equals`, `final_text_contains`, `tool_calls`,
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
- Plan mode is a coding-agent built-in extension capability built from
  `CodingPermissionPolicy`, `enter_plan_mode`/`exit_plan_mode`, and a persisted
  `.loom/plans/` file. PA contracts and `loom-pa` are not part of this
  workspace; personal assistants are a separate project that consumes the
  harness crates.

## Conventions

- Tests first: every fix ships a regression test that fails without it.
- Code, comments, and docs are English.
- Comments state why and the constraint, not what the next line does; durable
  rationale lives in `.agents/notes/`.
- Provider and agent tests are offline: drive the loop with
  `loom_testing::ScriptedProvider`; provider/MCP crates add fixture/wiremock
  tests, never live API calls in CI.
- Config is layered TOML: project `.loom/config.toml` over
  `~/.config/loom/config.toml` (`LOOM_CONFIG_DIR` changes the resource
  directory only, not the config path; without `LOOM_CONFIG_DIR`/`HOME` the
  fallback never promotes workspace `.loom` to the user layer); project
  `[providers.*]` and top-level `base_url` apply only when `trust_project`;
  secrets come from env vars (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or
  `[providers.<name>].api_key_env`); env overrides `LOOM_MODEL`,
  `LOOM_PROVIDER`, `LOOM_BASE_URL` (explicit `--model` masks only
  `LOOM_MODEL`). Coding-agent
  config includes `model`/`provider`/`base_url`, `[params]` (`max_tokens`,
  `temperature`, `thinking`, `response_schema`, `top_p`, `stop`, `tool_choice`,
  `extra`), `thinking`, `prompt_cache`, `[models.<id>]`, `[providers.<name>]`,
  `[permissions]` (user layer only), `[retry]`, `[tools]` (`default_timeout_ms`,
  per-tool `timeouts`, `active_groups`), `[media]`, `[subagent]`,
  `[compaction]`, `[packages]` (`registry`, user layer only), `permission_mode`
  (user layer only), `trust_project` (user layer only), `max_turns`,
  `output_budget_chars`. MCP servers use `mcp.json` (user
  `<config_dir>/mcp.json` plus trusted project `.loom/mcp.json`); instruction
  files are `AGENTS.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`.
- Commits do not list Claude as collaborator or co-author.

## Testing policy

- Tests are deterministic and offline. `loom_testing::ScriptedProvider` scripts
  `Vec<ModelEvent>` responses and records received `ModelRequest`s; use
  wiremock and tempfile for transport/filesystem tests.
- `crates/loom-core/tests/` covers loop behavior (`agent_loop.rs`), the context
  pipeline (`context_pipeline.rs`), preflight/hooks
  (`preflight_and_hooks.rs`), argument validation (`tool_validate.rs`),
  streaming JSON (`streaming_json.rs`), contracts (`contract.rs`,
  `v2_contract.rs`), and the core surfaces (`middleware.rs`, `toolkit.rs`,
  `permission.rs`, `error_taxonomy.rs`, `event_protocol.rs`,
  `media_input.rs`, `panic_isolation.rs`, `retry_middleware.rs`,
  `tool_streaming.rs`).
- Capability crate tests: `loom-artifacts/tests/output_budget.rs`;
  `loom-compaction/tests/{compaction_middleware,compaction_events}.rs`;
  `loom-structured/tests/structured_output.rs`;
  `loom-subagent/tests/subagent_runtime.rs`; `loom-ext/tests/{capabilities,
  host,manifest,registry}.rs`; `loom-packages/tests/{consent,git,local,
  lockfile,registry}.rs`; `loom-script/tests/*` (actor, hooks, hooks_canonical,
  hooks_v2, middleware, lifecycle, entries, streaming, stale, capabilities,
  extension_packages, package_dirs, resources, runtime_errors, system_prompt,
  timeout, agent_input, extensions); `loom-providers/tests/*`
  (request_mapping, params_mapping, streaming, error_classification,
  retry_after, prompt_cache, provider_auth, catalog, catalog_refresh,
  provider_tokens, handoff, media_conformance, openai_responses, m1_providers,
  api_key_constructors).
- Protocol tests: `crates/loom-protocol/tests/{wire,commands_wire,
  usage_summary}.rs`; `crates/loom-app-server/tests/*` drive
  `ScriptedProvider`-backed sessions over in-memory duplex pipes (handshake,
  session flow, subscribe/resume, steering, approvals, user input,
  attachments, streaming backpressure, control methods, usage summary,
  commands); coding-agent `app_server_*.rs` cover the real `--app-server`
  entry point.
- Coding-agent tests cover headless CLI/output (`headless.rs`,
  `headless_cli.rs`), permission rules and ask_user (`permission_rules.rs`,
  `ask_user.rs`), context files (`context_files.rs`), MCP wiring
  (`mcp_config.rs`, `mcp_manager.rs`, `mcp_session.rs`), subagent delegation
  (`subagent_delegate.rs`), provider kinds/thinking/cost
  (`custom_providers.rs`, `thinking_cost.rs`, `config_settings.rs`), packages
  and extensions (`packages.rs`, `ext_cli.rs`, `ext_repl.rs`, `scripting.rs`,
  `scripting_entries.rs`, `media_pipeline.rs`, `attachments.rs`,
  `permissions_plan.rs`, `tool_search.rs`, `prompt_sections.rs`,
  `session_features.rs`, `retry_pipeline.rs`, `timeouts.rs`,
  `backend_methods.rs`, `config.rs`), and the REPL/e2e flows.
- Evals: `crates/loom-evals` tests cover scenario parsing and runner
  expectations; `evals/*.toml` are offline scenarios run with
  `cargo run -p loom-evals -- evals/`.
- Feature-gated Lua tests run with
  `cargo test -p loom-coding-agent --features scripting` or
  `cargo test --workspace --all-features`.
- Prefer the focused test over the full suite while iterating.

## Known pitfalls

- Default-parallel tool execution: any mutating tool must declare
  `ExecutionMode::Sequential` explicitly; `tool_search` mutates shared group
  state and is sequential. Preflight (argument validation, `before_tool_call`,
  permission) always runs sequentially in source order before execution starts.
- No default tool timeout: a hung tool stays hung unless its `ToolSpec` sets
  `timeout`.
- `StopReason::MaxTokens` tool calls are never executed: arguments may be
  truncated, so the loop substitutes synthetic `InvalidRequest` error results
  and skips hooks/execution. Streaming JSON parsing accepts partial fragments
  for preview, but a completed call with malformed or incomplete arguments is a
  tool error.
- `after_tool_call` runs only after a tool body returns a result and can
  rewrite it, receiving the context the body executed with; middleware
  short-circuits that skip the body do not trigger it, and it is skipped for
  preflight failures, permission denials, timeouts, cancellations, and panics.
- Prompt snapshots are change-driven; never store the system prompt in the
  transcript or project `System` messages (v2 projection skips them; a root v1
  `System` entry migrates to a `PromptSnapshot`, mid-transcript reminders become
  `[legacy system]` user messages, and newer schema versions are rejected).
  `ContextTransform` mutates the working transcript; `convert_to_llm` runs on a
  request-only copy so mutations never leak into session history.
  `Middleware::system_prompt` returns a `Result` and failure fails closed.
- Compaction boundaries: `first_kept_entry_id` is inclusive while legacy
  `replaces_up_to` is exclusive; prefer the inclusive field when present.
- Permission fail-closed: an `Ask` with no broker, a broker failure/disconnect,
  or a broker returning `Ask` denies the call; coding-agent default
  `permission_mode` is `bypass` when omitted. The dangerous-command heuristic
  is advisory only, not a security boundary, and escalates allow/read-only
  rules to Ask/Deny (explicit deny wins; bypass skips it). `trust_project`,
  `permission_mode`, and `[packages].registry` come only from the user config
  layer, never project config.
- Context-window usage is `Usage::prompt_tokens()` (input plus cache
  read/creation; the OpenAI adapter normalizes its inclusive `prompt_tokens`
  to exclusive input); `latest_usage` resets at compaction and `migrate_entry`
  returns a `Result`.
- Plan mode writes are restricted by lexical path checks to `.loom/plans`;
  resuming starts outside plan mode though an existing plan still appears in
  the system prompt.
- Extension capability requirements fail closed at load (`missing requirement:
  <token>`), and call-time API authorization returns `Permission` for a
  missing capability; manifests must declare the matching tokens for the APIs
  they use. Resource and extension discovery reject symbolic links and
  fingerprint walks never follow them. Loose top-level Lua scripts are
  user-trusted with all host capabilities.
- Extension generations: the new generation is published before scripts
  execute, so load-time registrations and `append_entry` succeed; any callback
  or registration holding a stale generation fails with
  `stale extension generation`. Reload runs old `session_shutdown(reload)`,
  publishes the new generation, then runs `session_start(reload)`. Transform
  hooks and middleware errors fail closed; notification/lifecycle errors are
  recorded on the extension and swallowed.
- Package trust and consent: project packages under `.loom/packages` are only
  discovered/usable with `trust_project`; fresh installs auto-grant declared
  capabilities after host validation, while install-over-existing/updates that
  add capabilities fail closed unless consent approves exactly the added
  tokens. CLI `--approve-added-capabilities` accepts only an exact comma list;
  package management never edits permission rules. Installed package manifests
  are validated (`name`, `version`, relative paths with no escapes, sha256 hex).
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
  Adapters drop foreign `Thinking` blocks when an assistant message's
  provider/model metadata differs from the request source.
- `LoomError` does not serialize an HTTP-status field: providers/MCP attach
  status under `details.http_status` (`attach_http_status` /
  `HTTP_STATUS_DETAIL_KEY`), and `Retry-After` parsing lives in
  `loom-providers::retry_after` (not core). Provider requests are single
  attempts (`Auth` 401/403, `Timeout` 408, retryable `RateLimit` 429,
  `NotFound` 404, `InvalidRequest` other 4xx, `Upstream` 5xx, overflow
  reclassified when detected).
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
  deletion; `loom_artifacts::file::FileBlobStore` writes through a temp file +
  rename and only accepts 64-hex blob ids. Attachment `begin`/`chunk` are
  idempotent/resumable; commit verifies the declared sha256 before storing.
- The 1000-line ratchet counts non-comment lines across `src/` and `tests/`;
  growing a baselined file or shrinking one without lowering the baseline both
  fail the gate.
- Permission rules come only from the user config layer; project
  `.loom/config.toml` cannot define `permissions`, `permission_mode`,
  `trust_project`, or `[packages].registry` (merge preserves the user layer).
  Always-allow rules from the REPL escape glob metacharacters in `command`
  (bash) and `path` arguments and are written to the user config after the
  turn; they auto-allow matching calls in the same turn. First matching rule
  wins, so an earlier deny rule beats a later allow.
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
  (kept on disk after the run). The worktree diff stages with `git add -A`
  (staging failures surface a warning) and reports `git diff --stat HEAD`
  byte-capped at 4 KiB on a char boundary; child cancel, max-turns, and errors
  surface as tool errors.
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
  set_model/set_permission_mode/fork/plan load on demand; mutations
  (including `command/run` and `extension/reload`) require an idle session,
  while `command/list`/`extension/list` load on demand. Snapshot `usage` is
  lifetime branch totals, not the context-window usage used for compaction.
- Headless `--print` approvals fail closed (no interactive broker);
  `--output-format` and `--session` require `--print`; `--print` cannot be
  combined with `--app-server` or `--resume`; `--model` and
  `--permission-mode` cannot be combined with `--app-server`, and `--session`
  and `--output-format` require `--print`. Exit 0 only on `completed`, 1 on
  runtime/config or other end reasons, 2 on usage errors. A slash-command
  prompt runs without a model provider; JSON output is a single
  `command_result` line.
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
  `role` and `guidelines` sections. Workspace/ancestor `SYSTEM.md` and
  `APPEND_SYSTEM.md` require `trust_project`. Files are re-read on every model
  call.
- `[providers.<name>].kind` must be `anthropic`, `openai`,
  `openai-compatible` (requires `base_url`), or `openai-responses`; unknown
  kinds fail config loading. `openai-compatible` uses the OpenAI Chat adapter.
  OpenAI Chat maps `response_schema` to `response_format`; OpenAI Responses maps
  it to `text.format`; neither OpenAI kind consumes `prompt_cache`.
  `ModelParams.extra` is merged last and wins over mapped fields.
- Built-in extension overrides: Lua/package registrations with the same name
  replace built-in tools/commands/providers deterministically; built-in hooks
  and middlewares run in the established order before Lua hooks/middlewares;
  rebuilding an agent or reloading creates fresh built-in state so PlanMode
  state/resources/session transitions do not go stale across new_session,
  reload, or model switches.
- `CLAUDE.md` is a symlink to `AGENTS.md` and `.claude` points at `.agents`;
  edit through the real paths.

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
