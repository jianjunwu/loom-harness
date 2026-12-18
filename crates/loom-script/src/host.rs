//! Extension host: options, generation loading, lifecycle, and reload
//! fingerprints.
//!
//! Each load publishes a complete `loom_ext::ExtensionSnapshot` generation
//! backed by one Lua actor thread. Reloads notify the old generation's
//! `session_shutdown(reload)` handlers while the old generation is still
//! current, then build and publish the new generation (load-time registrations
//! and `append_entry` run against the new active generation), and finally
//! dispatch `session_start(reload)` on the new snapshot. Older snapshots stay
//! valid for in-flight callers and their actor exits once unreferenced.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use loom_core::LoomError;
use loom_ext::{
    EntrySink, ExtensionError as LoomExtensionError, ExtensionHost as LoomExtensionHost,
    ExtensionSnapshot, ExtensionUiBroker, HostCapabilities, RegisteredCommand, RegisteredSkill,
    RegisteredTemplate, SessionShutdownReason, SessionStartReason,
};

use crate::actor::{ActorHandle, spawn_actor};
use crate::command::LuaCommand;
use crate::hook::{HookRegistration, LuaEventHandler, LuaHook};
use crate::manifest::{LoadPlanItem, PlannedExtension, discover, fingerprint_files};
use crate::middleware::LuaMiddleware;
use crate::provider::LuaProvider;
use crate::registrations::RegistrationDescriptor;
use crate::tool::LuaTool;
use crate::{ExtensionError, ExtensionInfo, ExtensionSet};

/// Capabilities granted to extension packages, used to evaluate manifest
/// `requires` entries of the form `category:value`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionCapabilities {
    pub modes: Vec<String>,
    pub skills: Vec<String>,
    pub features: Vec<String>,
    pub tools: Vec<String>,
}

impl ExtensionCapabilities {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.modes = modes.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_skills<I, S>(mut self, skills: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skills = skills.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.features = features.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// Host capabilities include the standard operation tokens plus this
    /// host's modes, skills, features, and tools.
    pub fn to_host_capabilities(&self) -> HostCapabilities {
        HostCapabilities::standard()
            .with_modes(self.modes.clone())
            .with_skills(self.skills.clone())
            .with_features(self.features.clone())
            .with_tools(self.tools.clone())
    }

    /// `requirement` must be a valid capability token supported by the host.
    pub fn supports(&self, requirement: &str) -> bool {
        self.to_host_capabilities().supports(requirement)
    }
}

/// Default upper bound for one Lua callback invocation.
pub const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Host configuration shared across loads and reloads of an extension host.
#[derive(Clone)]
pub struct ExtensionOptions {
    pub entry_sink: Option<Arc<dyn EntrySink>>,
    pub ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    pub capabilities: ExtensionCapabilities,
    pub host_capabilities: Option<HostCapabilities>,
    pub callback_timeout: Duration,
    /// Explicit installed package directories loaded after the default script
    /// directories, in order. Later registrations override earlier ones.
    pub package_dirs: Vec<PathBuf>,
    /// Whether `<workspace>/.loom/extensions` is a trusted extension source.
    /// Embedders pass their project trust flag; defaults to untrusted so
    /// workspace scripts only load after explicit opt-in.
    pub workspace_trusted: bool,
}

impl Default for ExtensionOptions {
    fn default() -> Self {
        Self {
            entry_sink: None,
            ui_broker: None,
            capabilities: ExtensionCapabilities::default(),
            host_capabilities: None,
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
            package_dirs: Vec::new(),
            workspace_trusted: false,
        }
    }
}

impl ExtensionOptions {
    pub fn with_callback_timeout(mut self, timeout: Duration) -> Self {
        self.callback_timeout = timeout;
        self
    }

    pub fn with_entry_sink(mut self, sink: Arc<dyn EntrySink>) -> Self {
        self.entry_sink = Some(sink);
        self
    }

