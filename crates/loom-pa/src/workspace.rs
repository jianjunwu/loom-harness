use std::path::{Path, PathBuf};

use loom_core::{PromptSection, Workspace, WorkspaceInfo};

/// Workspace rooted at a local directory.
///
/// Trust defaults to false so a workspace must opt in before the app grants
/// mutating tools or memory writes.
#[derive(Debug, Clone)]
pub struct LocalWorkspace {
    info: WorkspaceInfo,
    root: PathBuf,
    trusted: bool,
    sections: Vec<PromptSection>,
}

impl LocalWorkspace {
    pub fn new(info: WorkspaceInfo, root: impl Into<PathBuf>) -> Self {
        Self {
            info,
            root: root.into(),
            trusted: false,
            sections: Vec::new(),
        }
    }

    pub fn with_trusted(mut self, trusted: bool) -> Self {
        self.trusted = trusted;
        self
    }

    pub fn with_section(mut self, section: PromptSection) -> Self {
        self.sections.push(section);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Workspace for LocalWorkspace {
    fn info(&self) -> &WorkspaceInfo {
        &self.info
    }

    fn prompt_sections(&self) -> Vec<PromptSection> {
        self.sections.clone()
    }

    fn is_trusted(&self) -> bool {
        self.trusted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> WorkspaceInfo {
        WorkspaceInfo {
            id: "home".to_string(),
            name: "Home".to_string(),
            description: Some("Personal workspace".to_string()),
        }
    }

    #[test]
    fn defaults_are_untrusted_and_sectionless() {
        let workspace = LocalWorkspace::new(info(), "/tmp/home");
        assert_eq!(workspace.root(), Path::new("/tmp/home"));
        assert_eq!(workspace.info(), &info());
        assert!(!workspace.is_trusted());
        assert!(workspace.prompt_sections().is_empty());
        // Default memory namespace keeps workspaces isolated by id.
        assert_eq!(workspace.memory_namespace(), "home");
    }

    #[test]
    fn builders_attach_trust_and_sections() {
        let section = PromptSection::new("notes", "Notes", "Keep it short.");
        let workspace = LocalWorkspace::new(info(), PathBuf::from("/tmp/home"))
            .with_trusted(true)
            .with_section(section.clone());
        assert!(workspace.is_trusted());
        assert_eq!(workspace.prompt_sections(), vec![section]);
    }
}
