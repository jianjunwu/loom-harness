# Agent Note: Lua extension v2

Status: implemented

## Problem

The v1 Lua layer exposed six hook callbacks, legacy return-value shapes, no
session persistence, and no package capability boundary. The v2 architecture
adds lifecycle events, system-prompt transformation, structured decisions,
extension-written session entries with a reload safety guard, and manifest
capability requirements. The original layer and its rejected runtimes remain
recorded in
[Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md);
this note records only the v2 extension-layer changes as part of the
[loom-harness v2 architecture](2026-12-16-loom-harness-v2.md).

## Decision

`crates/loom-script` keeps the table-style `loom` API and extends it with the
following shipped behavior.

### Hook events and decision tables

- Lua event names map 1:1 to core hook events: `before_model_call`,
  `after_model_call`, `before_tool_call`, `after_tool_call`,
  `transform_context`, `transform_input`, `on_system_prompt`, `agent_start`,
  `turn_start`, `turn_end`, `agent_end`, `model_call_start`, `model_call_end`,
  `tool_call_start`, `tool_call_end`, `system_prompt_assembled`, and `custom`.
  `loom.on(event, fn)` rejects unknown event names.
- `on_event` notifications receive the serialized core `HookEvent` (snake-case
  `type` tag) and their return values are ignored; callback errors are
  recorded as runtime errors. Callback hooks continue to receive mutable event
  tables and run in registration order.
- New callback `on_system_prompt` receives `{ type = "on_system_prompt",
  sections = [...] }` and may return a `modify` decision with replacement
  `sections` (or a legacy table carrying `sections`). `deny` and `ask` are not
  supported there and are recorded as runtime errors; `continue` leaves the
  prompt unchanged.
- Structured decision tables add a `decision` key: `"continue"`, `"modify"`,
  `"deny"` (reason defaults to `"denied by extension"`), or `"ask"` (reason
  defaults to `"approval required by extension"`). An unknown or non-string
  decision is recorded as a runtime error and treated as `continue`. Hooks
  whose Rust contract does not return `HookDecision` (such as
  `on_system_prompt` for deny/ask) record errors for unsupported decisions.
  Legacy return forms stay supported when `decision` is nil: replacement
  input/messages/messages/model/system/params, `{ deny = ... }`,
  replacement tool arguments/tool name, tool-result tables and `{ error,
  content, is_error }`, and for `before_model_call` a returned `system = nil`
  clears `request.system`.
- `loom.append_entry{ namespace, data }` persists a custom session entry when
  the host configured an `EntrySink`. The namespace defaults to `"extension"`
  and must be non-empty; `data` is required. Missing sinks return a Lua error.

### Options, capabilities, and entry sink

- `ExtensionOptions { entry_sink: Option<Arc<dyn EntrySink>>, capabilities:
  ExtensionCapabilities }` with builders `with_entry_sink` and
  `with_capabilities`. `EntrySink::append_entry(&self, namespace, data) ->
  Result<String, LoomError>` returns the new entry id.
- `ExtensionCapabilities { modes, skills, features, tools }` supports
  `category:value` requirements in the categories `mode`, `skill`, `feature`,
  and `tool`; unknown categories are unsupported.
- `ExtensionHost::load(workspace, config_dir)` keeps default options;
  `ExtensionHost::load_with_options(workspace, config_dir, options)` wires
  host-provided sink and capabilities.
- The coding agent builds `ExtensionOptions` with a `SessionEntrySink` that
  appends `EntryKind::Custom { namespace: Some("extension:{namespace}"), data }`
  and capabilities listing builtin modes plus `"plan"`, resource skill names,
  feature `"scripting"`, and available tool names (`skill` only when skills
  exist). It calls `load_with_options` in `crates/loom-coding-agent/src/extensions.rs`.

### Manifests and packages

- An extension directory may contain top-level `*.lua` files and extension
  package subdirectories with `manifest.toml`; discovery loads sorted top-level
  scripts first, then sorted package directories.
