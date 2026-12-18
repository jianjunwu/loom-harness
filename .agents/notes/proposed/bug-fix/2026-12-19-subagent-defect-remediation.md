# Agent Note: Subagent defect remediation

Status: proposed

## Problem

The shipped subagent definitions, lifecycle, notifications, shared budget, and
worktree work described in
[the subagent design record](../../implemented/architecture/2026-12-18-subagent-definitions-lifecycle.md)
meets its design in the tested paths, but an implementation audit found
functional defects that violate its invariants. The failures cluster into
defects where a nested child escapes its parent's state, where inherited
stateful components remain bound to the wrong session or workspace, where
lifecycle transitions race shutdown or terminal publication, and where the
notification and TUI delivery paths lose or duplicate messages.

Concrete failure traces:

- Root delegates to child A with narrowed tools, permissions, model, and a
  worktree; A delegates to child B. `SubagentHost` stores only the root
  context, so B runs with root tools, root permission snapshot, root
  workspace, and root model instead of A's state.
- A child triggers threshold or overflow compaction; the inherited
  `CompactionMiddleware` carries the root session id and store, so it compacts
  the parent session and replaces the child request history with the parent
  projection.
- A child that spawned a grandchild is resumed. `child_metadata` reverse-scans
  `Custom("subagent")` entries and accepts the grandchild `ParentChildRecord`
  because it has `parent_session_id` and no `record` tag. Resume loses pinned
  definition/depth/worktree, and `report_to_parent` delivers to the wrong
  session.
- A background child completes. Delivery appends the `SubagentNotification`
  entry and queues the same framed `AgentInput`. Snapshot emission records the
  framed message as pending because the store projection already contains the
  notification message, reconciliation never drops it, and the TUI renders the
  notification twice after a snapshot refresh.
- With an advisory budget, several notifications arrive during one active
  turn. Every `deliver` sees the wake counter below 8 because the counter only
  advances when a wake turn starts; the listener then promotes all queued
  inputs, exceeding `ADVISORY_WAKE_TURN_LIMIT`.
- The worktree rebind replaces any parent tool named `read`, `write`, `edit`,
  `bash`, `glob`, or `grep` with a stock built-in, silently discarding an
  extension override, and the inherited `ContextPromptHook` still loads the
  parent workspace's instruction files in a child worktree.

## Proposal

Fix each class at its owning layer without changing the recorded design
decision: `loom-subagent` owns lifecycle and budget invariants,
`loom-coding-agent` owns child construction and bindings, `loom-session` and
`loom-app-server` own notification persistence and wake delivery, and
`loom-tui` owns presentation state.

### Per-parent child context

Replace the single `SubagentHost` context with a context registry keyed by
session id. `DelegateTool` already carries the caller session id; child
construction resolves the immediate parent's context from it, and child runs
register their own derived context before starting and remove it on terminal
state. A child context is derived from the parent's effective values:

- active tools after definition filtering and depth removal, with the parent
  agent's built-in/extension origin preserved;
- the parent's narrowed `CodingPermissionSnapshot`, narrowed again by the
  definition's `permission_mode`;
- the child workspace (worktree or parent workspace) and child session
  id/store;
- the parent's resolved provider/model, or the definition's resolved
  provider/model, and generation parameters that come from the target model's
  catalog defaults when the model differs from the parent rather than cloning
  the parent's `max_tokens`;
- hooks and middleware bindings described below.

Cold resume rebuilds the host context from the root session state, then
reapplies the pinned definition's narrowing so a resumed grandchild does not
regain root capabilities.

### Session-bound middleware and hooks

Split inherited middleware and hooks into two categories at child build time:

- Stateless shares: extension middlewares, extension hooks, retry, and other
  components that hold no session or workspace state are cloned as today.
- Rebuilt bindings: `CompactionMiddleware`, media middleware, output-budget
  middleware, and `ContextPromptHook` carry session id, store, model
  capabilities, workspace, or blob store captured at parent creation. They are
  constructed per child from the child's own session, resolved model
  capabilities, workspace, and blob store. Compaction configuration is shared;
  the session handle is not.

Similarly, only tools registered by the built-in layer are rebound to a child
worktree. Extension and MCP tools keep their parent workspace binding. Tool
origin comes from the toolkit/registration layer, not from matching tool
names.

### Child metadata identification

