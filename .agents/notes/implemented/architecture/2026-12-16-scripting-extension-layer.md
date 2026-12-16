# Agent Note: Embedded Lua scripting extension layer

Status: implemented

## Problem

One of the framework's five flexibility targets is user-land extensions with
hooks and reload, like pi's in-process TypeScript extensions. Rust trait objects
cover compile-time extensions by downstream crates but require recompiling the
host, so v1 needs an embedded scripting layer that can extend the harness at
runtime. WASM-based plugin runtimes are explicitly ruled out. The script API,
loading rules, and renewal (hot reload) semantics must be fixed so the core and
the coding agent can integrate against them. The v1 core architecture this
originally hung off is kept as history in the archived
[loom-harness core architecture](../../archived/architecture/2026-12-16-loom-harness-architecture.md).
The v2 architecture generation extends this layer: see
[Lua extension v2](2026-12-16-lua-extension-v2.md) and
[loom-harness v2 architecture](2026-12-16-loom-harness-v2.md).

## Decision

`loom-harness` ships an embedded Lua scripting layer in `crates/loom-script`,
behind the `scripting` cargo feature on `loom-coding-agent`, exposing the same
registration surface as in-process Rust extensions.

### Extension points

- Hook callbacks: `before_model_call`, `after_model_call`, `before_tool_call`,
  `after_tool_call`, `transform_context`, `transform_input`, and v2's
  `on_system_prompt`.
- Event notifications (v2, `loom.on(event, fn)`): `agent_start`, `turn_start`,
  `turn_end`, `agent_end`, `model_call_start`, `model_call_end`,
  `tool_call_start`, `tool_call_end`, `system_prompt_assembled`, and `custom`,
  alongside the callback event names; Lua event names map 1:1 to core hook
  events.
- Registration: `register_tool`, `register_provider`, `register_command`, plus
  v2 `append_entry` for host-configured session persistence.
- Extension packages: v2 `manifest.toml` with `requires` capability gating.
- Deferred: virtual models, MCP registration, TUI renderer registration, and an
  extension package manager/installer or richer versioned capability
  negotiation.

### Runtime and API

- Lua runs via `mlua` 0.10.5 with vendored Lua 5.4 and the `send`, `async`,
  and `serialize` features, integrated with `tokio` sync primitives.
  `loom-core`, `loom-providers`, and `loom-session` build and test without the
  `scripting` feature.
- `ExtensionHost::load(workspace, config_dir)` loads `*.lua` files (regular
  files only) from `extension_dirs(workspace, config_dir)`, which is
  `[config_dir/extensions, workspace/.loom/extensions]` in that order with
  files sorted per directory; later registrations replace earlier ones by
  name, so workspace scripts override user scripts. `default_config_dir()`
  resolves `$HOME/.config/loom`. v2 adds a `manifest.toml` package format
  (immediate subdirectory with `name`, `version`, optional `entry` defaulting
  to `main.lua`, and optional `requires = ["category:value", ...]`); a package
  whose requirements are not supported by `ExtensionCapabilities` is skipped
  with a `missing requirement` load error, and package entry paths must stay
  inside their directory. `ExtensionHost::load_with_options(workspace,
  config_dir, ExtensionOptions { entry_sink, capabilities })` wires an
  optional `EntrySink` and host `ExtensionCapabilities` (categories `mode`,
  `skill`, `feature`, `tool`).
- The global `loom` table provides:
  - `loom.register_tool{ name, description, schema, execute = function(args,
    ctx) ... end }`
  - `loom.register_command{ name, description, execute = function(args, ctx)
    ... end }`
  - `loom.register_provider{ name, stream = function(request) ... end }`
  - `loom.on(event, fn)` for the hook callbacks and notifications listed
    above; callbacks receive an event table and run in registration order on
    the current (possibly rewritten) context. Returning `nil`/`false` passes
    through; v1 replacement values and `{ deny = ... }` forms remain supported,
    and v2 adds decision tables `{ decision = "continue" | "modify" | "deny" |
    "ask", ... }` with default reasons for deny/ask. `on_system_prompt`
    receives `{ type = "on_system_prompt", sections = [...] }` and can return
    modified sections; event notifications ignore return values.
  - `loom.append_entry{ namespace, data }` (v2) persists a custom session entry
    through the configured `EntrySink` (`namespace` defaults to `"extension"`),
    rejecting callbacks from a stale reload generation with a Lua error.
- Lua callbacks are invoked asynchronously through `call_async` under a tokio
  mutex; scripts remain synchronous from the author's point of view. `ctx` for
  tools and commands exposes `workspace`, `config_dir`, and `log` (stderr
  prefixed `[extension] `); tool contexts also expose `tool_call_id`,
  `tool_name`, and `is_cancelled()`. Hook events carry the mutable request,
  message, context, or tool-call fields, and `before_model_call` may update
  `model`, `system` (nil clears it), `params`, and `messages`;
  `before_tool_call` may replace `arguments` and/or `tool_name`; v2 decision
  tables may modify the same fields their hook allows.
- Tool results: a string return becomes a text result, `{ error = ... }` an
  error result, `{ content = ..., is_error = ... }` a text or error result;
  `after_tool_call` additionally accepts a full `ToolResult` JSON table.
  Provider `stream(request)` receives `{ model, messages, tools, params }` as
  JSON-converted tables and returns an array of `ModelEvent` JSON tables
  (`{ type = "error", error = "..." }` is accepted as a provider-error
  shorthand).
