//! MCP server configuration, connection management, and `/mcp` commands.
//!
//! User servers live in `<config_dir(workspace)>/mcp.json` and project servers
//! in `<workspace>/.loom/mcp.json` (only when `trust_project` is enabled).
//! Project entries replace user entries with the same name. The effective
//! `disabled` flag skips connecting that server. Tools are exposed as
//! `mcp__<server>__<tool>` so servers with identical tool names never collide;
//! the one exception is the synthetic resource tool `mcp__<server>__read_resource`,
//! which shares a namespace with a remote tool of the same name on the same
//! server.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{
    ExecutionMode, LoomError, Tool, ToolContext, ToolGroup, ToolResult, parse_tool_args,
};
use loom_mcp::{
    HttpConfig, McpClient, McpResource, McpToolAdapter, OAuthToken, OAuthTokenStore, StdioConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Upper bound for connecting one MCP server and listing its tools/resources.
pub const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const AUTH_FILE_NAME: &str = "mcp-auth.json";
const RESOURCE_PREVIEW_RESOURCES: usize = 20;
const RESOURCE_PREVIEW_CHARS: usize = 4000;

fn is_false(value: &bool) -> bool {
    !*value
}

fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::config(message)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...");
    out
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

#[derive(Deserialize)]
struct ReadResourceArgs {
    uri: String,
}

struct McpResourceTool {
    client: Arc<McpClient>,
    name: String,
    description: String,
}

#[async_trait]
impl Tool for McpResourceTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "uri": {"type": "string"}
            },
            "required": ["uri"]
        })
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.client.request_timeout())
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args: ReadResourceArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(error) => return error,
        };
        match self.client.read_resource(&args.uri).await {
            Ok(content) => ToolResult {
                content,
                is_error: false,
                error: None,
            },
            Err(error) => ToolResult::with_error(error.clone(), format!("mcp tool error: {error}")),
        }
    }
}

fn resource_tool_description(server: &str, resources: &[McpResource]) -> String {
    let mut lines = vec![format!(
        "Read a resource from MCP server `{server}` by passing its `uri`."
    )];
    if resources.is_empty() {
        lines.push("This server reports no resources.".to_string());
    } else {
        lines.push("Available resources:".to_string());
        for resource in resources.iter().take(RESOURCE_PREVIEW_RESOURCES) {
            let mut line = format!("- {}", truncate_chars(&resource.uri, 200));
            if let Some(name) = &resource.name {
                line.push_str(&format!(" ({})", truncate_chars(name, 100)));
            }
            if let Some(description) = &resource.description {
                line.push_str(&format!(": {}", truncate_chars(description, 160)));
            }
            lines.push(line);
        }
        if resources.len() > RESOURCE_PREVIEW_RESOURCES {
            lines.push(format!(
                "... and {} more resources",
                resources.len() - RESOURCE_PREVIEW_RESOURCES
            ));
        }
    }
    truncate_chars(&lines.join("\n"), RESOURCE_PREVIEW_CHARS)
}

async fn connect_client(
    name: &str,
    config: &McpServerConfig,
    config_dir: &Path,
) -> Result<McpClient, LoomError> {
    if let Some(url) = config
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        let mut http = HttpConfig::new(url);
        for (key, value) in &config.headers {
            http = http.with_header(key, value);
        }
        let store: Arc<dyn OAuthTokenStore> =
            Arc::new(FileOAuthTokenStore::for_config_dir(config_dir));
        http = http.with_oauth(store, name);
        McpClient::connect_http(http).await
    } else if let Some(command) = config
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    {
        let mut stdio = StdioConfig::new(command, config.args.clone());
        for (key, value) in &config.env {
            stdio = stdio.env(key, value);
        }
        McpClient::connect_stdio(stdio).await
    } else {
        Err(config_error(format!(
            "MCP server `{name}` has neither `command` nor `url`"
        )))
    }
}

struct ServerSetup {
    client: Arc<McpClient>,
    tools: Vec<Arc<dyn Tool>>,
    tool_count: usize,
    resource_count: usize,
    group: ToolGroup,
}

