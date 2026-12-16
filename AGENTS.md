# loom-harness

Library-first Rust agent harness framework serving coding agents and personal
assistants: a pi-style minimal agent loop plus provider-agnostic message, tool,
event, hook, middleware, permission, and context contracts. Core owns the loop
and contracts; apps own persistence, providers, tools, and UI. Reference
consumers are `loom-coding-agent` and `loom-pa`.

The current design baseline is the v2 architecture generation (the workspace
crate version remains `0.1.0`; v2 is not a semver bump).

Read first: [loom-harness v2 architecture](.agents/notes/implemented/architecture/2026-12-16-loom-harness-v2.md), then subsystem notes [Session v2 schema](.agents/notes/implemented/architecture/2026-12-16-session-v2-schema.md), [Compaction and tool context](.agents/notes/implemented/architecture/2026-12-16-compaction-and-tool-context.md), [Permission model](.agents/notes/implemented/architecture/2026-12-16-permission-model.md), [Lua extension v2](.agents/notes/implemented/architecture/2026-12-16-lua-extension-v2.md), [PA contracts and reference](.agents/notes/implemented/architecture/2026-12-16-pa-contracts-and-reference.md), and [MCP client](.agents/notes/implemented/feature/2026-12-16-mcp-client.md). The archived [loom-harness core architecture](.agents/notes/archived/architecture/2026-12-16-loom-harness-architecture.md) records v1 history.

## Repository layout

```
crates/                Cargo workspace members (crates/*, edition 2024, resolver 3; version 0.1.0)
  loom-core/           Core contracts library; no I/O, light deps only
    src/
      agent.rs         pi-style loop, steering queue, AgentConfig/AgentBuilder, tool/permission gating
      event.rs         AgentEvent, ModelEvent + MessageDelta (wire deltas)
      message.rs       Role, ContentBlock (Text/Thinking/ToolCall/ToolResult/Image/Hint/Custom), Message, Usage, StopReason
      prompt.rs        PromptSection, SystemPrompt, PromptDiff
      provider.rs      ModelProvider trait, ModelRequest (request-time system), ModelParams
      hooks.rs         Hook trait, HookEvent, HookDecision, HookRegistry
      middleware.rs    Middleware trait + MiddlewareRegistry (model_call/tool_call/compaction/system_prompt)
      permission.rs    PermissionMode, PermissionRequest/Decision/Policy/Broker
      interaction.rs   PendingInteraction, InteractionResolution
      tool.rs          Object-safe Tool trait, ToolSpec, ToolContext, ToolDefinition, schema_for
      toolkit.rs       ToolGroup, Toolkit, ToolSearchTool
      output.rs        OutputBudgetConfig, Artifact/ArtifactRef/ArtifactStore, apply_output_budget
      compaction.rs    CompactionTrigger/Handler, CompactionMiddleware, estimate_request_tokens
      memory.rs        MemoryBackend/MemoryItem/MemoryQuery/MemoryEvent, render_memory_section
      scheduler.rs     Scheduler, TriggerKind, ScheduledTrigger, TriggerEvent
      workspace.rs     Workspace trait, WorkspaceInfo
      subagent.rs      Sub-agent contract types (child sessions, mailbox, events)
      cancellation.rs  CancellationToken (parent/child tree, wakers)
      error.rs         LoomError variants (Provider, Tool, Session, Cancel, Config, ContextOverflow)
      testing.rs       ScriptedProvider mock for offline tests
    tests/
      agent_loop.rs    Loop behavior: multi-turn, tools, hooks, cancel, steering
      contract.rs      Serde round-trips and trait contracts
      v2_contract.rs, middleware.rs, compaction_middleware.rs, output_budget.rs,
      toolkit.rs, permission.rs, pa_contracts.rs
  loom-providers/      Anthropic/OpenAI HTTP adapters, retries/SSE, capability catalog, image validation/cost
  loom-session/        JSONL schema v2 store + migration, projection, compaction v2, prompt snapshots, interactions, usage, microcompact, branch summaries
  loom-script/         Lua extension layer v2, behind the `scripting` feature
  loom-coding-agent/   Dogfood CLI and built-in tools (incl. plan mode), permissions/approval, artifacts, resources/skills, compaction middleware
  loom-policy/         Permission rule engine, dangerous-command heuristic, GuardedTool
  loom-resources/      SKILL.md / prompt template discovery with project trust, SkillTool
  loom-mcp/            MCP client (stdio + streamable HTTP, OAuth token-store trait, tool adapters)
  loom-pa/             Personal-assistant reference implementations + pa_demo example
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
cargo test --test agent_loop       # loop behavior
cargo test --test contract         # type/serde contracts
cargo test -p loom-coding-agent --features scripting
cargo run -p loom-pa --example pa_demo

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
- `AgentEvent` is immutable once emitted. `ModelEvent` deltas exist for
  streaming; the terminal `ModelEvent::Message(Message)` is the transcript
  unit.
- `Tool` stays object-safe. `ToolSpec.timeout` is `Option` with no global
  default; `execution_mode` defaults to `parallel`, and if any call in an
  assistant batch declares `sequential`, the whole batch runs sequentially with
  results recorded in assistant source order. `is_read_only` defaults false and
  `is_concurrency_safe` defaults true; `tool_search` is sequential.
- Bad tool arguments and timeouts become `is_error` tool results and the loop
  continues; a non-recoverable model error emits `AgentEvent::Error` and ends
  the turn. `LoomError` (Provider, Tool, Session, Cancel, Config,
  ContextOverflow) lives in `crates/loom-core/src/error.rs`.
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
  `LoomError::is_context_overflow` (`ContextOverflow` variant plus message
  heuristics).
- Runtime extension is Lua via `mlua` in `loom-script` behind the `scripting`
  cargo feature; WASM plugin runtimes are ruled out. Scripts are trusted code
  (no sandbox); `manifest.toml` `requires` are gated by
  `ExtensionCapabilities`, and `append_entry` uses a session-backed
  `EntrySink` with a reload-generation stale-write guard.
- Skills are metadata-first (`SKILL.md` frontmatter, body loaded by the `Skill`
  tool); project resources under `.loom/` load only when `trust_project` is
  enabled (trust is monotonic across config layers).
- MCP lives in `loom-mcp`, not core; adapters default to sequential execution
  and OAuth token persistence is an app-provided `OAuthTokenStore`.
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
  `~/.config/loom/config.toml`; secrets come from env vars
  (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`).
- Commits do not list Claude as collaborator or co-author.

## Testing policy

- Tests are deterministic and offline. `ScriptedProvider` scripts
  `Vec<ModelEvent>` responses and records received `ModelRequest`s; use
  wiremock and tempfile for transport/filesystem tests.
- `crates/loom-core/tests/` covers loop behavior (`agent_loop.rs`),
  contracts (`contract.rs`, `v2_contract.rs`), and the v2 surfaces
  (`middleware.rs`, `compaction_middleware.rs`, `output_budget.rs`,
  `toolkit.rs`, `permission.rs`, `pa_contracts.rs`).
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
- The 1000-line ratchet counts non-comment lines across `src/` and `tests/`;
  growing a baselined file or shrinking one without lowering the baseline both
  fail the gate.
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