- `ExtensionSet` exposes `generation`, `tools()`, `hooks()` (at most one
  dispatch hook aggregating registered subscriptions), `commands()`,
  `run_command()`, `providers()`, `load_errors()`, `take_runtime_errors()`,
  and `is_empty()`. `ExtensionError { source, message }` attributes contained
  failures to a script path or callback label. Load/registration errors are
  collected in `load_errors`, and runtime errors in `take_runtime_errors`;
  scripts never panic or crash the host.
- Scripts are trusted code (as in pi's extensions); there is no sandbox.
- Reload: `ExtensionHost::reload_if_changed()` fingerprints `.lua` files and
  `manifest.toml` paths, content hashes, lengths, and mtimes, and — when
  anything changed — builds a fresh Lua state (generation + 1) before swapping
  it in. Callers holding an older `ExtensionSet`, tool, or hook keep running
  against the old Lua state, so in-flight calls finish on the old code; stale
  `append_entry` callbacks fail the generation guard. Reload happens at REPL
  input boundaries and manually via `session.reload_extensions()`.
- `loom-script` adds `toml = "0.8"` for manifest parsing.
- Coding-agent integration: extension tools are appended after built-in tools,
  extension hooks are added to the agent after the plan prompt hook,
  Lua-registered commands are reachable from the REPL as `/name` (unknown slash
  commands fall back to extension commands), extension load/runtime errors are
  printed at startup/input/turn boundaries, a Lua-registered provider serves as
  the model provider when the configured `provider` name matches, and v2 wires
  a session-backed `EntrySink` plus capabilities listing builtin modes plus
  `plan`, resource skill names, feature `scripting`, and available tool names.

## Verification

- `crates/loom-script/tests/extensions.rs` covers loading and ordering,
  tool/command/provider registration, hook rewriting and denial, result
  conversion, contained load/runtime errors, reload generations, and
  in-flight snapshot behavior against Lua. v2 test files are `hooks_v2.rs`
  (decision tables, legacy forms, event notifications), `system_prompt.rs`
  (`on_system_prompt`), `entries.rs` (`append_entry`, sinks, capabilities,
  stale generation guard), and `extension_packages.rs` (`manifest.toml`,
  `requires` gating, fingerprinting).
- `crates/loom-coding-agent/tests/scripting.rs` and `scripting_entries.rs`
  (feature-gated) cover the coding-agent integration: extension tools callable
  by the model, `/name` commands, hooks, extension provider serving as the
  model provider, error surfacing, and session entry persistence. Run with
  `cargo test -p loom-coding-agent --features scripting`.
- `cargo test --workspace` builds and passes without the `scripting` feature;
  `cargo clippy --workspace --all-targets -- -D warnings` is clean; and
  `python3 tools/verify_agent_notes.py` passes.

## Deferred

- Virtual models.
- MCP registration.
- TUI renderer registration.
- Extension package manager/installer and richer versioned capability
  negotiation.
- Sandboxing of extension scripts.

## Alternatives considered

**WASM (wasmtime/wasmer) plugin runtime.** Thoroughly rejected: toolchain,
binary-size, and complexity tax; not wanted for this project.

**JavaScript via rquickjs (native QuickJS, no WASM).** Closest to pi's JS/TS
extension style and familiar to extension authors, but Rust↔JS async bridging is
more manual and slower to ship in v1. Can be revisited later behind the same
extension surface.

**Rhai.** Pure Rust with no C dependency, but a smaller ecosystem and weak async
support.

**Python via pyo3.** Familiar authoring, but a heavy interpreter, the GIL, and
distribution pain for an embedded harness.

**Out-of-process plugins over JSON-RPC (MCP-like).** A later candidate behind
the same trait boundary, not a substitute for the required embedded scripting
layer in v1.

**No scripting in v1.** Rejected: the runtime-extensible dimension of pi's
flexibility is a stated goal.

## Consequences

- The embedded Lua layer buys runtime-loadable, hot-reloadable tools, hooks,
  commands, and providers without recompiling the host, and keeps `loom-core`
  and the rest of the workspace free of a Lua dependency via the `scripting`
  feature gate.
- Async bridging between the Lua VM and tokio is the hardest part of the
  layer; the v1 script API is deliberately minimal, and all Lua callbacks are
  serialized through a tokio mutex, so scripts do not run concurrently across
  the VM.
- Scripts are unsandboxed trusted code with full host permissions; there is no
  sandbox or permission gate, and documentation/extension authors must treat
  them like in-process plugins. Sandboxing is deferred.
- Reload during in-flight calls resolves by letting those calls finish on the
  old Lua generation (a new generation is built before swapping), so mixed
  behavior for a single call is avoided, at the cost of keeping old Lua states
  alive while snapshots are held.
- The script API surface churned before v1 shipped and was extended by the v2
  generation with decision tables, `on_system_prompt`, event notifications,
  `append_entry` persistence, and `manifest.toml` `requires` gating while
  keeping legacy return forms. Virtual models, MCP registration, TUI renderer
  registration, and packaging remain deferred and a compatibility risk.