Make child metadata structurally distinguishable from parent-side records:
`child_metadata` requires an entry with no `child_session_id` field, and new
metadata entries carry an explicit discriminator (for example
`"record": "child_metadata"`) while existing entries remain readable. The read
returns the spawn-time pinned entry, not whichever matching entry happens to
be last in the log. `report_to_parent`, warm resume, and cold resume all use
the same helper; parent-side `ParentChildRecord` lookup keeps requiring
`child_session_id` and `parent_session_id` together.

### Notification delivery and wake turns

- Notification-framed wake inputs are already represented by the appended
  `SubagentNotification` entry. Mark them as entry-backed pending inputs and
  do not emit a second synthetic user message in snapshots or wake steering.
  Pending-message reconciliation matches entry-backed inputs against the
  notification entries rather than a plain user-message count. A snapshot
  contains the notification zero or one times, matching `session/history`.
- Reserve advisory wake slots when the wake input is queued, under the same
  lock that pushes it. The counter represents queued plus started consecutive
  wake turns, so a burst delivered during an active turn cannot all pass the
  cap before the first turn starts. A normal user turn resets the counter.
  Entries beyond the cap are still appended without queuing wake inputs, and
  the app-server only promotes inputs that own a reserved slot.
- Child event forwarding translates child `Role::User` messages instead of
  suppressing them; suppression stays on the parent echo path that needs it.
  The TUI side panel buffers child events while a history load is in flight,
  applies them after history with the event cursor as baseline, and ignores
  events at or before the applied cursor so replays do not duplicate cells.

### Runtime lifecycle

- Recheck shutdown and duplicate child id under the children lock after the
  launcher await. A child whose launch races shutdown is cancelled and cleaned
  up through the launcher rather than inserted. A duplicate id triggers the
  same rollback path instead of leaving an orphaned session or worktree.
- Wrap the background semaphore acquire in a shutdown-aware select so
  `shutdown()` wakes waiters, and recheck shutdown inside the lock in
  `send_input` and `register_resumable_child`.
- In `send_input`, a `steer_child` returning `false` after the running state
  was latched falls back to the resume path under a fresh lock check instead
  of failing as not steerable. `steer_child` is panic-guarded like the other
  runner calls.
- Serialize per-child lifecycle transitions: a run stays in a finishing state
  until its terminal event and notification are emitted, so a follow-up run
  cannot emit `Started` before the prior `Completed`, and a stop or cancel is
  checked before emitting `Completed`.
- On timeout, abort or drop the timed-out child future before releasing the
  semaphore permit or publishing terminal state, matching the foreground path.
- Reject child depth 0 as invalid, and fail closed on zero global
  `max_concurrent`, `max_turns`, or `max_depth` instead of clamping them to 1.

### Shared budget and definitions

- Carry optional provider-supplied budget units on `Usage` (additive serde
  default), populated by provider adapters when the provider reports them;
  `BudgetMiddleware` and `ProviderSummarizer` record units when present and
  fall back to weighted tokens otherwise.
- Saturating accumulation: an overflowed weighted cost saturates to the
  maximum representable value so an enforced budget exhausts instead of being
  rejected as invalid and charged zero.
- Reject definition names with leading or trailing whitespace at validation
  rather than storing untrimmed registry keys.
- Wire extension subagent definitions into `SubagentRegistry` during
  extension-layer build, ahead of the config overlay, so the documented
  built-in < extension < config precedence is reachable. Registration follows
  the same generation and capability rules as other extension registrations.
- Gate the project `[subagent]` layer behind `trust_project` alongside
  `[subagents.<name>]`, because it controls budget enablement and limit,
  depth, timeouts, background default, and worktree cleanup.

### Worktree finalization

Guarantee finalization on every exit path, including timeout, abandoned runs,
and store errors before the run body finishes. The host registers a finalizer
the runtime invokes when a run is abandoned; it computes the diff summary when
a result exists, applies `worktree_cleanup` policy, and deletes the child
session per the failure policy. The foreground and background paths share the
same guard so no `?` return skips cleanup.

### TUI presentation defects

- Commit finalized inline lines at the main-area width while the side panel is
  open, and keep live rendering on the same width.
- Below width 80 the hidden side panel does not capture scroll keys; scroll
  routing follows the rendered layout, and mouse selection and wheel
  hit-testing respect the side panel column range recorded by the scene.
- Notification cells carry structured `child_session_id` and `definition`
  when the source entry/message provides them; parsing the frame consumes only
  recognized header lines in header position and leaves body lines intact even
  when body text starts with `definition:` or `child:`. Latest-child lookup
  reads only notification cells and delegate tool cells, not arbitrary tool
  output.
