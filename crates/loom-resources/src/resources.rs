use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::frontmatter::parse_markdown;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceSource {
    User,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub source: ResourceSource,
    pub path: PathBuf,
}

pub(crate) const SKILL_PATH_GUIDANCE: &str = "Resolve relative paths in a skill against that skill's directory (the parent of SKILL.md); use absolute paths in tool calls.";

impl Skill {
    /// Directory containing the skill's `SKILL.md`, used to resolve relative
    /// paths referenced by the skill instructions.
    pub fn directory(&self) -> &Path {
        self.path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(&self.path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTemplate {
    pub name: String,
    pub description: Option<String>,
    pub body: String,
    pub source: ResourceSource,
    pub path: PathBuf,
}

impl PromptTemplate {
    /// Replace `{{key}}` occurrences using `values`; placeholders without a
    /// matching key are left untouched so callers can layer rendering.
    pub fn render(&self, values: &BTreeMap<String, String>) -> String {
        let mut out = String::with_capacity(self.body.len());
        let mut rest = self.body.as_str();
        while let Some(start) = rest.find("{{") {
            out.push_str(&rest[..start]);
            let after_open = &rest[start + 2..];
            if let Some(end) = after_open.find("}}") {
                let key = &after_open[..end];
                match values.get(key) {
                    Some(value) => out.push_str(value),
                    None => out.push_str(&rest[start..start + 2 + end + 2]),
                }
                rest = &after_open[end + 2..];
            } else {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
        out.push_str(rest);
        out
    }

    /// Replace positional placeholders from a whitespace-separated argument
    /// string: `$1`..`$9` and `${N}` for any positive `N` expand to the
    /// positional (empty when missing) and `${N:-default}` falls back to
    /// `default` when the position is absent or empty. A bare placeholder is a
    /// single digit, so `$10` expands `$1` followed by the literal `0`. Other
    /// `$` text is left untouched.
    pub fn render_args(&self, args: &str) -> String {
        let positionals: Vec<&str> = args.split_whitespace().collect();
        let mut out = String::with_capacity(self.body.len());
        let mut rest = self.body.as_str();
        while let Some(dollar) = rest.find('$') {
            out.push_str(&rest[..dollar]);
            let after = &rest[dollar + 1..];
            if let Some(braced) = after.strip_prefix('{') {
                if let Some(close) = braced.find('}') {
                    let inner = &braced[..close];
                    if let Some(value) = braced_arg(inner, &positionals) {
                        out.push_str(&value);
                        rest = &braced[close + 1..];
                        continue;
                    }
                }
                out.push('$');
                rest = after;
                continue;
            }
            match after.as_bytes().first().copied() {
                Some(byte @ b'1'..=b'9') => {
                    let index = usize::from(byte - b'0');
                    if let Some(arg) = positionals.get(index - 1) {
                        out.push_str(arg);
                    }
                    rest = &after[1..];
                }
                _ => {
                    out.push('$');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }
}

fn braced_arg(inner: &str, positionals: &[&str]) -> Option<String> {
    let (index_part, default) = match inner.split_once(":-") {
        Some((index_part, default)) => (index_part, Some(default)),
        None => (inner, None),
    };
    if index_part.is_empty() || !index_part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // `usize` parsing bounds the accepted digit length; zero is not a valid
    // positional and stays literal.
    let index: usize = index_part.parse().ok()?;
    if index == 0 {
        return None;
    }
    let value = positionals.get(index - 1).copied().unwrap_or("");
    if value.is_empty() {
        Some(default.unwrap_or("").to_string())
    } else {
        Some(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceError {
    pub path: PathBuf,
    pub message: String,
}

impl ResourceError {
    pub fn new(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for ResourceError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceSet {
    pub skills: Vec<Skill>,
    pub templates: Vec<PromptTemplate>,
    pub errors: Vec<ResourceError>,
}

impl ResourceSet {
    pub fn skill(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }

    pub fn template(&self, name: &str) -> Option<&PromptTemplate> {
        self.templates.iter().find(|template| template.name == name)
    }

    /// Deterministic skill metadata lines for prompt injection, including each
    /// skill directory and guidance for resolving relative paths.
    pub fn skills_metadata_body(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let entries = self
            .skills
            .iter()
            .map(|skill| {
                format!(
                    "- {}: {} (directory: {})",
                    skill.name,
                    skill.description,
                    skill.directory().display()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Some(format!("{SKILL_PATH_GUIDANCE}\n\n{entries}"))
    }

    /// True when no skills or templates loaded; discovery errors do not count
    /// as resources.
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty() && self.templates.is_empty()
    }
}

/// Discover user resources from `config_dir` and, when trusted, project
/// resources from `workspace/.loom`. User resources load first, then project
/// resources overwrite same-named entries; both lists are emitted sorted by
/// name so callers see deterministic output regardless of load order.
pub fn load_resources(workspace: &Path, config_dir: &Path, project_trusted: bool) -> ResourceSet {
    let mut skills = BTreeMap::new();
    let mut templates = BTreeMap::new();
    let mut errors = Vec::new();

    load_skills(
        &config_dir.join("skills"),
        ResourceSource::User,
        &mut skills,
        &mut errors,
    );
    load_templates(
        &config_dir.join("prompts"),
        ResourceSource::User,
        &mut templates,
        &mut errors,
    );
    if project_trusted {
        load_skills(
            &workspace.join(".loom").join("skills"),
            ResourceSource::Project,
            &mut skills,
            &mut errors,
        );
        load_templates(
            &workspace.join(".loom").join("prompts"),
            ResourceSource::Project,
            &mut templates,
            &mut errors,
        );
    }

    ResourceSet {
        skills: skills.into_values().collect(),
        templates: templates.into_values().collect(),
        errors,
    }
}

fn sorted_entries(
    dir: &Path,
    errors: &mut Vec<ResourceError>,
) -> Vec<(std::ffi::OsString, PathBuf)> {
    // Check the directory itself before `read_dir` follows it: a symlinked
    // `skills`/`prompts` root would otherwise let outside files load.
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            errors.push(ResourceError::new(
                dir,
                "symbolic links are not allowed in resource directories",
            ));
            return Vec::new();
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            errors.push(ResourceError::new(
                dir,
                format!("failed to read metadata: {err}"),
            ));
            return Vec::new();
        }
    }
    let read_dir = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            errors.push(ResourceError::new(
                dir,
                format!("failed to read directory: {err}"),
            ));
            return Vec::new();
        }
    };
    let mut entries = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(entry) => entries.push((entry.file_name(), entry.path())),
            Err(err) => errors.push(ResourceError::new(
                dir,
                format!("failed to read directory entry: {err}"),
            )),
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn load_skills(
    dir: &Path,
    source: ResourceSource,
    skills: &mut BTreeMap<String, Skill>,
    errors: &mut Vec<ResourceError>,
) {
    for (_, entry_path) in sorted_entries(dir, errors) {
        let metadata = match fs::symlink_metadata(&entry_path) {
            Ok(metadata) => metadata,
            Err(err) => {
                errors.push(ResourceError::new(
                    &entry_path,
                    format!("failed to read metadata: {err}"),
                ));
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            errors.push(ResourceError::new(
                &entry_path,
                "symbolic links are not allowed in resource directories",
            ));
            continue;
        }
        if !metadata.is_dir() {
            continue;
        }
        let path = entry_path.join("SKILL.md");
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                errors.push(ResourceError::new(&path, "missing SKILL.md"));
                continue;
            }
            Err(err) => {
                errors.push(ResourceError::new(
                    &path,
                    format!("failed to read metadata: {err}"),
                ));
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            errors.push(ResourceError::new(
                &path,
                "SKILL.md must not be a symbolic link",
            ));
            continue;
        }
        if !metadata.is_file() {
            errors.push(ResourceError::new(&path, "SKILL.md is not a regular file"));
            continue;
        }
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                errors.push(ResourceError::new(
                    &path,
                    format!("failed to read file: {err}"),
                ));
                continue;
            }
        };
        let parsed = match parse_markdown(&content) {
            Ok(parsed) => parsed,
            Err(message) => {
                errors.push(ResourceError::new(&path, message));
                continue;
            }
        };
        let Some(fields) = parsed.frontmatter else {
            errors.push(ResourceError::new(&path, "missing frontmatter"));
            continue;
        };
        let name = match required_field(&fields, "name") {
            Ok(value) => value,
            Err(message) => {
                errors.push(ResourceError::new(&path, message));
                continue;
            }
        };
        if let Err(message) = validate_skill_name(&name) {
            errors.push(ResourceError::new(&path, message));
            continue;
        }
        let description = match required_field(&fields, "description") {
            Ok(value) => value,
            Err(message) => {
                errors.push(ResourceError::new(&path, message));
                continue;
            }
        };
        skills.insert(
            name.clone(),
            Skill {
                name,
                description,
                body: parsed.body,
                source,
                path,
            },
        );
    }
}

pub(crate) fn required_field(
    fields: &BTreeMap<String, String>,
    key: &str,
) -> Result<String, String> {
    match fields.get(key) {
        Some(value) if !value.trim().is_empty() => Ok(value.clone()),
        Some(_) => Err(format!("frontmatter field `{key}` must not be empty")),
        None => Err(format!("missing required frontmatter field `{key}`")),
    }
}

pub(crate) fn validate_skill_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("skill name must not be empty".to_string());
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c == '/' || c == '\\')
    {
        return Err(format!(
            "invalid skill name `{name}`: must be a single token without whitespace, `/`, or `\\`"
        ));
    }
    Ok(())
}

fn load_templates(
    dir: &Path,
    source: ResourceSource,
    templates: &mut BTreeMap<String, PromptTemplate>,
    errors: &mut Vec<ResourceError>,
) {
    for (_, path) in sorted_entries(dir, errors) {
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) => {
                errors.push(ResourceError::new(
                    &path,
                    format!("failed to read metadata: {err}"),
                ));
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            errors.push(ResourceError::new(
                &path,
                "symbolic links are not allowed in resource directories",
            ));
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let Some(name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
        else {
            errors.push(ResourceError::new(
                &path,
                "template file name is not valid UTF-8",
            ));
            continue;
        };
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                errors.push(ResourceError::new(
                    &path,
                    format!("failed to read file: {err}"),
                ));
                continue;
            }
        };
        let parsed = match parse_markdown(&content) {
            Ok(parsed) => parsed,
            Err(message) => {
                errors.push(ResourceError::new(&path, message));
                continue;
            }
        };
        let description = parsed
            .frontmatter
            .as_ref()
            .and_then(|fields| fields.get("description").cloned());
        templates.insert(
            name.clone(),
            PromptTemplate {
                name,
                description,
                body: parsed.body,
                source,
                path,
            },
        );
    }
}
