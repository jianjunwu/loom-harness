# Agent Note: Permission model

Status: implemented

## Problem

Tools can modify files and run shell commands, so a harness needs a shared,
framework-level answer to "may this tool call run?" that hooks, apps, policy
rules, and an interactive user can all participate in. The v2 architecture
also needs plan mode as a coding-agent workflow and durable pending/resolved
interaction state for suspendable approvals. This note is a subsystem record
of the [loom-harness v2 architecture](2026-12-16-loom-harness-v2.md).

## Decision

### Core permission contracts

`crates/loom-core/src/permission.rs`, `interaction.rs`, and tool metadata in
`tool.rs` define the shared vocabulary:

- `PermissionMode` is a string newtype with builtin modes `default`,
  `accept-edits`, `bypass`, and `dont-ask` (`BUILTIN_MODES`); unset config
  defaults to `default` at the type level.
- `PermissionRequest { call_id, tool_name, arguments, mode, is_read_only }`;
  `PermissionDecision` is `Allow`, `Ask { reason }`, or `Deny { reason }`.
- `PermissionPolicy` is a synchronous `evaluate(&PermissionRequest)` point;
  `PermissionBroker` is an async `request_approval(&PermissionRequest)` point.
  A broker returning `Ask` is treated as fail-closed by the loop.
- `Tool` exposes `is_read_only()` (default false) and
  `is_concurrency_safe()` (default true) so policies can classify calls
  without inspecting arguments.
- `HookDecision` is `Continue`, `Deny(String)`, or `Ask(String)`;
  `before_tool_call` may return `Ask`, which routes into the same permission
  path.

### Agent gating and ordering

The loop in `crates/loom-core/src/agent.rs` gates every tool call before
execution:

1. `HookRegistry::before_tool_call` runs; `Deny` returns a
   `tool call denied: …` error result.
2. `Ask(reason)` requires a permission broker; without one the call fails
   closed with `tool call denied: approval required: …`. With a broker the
   request carries the tool's read-only flag and the broker's decision applies
   (`Ask` from a broker is also fail-closed).
3. Unknown tools produce an `unknown tool: …` error result.
4. The configured `PermissionPolicy` evaluates the request; no policy means
   `Allow`. `Allow` executes the tool; `Deny` returns the denial;
   `Ask` fails closed without a broker or goes through `request_approval`,
   raced against cancellation.
