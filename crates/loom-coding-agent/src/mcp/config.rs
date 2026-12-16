//! `mcp.json` loading/editing and the file-backed OAuth token store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use loom_core::LoomError;
use loom_mcp::{OAuthToken, OAuthTokenStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

const AUTH_FILE_NAME: &str = "mcp-auth.json";

fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::config(message)
}

/// One server entry from `mcp.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
}

impl McpServerConfig {
    pub fn command(
        command: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            command: Some(command.into()),
            args: args.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    pub fn url(url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            ..Self::default()
        }
    }
}

/// Effective MCP configuration after merging the user and project layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpSettings {
    pub servers: BTreeMap<String, McpServerConfig>,
}

pub fn user_mcp_config_path(user_config_dir: &Path) -> PathBuf {
    user_config_dir.join("mcp.json")
}

pub fn project_mcp_config_path(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("mcp.json")
}

fn has_non_empty(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|text| !text.trim().is_empty())
}

/// Validate one server entry: exactly one of `command` or `url` must be set.
pub fn validate_server_config(
    path: &Path,
    name: &str,
    config: &McpServerConfig,
) -> Result<(), LoomError> {
    match (has_non_empty(&config.command), has_non_empty(&config.url)) {
        (false, false) => Err(config_error(format!(
            "MCP server `{name}` in `{}` must define either `command` or `url`",
            path.display()
        ))),
        (true, true) => Err(config_error(format!(
            "MCP server `{name}` in `{}` must define only one of `command` or `url`",
            path.display()
        ))),
        _ => Ok(()),
    }
}

/// Load one `mcp.json` file. Missing files return `Ok(None)`.
pub fn load_mcp_file(path: &Path) -> Result<Option<McpSettings>, LoomError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(config_error(format!(
                "failed to read MCP config `{}`: {error}",
                path.display()
            )));
        }
    };
    let root: Value = serde_json::from_str(&contents).map_err(|error| {
        config_error(format!(
            "failed to parse MCP config `{}`: {error}",
            path.display()
        ))
    })?;
    let object = root.as_object().ok_or_else(|| {
        config_error(format!(
            "invalid MCP config `{}`: expected a JSON object",
            path.display()
        ))
    })?;
    let servers_value = match object.get("mcpServers") {
        None | Some(Value::Null) => return Ok(Some(McpSettings::default())),
        Some(value) => value,
    };
    let servers_object = servers_value.as_object().ok_or_else(|| {
        config_error(format!(
            "invalid MCP config `{}`: `mcpServers` must be an object",
            path.display()
        ))
    })?;
    let mut servers = BTreeMap::new();
    for (name, value) in servers_object {
        let config: McpServerConfig = serde_json::from_value(value.clone()).map_err(|error| {
            config_error(format!(
                "invalid MCP server `{name}` in `{}`: {error}",
                path.display()
            ))
        })?;
        validate_server_config(path, name, &config)?;
        servers.insert(name.clone(), config);
    }
    Ok(Some(McpSettings { servers }))
}

/// Load effective MCP settings: the user file always, and the project file
/// only when `trust_project` is true. Project entries replace user entries
/// with the same name.
pub fn load_mcp_config(
    workspace: &Path,
    user_config_dir: &Path,
    trust_project: bool,
) -> Result<McpSettings, LoomError> {
    let mut settings = load_mcp_file(&user_mcp_config_path(user_config_dir))?.unwrap_or_default();
    if trust_project && let Some(project) = load_mcp_file(&project_mcp_config_path(workspace))? {
        for (name, config) in project.servers {
            settings.servers.insert(name, config);
        }
    }
    Ok(settings)
}

fn load_document(path: &Path) -> Result<Map<String, Value>, LoomError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => {
            return Err(config_error(format!(
                "failed to read MCP config `{}`: {error}",
                path.display()
            )));
        }
    };
    let value: Value = serde_json::from_str(&contents).map_err(|error| {
        config_error(format!(
            "failed to parse MCP config `{}`: {error}",
            path.display()
        ))
    })?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(config_error(format!(
            "invalid MCP config `{}`: expected a JSON object",
            path.display()
        ))),
    }
}

fn servers_object_mut<'a>(
    document: &'a mut Map<String, Value>,
    path: &Path,
) -> Result<&'a mut Map<String, Value>, LoomError> {
    let entry = document
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if entry.is_null() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().ok_or_else(|| {
        config_error(format!(
            "invalid MCP config `{}`: `mcpServers` must be an object",
            path.display()
        ))
    })
}

