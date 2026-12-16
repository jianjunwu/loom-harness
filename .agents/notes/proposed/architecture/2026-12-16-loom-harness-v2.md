# Agent Note: loom-harness v2 architecture

Status: proposed

## Problem

v1 proved the core loop, JSONL tree session store, provider adapters, Lua
extension layer, and a dogfood coding-agent CLI, but it only has to satisfy one
consumer. The next step is to make `loom-harness` a general agent harness
framework that supports two downstream product classes: a ZCode-style coding
agent and a QwenPaw-style personal assistant. Reference surveys of pi,
AgentScope, ZCode, and QwenPaw show a wide gap between v1 and the contracts
those products require: lifecycle hooks and middleware, request-time system
prompt assembly, usage-driven compaction and overflow recovery, permission and
approval, skills and on-demand tool loading, MCP, a capability-first model
catalog, suspendable interactions, and personal-assistant contracts (memory,
workspace isolation, triggers).

The v1 core architecture is recorded in
[loom-harness core architecture](../../implemented/architecture/2026-12-16-loom-harness-architecture.md)
and the scripting layer in
[Embedded Lua scripting extension layer](../../implemented/architecture/2026-12-16-scripting-extension-layer.md).
This note proposes the v2 baseline that supersedes the v1 transcript, hook,
prompt, and session-entry decisions.

## Proposal

`loom-harness` v2 is a framework-layer release: contracts and libraries, with a
minimal reference CLI for vertical validation. Product-grade TUI, channels/IM
gateways, cron services, and multi-tenant servers stay downstream
(`loom-tui`/`loom-app`) or later milestones.

### Scope and breaking changes

- v2 is the framework layer only: contracts + libraries + minimal reference CLI
  validation; no product TUI/app/channel/scheduler implementations.
- Breaking changes to v1 contracts are allowed as a major version
  (`AgentEvent`, `Hook`, `Message`, `Tool`, `ModelProvider`, session entries).
  Architectural invariants are kept: `loom-core` stays I/O-free and light,
  `Tool` remains object-safe, emitted `AgentEvent`s are immutable,
  `ToolSpec.timeout` stays `Option` with no global default, Lua extensions
  stay trusted and unsandboxed, WASM stays ruled out.
- No compatibility/alias layers for v1; one-shot migration.

### Shared skeleton (V2.0 must-have)

All of these are shared by the coding-agent and personal-assistant consumers:

- **Core lifecycle surface**: fixed `HookEvent` enum plus a notification-only
  `HookEvent::Custom { name, payload }` escape hatch; existing `Hook` trait
  retains intercept/transform methods and gains `on_system_prompt` and
  `on_event`; a second `Middleware` trait provides onion wrapping at four
  points (`model_call`, `tool_call`, `compaction`, `system_prompt`), composed
  by a `MiddlewareRegistry` chain.
- **System prompt sections**: the system prompt leaves the transcript.
  `PromptSection`/`SystemPrompt` live in `loom-core`; the request-time prompt
  is assembled from sections, transformed by hooks and the system-prompt
  middleware chain, rendered into `ModelRequest.system`, and recorded in the
  session only as change-driven `PromptSnapshot` entries (including tool
  list changes).
- **Stateless suspension**: the core loop is stateless. Pending interactions
  (tool approval, user input) and their resolutions are persisted as session
  entries and reconstructed by projection; agents can be rebuilt per request.
- **Messages and content blocks**: `ContentBlock` gains `Hint` and `Custom`
  variants; `Image` already exists and v2.0 adds image input support in
  providers only (File/Audio/realtime deferred).
- **Context and compaction v2**: compaction algorithm stays in `loom-session`;
  trigger and overflow-recovery retry loop live in a core middleware;
  real `usage.inputTokens` drives decisions with estimation fallback;
  compaction supports full/partial/micro compaction, instructions, overflow
  recovery, branch summaries, and `firstKeptEntryId`.
- **Tool execution model**: `ToolExecutionUpdate` streaming, output budget
  contract plus an `ArtifactStore` trait (app implements I/O), `ToolGroup`
  declarations and on-demand activation protocol with a `ToolSearch` meta-tool
  (pure logic in core), skills metadata-first loading.
- **Permissions and approval**: `loom-policy` rule engine (allow/ask/deny rules,
  dangerous-command checks), sync policy point plus async `PermissionBroker`
  trait and fail-closed behavior in `loom-core`, built-in modes `default`,
  `accept-edits`, `bypass`, `dont-ask` that are registerable/extensible;
  plan mode is a coding-agent feature built from an extension mode, the
  `EnterPlanMode`/`ExitPlanMode` tools, plan persistence, and exit approval.
- **Resources and skills**: reuse the `SKILL.md` + YAML frontmatter convention;
  user-level and project-level discovery directories; project resources
  require trust; skills inject metadata only and load bodies via a `Skill`
  tool; extension packages declare capability boundaries in a TOML manifest.
- **Providers**: capability-first static embedded model catalog (declared vs
  effective runtime capability), app-config overrides, model routing/fallback,
  thinking levels, prompt-cache keepalive/stats, token/cost accounting, image
  input scaling/limits; more providers (Google, Bedrock, Vertex, OpenAI
  compatible, OAuth credential resolution).
