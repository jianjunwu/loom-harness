//! Embedded Lua extension layer for loom-harness.
//!
//! Scripts are trusted code (there is no sandbox). Every loaded script shares a
//! global `loom` table with the same registration surface as in-process Rust
//! extensions:
//!
//! ```lua
//! loom.register_tool{
//!   name = "echo",
//!   description = "Echo text",
//!   schema = { type = "object", properties = { text = { type = "string" } } },
//!   execute = function(args, ctx)
//!     return args.text
//!   end,
//! }
//!
//! loom.register_command{
//!   name = "greet",
//!   description = "Greet someone",
//!   execute = function(args, ctx)
//!     return "hello " .. args
//!   end,
//! }
//!
//! loom.register_provider{
//!   name = "mock",
//!   stream = function(request)
//!     return {
//!       { type = "text_delta", index = 0, delta = "hi" },
//!       {
//!         type = "message",
//!         role = "assistant",
//!         content = { { type = "text", text = "hi" } },
//!       },
//!     }
//!   end,
//! }
//!
//! loom.on("before_tool_call", function(event)
//!   if event.tool_name == "bash" and event.arguments.command:find("rm", 1, true) then
//!     return { deny = "rm is blocked" }
//!   end
//! end)
//! ```
//!
//! # Loading and reload
//!
//! [`ExtensionHost`] loads `*.lua` files (regular files only) from
//! [`extension_dirs`]: user config `extensions/` first, then workspace
//! `.loom/extensions`, with file names sorted within each directory. Later
//! registrations replace earlier ones by name, so workspace scripts override
//! user scripts. Load errors are contained in [`ExtensionSet::load_errors`].
//! [`ExtensionHost::reload_if_changed`] fingerprints file paths, contents,
//! lengths, and mtimes and builds a fresh Lua state (generation + 1) before
//! swapping it in; callers holding an older [`ExtensionSet`], tool, or hook keep
//! running against the old Lua state.
//!
//! # Tool context and results
//!
//! `execute(args, ctx)` receives the JSON arguments as a Lua table and a context
//! table with `tool_call_id`, `tool_name`, `workspace`, `config_dir` (string or
//! nil), `is_cancelled()`, and `log(message)` / `log(level, message)` (written
//! to stderr prefixed `[extension] `). A string return becomes a text result; a
//! table `{ error = "..." }` becomes an error result; a table
//! `{ content = "...", is_error = true|false }` becomes a text or error result,
//! with non-string content rendered as text or JSON; a `content` array of
//! content blocks (including media blocks) is preserved as structured content,
//! and a table without those keys and any other scalar are JSON-serialized into
//! text; `nil` yields empty text.
//!
//! # Hooks
//!
//! `loom.on(event, fn)` accepts `before_model_call`, `after_model_call`,
//! `before_tool_call`, `after_tool_call`, `transform_context`, and
//! `transform_input`. Callbacks receive an event table and run in registration
//! order on the current (possibly already rewritten) context. Returning
//! `nil`/`false` passes through. For single-text input, `transform_input`
//! receives `ev.input` (string) and accepts a replacement string or
//! `{ decision = "modify", input = "..." }`. For input containing media or
//! multiple blocks, the event exposes `ev.content` (a content-block array
//! table) instead of `ev.input`; a returned string collapses the input to one
//! text block, while a bare block array or
//! `{ decision = "modify", content = { ... } }` replaces the content blocks.
//! `transform_context` accepts a replacement message array. `before_model_call`
//! accepts `{ deny = "..." }` or `{ deny = true }`, and may update `model`,
//! `params`, and `messages`. `after_model_call` accepts a replacement message
//! table. `before_tool_call` accepts `{ deny = ... }`, may replace `arguments`
//! and/or `tool_name`, or (with none of those keys) treats the whole returned
//! table as replacement arguments. `after_tool_call` accepts `{ error = "..." }`,
//! `{ content = "...", is_error = bool }`, or a full `ToolResult` JSON table.
//! Runtime Lua errors and malformed returns are recorded in
//! [`ExtensionSet::take_runtime_errors`] and treated as pass-through.
//!
//! # Commands and providers
//!
//! Command `execute(args, ctx)` receives the raw argument string and a context
//! table with `workspace`, `config_dir`, and `log`; string/nil returns become
//! output (`""` for nil), other values are JSON-serialized. Provider
//! `stream(request)` receives `{ model, messages, tools, params }` as JSON-
//! converted tables and returns an array of `ModelEvent` JSON tables; an
//! `{ type = "error", error = "message" }` table is accepted as shorthand for a
//! provider error event.
//!
//! # Errors
//!
//! Script errors never panic or crash the host. Load and registration errors
//! are stored in [`ExtensionSet::load_errors`], and runtime errors (hook, tool,
//! command, provider failures or malformed returns) accumulate until drained by
//! [`ExtensionSet::take_runtime_errors`].

mod convert;
mod decision;
mod hook;
mod host;
mod manifest;
mod provider;
mod registrations;
mod runtime;
mod set;
mod tool;

use serde::Serialize;

pub use host::{
    EntrySink, ExtensionCapabilities, ExtensionHost, ExtensionOptions, default_config_dir,
    extension_dirs,
};
pub use set::ExtensionSet;

/// A contained script error, attributed to a script file or extension callback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionError {
    /// Script path for load errors, or a callback label such as `hook:before_tool_call`.
    pub source: String,
    /// Human-readable error details.
    pub message: String,
}

impl std::fmt::Display for ExtensionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.source, self.message)
    }
}

impl std::error::Error for ExtensionError {}

/// Metadata for a Lua-registered slash-style command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionCommandInfo {
    pub name: String,
    pub description: String,
}
