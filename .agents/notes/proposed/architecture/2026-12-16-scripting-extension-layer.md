# Agent Note: Embedded Lua scripting extension layer

Status: proposed

## Problem

One of the framework's five flexibility targets is user-land extensions with
hooks and reload, like pi's in-process TypeScript extensions. Rust trait objects
cover compile-time extensions by downstream crates but require recompiling the
host, so v1 needs an embedded scripting layer that can extend the harness at
runtime. WASM-based plugin runtimes are explicitly ruled out. The script API,
loading rules, and renewal (hot reload) semantics must be fixed so the core and
the coding agent can integrate against them. The core architecture this hangs
off is [loom-harness core architecture](2026-12-16-loom-harness-architecture.md).

## Proposal

Ship an embedded Lua scripting layer in `loom-script`, behind the `scripting`
cargo feature, exposing the same registration surface as in-process Rust
extensions.

### Extension points in v1

- Hook points: `before_model_call`, `after_model_call`, `before_tool_call`,
  `after_tool_call`, `transform_context`, `transform_input`.
- Registration: `register_tool`, `register_provider`, `register_command`.
- Deferred: virtual models, MCP registration, TUI renderer registration, and an
  extension package manager or versioned capability boundary.

### Runtime and API

- Lua via `mlua` (vendored, async integrated with `tokio`), feature-gated so
  `loom-core` and other crates build without it.
- Global `loom` table:
  - `loom.register_tool{ name, description, schema, execute = function(args, ctx) ... end }`
  - `loom.register_provider{...}`
  - `loom.register_command{...}`
  - `loom.on("before_tool_call", function(ev) ... end)` — hooks may return a
    replacement value or `nil` to pass through.
- `ctx` exposes the current call information, cancellation checks, logging,
  and workspace/config paths.
- The host bridges async operations (e.g. tool execution) for scripts; scripts
  remain synchronous from the author's point of view.
- Loading: `.loom/extensions/*.lua` plus the user config directory, loaded in
  sorted name order. File changes trigger reload — that is the v1 meaning of
  hot reload.
- Scripts are trusted code (as in pi's extensions); no sandbox. Script errors
  are contained and surfaced as logged errors/events rather than crashing the
  host.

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

## Acceptance criteria

- With `--features scripting`, Lua files under `.loom/extensions/` load at
  startup, can register a tool the model can call, and can register hooks that
  observe, rewrite, or deny a tool call.
- Editing a script file reloads it without restarting the process.
- A script error is surfaced as an event/error and does not crash the host.
- `loom-core` and other crates build and test without the `scripting` feature.

## Risks

- Async bridging between the Lua VM and tokio is the hardest part; keep the v1
  script API minimal (a small set of async-capable calls).
- Unsandboxed scripts are trusted code; document that clearly.
- Reload during in-flight calls can produce mixed-version behavior; decide that
  in-flight calls finish on the old code.
- The script API surface will churn before v1 ships; pin a stability boundary
  when the implementation note moves to `implemented/`.
