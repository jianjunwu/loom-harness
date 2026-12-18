//! Extension host loading bound to the session store so Lua scripts can
//! persist custom entries and see the coding agent's capabilities.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_core::{Hook, HookRegistry, LoomError, Middleware, ModelProvider, Tool};
use loom_protocol::results::{CommandInfo, CommandKind, ExtensionInfo};
use loom_resources::ResourceSet;
#[cfg(feature = "scripting")]
use loom_resources::{PromptTemplate, ResourceSource, Skill};
#[cfg(feature = "scripting")]
use loom_session::EntryKind;
use loom_session::SessionStore;

use crate::builtins::{BUILTIN_SOURCE, BuiltinSet};
use crate::config::{self, Config, ResolvedModel};
use crate::packages;

#[cfg(feature = "scripting")]
pub(crate) type Extensions = Option<Arc<loom_script::ExtensionHost>>;
#[cfg(not(feature = "scripting"))]
#[derive(Clone)]
pub(crate) struct Extensions;

#[cfg(feature = "scripting")]
struct SessionEntrySink {
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
}

#[cfg(feature = "scripting")]
impl loom_script::EntrySink for SessionEntrySink {
    fn append_entry(&self, namespace: &str, data: serde_json::Value) -> Result<String, LoomError> {
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let entry = self
            .store
            .append(
                &session_id,
                EntryKind::Custom {
                    namespace: Some(format!("extension:{namespace}")),
                    data,
                },
            )
            .map_err(|e| LoomError::session(format!("failed to append extension entry: {e}")))?;
        Ok(entry.id)
    }
}

pub(crate) struct SessionExtensions {
    pub(crate) extensions: Extensions,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) package_dirs: Vec<PathBuf>,
}

pub(crate) fn load_extensions(
    workspace: &Path,
    config: &Config,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    resources: &ResourceSet,
    package_dirs: &[PathBuf],
    ui_slot: crate::extension_ui::ExtensionUiSlot,
) -> Extensions {
    #[cfg(feature = "scripting")]
    {
        let ui_broker = Arc::new(crate::extension_ui::SessionExtensionUiBroker::new(
            ui_slot,
            session_id.clone(),
        ));
        let options = loom_script::ExtensionOptions::default()
            .with_entry_sink(Arc::new(SessionEntrySink { store, session_id }))
            .with_ui_broker(ui_broker)
            .with_host_capabilities(packages::host_capabilities(resources))
            .with_package_dirs(package_dirs.to_vec())
            .with_workspace_trusted(config.trust_project);
        Some(Arc::new(loom_script::ExtensionHost::load_with_options(
            workspace.to_path_buf(),
            Some(crate::session_build::config_dir(workspace)),
            options,
        )))
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = (
            workspace,
            config,
            store,
            session_id,
            resources,
            package_dirs,
            ui_slot,
        );
        Extensions
    }
}

fn merge_bundled_resources(base: &ResourceSet, bundled: &ResourceSet) -> ResourceSet {
    let mut merged = base.clone();
    for skill in &bundled.skills {
        if let Some(existing) = merged
            .skills
            .iter_mut()
            .find(|existing| existing.name == skill.name)
        {
            *existing = skill.clone();
        } else {
            merged.skills.push(skill.clone());
        }
    }
    for template in &bundled.templates {
        if let Some(existing) = merged
            .templates
            .iter_mut()
            .find(|existing| existing.name == template.name)
        {
            *existing = template.clone();
        } else {
            merged.templates.push(template.clone());
        }
    }
    merged.errors.extend(bundled.errors.iter().cloned());
    merged.skills.sort_by(|a, b| a.name.cmp(&b.name));
    merged.templates.sort_by(|a, b| a.name.cmp(&b.name));
    merged
}

/// Merge package bundled resources and extension-registered skills and
/// templates into the resources visible to the session. Package entries
/// override disk resources and extension entries override both; all lists stay
/// sorted by name for deterministic prompt metadata and command listings.
pub(crate) fn merge_extension_resources(
    extensions: &Extensions,
    bundled: &ResourceSet,
    base: &ResourceSet,
) -> Arc<ResourceSet> {
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut merged = merge_bundled_resources(base, bundled);
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        let set = host.current();
        for skill in set.skills() {
            let entry = Skill {
                name: skill.name.clone(),
                description: skill.description,
                body: skill.instructions,
                source: ResourceSource::Project,
                path: std::path::PathBuf::from(format!("extension:{}", skill.name)),
            };
            if let Some(existing) = merged
                .skills
                .iter_mut()
                .find(|existing| existing.name == entry.name)
            {
                *existing = entry;
            } else {
                merged.skills.push(entry);
            }
        }
        for template in set.templates() {
            let entry = PromptTemplate {
                name: template.name.clone(),
                description: (!template.description.is_empty()).then_some(template.description),
                body: template.template,
                source: ResourceSource::Project,
                path: std::path::PathBuf::from(format!("extension:{}", template.name)),
            };
            if let Some(existing) = merged
                .templates
                .iter_mut()
                .find(|existing| existing.name == entry.name)
            {
                *existing = entry;
            } else {
                merged.templates.push(entry);
            }
        }
        merged.skills.sort_by(|a, b| a.name.cmp(&b.name));
        merged.templates.sort_by(|a, b| a.name.cmp(&b.name));
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    Arc::new(merged)
}

