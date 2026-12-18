use loom_subagent::SubagentLimits;

/// What to do with a delegated child's git worktree after its run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeCleanup {
    /// Leave the worktree on disk for review (default).
    #[default]
    Keep,
    /// Remove the worktree after a successful child run.
    CleanOnSuccess,
    /// Remove the worktree after the run regardless of success.
    Clean,
}

/// `[subagent]`: bounds for delegated child agents.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubagentSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_cleanup: Option<WorktreeCleanup>,
}

impl SubagentSettings {
    pub fn resolved(&self) -> SubagentLimits {
        let defaults = SubagentLimits::default();
        SubagentLimits::new(
            self.max_concurrent.unwrap_or(defaults.max_concurrent),
            self.max_turns.unwrap_or(defaults.max_turns),
        )
    }

    pub fn resolved_worktree_cleanup(&self) -> WorktreeCleanup {
        self.worktree_cleanup.unwrap_or_default()
    }

    pub(crate) fn merged_with(&self, overlay: &SubagentSettings) -> SubagentSettings {
        SubagentSettings {
            max_concurrent: overlay.max_concurrent.or(self.max_concurrent),
            max_turns: overlay.max_turns.or(self.max_turns),
            worktree_cleanup: overlay.worktree_cleanup.or(self.worktree_cleanup),
        }
    }
}
