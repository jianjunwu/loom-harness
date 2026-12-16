use std::path::{Path, PathBuf};

use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args, schema_for};
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{display_path, resolve_path};

const MAX_MATCHES: usize = 200;
const SKIPPED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

#[derive(Debug, Deserialize, JsonSchema)]
struct GrepArgs {
    #[schemars(description = "Regular expression to search for")]
    pattern: String,
    #[schemars(description = "File or directory to search (defaults to the workspace root)")]
    path: Option<String>,
    #[schemars(description = "Optional glob pattern to filter which files are searched")]
    glob: Option<String>,
}

pub struct GrepTool {
    root: PathBuf,
}

impl GrepTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let path = entry.path();
        if file_type.is_dir() {
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            if SKIPPED_DIRS.contains(&file_name.as_ref()) {
                continue;
            }
            collect_files(&path, out);
        } else if file_type.is_file() {
            out.push(path);
        }
    }
}

fn matches_glob(pattern: &glob::Pattern, file: &Path, base_dir: &Path) -> bool {
    if let Ok(relative) = file.strip_prefix(base_dir) {
        pattern.matches_path(relative)
    } else if let Some(file_name) = file.file_name() {
        pattern.matches_path(Path::new(file_name))
    } else {
        false
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents for a regular expression, returning matching lines with line numbers."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<GrepArgs>()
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
        let args = match parse_tool_args::<GrepArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let regex = match Regex::new(&args.pattern) {
            Ok(regex) => regex,
            Err(err) => {
                let pattern = &args.pattern;
                return ToolResult::error(format!("invalid regex {pattern}: {err}"));
            }
        };
        let glob_filter = match &args.glob {
            Some(glob) => match glob::Pattern::new(glob) {
                Ok(pattern) => Some(pattern),
                Err(err) => return ToolResult::error(format!("invalid glob pattern: {err}")),
            },
            None => None,
        };
        let target = match &args.path {
            Some(path) => resolve_path(&self.root, path),
            None => self.root.clone(),
        };
        let metadata = match std::fs::metadata(&target) {
            Ok(metadata) => metadata,
            Err(err) => {
                let label = args
                    .path
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| self.root.display().to_string());
                return ToolResult::error(format!("failed to access {label}: {err}"));
            }
        };
        let (base_dir, files) = if metadata.is_dir() {
            let mut files = Vec::new();
            collect_files(&target, &mut files);
            (target.clone(), files)
        } else if metadata.is_file() {
            let base_dir = target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.root.clone());
            (base_dir, vec![target.clone()])
        } else {
            let label = display_path(&self.root, &target);
            return ToolResult::error(format!("path is neither a file nor a directory: {label}"));
        };

        let mut files: Vec<PathBuf> = files
            .into_iter()
            .filter(|file| match &glob_filter {
                Some(pattern) => matches_glob(pattern, file, &base_dir),
                None => true,
            })
            .collect();
        files.sort();

        let mut matches: Vec<String> = Vec::new();
        let mut truncated = false;
        'search: for file in &files {
            let bytes = match std::fs::read(file) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            if bytes.contains(&0) {
                continue;
            }
            let content = match String::from_utf8(bytes) {
                Ok(content) => content,
                Err(_) => continue,
            };
            let display = display_path(&self.root, file);
            for (index, line) in content.lines().enumerate() {
                if !regex.is_match(line) {
                    continue;
                }
                if matches.len() >= MAX_MATCHES {
                    truncated = true;
                    break 'search;
                }
                matches.push(format!("{display}:{}: {line}", index + 1));
            }
        }
        if matches.is_empty() {
            return ToolResult::text("no matches");
        }
        let mut output = matches.join("\n");
        if truncated {
            output.push_str("\n... (more matches truncated)");
        }
        ToolResult::text(output)
    }
}