    pub fn with_ui_broker(mut self, broker: Arc<dyn ExtensionUiBroker>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    pub fn with_capabilities(mut self, capabilities: ExtensionCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_host_capabilities(mut self, capabilities: HostCapabilities) -> Self {
        self.host_capabilities = Some(capabilities);
        self
    }

    pub fn with_package_dirs(mut self, package_dirs: Vec<PathBuf>) -> Self {
        self.package_dirs = package_dirs;
        self
    }

    /// Controls whether workspace `.loom/extensions` is scanned and watched.
    /// Untrusted projects only load user-config extensions and explicit package
    /// directories.
    pub fn with_workspace_trusted(mut self, workspace_trusted: bool) -> Self {
        self.workspace_trusted = workspace_trusted;
        self
    }
}

/// Returns a trimmed non-empty `LOOM_CONFIG_DIR`, then `$HOME/.config/loom`,
/// or `None` when neither is set.
pub fn default_config_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("LOOM_CONFIG_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config").join("loom"))
}

pub(crate) fn extension_dirs_with_trust(
    workspace: &Path,
    config_dir: Option<&Path>,
    workspace_trusted: bool,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config_dir) = config_dir {
        dirs.push(config_dir.join("extensions"));
    }
    if workspace_trusted {
        dirs.push(workspace.join(".loom").join("extensions"));
    }
    dirs
}

