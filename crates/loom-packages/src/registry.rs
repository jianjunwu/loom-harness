//! Static registry index document, fetching, search, and resolution.
//!
//! The index is a JSON document:
//!
//! ```json
//! {
//!   "packages": [
//!     {
//!       "name": "example",
//!       "description": "Example extension",
//!       "versions": [
//!         { "version": "1.0.0", "source": "https://example.invalid/pkg.tar.gz", "sha256": "<64 hex>", "description": "..." }
//!       ]
//!     }
//!   ]
//! }
//! ```
//!
//! Http sources in the index must carry an archive `sha256`; other sources may
//! omit it. The index can be fetched over HTTP(S) or read from a local file for
//! offline use and tests.

use std::fs;
use std::path::PathBuf;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::{PackageResult, config_error, invalid_request, not_found, prefix_error};
use crate::http;

/// Locator for the registry index document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrySource {
    Url(String),
    Path(PathBuf),
}

impl RegistrySource {
    /// `http://`/`https://` locators are fetched; everything else is a local
    /// path (an optional `file://` or `local:` prefix is stripped).
    pub fn parse(locator: &str) -> PackageResult<Self> {
        let trimmed = locator.trim();
        if trimmed.is_empty() {
            return Err(config_error("registry locator must not be empty"));
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return Ok(Self::Url(trimmed.to_string()));
        }
        let path = trimmed
            .strip_prefix("file://")
            .or_else(|| trimmed.strip_prefix("local:"))
            .unwrap_or(trimmed);
        if path.is_empty() {
            return Err(config_error("registry locator path must not be empty"));
        }
        Ok(Self::Path(PathBuf::from(path)))
    }
}

/// The parsed registry document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryIndex {
    pub packages: Vec<RegistryPackage>,
}

/// One package entry in the registry index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryPackage {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub versions: Vec<RegistryVersion>,
}

/// One published version of a registry package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryVersion {
    pub version: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl RegistryIndex {
    /// Parses an index document. Malformed JSON is a structured error.
    pub fn parse(text: &str) -> PackageResult<Self> {
        serde_json::from_str(text)
            .map_err(|error| invalid_request(format!("invalid package registry index: {error}")))
    }

    /// Loads an index from a URL or local path.
    pub async fn load(source: &RegistrySource) -> PackageResult<Self> {
        match source {
            RegistrySource::Url(url) => {
                let bytes = http::get_bytes(url).await?;
                let text = String::from_utf8(bytes).map_err(|error| {
                    invalid_request(format!(
                        "package registry index from `{url}` is not valid UTF-8: {error}"
                    ))
                })?;
                Self::parse(&text)
                    .map_err(|error| prefix_error(error, &format!("registry index `{url}`")))
            }
            RegistrySource::Path(path) => {
                let text = match fs::read_to_string(path) {
                    Ok(text) => text,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Err(not_found(format!(
                            "package registry index `{}` not found",
                            path.display()
                        )));
                    }
                    Err(error) => {
                        return Err(config_error(format!(
                            "failed to read package registry index `{}`: {error}",
                            path.display()
                        )));
                    }
                };
                Self::parse(&text).map_err(|error| {
                    prefix_error(error, &format!("registry index `{}`", path.display()))
                })
            }
        }
    }

    /// Case-insensitive substring match over package names, package
    /// descriptions, and version descriptions. Results are sorted by name.
    pub fn search(&self, query: &str) -> Vec<RegistryPackage> {
        let needle = query.to_lowercase();
        let mut matches: Vec<RegistryPackage> = self
            .packages
            .iter()
            .filter(|package| package_matches(package, &needle))
            .cloned()
            .collect();
        matches.sort_by(|left, right| left.name.cmp(&right.name));
        matches
    }

    /// Resolves a package to a version entry: an exact version when given,
    /// otherwise the highest semver version.
    pub fn resolve(&self, name: &str, version: Option<&str>) -> PackageResult<RegistryVersion> {
        let package = self
            .packages
            .iter()
            .find(|package| package.name == name)
            .ok_or_else(|| not_found(format!("package `{name}` not found in registry")))?;
        if let Some(version) = version {
            return package
                .versions
                .iter()
                .find(|candidate| candidate.version == version)
                .cloned()
                .ok_or_else(|| {
                    not_found(format!(
                        "package `{name}` has no version `{version}` in registry"
                    ))
                });
        }
        let mut best: Option<(Version, &RegistryVersion)> = None;
        for candidate in &package.versions {
            // A malformed entry must not block selecting among the valid ones.
            let Ok(parsed) = Version::parse(&candidate.version) else {
                continue;
            };
            if best
                .as_ref()
                .is_none_or(|(best_version, _)| parsed > *best_version)
            {
                best = Some((parsed, candidate));
            }
        }
        if let Some((_, version)) = best {
            return Ok(version.clone());
        }
        if package.versions.is_empty() {
            Err(not_found(format!(
                "package `{name}` has no versions in registry"
            )))
        } else {
            Err(invalid_request(format!(
                "package `{name}` has no valid semver versions in registry"
            )))
        }
    }
}

fn package_matches(package: &RegistryPackage, needle: &str) -> bool {
    if package.name.to_lowercase().contains(needle) {
        return true;
    }
    if package
        .description
        .as_deref()
        .is_some_and(|description| description.to_lowercase().contains(needle))
    {
        return true;
    }
    package.versions.iter().any(|version| {
        version
            .description
            .as_deref()
            .is_some_and(|description| description.to_lowercase().contains(needle))
    })
}
