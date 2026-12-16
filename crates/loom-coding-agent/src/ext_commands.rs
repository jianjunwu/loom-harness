//! Shared `/ext` and `loom ext` request parsing, execution, consent outcomes,
//! and output formatting.

use loom_core::LoomError;
use loom_packages::{
    Consent, InstallOptions, LockedPackage, PackageError, PackageManager, PackageResult,
    PackageScope,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExtRequest {
    List { project: bool },
    Search { query: String, project: bool },
    Install { source: String, project: bool },
    Remove { name: String, project: bool },
    Update { name: Option<String>, project: bool },
}

impl ExtRequest {
    pub(crate) fn is_mutation(&self) -> bool {
        !matches!(self, Self::List { .. } | Self::Search { .. })
    }

    fn scope(&self) -> PackageScope {
        let project = match self {
            Self::List { project }
            | Self::Search { project, .. }
            | Self::Install { project, .. }
            | Self::Remove { project, .. }
            | Self::Update { project, .. } => *project,
        };
        if project {
            PackageScope::Project
        } else {
            PackageScope::User
        }
    }
}

pub(crate) enum OpOutcome {
    Done(String),
    ConsentRequired {
        added: Vec<String>,
        request: ExtRequest,
    },
}

pub(crate) fn repl_usage() -> String {
    [
        "usage: /ext list [--project]",
        "       /ext search <query> [--project]",
        "       /ext install <source|name[@version]> [--project]",
        "       /ext remove <name> [--project]",
        "       /ext update [name] [--project]",
    ]
    .join("\n")
}

pub(crate) fn parse_repl_request(arg: &str) -> Result<Option<ExtRequest>, String> {
    let mut project = false;
    let mut positional = Vec::new();
    for token in arg.split_whitespace() {
        match token {
            "--project" => project = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown option `{other}`\n{}", repl_usage()));
            }
            other => positional.push(other.to_string()),
        }
    }
    let Some(command) = positional.first() else {
        return Ok(None);
    };
    let request = match command.as_str() {
        "list" => {
            if positional.len() != 1 {
                return Err(repl_usage());
            }
            ExtRequest::List { project }
        }
        "search" => {
            if positional.len() < 2 {
                return Err("usage: /ext search <query> [--project]".to_string());
            }
            ExtRequest::Search {
                query: positional[1..].join(" "),
                project,
            }
        }
        "install" => {
            if positional.len() != 2 {
                return Err("usage: /ext install <source|name[@version]> [--project]".to_string());
            }
            ExtRequest::Install {
                source: positional[1].clone(),
                project,
            }
        }
        "remove" => {
            if positional.len() != 2 {
                return Err("usage: /ext remove <name> [--project]".to_string());
            }
            ExtRequest::Remove {
                name: positional[1].clone(),
                project,
            }
        }
        "update" => {
            if positional.len() > 2 {
                return Err("usage: /ext update [name] [--project]".to_string());
            }
            ExtRequest::Update {
                name: positional.get(1).cloned(),
                project,
            }
        }
        other => {
            return Err(format!("unknown /ext command `{other}`\n{}", repl_usage()));
        }
    };
    Ok(Some(request))
}

fn format_capabilities(capabilities: &[String]) -> String {
    if capabilities.is_empty() {
        "none".to_string()
    } else {
        capabilities.join(", ")
    }
}

fn format_locked(package: &LockedPackage, scope: PackageScope, path: &std::path::Path) -> String {
    format!(
        "{} {} {} capabilities={} path={}",
        scope.as_str(),
        package.name,
        package.version,
        format_capabilities(&package.capabilities),
        path.display()
    )
}

fn scope_root(manager: &PackageManager, scope: PackageScope) -> std::path::PathBuf {
    match scope {
        PackageScope::User => manager.user_package_dir().to_path_buf(),
        PackageScope::Project => manager.config().project_root.clone(),
    }
}

