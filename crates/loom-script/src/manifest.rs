//! Extension package discovery and manifest validation.
//!
//! Packages are immediate subdirectories of an extension directory containing a
//! `manifest.toml`. A package whose manifest is malformed, whose entry escapes
//! the package directory, or whose requirements are not satisfied is skipped
//! with a load error rather than failing the whole extension load.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::ExtensionError;
use crate::host::{ExtensionCapabilities, extension_dirs};

pub(crate) enum LoadPlanItem {
    Script(PathBuf),
    Error(ExtensionError),
}

#[derive(Debug, Deserialize)]
struct Manifest {
    #[allow(dead_code)]
    name: Option<String>,
    #[allow(dead_code)]
    version: Option<String>,
    entry: Option<String>,
    requires: Option<Vec<String>>,
}

fn manifest_error(source: &Path, message: impl Into<String>) -> ExtensionError {
    ExtensionError {
        source: source.to_string_lossy().into_owned(),
        message: message.into(),
    }
}

fn resolve_entry_path(package_dir: &Path, entry: &str) -> Result<PathBuf, String> {
    if entry.is_empty() {
        return Err("invalid entry path: entry must not be empty".to_string());
    }
    let path = Path::new(entry);
    if path.is_absolute() {
        return Err(format!("invalid entry path: `{entry}` must be relative"));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "invalid entry path: `{entry}` must not contain `..`"
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid entry path: `{entry}` must be relative"));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(format!(
            "invalid entry path: `{entry}` does not name a file"
        ));
    }
    let resolved = package_dir.join(&relative);
    if !resolved.starts_with(package_dir) {
        return Err(format!(
            "invalid entry path: `{entry}` escapes the package directory"
        ));
    }
    Ok(resolved)
}

fn load_package(
    package_dir: &Path,
    capabilities: &ExtensionCapabilities,
) -> Result<PathBuf, ExtensionError> {
    let manifest_path = package_dir.join("manifest.toml");
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| manifest_error(&manifest_path, format!("failed to read manifest: {e}")))?;
    let manifest: Manifest = toml::from_str(&text)
        .map_err(|e| manifest_error(&manifest_path, format!("invalid manifest: {e}")))?;

    if let Some(requires) = manifest.requires {
        for requirement in requires {
            if !capabilities.supports(&requirement) {
                return Err(manifest_error(
                    &manifest_path,
                    format!("missing requirement: {requirement}"),
                ));
            }
        }
    }

    let entry = manifest.entry.unwrap_or_else(|| "main.lua".to_string());
    let entry_path = resolve_entry_path(package_dir, &entry)
        .map_err(|message| manifest_error(&manifest_path, message))?;
    let meta = std::fs::symlink_metadata(&entry_path).map_err(|_| {
        manifest_error(
            &entry_path,
            format!("missing entry script: {}", entry_path.display()),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(manifest_error(
            &manifest_path,
            format!("invalid entry path: `{entry}` must not be a symbolic link"),
        ));
    }
    if !meta.is_file() {
        return Err(manifest_error(
            &entry_path,
            format!("missing entry script: {}", entry_path.display()),
        ));
    }
    let canonical_package = std::fs::canonicalize(package_dir)
        .map_err(|e| manifest_error(&manifest_path, format!("invalid package dir: {e}")))?;
    let canonical_entry = std::fs::canonicalize(&entry_path)
        .map_err(|e| manifest_error(&entry_path, format!("failed to resolve entry path: {e}")))?;
    if !canonical_entry.starts_with(&canonical_package) {
        return Err(manifest_error(
            &manifest_path,
            format!("invalid entry path: `{entry}` escapes the package directory"),
        ));
    }
    Ok(entry_path)
}

/// Builds the ordered load plan: per extension directory, top-level `*.lua`
/// files first (sorted by file name), then packages (sorted by directory name).
pub(crate) fn discover(
    workspace: &Path,
    config_dir: Option<&Path>,
    capabilities: &ExtensionCapabilities,
) -> Vec<LoadPlanItem> {
    let mut plan = Vec::new();
    for dir in extension_dirs(workspace, config_dir) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut scripts = Vec::new();
        let mut packages = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = path.file_name().and_then(|name| name.to_str());
            if meta.is_file() && name.is_some_and(|name| name.ends_with(".lua")) {
                scripts.push(path);
            } else if meta.is_dir() && path.join("manifest.toml").is_file() {
                packages.push(path);
            }
        }
        scripts.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for path in scripts {
            plan.push(LoadPlanItem::Script(path));
        }
        packages.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for package_dir in packages {
            match load_package(&package_dir, capabilities) {
                Ok(entry) => plan.push(LoadPlanItem::Script(entry)),
                Err(error) => plan.push(LoadPlanItem::Error(error)),
            }
        }
    }
    plan
}

fn collect_fingerprint_files(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    visited: &mut std::collections::HashSet<PathBuf>,
) {
    let Ok(canonical) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            // Never follow links while walking; a directory link could escape
            // the extension root or form a cycle.
            continue;
        }
        if meta.is_dir() {
            collect_fingerprint_files(&path, out, visited);
        } else if meta.is_file() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if name.ends_with(".lua") || name == "manifest.toml" {
                out.push(path);
            }
        }
    }
}

/// Every `*.lua` file and `manifest.toml` under the extension directories,
/// sorted by path, so package additions and manifest edits trigger reloads.
pub(crate) fn fingerprint_files(workspace: &Path, config_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in extension_dirs(workspace, config_dir) {
        let mut in_dir = Vec::new();
        let mut visited = std::collections::HashSet::new();
        collect_fingerprint_files(&dir, &mut in_dir, &mut visited);
        in_dir.sort();
        files.extend(in_dir);
    }
    files
}
