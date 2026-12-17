use std::path::PathBuf;

use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args, schema_for};
use schemars::JsonSchema;
use serde::Deserialize;

use super::file_lock::with_file_mutation_lock;
use super::resolve_path;

const UTF8_BOM: char = '\u{feff}';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Crlf,
    Cr,
}

impl LineEnding {
    fn detect(text: &str) -> Self {
        if text.contains("\r\n") {
            Self::Crlf
        } else if text.contains('\r') {
            Self::Cr
        } else {
            Self::Lf
        }
    }

    fn apply(self, normalized: &str) -> String {
        match self {
            Self::Lf => normalized.to_string(),
            Self::Crlf => normalized.replace('\n', "\r\n"),
            Self::Cr => normalized.replace('\n', "\r"),
        }
    }
}

/// Normalize CRLF and lone CR to LF so `old_string` from the read tool (which
/// strips CR) matches files with non-LF line endings.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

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
        with_file_mutation_lock(&full_path, async {
        let path = &args.path;
        let content = match std::fs::read_to_string(&full_path) {
            Ok(content) => content,
            Err(err) => return ToolResult::error(format!("failed to read {path}: {err}")),
        };
        if args.old_string.is_empty() {
            return ToolResult::error("old_string must not be empty");
        }
        let (has_bom, body) = match content.strip_prefix(UTF8_BOM) {
            Some(rest) => (true, rest),
            None => (false, content.as_str()),
        };
        let eol = LineEnding::detect(body);
        let normalized_content = normalize_newlines(body);
        let old_string = normalize_newlines(&args.old_string);
        let new_string = normalize_newlines(&args.new_string);
        if old_string.is_empty() {
            return ToolResult::error("old_string must not be empty");
        }
        if old_string == new_string {
            return ToolResult::error("old_string and new_string are identical");
        }
        let count = normalized_content.matches(&old_string).count();
        if count == 0 {
            return ToolResult::error(format!("old_string not found in {path}"));
        }
        let replace_all = args.replace_all == Some(true);
        if count > 1 && !replace_all {
            return ToolResult::error(format!(
                "old_string appears {count} times in {path}; provide more context or set replace_all"
            ));
        }
        let (normalized_updated, replacements) = if replace_all {
            (normalized_content.replace(&old_string, &new_string), count)
        } else {
            (normalized_content.replacen(&old_string, &new_string, 1), 1)
        };
        let updated_body = eol.apply(&normalized_updated);
        let updated = if has_bom {
            format!("{UTF8_BOM}{updated_body}")
        } else {
            updated_body
        };
        if let Err(err) = std::fs::write(&full_path, updated.as_bytes()) {
            return ToolResult::error(format!("failed to write {path}: {err}"));
        }
        ToolResult::text(format!("edited {path} ({replacements} replacement(s))"))
        })
        .await
    }
}
