# loom-harness

A library-first Rust agent harness framework for coding agents and personal
assistants. `loom-core` provides a pi-style minimal agent loop and
provider-agnostic message, tool, event, hook, middleware, permission,
interaction, and context contracts with no I/O. Everything around it —
providers, session storage, the JSON-RPC app-server, tools, extensions, and UIs
— lives in separate crates that depend on `loom-core`, never the reverse.

Reference consumers are `loom-coding-agent` (a dogfood CLI with a REPL,
headless print mode, and `--app-server` mode) and `loom-pa` (personal-assistant
contracts and reference backends). `loom-evals` runs offline scripted
scenarios against the core loop.

## Repository layout

| Path | What it is |
| --- | --- |
| `crates/loom-core` | Loop and contracts: messages, tools, events, hooks, middleware, permissions, interactions, structured output, subagent runtime, error taxonomy, retry, compaction middleware, toolkit groups, cancellation. No filesystem, network, or storage I/O |
| `crates/loom-policy` | Permission rule engine (command/path globs, first-match), dangerous-command heuristic, `GuardedTool` |
| `crates/loom-protocol` | Wire-only JSON-RPC 2.0 app-server protocol: envelope, LF codec, methods, error codes, params/results, `SessionEvent` |
| `crates/loom-app-server` | App-server host library: dispatch, runtime, snapshots, durable journal, event translation, broker bridge, attachment staging |
| `crates/loom-providers` | Anthropic, OpenAI Chat Completions, and OpenAI Responses adapters, SSE streaming, media capability gating, model catalog and pricing |
| `crates/loom-session` | JSONL session schema v2 store and v1 migration, projection, compaction, media context budget, prompt snapshots, interactions, usage totals, microcompaction, branch summaries |
| `crates/loom-script` | Lua extension layer behind the `scripting` cargo feature |
| `crates/loom-resources` | `SKILL.md` and prompt-template discovery with project trust, `SkillTool` |
| `crates/loom-mcp` | MCP client: stdio and streamable HTTP transports, OAuth token-store trait, request timeouts, progress, tool adapters |
| `crates/loom-coding-agent` | Dogfood CLI (`loom`) and built-in tools (read/write/edit/bash/glob/grep, plan mode, `ask_user`, `delegate`), permissions, approvals, MCP wiring, context files, subagent host, media and compaction middleware |
| `crates/loom-pa` | Personal-assistant reference implementations and the `pa_demo` example |
| `crates/loom-evals` | Offline scenario runner: scripted model responses, built-in test tools, TOML expectations, `loom-eval` binary |
| `evals/` | Shipped eval scenarios (text response, tool call, tool error, max turns, exhausted responses) |
| `docs/protocol.md` | User-facing app-server protocol reference |
| `.agents/notes/` | Durable architecture notes and decisions |
| `tools/` | Agent-note verification, file-size ratchet, and their self-tests |

The workspace uses Rust edition 2024, resolver 3, and version `0.1.0`.

## Quick start

```sh
# Build and test the workspace
cargo build
cargo test

# Interactive coding-agent REPL (model provider + API key from config/env)
cargo run -p loom-coding-agent
cargo run -p loom-coding-agent -- --workspace /path/to/project

# Resume an existing session in the REPL
cargo run -p loom-coding-agent -- --resume <session-id>

# Headless: one turn, final assistant text on stdout
cargo run -p loom-coding-agent -- -p "Summarize the repository"
cargo run -p loom-coding-agent -- -p "List the failing tests" --output-format json

# Headless against an existing session, overriding model or permission mode
cargo run -p loom-coding-agent -- -p "Continue" --session <id> --model claude-sonnet-4-5 --permission-mode accept-edits

# JSON-RPC app-server over stdio (see docs/protocol.md)
cargo run -p loom-coding-agent -- --app-server [--workspace DIR]

# Run offline eval scenarios
cargo run -p loom-evals -- evals/

# Personal-assistant demo
cargo run -p loom-pa --example pa_demo
```

