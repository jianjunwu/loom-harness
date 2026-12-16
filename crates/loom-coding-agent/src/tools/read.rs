use std::path::PathBuf;

use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args, schema_for};
use schemars::JsonSchema;
use serde::Deserialize;

use super::resolve_path;

const DEFAULT_LIMIT: u64 = 2000;

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadArgs {
    #[schemars(
        description = "Path of the file to read (relative to the workspace root or absolute)"
    )]
    path: String,
    #[schemars(description = "1-based line number to start reading from (default 1)")]
    offset: Option<u64>,
    #[schemars(description = "Maximum number of lines to read (default 2000)")]
    limit: Option<u64>,
}

pub struct ReadTool {
    root: PathBuf,
}

impl ReadTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Read a file and return its contents with 1-based line numbers. Supports offset and limit for pagination."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<ReadArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<ReadArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let full_path = resolve_path(&self.root, &args.path);
        let content = match std::fs::read_to_string(&full_path) {
            Ok(content) => content,
            Err(err) => {
                let path = &args.path;
                return ToolResult::error(format!("failed to read {path}: {err}"));
            }
        };

        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let offset = args.offset.unwrap_or(1).max(1) as usize;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT) as usize;
        let start = offset.saturating_sub(1).min(total);
        let end = start.saturating_add(limit).min(total);
        let mut output = lines[start..end]
            .iter()
            .enumerate()
            .map(|(index, line)| format!("{}: {}", start + index + 1, line))
            .collect::<Vec<_>>()
            .join("\n");
        let remaining = total - end;
        if remaining > 0 {
            output.push_str(&format!("\n... ({remaining} more lines)"));
        }
        ToolResult::text(output)
    }
}
