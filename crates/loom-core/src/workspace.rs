use serde::{Deserialize, Serialize};

use crate::prompt::PromptSection;

/// Identity and optional operator-facing description of a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Boundary for personal-assistant workspaces. Implementations live in apps;
/// core only reads static metadata and prompt context.
pub trait Workspace: Send + Sync {
    fn info(&self) -> &WorkspaceInfo;

    /// Workspace-specific system prompt context, inserted ahead of base sections.
    fn prompt_sections(&self) -> Vec<PromptSection> {
        Vec::new()
    }

    /// Memory scope isolation key; defaults to the workspace id so distinct
    /// workspaces never share recall unless they opt in.
    fn memory_namespace(&self) -> &str {
        self.info().id.as_str()
    }

    /// Project trust gate. Defaults to false so untrusted workspaces never
    /// get mutating tools or memory writes without an explicit opt-in.
    fn is_trusted(&self) -> bool {
        false
    }
}
