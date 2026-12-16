# Agent Note: loom-harness v2 architecture

Status: implemented

## Problem

v1 proved the core loop, JSONL tree session store, provider adapters, Lua
extension layer, and a dogfood coding-agent CLI, but it only had to satisfy one
consumer. The next step was to make `loom-harness` a general agent harness
framework that supports two downstream product classes: a ZCode-style coding
agent and a QwenPaw-style personal assistant. Reference surveys of pi,
AgentScope, ZCode, and QwenPaw showed a wide gap between v1 and the contracts
those products require: lifecycle hooks and middleware, request-time system
prompt assembly, usage-driven compaction and overflow recovery, permission and
approval, skills and on-demand tool loading, MCP, a capability-first model
catalog, suspendable interactions, and personal-assistant contracts (memory,
workspace isolation, triggers).

The v1 core architecture is kept as history in the archived
[loom-harness core architecture](../../archived/architecture/2026-12-16-loom-harness-architecture.md),
and the extension layer in
[Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md).
This note records the shipped v2 baseline that supersedes the v1 transcript,
hook, prompt, and session-entry decisions. "v2" names this architecture/design
generation, not a crate version bump: the workspace version remains `0.1.0`.

## Decision

`loom-harness` ships the v2 architecture generation: a framework layer of
contracts and libraries, with minimal reference consumers for vertical
validation. Product-grade TUI, channels/IM gateways, cron services, and
multi-tenant servers stay downstream of this repository.

Subsystem details live in:

- [Session v2 schema](2026-12-16-session-v2-schema.md)
- [Compaction and tool context](2026-12-16-compaction-and-tool-context.md)
- [Permission model](2026-12-16-permission-model.md)
- [Lua extension v2](2026-12-16-lua-extension-v2.md)
- [PA contracts and reference implementation](2026-12-16-pa-contracts-and-reference.md)
- [MCP client](../feature/2026-12-16-mcp-client.md)
- [Multimodal media contract](2026-12-16-multimodal-media-contract.md)
- [Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md)
- [JSON-RPC app-server protocol](2026-12-16-app-server-protocol.md)
- [Harness completion: rules, user input, MCP wiring, controls, headless and delegation](2026-12-16-harness-completion.md)
- [User-facing app-server protocol reference](../../../../docs/protocol.md)

### Scope and breaking changes

- v2 is the framework layer only: contracts, libraries, and minimal reference
  validation; no product TUI/app/channel/scheduler implementations.
- Breaking changes to v1 contracts were taken in place (`AgentEvent`, `Hook`,
  `Message`/`ContentBlock`, `Tool`, `ModelProvider`, `LoomError`, session
  entries); no compatibility alias layer is kept (legacy `image` JSON and v1
  sessions deserialize through compatibility paths) and v1 sessions load
  through one-shot schema migration.
- Architectural invariants are kept: `loom-core` stays I/O-free and light,
  `Tool` remains object-safe, emitted `AgentEvent`s are immutable,
  `ToolSpec.timeout` stays `Option` with no global default, Lua extensions
  stay trusted and unsandboxed, and WASM plugin runtimes stay ruled out.
- The workspace crate version is unchanged at `0.1.0`; the v2 generation is a
  design baseline, not a semver bump.
- RAG/knowledge-base retrieval is out of scope for the agent harness; document
  ingestion, indexing, and retrieval belong to host applications.

### Crate map

- `crates/loom-core` — contracts only, zero I/O: messages/content blocks
  (`Media`, `AgentInput`, `Hint`/`Custom`), prompt sections, hooks and
  `HookEvent`, middleware onion, pending interactions and `UserInputBroker`,
  permission decision/policy/broker types, thinking config, tool groups, output
  budget and `BlobStore` trait, structured `LoomError`
  (`ErrorKind`/`ErrorPhase`), `RetryMiddleware` and panic guards (`guard.rs`,
  `tool_exec.rs`), compaction trigger/handler middleware with lifecycle events,
  `Agent::run_structured` structured output (`structured.rs`), bounded
  `SubagentRuntime` (`subagent_runtime.rs`, `semaphore.rs`), tracing debug
  spans, and memory/workspace/scheduler/sub-agent contracts.
