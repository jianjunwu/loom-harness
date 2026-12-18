//! Terminal UI frontend: runs an in-process app server over a duplex pipe and
//! drives `loom-tui` against it.
//!
//! The server is built from the same components as `--app-server`, so the TUI
//! shares the model catalog, file session store, durable journal, and blob
//! store without depending on the coding-agent runtime directly.

use std::path::PathBuf;
use std::time::Duration;

use loom_app_client::{AppClient, ClientConfig, EventStream};
use loom_core::{ErrorKind, LoomError};
use loom_tui::{RunOptions, SessionTarget, TerminalMode, ThemeMode, TuiError};
use tokio::task::JoinHandle;

use crate::config::{self, Config};
use crate::frontend::app_server::app_server_components;
use crate::frontend::repl::CliArgs;

const DUPLEX_BYTES: usize = 256 * 1024;
/// Bound on waiting for the in-process server to observe client EOF.
const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Decide whether an interactive invocation should open the terminal UI.
///
/// The TUI requires both ends of the standard streams to be terminals, and the
/// explicit line-REPL, app-server, headless, help, and version modes always
/// keep their own paths.
pub fn should_use_tui(parsed: &CliArgs, stdin_is_tty: bool, stdout_is_tty: bool) -> bool {
    !parsed.repl
        && !parsed.app_server
        && parsed.print.is_none()
        && !parsed.help
        && !parsed.version
        && stdin_is_tty
        && stdout_is_tty
}

/// Client handshake for the interactive TUI.
///
/// The TUI renders and resolves extension custom UI, so it advertises the
/// `extension_ui` capability to the server; headless and REPL connections keep
/// their own capability sets.
fn tui_client_config() -> ClientConfig {
    ClientConfig::new("loom", env!("CARGO_PKG_VERSION")).with_extension_ui(true)
}

/// Start the in-process app server and connect a typed client to it.
///
/// The returned server task completes when the client side is dropped and the
/// transport reaches EOF. Callers own shutting the task down on exit.
pub async fn connect_in_process(
    workspace: PathBuf,
    config: Config,
) -> Result<(AppClient, EventStream, JoinHandle<Result<(), LoomError>>), LoomError> {
    let (server_config, factory) = app_server_components(workspace, config);
    let (server_io, client_io) = tokio::io::duplex(DUPLEX_BYTES);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server = tokio::spawn(async move {
        loom_app_server::serve(server_read, server_write, server_config, factory).await
    });
    match loom_app_client::connect_stream(client_io, tui_client_config()).await {
        Ok((client, events)) => Ok((client, events, server)),
        Err(error) => {
            server.abort();
            let _ = server.await;
            Err(LoomError::new(
                ErrorKind::Internal,
                format!("failed to connect to in-process app server: {error}"),
            ))
        }
    }
}

/// Run the terminal UI for the `loom` binary in-process.
///
/// The theme is resolved from configuration before the terminal is entered,
/// and the in-process server is always awaited (or aborted after a bounded
/// timeout) so no background task outlives the frontend.
pub async fn run_tui_frontend(
    workspace: PathBuf,
    config: Config,
    resume: Option<String>,
    model_override: Option<String>,
) -> Result<(), LoomError> {
    let theme_mode = match config::resolved_ui_theme(&config)? {
        Some(theme) => ThemeMode::parse(&theme).unwrap_or(ThemeMode::Auto),
        None => ThemeMode::Auto,
    };
    let terminal_mode = config::resolved_ui_mode(&config)?
        .as_deref()
        .and_then(TerminalMode::parse);
    let notifications = config::resolved_ui_notifications(&config)?;
    let keymap = config::resolved_ui_keymap(&config)?;
    let vim = config::resolved_ui_vim(&config)?;
    let mouse = config::resolved_ui_mouse(&config)?;
    let (client, events, mut server) = connect_in_process(workspace.clone(), config).await?;
    let start = match resume {
        Some(session_id) => SessionTarget::Resume(session_id),
        None => SessionTarget::New { model: None },
    };
    let mut options = RunOptions::new(workspace.display().to_string(), start)
        .with_theme_mode(theme_mode)
        .with_notifications(notifications)
        .with_keymap(keymap)
        .with_vim(vim)
        .with_mouse(mouse);
    if let Some(model) = model_override {
        options = options.with_model_override(model);
    }
    if let Some(mode) = terminal_mode {
        options = options.with_terminal_mode(mode);
    }
    let tui_result = loom_tui::run_tui(client, events, options).await;

    // `run_tui` consumed the client and event stream, so the server observes
    // transport EOF and finishes on its own. Bound the wait so a stuck server
    // cannot hang process exit.
    let server_result = match tokio::time::timeout(SERVER_SHUTDOWN_TIMEOUT, &mut server).await {
        Ok(joined) => joined.unwrap_or_else(|error| {
            Err(LoomError::new(
                ErrorKind::Internal,
                format!("in-process app server task failed: {error}"),
            ))
        }),
        Err(_) => {
            server.abort();
            let _ = server.await;
            Ok(())
        }
    };

    match (tui_result, server_result) {
        (Err(error), _) => Err(map_tui_error(error)),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn map_tui_error(error: TuiError) -> LoomError {
    LoomError::new(ErrorKind::Internal, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{should_use_tui, tui_client_config};
    use crate::frontend::headless::OutputFormat;
    use crate::frontend::repl::{CliArgs, parse_cli_args};

    fn args(parsed: &[&str]) -> CliArgs {
        let raw: Vec<String> = parsed.iter().map(|value| value.to_string()).collect();
        parse_cli_args(&raw).unwrap()
    }

    fn base() -> CliArgs {
        CliArgs {
            resume: None,
            app_server: false,
            repl: false,
            workspace: None,
            help: false,
            version: false,
            print: None,
            output_format: OutputFormat::Text,
            model: None,
            permission_mode: None,
            ui_mode: None,
            session: None,
        }
    }

    #[test]
    fn default_invocation_uses_tui_only_on_terminals() {
        assert!(should_use_tui(&base(), true, true));
        assert!(!should_use_tui(&base(), false, true));
        assert!(!should_use_tui(&base(), true, false));
        assert!(!should_use_tui(&base(), false, false));
    }

    #[test]
    fn tui_client_config_enables_extension_ui_capability() {
        let config = tui_client_config();
        assert!(config.extension_ui);
        assert_eq!(config.client_info.name, "loom");
        assert_eq!(config.client_info.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn interactive_options_keep_tui() {
        let parsed = args(&[
            "--resume",
            "abc",
            "--model",
            "alt",
            "--permission-mode",
            "accept-edits",
            "--workspace",
            "/tmp/ws",
        ]);
        assert!(should_use_tui(&parsed, true, true));
    }

    #[test]
    fn explicit_modes_bypass_tui() {
        assert!(!should_use_tui(&args(&["--repl"]), true, true));
        assert!(!should_use_tui(&args(&["--app-server"]), true, true));
        assert!(!should_use_tui(&args(&["--print", "hi"]), true, true));

        let mut help = base();
        help.help = true;
        assert!(!should_use_tui(&help, true, true));

        let mut version = base();
        version.version = true;
        assert!(!should_use_tui(&version, true, true));
    }
}
