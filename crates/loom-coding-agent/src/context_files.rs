//! Instruction files loaded into the system prompt: `AGENTS.md` context
//! blocks, an optional `SYSTEM.md` override, and an optional
//! `APPEND_SYSTEM.md` suffix. Files are re-read per model call so edits apply
//! to a running session.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use loom_core::{Hook, LoomError, PromptSection};

/// Upper bound on the combined `AGENTS.md` context body, in bytes.
pub const CONTEXT_MAX_BYTES: usize = 32 * 1024;

const CONTEXT_TRUNCATED_MARKER: &str = "\n[context truncated]";

/// A readable regular file (symlinks are rejected so a repository cannot point
/// instruction files outside the workspace).
fn read_regular_file(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn dedupe_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_present_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => !metadata.file_type().is_symlink() && metadata.is_file(),
        Err(_) => false,
    }
}

fn canonical_workspace_key(workspace: &Path) -> PathBuf {
    fs::canonicalize(workspace)
        .or_else(|_| std::path::absolute(workspace))
        .unwrap_or_else(|_| workspace.to_path_buf())
}

fn workspace_trust_map() -> &'static RwLock<HashMap<PathBuf, bool>> {
    static TRUST: OnceLock<RwLock<HashMap<PathBuf, bool>>> = OnceLock::new();
    TRUST.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Records whether the project at `workspace` is user-trusted so prompt and
/// hook call sites that do not carry a `Config` can read the same policy.
pub(crate) fn record_workspace_trust(workspace: &Path, trusted: bool) {
    let key = canonical_workspace_key(workspace);
    workspace_trust_map()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, trusted);
}

/// Fails closed (`false`) when no trust decision was recorded for the
/// workspace or one of its ancestors.
pub(crate) fn workspace_is_trusted(workspace: &Path) -> bool {
    let key = canonical_workspace_key(workspace);
    let map = workspace_trust_map()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    for ancestor in key.ancestors() {
        if let Some(trusted) = map.get(ancestor) {
            return *trusted;
        }
    }
    false
}