- `crates/loom-session` — JSONL tree store with schema version 2, load-time
  migration and `SessionStore::delete`, System-free projection, compaction v2
  algorithms, context media budgeting, prompt snapshots, usage totals and
  interaction helpers, micro-compaction, branch summaries including
  `fork_with_summary`.
- `crates/loom-providers` — Anthropic, OpenAI Chat Completions, and OpenAI
  Responses (`openai_responses.rs`) HTTP adapters with single-attempt structured
  error classification and SSE, capability-first static model catalog with
  declared vs effective capabilities, pricing/cost estimation, prompt-cache
  breakpoints, `response_schema` mapping, and media request
  validation/capability gating.
- `crates/loom-protocol` — wire-only JSON-RPC 2.0 app-server protocol: envelope,
  LF codec, methods (session, control, interaction, attachment, artifact, model
  catalog), error codes, params/results, snapshot usage summary and streaming
  `SessionEvent` types (depends on `loom-core` contracts only).
- `crates/loom-app-server` — app-server host library: connection/session
  dispatch, event translation/journal/snapshots, permission and user-input
  broker bridge, control-method handlers (`handlers/control.rs`), durable
  journal (`journal.rs`), attachment staging, and artifact reads.
- `crates/loom-script` — Lua extension layer v2 behind `scripting`.
- `crates/loom-policy` — permission rule engine with command/path globs and
  escaping, dangerous-command heuristic, and guarded tool wrapper.
- `crates/loom-resources` — `SKILL.md` and prompt-template discovery with
  project trust, positional template rendering (`render_args`), plus the
  `Skill` tool.
- `crates/loom-mcp` — MCP client for stdio and streamable HTTP with tool
  adapters, request timeouts, classified errors, and progress forwarding.
- `crates/loom-coding-agent` — dogfood CLI (REPL, headless `--print`, and
  `--app-server`) plus library integration of the v2 surfaces: permissions and
  user-layer rules, plan mode, approval and user-input brokers, context
  instruction files, prompt templates, MCP wiring, subagent delegation, blob
  store/artifacts, media middleware, resources, compaction middleware and
  microcompaction, toolkit groups, model/provider configuration with thinking
  levels and cost reports, and the extension host.
- `crates/loom-pa` — minimal personal-assistant reference implementations and
  offline `pa_demo` example.
- `crates/loom-evals` — offline scenario runner built on `ScriptedProvider`
  with built-in test tools, TOML scenario expectations, and the `loom-eval`
  binary; `evals/` holds shipped scenarios.

### Core contracts

- **Request-time system prompt**: `PromptSection`/`SystemPrompt` live in core;
  the loop assembles sections per model turn from the configured prompt,
  `Hook::on_system_prompt`, and the system-prompt middleware chain, renders
  them into `ModelRequest.system`, and never stores a `Role::System` transcript
  message in v2. Sessions record change-driven `PromptSnapshot` entries with
  the rendered prompt, sections, active tool names, changed section ids, and a
  tool-list change flag.
- **Hooks and middleware**: `HookEvent` is a fixed serde-tagged enum plus a
  notification-only `HookEvent::Custom { name, payload }`; `Hook` keeps
  intercept/transform methods and adds `on_system_prompt` and `on_event`.
  `HookDecision` is `Continue`/`Deny`/`Ask`. A second `Middleware` trait wraps
  onion-style call chains at `model_call`, `tool_call`, `compaction`, and
  `system_prompt`, composed in registration order by `MiddlewareRegistry`
  with repeatable `ModelCallNext` continuations.