5. Broker approval requests race cancellation; a cancelled broker outcome
   marks the tool call cancelled (cancelling the child token and ending that
   call's outcome as cancelled). Failures never fall through to execution.

Tool execution itself races the timeout and middleware onion against the
cancellation token; denied or timed-out calls never run `after_tool_call`.

### `loom-policy`

`crates/loom-policy` provides app-side policy tooling:

- `PolicyEngine { mode, rules }`: rules are `PermissionRule { tool,
  argument_contains: Option<String>, decision }`, where `tool` matches by name
  or `"*"`, `argument_contains` is a substring match against serialized
  JSON arguments, and the first matching rule wins. Without a matching rule,
  fallback order is: `bypass` allows everything; a dangerous command match
  asks for approval; read-only tools are allowed; other tools ask for approval
  unless `dont-ask` turns the request into a denial, or `accept-edits` allows
  `write`/`edit`/`apply_patch`. Rule fallback `Ask` also maps through the
  mode (`bypass` allows, `dont-ask` denies).
- `dangerous_command_reason(arguments)` is a deterministic, dependency-free
  string/token heuristic. It reads a `command` field or bare string, strips
  quotes/backticks/semicolons/parentheses/commas, and detects recursive `rm`
  on root/home or system directories, `sudo`, `mkfs`, `dd if=`, fork bombs,
  `curl`/`wget` piped to a shell, writes to raw `/dev/sd*` devices, and
  recursive `chmod 777 /`. It is deliberately advisory — a prompt for human
  approval, not a security boundary.
- `GuardedTool` wraps any `Tool` with a policy and mode for hosts that use a
  tool outside the agent loop: `Allow` executes, `Deny` and `Ask` return error
  results (the brokerless-fail-closed behavior).

### Coding-agent policy, plan mode, and approval

`crates/loom-coding-agent` builds permission behavior on those contracts:

- `Config.permission_mode` is validated against `BUILTIN_MODES`; when omitted
  it resolves to `bypass` so pre-permission configs keep working, and an
  unknown value is a startup config error. Both `permission_mode` and
  `trust_project` are taken only from the user config layer: the project
  `.loom/config.toml` layer cannot grant trust or change the mode.
- The dangerous-command heuristic cannot be bypassed by an allow/read-only
  rule: it escalates a matching Allow to Ask (or Deny in `dont-ask`); an
  explicit Deny rule still wins, and `bypass` skips the heuristic. Built-in
  `read`/`glob`/`grep` declare `is_read_only = true` and concurrency safety;
  `write`/`edit`/`bash` declare `is_concurrency_safe = false`.
- `CodingPermissionPolicy` wraps a base `PolicyEngine` plus shared per-session
  `PlanModeState`. While plan mode is active: `exit_plan_mode` returns
  `Ask("approve plan before leaving plan mode")`; read-only tools and
  `enter_plan_mode`/`skill`/`tool_search` are allowed; `write`/`edit` are
  allowed only for lexically normalized workspace paths under `.loom/plans`
  (missing or other paths are denied); all other non-read-only tools are
  denied. When plan mode is inactive it delegates to the base policy.
- Plan tools are `enter_plan_mode` (sets the active flag; sequential,
  read-only metadata, not concurrency safe) and `exit_plan_mode` (requires a
  `plan` string; writes `.loom/plans/<session_id>.md`, then clears the active
  flag once the user-approved call executes; sequential, not read-only).
- `PlanModeState` holds the active flag, workspace, plan directory, and plan
  path; `plan_contents()` returns non-empty plan text. Resuming starts outside
  plan mode, but an existing plan file is still shown through `PlanPromptHook`,
  which runs before extension hooks, re-reads the plan file on every model
  call, and inserts a `plan` section after the `workspace` section in the
  system prompt.
- `ChannelPermissionBroker` implements `PermissionBroker`: it appends a
  `PendingInteraction` entry to the session store, forwards an
  `ApprovalRequest` over an mpsc channel to the UI, awaits a oneshot
  `PermissionDecision`, and persists `InteractionResolved` via
  `resolve_interaction`. Append failures, missing clients, disconnected
  clients, and an `Ask` answer all resolve as `Deny`; resolution-record failures
  also deny.
- The REPL installs the channel broker for the session and runs a `select!`
  loop during a turn: approval requests print `approve tool <name> <args>
  [y/N]`, pending approvals queue in order, `y` answers allow and anything
  else denies; end-of-input denies remaining pending approvals fail-closed;
  Ctrl-C cancels the turn. `/mode [name]` shows or changes the permission mode
  (rebuilding the agent); `/plan` prints the current plan path and contents.
- Permission mode/broker changes rebuild the agent with the new policy while
  keeping the same session, store, and plan state.

## Verification

- Core: `crates/loom-core/tests/permission.rs` covers modes, gating order,
  hook `Ask`, broker fail-closed behavior, and cancellation races.
- Policy: `crates/loom-policy/tests/engine.rs`, `danger.rs`, and `guard.rs`
  cover rule matching, mode fallbacks, dangerous-command cases (including
  quoting/wrapping), and guarded tool behavior.
- Coding agent: `crates/loom-coding-agent/tests/permissions_plan.rs` covers
  plan-mode policy paths, plan tools, approval flow, `/mode`, `/plan`, and
  interaction persistence. Tests are offline.

## Alternatives considered

**Make plan mode a framework-level mode.** Rejected: plan files and
`enter_plan_mode`/`exit_plan_mode` semantics are coding-product concerns; the
framework supplies generic permission modes and policy points, and the coding
agent builds planning on them.

**Single all-in-one hook trait with interception at every point.** Rejected in
favor of hooks plus middleware and a dedicated sync policy / async broker
permission point: wrapping behavior and ask/approve behavior have different
calling conventions and failure semantics.

**Treat the dangerous-command heuristic as a security boundary.** Rejected: a
string/token check cannot reliably analyze arbitrary shell input (quoting,
wrapping, and encoding evade it); it is an advisory approval prompt, with
explicit rules and fail-closed broker handling providing the real gate.

**Let a broker return `Ask` to the loop.** Rejected: the loop has no further
place to ask; a broker `Ask` is converted to a denial so every path stays
fail-closed.

## Consequences

- The core loop has one fail-closed permission point; hooks, policies, and
  brokers compose without any tool implementing its own approval UI.
- Existing coding-agent configs without `permission_mode` remain bypassing by
  default; prompting is opt-in (`default`, `accept-edits`, `dont-ask`, or
  explicit rules), which is a deliberate compatibility trade-off.
- Plan mode's write/edit check is lexical rather than symlink-resolving, so
  paths under `.loom/plans` stay workspace-bound even when the plan file or
  target does not exist yet.
- Pending and resolved approvals are durable session entries, enabling
  audit/replay and suspendable interactions, at the cost of two extra session
  entries per approval prompt.
