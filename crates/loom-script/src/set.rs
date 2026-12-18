//! Immutable snapshot of one published extension generation.
//!
//! `loom_ext::ExtensionSnapshot` owns the registry of tools, hooks,
//! middleware, commands, providers, skills, templates, and event handlers. The
//! set adds the generation actor handle, per-extension metadata for
//! `extension/list`, and the contained load/runtime errors.

use std::sync::Arc;

use loom_core::{Hook, LoomError, ModelProvider, Tool};
use loom_ext::{EventKind, ExtensionSnapshot, RegisteredSkill, RegisteredTemplate};
use loom_subagent::SubagentDefinition;

use crate::actor::ActorHandle;
use crate::hook::EventDispatchHook;
use crate::{ExtensionCommandInfo, ExtensionError, ExtensionInfo};

pub struct ExtensionSet {
    pub(crate) snapshot: Arc<ExtensionSnapshot>,
    pub(crate) actor: Option<ActorHandle>,
    pub(crate) metadata: Vec<ExtensionInfo>,
    pub(crate) load_errors: Vec<ExtensionError>,
}

impl ExtensionSet {
    fn has_event_handlers(&self) -> bool {
        EventKind::ALL
            .into_iter()
            .any(|kind| !self.snapshot.event_handlers(kind).is_empty())
    }

    /// Published `loom_ext` snapshot backing this set.
    pub fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        Arc::clone(&self.snapshot)
    }

    pub fn generation(&self) -> u64 {
        self.snapshot.generation().get()
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.snapshot.tools()
    }

    pub fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        let mut hooks = self.snapshot.hooks();
        if self.has_event_handlers() {
            hooks.push(Arc::new(EventDispatchHook::new(Arc::clone(&self.snapshot))));
        }
        hooks
    }

    pub fn middlewares(&self) -> Vec<Arc<dyn loom_core::Middleware>> {
        self.snapshot.middlewares()
    }

    pub fn commands(&self) -> Vec<ExtensionCommandInfo> {
        self.snapshot
            .command_infos()
            .into_iter()
            .map(|info| ExtensionCommandInfo {
                name: info.name,
                description: info.description,
            })
            .collect()
    }

    pub async fn run_command(&self, name: &str, args: &str) -> Result<Option<String>, LoomError> {
        self.snapshot.run_command(name, args).await
    }

    pub fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        self.snapshot.providers()
    }

    pub fn skills(&self) -> Vec<RegisteredSkill> {
        self.snapshot.skills()
    }

    pub fn templates(&self) -> Vec<RegisteredTemplate> {
        self.snapshot.templates()
    }

    pub fn subagents(&self) -> Vec<SubagentDefinition> {
        self.snapshot.subagents()
    }

    /// Metadata for every planned extension, including load errors.
    pub fn extensions(&self) -> Vec<ExtensionInfo> {
        self.metadata.clone()
    }

    pub fn load_errors(&self) -> Vec<ExtensionError> {
        self.load_errors.clone()
    }

    pub fn take_runtime_errors(&self) -> Vec<ExtensionError> {
        self.actor
            .as_ref()
            .map(ActorHandle::take_errors)
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot.tools().is_empty()
            && self.snapshot.hooks().is_empty()
            && self.snapshot.middlewares().is_empty()
            && self.snapshot.command_infos().is_empty()
            && self.snapshot.providers().is_empty()
            && self.snapshot.skills().is_empty()
            && self.snapshot.templates().is_empty()
            && self.snapshot.subagents().is_empty()
            && !self.has_event_handlers()
    }
}