- **Content blocks**: `ContentBlock` has text, thinking, tool call, tool
  result, `Media { kind, media_type, source, name }`, `Hint`, and
  `Custom { kind, data }`; legacy `image` JSON deserializes into `Media` and
  media sources can be inline base64, URL, or `Artifact(ArtifactRef)`.
  `AgentInput` carries content blocks into `Agent::run`, steering and
  `Hook::transform_input`. See [Multimodal media contract](2026-12-16-multimodal-media-contract.md).
- **Structured errors, panic isolation and retry**: `LoomError` is a structured
  `{ kind, message, retryable, retry_after_ms, http_status, provider_code,
  phase, details }` value with `ErrorKind`/`ErrorPhase`; panics in tools become
  error results and panics in hooks/middleware/providers end the run with an
  `internal` error; `RetryMiddleware` is the single retry owner around the model
  call (providers make one attempt and classify). See
  [Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md).
- **Stateless suspension**: pending interactions (`PendingInteraction` with
  tool-approval or user-input kinds) and `InteractionResolution`
  (`Approved`/`Denied`/`Answered`) are plain values persisted as session
  entries and reconstructed by projection; the core loop holds no resumable
  agent state. `UserInputBroker::request_user_input` is the async point for
  free-form questions (for example the coding-agent `ask_user` tool) and fails
  closed when no client can answer.
- **Permissions**: sync `PermissionPolicy::evaluate` and async
  `PermissionBroker::request_approval` over `PermissionRequest` with
  `Allow`/`Ask`/`Deny` decisions and builtin modes `default`, `accept-edits`,
  `bypass`, `dont-ask`. `loom-policy` `PermissionRule` matchers support tool
  name/`*`, `argument_contains`, `command` globs, and `path` globs; the
  coding-agent `[[permissions.rules]]` come only from the user config layer
  (see [Permission model](2026-12-16-permission-model.md)).
- **Toolkit and output budget**: `ToolGroup`/`Toolkit` expose default-active
  groups and a `tool_search` meta-tool that activates groups on demand;
  `OutputBudgetConfig` and `apply_output_budget` truncate oversized tool
  results and spill the original as an `Artifact` through the `BlobStore`
  trait. `ToolContext` carries an optional update sender so tools stream
  `AgentEvent::ToolExecutionUpdate` progress; `ToolResult` carries an optional
  structured `error`.
- **Compaction middleware**: `CompactionTrigger` (`Threshold`/`Overflow`/`Manual`)
  and `CompactionHandler` are core contracts; `CompactionMiddleware` performs
  the proactive threshold check and overflow-recovery retry loop around the
  model call and emits `CompactionStart`/`CompactionEnd` lifecycle events.
  `ErrorKind::ContextOverflow` plus the `is_context_overflow()` message
  heuristic classify overflow.
- **Structured output**: `ModelParams.response_schema` is an optional JSON
  schema; `Agent::run_structured<T>` adds a `final_answer` tool, parses a
  plain-text fallback (raw/fenced JSON or first `{` to last `}`), and retries
  only schema-validation failures up to three attempts. Provider support is
  native where available and falls back to the tool/text path otherwise. See
  [Harness completion](2026-12-16-harness-completion.md).
- **Sub-agent delegation**: core ships `SubagentRuntime` with
  `SubagentLimits { max_concurrent: 4, max_turns: 20 }`, a cancellation-aware
  semaphore, `ChildAgentRunner`, `ChildSessionLauncher`, and
  `SubagentOutcome`; the runtime is single-level and holds the concurrency
  permit across the child run and lifecycle events.
- **PA and sub-agent contracts**: narrow `Workspace`, `MemoryBackend`,
  `Scheduler`, and sub-agent session/mailbox/event types live in core; I/O
  implementations stay in app crates.
- **Observability**: core and provider libraries emit `tracing` debug spans
  (`agent.run`/`agent.turn`/`model.call`, `tool.call`, `provider.request`)
  and debug events only; they do not install subscribers or exporters, leaving
  that to host apps.

### Session v2 and migration

