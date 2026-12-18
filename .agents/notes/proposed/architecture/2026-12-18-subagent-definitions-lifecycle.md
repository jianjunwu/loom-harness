# Agent Note: Subagent definitions, lifecycle, and shared budget

Status: proposed

## Problem

The shipped `delegate` tool is a single hard-coded synchronous call. The child
agent is assembled with a fixed six-tool list, no hooks, no middleware, and a
`PermissionMode::BYPASS` policy that turns the parent's `ask` rules into `allow`
and ignores the parent's plan mode, so a child can do more than its parent.
The parent cannot pick a model or tool subset, cannot see the child's activity
in the TUI (`ToolUpdate::Progress` is dropped and `SubAgentEvent` is never
emitted), cannot run children in the background or resume them, and gets no
shared budget across the agent tree. `ChildSessionMode::Fork`, `AgentMailbox`,
`AgentMessage`, and `ParentChildRecord` are exported contracts that nothing
implements or calls.

## Proposal

Harness layer owns generic contracts and invariants; `loom-coding-agent` owns
the TOML configuration and the `delegate` tool; `loom-tui` owns presentation.

### Permissions: child is never broader than parent

`loom-policy` exposes a narrowing/intersection primitive that derives a child
policy from the parent's effective permission snapshot. `ask` stays `ask`
(fail closed without a broker); `BYPASS` may not convert `ask` to `allow`; plan
mode propagates to the child. Hosts cannot construct a child policy that is
wider than the parent snapshot.

### Definitions

`loom-subagent` defines `SubagentDefinition` (description, prompt appended to
the base child prompt, `model` with explicit `provider/model` resolution,
`tools`/`disallowed_tools` with deny precedence, `permission_mode` narrowing
only, `max_turns`, `timeout_ms`). Registry precedence is built-in < extension <
application config. Structural validation (unknown fields, permission widening,
model resolution, weights/thresholds) fails closed at load; tool names resolve
at spawn, missing allowlisted tools are absent, and an empty resulting toolset
fails the delegation.

`loom-coding-agent` reads `[subagents.<name>]` from its layered TOML config
(project layer gated by `trust_project`), ships a built-in `default` definition,
and adds an optional `subagent` argument to `delegate`. The child inherits the
parent's resolved toolset (extensions, MCP, skills, timeout wrappers), the same
middleware stack (retry, media, compaction, output-budget, budget) and hooks,
minus interactive/recursive tools (`delegate` per depth, `ask_user`, plan
tools) by default. Definitions are pinned at spawn, persisted in the child's
`Custom("subagent")` metadata, and reused on resume; config reloads affect new
delegations only.

### Lifecycle

`loom-subagent` drops `ChildSessionMode::Fork`, `AgentMailbox`, and
`AgentMessage`; it keeps `ParentChildRecord` and adds `ChildControl`
(send/stop/resume), a notification contract, and a child-to-parent report
contract. `SubagentRuntime` supports concurrent delegations (slots shared by
foreground and background, released at terminal state, held by the runtime for
background runs), `max_depth` (default 1; the delegate tool is removed at the
limit), `timeout_ms` per run, and emits `SubAgentEvent` through the events
sink.

Background children run in a process-lifetime registry; finished children can
be resumed from the session store; children still running when the process
exits are lost. Sending to a running child steers between turns (core loop
unchanged); a foreground `delegate` blocks its parent turn, so mid-task child
reports reach a busy parent only at the next turn boundary. Closing or
unloading the parent runtime cancels a running background tree. Coding-agent
exposes `send_message(child_session_id, text)`, `stop_subagent(child_session_id)`,
and injects a child-only, non-removable `respond_to_coordinator {summary, message}`.

### Notifications and persistence

Schema v2 gains an additive `EntryKind::SubagentNotification { child_session_id,
kind, text, definition?, tool_use_id?, usage? }` with `kind` in
`completed|failed|stopped|message`. Projection turns it into a synthetic
`Role::User` message for the model; the TUI renders a notification row.
Delivery is a single session-layer path: append the notification entry, then
either steer a running parent at the next turn boundary (suppressing the
generic steer echo persistence for this input) or start a new turn when idle.
`ParentChildRecord` is stored as a `Custom("subagent")` entry in the parent
session; `SessionListEntry` gains an optional `parent_session_id` derived from
the child metadata (no protocol version change).