/// Script directories in load order: user config extensions, then workspace
/// `.loom/extensions`. Missing directories are skipped while loading.
pub fn extension_dirs(workspace: &Path, config_dir: Option<&Path>) -> Vec<PathBuf> {
    extension_dirs_with_trust(workspace, config_dir, true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    hash: u64,
    len: u64,
    mtime: Option<SystemTime>,
}

type Fingerprint = Vec<FileStamp>;

fn fingerprint(files: &[PathBuf]) -> Fingerprint {
    files
        .iter()
        .map(|path| {
            let mut hasher = DefaultHasher::new();
            path.to_string_lossy().hash(&mut hasher);
            match std::fs::read(path) {
                Ok(bytes) => {
                    bytes.hash(&mut hasher);
                    let mtime = std::fs::metadata(path)
                        .ok()
                        .and_then(|meta| meta.modified().ok());
                    FileStamp {
                        path: path.clone(),
                        hash: hasher.finish(),
                        len: bytes.len() as u64,
                        mtime,
                    }
                }
                Err(error) => {
                    error.kind().hash(&mut hasher);
                    FileStamp {
                        path: path.clone(),
                        hash: hasher.finish(),
                        len: 0,
                        mtime: None,
                    }
                }
            }
        })
        .collect()
}

struct BuiltGeneration {
    snapshot: Arc<ExtensionSnapshot>,
    actor: Option<ActorHandle>,
    metadata: Vec<ExtensionInfo>,
    load_errors: Vec<ExtensionError>,
}

/// Derives stable metadata for a load error detected before a script could be
/// planned (manifest parse or validation failure). The name falls back to the
/// package directory or script file stem so failed extensions still appear in
/// `extension/list` with their error.
fn failed_extension_info(error: &ExtensionError) -> ExtensionInfo {
    let source = Path::new(&error.source);
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("extension");
    let name = if source.file_name().and_then(|name| name.to_str()) == Some("manifest.toml") {
        source
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or(stem)
            .to_string()
    } else if source.extension().and_then(|ext| ext.to_str()) == Some("lua") {
        stem.to_string()
    } else {
        error.source.clone()
    };
    ExtensionInfo {
        id: name.clone(),
        name,
        version: String::new(),
        source: error.source.clone(),
        api_version: None,
        capabilities: Vec::new(),
        errors: vec![error.clone()],
    }
}

fn build_generation(
    loom_host: &LoomExtensionHost,
    workspace: &Path,
    config_dir: Option<&Path>,
    plan: Vec<LoadPlanItem>,
    callback_timeout: Duration,
) -> BuiltGeneration {
    let mut builder = loom_host.begin_generation();
    let generation = builder.generation();
    let mut load_errors = Vec::new();
    let mut metadata = Vec::new();
    let actor = match spawn_actor(
        generation,
        workspace.to_path_buf(),
        config_dir.map(Path::to_path_buf),
        callback_timeout,
    ) {
        Ok(actor) => Some(actor),
        Err(error) => {
            let message = format!("failed to initialize scripting runtime: {error}");
            load_errors.push(ExtensionError {
                source: "loom".to_string(),
                message: message.clone(),
            });
            builder.record_error(LoomExtensionError::new(message));
            None
        }
    };

    for item in plan {
        match item {
            LoadPlanItem::Error(error) => {
                builder.record_error(LoomExtensionError::new(format!(
                    "{}: {}",
                    error.source, error.message
                )));
                metadata.push(failed_extension_info(&error));
                load_errors.push(error);
            }
            LoadPlanItem::Extension(planned) => {
                let PlannedExtension {
                    id,
                    manifest,
                    entry_path,
                    source,
                } = planned;
                let Some(actor_ref) = actor.as_ref() else {
                    let error = ExtensionError {
                        source: source.clone(),
                        message: "scripting runtime unavailable".to_string(),
                    };
                    load_errors.push(error.clone());
                    metadata.push(ExtensionInfo {
                        id,
                        name: manifest.name,
                        version: manifest.version,
                        source,
                        api_version: manifest.api_version,
                        capabilities: manifest.requires,
                        errors: vec![error],
                    });
                    continue;
                };
                let mut api = match builder.begin_extension(id.clone(), manifest.clone()) {
                    Ok(api) => api,
                    Err(error) => {
                        let message = error.message;
                        let error = ExtensionError {
                            source: source.clone(),
                            message: message.clone(),
                        };
                        load_errors.push(error.clone());
                        builder
                            .record_error(LoomExtensionError::for_extension(id.clone(), message));
                        metadata.push(ExtensionInfo {
                            id,
                            name: manifest.name,
                            version: manifest.version,
                            source,
                            api_version: manifest.api_version,
                            capabilities: manifest.requires,
                            errors: vec![error],
                        });
                        continue;
                    }
                };
                let context = api.context().clone();
                let capabilities = context.capabilities().tokens().as_slice().to_vec();
                let mut ext_errors: Vec<ExtensionError> = Vec::new();
                let script = match std::fs::read_to_string(&entry_path) {
                    Ok(script) => script,
                    Err(error) => {
                        let error = ExtensionError {
                            source: source.clone(),
                            message: format!("failed to read script: {error}"),
                        };
                        drop(api);
                        builder.record_error(LoomExtensionError::for_extension(
                            id.clone(),
                            error.message.clone(),
                        ));
                        metadata.push(ExtensionInfo {
                            id,
                            name: manifest.name,
                            version: manifest.version,
                            source,
                            api_version: manifest.api_version,
                            capabilities,
                            errors: vec![error.clone()],
                        });
                        load_errors.push(error);
                        continue;
                    }
                };
                let outcome =
                    actor_ref.execute_script_blocking(context.clone(), source.clone(), script);
                let mut descriptors = Vec::new();
                let mut script_errors: Vec<ExtensionError> = Vec::new();
                match outcome {
                    Ok(outcome) => {
                        if let Some(message) = outcome.error {
                            script_errors.push(ExtensionError {
                                source: source.clone(),
                                message,
                            });
                        } else {
                            descriptors = outcome.registrations;
                        }
                    }
                    Err(message) => script_errors.push(ExtensionError {
                        source: source.clone(),
                        message,
                    }),
                }

                let mut registration_errors: Vec<ExtensionError> = Vec::new();
                let mut hook_regs: Vec<HookRegistration> = Vec::new();
                for descriptor in descriptors {
                    match descriptor {
                        RegistrationDescriptor::Tool {
                            name,
                            description,
                            parameters,
                            callback_key,
                        } => {
                            let tool = Arc::new(LuaTool {
                                actor: actor_ref.clone(),
                                context: context.clone(),
                                name,
                                description,
                                parameters,
                                callback_key,
                            });
                            if let Err(error) = api.register_tool(tool) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Hook {
                            event,
                            event_name,
                            callback_key,
                        } => hook_regs.push(HookRegistration {
                            event,
                            event_name,
                            callback_key,
                        }),
                        RegistrationDescriptor::Event {
                            kind,
                            event_name,
                            callback_key,
                        } => {
                            let handler = Arc::new(LuaEventHandler {
                                actor: actor_ref.clone(),
                                event_name,
                                callback_key,
                            });
                            if let Err(error) = api.on(kind, handler) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Middleware { name, callbacks } => {
                            let middleware = Arc::new(LuaMiddleware {
                                actor: actor_ref.clone(),
                                context: context.clone(),
                                name,
                                callbacks,
                            });
                            if let Err(error) = api.register_middleware(middleware) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Command {
                            name,
                            description,
                            callback_key,
                        } => {
                            let handler = Arc::new(LuaCommand {
                                actor: actor_ref.clone(),
                                name: name.clone(),
                                callback_key,
                            });
                            let command = RegisteredCommand::new(name, description, handler);
                            if let Err(error) = api.register_command(command) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Provider { name, callback_key } => {
                            let provider = Arc::new(LuaProvider {
                                actor: actor_ref.clone(),
                                context: context.clone(),
                                name,
                                callback_key,
                            });
                            if let Err(error) = api.register_provider(provider) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Skill {
                            name,
                            description,
                            instructions,
                        } => {
                            let skill = RegisteredSkill::new(name, description, instructions);
                            if let Err(error) = api.register_skill(skill) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Template {
                            name,
                            description,
                            template,
                        } => {
                            let template = RegisteredTemplate::new(name, description, template);
                            if let Err(error) = api.register_template(template) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Subagent { definition } => {
                            if let Err(error) = api.register_subagent(definition) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                    }
                }
                if !hook_regs.is_empty() {
                    let hook = Arc::new(LuaHook {
                        actor: actor_ref.clone(),
                        context: context.clone(),
                        hooks: hook_regs,
                    });
                    if let Err(error) = api.register_hook(hook) {
                        registration_errors.push(ExtensionError {
                            source: source.clone(),
                            message: error.message,
                        });
                    }
                }
                drop(api);

                for error in script_errors.into_iter().chain(registration_errors) {
                    load_errors.push(error.clone());
                    ext_errors.push(error.clone());
                    builder
                        .record_error(LoomExtensionError::for_extension(id.clone(), error.message));
                }
                metadata.push(ExtensionInfo {
                    id,
                    name: manifest.name,
                    version: manifest.version,
                    source,
                    api_version: manifest.api_version,
                    capabilities,
                    errors: ext_errors,
                });
            }
        }
    }

    let snapshot = match builder.publish() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            load_errors.push(ExtensionError {
                source: "loom".to_string(),
                message: format!("failed to publish extension generation: {}", error.message),
            });
            loom_host.current()
        }
    };
    BuiltGeneration {
        snapshot,
        actor,
        metadata,
        load_errors,
    }
}

struct HostState {
    current: Arc<ExtensionSet>,
    fingerprint: Fingerprint,
    package_dirs: Vec<PathBuf>,
    host_capabilities: HostCapabilities,
}

/// Owns the current [`ExtensionSet`] and reloads scripts when files change.
pub struct ExtensionHost {
    workspace: PathBuf,
    config_dir: Option<PathBuf>,
    workspace_trusted: bool,
    callback_timeout: Duration,
    loom_host: LoomExtensionHost,
    state: RwLock<HostState>,
}

impl ExtensionHost {
    /// Loads all `*.lua` scripts and packages now.
    pub fn load(workspace: impl Into<PathBuf>, config_dir: Option<PathBuf>) -> Self {
        Self::load_with_options(workspace, config_dir, ExtensionOptions::default())
    }

    /// Loads scripts and extension packages using explicit host options.
    pub fn load_with_options(
        workspace: impl Into<PathBuf>,
        config_dir: Option<PathBuf>,
        options: ExtensionOptions,
    ) -> Self {
        let workspace = workspace.into();
        let host_capabilities = options
            .host_capabilities
            .clone()
            .unwrap_or_else(HostCapabilities::standard)
            .with_modes(options.capabilities.modes.clone())
            .with_skills(options.capabilities.skills.clone())
            .with_features(options.capabilities.features.clone())
            .with_tools(options.capabilities.tools.clone());
        let mut loom_host = LoomExtensionHost::new(host_capabilities.clone());
        if let Some(sink) = &options.entry_sink {
            loom_host = loom_host.with_entry_sink(Arc::clone(sink));
        }
        if let Some(broker) = &options.ui_broker {
            loom_host = loom_host.with_ui_broker(Arc::clone(broker));
        }
        let workspace_trusted = options.workspace_trusted;
        let plan = discover(
            &workspace,
            config_dir.as_deref(),
            &options.package_dirs,
            &host_capabilities,
            workspace_trusted,
        );
        let fingerprint = fingerprint(&fingerprint_files(
            &workspace,
            config_dir.as_deref(),
            &options.package_dirs,
            workspace_trusted,
        ));
        let built = build_generation(
            &loom_host,
            &workspace,
            config_dir.as_deref(),
            plan,
            options.callback_timeout,
        );
        let snapshot = Arc::clone(&built.snapshot);
        let set = Arc::new(ExtensionSet {
            snapshot: built.snapshot,
            actor: built.actor,
            metadata: built.metadata,
            load_errors: built.load_errors,
        });
        let _ =
            futures::executor::block_on(snapshot.run_session_start(SessionStartReason::Initial));
        Self {
            workspace,
            config_dir,
            workspace_trusted,
            callback_timeout: options.callback_timeout,
            loom_host,
            state: RwLock::new(HostState {
                current: set,
                fingerprint,
                package_dirs: options.package_dirs,
                host_capabilities,
            }),
        }
    }

    pub fn current(&self) -> Arc<ExtensionSet> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current
            .clone()
    }

    pub fn host_capabilities(&self) -> HostCapabilities {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .host_capabilities
            .clone()
    }

    /// Dispatches `session_start` lifecycle events to the current generation.
    pub fn session_start(&self, reason: SessionStartReason) -> Result<(), LoomError> {
        let snapshot = self.current().snapshot();
        futures::executor::block_on(snapshot.run_session_start(reason))
    }

    /// Dispatches `session_shutdown` lifecycle events to the current generation.
    pub fn session_shutdown(&self, reason: SessionShutdownReason) -> Result<(), LoomError> {
        let snapshot = self.current().snapshot();
        futures::executor::block_on(snapshot.run_session_shutdown(reason))
    }

    /// Rebuilds and swaps the extension set only when script or resource files
    /// changed.
    pub fn reload_if_changed(&self) -> bool {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let package_dirs = state.package_dirs.clone();
        let host_capabilities = state.host_capabilities.clone();
        let plan = discover(
            &self.workspace,
            self.config_dir.as_deref(),
            &package_dirs,
            &host_capabilities,
            self.workspace_trusted,
        );
        let fingerprint = fingerprint(&fingerprint_files(
            &self.workspace,
            self.config_dir.as_deref(),
            &package_dirs,
            self.workspace_trusted,
        ));
        if state.fingerprint == fingerprint {
            return false;
        }
        self.swap_locked(
            &mut state,
            plan,
            fingerprint,
            package_dirs,
            host_capabilities,
        );
        true
    }

    /// Unconditionally builds a fresh extension set and swaps it in.
    pub fn reload(&self) -> Arc<ExtensionSet> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let package_dirs = state.package_dirs.clone();
        let host_capabilities = state.host_capabilities.clone();
        let plan = discover(
            &self.workspace,
            self.config_dir.as_deref(),
            &package_dirs,
            &host_capabilities,
            self.workspace_trusted,
        );
        let fingerprint = fingerprint(&fingerprint_files(
            &self.workspace,
            self.config_dir.as_deref(),
            &package_dirs,
            self.workspace_trusted,
        ));
        self.swap_locked(
            &mut state,
            plan,
            fingerprint,
            package_dirs,
            host_capabilities,
        )
    }

    /// Rebuilds the host for a changed installed package set while preserving
    /// the documented reload lifecycle: the outgoing generation receives
    /// `session_shutdown(reload)` while still current, the new generation is
    /// built and published with the new package directories and host
    /// capabilities, and finally receives `session_start(reload)`.
    pub fn reload_with_package_dirs(
        &self,
        package_dirs: Vec<PathBuf>,
        host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSet> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let host_capabilities =
            host_capabilities.unwrap_or_else(|| state.host_capabilities.clone());
        let plan = discover(
            &self.workspace,
            self.config_dir.as_deref(),
            &package_dirs,
            &host_capabilities,
            self.workspace_trusted,
        );
        let fingerprint = fingerprint(&fingerprint_files(
            &self.workspace,
            self.config_dir.as_deref(),
            &package_dirs,
            self.workspace_trusted,
        ));
        self.swap_locked(
            &mut state,
            plan,
            fingerprint,
            package_dirs,
            host_capabilities,
        )
    }

    fn swap_locked(
        &self,
        state: &mut HostState,
        plan: Vec<LoadPlanItem>,
        fingerprint: Fingerprint,
        package_dirs: Vec<PathBuf>,
        host_capabilities: HostCapabilities,
    ) -> Arc<ExtensionSet> {
        // Shut down the outgoing generation while it is still current so its
        // handlers may append session entries.
        let old_snapshot = Arc::clone(&state.current.snapshot);
        let _ = futures::executor::block_on(
            old_snapshot.run_session_shutdown(SessionShutdownReason::Reload),
        );
        // Capability changes for a new package set apply only to the incoming
        // generation, after the outgoing generation finished shutting down.
        self.loom_host
            .set_host_capabilities(host_capabilities.clone());
        let built = build_generation(
            &self.loom_host,
            &self.workspace,
            self.config_dir.as_deref(),
            plan,
            self.callback_timeout,
        );
        let snapshot = Arc::clone(&built.snapshot);
        let set = Arc::new(ExtensionSet {
            snapshot: built.snapshot,
            actor: built.actor,
            metadata: built.metadata,
            load_errors: built.load_errors,
        });
        let _ = futures::executor::block_on(snapshot.run_session_start(SessionStartReason::Reload));
        state.current = Arc::clone(&set);
        state.fingerprint = fingerprint;
        state.package_dirs = package_dirs;
        state.host_capabilities = host_capabilities;
        set
    }
}

impl Drop for ExtensionHost {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = self.session_shutdown(SessionShutdownReason::Shutdown);
        }
    }
}
