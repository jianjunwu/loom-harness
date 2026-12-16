# Agent Note: Session v2 schema

Status: implemented

## Problem

The v1 JSONL session store had no schema version, stored the system prompt as
`Role::System` message entries, and had entries only for messages, model
changes, compaction, and unnamespaced custom data. The v2 architecture needs
request-time prompt snapshots, usage records, pending and resolved
interactions, branch summaries, namespaced custom entries, and an inclusive
compaction boundary — while still loading existing v1 sessions. This note is a
subsystem record of the
[loom-harness v2 architecture](2026-12-16-loom-harness-v2.md).

## Decision

JSONL remains the canonical append-only event log. Schema version 2 is defined
in `crates/loom-session/src/entry.rs`, projection and ordering in
`session.rs`, prompt snapshots in `prompt.rs`, interactions in
`interaction.rs`, usage in `usage.rs`, branch helpers in `branch.rs`, and
store/delete operations in `store.rs`.

### Schema version and migration

- Every `SessionEntry` serializes schema version as `v`; legacy lines lacking
  `v` deserialize as version 1. `CURRENT_SCHEMA_VERSION` is 2 and new entries
  stamp it.
- `parse_entry_line` / `parse_entry_line_at` parse and migrate each entry,
  reporting errors as a session-kind `LoomError` (`LoomError::session`) with a
  line number.
- `migrate_entry` upgrades a root (no `parentId`) v1 `Message` with role
  `System` into a `PromptSnapshot`: prompt is the joined text blocks, one
  `PromptSection::new("legacy-system", "System", prompt)`, empty tool list,
  `changed_sections = None`, `tools_changed = false`. Mid-transcript System
  reminders stay model-visible as user messages `[legacy system]\n{text}` and
  never masquerade as the session's latest prompt snapshot. All other v1
  entries are stamped version 2 unchanged.
- Entries from a schema newer than `CURRENT_SCHEMA_VERSION` are rejected with
  a session-kind `LoomError` (`unsupported session schema version`) instead of
  being reinterpreted; `migrate_entry` returns `Result<SessionEntry, LoomError>`.
- `LeafRecord` (`{"type":"leaf","leafId":...}`) is still parsed alongside
  entries through `ParsedLine`.

### Entry kinds

- `Message { message }`, `ModelChange { model, provider: Option<String> }`.
- `Compaction { summary, replaces_up_to, tokens_before: Option<usize>,
  first_kept_entry_id: Option<EntryId> }`. `replaces_up_to` keeps v1 exclusive
  semantics (keep entries strictly after the boundary);
  `first_kept_entry_id` is the v2 inclusive boundary (keep the boundary entry
  and everything after it).
- `Custom { data, namespace: Option<String> }` for namespaced extension or app
  entries. The coding agent and app-server use the `session` namespace for a
  display name (`data: {"name": ...}`) and the coding agent uses the `subagent`
  namespace for child-session metadata.
- `BranchSummary { summary, from_leaf: Option<EntryId> }`.
- `Usage { usage, model: Option<String> }`.
- `PromptSnapshot { prompt, sections, tools, changed_sections: Option<Vec<String>>,
  tools_changed: bool }`.
- `PendingInteraction { interaction }` and
  `InteractionResolved { interaction_id, resolution }`.
- `EntryKind` serializes with a snake_case `type` tag and flattened into the
  entry line.

### System-free projection and compaction boundaries

- `project_entry` skips `Message` entries whose role is `System` defensively
  (v2 prompts are request-time), projects `BranchSummary` as a user message
  `[branch summary]\n{summary}`, and ignores all other metadata entries.
- `Session::path` follows parent links from the current leaf to the root and
  errors on unknown leaves, cycles, or dangling parents.
- `effective_messages` finds the last compaction on the path. If
  `first_kept_entry_id` is present it is inclusive; otherwise `replaces_up_to`
  is exclusive. A boundary that is not on the path is a session error. The
  projection emits a synthetic user message `[compaction summary]\n{summary}`
  with no backing entry id, then messages from the boundary onward paired with
  their entry ids.
- `project_messages(path)` and `Session::project_at` expose the same rules for
  an explicit path. `validated_path` accepts any input order by starting at the
  unique unreferenced leaf and rejects cycles, dangling parents, multiple
  leaves, and detached entries (`path does not form a single chain`).

### Prompt snapshots

- `latest_prompt_snapshot` scans the current path for the latest
  `PromptSnapshot`.