`stop_subagent` finalizes the child silently; no extra parent notification.

### Shared budget

`loom-subagent` runtime holds an `Arc` accumulator shared by the parent and all
descendants for the lifetime of the root session runtime (new root or restart
resets it; it is not persisted). Accounting follows Codex `rollout_budget`:
provider-supplied budget units when present, otherwise weighted tokens
(`output * sampling_weight + non_cached_input * prefill_weight`, default 1.0),
monotonic, compaction charged and not reset. Config `[subagent.budget]`:
`enabled`, `enforce_limit` (default true, advisory when false), `limit_tokens`,
`reminder_at_remaining_tokens`, weights. Exceeding the limit ends the triggering
agent's turn with a non-retryable budget error after the response is recorded;
it does not cancel siblings or block spawn. Threshold reminders are injected
into the request only, never persisted, and re-emitted per context window after
compaction. Advisory mode caps consecutive notification-triggered wake turns.

### TUI

The generic `ToolUpdate::Progress` renderer is fixed. Tabs can open a single
read-only side panel for a child session (default configurable key, `Esc`
closes, scrollable, per-tab state). The panel is fed by child events forwarded
by the parent runtime with the child `session_id` on `session/event`; no
server-side runtime is created for the child (single writer). History is read
through a read-only path; closing the panel does not unsubscribe the parent.

### Worktree

Create the worktree before writing child metadata, compute the diff without
mutating the index (no `git add -A`), compute the summary before cleanup, and
make cleanup policy explicit (clean on success, keep, keep on failure).

## Alternatives considered

**Sync-only delegate (defer background forever).** Rejected: background
children, notifications, and resumable sessions are the core capability gap
against Codex, ZCode, and AgentScope; definition layer alone leaves the tool
blocking the parent for the entire child run.

**ZCode-style markdown frontmatter definitions.** Rejected: loom already has a
layered TOML config with `trust_project` gating; a second file format would
duplicate config loading and trust rules. The framework abstraction still lets
another host implement markdown definitions.

**Keep `Fork` and `AgentMailbox` contracts.** Rejected: the mailbox trait does
not model steer-while-running, resume-from-store, and parent notification;
keeping unimplemented contracts misleads other hosts. Fork is revisited only
once definition pinning and prompt-cache prefix guarantees are designed.

**USD cost budget.** Rejected: Codex counts weighted tokens and optional
provider budget units; cost depends on model catalog pricing that may be
absent for custom providers. Token weighting keeps the semantic portable.

**Side panel via independent `session/subscribe` on the child session id.**
Rejected: `load_or_get` would create a second server runtime concurrently
writing the child's JSONL. Forwarding child events through the parent runtime
keeps a single writer.

**Text-prefix synthetic notifications.** Rejected: the existing
`[compaction summary]` prefix convention requires string matching; a dedicated
entry kind makes projection and TUI rendering explicit and keeps history
filtering structural.

## Acceptance criteria

- Child permission policy is a subset of the parent's effective policy; plan
  mode blocks child writes; no `ask` rule is silently converted to `allow`.
- Named definitions from `[subagents.<name>]` select model, tools, permission
  narrowing, `max_turns`, and `timeout_ms`; child toolset covers extensions,
  MCP, skills, and middleware.
- Concurrent `delegate` calls run in parallel up to `max_concurrent`; nested
  delegation stops at `max_depth`.
- Background delegation returns immediately; completion and child reports
  appear as `SubagentNotification` entries and wake an idle parent; finished
  children resume via `send_message`; closing the parent cancels the tree.
- Shared budget counts parent and descendants, enforces after response,
  injects request-only reminders, and supports advisory mode.
- TUI renders child progress and a read-only side panel without creating a
  second runtime for the child.
- Dead contracts (`Fork`, `AgentMailbox`, `AgentMessage`) are removed.

## Risks

- Background child execution inside the parent session means child work is
  coupled to the parent connection's process lifetime; crash recovery is
  deferred and lost children must be reported honestly.
- Request-only budget reminders interact with compaction windows and prompt
  snapshots; regressions could leak reminders into the session log.
- Per-definition tool allowlists name dynamic tools (MCP/extensions) that may
  be absent at spawn; spawn-time resolution must not silently broaden access.
- The side panel forwards raw child events to the TUI; unreadable or
  unsubscribed connections must not stall child progress.
