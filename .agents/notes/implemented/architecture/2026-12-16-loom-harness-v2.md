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
multi-tenant servers stay downstream or later milestones.

Subsystem details live in:

- [Session v2 schema](2026-12-16-session-v2-schema.md)
- [Compaction and tool context](2026-12-16-compaction-and-tool-context.md)
- [Permission model](2026-12-16-permission-model.md)
- [Lua extension v2](2026-12-16-lua-extension-v2.md)
- [PA contracts and reference implementation](2026-12-16-pa-contracts-and-reference.md)
- [MCP client](../feature/2026-12-16-mcp-client.md)

### Scope and breaking changes

- v2 is the framework layer only: contracts, libraries, and minimal reference
  validation; no product TUI/app/channel/scheduler implementations.
- Breaking changes to v1 contracts were taken in place (`AgentEvent`, `Hook`,
  `Message`, `Tool`, `ModelProvider`, session entries); no compatibility alias
  layer is kept and v1 sessions load through one-shot schema migration.
- Architectural invariants are kept: `loom-core` stays I/O-free and light,
  `Tool` remains object-safe, emitted `AgentEvent`s are immutable,
  `ToolSpec.timeout` stays `Option` with no global default, Lua extensions
  stay trusted and unsandboxed, and WASM plugin runtimes stay ruled out.
- The workspace crate version is unchanged at `0.1.0`; the v2 generation is a
  design baseline, not a semver bump.

### Crate map

- `crates/loom-core` — contracts only, zero I/O: messages/content blocks
  (`Hint`/`Custom` added), prompt sections, hooks and `HookEvent`, middleware
  onion, pending interactions, permission decision/policy/broker types, tool
  groups, output budget and `ArtifactStore` trait, compaction trigger/handler
  middleware, memory/workspace/scheduler/sub-agent contracts.
- `crates/loom-session` — JSONL tree store with schema version 2 and load-time
  migration, System-free projection, compaction v2 algorithms, prompt snapshots,
  usage and interaction helpers, micro-compaction, branch summaries.
- `crates/loom-providers` — Anthropic/OpenAI HTTP adapters, retries/SSE,
  capability-first static model catalog with declared vs effective
  capabilities, pricing/cost estimation, and image request validation.
- `crates/loom-script` — Lua extension layer v2 behind `scripting`.
- `crates/loom-policy` — permission rule engine, dangerous-command heuristic,
  and guarded tool wrapper.
- `crates/loom-resources` — `SKILL.md` and prompt-template discovery with
  project trust, plus the `Skill` tool.
- `crates/loom-mcp` — MCP client for stdio and streamable HTTP with tool
  adapters.
- `crates/loom-coding-agent` — dogfood CLI plus library integration of the v2
  surfaces (permissions, plan mode, approval broker, artifacts, resources,
  compaction middleware, toolkit groups, extension host).
- `crates/loom-pa` — minimal personal-assistant reference implementations and
  offline `pa_demo` example.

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
- **Content blocks**: `ContentBlock` adds `Hint` and `Custom { kind, data }`
  alongside text, thinking, tool call, tool result, and image blocks.
- **Stateless suspension**: pending interactions (`PendingInteraction` with
  tool-approval or user-input kinds) and `InteractionResolution`
  (`Approved`/`Denied`/`Answered`) are plain values persisted as session
  entries and reconstructed by projection; the core loop holds no resumable
  agent state.
- **Permissions**: sync `PermissionPolicy::evaluate` and async
  `PermissionBroker::request_approval` over `PermissionRequest` with
  `Allow`/`Ask`/`Deny` decisions and builtin modes `default`, `accept-edits`,
  `bypass`, `dont-ask`.
- **Toolkit and output budget**: `ToolGroup`/`Toolkit` expose default-active
  groups and a `tool_search` meta-tool that activates groups on demand;
  `OutputBudgetConfig` and `apply_output_budget` truncate oversized tool
  results and spill the original through the `ArtifactStore` trait.
