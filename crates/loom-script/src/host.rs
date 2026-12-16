//! Extension host: loading, script discovery, and reload fingerprints.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use mlua::Lua;

use crate::registrations::{Registrations, setup_lua};
use crate::runtime::LuaRuntime;
use crate::{ExtensionError, ExtensionSet};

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

fn script_files(workspace: &Path, config_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in extension_dirs(workspace, config_dir) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut in_dir = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_lua = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".lua"));
            if !is_lua {
                continue;
            }
            if std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
                in_dir.push(path);
            }
        }
        in_dir.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        files.extend(in_dir);
    }
    files
}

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
    generation: u64,
    files: &[PathBuf],
) -> ExtensionSet {
    let lua = Lua::new();
    let registrations = Arc::new(Mutex::new(Registrations::default()));
    let accepting = Arc::new(AtomicBool::new(true));
    let mut load_errors = Vec::new();

    if let Err(error) = setup_lua(&lua, &registrations, &accepting) {
        load_errors.push(ExtensionError {
            source: "loom".to_string(),
            message: format!("failed to initialize scripting runtime: {error}"),
        });
    } else {
        for path in files {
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
    state: RwLock<HostState>,
}

impl ExtensionHost {
    /// Loads all `*.lua` scripts now, later directories overriding earlier ones.
    pub fn load(workspace: impl Into<PathBuf>, config_dir: Option<PathBuf>) -> Self {
        let workspace = workspace.into();
        let files = script_files(&workspace, config_dir.as_deref());
        let fingerprint = fingerprint(&files);
        let set = Arc::new(build_set(&workspace, config_dir.as_deref(), 1, &files));
        Self {
            workspace,
            config_dir,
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
        let files = script_files(&self.workspace, self.config_dir.as_deref());
        let fingerprint = fingerprint(&files);
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.fingerprint == fingerprint {
            return false;
        }
        Self::swap_locked(
            &mut state,
            &self.workspace,
            self.config_dir.as_deref(),
            files,
            fingerprint,
        );
        true
    }

    /// Unconditionally builds a fresh extension set and swaps it in.
    pub fn reload(&self) -> Arc<ExtensionSet> {
        let files = script_files(&self.workspace, self.config_dir.as_deref());
        let fingerprint = fingerprint(&files);
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        Self::swap_locked(
            &mut state,
            &self.workspace,
            self.config_dir.as_deref(),
            files,
            fingerprint,
        )
    }

    fn swap_locked(
        state: &mut HostState,
        workspace: &Path,
        config_dir: Option<&Path>,
        files: Vec<PathBuf>,
        fingerprint: Fingerprint,
    ) -> Arc<ExtensionSet> {
        let generation = state.current.generation() + 1;
        let set = Arc::new(build_set(workspace, config_dir, generation, &files));
        state.current = Arc::clone(&set);
        state.fingerprint = fingerprint;
        set
    }
}