JSONL stays the canonical append-only event log. Entries always serialize
schema version `v` (`CURRENT_SCHEMA_VERSION = 2`); legacy entries without `v`
default to version 1 and migrate at parse time. A root v1 `Message` with role
`System` becomes a legacy `PromptSnapshot` (`legacy-system`/`System` section,
empty tool list), mid-transcript System reminders become `[legacy system]`
user messages, entries from a newer schema are rejected, and all entries stamp
`v = 2`. New entry kinds are
`branch_summary`, `usage`, `prompt_snapshot`, `pending_interaction`,
`interaction_resolved`, and namespaced `custom`; `Compaction` gains
`tokens_before` and the inclusive `first_kept_entry_id` boundary alongside the
legacy exclusive `replaces_up_to`. Projection skips `System` messages
defensively, renders branch summaries as user messages, and applies the last
compaction on the path using the inclusive boundary when present. See
[Session v2 schema](2026-12-16-session-v2-schema.md).

### Compaction v2

Compaction is split: algorithms stay in `loom-session` and loop control lives
in core `CompactionMiddleware`. The session side adds usage-driven decisions
(`needs_compaction_with_usage`: effective prompt tokens
(`Usage::prompt_tokens()`, input plus cache read/creation; the OpenAI adapter
normalizes its inclusive `prompt_tokens` to the exclusive convention) win over
the character estimate), full and partial planning, summarizer instructions,
deterministic in-memory micro-compaction of old tool results, branch-summary
helpers, and `first_kept_entry_id`. The coding agent supplies
`CodingCompactionHandler` (usage-driven, skips re-compaction before a fresh
compacted context has been attempted, force-compacts on overflow) and
`ProviderSummarizer`. Tool context adds the enabled toolkit groups, output
budget, content-addressed `FileBlobStore`, and `loom-resources` skill loading;
`[tools] active_groups` selects the initially active builtin groups and MCP
servers contribute deferred `mcp:<server>` groups. The coding agent also applies
`microcompact_messages` with defaults (`keep_turns = 2`,
`max_tool_result_chars = 2000`) to the request projection only, preserving
media blocks inside truncated tool results, and token estimation counts media
via the core per-kind constants. Branch summaries support
`fork_with_summary`. See
[Compaction and tool context](2026-12-16-compaction-and-tool-context.md).

### Providers

`loom-providers` ships a static capability catalog (`ModelCatalog::builtin`)
with `ModelInfo` separating declared and effective capabilities (context
window, max output, input/output modalities, tool call, reasoning, prompt
caching, optional pricing), config overrides clamped to effective values, and
cost estimation from usage. `ModelCatalog::builtin` is augmented in the coding
agent by configured `[providers.<name>]` models (`anthropic`, `openai`,
`openai-compatible`, `openai-responses`) and `[models.<id>]` overrides; model
params carry optional `response_schema` and `thinking`, where thinking levels
`off`/`low`/`medium`/`high` map to disabled/1024/4096/8192 budget tokens and are
clamped below `max_tokens`. Adapters are Anthropic Messages, OpenAI Chat
Completions, and OpenAI Responses (`OpenAiResponsesProvider`, provider name
`openai-responses`, base `https://api.openai.com/v1`); Anthropic accepts
`with_prompt_cache(bool)` which adds at most two ephemeral cache breakpoints
(system prompt and the last mapped content block of the last message), OpenAI
kinds do not consume the prompt-cache flag, and prompt-caching resolution is
provider `prompt_cache`, then top-level `prompt_cache`, then catalog
capability. `response_schema` maps to OpenAI `response_format` (Chat) or
`text.format` (Responses, strict mode off); Anthropic ignores it. Media
handling is a per-adapter matrix: validation checks media types
(png/jpeg/gif/webp), base64/URL shape, and per-provider byte limits including
nested tool results; capability gating rejects media whose modality a model
does not declare; Anthropic supports images and PDF documents with an
error-tool-result split, OpenAI supports images and hoists tool-result media to
a user message (Responses uses input-part arrays), and audio/video return
`UnsupportedMedia`. Adapters make one attempt per call and classify failures
into structured `LoomError`s (retryability, `Retry-After` as
integer/fractional seconds or HTTP-date, status, provider code, phase); retry
policy lives in core `RetryMiddleware`, and overflow responses are
reclassified to `ContextOverflow`. See
[Harness completion](2026-12-16-harness-completion.md).