Headless `--print`/`-p` runs one turn without interactive prompts. Approvals
fail closed (a tool call requiring approval is denied and returned as a tool
error) unless the permission policy does not ask, for example with
`--permission-mode bypass` or `--permission-mode accept-edits`. Exit code is 0
only when the turn ends with `completed`; a runtime or config error, or any
other end reason, exits 1; invalid CLI usage exits 2. `--output-format text`
(default) writes the final assistant text plus newline; `--output-format json`
writes one translated `session/event` JSON line per event to stdout, with
diagnostics on stderr.

In the REPL, approvals prompt `y/N/a` (`a`/`always` persists an always-allow
rule to the user config), `ask_user` prompts for free-form input, Ctrl-C
cancels the running turn, and EOF denies pending prompts. Slash commands:
`/model [id]`, `/new`, `/sessions`, `/fork <entry-id>`, `/compact`, `/mode
[name]`, `/thinking [level]`, `/cost`, `/plan`, `/mcp [list]`, `/mcp
add|remove|enable|disable|reload ...`, `/init`, `/<name> [args]` (prompt
template), `/quit`.

## Configuration

Configuration is layered TOML. The user layer at
`~/.config/loom/config.toml` is overlaid field by field by the project layer at
`<workspace>/.loom/config.toml` (nested maps such as `[providers.*]` and
`[models.*]` merge per entry). `trust_project`, `permission_mode`, and
`permissions` are read only from the user layer; project config cannot grant
trust or define permission rules. Secrets come from environment variables, not
config files.

Top-level keys:

| Key | Purpose |
| --- | --- |
| `model`, `provider`, `base_url` | Default model, provider name, and API base URL (env overrides: `LOOM_MODEL`, `LOOM_PROVIDER`, `LOOM_BASE_URL`) |
| `[params]` | `max_tokens`, `temperature`, `thinking` (`{enabled, budget_tokens}`), `response_schema` |
| `thinking` | Named thinking level `off`, `low`, `medium`, or `high`; overrides `params.thinking` and can be changed with `/thinking` |
| `prompt_cache` | Opt into provider prompt caching when the catalog does not declare it |
| `[models.<id>]` | Per-model overrides: `provider`, `context_window`, `max_output_tokens` |
| `[providers.<name>]` | Named provider backends: `kind` (`anthropic`, `openai`, `openai-compatible`, `openai-responses`), `base_url`, `api_key_env`, `prompt_cache`, and `models` entries (`id`, `context_window`, `max_output_tokens`, `supports_images`, `prompt_caching`, `reasoning`, `supports_tool_call`, `pricing`) |
| `[permissions]` | Ordered `[[permissions.rules]]` entries: `action` (`allow`/`ask`/`deny`), `tool`, optional `command`, `path`, `argument_contains`, `reason` (user layer only) |
| `[retry]` | `max_retries`, `initial_backoff_ms`, `max_backoff_ms`, `jitter` |
| `[tools]` | `default_timeout_ms`, per-tool `timeouts`, `active_groups` (subset of `files`, `search`, `shell`, `planning`; unknown names are a config error) |
| `[media]` | `max_context_images` (default 5), `read_max_image_bytes` (default 5 MiB) |
| `[subagent]` | `max_concurrent` (default 4), `max_turns` (default 20) |
| `[compaction]` | `reserve_ratio` (default 0.2), `keep_turns` (default 2) |
| `permission_mode` | Builtin mode `default`, `accept-edits`, `bypass`, or `dont-ask`; omitted resolves to `bypass` |
| `trust_project` | Enables project resources and project MCP servers (user layer only) |
| `max_turns` | Caps model/tool turns per agent run (unbounded when omitted) |
| `output_budget_chars` | Tool output budget before full output is stored as an artifact |

Provider API keys are read from environment variables: `ANTHROPIC_API_KEY`
for `anthropic` and `OPENAI_API_KEY` for `openai`, `openai-compatible`, and
`openai-responses`, or the variable named by `api_key_env`. The built-in model
catalog includes Anthropic Claude and OpenAI GPT models with context windows,
modalities, capabilities, and pricing; switching models in the REPL appends a
model-change entry to the session.

