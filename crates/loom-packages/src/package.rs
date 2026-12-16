//! Manifest validation for materialized package trees.
//!
//! Validates `manifest.toml`, the API version range, the entry file path and
//! checksum, absence of symlinks in the package tree, and host capability
//! support. All checks fail closed.

use std::fs;
use std::path::Path;

use loom_ext::{
    CapabilityGrant, EXTENSION_API_VERSION, ExtensionManifest, HostCapabilities,
    parse_manifest_toml,
};

use crate::error::{PackageResult, config_error, invalid_request, io_error, not_found};
use crate::fsutil::sha256_file_hex;

/// A package tree that passed manifest, entry, and capability validation.
#[derive(Debug, Clone)]
pub struct ValidatedPackage {
    pub manifest: ExtensionManifest,
    pub grant: CapabilityGrant,
}

pub(crate) fn validate_package(
    root: &Path,
    host: &HostCapabilities,
) -> PackageResult<ValidatedPackage> {
    let root_meta = fs::symlink_metadata(root)
        .map_err(|error| io_error("inspect package root", root, error))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(invalid_request(format!(
            "package root `{}` must be a plain directory",
            root.display()
        )));
    }
    let manifest_path = root.join("manifest.toml");
    let manifest_meta = match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_found(format!(
                "package at `{}` is missing manifest.toml at its root",
                root.display()
            )));
        }
        Err(error) => return Err(io_error("inspect manifest.toml", &manifest_path, error)),
    };
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() {
        return Err(invalid_request(format!(
            "package manifest `{}` must be a regular file",
            manifest_path.display()
        )));
    }
    walk_package(root, root)?;
    let source = fs::read_to_string(&manifest_path)
        .map_err(|error| io_error("read manifest.toml", &manifest_path, error))?;
    let manifest = parse_manifest_toml(&source)?;
    manifest.check_api_version(EXTENSION_API_VERSION)?;
    let entry_path = root.join(&manifest.entry);
    let entry_meta = match fs::symlink_metadata(&entry_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_found(format!(
                "package `{}` entry file `{}` not found",
                manifest.name, manifest.entry
            )));
        }
        Err(error) => return Err(io_error("inspect entry file", &entry_path, error)),
    };
    if entry_meta.file_type().is_symlink() || !entry_meta.is_file() {
        return Err(invalid_request(format!(
            "package `{}` entry `{}` must be a regular file",
            manifest.name, manifest.entry
        )));
    }
    if let Some(expected) = &manifest.sha256 {
        let expected = expected.to_ascii_lowercase();
        let actual = sha256_file_hex(&entry_path)?;
        if actual != expected {
            return Err(config_error(format!(
                "package `{}` entry `{}` sha256 mismatch: manifest declares {expected}, computed {actual}",
                manifest.name, manifest.entry
            )));
        }
    }
    let grant = CapabilityGrant::from_manifest(&manifest, host)?;
    Ok(ValidatedPackage { manifest, grant })
}

fn walk_package(root: &Path, directory: &Path) -> PackageResult<()> {
    let entries = fs::read_dir(directory)
        .map_err(|error| io_error("read package directory", directory, error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| io_error("read package directory entry", directory, error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| io_error("inspect package entry", &path, error))?;
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if meta.file_type().is_symlink() {
            return Err(invalid_request(format!(
                "package contains a symlink at `{}`",
                relative.display()
            )));
        }
        if meta.is_dir() {
            walk_package(root, &path)?;
        } else if !meta.is_file() {
            return Err(invalid_request(format!(
                "package contains an unsupported file type at `{}`",
                relative.display()
            )));
        }
    }
    Ok(())
}
