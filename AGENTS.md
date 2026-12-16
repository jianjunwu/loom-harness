# loom-harness

Library-first Rust agent harness: a pi-style minimal agent loop and its
provider-agnostic message, tool, event, and hook contracts. Core owns the loop
and transcript vocabulary; apps own persistence, providers, tools, and UI.

Read first: [loom-harness core architecture](.agents/notes/implemented/architecture/2026-12-16-loom-harness-architecture.md) before changing `crates/loom-core/` (loop, events, messages, tools, provider boundary); [Embedded Lua scripting extension layer](.agents/notes/implemented/architecture/2026-12-16-scripting-extension-layer.md) before touching extension points or `crates/loom-script/`.

## Repository layout

```
crates/                Cargo workspace members (crates/*, edition 2024, resolver 3)
  loom-core/           Core library; no I/O, light deps only
    src/
      agent.rs         pi-style loop, steering queue, AgentConfig/AgentBuilder
      event.rs         AgentEvent, ModelEvent + MessageDelta (wire deltas)
      message.rs       Role, ContentBlock, Message, ToolResult, Usage, StopReason
      tool.rs          Object-safe Tool trait, ToolSpec, ToolContext, schema_for
      provider.rs      ModelProvider trait, ModelRequest, ModelParams
      hooks.rs         Hook trait + HookRegistry (transform, before/after calls)
      cancellation.rs  CancellationToken (parent/child tree, wakers)
      error.rs         LoomError variants
      testing.rs       ScriptedProvider mock for offline tests
    tests/
      agent_loop.rs    Loop behavior: multi-turn, tools, hooks, cancel, steering
      contract.rs      Serde round-trips and trait contracts
  loom-providers/      Anthropic/OpenAI direct HTTP adapters, retries, catalog
  loom-session/        JSONL tree session store, projection, compaction
  loom-script/         Lua extension layer, behind the `scripting` feature
  loom-coding-agent/   Dogfood CLI and built-in coding tools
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
- No system deps; HTTP/tokio dependencies belong to `loom-providers`, never to
  `loom-core`.

## Commands

```sh
cargo build
cargo test                         # all workspace tests
cargo test -p loom-core
cargo test --test agent_loop       # loop behavior
cargo test --test contract         # type/serde contracts

cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings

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
  providers, and frontends depend on it, not the reverse.
- The loop hard-codes no storage, filesystem, or UI: it runs on an injected
  streaming `ModelProvider`, the tool list, hooks, and steering.
- `AgentEvent` is immutable once emitted. `ModelEvent` deltas exist for
  streaming; the terminal `ModelEvent::Message(Message)` is the transcript
  unit. `ModelRequest` has no separate `system` field — the system prompt is a
  `System` message in the transcript.
- `Tool` stays object-safe. `ToolSpec.timeout` is `Option` with no global
  default; `execution_mode` defaults to `parallel`, and if any call in an
  assistant batch declares `sequential`, the whole batch runs sequentially with
  results recorded in assistant source order.
- Bad tool arguments and timeouts become `is_error` tool results and the loop
  continues; a non-recoverable model error emits `AgentEvent::Error` and ends
  the turn. `LoomError` (Provider, Tool, Session, Cancel, Config) lives in
  `crates/loom-core/src/error.rs`.
- Cancellation flows through `CancellationToken` into model streams and tools;
  cancel ends with `agent_end` reason=cancelled.
- Runtime extension is Lua via `mlua` in `loom-script` behind the `scripting`
  cargo feature; WASM plugin runtimes are ruled out. Scripts are trusted code
  (no sandbox).

## Conventions

- Tests first: every fix ships a regression test that fails without it.
- Code, comments, and docs are English.
- Comments state why and the constraint, not what the next line does; durable
  rationale lives in `.agents/notes/`.
- Provider and agent tests are offline: drive the loop with
  `ScriptedProvider`; provider crates add fixture/wiremock tests, never live
  API calls in CI.
- Config is layered TOML: project `.loom/config.toml` over
  `~/.config/loom/config.toml`; secrets come from env vars
  (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`).
- Commits do not list Claude as collaborator or co-author.

## Testing policy

- Tests are deterministic and offline. `ScriptedProvider` scripts
  `Vec<ModelEvent>` responses and records received `ModelRequest`s.
- `tests/agent_loop.rs` covers behavior (multi-turn, parallel/sequential
  batches, timeouts, cancellation, steering, hooks); `tests/contract.rs` covers
  serde round-trips and trait contracts.
- Prefer the focused test over the full suite while iterating.

## Known pitfalls

- Default-parallel tool execution: any mutating tool must declare
  `ExecutionMode::Sequential` explicitly.
- No default tool timeout: a hung tool stays hung unless its `ToolSpec` sets
  `timeout`.
- Storing the system prompt in the transcript can bloat sessions when tools or
  the loadout change; pi-style section diffing must be handled carefully.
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
