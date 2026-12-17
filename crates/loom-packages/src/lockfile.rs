//! Per-scope package lockfile.
//!
//! Format: pretty-printed JSON with a fixed schema version, packages sorted by
//! name, and capability lists sorted so the file is deterministic regardless
//! of install order. Writes go through a sibling temp file plus rename so a
//! failed write never corrupts an existing lockfile.

use std::fs;
use std::path::{Path, PathBuf};

use loom_ext::validate_capability_token;
use serde::{Deserialize, Serialize};

use crate::error::{PackageResult, config_error, io_error, prefix_error};
use crate::fsutil::write_atomic;
use crate::source::ResolvedSource;

/// Schema version written by this crate.
pub const LOCKFILE_VERSION: u32 = 1;

/// One installed package recorded in a lockfile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    /// Canonical source spec used to resolve/update the package.
    pub source: String,
    /// Git commit and/or verified archive digest resolved at install time.
    #[serde(default)]
    pub resolved: ResolvedSource,
    /// Capability tokens granted to the package (sorted).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Install path relative to the scope root (`<name>/<version>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_path: Option<String>,
}

impl LockedPackage {
    /// Relative install directory inside the scope root.
    pub fn relative_install_path(&self) -> String {
        format!("{}/{}", self.name, self.version)
    }

    /// Absolute install directory under `scope_root`.
    pub fn installed_dir(&self, scope_root: &Path) -> PathBuf {
        scope_root.join(&self.name).join(&self.version)
    }
}

/// Lockfile document for one scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lockfile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub packages: Vec<LockedPackage>,
}

fn default_version() -> u32 {
    LOCKFILE_VERSION
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            version: LOCKFILE_VERSION,
            packages: Vec::new(),
        }
    }
}

impl Lockfile {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads a lockfile. A missing file yields an empty lockfile; malformed
    /// JSON, unsupported versions, and unsafe entries are structured errors.
    pub fn load(path: &Path) -> PackageResult<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(io_error("read package lockfile", path, error)),
        };
        Self::parse(&text)
            .map_err(|error| prefix_error(error, &format!("package lockfile `{}`", path.display())))
    }

    /// Parses and validates lockfile JSON text, returning canonical sorted
    /// order.
    pub fn parse(text: &str) -> PackageResult<Self> {
        let mut lockfile: Self = serde_json::from_str(text)
            .map_err(|error| config_error(format!("invalid package lockfile: {error}")))?;
        if lockfile.version != LOCKFILE_VERSION {
            return Err(config_error(format!(
                "unsupported package lockfile version {}; expected {LOCKFILE_VERSION}",
                lockfile.version
            )));
        }
        lockfile.sort();
        lockfile.validate()?;
        Ok(lockfile)
    }

    /// Deterministic JSON representation (trailing newline included).
    pub fn to_json_string(&self) -> PackageResult<String> {
        let mut canonical = self.clone();
        canonical.version = LOCKFILE_VERSION;
        canonical.sort();
        canonical.validate()?;
        let mut text = serde_json::to_string_pretty(&canonical).map_err(|error| {
            config_error(format!("failed to serialize package lockfile: {error}"))
        })?;
        text.push('\n');
        Ok(text)
    }

    /// Writes the lockfile atomically (sibling temp file plus rename).
    pub fn save(&self, path: &Path) -> PackageResult<()> {
        let text = self.to_json_string()?;
        write_atomic(path, text.as_bytes())
    }

    pub fn packages(&self) -> &[LockedPackage] {
        &self.packages
    }

    pub fn get(&self, name: &str) -> Option<&LockedPackage> {
        self.packages.iter().find(|package| package.name == name)
    }

    /// Inserts or replaces the entry for `package.name`, keeping sorted order.
    pub fn upsert(&mut self, package: LockedPackage) {
        self.packages
            .retain(|existing| existing.name != package.name);
        self.packages.push(package);
        self.sort();
    }

    /// Removes the entry for `name`, returning it when present.
    pub fn remove(&mut self, name: &str) -> Option<LockedPackage> {
        let index = self
            .packages
            .iter()
            .position(|package| package.name == name)?;
        Some(self.packages.remove(index))
    }

    /// Stable ordering: packages by name, capabilities sorted and deduped.
    pub fn sort(&mut self) {
        self.packages.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.version.cmp(&right.version))
        });
        for package in &mut self.packages {
            package.capabilities.sort();
            package.capabilities.dedup();
        }
    }

    fn validate(&self) -> PackageResult<()> {
        let mut seen = std::collections::BTreeSet::new();
        for package in &self.packages {
            if !valid_package_name(&package.name) {
                return Err(config_error(format!(
                    "invalid package name `{}` in lockfile",
                    package.name
                )));
            }
            if !seen.insert(package.name.as_str()) {
                return Err(config_error(format!(
                    "duplicate package `{}` in lockfile",
                    package.name
                )));
            }
            if !valid_version_segment(&package.version) {
                return Err(config_error(format!(
                    "invalid package version `{}` for `{}` in lockfile",
                    package.version, package.name
                )));
            }
            if package.source.trim().is_empty() {
                return Err(config_error(format!(
                    "empty source for package `{}` in lockfile",
                    package.name
                )));
            }
            for capability in &package.capabilities {
                validate_capability_token(capability).map_err(|error| {
                    config_error(format!(
                        "invalid capability for package `{}` in lockfile: {}",
                        package.name, error.message
                    ))
                })?;
            }
            if let Some(installed_path) = &package.installed_path {
                validate_installed_path(installed_path, &package.name, &package.version)?;
            }
        }
        Ok(())
    }
}

fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_version_segment(version: &str) -> bool {
    !version.is_empty() && version != "." && version != ".." && !version.contains(['/', '\\', '\0'])
}

fn validate_installed_path(path: &str, name: &str, version: &str) -> PackageResult<()> {
    // The install layout is fixed at `<name>/<version>`; a lockfile entry
    // naming another path would silently disagree with `installed_dir`.
    let expected = format!("{name}/{version}");
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || path != expected
    {
        return Err(config_error(format!(
            "invalid installed_path `{path}` for package `{name}` in lockfile"
        )));
    }
    Ok(())
}
