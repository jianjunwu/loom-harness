//! Installed package discovery, bundled manifest resources, and package
//! manager configuration for the coding agent.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loom_core::{LoomError, PermissionMode};
use loom_ext::{ExtensionManifest, HostCapabilities, parse_manifest_toml};
use loom_packages::{PackageConfig, PackageManager, RegistrySource};
use loom_resources::{
    PromptTemplate, ResourceSet, ResourceSource, Skill, load_package_resources, load_resources,
};

use crate::config::Config;
use crate::session::config_dir;

/// One installed package version directory discovered under a scope root.
#[derive(Debug, Clone)]
pub(crate) struct InstalledPackage {
    pub(crate) dir: PathBuf,
    pub(crate) manifest: ExtensionManifest,
    pub(crate) source: ResourceSource,
}

/// Installed package directories and the bundled resources they contribute.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackageLayer {
    pub(crate) dirs: Vec<PathBuf>,
    pub(crate) resources: ResourceSet,
}

/// Host capabilities shared by package validation and extension loading.
pub(crate) fn host_capabilities(resources: &ResourceSet) -> HostCapabilities {
    let mut tools = vec![
        "read".to_string(),
        "write".to_string(),
        "edit".to_string(),
        "bash".to_string(),
        "glob".to_string(),
        "grep".to_string(),
        "enter_plan_mode".to_string(),
        "exit_plan_mode".to_string(),
        "ask_user".to_string(),
        "delegate".to_string(),
        "tool_search".to_string(),
    ];
    if !resources.skills.is_empty() {
        tools.push("skill".to_string());
    }
    let modes = PermissionMode::BUILTIN_MODES
        .iter()
        .map(|mode| mode.to_string())
        .chain(std::iter::once("plan".to_string()));
    HostCapabilities::standard()
        .with_modes(modes)
        .with_skills(resources.skills.iter().map(|skill| skill.name.clone()))
        .with_features(["scripting"])
        .with_tools(tools)
}

fn sorted_dir_children(dir: &Path) -> Vec<PathBuf> {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            std::fs::symlink_metadata(path)
                .map(|meta| !meta.file_type().is_symlink() && meta.is_dir())
                .unwrap_or(false)
        })
        .collect();
    dirs.sort();
    dirs
}

fn read_installed_manifest(dir: &Path) -> Option<ExtensionManifest> {
    let manifest_path = dir.join("manifest.toml");
    let meta = std::fs::symlink_metadata(&manifest_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&manifest_path).ok()?;
    parse_manifest_toml(&text).ok()
}

/// Scans `<config_dir>/packages` and, when trusted, `<workspace>/.loom/packages`
/// for `<name>/<version>/manifest.toml` layouts. Symlinks and invalid manifests
/// are skipped; order is scope, package, then version name.
pub(crate) fn discover_installed_packages(
    workspace: &Path,
    config_dir: &Path,
    project_trusted: bool,
) -> Vec<InstalledPackage> {
    let mut roots = vec![(config_dir.join("packages"), ResourceSource::User)];
    if project_trusted {
        roots.push((
            workspace.join(".loom").join("packages"),
            ResourceSource::Project,
        ));
    }
    let mut packages = Vec::new();
    for (root, source) in roots {
        for package_dir in sorted_dir_children(&root) {
            for version_dir in sorted_dir_children(&package_dir) {
                if let Some(manifest) = read_installed_manifest(&version_dir) {
                    packages.push(InstalledPackage {
                        dir: version_dir,
                        manifest,
                        source,
                    });
                }
            }
        }
    }
    packages
}

/// Loads bundled skills and prompt templates from all installed packages.
/// Later packages override same-named entries; errors accumulate.
fn bundled_resources(packages: &[InstalledPackage]) -> ResourceSet {
    let mut skills: BTreeMap<String, Skill> = BTreeMap::new();
    let mut templates: BTreeMap<String, PromptTemplate> = BTreeMap::new();
    let mut errors = Vec::new();
    for package in packages {
        let loaded = load_package_resources(
            &package.dir,
            &package.manifest.skills,
            &package.manifest.prompts,
            package.source,
        );
        for skill in loaded.skills {
            skills.insert(skill.name.clone(), skill);
        }
        for template in loaded.templates {
            templates.insert(template.name.clone(), template);
        }
        errors.extend(loaded.errors);
    }
    ResourceSet {
        skills: skills.into_values().collect(),
        templates: templates.into_values().collect(),
        errors,
    }
}

pub(crate) fn discover_package_layer(workspace: &Path, config: &Config) -> PackageLayer {
    let packages =
        discover_installed_packages(workspace, &config_dir(workspace), config.trust_project);
    let dirs = packages.iter().map(|package| package.dir.clone()).collect();
    let resources = bundled_resources(&packages);
    PackageLayer { dirs, resources }
}

/// Parses `[packages].registry`: HTTP(S) URLs are fetched; `file://`, `local:`,
/// and plain paths are local registry index files.
pub(crate) fn parse_registry_locator(locator: &str) -> Result<RegistrySource, LoomError> {
    let trimmed = locator.trim();
    if trimmed.is_empty() {
        return Err(LoomError::config(
            "package registry locator must not be empty",
        ));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(RegistrySource::Url(trimmed.to_string()));
    }
    let path = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("local:"))
        .unwrap_or(trimmed);
    if path.is_empty() {
        return Err(LoomError::config("package registry path must not be empty"));
    }
    Ok(RegistrySource::Path(PathBuf::from(path)))
}

/// Builds the package manager from the layered config and current resources.
pub(crate) fn build_package_manager(
    workspace: &Path,
    config: &Config,
    resources: &ResourceSet,
) -> Result<PackageManager, LoomError> {
    let mut package_config = PackageConfig::new(config_dir(workspace), workspace)
        .with_project_trusted(config.trust_project)
        .with_host_capabilities(host_capabilities(resources));
    if let Some(locator) = &config.packages.registry {
        package_config = package_config.with_registry(parse_registry_locator(locator)?);
    }
    Ok(PackageManager::new(package_config))
}

/// Host-capability resources matching extension loading: disk resources plus
/// bundled skills from installed packages.
fn capability_resources(workspace: &Path, config: &Config) -> ResourceSet {
    let mut resources = load_resources(workspace, &config_dir(workspace), config.trust_project);
    let layer = discover_package_layer(workspace, config);
    for skill in layer.resources.skills {
        if let Some(existing) = resources
            .skills
            .iter_mut()
            .find(|existing| existing.name == skill.name)
        {
            *existing = skill;
        } else {
            resources.skills.push(skill);
        }
    }
    resources.skills.sort_by(|a, b| a.name.cmp(&b.name));
    resources
}

/// Builds the package manager using the same host capabilities the extension
/// host receives.
pub(crate) fn build_package_manager_for_workspace(
    workspace: &Path,
    config: &Config,
) -> Result<PackageManager, LoomError> {
    let resources = capability_resources(workspace, config);
    build_package_manager(workspace, config, &resources)
}