- `manifest.toml` parses `name`, `version`, optional `entry` (default
  `"main.lua"`), and optional `requires = ["category:value", ...]`. Entry paths
  are validated to stay inside the package directory and to be files. A
  package missing a capability requirement is skipped with a load error
  `missing requirement: ...`; malformed packages are recorded as load errors.
- File fingerprinting for reload now covers `.lua` files and `manifest.toml`
  recursively (path, content hash, length, mtime). `ExtensionHost::reload()`
  builds a fresh Lua state at generation + 1.

### Generation guard

- The `append_entry` callback captures its load generation and compares it with
  the host's current-generation counter before writing. The new generation is
  published before scripts execute, so load-time `append_entry` calls succeed
  while callbacks retained from an old snapshot after reload fail with
  `stale extension generation`. Hosts without an entry sink get
  `append_entry is not available`.
- Hook decision parsing keeps an explicit `deny`/`ask` fail-closed when its
  optional `reason` is malformed (the error is recorded and the default reason
  is used). Legacy `after_tool_call` content tables are checked for key-value
  pairs rather than Lua `#`, so hash-style tables cannot wipe a tool result.
- Extension package discovery and recursive fingerprinting skip symbolic
  links; a package entry that is a symlink or canonicalizes outside its
  package directory is rejected with a load error.
- `ExtensionSet` still exposes load/runtime errors, tools, hooks, commands,
  providers, and generation; `ExtensionHost::current()` returns the active set.

### Other API details

- `toml = "0.8"` is a `loom-script` dependency for manifest parsing.
- Legacy registration and result conversion are unchanged: tool results map
  strings, `{ error }`, `{ content, is_error }`, and tables to text/error
  results; provider streams exchange JSON tables; `before_model_call` events
  include `system` when present and `params`, `tools`, `messages`.

## Verification

- `crates/loom-script/tests/extensions.rs` covers loading, registration,
  ordering, result conversion, contained errors, and reload generations.
- `crates/loom-script/tests/hooks_v2.rs` covers decision tables, legacy return
  forms, and event notifications; `system_prompt.rs` covers
  `on_system_prompt`.
- `crates/loom-script/tests/entries.rs` covers `append_entry`, sinks,
  capabilities, and the stale-generation guard; `extension_packages.rs` covers
  `manifest.toml`, `requires` gating, and fingerprinting.
- `crates/loom-coding-agent/tests/scripting.rs` and `scripting_entries.rs`
  (both feature-gated) cover the coding-agent integration; run with
  `cargo test -p loom-coding-agent --features scripting`.

## Alternatives considered

**WASM plugin runtime.** Rejected in the original scripting note
([Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md)):
toolchain, binary-size, and complexity cost was not wanted; WASM stays ruled
out.

**pi-style global function API without a `loom` table.** Rejected: a single
`loom` table namespaces registration, events, and persistence, avoids polluting
Lua globals, and keeps the v1 table-style API compatible while v2 adds events
and decisions.

**Sandboxed extension execution.** Not adopted in v2: scripts remain trusted
in-process code with host permissions, so no permission gate is defined for
Lua; sandboxing remains deferred.

**Free-form return tables for every callback.** Rejected: the explicit
`decision` table makes `continue`/`modify`/`deny`/`ask` uniform across hooks,
while accepting legacy forms avoids breaking existing scripts.

## Consequences

- Lua extensions can observe every lifecycle event, transform the request-time
  system prompt, express allow/deny/ask/modify decisions uniformly, and persist
  custom session entries, without changes to `loom-core`.
- Preserving legacy return forms keeps v1 scripts working but forces the hook
  bridge to recognize both shapes; ambiguous tables fall back carefully and
  record runtime errors instead of panicking.
- Manifest `requires` gating lets hosts advertise capabilities and skip
  incompatible packages at load, while package installation/version negotiation
  is still deferred.
- The stale-generation guard prevents a reloaded-out callback from writing
  entries through a new generation's sink semantics.
- Scripts remain trusted and unsandboxed; this is a documented deployment
  constraint, not an enforced boundary.