/// Walk from `workspace` up to the filesystem root and return the nearest
/// regular, non-symlink `file_name`; otherwise fall back to the user config
/// directory. Workspace and ancestor files are project resources and only
/// count when the project is trusted; untrusted projects only consult the
/// user config directory.
fn nearest_file(
    workspace: &Path,
    user_config_dir: &Path,
    file_name: &str,
    trust_project: bool,
) -> Option<PathBuf> {
    if trust_project {
        for dir in workspace.ancestors() {
            let candidate = dir.join(file_name);
            if is_present_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    let fallback = user_config_dir.join(file_name);
    is_present_file(&fallback).then_some(fallback)
}

fn agent_file_paths(workspace: &Path, user_config_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = Vec::new();

    let user_path = user_config_dir.join("AGENTS.md");
    if is_present_file(&user_path) {
        seen.push(dedupe_key(&user_path));
        paths.push(user_path);
    }

    // Outermost ancestor first so closer, more specific files read last.
    let ancestors: Vec<&Path> = workspace.ancestors().collect();
    for dir in ancestors.into_iter().rev() {
        let candidate = dir.join("AGENTS.md");
        if !is_present_file(&candidate) {
            continue;
        }
        let key = dedupe_key(&candidate);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        paths.push(candidate);
    }
    paths
}

fn render_context_body(entries: &[(PathBuf, String)]) -> String {
    let full = entries
        .iter()
        .map(|(path, contents)| format!("# {}\n{}", path.display(), contents))
        .collect::<Vec<_>>()
        .join("\n\n");
    if full.len() <= CONTEXT_MAX_BYTES {
        return full;
    }
    let mut end = CONTEXT_MAX_BYTES;
    while end > 0 && !full.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = full[..end].to_string();
    truncated.push_str(CONTEXT_TRUNCATED_MARKER);
    truncated
}

/// Load the context, system override, and appended system sections for
/// `workspace`, failing closed on project instructions. Missing files yield no
/// sections.
pub fn load_context_sections(workspace: &Path, user_config_dir: &Path) -> Vec<PromptSection> {
    load_context_sections_with_trust(workspace, user_config_dir, false)
}

/// Loads instruction sections with explicit project trust: workspace and
/// ancestor `SYSTEM.md`/`APPEND_SYSTEM.md` require trust, while `AGENTS.md`
/// continues to follow the documented ancestry hierarchy.
pub fn load_context_sections_with_trust(
    workspace: &Path,
    user_config_dir: &Path,
    trust_project: bool,
) -> Vec<PromptSection> {
    let mut sections = Vec::new();

    if let Some(path) = nearest_file(workspace, user_config_dir, "SYSTEM.md", trust_project)
        && let Some(contents) = read_regular_file(&path)
    {
        sections.push(PromptSection::new("system", "System", contents));
    }

    let mut entries = Vec::new();
    for path in agent_file_paths(workspace, user_config_dir) {
        if let Some(contents) = read_regular_file(&path) {
            entries.push((path, contents));
        }
    }
    if !entries.is_empty() {
        sections.push(PromptSection::new(
            "context",
            "Context",
            render_context_body(&entries),
        ));
    }

    if let Some(path) = nearest_file(
        workspace,
        user_config_dir,
        "APPEND_SYSTEM.md",
        trust_project,
    ) && let Some(contents) = read_regular_file(&path)
    {
        sections.push(PromptSection::new(
            "system_append",
            "System Append",
            contents,
        ));
    }

    sections
}

/// Re-apply context instructions to an existing section list. Existing
/// `context`, `system`, and `system_append` sections are replaced; a
/// `SYSTEM.md` override removes the default `role` and `guidelines` sections.
pub fn apply_context_sections(
    sections: &mut Vec<PromptSection>,
    workspace: &Path,
    user_config_dir: &Path,
) {
    apply_context_sections_with_trust(sections, workspace, user_config_dir, false);
}

/// Re-applies instruction sections with explicit project trust.
pub fn apply_context_sections_with_trust(
    sections: &mut Vec<PromptSection>,
    workspace: &Path,
    user_config_dir: &Path,
    trust_project: bool,
) {
    let loaded = load_context_sections_with_trust(workspace, user_config_dir, trust_project);
    let system = loaded
        .iter()
        .find(|section| section.id == "system")
        .cloned();
    let context = loaded
        .iter()
        .find(|section| section.id == "context")
        .cloned();
    let system_append = loaded
        .iter()
        .find(|section| section.id == "system_append")
        .cloned();

    sections
        .retain(|section| !matches!(section.id.as_str(), "context" | "system" | "system_append"));
    let role_position = sections.iter().position(|section| section.id == "role");
    if system.is_some() {
        sections.retain(|section| section.id != "role" && section.id != "guidelines");
    }
    if let Some(section) = system {
        let index = role_position.unwrap_or(0).min(sections.len());
        sections.insert(index, section);
    } else {
        // Removing a previously loaded SYSTEM.md restores the canonical
        // default sections instead of leaving the prompt mutated forever.
        if !sections.iter().any(|section| section.id == "role") {
            sections.insert(0, crate::prompt::default_role_section());
        }
        if !sections.iter().any(|section| section.id == "guidelines") {
            let index = sections
                .iter()
                .position(|section| section.id == "system_append")
                .unwrap_or(sections.len());
            sections.insert(index, crate::prompt::default_guidelines_section());
        }
    }
    if let Some(section) = context {
        let index = sections
            .iter()
            .position(|section| section.id == "workspace")
            .map(|position| position + 1)
            .or_else(|| {
                sections
                    .iter()
                    .position(|section| section.id == "system")
                    .map(|position| position + 1)
            })
            .or_else(|| {
                sections
                    .iter()
                    .position(|section| section.id == "role")
                    .map(|position| position + 1)
            })
            .unwrap_or(0);
        sections.insert(index, section);
    }
    if let Some(section) = system_append {
        sections.push(section);
    }
}

/// Hook that re-reads instruction files before every model call so edits to
/// `AGENTS.md`, `SYSTEM.md`, or `APPEND_SYSTEM.md` apply within a live
/// session.
#[derive(Debug, Clone)]
pub struct ContextPromptHook {
    pub workspace: PathBuf,
    pub user_config_dir: PathBuf,
    trust_project: Option<bool>,
}

impl ContextPromptHook {
    pub fn new(workspace: impl Into<PathBuf>, user_config_dir: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            user_config_dir: user_config_dir.into(),
            trust_project: None,
        }
    }

    pub fn with_trust_project(mut self, trust_project: bool) -> Self {
        self.trust_project = Some(trust_project);
        self
    }

    /// Rebind the hook to another workspace while keeping the user config
    /// directory and project trust policy.
    pub fn for_workspace(&self, workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            user_config_dir: self.user_config_dir.clone(),
            trust_project: self.trust_project,
        }
    }
}

#[async_trait::async_trait]
impl Hook for ContextPromptHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        let trusted = self
            .trust_project
            .unwrap_or_else(|| workspace_is_trusted(&self.workspace));
        apply_context_sections_with_trust(
            sections,
            &self.workspace,
            &self.user_config_dir,
            trusted,
        );
        Ok(())
    }
}
