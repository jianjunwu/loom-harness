//! Extension host loading bound to the session store so Lua scripts can
//! persist custom entries and see the coding agent's capabilities.

use std::path::Path;
use std::sync::{Arc, Mutex};

#[cfg(feature = "scripting")]
use loom_core::PermissionMode;
use loom_core::{HookRegistry, LoomError, Middleware, ModelProvider, Tool};
use loom_protocol::results::{CommandInfo, CommandKind, ExtensionInfo};
use loom_resources::ResourceSet;
#[cfg(feature = "scripting")]
use loom_resources::{PromptTemplate, ResourceSource, Skill};
#[cfg(feature = "scripting")]
use loom_session::EntryKind;
use loom_session::SessionStore;

use crate::config::{self, Config, ResolvedModel};
use crate::context_files::ContextPromptHook;
use crate::permission::PlanModeState;
use crate::prompt::PlanPromptHook;

#[cfg(feature = "scripting")]
pub(crate) type Extensions = Option<Arc<loom_script::ExtensionHost>>;
#[cfg(not(feature = "scripting"))]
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

#[cfg(feature = "scripting")]
fn extension_capabilities(resources: &ResourceSet) -> loom_script::ExtensionCapabilities {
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
    loom_script::ExtensionCapabilities::new()
        .with_modes(modes)
        .with_skills(resources.skills.iter().map(|skill| skill.name.clone()))
        .with_features(["scripting"])
        .with_tools(tools)
}

pub(crate) fn load_extensions(
    workspace: &Path,
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    resources: &ResourceSet,
) -> Extensions {
    #[cfg(feature = "scripting")]
    {
        let options = loom_script::ExtensionOptions::default()
            .with_entry_sink(Arc::new(SessionEntrySink { store, session_id }))
            .with_capabilities(extension_capabilities(resources));
        Some(Arc::new(loom_script::ExtensionHost::load_with_options(
            workspace.to_path_buf(),
            loom_script::default_config_dir(),
            options,
        )))
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = (workspace, store, session_id, resources);
        Extensions
    }
}

/// Merge extension-registered skills and templates into the resources visible
/// to the session. Extension entries override same-named resource files; both
/// lists stay sorted by name for deterministic prompt metadata and command
/// listings.
pub(crate) fn merge_extension_resources(
    extensions: &Extensions,
    base: &ResourceSet,
) -> Arc<ResourceSet> {
    #[cfg(feature = "scripting")]
    {
        let Some(host) = extensions.as_ref() else {
            return Arc::new(base.clone());
        };
        let set = host.current();
        let mut merged = base.clone();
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
        Arc::new(merged)
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = extensions;
        Arc::new(base.clone())
    }
}

/// Build protocol command listings from extension commands and session
/// resources. Extension commands take precedence over skills and templates of
/// the same name, matching REPL slash-command resolution.
pub(crate) fn extension_command_infos(
    extensions: &Extensions,
    resources: &ResourceSet,
) -> Vec<CommandInfo> {
    let mut commands = Vec::new();
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for command in host.current().commands() {
            commands.push(CommandInfo {
                name: command.name,
                description: command.description,
                kind: CommandKind::Extension,
                source: None,
                argument_hint: None,
            });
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

/// Map loaded extension metadata and the host generation to protocol types.
pub(crate) fn extension_infos(extensions: &Extensions) -> (u64, Vec<ExtensionInfo>) {
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        let set = host.current();
        let infos = set
            .extensions()
            .into_iter()
            .map(|info| ExtensionInfo {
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
            })
            .collect();
        return (set.generation(), infos);
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    (0, Vec::new())
}

pub(crate) fn select_provider(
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

pub(crate) fn extension_tools(extensions: &Extensions) -> Vec<Arc<dyn Tool>> {
    #[cfg(feature = "scripting")]
    {
        extensions
            .as_ref()
            .map(|host| host.current().tools())
            .unwrap_or_default()
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = extensions;
        Vec::new()
    }
}

pub(crate) fn extension_hooks(
    extensions: &Extensions,
    plan: &PlanModeState,
    workspace: &Path,
) -> HookRegistry {
    let mut hooks = HookRegistry::new();
    // Context files are re-read first so the plan hook places the plan section
    // relative to the refreshed context section; extension hooks run last so
    // scripts observe the fully assembled sections in `on_system_prompt`.
    hooks.add(Arc::new(ContextPromptHook::new(
        workspace,
        crate::session::config_dir(workspace),
    )));
    hooks.add(Arc::new(PlanPromptHook::new(plan.clone())));
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        for hook in host.current().hooks() {
            hooks.add(hook);
        }
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = extensions;
    }
    hooks
}

/// Registered extension middlewares in registration order, appended innermost
/// after the built-in middleware chain.
pub(crate) fn extension_middlewares(extensions: &Extensions) -> Vec<Arc<dyn Middleware>> {
    #[cfg(feature = "scripting")]
    if let Some(host) = extensions.as_ref() {
        return host.current().middlewares();
    }
    #[cfg(not(feature = "scripting"))]
    let _ = extensions;
    Vec::new()
}
