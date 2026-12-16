# Agent Note: Personal-assistant contracts and reference implementation

Status: implemented

## Problem

The v2 framework targets both coding agents and personal assistants, but the
shared PA vocabulary — workspace identity, memory recall, scheduled triggers,
and minimal sub-agent session types — did not exist in v1, and there was no
working non-coding consumer to validate that the core contracts are not
coding-agent-specific. This note is a subsystem record of the
[loom-harness v2 architecture](2026-12-16-loom-harness-v2.md).

## Decision

### Core PA contracts

`crates/loom-core` owns narrow, I/O-free contracts:

- `Workspace` (in `workspace.rs`): `info()` returning `WorkspaceInfo { id,
  name, description: Option<String> }`, `prompt_sections()` (default empty),
  `memory_namespace()` (defaults to `info.id`), and `is_trusted()` (default
  false).
- `MemoryBackend` (in `memory.rs`): async `observe(MemoryEvent)`,
  `recall(MemoryQuery) -> Vec<MemoryItem>`, and `proactive(&str)` (default
  empty). `MemoryItem` carries optional id, text, tags, and metadata;
  `MemoryQuery` carries query text and optional limit; `MemoryEvent` carries
  kind, text, and metadata. `render_memory_section` renders a `memory`/
  `Memory` prompt section with `- {text}` lines, returning `None` when empty.
- `Scheduler` (in `scheduler.rs`): async `register(ScheduledTrigger) ->
  String`, `cancel(&str)`, and `next() -> Option<TriggerEvent>`, with
  `TriggerKind::Interval { seconds }` / `TriggerKind::OneShot { after_seconds }`,
  `ScheduledTrigger { name, kind, payload }`, and `TriggerEvent { trigger_id,
  name, payload }`.
- Minimal sub-agent contract (in `subagent.rs`): `ChildSessionMode::{Fresh,
  Fork}`, `ChildSessionSpec`, `ChildSessionHandle`, `ParentChildRecord`,
  `AgentMessage`, `SubAgentEvent` (`Started`/`Message`/`Completed`/`Failed`),
  `ChildSessionLauncher::spawn_child`, and `AgentMailbox::{send, receive}`.
  Core also ships `SubagentRuntime` (`subagent_runtime.rs`) and
  `ChildAgentRunner` for single-level bounded delegation (default limits 4
  concurrent children and 20 turns per child); mid-run mailbox messaging and
  team orchestration remain deferred.

### `loom-pa` reference implementations

`crates/loom-pa` provides minimal local implementations and a consumer:

- `LocalWorkspace`: stores `WorkspaceInfo`, a root path, a default-untrusted
  flag, and extra prompt sections; builders `with_trusted` and `with_section`.
- `FileMemoryBackend`: append-only JSONL at `<root>/memory.jsonl`, creating
  directories lazily on `observe`; recall reads all lines, scores lowercase
  token substring matches on text/kind, sorts by score then newest line index,
  applies the query limit or default 5, returns `MemoryItem`s with `mem-{index}`
  ids and kind tags; `proactive` recalls with limit 3; malformed lines and I/O
  errors map to a tool-kind structured `LoomError` with the memory-store error
  prefix.
- `MemoryMiddleware`: implements `Middleware::model_call`; takes the most
  recent user message's `Text` and `Hint` blocks as the query, recalls
  best-effort (errors/empty ignored), renders a `# Memory` section, and appends
  it to `request.system` separated by a blank line from existing content.
- `InProcessScheduler`: one tokio task per trigger, `Interval` loops sleeping
  each period, `OneShot` fires once; rejects interval below 1 second as a
  config error, generates simple UUID ids, `cancel` is idempotent for known and
  unknown ids, and `shutdown()` aborts tasks, awaits them, and closes the
  sender so already-queued events drain before `next()` returns `None`;
  registering after shutdown errors.
- `PersonalAssistant`: stores a `LocalWorkspace`, memory backend, scheduler,
  and an `Agent` built with a `role` prompt section plus workspace sections
  and `MemoryMiddleware`. `respond(input, cancel)` runs the agent on in-memory
  context, returns the last non-empty assistant text, appends the user input
  and assistant messages to context, and observes a `conversation` memory
  event on completion; model errors leave context/memory untouched, agent
  cancellation maps to `LoomError::cancel()` (cancelled kind), and an error
  end maps to a provider error. `handle_trigger` prefixes input with `[scheduled:{name}] `, deriving
  input from a bare string payload, a `prompt` or `input` object field, or
  the trigger name. `schedule` and `next_scheduled` delegate to the scheduler.

### Demo and validation surface

`crates/loom-pa/examples/pa_demo.rs` is an offline end-to-end demo using a
temporary workspace, trusted `LocalWorkspace` with a style section,
`FileMemoryBackend`, `InProcessScheduler`, and a three-response
`ScriptedProvider`: two `respond` turns, one scheduled trigger handled through
`handle_trigger`, a memory recall printout, and a check that the last model
request's system prompt contains `# Memory`. Run it with
`cargo run -p loom-pa --example pa_demo`.

## Verification

- Core: `crates/loom-core/tests/pa_contracts.rs` covers the PA trait and
  record contracts.
- PA crate: `crates/loom-pa/tests/assistant.rs` plus inline unit tests cover
  workspace, memory recall/observe, middleware prompt injection, scheduler
  timing (paused tokio time), and assistant respond/trigger flows.
- The `pa_demo` example exercises the full path offline.

## Alternatives considered

**Defer personal-assistant contracts to a later major version.** Rejected: the
shared skeleton already serves both product classes; defining narrow PA
contracts in v2 avoids incompatible abstractions and validates the core on a
non-coding consumer early.

**Put file-backed memory and in-process scheduling in `loom-core`.** Rejected:
`loom-core` stays I/O-free; only traits and pure helpers live there, while
reference implementations live in `loom-pa`.

**Add a cron expression parser to the scheduler contract in v2.** Deferred:
`Interval` and `OneShot` triggers cover the reference implementations and
tests; cron parsing, persistence, and multi-tenancy are app-layer work.

**Ship full sub-agent orchestration with the contract.** Deferred: the
contract plus single-level `SubagentRuntime` ship in core, while mid-run
mailbox messaging, team orchestration, and scheduling remain deferred; the
child-session, mailbox, and event vocabulary keeps that work from changing
contracts.

## Consequences

- A second consumer validates the framework: the PA example proves the loop,
  hooks/middleware, memory, workspace, and scheduler contracts work without
  coding-agent tools.
- PA backends are deliberately minimal (in-memory context, file JSONL memory,
  non-persistent timers) so they stay testable and offline; they are reference
  implementations, not product services.
- Channels/IM gateways, cron services, durable scheduling, multi-tenancy, and
  mid-run sub-agent orchestration/mailboxes remain downstream or deferred
  (single-level delegation runs through core `SubagentRuntime`).