fn write_document(path: &Path, document: &Map<String, Value>) -> Result<(), LoomError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| {
        config_error(format!(
            "failed to create MCP config directory `{}`: {error}",
            parent.display()
        ))
    })?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mcp.json");
    let temp = parent.join(format!(".{file_name}.tmp-{}", Uuid::new_v4()));
    let mut contents = serde_json::to_string_pretty(&Value::Object(document.clone()))
        .map_err(|error| config_error(format!("failed to serialize MCP config: {error}")))?;
    contents.push('\n');
    std::fs::write(&temp, contents).map_err(|error| {
        config_error(format!(
            "failed to write MCP config temp file `{}`: {error}",
            temp.display()
        ))
    })?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(config_error(format!(
            "failed to write MCP config `{}`: {error}",
            path.display()
        )));
    }
    Ok(())
}

/// Add or replace one server in the user `mcp.json`. Returns true when an
/// existing entry was replaced.
pub fn add_user_server(
    path: &Path,
    name: &str,
    config: &McpServerConfig,
) -> Result<bool, LoomError> {
    if name.trim().is_empty() {
        return Err(config_error("MCP server name must not be empty"));
    }
    validate_server_config(path, name, config)?;
    let mut document = load_document(path)?;
    let replaced = {
        let servers = servers_object_mut(&mut document, path)?;
        let replaced = servers.contains_key(name);
        let value = serde_json::to_value(config)
            .map_err(|error| config_error(format!("failed to serialize MCP server: {error}")))?;
        servers.insert(name.to_string(), value);
        replaced
    };
    write_document(path, &document)?;
    Ok(replaced)
}

/// Remove one server from the user `mcp.json`. Returns true when it existed.
pub fn remove_user_server(path: &Path, name: &str) -> Result<bool, LoomError> {
    if !path.exists() {
        return Ok(false);
    }
    let mut document = load_document(path)?;
    let existed = {
        let servers = servers_object_mut(&mut document, path)?;
        servers.remove(name).is_some()
    };
    if existed {
        write_document(path, &document)?;
    }
    Ok(existed)
}

/// Set or clear `disabled` on a user `mcp.json` entry. When the server is not
/// yet in the user file, `fallback` (for example the effective project entry)
/// is copied into the user file so the toggle can take effect; returns true
/// when a new user entry was created.
pub fn set_user_server_disabled(
    path: &Path,
    name: &str,
    disabled: bool,
    fallback: Option<&McpServerConfig>,
) -> Result<bool, LoomError> {
    let mut document = load_document(path)?;
    let created = {
        let servers = servers_object_mut(&mut document, path)?;
        if let Some(entry) = servers.get_mut(name) {
            let object = entry.as_object_mut().ok_or_else(|| {
                config_error(format!(
                    "invalid MCP server `{name}` in `{}`: expected an object",
                    path.display()
                ))
            })?;
            if disabled {
                object.insert("disabled".to_string(), Value::Bool(true));
            } else {
                object.remove("disabled");
            }
            false
        } else {
            let Some(fallback) = fallback else {
                return Err(config_error(format!("unknown MCP server: {name}")));
            };
            let mut config = fallback.clone();
            config.disabled = disabled;
            validate_server_config(path, name, &config)?;
            let value = serde_json::to_value(&config).map_err(|error| {
                config_error(format!("failed to serialize MCP server: {error}"))
            })?;
            servers.insert(name.to_string(), value);
            true
        }
    };
    write_document(path, &document)?;
    Ok(created)
}

/// File-backed OAuth token store at `<config_dir>/mcp-auth.json`.
pub struct FileOAuthTokenStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileOAuthTokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn for_config_dir(config_dir: &Path) -> Self {
        Self::new(config_dir.join(AUTH_FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_tokens(&self) -> Result<BTreeMap<String, OAuthToken>, LoomError> {
        let document = load_document(&self.path)?;
        let mut tokens = BTreeMap::new();
        for (server, value) in document {
            let token: OAuthToken = serde_json::from_value(value).map_err(|error| {
                config_error(format!(
                    "invalid MCP auth token for `{server}` in `{}`: {error}",
                    self.path.display()
                ))
            })?;
            tokens.insert(server, token);
        }
        Ok(tokens)
    }

    fn write_tokens(&self, tokens: &BTreeMap<String, OAuthToken>) -> Result<(), LoomError> {
        let mut document = Map::new();
        for (server, token) in tokens {
            let value = serde_json::to_value(token)
                .map_err(|error| config_error(format!("failed to serialize MCP token: {error}")))?;
            document.insert(server.clone(), value);
        }
        write_document(&self.path, &document)
    }
}

impl OAuthTokenStore for FileOAuthTokenStore {
    fn load(&self, server: &str) -> Option<OAuthToken> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.read_tokens().ok()?.get(server).cloned()
    }

    fn save(&self, server: &str, token: &OAuthToken) -> Result<(), LoomError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut tokens = self.read_tokens()?;
        tokens.insert(server.to_string(), token.clone());
        self.write_tokens(&tokens)
    }

    fn clear(&self, server: &str) -> Result<(), LoomError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut tokens = self.read_tokens()?;
        if tokens.remove(server).is_some() {
            self.write_tokens(&tokens)?;
        }
        Ok(())
    }
}
