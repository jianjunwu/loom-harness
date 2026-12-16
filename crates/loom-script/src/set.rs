//! Immutable snapshot of loaded extensions and the shared Lua runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::{Hook, LoomError, ModelProvider, Tool};
use mlua::{Lua, Value};

use crate::convert::lua_to_json;
use crate::hook::LuaHook;
use crate::provider::LuaProvider;
use crate::registrations::{
    CommandRegistration, HookRegistration, ProviderRegistration, ToolRegistration,
};
use crate::runtime::{LuaRuntime, callback, command_ctx_table};
use crate::tool::LuaTool;
use crate::{ExtensionCommandInfo, ExtensionError};

pub struct ExtensionSet {
    pub(crate) runtime: Arc<LuaRuntime>,
    pub(crate) workspace: PathBuf,
    pub(crate) config_dir: Option<PathBuf>,
    pub(crate) tools: Vec<ToolRegistration>,
    pub(crate) hooks: Vec<HookRegistration>,
    pub(crate) commands: Vec<CommandRegistration>,
    pub(crate) providers: Vec<ProviderRegistration>,
    pub(crate) load_errors: Vec<ExtensionError>,
    pub(crate) generation: u64,
}

async fn invoke_command(
    lua: &Lua,
    reg: &CommandRegistration,
    workspace: &Path,
    config_dir: Option<&Path>,
    args: &str,
) -> mlua::Result<Value> {
    let func = callback(lua, &reg.callback_key)?;
    let ctx = command_ctx_table(lua, workspace, config_dir)?;
    func.call_async::<Value>((args.to_string(), ctx)).await
}

fn command_output(value: Value) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s.to_string_lossy()),
        Value::Nil => Ok(String::new()),
        other => {
            let json = lua_to_json(other)?;
            serde_json::to_string(&json).map_err(|e| e.to_string())
        }
    }
}

impl ExtensionSet {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools
            .iter()
            .map(|reg| {
                Arc::new(LuaTool {
                    runtime: Arc::clone(&self.runtime),
                    name: reg.name.clone(),
                    description: reg.description.clone(),
                    parameters: reg.parameters.clone(),
                    callback_key: reg.callback_key.clone(),
                    workspace: self.workspace.clone(),
                    config_dir: self.config_dir.clone(),
                }) as Arc<dyn Tool>
            })
            .collect()
    }

    pub fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        if self.hooks.is_empty() {
            return Vec::new();
        }
        vec![Arc::new(LuaHook {
            runtime: Arc::clone(&self.runtime),
            hooks: self.hooks.clone(),
        }) as Arc<dyn Hook>]
    }

    pub fn commands(&self) -> Vec<ExtensionCommandInfo> {
        self.commands
            .iter()
            .map(|reg| ExtensionCommandInfo {
                name: reg.name.clone(),
                description: reg.description.clone(),
            })
            .collect()
    }

    pub async fn run_command(&self, name: &str, args: &str) -> Result<Option<String>, LoomError> {
        let Some(reg) = self.commands.iter().find(|reg| reg.name == name) else {
            return Ok(None);
        };
        let source = format!("command:{}", reg.name);
        let guard = self.runtime.lua.lock().await;
        let result = invoke_command(
            &guard,
            reg,
            &self.workspace,
            self.config_dir.as_deref(),
            args,
        )
        .await;
        match result {
            Ok(value) => match command_output(value) {
                Ok(output) => Ok(Some(output)),
                Err(message) => {
                    self.runtime.record_error(&source, message.clone());
                    Err(LoomError::tool(format!(
                        "extension command `{name}` failed: {message}"
                    )))
                }
            },
            Err(e) => {
                let message = e.to_string();
                self.runtime.record_error(&source, message.clone());
                Err(LoomError::tool(format!(
                    "extension command `{name}` failed: {message}"
                )))
            }
        }
    }

    pub fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        self.providers
            .iter()
            .map(|reg| {
                (
                    reg.name.clone(),
                    Arc::new(LuaProvider {
                        runtime: Arc::clone(&self.runtime),
                        name: reg.name.clone(),
                        callback_key: reg.callback_key.clone(),
                    }) as Arc<dyn ModelProvider>,
                )
            })
            .collect()
    }

    pub fn load_errors(&self) -> Vec<ExtensionError> {
        self.load_errors.clone()
    }

    pub fn take_runtime_errors(&self) -> Vec<ExtensionError> {
        self.runtime.take_errors()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
            && self.hooks.is_empty()
            && self.commands.is_empty()
            && self.providers.is_empty()
    }
}