### Resources and skills

`loom-resources` discovers user skills (`config_dir/skills/<name>/SKILL.md`
with frontmatter `name`/`description`) and prompt templates
(`config_dir/prompts/*.md`), and project skills/templates under
`.loom/skills` and `.loom/prompts` only when the project is trusted. Project
resources override user resources by name; load errors are collected rather
than fatal. Only skill metadata is injected into the system prompt; the
`Skill` tool loads the full body on demand. Prompt templates render `{{key}}`
placeholders (leaving unmatched placeholders intact) and positional
`$1`..`$9`/`${N}`/`${N:-default}` arguments through `render_args`. The coding
agent adds context instruction files (`AGENTS.md` hierarchy plus `SYSTEM.md`
and `APPEND_SYSTEM.md`, re-read per model call), runs templates as
`/<name> [args]`, and provides `/init` to create or update `AGENTS.md`.
See [Compaction and tool context](2026-12-16-compaction-and-tool-context.md).

### Lua extension v2

`loom-script` keeps table-style registration and adds: Lua event names mapped
1:1 to core hook events (including `on_system_prompt` and notification-only
`on_event`), decision tables (`continue`/`modify`/`deny`/`ask`) with legacy
return forms preserved, `append_entry` persistence through an app-provided
`EntrySink`, `ExtensionOptions` with `ExtensionCapabilities` for
`category:value` requirements, `manifest.toml` package discovery with
`requires` gating, and a reload-generation guard that rejects stale
`append_entry` calls. See [Lua extension v2](2026-12-16-lua-extension-v2.md)
and the original
[Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md).

### MCP client

`loom-mcp` speaks JSON-RPC over stdio (newline-delimited) and streamable HTTP
(session-id propagation, SSE responses, app-owned OAuth token store trait),
lists tools with guarded cursor pagination, and exposes `McpToolAdapter`,
`adapt_tools`, and `select_tools`. Adapters execute sequentially because
remote tools may mutate server state, expose a configurable request timeout
(default 120 s) as the tool timeout, classify JSON-RPC/transport/HTTP errors,
map image/audio results to media blocks, and forward `notifications/progress`
as tool updates. The coding agent wires configured servers from
`<config dir>/mcp.json` plus trusted `<workspace>/.loom/mcp.json`, exposes
`mcp__<server>__<tool>` tools in deferred `mcp:<server>` groups with a
`read_resource` tool, connects in the background with a 10-second timeout, and
stores OAuth tokens in `<config dir>/mcp-auth.json`; `/mcp` lists and edits
servers. See [MCP client](../feature/2026-12-16-mcp-client.md).

### Coding-agent integration

