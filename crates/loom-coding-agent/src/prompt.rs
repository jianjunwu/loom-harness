use std::path::Path;

use loom_core::{Hook, LoomError, PromptSection, SystemPrompt, ToolDefinition};
use loom_resources::ResourceSet;

use crate::permission::PlanModeState;

pub const GUIDELINES: [&str; 6] = [
    "- Use tools to inspect and modify files in the workspace.",
    "- Prefer read and edit over bash for file edits.",
    "- Paths are resolved relative to the workspace.",
    "- For non-trivial tasks, use enter_plan_mode to plan and exit_plan_mode to submit the plan for approval.",
    "- Keep answers concise.",
    "- Report what changed.",
];

/// Structured, deterministic system prompt. Sections stay addressable so
/// snapshots can report per-section changes; the wire prompt is `render()`.
/// Uses recorded workspace trust and fails closed when none was recorded.
pub fn build_system_prompt_sections(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
) -> SystemPrompt {
    build_system_prompt_sections_with_plan(workspace, tools, resources, None)
}

/// Builds the prompt sections with explicit project trust for instruction
/// overrides (`SYSTEM.md`/`APPEND_SYSTEM.md`).
pub fn build_system_prompt_sections_with_trust(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
    trust_project: bool,
) -> SystemPrompt {
    build_system_prompt_sections_inner(workspace, tools, resources, None, trust_project)
}

/// Like [`build_system_prompt_sections`], adding the persisted plan section
/// after the workspace (or context) section when a non-empty plan file exists,
/// then applying context instruction files for the workspace.
pub fn build_system_prompt_sections_with_plan(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
    plan: Option<&PlanModeState>,
) -> SystemPrompt {
    let trust_project = crate::context_files::workspace_is_trusted(workspace);
    build_system_prompt_sections_inner(workspace, tools, resources, plan, trust_project)
}

fn build_system_prompt_sections_inner(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
    plan: Option<&PlanModeState>,
    trust_project: bool,
) -> SystemPrompt {
    let workspace_path = std::fs::canonicalize(workspace)
        .or_else(|_| std::path::absolute(workspace))
        .unwrap_or_else(|_| workspace.to_path_buf());

    let tool_lines = tools
        .iter()
        .map(|tool| format!("- {}: {}", tool.name, tool.description))
        .collect::<Vec<_>>()
        .join("\n");

    let mut prompt = SystemPrompt::new();
    prompt.push(PromptSection::new(
        "role",
        "Role",
        "You are loom, a coding agent working in the user's workspace.",
    ));
    prompt.push(PromptSection::new(
        "workspace",
        "Workspace",
        workspace_path.display().to_string(),
    ));
    if let Some(plan) = plan
        && let Some(section) = plan_section(plan)
    {
        prompt.push(section);
    }
    prompt.push(PromptSection::new("tools", "Tools", tool_lines));
    if let Some(skills) = resources.skills_metadata_body() {
        prompt.push(PromptSection::new("skills", "Skills", skills));
    }
    prompt.push(PromptSection::new(
        "guidelines",
        "Guidelines",
        GUIDELINES.join("\n"),
    ));
    crate::context_files::apply_context_sections_with_trust(
        &mut prompt.sections,
        workspace,
        &crate::session::config_dir(workspace),
        trust_project,
    );
    prompt
}

fn plan_section(plan: &PlanModeState) -> Option<PromptSection> {
    let contents = plan.plan_contents()?;
    Some(PromptSection::new(
        "plan",
        "Plan",
        format!(
            "Current plan ({}):\n{}",
            plan.plan_path().display(),
            contents
        ),
    ))
}

/// Refreshes the plan section before every model call: the plan file can be
/// written or changed by tools while the agent (and its static prompt) stays
/// the same, so the hook re-reads it and keeps the section right after the
/// context (or workspace) section.
pub struct PlanPromptHook {
    plan: PlanModeState,
}

impl PlanPromptHook {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

#[async_trait::async_trait]
impl Hook for PlanPromptHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        sections.retain(|section| section.id != "plan");
        if let Some(section) = plan_section(&self.plan) {
            let index = sections
                .iter()
                .position(|section| section.id == "context")
                .or_else(|| {
                    sections
                        .iter()
                        .position(|section| section.id == "workspace")
                })
                .map(|position| position + 1)
                .unwrap_or(0);
            sections.insert(index, section);
        }
        Ok(())
    }
}

/// Rendered system prompt text for backward-compatible callers and snapshots.
pub fn build_system_prompt(
    workspace: &Path,
    tools: &[ToolDefinition],
    resources: &ResourceSet,
) -> String {
    build_system_prompt_sections(workspace, tools, resources).render()
}

pub(crate) fn system_prompt_for(
    workspace: &Path,
    definitions: &[ToolDefinition],
    resources: &ResourceSet,
    plan: &PlanModeState,
) -> SystemPrompt {
    let trust_project = crate::context_files::workspace_is_trusted(workspace);
    build_system_prompt_sections_inner(workspace, definitions, resources, Some(plan), trust_project)
}

pub(crate) fn system_prompt_for_with_trust(
    workspace: &Path,
    definitions: &[ToolDefinition],
    resources: &ResourceSet,
    plan: &PlanModeState,
    trust_project: bool,
) -> SystemPrompt {
    build_system_prompt_sections_inner(workspace, definitions, resources, Some(plan), trust_project)
}
