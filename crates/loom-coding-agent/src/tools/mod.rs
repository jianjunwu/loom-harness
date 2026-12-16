//! Built-in coding tools bound to a workspace root.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::Tool;

use crate::permission::PlanModeState;

pub mod ask_user;
pub mod bash;
pub mod delegate;
pub mod edit;
pub mod glob_tool;
pub mod grep;
pub mod plan;
pub mod read;
pub mod timeout;
pub mod tool_search;
pub mod write;

pub use ask_user::AskUserTool;
pub use bash::BashTool;
pub use delegate::DelegateTool;
pub use edit::EditTool;
pub use glob_tool::GlobTool;
pub use grep::GrepTool;
pub use plan::{EnterPlanModeTool, ExitPlanModeTool};
pub use read::ReadTool;
pub use timeout::TimeoutTool;
pub use tool_search::{ToolSearchTool, toolkit_with_tool_search};
pub use write::WriteTool;

/// All built-in tools bound to a workspace root, in order: read, write, edit,
/// bash, glob, grep, enter_plan_mode, exit_plan_mode.
pub fn builtin_tools(root: impl Into<PathBuf>, plan: PlanModeState) -> Vec<Arc<dyn Tool>> {
    builtin_tools_with_image_limit(root, plan, crate::config::DEFAULT_READ_MAX_IMAGE_BYTES)
}

/// Like [`builtin_tools`], configuring the image byte limit accepted by the
/// read tool.
pub fn builtin_tools_with_image_limit(
    root: impl Into<PathBuf>,
    plan: PlanModeState,
    read_max_image_bytes: usize,
) -> Vec<Arc<dyn Tool>> {
    let root = root.into();
    vec![
        Arc::new(ReadTool::with_max_image_bytes(
            root.clone(),
            read_max_image_bytes,
        )),
        Arc::new(WriteTool::new(root.clone())),
        Arc::new(EditTool::new(root.clone())),
        Arc::new(BashTool::new(root.clone())),
        Arc::new(GlobTool::new(root.clone())),
        Arc::new(GrepTool::new(root)),
        Arc::new(EnterPlanModeTool::new(plan.clone())),
        Arc::new(ExitPlanModeTool::new(plan)),
    ]
}

/// Resolve a user-supplied path: relative paths join `root`, absolute paths
/// are used as-is.
pub(crate) fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    }
}

/// Render a path relative to the workspace root when it lies under it, else
/// display it as-is.
pub(crate) fn display_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}