/// Loads installed package resources and the extension host for a session.
pub(crate) fn load_session_extensions(
    workspace: &Path,
    config: &Config,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    base_resources: &ResourceSet,
    ui_slot: crate::extension_ui::ExtensionUiSlot,
) -> SessionExtensions {
    crate::context_files::record_workspace_trust(workspace, config.trust_project);
    let layer = packages::discover_package_layer(workspace, config);
    let capability_resources = merge_bundled_resources(base_resources, &layer.resources);
    let extensions = load_extensions(
        workspace,
        config,
        store,
        session_id,
        &capability_resources,
        &layer.dirs,
        ui_slot,
    );
    let resources = merge_extension_resources(&extensions, &layer.resources, base_resources);
    SessionExtensions {
        extensions,
        resources,
        package_dirs: layer.dirs,
    }
}

/// Rebuilds the host when the installed package set changed, or reloads it when
/// a watched file changed. Returns refreshed resources when a reload happened.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reload_session_extensions(
    workspace: &Path,
    config: &Config,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    base_resources: &ResourceSet,
    current_resources: &ResourceSet,
    extensions: &mut Extensions,
    package_dirs: &mut Vec<PathBuf>,
    ui_slot: crate::extension_ui::ExtensionUiSlot,
) -> Option<Arc<ResourceSet>> {
    crate::context_files::record_workspace_trust(workspace, config.trust_project);
    let layer = packages::discover_package_layer(workspace, config);
    let dirs_changed = layer.dirs != *package_dirs;
    let reloaded = {
        #[cfg(feature = "scripting")]
        {
            if dirs_changed {
                let capability_resources =
                    merge_bundled_resources(base_resources, &layer.resources);
                let host_capabilities = packages::host_capabilities(&capability_resources);
                if let Some(host) = extensions.as_ref() {
                    host.reload_with_package_dirs(layer.dirs.clone(), Some(host_capabilities));
                } else {
                    *extensions = load_extensions(
                        workspace,
                        config,
                        store,
                        session_id,
                        &capability_resources,
                        &layer.dirs,
                        ui_slot,
                    );
                }
                *package_dirs = layer.dirs.clone();
                true
            } else if let Some(host) = extensions.as_ref() {
                host.reload_if_changed()
            } else {
                false
            }
        }
        #[cfg(not(feature = "scripting"))]
        {
            let _ = (store, session_id, ui_slot);
            if dirs_changed {
                *package_dirs = layer.dirs.clone();
                true
            } else {
                false
            }
        }
    };
    let refreshed = merge_extension_resources(extensions, &layer.resources, base_resources);
    if !reloaded && refreshed.as_ref() == current_resources {
        return None;
    }
    Some(refreshed)
}