- **Compaction middleware**: `CompactionTrigger` (`Threshold`/`Overflow`) and
  `CompactionHandler` are core contracts; `CompactionMiddleware` performs the
  proactive threshold check and overflow-recovery retry loop around the model
  call. `LoomError::ContextOverflow` plus message heuristics classify overflow.
- **PA and sub-agent contracts**: narrow `Workspace`, `MemoryBackend`,
  `Scheduler`, and sub-agent session/mailbox/event types live in core; I/O
  implementations stay in app crates.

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
budget, file-backed artifact store, and `loom-resources` skill loading. See
[Compaction and tool context](2026-12-16-compaction-and-tool-context.md).

### Providers

`loom-providers` ships a static capability catalog (`ModelCatalog::builtin`)
with `ModelInfo` separating declared and effective capabilities (context
window, max output, input/output modalities, tool call, reasoning, prompt
caching, optional pricing), config overrides clamped to effective values, and
cost estimation from usage. Image validation checks media types
(png/jpeg/gif/webp), base64 shape, and per-provider byte limits for blocks
including nested tool results. Retries remain exponential with integer-second
`Retry-After` clamping; overflow errors surface through provider error
messages and are classified by `LoomError::is_context_overflow`.

### Resources and skills

`loom-resources` discovers user skills (`config_dir/skills/<name>/SKILL.md`
with frontmatter `name`/`description`) and prompt templates
(`config_dir/prompts/*.md`), and project skills/templates under
`.loom/skills` and `.loom/prompts` only when the project is trusted. Project
resources override user resources by name; load errors are collected rather
than fatal. Only skill metadata is injected into the system prompt; the
`Skill` tool loads the full body on demand. Prompt templates render
`{{key}}` placeholders and leave unmatched placeholders intact.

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
remote tools may mutate server state. See
[MCP client](../feature/2026-12-16-mcp-client.md).

### Coding-agent integration

`loom-coding-agent` wires the v2 surfaces into the `loom` CLI: built-in tools
plus `enter_plan_mode`/`exit_plan_mode`, tool groups (`files`, `search`,
`shell`, `planning`) with `tool_search`, `CodingPermissionPolicy` over
`PolicyEngine` with plan-mode tightening, config `permission_mode` defaulting
to `bypass` when omitted, `ChannelPermissionBroker` persisting pending/resolved
interaction entries and the REPL approval prompt, `/mode` and `/plan`
commands, `PlanPromptHook` refreshing the persisted `.loom/plans/<session>.md`
plan section each model call, prompt snapshots recorded per turn,
`CodingCompactionHandler` middleware, `FileArtifactStore` under `.loom/artifacts`
when `output_budget_chars` is set, resources/skills loading with `trust_project`,
and the extension host with `SessionEntrySink` and coding-agent capabilities.
`trust_project` and `permission_mode` are taken only from the user config
layer; the project `.loom/config.toml` layer cannot grant trust or weaken
permission mode.
See [Permission model](2026-12-16-permission-model.md) and
[Compaction and tool context](2026-12-16-compaction-and-tool-context.md).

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

- `cargo test --workspace` covers the non-scripting workspace tests.
- `cargo test -p loom-coding-agent --features scripting` covers the
  feature-gated Lua integration tests.
- `cargo clippy --workspace --all-targets -- -D warnings` is clean.
- `python3 tools/check_file_size.py` passes the 1000-line Rust file ratchet.
- `python3 tools/verify_agent_notes.py` verifies notes and archive seals.
- `cargo run -p loom-pa --example pa_demo` runs the offline PA demo.
- All tests are offline: `ScriptedProvider`, wiremock, and tempfile fixtures;
  no live API calls.

## Deferred

- Sub-agent orchestration runtime and scheduling (v2.1); only contract types
  and traits ship in v2.
- Durable workflows and task graphs.
- Plugin marketplace/installer and richer extension package management.
- Channels/IM gateways, cron service, and multi-tenancy.
- `loom-tui` and `loom-app` frontends.
- Virtual models, audio/file/realtime modalities, provider OAuth browser flow,
  and non-integer `Retry-After` parsing.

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