async fn connect_server_inner(
    name: &str,
    config: &McpServerConfig,
    config_dir: &Path,
) -> Result<ServerSetup, LoomError> {
    let client = Arc::new(connect_client(name, config, config_dir).await?);
    let discovered = client.list_tools().await?;
    let tool_count = discovered.len();
    let prefix = format!("mcp__{name}__");
    let mut tools: Vec<Arc<dyn Tool>> = discovered
        .into_iter()
        .map(|tool| {
            Arc::new(McpToolAdapter::new(client.clone(), tool).with_name_prefix(&prefix))
                as Arc<dyn Tool>
        })
        .collect();
    let mut member_names: Vec<String> = tools.iter().map(|tool| tool.name().to_string()).collect();
    // A server without resource support rejects `resources/list`; that is not a
    // connection failure and simply omits the resource tool.
    let (resource_count, resource_tool) = match client.list_resources().await {
        Ok(resources) => {
            let count = resources.len();
            let description = resource_tool_description(name, &resources);
            let tool: Arc<dyn Tool> = Arc::new(McpResourceTool {
                client: client.clone(),
                name: format!("mcp__{name}__read_resource"),
                description,
            });
            (count, Some(tool))
        }
        Err(_) => (0, None),
    };
    if let Some(tool) = resource_tool {
        member_names.push(tool.name().to_string());
        tools.push(tool);
    }
    let group = ToolGroup::new(
        format!("mcp:{name}"),
        format!("Tools and resources from MCP server {name}"),
        member_names,
        false,
    );
    Ok(ServerSetup {
        client,
        tools,
        tool_count,
        resource_count,
        group,
    })
}

async fn connect_server(
    name: &str,
    config: &McpServerConfig,
    config_dir: &Path,
    timeout: Duration,
) -> Result<ServerSetup, LoomError> {
    match tokio::time::timeout(timeout, connect_server_inner(name, config, config_dir)).await {
        Ok(result) => result,
        Err(_) => Err(LoomError::new(
            ErrorKind::Timeout,
            format!(
                "MCP server `{name}` connection timed out after {}ms",
                timeout.as_millis()
            ),
        )
        .with_phase(ErrorPhase::Transport)),
    }
}

async fn guarded_connect(
    name: String,
    config: McpServerConfig,
    config_dir: PathBuf,
    timeout: Duration,
) -> Result<ServerSetup, LoomError> {
    let guard = std::panic::AssertUnwindSafe(connect_server(&name, &config, &config_dir, timeout));
    match guard.catch_unwind().await {
        Ok(result) => result,
        Err(_) => Err(LoomError::new(
            ErrorKind::Internal,
            format!("MCP server `{name}` connection panicked"),
        )),
    }
}

/// Connection state for one configured server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerState {
    Pending,
    Connected { tools: usize, resources: usize },
    Failed { error: String },
}

/// Status row rendered by `/mcp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub disabled: bool,
    pub state: McpServerState,
}

/// Outcome of one `/mcp` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCommandOutcome {
    pub output: String,
    /// True when the session's tool list/groups should be rebuilt.
    pub changed: bool,
}

impl McpManager {
    /// Render server statuses as lines. An empty configuration points at the
    /// user `mcp.json` path so the hint is actionable.
    pub fn status_text(&self) -> String {
        format_statuses(&self.statuses(), &self.user_config_path())
    }
}