`loom-coding-agent` wires the v2 surfaces into the `loom` CLI: built-in tools
(including `ask_user` and `delegate`) plus `enter_plan_mode`/`exit_plan_mode`,
tool groups (`files`, `search`, `shell`, `planning`) with `tool_search`,
`[tools] active_groups`, `CodingPermissionPolicy` over `PolicyEngine` with
plan-mode tightening, user-layer `[[permissions.rules]]` with REPL
always-allow persistence, config `permission_mode` defaulting to `bypass` when
omitted, `ChannelPermissionBroker`/`ChannelUserInputBroker` persisting
pending/resolved interaction entries and the REPL approval/user-input prompts,
`/mode`, `/plan`, `/model`, `/sessions`, `/fork`, `/compact`, `/thinking`,
`/cost`, `/mcp`, and `/init` commands, `PlanPromptHook` refreshing the
persisted `.loom/plans/<session>.md` plan section each model call,
`ContextPromptHook` re-reading instruction files each model call, prompt
templates and `/init`, prompt snapshots recorded per turn,
`CodingCompactionHandler` middleware plus request-only microcompaction,
`FileBlobStore` under `.loom/blobs`, `MediaMiddleware` (artifact resolution +
capability gate) outermost in the model-call chain before `RetryMiddleware` and
`CompactionMiddleware`, `@path` attachments in the REPL, image-returning `Read`
and streaming `Bash` tools, dynamic thinking levels, prompt caching, cost
reports and snapshot usage summaries, layered `[retry]`/`[tools]`/`[media]`/
`[subagent]` settings, custom `[providers.<name>]`/`[models.<id>]` config,
resources/skills loading with `trust_project`, MCP wiring, subagent
delegation with fresh child sessions and optional git worktrees, the extension
host with `SessionEntrySink` and coding-agent capabilities, headless
`--print`/`--output-format`, and `loom --app-server` serving the JSON-RPC
protocol over stdio in the same workspace. `trust_project`, `permission_mode`,
and `permissions` are taken only from the user config layer; the project
`.loom/config.toml` layer cannot grant trust, weaken permission mode, or define
permission rules. `LOOM_CONFIG_DIR` overrides the user resource directory
(instruction files, skills, prompts, `mcp.json`, `mcp-auth.json`) while the
user `config.toml` path stays `~/.config/loom/config.toml`.
See [Permission model](2026-12-16-permission-model.md),
[Compaction and tool context](2026-12-16-compaction-and-tool-context.md),
[MCP client](../feature/2026-12-16-mcp-client.md), and
[JSON-RPC app-server protocol](2026-12-16-app-server-protocol.md).

### Personal-assistant reference

`loom-pa` provides minimal reference implementations of the PA contracts:
`LocalWorkspace`, file-backed JSONL `FileMemoryBackend`, `MemoryMiddleware`
(system section recall from the last user message), `InProcessScheduler`, and
`PersonalAssistant` (responds, records exchanges in memory, handles scheduled
triggers), plus an offline `pa_demo` example that drives two turns, a trigger,
and a memory recall readout through `ScriptedProvider`. See
[PA contracts and reference implementation](2026-12-16-pa-contracts-and-reference.md).

## Alternatives considered

**Prioritize the coding agent first and leave PA contracts for later.**
Rejected: the shared skeleton already serves both, and defining PA narrow
contracts in v2 avoids incompatible abstractions later; coding-agent features
get implementation-level validation while PA gets contract-level plus minimal
local reference implementations.

**Keep system prompt in the transcript with pi-style section diff events.**
Rejected: sessions bloated with prompt text; request-time section assembly with
persisted change snapshots solves bloat, replay, and prompt-cache invalidation
analysis at once.

**Put compaction in core or in the app.** Rejected: overflow recovery is loop
control flow and belongs in a core middleware; message summarization is a
session data transform and stays in `loom-session`.

**Single all-in-one event hook trait with interception at every point.**
Rejected in favor of two layers: event hooks for notification/interception and
middleware for onion-style wrapping.

**Plan mode as a framework mode.** Rejected: plan files and
`enter_plan_mode`/`exit_plan_mode` tool semantics are coding-product concerns;
the framework provides the mode-permission-tightening and suspend/resume
mechanics.

**New SQLite session format.** Rejected: JSONL remains append-only,
human-auditable, and supports fork/rewind without rewriting history.

**Long-lived serializable `AgentState` object.** Rejected: the session event
log is the single source of truth; pending interactions are entries and agents
can be rebuilt per request.

**MCP over all transports including legacy SSE, or stdio only.** Rejected:
stdio + streamable HTTP + OAuth covers local and remote mainstream cases
without compatibility baggage.

