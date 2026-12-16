//! `/mcp` command handling.

use loom_core::LoomError;

use super::McpCommandOutcome;
use super::config::{
    McpServerConfig, add_user_server, config_error, remove_user_server, set_user_server_disabled,
};
use super::manager::McpManager;

impl McpManager {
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
        if !self.settings().servers.contains_key(name) {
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
        let Some(effective) = self.settings().servers.get(name).cloned() else {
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