/// Render status rows; shared with the `/mcp` handler.
pub fn format_statuses(statuses: &[McpServerStatus], config_path: &Path) -> String {
    if statuses.is_empty() {
        return format!(
            "no MCP servers configured; add servers under `mcpServers` in {}",
            config_path.display()
        );
    }
    statuses
        .iter()
        .map(|status| {
            if status.disabled {
                return format!("{}: disabled", status.name);
            }
            match &status.state {
                McpServerState::Pending => format!("{}: connecting", status.name),
                McpServerState::Connected { tools, resources } => {
                    format!(
                        "{}: connected (tools: {tools}, resources: {resources})",
                        status.name
                    )
                }
                McpServerState::Failed { error } => format!("{}: failed: {error}", status.name),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Owns MCP settings and per-server connections for one coding session.
pub struct McpManager {
    workspace: PathBuf,
    user_config_dir: PathBuf,
    trust_project: bool,
    connect_timeout: Duration,
    settings: McpSettings,
    state: BTreeMap<String, McpServerState>,
    pending: BTreeMap<String, JoinHandle<Result<ServerSetup, LoomError>>>,
    clients: BTreeMap<String, Arc<McpClient>>,
    tools: Vec<Arc<dyn Tool>>,
    groups: Vec<ToolGroup>,
}

impl McpManager {
    pub fn new(
        workspace: impl Into<PathBuf>,
        user_config_dir: impl Into<PathBuf>,
        trust_project: bool,
    ) -> Result<Self, LoomError> {
        Self::new_with_timeout(
            workspace,
            user_config_dir,
            trust_project,
            MCP_CONNECT_TIMEOUT,
        )
    }

    pub fn new_with_timeout(
        workspace: impl Into<PathBuf>,
        user_config_dir: impl Into<PathBuf>,
        trust_project: bool,
        connect_timeout: Duration,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let user_config_dir = user_config_dir.into();
        let settings = load_mcp_config(&workspace, &user_config_dir, trust_project)?;
        let mut manager = Self {
            workspace,
            user_config_dir,
            trust_project,
            connect_timeout,
            settings: McpSettings::default(),
            state: BTreeMap::new(),
            pending: BTreeMap::new(),
            clients: BTreeMap::new(),
            tools: Vec::new(),
            groups: Vec::new(),
        };
        manager.replace_settings(settings);
        Ok(manager)
    }

    fn abort_pending(&mut self) {
        for (_, handle) in std::mem::take(&mut self.pending) {
            handle.abort();
        }
    }

    fn replace_settings(&mut self, settings: McpSettings) {
        self.abort_pending();
        self.settings = settings;
        self.state.clear();
        self.clients.clear();
        self.tools.clear();
        self.groups.clear();
        for name in self.settings.servers.keys() {
            self.state.insert(name.clone(), McpServerState::Pending);
        }
        self.start_background();
    }

    /// Update the user config directory (used by embedded hosts and tests) and
    /// reload the settings from disk.
    pub fn set_user_config_dir(&mut self, dir: PathBuf) -> Result<(), LoomError> {
        let settings = load_mcp_config(&self.workspace, &dir, self.trust_project)?;
        self.user_config_dir = dir;
        self.replace_settings(settings);
        Ok(())
    }

    pub fn user_config_path(&self) -> PathBuf {
        user_mcp_config_path(&self.user_config_dir)
    }

    pub fn settings(&self) -> &McpSettings {
        &self.settings
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn groups(&self) -> &[ToolGroup] {
        &self.groups
    }

    pub fn client(&self, server: &str) -> Option<Arc<McpClient>> {
        self.clients.get(server).cloned()
    }

    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.settings
            .servers
            .iter()
            .map(|(name, config)| McpServerStatus {
                name: name.clone(),
                disabled: config.disabled,
                state: self
                    .state
                    .get(name)
                    .cloned()
                    .unwrap_or(McpServerState::Pending),
            })
            .collect()
    }

    /// Spawn concurrent connection tasks when a Tokio runtime is already
    /// running; otherwise connections run lazily inside [`Self::ensure_ready`].
    pub fn start_background(&mut self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let entries: Vec<(String, McpServerConfig)> = self
            .settings
            .servers
            .iter()
            .filter(|(name, config)| {
                !config.disabled
                    && !self.pending.contains_key(*name)
                    && matches!(self.state.get(*name), Some(McpServerState::Pending) | None)
            })
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect();
        for (name, config) in entries {
            let task_name = name.clone();
            let config_dir = self.user_config_dir.clone();
            let timeout = self.connect_timeout;
            let join = handle.spawn(async move {
                guarded_connect(task_name, config, config_dir, timeout).await
            });
            self.pending.insert(name, join);
        }
    }

    /// Await in-flight connections (or run them now) and incorporate their
    /// results. Returns true when new tools or groups became available.
    pub async fn ensure_ready(&mut self) -> bool {
        let mut changed = false;
        let pending = std::mem::take(&mut self.pending);
        for (name, join) in pending {
            let result = match join.await {
                Ok(result) => result,
                Err(error) => Err(LoomError::new(
                    ErrorKind::Internal,
                    format!("MCP server `{name}` connection task failed: {error}"),
                )),
            };
            changed |= self.apply_outcome(name, result);
        }
        let remaining: Vec<(String, McpServerConfig)> = self
            .settings
            .servers
            .iter()
            .filter(|(name, config)| {
                !config.disabled
                    && !self.pending.contains_key(*name)
                    && matches!(self.state.get(*name), Some(McpServerState::Pending) | None)
            })
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect();
        if !remaining.is_empty() {
            let config_dir = self.user_config_dir.clone();
            let timeout = self.connect_timeout;
            let futures = remaining.into_iter().map(|(name, config)| {
                let config_dir = config_dir.clone();
                let task_name = name.clone();
                async move {
                    let result = guarded_connect(task_name, config, config_dir, timeout).await;
                    (name, result)
                }
            });
            let results = futures::future::join_all(futures.into_iter().collect::<Vec<_>>()).await;
            for (name, result) in results {
                changed |= self.apply_outcome(name, result);
            }
        }
        changed
    }

    fn apply_outcome(&mut self, name: String, result: Result<ServerSetup, LoomError>) -> bool {
        match result {
            Ok(setup) => {
                self.state.insert(
                    name.clone(),
                    McpServerState::Connected {
                        tools: setup.tool_count,
                        resources: setup.resource_count,
                    },
                );
                self.clients.insert(name, setup.client);
                self.tools.extend(setup.tools);
                self.groups.push(setup.group);
                true
            }
            Err(error) => {
                self.state.insert(
                    name,
                    McpServerState::Failed {
                        error: error.message,
                    },
                );
                false
            }
        }
    }

    fn reload(&mut self) -> Result<(), LoomError> {
        let settings = load_mcp_config(&self.workspace, &self.user_config_dir, self.trust_project)?;
        self.replace_settings(settings);
        Ok(())
    }

    /// Handle `/mcp [list|add|remove|disable|enable|reload]`.
    pub async fn handle_command(&mut self, arg: &str) -> Result<McpCommandOutcome, LoomError> {
        let arg = arg.trim();
        let (sub, rest) = match arg.split_once(char::is_whitespace) {
            Some((sub, rest)) => (sub, rest.trim()),
            None => (arg, ""),
        };
        match sub {
            "" | "list" => {
                let changed = self.ensure_ready().await;
                Ok(McpCommandOutcome {
                    output: self.status_text(),
                    changed,
                })
            }
            "reload" => {
                self.reload()?;
                let _ = self.ensure_ready().await;
                Ok(McpCommandOutcome {
                    output: format!(
                        "reloaded MCP servers from {}\n{}",
                        self.user_config_path().display(),
                        self.status_text()
                    ),
                    changed: true,
                })
            }
            "add" => self.command_add(rest).await,
            "remove" => self.command_remove(rest).await,
            "disable" => self.command_set_disabled(rest, true).await,
            "enable" => self.command_set_disabled(rest, false).await,
            other => Err(config_error(format!(
                "unknown /mcp subcommand: {other}; usage: /mcp [list|add <name> <json>|remove <name>|disable <name>|enable <name>|reload]"
            ))),
        }
    }

    async fn command_add(&mut self, rest: &str) -> Result<McpCommandOutcome, LoomError> {
        let (name, json) = rest
            .split_once(char::is_whitespace)
            .map(|(name, json)| (name.trim(), json.trim()))
            .filter(|(name, json)| !name.is_empty() && !json.is_empty())
            .ok_or_else(|| config_error("usage: /mcp add <name> <json>"))?;
        let config: McpServerConfig = serde_json::from_str(json).map_err(|error| {
            config_error(format!("invalid MCP server `{name}` config: {error}"))
        })?;
        let path = self.user_config_path();
        let replaced = add_user_server(&path, name, &config)?;
        self.reload()?;
        let _ = self.ensure_ready().await;
        let action = if replaced { "replaced" } else { "added" };
        Ok(McpCommandOutcome {
            output: format!(
                "{action} MCP server `{name}` in {}\n{}",
                path.display(),
                self.status_text()
            ),
            changed: true,
        })
    }

    async fn command_remove(&mut self, rest: &str) -> Result<McpCommandOutcome, LoomError> {
        let name = rest.trim();
        if name.is_empty() {
            return Err(config_error("usage: /mcp remove <name>"));
        }
        if !self.settings.servers.contains_key(name) {
            return Err(config_error(format!("unknown MCP server: {name}")));
        }
        let path = self.user_config_path();
        let removed = remove_user_server(&path, name)?;
        if !removed {
            return Ok(McpCommandOutcome {
                output: format!(
                    "MCP server `{name}` is defined in project config, not in {}; nothing removed",
                    path.display()
                ),
                changed: false,
            });
        }
        self.reload()?;
        let _ = self.ensure_ready().await;
        Ok(McpCommandOutcome {
            output: format!(
                "removed MCP server `{name}` from {}\n{}",
                path.display(),
                self.status_text()
            ),
            changed: true,
        })
    }

    async fn command_set_disabled(
        &mut self,
        rest: &str,
        disabled: bool,
    ) -> Result<McpCommandOutcome, LoomError> {
        let name = rest.trim();
        if name.is_empty() {
            return Err(config_error("usage: /mcp disable|enable <name>"));
        }
        let Some(effective) = self.settings.servers.get(name).cloned() else {
            return Err(config_error(format!("unknown MCP server: {name}")));
        };
        let path = self.user_config_path();
        set_user_server_disabled(&path, name, disabled, Some(&effective))?;
        self.reload()?;
        let _ = self.ensure_ready().await;
        let verb = if disabled { "disabled" } else { "enabled" };
        Ok(McpCommandOutcome {
            output: format!(
                "{verb} MCP server `{name}` in {}\n{}",
                path.display(),
                self.status_text()
            ),
            changed: true,
        })
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.abort_pending();
    }
}