`LOOM_CONFIG_DIR` overrides the user resource directory (default
`~/.config/loom`); it locates `AGENTS.md`/`SYSTEM.md`/`APPEND_SYSTEM.md`
fallbacks, `mcp.json`, skills, prompt templates, and the MCP OAuth token file.
The user `config.toml` path is always `~/.config/loom/config.toml`.

### MCP servers

MCP servers are configured in JSON, not TOML:

- User: `<user config dir>/mcp.json` (always loaded).
- Project: `<workspace>/.loom/mcp.json` (loaded only when `trust_project` is
  true; same-name entries replace user entries).

The file shape is `{"mcpServers": {"<name>": {...}}}`. Each server entry sets
exactly one of `command` (stdio; optional `args`, `env`) or `url` (streamable
HTTP; optional `headers`), plus an optional `disabled` flag. Tools are exposed
as `mcp__<server>__<tool>` and each server gets a deferred tool group
`mcp:<server>` that `tool_search` activates; servers exposing resources also
get `mcp__<server>__read_resource`. `/mcp` shows connection status and
`/mcp add|remove|enable|disable|reload` edits the user `mcp.json`. OAuth tokens
for HTTP servers are stored in `<user config dir>/mcp-auth.json`.

### Instruction files, skills, and prompt templates

- `AGENTS.md` files are discovered in the user config directory and then in
  workspace ancestors from outermost to innermost; their rendered blocks are
  combined under a 32 KiB cap and injected as the `context` prompt section.
- `SYSTEM.md` (nearest regular file searching workspace ancestors, then the
  user config directory) replaces the default role/guidelines sections of the
  system prompt.
- `APPEND_SYSTEM.md` (same lookup) is appended as `system_append`.
- Instruction files are re-read on every model call so edits apply to a running
  session; symlinks and non-regular files are ignored.
- Skills live in `<user config dir>/skills/<name>/SKILL.md` and prompt templates
  in `<user config dir>/prompts/*.md`. Project copies under `<workspace>/.loom/skills`
  and `<workspace>/.loom/prompts` load only when `trust_project` is enabled and
  override user entries by name. A template runs from the REPL as
  `/<name> [args]` with positional `$1`/`${1:-default}` substitution; `/init`
  asks the model to create or update the workspace `AGENTS.md`.

### Workspace state

The coding agent stores state under the workspace: sessions in
`.loom/sessions/<id>.jsonl` (JSONL schema v2), content-addressed blobs for
attachments and tool artifacts in `.loom/blobs/<sha256>`, plan files in
`.loom/plans/`, and optional subagent git worktrees in `.loom/worktrees/`.

## Protocol and architecture docs

- [App-server protocol reference](docs/protocol.md) — transport, framing,
  handshake, every method, events, interactions, attachments, durable journal,
  and limits.
- [loom-harness v2 architecture](.agents/notes/implemented/architecture/2026-12-16-loom-harness-v2.md)
  — the design baseline and crate responsibilities.
- Subsystem notes:
  [Session v2 schema](.agents/notes/implemented/architecture/2026-12-16-session-v2-schema.md),
  [Compaction and tool context](.agents/notes/implemented/architecture/2026-12-16-compaction-and-tool-context.md),
  [Permission model](.agents/notes/implemented/architecture/2026-12-16-permission-model.md),
  [JSON-RPC app-server protocol](.agents/notes/implemented/architecture/2026-12-16-app-server-protocol.md),
  [Error taxonomy and retry](.agents/notes/implemented/architecture/2026-12-16-error-taxonomy-and-retry.md),
  [Multimodal media contract](.agents/notes/implemented/architecture/2026-12-16-multimodal-media-contract.md),
  [MCP client](.agents/notes/implemented/feature/2026-12-16-mcp-client.md),
  [Lua extension v2](.agents/notes/implemented/architecture/2026-12-16-lua-extension-v2.md),
  [PA contracts and reference](.agents/notes/implemented/architecture/2026-12-16-pa-contracts-and-reference.md),
  and the
  [harness completion note](.agents/notes/implemented/architecture/2026-12-16-harness-completion.md)
  covering permission rules, user input, context files, MCP wiring, model
  configuration, structured output, subagent delegation, headless mode, eval
  scenarios, and tracing.