- `ToolUpdate::Progress` is ignored once the tool cell reached a terminal
  status so late progress cannot unfinalize a completed cell.

## Alternatives considered

**Rewrite the subagent runtime and host around a session-scoped context tree.**
Rejected: the defects are localized contract violations; targeted fixes keep
the shipped public contracts and existing tests meaningful, while a rewrite
re-opens already verified lifecycle behavior.

**Keep one root host context and re-narrow from root at each level.**
Rejected: re-deriving from root loses child-local model selection, worktree
workspace, and already-filtered tools; the design requires children to derive
from the immediate parent's effective state.

**Add a `record` tag to `ParentChildRecord` and rely on it.**
Rejected as the sole fix: existing persisted logs lack the tag, so the lookup
must already exclude entries carrying `child_session_id`. A new discriminator
on child metadata is additive and old metadata stays readable.

**Enforce the advisory wake cap in the app-server listener.**
Rejected: delivery is the single owner that decides whether to queue a wake
input; entries beyond the cap must be appended without queuing at all. A
listener-side check would still enqueue inputs that later cannot be promoted,
and other hosts that install a waker would not inherit the cap.

**Make the notification entry a regular user message instead of a dedicated
entry.**
Rejected: the dedicated `SubagentNotification` kind is what keeps history
filtering structural; the duplicate comes from treating the wake input as a
second persistence source, not from the entry itself.

**Trim definition names on registration instead of rejecting whitespace.**
Rejected: two names that differ only by whitespace are ambiguous and hide
configuration mistakes; structural validation elsewhere fails closed.

**Deduplicate TUI child events by comparing rendered text.**
Rejected: identical messages are legitimate (for example a resumed prompt
repeating text). Deduplication has to use the event cursor.

## Acceptance criteria

- A grandchild spawned by a narrowed child runs with the immediate parent's
  tool set, narrowed policy, workspace/worktree, and resolved model; a test
  fails if any of these come from root.
- Child compaction touches only the child session; parent projection and
  entries are unchanged. Media, output-budget, and context-prompt components
  use the child workspace and resolved model capabilities.
- A resumed grandchild reads its own pinned metadata and original parent;
  `report_to_parent` notifies the real parent; worktree path is preserved.
- A session snapshot or subscribe after a background notification contains
  exactly one framed notification message, identical to `session/history`.
- With an advisory budget, more than 8 notifications delivered during an
  active turn produce at most 8 wake turns; every entry is still appended.
- Side-panel tests cover user prompts from a resumed/steered child, events
  arriving during history loading, replayed events at an applied cursor,
  hidden-panel scroll routing, mouse selection/wheel columns, notification
  bodies beginning with `definition:` or `child:`, and late progress for a
  finished tool.
- Lifecycle race tests cover shutdown during background launch, resume,
  resumable registration, and semaphore wait; stop racing completion; timeout
  slot release ordering; duplicate child id rollback; and depth 0 rejection.
- Live `send_message` and `stop_subagent` reject a caller that does not own the
  target child.
- Budget tests cover provider-units precedence, overflow exhaustion, and
  fail-closed zero limits; definition tests cover whitespace rejection and
  extension-over-config precedence; config tests cover `trust_project` gating
  of project `[subagent]`.
- Worktree tests cover cleanup and diff behavior on timeout and store error,
  and preservation of an extension override tool inside a child worktree.
- `cargo test --workspace --all-features` passes with the new regression
  tests, and the design record is updated only for facts that changed.

## Risks

- The pending-message reconciliation change touches snapshot assembly used by
  every session, not only subagent sessions; it needs tests for ordinary user
  messages, steered messages, and notification-framed messages together.
- Per-session context and lifecycle state must be cleaned up on session drop
  and failed spawn; leaking entries would keep providers, stores, or
  worktrees alive after their session is unloaded.
- Inline scrollback cannot re-wrap lines already committed to the terminal;
  opening or closing the side panel changes wrapping only for subsequently
  finalized lines unless the terminal is cleared. This matches existing
  inline-mode constraints and is documented rather than solved.
- Gating project `[subagent]` behind `trust_project` changes behavior for
  existing untrusted projects; it aligns with the permission and definition
  trust boundary but deserves a note in the user config documentation.
- The extension definition API expands `loom-ext` and must preserve generation
  immutability and capability checks; an unregistered or stale generation
  definition must fail closed like other extension registrations.
- Adding provider budget units to `Usage` is an additive wire/API change;
  providers without units leave the field absent and keep weighted accounting.
