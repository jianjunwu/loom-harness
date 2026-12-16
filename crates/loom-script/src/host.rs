//! Extension host: options, loading, script discovery, and reload fingerprints.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use loom_core::LoomError;
use mlua::Lua;

use crate::manifest::{LoadPlanItem, discover, fingerprint_files};
use crate::registrations::{Registrations, setup_lua};
use crate::runtime::LuaRuntime;
use crate::{ExtensionError, ExtensionSet};

/// Sink for entries appended from Lua via `loom.append_entry`.
pub trait EntrySink: Send + Sync {
    fn append_entry(&self, namespace: &str, data: serde_json::Value) -> Result<String, LoomError>;
}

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

    /// `requirement` must be `category:value` with category `mode`, `skill`,
    /// `feature`, or `tool`; malformed requirements are never satisfied.
    pub fn supports(&self, requirement: &str) -> bool {
        let Some((category, value)) = requirement.split_once(':') else {
            return false;
        };
        if category.is_empty() || value.is_empty() {
            return false;
        }
        let list = match category {
            "mode" => &self.modes,
            "skill" => &self.skills,
            "feature" => &self.features,
            "tool" => &self.tools,
            _ => return false,
        };
        list.iter().any(|entry| entry == value)
    }
}

/// Host configuration shared across loads and reloads of an extension host.
#[derive(Clone, Default)]
pub struct ExtensionOptions {
    pub entry_sink: Option<Arc<dyn EntrySink>>,
    pub capabilities: ExtensionCapabilities,
}

impl ExtensionOptions {
    pub fn with_entry_sink(mut self, sink: Arc<dyn EntrySink>) -> Self {
        self.entry_sink = Some(sink);
        self
    }

    pub fn with_capabilities(mut self, capabilities: ExtensionCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }
}

/// Returns `$HOME/.config/loom`, or `None` when `HOME` is unset or empty.
pub fn default_config_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config").join("loom"))
}

/// Script directories in load order: user config extensions, then workspace
/// `.loom/extensions`. Missing directories are skipped while loading.
pub fn extension_dirs(workspace: &Path, config_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config_dir) = config_dir {
        dirs.push(config_dir.join("extensions"));
    }
    dirs.push(workspace.join(".loom").join("extensions"));
    dirs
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

fn build_set(
    workspace: &Path,
    config_dir: Option<&Path>,
    options: &ExtensionOptions,
    generation: u64,
    current_generation: &Arc<AtomicU64>,
    plan: &[LoadPlanItem],
) -> ExtensionSet {
    let lua = Lua::new();
    let registrations = Arc::new(Mutex::new(Registrations::default()));
    let accepting = Arc::new(AtomicBool::new(true));
    let mut load_errors = Vec::new();

    if let Err(error) = setup_lua(
        &lua,
        &registrations,
        &accepting,
        options.entry_sink.clone(),
        generation,
        current_generation,
    ) {
        load_errors.push(ExtensionError {
            source: "loom".to_string(),
            message: format!("failed to initialize scripting runtime: {error}"),
        });
    } else {
        for item in plan {
            let path = match item {
                LoadPlanItem::Error(error) => {
                    load_errors.push(error.clone());
                    continue;
                }
                LoadPlanItem::Script(path) => path,
            };
            let source = path.to_string_lossy().into_owned();
            let script = match std::fs::read_to_string(path) {
                Ok(script) => script,
                Err(error) => {
                    load_errors.push(ExtensionError {
                        source,
                        message: format!("failed to read script: {error}"),
                    });
                    continue;
                }
            };
            let chunk_name = format!("@{source}");
            if let Err(error) = lua.load(&script).set_name(chunk_name).exec() {
                load_errors.push(ExtensionError {
                    source,
                    message: error.to_string(),
                });
            }
        }
    }

    accepting.store(false, Ordering::SeqCst);
    let regs = registrations
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let runtime = Arc::new(LuaRuntime::new(lua));

    ExtensionSet {
        runtime,
        workspace: workspace.to_path_buf(),
        config_dir: config_dir.map(Path::to_path_buf),
        tools: regs.tools,
        hooks: regs.hooks,
        commands: regs.commands,
        providers: regs.providers,
        load_errors,
        generation,
    }
}

struct HostState {
    current: Arc<ExtensionSet>,
    fingerprint: Fingerprint,
}

/// Owns the current [`ExtensionSet`] and reloads scripts when files change.
pub struct ExtensionHost {
    workspace: PathBuf,
    config_dir: Option<PathBuf>,
    options: ExtensionOptions,
    current_generation: Arc<AtomicU64>,
    state: RwLock<HostState>,
}

impl ExtensionHost {
    /// Loads all `*.lua` scripts now, later directories overriding earlier ones.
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
        let current_generation = Arc::new(AtomicU64::new(1));
        let plan = discover(&workspace, config_dir.as_deref(), &options.capabilities);
        let fingerprint = fingerprint(&fingerprint_files(&workspace, config_dir.as_deref()));
        let set = Arc::new(build_set(
            &workspace,
            config_dir.as_deref(),
            &options,
            1,
            &current_generation,
            &plan,
        ));
        Self {
            workspace,
            config_dir,
            options,
            current_generation,
            state: RwLock::new(HostState {
                current: set,
                fingerprint,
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

    /// Rebuilds and swaps the extension set only when script files or contents changed.
    pub fn reload_if_changed(&self) -> bool {
        let plan = discover(
            &self.workspace,
            self.config_dir.as_deref(),
            &self.options.capabilities,
        );
        let fingerprint = fingerprint(&fingerprint_files(
            &self.workspace,
            self.config_dir.as_deref(),
        ));
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.fingerprint == fingerprint {
            return false;
        }
        Self::swap_locked(
            &mut state,
            &self.workspace,
            self.config_dir.as_deref(),
            &self.options,
            &self.current_generation,
            plan,
            fingerprint,
        );
        true
    }

    /// Unconditionally builds a fresh extension set and swaps it in.
    pub fn reload(&self) -> Arc<ExtensionSet> {
        let plan = discover(
            &self.workspace,
            self.config_dir.as_deref(),
            &self.options.capabilities,
        );
        let fingerprint = fingerprint(&fingerprint_files(
            &self.workspace,
            self.config_dir.as_deref(),
        ));
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        Self::swap_locked(
            &mut state,
            &self.workspace,
            self.config_dir.as_deref(),
            &self.options,
            &self.current_generation,
            plan,
            fingerprint,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn swap_locked(
        state: &mut HostState,
        workspace: &Path,
        config_dir: Option<&Path>,
        options: &ExtensionOptions,
        current_generation: &Arc<AtomicU64>,
        plan: Vec<LoadPlanItem>,
        fingerprint: Fingerprint,
    ) -> Arc<ExtensionSet> {
        let generation = state.current.generation() + 1;
        // Publish the in-progress generation before executing scripts so
        // load-time `loom.append_entry` calls pass the stale-generation guard
        // while older generations are rejected during the rebuild.
        current_generation.store(generation, Ordering::SeqCst);
        let set = Arc::new(build_set(
            workspace,
            config_dir,
            options,
            generation,
            current_generation,
            &plan,
        ));
        state.current = Arc::clone(&set);
        state.fingerprint = fingerprint;
        set
    }
}
