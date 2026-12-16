//! Extension package installation, updating, locking, and registry discovery.
//!
//! Packages are materialized from local directories, git repositories, or
//! SHA-256-verified `.tar.gz` archives (directly or through a static JSON
//! registry index), validated against `loom-ext` manifests and host
//! capabilities, installed into a scope (`<root>/<name>/<version>/`), and
//! recorded in a deterministic lockfile.
//!
//! # Scopes and trust
//!
//! The caller supplies user and project roots through [`PackageConfig`].
//! Project-scope operations fail closed with a permission error unless
//! `project_trusted` is set. Package management never touches permission
//! rules; packages cannot grant themselves tool execution permissions.
//!
//! # Capability consent
//!
//! Fresh installs auto-grant the manifest's declared capabilities after they
//! pass the host capability check. Installing over an existing lock entry or
//! updating a package fails closed with [`PackageError::ConsentRequired`]
//! when the new manifest adds capability tokens beyond the previously
//! granted set, unless the caller supplies an explicit [`Consent`].
//!
//! # Lockfile
//!
//! Each scope has a JSON lockfile (`packages.lock`) with a fixed schema
//! version and packages kept in sorted, deterministic order. Writes are
//! atomic (sibling temp file plus rename).

mod error;
mod fsutil;
mod http;
mod lockfile;
mod manager;
mod package;
mod policy;
mod registry;
mod scope;
mod source;

pub use error::{PackageError, PackageResult};
pub use lockfile::{LOCKFILE_VERSION, LockedPackage, Lockfile};
pub use manager::{InstallOptions, PackageConfig, PackageManager};
pub use policy::{Consent, check_consent, ensure_scope_trusted, granted_capabilities};
pub use registry::{RegistryIndex, RegistryPackage, RegistrySource, RegistryVersion};
pub use scope::PackageScope;
pub use source::{MaterializedSource, ResolvedSource, SourceSpec, materialize};
