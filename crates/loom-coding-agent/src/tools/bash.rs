use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use futures_timer::Delay;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args, schema_for};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::process::Command;

const MAX_OUTPUT_CHARS: usize = 30_000;

#[derive(Debug, Deserialize, JsonSchema)]
struct BashArgs {
    #[schemars(description = "Shell command to run with `sh -c` in the workspace root")]
    command: String,
    #[schemars(description = "Optional timeout in seconds")]
    timeout: Option<u64>,
}

pub struct BashTool {
    root: PathBuf,
}

impl BashTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

fn trim_trailing_newlines(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Run a shell command with `sh -c` in the workspace root and return its combined stdout and stderr."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<BashArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<BashArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error("command cancelled");
        }
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(&args.command)
            .current_dir(&self.root)
            .kill_on_drop(true);
        let output_future = command.output();
        tokio::pin!(output_future);

        let result = match args.timeout {
            Some(secs) => {
                let delay = Delay::new(Duration::from_secs(secs));
                tokio::pin!(delay);
                tokio::select! {
                    result = &mut output_future => result,
                    _ = &mut delay => {
                        return ToolResult::error(format!("command timed out after {secs}s"));
                    }
                    _ = ctx.cancel.cancelled() => {
                        return ToolResult::error("command cancelled");
                    }
                }
            }
            None => {
                tokio::select! {
                    result = &mut output_future => result,
                    _ = ctx.cancel.cancelled() => {
                        return ToolResult::error("command cancelled");
                    }
                }
            }
        };

        let output = match result {
            Ok(output) => output,
            Err(err) => return ToolResult::error(format!("failed to run command: {err}")),
        };
        let status = output.status;
        let stdout_cow = String::from_utf8_lossy(&output.stdout);
        let stderr_cow = String::from_utf8_lossy(&output.stderr);
        let stdout = trim_trailing_newlines(&stdout_cow);
        let stderr = trim_trailing_newlines(&stderr_cow);
        let mut text = match (stdout.is_empty(), stderr.is_empty()) {
            (true, true) => String::from("(no output)"),
            (false, true) => stdout.to_string(),
            (true, false) => stderr.to_string(),
            (false, false) => format!("{stdout}\n{stderr}"),
        };
        if text.chars().count() > MAX_OUTPUT_CHARS {
            let truncated: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
            text = format!("{truncated}\n... (output truncated)");
        }
        if status.success() {
            ToolResult::text(text)
        } else {
            match status.code() {
                Some(code) => ToolResult::error(format!("{text}\n(exit code {code})")),
                None => ToolResult::error(format!("{text}\n(exit code unknown)")),
            }
        }
    }
}