**Project-local resources loaded without trust.** Rejected: aligns with
pi/ZCode trust gating; project resources require trust before loading.

**Separate `loom-contracts` crate.** Rejected: contracts stay in `loom-core`
as in v1; heavy dependencies live in separate crates (`loom-mcp`,
`loom-policy`, `loom-resources`).

## Verification

- `cargo test --workspace` covers the non-scripting workspace tests, including
  `loom-protocol` wire tests, `loom-app-server` in-memory pipe tests (including
  control methods, durable journal replay, user input, and usage summaries),
  `loom-evals` scenario-runner tests, and coding-agent integration suites
  (`permission_rules`, `ask_user`, `context_files`, `headless`, `mcp_*`,
  `subagent_delegate`, `thinking_cost`, `structured_output` in core, and
  `custom_providers`).
- `cargo test -p loom-coding-agent --features scripting` covers the
  feature-gated Lua integration tests, including the `--app-server` end-to-end
  tests.
- `cargo clippy --workspace --all-targets -- -D warnings` is clean.
- `python3 tools/check_file_size.py` passes the 1000-line Rust file ratchet.
- `python3 tools/verify_agent_notes.py` verifies notes and archive seals.
- `cargo run -p loom-pa --example pa_demo` runs the offline PA demo.
- `cargo run -p loom-evals -- evals/` runs the shipped offline eval scenarios.
- All tests are offline: `ScriptedProvider`, wiremock, and tempfile fixtures;
  no live API calls.

## Deferred

- Mid-run sub-agent mailbox messaging, team orchestration, and scheduling;
  shipped delegation is single-level `SubagentRuntime` with fresh child
  sessions and optional git worktrees.
- Durable workflows and task graphs.
- Plugin marketplace/installer and richer extension package management.
- Channels/IM gateways, cron service, and multi-tenancy.
- `loom-tui` and `loom-app` frontends.
- Audio/video provider encoding, automatic image resize, blob store garbage
  collection, provider URL fetching, and mid-stream model recovery.
- Multi-workspace app-server routing and server-initiated protocol requests;
  durable event journals ship as an opt-in bounded replay cache
  (`ServerConfig::with_journal_dir`).
- Virtual models, realtime modalities, and provider OAuth browser flow.
- Provider adapters beyond Anthropic and OpenAI Chat/Responses (for example
  Google and Bedrock).
- Sandboxed tool or process isolation for untrusted commands; permission rules
  and approval prompts remain policy and UX controls over host execution.
- RAG/knowledge-base retrieval is out of scope for the agent harness; document
  ingestion, indexing, and retrieval belong to host applications.

## Consequences

- Two downstream product classes now build on one framework: coding agents and
  personal assistants share the loop, contracts, compaction, permissions, and
  extension points, while I/O, UI, and provider specifics stay out of
  `loom-core`.
- Moving the system prompt to request-time sections removes transcript bloat and
  makes prompt changes auditable through `PromptSnapshot` entries, at the cost
  of a projection/migration path and snapshot helpers in session storage.
- The hook + middleware split gives apps both simple interception and onion
  wrapping, but adds two composition surfaces the coding agent and Lua layer
  must keep ordered consistently.
- Permissions are fail-closed at the core point (an unresolved `Ask` is denied),
  while the coding agent keeps backward compatibility by defaulting an omitted
  `permission_mode` to `bypass`; callers wanting prompts must opt in.
- Maintaining both the legacy exclusive compaction boundary and the v2
  inclusive `first_kept_entry_id` keeps old sessions readable and makes the
  boundary semantics explicit for new code.
- v1 sessions migrate automatically to v2 entries; archived v1 notes stay frozen
  as design history while active notes describe the v2 baseline.
- Headless output, MCP wiring, subagent delegation, rules, prompt templates,
  controls, and evals extend the coding agent and app-server crates without
  moving I/O, protocol, or UI concerns into `loom-core`; libraries emit only
  `tracing` spans and leave subscriber/export setup to host applications.