/// Build protocol command listings from built-in and extension commands and
/// session resources. External extension commands override same-named built-in
/// commands, and extension commands take precedence over skills and templates
/// of the same name, matching REPL slash-command resolution.
pub(crate) fn extension_command_infos(
    builtins: &BuiltinSet,
    extensions: &Extensions,
    resources: &ResourceSet,
) -> Vec<CommandInfo> {
    let mut commands: Vec<CommandInfo> = builtins
        .snapshot()
        .commands()
        .into_iter()
        .map(|command| CommandInfo {
            name: command.name,
            description: command.description,
            kind: CommandKind::Extension,
            source: Some(BUILTIN_SOURCE.to_string()),
            argument_hint: None,
        })
        .collect();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for command in host.current().commands() {
            let info = CommandInfo {
                name: command.name,
                description: command.description,
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
            };
            if let Some(slot) = commands
                .iter_mut()
                .find(|existing| existing.name == info.name)
            {
                *slot = info;
            } else {
                commands.push(info);
            }
        }
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    for skill in &resources.skills {
        commands.push(CommandInfo {
            name: skill.name.clone(),
            description: skill.description.clone(),
            kind: CommandKind::Skill,
            source: Some(format!("skills/{}", skill.name)),
            argument_hint: None,
        });
    }
    for template in &resources.templates {
        commands.push(CommandInfo {
            name: template.name.clone(),
            description: template.description.clone().unwrap_or_default(),
            kind: CommandKind::Template,
            source: None,
            argument_hint: None,
        });
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands.dedup_by(|later, first| later.name == first.name);
    commands
}

/// Map loaded built-in and external extension metadata and the host generation
/// to protocol types. Built-in metadata always precedes external metadata.
pub(crate) fn extension_infos(
    builtins: &BuiltinSet,
    extensions: &Extensions,
) -> (u64, Vec<ExtensionInfo>) {
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut infos = builtins.infos().to_vec();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        let set = host.current();
        infos.extend(set.extensions().into_iter().map(|info| {
            ExtensionInfo {
                name: info.name,
                version: info.version,
                source: Some(info.source),
                api_version: info.api_version,
                capabilities: info.capabilities,
                errors: info
                    .errors
                    .into_iter()
                    .map(|error| error.to_string())
                    .collect(),
            }
        }));
        return (set.generation(), infos);
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    (builtins.generation(), infos)
}

/// Provider selection before built-ins exist (session construction) or when
/// the Lua host changed ahead of the next built-in rebuild: an external
/// provider with the configured name wins over config-defined providers.
pub(crate) fn select_provider_lua(
    #[cfg_attr(not(feature = "scripting"), allow(unused_variables))] extensions: &Extensions,
    config: &Config,
    resolved: &ResolvedModel,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    #[cfg(feature = "scripting")]
    {
        if let Some(host) = extensions.as_ref()
            && let Some((_, provider)) = host
                .current()
                .providers()
                .into_iter()
                .find(|(name, _)| name == &resolved.provider)
        {
            return Ok(provider);
        }
    }
    config::build_provider_with_config(config, resolved)
}

pub(crate) fn select_provider(
    builtins: &BuiltinSet,
    extensions: &Extensions,
    config: &Config,
    resolved: &ResolvedModel,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref()
        && let Some((_, provider)) = host
            .current()
            .providers()
            .into_iter()
            .find(|(name, _)| name == &resolved.provider)
    {
        return Ok(provider);
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    if let Some((_, provider)) = builtins
        .snapshot()
        .providers()
        .into_iter()
        .find(|(name, _)| name == &resolved.provider)
    {
        return Ok(provider);
    }
    config::build_provider_with_config(config, resolved)
}

/// Subagent definitions registered by loaded extensions, empty without
/// scripting support.
pub(crate) fn extension_subagents(
    extensions: &Extensions,
) -> Vec<loom_subagent::SubagentDefinition> {
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        return host.current().subagents();
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    Vec::new()
}

/// Merged built-in and external extension tools plus the names supplied by
/// extension or MCP layers. Names in `non_builtin_names` are not owned by the
/// built-in layer even when they replace a built-in tool of the same name.
pub(crate) struct ExtensionToolSet {
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) non_builtin_names: HashSet<String>,
}

/// Built-in extension tools with external extension tools merged on top.
/// A later external registration with the same name replaces the built-in tool
/// in place; new external tools append after built-ins.
pub(crate) fn extension_tools(builtins: &BuiltinSet, extensions: &Extensions) -> ExtensionToolSet {
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut tools = builtins.tools();
    #[cfg_attr(not(feature = "scripting"), allow(unused_mut))]
    let mut non_builtin_names: HashSet<String> =
        builtins.mcp_tool_names().iter().cloned().collect();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for tool in host.current().tools() {
            non_builtin_names.insert(tool.name().to_string());
            if let Some(slot) = tools
                .iter_mut()
                .find(|existing| existing.name() == tool.name())
            {
                *slot = tool;
            } else {
                tools.push(tool);
            }
        }
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    ExtensionToolSet {
        tools,
        non_builtin_names,
    }
}

/// Built-in hooks first (context files, plan prompt), then external extension
/// hooks so scripts observe the fully assembled prompt sections.
pub(crate) fn extension_hooks(builtins: &BuiltinSet, extensions: &Extensions) -> HookRegistry {
    let mut hooks = HookRegistry::new();
    for hook in builtins.hooks() {
        hooks.add(hook);
    }
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for hook in host.current().hooks() {
            hooks.add(hook);
        }
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    hooks
}

/// Hooks inherited by child sessions: built-in and external extension hooks
/// except the workspace-bound context hook, which each child rebuilds for its
/// own workspace.
pub(crate) fn extension_shared_hooks(
    builtins: &BuiltinSet,
    extensions: &Extensions,
) -> HookRegistry {
    let mut hooks = HookRegistry::new();
    let context_hook: Arc<dyn Hook> = builtins.context_hook();
    for hook in builtins.hooks() {
        if Arc::ptr_eq(&hook, &context_hook) {
            continue;
        }
        hooks.add(hook);
    }
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for hook in host.current().hooks() {
            hooks.add(hook);
        }
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    hooks
}

/// Registered external extension middlewares in registration order, appended
/// innermost after the built-in middleware chain.
pub(crate) fn extension_middlewares(extensions: &Extensions) -> Vec<Arc<dyn Middleware>> {
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        return host.current().middlewares();
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    Vec::new()
}