fn list_packages(manager: &PackageManager, project: bool) -> PackageResult<OpOutcome> {
    let mut lines = Vec::new();
    if project {
        for package in manager.list_scope(PackageScope::Project)? {
            let path = package.installed_dir(manager.package_dir(PackageScope::Project)?);
            lines.push(format_locked(&package, PackageScope::Project, &path));
        }
    } else {
        for package in manager.list_scope(PackageScope::User)? {
            let path = package.installed_dir(manager.user_package_dir());
            lines.push(format_locked(&package, PackageScope::User, &path));
        }
        if manager.config().project_trusted {
            for package in manager.list_scope(PackageScope::Project)? {
                let path = package.installed_dir(manager.package_dir(PackageScope::Project)?);
                lines.push(format_locked(&package, PackageScope::Project, &path));
            }
        }
    }
    if lines.is_empty() {
        lines.push("no packages installed".to_string());
    }
    Ok(OpOutcome::Done(lines.join("\n")))
}

async fn search_packages(
    manager: &PackageManager,
    query: &str,
    project: bool,
) -> PackageResult<OpOutcome> {
    if project {
        manager.package_dir(PackageScope::Project)?;
    }
    let matches = manager.search(query).await?;
    if matches.is_empty() {
        return Ok(OpOutcome::Done(format!("no packages match `{query}`")));
    }
    let lines: Vec<String> = matches
        .into_iter()
        .map(|package| {
            let versions = if package.versions.is_empty() {
                "no versions".to_string()
            } else {
                package
                    .versions
                    .iter()
                    .map(|version| version.version.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            match package.description {
                Some(description) if !description.is_empty() => {
                    format!("{} ({versions}) - {description}", package.name)
                }
                _ => format!("{} ({versions})", package.name),
            }
        })
        .collect();
    Ok(OpOutcome::Done(lines.join("\n")))
}

/// Runs one package request with the supplied consent. Returns
/// [`OpOutcome::ConsentRequired`] carrying the request again when newly added
/// capabilities were not all approved.
pub(crate) async fn execute_request(
    manager: &PackageManager,
    request: ExtRequest,
    consent: Consent,
) -> Result<OpOutcome, LoomError> {
    let original = request.clone();
    let scope = request.scope();
    let outcome: PackageResult<OpOutcome> = match request {
        ExtRequest::List { project } => list_packages(manager, project),
        ExtRequest::Search { query, project } => search_packages(manager, &query, project).await,
        ExtRequest::Install { source, .. } => {
            let options = InstallOptions::new().with_consent(consent);
            manager
                .install(scope, &source, &options)
                .await
                .map(|package| {
                    let root = scope_root(manager, scope);
                    let path = package.installed_dir(&root);
                    OpOutcome::Done(format!(
                        "installed {} {} ({}) at {}",
                        package.name,
                        package.version,
                        scope.as_str(),
                        path.display()
                    ))
                })
        }
        ExtRequest::Remove { name, .. } => manager.remove(scope, &name).map(|package| {
            OpOutcome::Done(format!("removed {} ({})", package.name, scope.as_str()))
        }),
        ExtRequest::Update { name, .. } => manager
            .update(scope, name.as_deref(), &consent)
            .await
            .map(|updated| {
                if updated.is_empty() {
                    OpOutcome::Done("nothing to update".to_string())
                } else {
                    let root = scope_root(manager, scope);
                    let lines: Vec<String> = updated
                        .iter()
                        .map(|package| {
                            let path = package.installed_dir(&root);
                            format!(
                                "updated {} {} ({}) at {}",
                                package.name,
                                package.version,
                                scope.as_str(),
                                path.display()
                            )
                        })
                        .collect();
                    OpOutcome::Done(lines.join("\n"))
                }
            }),
    };
    match outcome {
        Ok(outcome) => Ok(outcome),
        Err(PackageError::ConsentRequired { added }) => Ok(OpOutcome::ConsentRequired {
            added,
            request: original,
        }),
        Err(error) => Err(error.into_loom_error()),
    }
}
