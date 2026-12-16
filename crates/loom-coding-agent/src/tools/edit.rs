use std::path::PathBuf;

use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args, schema_for};
use schemars::JsonSchema;
use serde::Deserialize;

use super::resolve_path;

#[derive(Debug, Deserialize, JsonSchema)]
struct EditArgs {
    #[schemars(
        description = "Path of the file to edit (relative to the workspace root or absolute)"
    )]
    path: String,
    #[schemars(description = "Exact text to find in the file")]
    old_string: String,
    #[schemars(description = "Text to replace old_string with")]
    new_string: String,
    #[schemars(description = "Replace every occurrence instead of requiring a unique match")]
    replace_all: Option<bool>,
}

pub struct EditTool {
    root: PathBuf,
}

impl EditTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Replace an exact string in a file. Fails if the match is ambiguous unless replace_all is set."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<EditArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<EditArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let full_path = resolve_path(&self.root, &args.path);
        let path = &args.path;
        let content = match std::fs::read_to_string(&full_path) {
            Ok(content) => content,
            Err(err) => return ToolResult::error(format!("failed to read {path}: {err}")),
        };
        if args.old_string.is_empty() {
            return ToolResult::error("old_string must not be empty");
        }
        if args.old_string == args.new_string {
            return ToolResult::error("old_string and new_string are identical");
        }
        let count = content.matches(&args.old_string).count();
        if count == 0 {
            return ToolResult::error(format!("old_string not found in {path}"));
        }
        let replace_all = args.replace_all == Some(true);
        if count > 1 && !replace_all {
            return ToolResult::error(format!(
                "old_string appears {count} times in {path}; provide more context or set replace_all"
            ));
        }
        let (updated, replacements) = if replace_all {
            (content.replace(&args.old_string, &args.new_string), count)
        } else {
            (content.replacen(&args.old_string, &args.new_string, 1), 1)
        };
        if let Err(err) = std::fs::write(&full_path, updated.as_bytes()) {
            return ToolResult::error(format!("failed to write {path}: {err}"));
        }
        ToolResult::text(format!("edited {path} ({replacements} replacement(s))"))
    }
}