- `record_prompt_snapshot(store, session_id, prompt, sections, tools)` returns
  `Ok(None)` when the rendered prompt, sections, and tool list all equal the
  latest snapshot on the path. Otherwise it appends a snapshot, computing
  `changed_sections` with `SystemPrompt::diff` and `tools_changed` by comparing
  the tool lists; the first snapshot records `changed_sections = None` and
  `tools_changed = false`.

### Interaction and usage helpers

- `pending_interactions(session)` walks the current path, adds
  `PendingInteraction` entries, and removes them when a matching
  `InteractionResolved` appears.
- `resolve_interaction(store, session_id, interaction_id, resolution)` requires
  the interaction to be currently pending (otherwise a session-kind `LoomError`
  with `interaction is not pending`) and appends `InteractionResolved`.
- `latest_usage(session)` returns the latest `Usage` entry on the current path
  that still describes the current context window: a `Compaction` entry resets
  it to `None`, so callers pairing it with `needs_compaction_with_usage` do not
  re-trigger compaction from stale pre-compaction usage;
  `record_usage(store, session_id, &usage, model)` appends one.
- `usage_totals(session)` aggregates every `Usage` entry on the current path
  into `ModelUsageTotals { model, input_tokens, output_tokens,
  cache_read_input_tokens, cache_creation_input_tokens }` ordered by model id
  (unattributed `None` first). Unlike `latest_usage`, compaction does not reset
  these lifetime per-branch totals; they feed `/cost` and the app-server
  snapshot `usage` summary.
- `SessionStore::delete(id)` removes a stored session and its history; the
  default trait implementation returns a session-kind error ("session deletion
  is not supported") so existing mocks keep compiling. `FileSessionStore`
  validates the session id, removes `<id>.jsonl`, and returns `session not
  found` when the file is missing.

### Branch summaries and forking

- `BranchSummary { summary, from_leaf }` projects as a user message
  `[branch summary]\n{summary}` and is ignored by compaction boundary scans.
- `append_branch_summary(store, id, summary, from_leaf)` validates `from_leaf`
  when present; `branch_since(session, ancestor_id)` projects messages strictly
  after an ancestor under the same compaction rules; `summarize_branch` rejects
  an empty tail or empty summary.
- `fork_with_summary(store, id, from_entry_id, summarizer)` summarizes the
  abandoned tail before moving the leaf. When the fork point is the leaf or the
  tail has no projected messages it behaves like `SessionStore::fork` with no
  summary; otherwise it moves the leaf, appends the summary at the fork point
  with `from_leaf = old_leaf`, and returns `ForkOutcome { summary_entry, leaf }`
  where `leaf` is the summary entry. Unknown entries and empty summaries error
  without moving the leaf.

## Verification

- `crates/loom-session/tests/entry_serde.rs` and `v2_entries.rs` cover version
  serialization, new entry kinds, and migration.
- `projection_v2.rs`, `prompt_snapshot.rs`, `interactions.rs`, `usage.rs`,
  `session_store.rs`, and `branch_summary.rs` cover projection, snapshot
  dedup/diff, interaction lifecycle, usage totals, store deletion, and branch
  helpers including `fork_with_summary`.
- The session tests run offline under `cargo test --workspace`.

## Alternatives considered

**Replace JSONL with SQLite.** Rejected: JSONL stays append-only,
human-auditable, and supports fork/rewind and diffing without rewriting
history; SQLite would add a storage dependency to session reading.

**Leave entries unversioned and parse leniently.** Rejected: an explicit `v`
on every line makes migration deterministic and lets old sessions be upgraded
at load instead of accumulating heuristic parsing paths.

**Keep a long-lived serializable `AgentState` as the session source.** Rejected:
the event log is the single source of truth; pending interactions and prompt
snapshots are entries, and agents can be rebuilt per request.

## Consequences

- Old v1 sessions remain readable and their root legacy system prompt is
  preserved as an informational `legacy-system` snapshot rather than projected
  into the model transcript; mid-transcript System reminders are kept as user
  reminder messages so model-visible context is not silently lost.
- Two compaction boundaries coexist for compatibility; readers must prefer
  `first_kept_entry_id` when present and treat `replaces_up_to` as exclusive.
- Prompt snapshots are small and change-driven, so sessions no longer grow with
  a full copy of the prompt on every turn, at the cost of reconstructing the
  live prompt through core prompt assembly and `on_system_prompt` hooks.
