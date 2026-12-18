//! Host implementation for delegating bounded work to fresh child sessions.

mod background;
mod child;
mod notifications;
mod spawn;
mod worktree;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use loom_core::{HookRegistry, LoomError, Middleware, ModelParams, ModelProvider, Toolkit};
use loom_resources::ResourceSet;
use loom_session::SessionStore;
use loom_subagent::{
    RolloutBudget, SubagentDefinition, SubagentRegistry, SubagentRuntime, TaskSpawner,
};

use crate::config::{Config, ResolvedModel, build_catalog, build_subagent_registry};
use crate::permission::CodingPermissionSnapshot;
use crate::session_build::SteerHandle;

pub use background::SendMessageOutcome;
pub(crate) use notifications::status_event_sink;
pub use notifications::{ADVISORY_WAKE_TURN_LIMIT, SubagentNotifications};
pub(crate) use worktree::worktree_path_for;

pub type ProviderResolver =
    Arc<dyn Fn(&ResolvedModel) -> Result<Arc<dyn ModelProvider>, LoomError> + Send + Sync>;

/// Snapshot of the parent session state a child inherits at run and spawn time.
#[derive(Clone)]
pub struct SubagentContext {
    pub workspace: PathBuf,
    pub store: Arc<dyn SessionStore>,
    pub provider: Arc<dyn ModelProvider>,
    pub provider_name: String,
    pub model: String,
    pub params: ModelParams,
    pub config: Config,
    pub session_id: String,
    pub permission_snapshot: CodingPermissionSnapshot,
    pub resources: Arc<ResourceSet>,
    pub toolkit: Toolkit,
    pub hooks: HookRegistry,
    pub middlewares: Vec<Arc<dyn Middleware>>,
    pub provider_resolver: Option<ProviderResolver>,
    /// Shared notification/wake handle installed by the owning session host.
    pub notifications: Option<SubagentNotifications>,
    /// Shared rollout budget for the session tree.
    pub budget: Option<Arc<RolloutBudget>>,
    /// Subagent definitions registered by loaded extensions.
    pub extension_definitions: Vec<SubagentDefinition>,
}

/// Spawns detached background tasks on the ambient tokio runtime.
struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(future);
            }
            Err(_) => {
                std::thread::spawn(move || {
                    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        runtime.block_on(future);
                    }
                });
            }
        }
    }
}

/// State shared by all [`SubagentHost`] clones and held only weakly by the
/// background launchers/runners so runtime child registries never keep the
/// host alive.
pub(crate) struct HostInner {
    pub(crate) runtime: Arc<SubagentRuntime>,
    pub(crate) context: StdMutex<SubagentContext>,
    pub(crate) registry: StdMutex<SubagentRegistry>,
    pub(crate) steers: StdMutex<HashMap<String, SteerHandle>>,
}

/// Shared delegation host: owns the runtime limits and a mutable current
/// context slot that sessions refresh whenever the active model, provider, or
/// session identity changes.
#[derive(Clone)]
pub struct SubagentHost {
    inner: Arc<HostInner>,
}

pub(crate) fn host_from_inner(inner: Arc<HostInner>) -> SubagentHost {
    SubagentHost { inner }
}

fn registry_for_context(context: &SubagentContext) -> Result<SubagentRegistry, LoomError> {
    let catalog = build_catalog(&context.config);
    build_subagent_registry(
        &context.config,
        &catalog,
        &context.provider_name,
        &context.extension_definitions,
    )
}

impl SubagentHost {
    pub fn new(context: SubagentContext) -> Result<Self, LoomError> {
        let limits = context.config.subagent.resolved();
        let registry = registry_for_context(&context)?;
        let runtime = match &context.budget {
            Some(budget) => SubagentRuntime::with_spawner_and_budget(
                limits,
                Arc::new(TokioSpawner),
                budget.clone(),
            ),
            None => SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner)),
        };
        Ok(Self {
            inner: Arc::new(HostInner {
                runtime: Arc::new(runtime),
                context: StdMutex::new(context),
                registry: StdMutex::new(registry),
                steers: StdMutex::new(HashMap::new()),
            }),
        })
    }

    pub fn runtime(&self) -> Arc<SubagentRuntime> {
        self.inner.runtime.clone()
    }

    /// Clone the current definitions registry. Definitions are built-in
    /// `default`, extension definitions, and config definitions in precedence
    /// order with the global timeout applied.
    pub fn registry(&self) -> SubagentRegistry {
        self.inner
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Resolve one definition by name, listing available names on failure.
    pub fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.registry().resolve(name)
    }

    /// Clone the current parent context, or `None` if the shared slot is
    /// poisoned.
    pub fn snapshot(&self) -> Option<SubagentContext> {
        self.inner.context.lock().ok().map(|guard| guard.clone())
    }

    pub(crate) fn context(&self) -> Result<SubagentContext, LoomError> {
        self.snapshot().ok_or_else(|| {
            LoomError::new(
                loom_core::ErrorKind::Internal,
                "subagent context is not available",
            )
        })
    }

    pub fn update_context(&self, context: SubagentContext) {
        if let Ok(registry) = registry_for_context(&context) {
            let mut guard = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *guard = registry;
        }
        let mut guard = self
            .inner
            .context
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *guard = context;
    }

    /// Cancel all running background children and refuse future background
    /// launches or sends on this host's runtime.
    pub fn shutdown(&self) {
        self.inner.runtime.shutdown();
    }

    /// Queue steer input into a running child agent registered for
    /// `child_session_id`. Returns `false` when no run is active.
    pub(crate) fn steer_child(
        &self,
        child_session_id: &str,
        input: &str,
    ) -> Result<bool, LoomError> {
        let handle = self
            .inner
            .steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(child_session_id)
            .cloned();
        match handle {
            Some(handle) => {
                handle.steer(input.to_string());
                Ok(true)
            }
            None => Ok(false),
        }
    }
}