- **Session**: JSONL stays the canonical format; entries carry a schema version
  and load-time migration; new entries `branch_summary`, `usage`,
  `prompt_snapshot`, `pending_interaction`, `interaction_resolved`, and
  namespaced `custom`; event log remains the source of truth, rewind/fork
  never delete history, compaction only changes the model-visible chain.
- **MCP client**: new crate `loom-mcp` with stdio and streamable HTTP plus
  OAuth (token persistence via an app-provided trait); no legacy SSE, no
  connection-pool tuning, no MCP marketplace.
- **Extensions (Lua)**: existing table-style registration retained and
  extended so Lua event names map 1:1 to Rust hook events; decision tables
  (`continue`/`modify`/`deny`/`ask`); `append_entry` persistence; reload
  generation guard; manifest `requires` gating.
- **Sub-agent minimal contract**: types/traits for child session creation
  (fresh/fork), parent-child records, message mailbox, and terminal
  notification events only; scheduling and orchestration ship in v2.1.
- **Personal-assistant contracts**: narrow `MemoryBackend`, `Workspace`, and
  trigger/scheduling contracts in `loom-core` plus minimal local reference
  implementations (file-backed memory, in-process scheduler) and a minimal PA
  example for validation; channels/IM gateways, cron services, and
  multi-tenancy remain app-layer.

### Crate ownership

- `loom-core`: contracts only, zero I/O — messages/blocks, prompt sections,
  hooks/events, middleware, interactions, permission decision/broker types,
  tool groups/output budget/`ArtifactStore` trait, `MemoryBackend`/`Workspace`
  traits, sub-agent contract types.
- `loom-session`: JSONL store, schema version/migration, projection,
  compaction v2 algorithms, prompt-snapshot and interaction helpers.
- `loom-providers`: adapters, static capability catalog, image encoding,
  usage/cost accounting.
- `loom-script`: Lua extension layer v2.
- `loom-mcp` (new): MCP client.
- `loom-policy` (new): permission rule engine and tool guard.
- `loom-coding-agent`: reference coding app, implementation-level validation
  (permission modes, plan mode, skills, `ToolSearch`, compaction v2, prompt
  assembly), plus a minimal PA example.

### Milestones and acceptance

- **M0 contracts foundation**: content-block extensions; `HookEvent` enum +
  `Custom`; `Hook` + `Middleware`; system-prompt sections + snapshot/diff
  entries; stateless suspension model; session entries + schema migration.
- **M1 context and tools**: compaction v2; output budget/artifact/tool groups/
  `ToolSearch`; skills/resources + trust; image input + provider capability
  catalog.
- **M2 permissions and extensions**: `loom-policy`, `PermissionBroker`, modes;
  Lua extension v2; coding-agent permission modes + plan mode.
- **M3 ecosystem and PA**: `loom-mcp`; sub-agent minimal contract; PA contracts
  + minimal reference implementations + example.
- **M4 close-out**: coding-agent deep integration, offline regression tests,
  architecture notes and `CLAUDE.md` updates, workspace version bump to
  `2.0.0`.

Acceptance: all capabilities carry offline regression tests
(`ScriptedProvider`/fixtures/wiremock, no live calls); the coding agent
validates implementation-level contracts; the minimal PA example validates the
PA contracts; `cargo test --workspace`, `cargo clippy --all-targets -- -D
warnings`, `python tools/check_file_size.py`, and `python
tools/verify_agent_notes.py` are clean. Architecture docs are written as
subsystem notes under `proposed/` and moved to `implemented/` as they ship.

## Alternatives considered

**Prioritize the coding agent first and leave PA contracts for later.**
Rejected: the shared skeleton already serves both, and defining PA narrow
contracts in v2.0 avoids incompatible abstractions later; coding-agent
features get implementation-level validation while PA gets contract-level plus
minimal local reference implementations.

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

**Plan mode as a framework mode.** Rejected: plan plan files and
`Enter`/`ExitPlanMode` tool semantics are coding-product concerns; the
framework provides the mode-permission-tightening and suspend/resume mechanics.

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
`loom-policy`).

## Acceptance criteria

- M0–M4 deliverables above are implemented with offline regression tests.
- v1 transcripts (without schema version, System message entries) load and
  migrate to v2 entries, and projection is System-message-free.
- `loom-core` has no new I/O dependencies; `loom-mcp` and `loom-policy` are
  independent crates.
- All four gates pass: workspace tests, clippy `-D warnings`, file-size ratchet,
  agent-notes verification.

## Risks

- The v2 event and middleware surface is large; over-abstracting before
  consumers exercise it is the main risk. Mitigate by shipping in milestone
  slices with two vertical validations.
- Breaking v1 contracts requires migrating `loom-coding-agent` and
  `loom-script` in the same release; no compatibility alias layer is kept.
- PA contracts validated only by minimal reference implementations may still
  hide real integration friction; the PA example is the early warning.
- Schema migration must preserve old sessions; corrupted files continue to
  surface as `LoomError::Session`.
- Middleware onion composition in Rust must stay object-safe and
  Send-friendly; the chain design (`FnOnce` continuations returning boxed
  futures) should be tested for cancellation and error paths.
- Trust gating and permission rules add friction and are policy-sensitive;
  fail-closed defaults and offline fixtures are required.
