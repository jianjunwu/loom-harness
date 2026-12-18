use std::cell::RefCell;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionDecision, PermissionMode};
use loom_packages::Consent;
use loom_policy::PermissionRule;
use loom_session::EntryKind;

use crate::approval::{ApprovalRequest, UserInputRequest};
use crate::attachments::try_build_input;
use crate::frontend::ext_commands::{self, OpOutcome};
use crate::frontend::headless::OutputFormat;
use crate::frontend::render::Renderer;
use crate::frontend::repl_ui::{self, ReplUiPump, UiCommand};
use crate::permission::always_allow_rule;
use crate::session::CodingSession;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub resume: Option<String>,
    pub app_server: bool,
    pub repl: bool,
    pub workspace: Option<PathBuf>,
    pub help: bool,
    pub version: bool,
    pub print: Option<String>,
    pub output_format: OutputFormat,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    pub ui_mode: Option<String>,
    pub session: Option<String>,
}

const USAGE_LINE: &str = "usage: loom [--resume <id>] [--repl] [--workspace <dir>] [--model <id>] [--permission-mode <mode>] [--ui-mode <fullscreen|inline|auto>]\n       loom --print <prompt> [--output-format text|json] [--session <id>] [--workspace <dir>] [--model <id>] [--permission-mode <mode>]\n       loom --app-server [--workspace <dir>]";
const MISSING_RESUME_VALUE: &str = "--resume requires a session id";
const MISSING_WORKSPACE_VALUE: &str = "--workspace requires a directory";
const MISSING_PRINT_VALUE: &str = "-p/--print requires a prompt";
const MISSING_OUTPUT_FORMAT_VALUE: &str = "--output-format requires a value (text or json)";
const MISSING_MODEL_VALUE: &str = "--model requires a model id";
const MISSING_PERMISSION_MODE_VALUE: &str = "--permission-mode requires a mode";
const MISSING_UI_MODE_VALUE: &str = "--ui-mode requires a mode (fullscreen, inline, or auto)";
const MISSING_SESSION_VALUE: &str = "--session requires a session id";
const RESUME_WITH_APP_SERVER: &str = "--resume cannot be combined with --app-server";
const PRINT_WITH_APP_SERVER: &str = "--print cannot be combined with --app-server";
const PRINT_WITH_RESUME: &str = "--print cannot be combined with --resume";
const REPL_WITH_APP_SERVER: &str = "--repl cannot be combined with --app-server";
const REPL_WITH_PRINT: &str = "--repl cannot be combined with --print";
const OUTPUT_FORMAT_NEEDS_PRINT: &str = "--output-format requires --print";
const SESSION_NEEDS_PRINT: &str = "--session requires --print";
const MODEL_WITH_APP_SERVER: &str = "--model cannot be combined with --app-server";
const PERMISSION_MODE_WITH_APP_SERVER: &str =
    "--permission-mode cannot be combined with --app-server";

fn usage_error(message: &str) -> String {
    format!("{message}\n{USAGE_LINE}")
}

fn option_value(value: &str, missing: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.starts_with('-') {
        return Err(usage_error(missing));
    }
    Ok(value.to_string())
}

fn parse_output_format(value: &str) -> Result<OutputFormat, String> {
    OutputFormat::parse(value).map_err(|message| usage_error(&message))
}

fn parse_ui_mode(value: &str) -> Result<String, String> {
    let trimmed = value.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "fullscreen" | "inline" | "auto" => Ok(trimmed),
        _ => Err(usage_error(&format!(
            "unknown ui mode `{trimmed}`; expected one of: fullscreen, inline, auto"
        ))),
    }
}

fn parse_permission_mode(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if PermissionMode::BUILTIN_MODES.contains(&trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(usage_error(&format!(
            "unknown permission mode `{trimmed}`; expected one of: {}",
            PermissionMode::BUILTIN_MODES.join(", ")
        )))
    }
}

/// Parse CLI args (without argv[0]): supports `--resume <id>`, `--resume=<id>`,
/// `--app-server`, `--repl`, `--workspace <dir>`, `--workspace=<dir>`,
/// `-h`/`--help`, `-V`/`--version`, `-p`/`--print <prompt>`,
/// `--print=<prompt>`, `--output-format <text|json>`,
/// `--output-format=<format>`, `--model <id>`, `--model=<id>`,
/// `--permission-mode <mode>`, `--permission-mode=<mode>`, `--ui-mode <mode>`,
/// `--ui-mode=<mode>`, `--session <id>`, and `--session=<id>`.
pub fn parse_cli_args(args: &[String]) -> Result<CliArgs, String> {
    let mut parsed = CliArgs {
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
    };
    let mut output_format_set = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-h" | "--help" => parsed.help = true,
            "-V" | "--version" => parsed.version = true,
            "--resume" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(format!("{MISSING_RESUME_VALUE}\n{USAGE_LINE}"));
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(format!("{MISSING_RESUME_VALUE}\n{USAGE_LINE}"));
                }
                parsed.resume = Some(value.clone());
                index += 1;
            }
            other if other.starts_with("--resume=") => {
                let value = &other["--resume=".len()..];
                if value.is_empty() {
                    return Err(format!("{MISSING_RESUME_VALUE}\n{USAGE_LINE}"));
                }
                parsed.resume = Some(value.to_string());
            }
            "-p" | "--print" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_PRINT_VALUE));
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PRINT_VALUE));
                }
                parsed.print = Some(value.clone());
                index += 1;
            }
            other if other.starts_with("--print=") => {
                let value = &other["--print=".len()..];
                if value.is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PRINT_VALUE));
                }
                parsed.print = Some(value.to_string());
            }
            "--output-format" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_OUTPUT_FORMAT_VALUE));
                };
                let value = option_value(value, MISSING_OUTPUT_FORMAT_VALUE)?;
                parsed.output_format = parse_output_format(&value)?;
                output_format_set = true;
                index += 1;
            }
            other if other.starts_with("--output-format=") => {
                let value = &other["--output-format=".len()..];
                let value = option_value(value, MISSING_OUTPUT_FORMAT_VALUE)?;
                parsed.output_format = parse_output_format(&value)?;
                output_format_set = true;
            }
            "--model" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_MODEL_VALUE));
                };
                parsed.model = Some(option_value(value, MISSING_MODEL_VALUE)?);
                index += 1;
            }
            other if other.starts_with("--model=") => {
                let value = &other["--model=".len()..];
                parsed.model = Some(option_value(value, MISSING_MODEL_VALUE)?);
            }
            "--permission-mode" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_PERMISSION_MODE_VALUE));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PERMISSION_MODE_VALUE));
                }
                parsed.permission_mode = Some(parse_permission_mode(value)?);
                index += 1;
            }
            other if other.starts_with("--permission-mode=") => {
                let value = &other["--permission-mode=".len()..];
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PERMISSION_MODE_VALUE));
                }
                parsed.permission_mode = Some(parse_permission_mode(value)?);
            }
            "--ui-mode" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_UI_MODE_VALUE));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_UI_MODE_VALUE));
                }
                parsed.ui_mode = Some(parse_ui_mode(value)?);
                index += 1;
            }
            other if other.starts_with("--ui-mode=") => {
                let value = &other["--ui-mode=".len()..];
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_UI_MODE_VALUE));
                }
                parsed.ui_mode = Some(parse_ui_mode(value)?);
            }
            "--session" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_SESSION_VALUE));
                };
                parsed.session = Some(option_value(value, MISSING_SESSION_VALUE)?);
                index += 1;
            }
            other if other.starts_with("--session=") => {
                let value = &other["--session=".len()..];
                parsed.session = Some(option_value(value, MISSING_SESSION_VALUE)?);
            }
            "--app-server" => parsed.app_server = true,
            "--repl" => parsed.repl = true,
            "--workspace" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(format!("{MISSING_WORKSPACE_VALUE}\n{USAGE_LINE}"));
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(format!("{MISSING_WORKSPACE_VALUE}\n{USAGE_LINE}"));
                }
                parsed.workspace = Some(PathBuf::from(value));
                index += 1;
            }
            other if other.starts_with("--workspace=") => {
                let value = &other["--workspace=".len()..];
                if value.is_empty() {
                    return Err(format!("{MISSING_WORKSPACE_VALUE}\n{USAGE_LINE}"));
                }
                parsed.workspace = Some(PathBuf::from(value));
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option `{other}`\n{USAGE_LINE}"));
            }
            other => {
                return Err(format!("unexpected argument `{other}`\n{USAGE_LINE}"));
            }
        }
        index += 1;
    }
    if parsed.print.is_some() && parsed.app_server {
        return Err(usage_error(PRINT_WITH_APP_SERVER));
    }
    if parsed.print.is_some() && parsed.resume.is_some() {
        return Err(usage_error(PRINT_WITH_RESUME));
    }
    if parsed.repl && parsed.app_server {
        return Err(usage_error(REPL_WITH_APP_SERVER));
    }
    if parsed.repl && parsed.print.is_some() {
        return Err(usage_error(REPL_WITH_PRINT));
    }
    if output_format_set && parsed.print.is_none() {
        return Err(usage_error(OUTPUT_FORMAT_NEEDS_PRINT));
    }
    if parsed.session.is_some() && parsed.print.is_none() {
        return Err(usage_error(SESSION_NEEDS_PRINT));
    }
    if parsed.resume.is_some() && parsed.app_server {
        return Err(format!("{RESUME_WITH_APP_SERVER}\n{USAGE_LINE}"));
    }
    if parsed.app_server && parsed.model.is_some() {
        return Err(usage_error(MODEL_WITH_APP_SERVER));
    }
    if parsed.app_server && parsed.permission_mode.is_some() {
        return Err(usage_error(PERMISSION_MODE_WITH_APP_SERVER));
    }
    Ok(parsed)
}

/// Slash commands shown in usage text and the unknown-command hint, in
/// display order. Deriving both from one table keeps help in sync with the
/// command dispatcher.
const SLASH_COMMAND_HELP: &[(&str, &str)] = &[
    ("/model [id]", "Show or switch the model"),
    ("/new", "Start a new session"),
    ("/sessions", "List sessions"),
    ("/fork <entry-id>", "Fork the session at an entry"),
    ("/compact", "Compact the session history"),
    ("/mode [name]", "Show or set the permission mode"),
    ("/thinking [level]", "Show or set the thinking level"),
    ("/cost", "Show token usage and estimated cost"),
    ("/plan", "Show the current plan"),
    ("/mcp [list]", "Show MCP server status"),
    (
        "/mcp add|remove|enable|disable|reload ...",
        "Manage MCP servers",
    ),
    ("/init", "Ask the model to create or update AGENTS.md"),
    (
        "/ext list|search|install|remove|update ...",
        "Manage extension packages",
    ),
    ("/quit", "Exit the REPL"),
];

fn command_names() -> String {
    let mut names: Vec<&str> = Vec::new();
    for (usage, _) in SLASH_COMMAND_HELP {
        let name = usage.split_whitespace().next().unwrap_or(usage);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(" ")
}

pub fn usage() -> String {
    let mut text = String::new();
    text.push_str("loom — coding agent (terminal UI, or line REPL)\n\n");
    text.push_str("USAGE:\n");
    text.push_str(
        "    loom [--resume <id>] [--repl] [--workspace <dir>] [--model <id>] [--permission-mode <mode>] [--ui-mode <fullscreen|inline|auto>]\n",
    );
    text.push_str(
        "    loom -p|--print <prompt> [--output-format text|json] [--session <id>] [--workspace <dir>] [--model <id>] [--permission-mode <mode>]\n",
    );
    text.push_str("    loom --app-server [--workspace <dir>]\n");
    text.push_str("    loom ext <list|search|install|remove|update> ... [--workspace <dir>]\n");
    text.push_str("    loom -h | --help\n");
    text.push_str("    loom -V | --version\n\n");
    text.push_str("OPTIONS:\n");
    text.push_str("    -p, --print <prompt>      Run one headless turn with the prompt and exit\n");
    text.push_str(
        "    --output-format <fmt>     Headless output: text (default) or json (with --print)\n",
    );
    text.push_str("    --session <id>            Resume an existing session id (with --print)\n");
    text.push_str("    --model <id>              Override the configured model for this process\n");
    text.push_str("    --permission-mode <mode>  Override the configured permission mode\n");
    text.push_str(
        "    --ui-mode <mode>          Terminal UI display: fullscreen, inline, or auto\n",
    );
    text.push_str("    --resume <id>             Resume an existing session by id\n");
    text.push_str(
        "    --repl                    Force the line-based REPL instead of the terminal UI\n",
    );
    text.push_str(
        "    --app-server              Serve the JSON-RPC app-server protocol over stdio\n",
    );
    text.push_str(
        "    --workspace <dir>         Workspace root (defaults to the current directory)\n",
    );
    text.push_str("    -h, --help                Show this help\n");
    text.push_str("    -V, --version             Show version\n\n");
    text.push_str("INTERACTIVE:\n");
    text.push_str("    Without --print, --app-server, or `ext`, loom opens the terminal UI when\n");
    text.push_str("    stdin and stdout are terminals. --repl or redirected streams use the\n");
    text.push_str("    line-based REPL. --resume works with both; --model and\n");
    text.push_str("    --permission-mode override the configured values for the session;\n");
    text.push_str("    --ui-mode overrides the [ui] mode used by the terminal UI.\n\n");
    text.push_str("HEADLESS:\n");
    text.push_str(
        "    --print runs one turn without interactive prompts. Approvals fail closed:\n",
    );
    text.push_str(
        "    without an interactive broker, tool calls that require approval (Ask) are\n",
    );
    text.push_str("    denied and returned as tool errors. Use --permission-mode bypass or\n");
    text.push_str("    --permission-mode accept-edits to run unattended. In json mode stdout\n");
    text.push_str("    emits one session event JSON object per line; diagnostics go to stderr.\n");
    text.push_str("    A prompt starting with `/` runs a session command (extension command,\n");
    text.push_str("    skill, or prompt template) without a model request; json mode emits\n");
    text.push_str("    one command_result line.\n\n");
    text.push_str("SLASH COMMANDS:\n");
    for (usage, description) in SLASH_COMMAND_HELP {
        text.push_str(&format!("    {usage:<44}{description}\n"));
    }
    text.push_str(
        "    /<name> [args]   Run a prompt template from prompts/ with positional args\n\n",
    );
    text.push_str("CONFIG:\n");
    text.push_str("    .loom/config.toml\n");
    text.push_str("    ~/.config/loom/config.toml\n");
    text
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    Output(String),
    Quit,
    /// Send the text as a normal user turn (prompt templates and `/init`).
    Input(String),
}

/// Prompt used by `/init` to seed a workspace `AGENTS.md`.
pub const INIT_PROMPT: &str = "Inspect this workspace with the available tools and create or update \
AGENTS.md at the workspace root. Describe the build, test, and lint commands, the architecture and \
layout, coding conventions, and known gotchas. Keep it concise and only document what you verified \
from the repository.";

fn format_cost_report(report: &crate::cost::CostReport) -> String {
    if report.models.is_empty() {
        return "no usage recorded".to_string();
    }
    let mut lines = Vec::with_capacity(report.models.len() + 1);
    for model in &report.models {
        let name = model.model.as_deref().unwrap_or("unknown");
        let cost = match model.cost_usd {
            Some(cost) => format!("${cost:.6}"),
            None => "unpriced".to_string(),
        };
        lines.push(format!(
            "{name}: input={} output={} cache_read={} cache_write={} cost={cost}",
            model.input_tokens,
            model.output_tokens,
            model.cache_read_input_tokens,
            model.cache_creation_input_tokens,
        ));
    }
    if report.priced {
        lines.push(format!("total: ${:.6}", report.total_usd));
    } else {
        lines.push("total: unpriced".to_string());
    }
    lines.join("\n")
}

/// A trimmed line starts with `/`.
pub fn is_command(line: &str) -> bool {
    line.trim().starts_with('/')
}

pub(crate) async fn run_ext_direct(
    session: &mut CodingSession,
    arg: &str,
) -> Result<String, LoomError> {
    let request = ext_commands::parse_repl_request(arg)
        .map_err(|message| LoomError::new(ErrorKind::InvalidRequest, message))?;
    let Some(request) = request else {
        return Ok(ext_commands::repl_usage());
    };
    let manager = session.package_manager()?;
    let is_mutation = request.is_mutation();
    match ext_commands::execute_request(&manager, request, Consent::new()).await? {
        OpOutcome::Done(text) => {
            if is_mutation {
                session.reload_extensions();
            }
            Ok(text)
        }
        OpOutcome::ConsentRequired { added, .. } => Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "new capabilities require consent: {}; run /ext interactively to approve",
                added.join(", ")
            ),
        )),
    }
}

async fn run_ext_interactive<W: Write, S: futures::Stream<Item = String> + Unpin>(
    session: &mut CodingSession,
    arg: &str,
    lines: &mut S,
    out: &Rc<RefCell<W>>,
) -> Result<(), LoomError> {
    let request = ext_commands::parse_repl_request(arg)
        .map_err(|message| LoomError::new(ErrorKind::InvalidRequest, message))?;
    let Some(request) = request else {
        writeln_out(out, &ext_commands::repl_usage());
        return Ok(());
    };
    let is_mutation = request.is_mutation();
    let manager = session.package_manager()?;
    let (added, request) =
        match ext_commands::execute_request(&manager, request, Consent::new()).await? {
            OpOutcome::Done(text) => {
                writeln_out(out, &text);
                if is_mutation {
                    session.reload_extensions();
                }
                return Ok(());
            }
            OpOutcome::ConsentRequired { added, request } => {
                writeln_out(
                    out,
                    &format!("new capabilities require consent: {}", added.join(", ")),
                );
                write_out(out, "approve? [y/N] ");
                let approved = lines.next().await.is_some_and(|line| {
                    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                });
                if !approved {
                    writeln_out(out, "aborted: capability consent declined; nothing changed");
                    return Ok(());
                }
                (added, request)
            }
        };
    match ext_commands::execute_request(
        &manager,
        request,
        Consent::new().approve(added.iter().cloned()),
    )
    .await?
    {
        OpOutcome::Done(text) => {
            writeln_out(out, &text);
            if is_mutation {
                session.reload_extensions();
            }
            Ok(())
        }
        OpOutcome::ConsentRequired { added, .. } => Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "new capabilities still require consent: {}",
                added.join(", ")
            ),
        )),
    }
}

/// Handle one slash command line (e.g. "/model gpt-4o").
pub async fn handle_command(
    session: &mut CodingSession,
    line: &str,
) -> Result<CommandAction, LoomError> {
    let trimmed = line.trim();
    let without_slash = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let (name, arg) = match without_slash.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, rest.trim()),
        None => (without_slash, ""),
    };

    let action = match name {
        "quit" => CommandAction::Quit,
        "model" => {
            if arg.is_empty() {
                CommandAction::Output(format!(
                    "model: {} ({})",
                    session.model(),
                    session.provider_name()
                ))
            } else {
                session.switch_model(arg)?;
                CommandAction::Output(format!(
                    "model switched to {arg} ({})",
                    session.provider_name()
                ))
            }
        }
        "new" => {
            let id = session.new_session()?;
            CommandAction::Output(format!("new session: {id}"))
        }
        "sessions" => {
            let sessions = session.sessions()?;
            if sessions.is_empty() {
                CommandAction::Output("no sessions".to_string())
            } else {
                let current = session.session_id();
                let lines = sessions
                    .iter()
                    .map(|summary| {
                        let prefix = if summary.id == current { "*" } else { " " };
                        let leaf = summary.leaf.as_deref().unwrap_or("none");
                        format!(
                            "{prefix} {}  messages={} entries={} leaf={leaf}",
                            summary.id, summary.message_count, summary.entry_count
                        )
                    })
                    .collect::<Vec<_>>();
                CommandAction::Output(lines.join("\n"))
            }
        }
        "fork" => {
            if arg.is_empty() {
                CommandAction::Output("usage: /fork <entry-id>".to_string())
            } else {
                match session.fork(arg).await? {
                    Some(_) => {
                        CommandAction::Output(format!("forked at {arg} (branch summary written)"))
                    }
                    None => CommandAction::Output(format!("forked at {arg} (current leaf)")),
                }
            }
        }
        "compact" => match session.compact(true).await? {
            Some(entry) => {
                let summary = match &entry.kind {
                    EntryKind::Compaction { summary, .. } => summary.as_str(),
                    _ => "",
                };
                let preview: String = summary.chars().take(80).collect();
                CommandAction::Output(format!("compacted session: {preview}"))
            }
            None => CommandAction::Output("nothing to compact".to_string()),
        },
        "mode" => {
            if arg.is_empty() {
                let suffix = if session.is_plan_mode() {
                    " (plan mode active)"
                } else {
                    ""
                };
                CommandAction::Output(format!(
                    "permission mode: {}{suffix}",
                    session.permission_mode()
                ))
            } else {
                session.set_permission_mode(PermissionMode::new(arg))?;
                CommandAction::Output(format!("permission mode set to {arg}"))
            }
        }
        "plan" => match session.plan_contents() {
            Some(contents) => CommandAction::Output(format!(
                "plan ({}):\n{contents}",
                session.plan_path().display()
            )),
            None => {
                CommandAction::Output(format!("no plan yet ({})", session.plan_path().display()))
            }
        },
        "thinking" => {
            if arg.is_empty() {
                let level = session.thinking_level().unwrap_or("unset");
                let state = match session.thinking_config() {
                    Some(config) if config.enabled => match config.budget_tokens {
                        Some(budget) => format!("enabled, budget {budget} tokens"),
                        None => "enabled".to_string(),
                    },
                    _ => "disabled".to_string(),
                };
                CommandAction::Output(format!("thinking: {level} ({state})"))
            } else {
                session.set_thinking_level(arg)?;
                CommandAction::Output(format!("thinking set to {}", arg.trim()))
            }
        }
        "cost" => {
            let report = session.cost_report()?;
            CommandAction::Output(format_cost_report(&report))
        }
        "init" => CommandAction::Input(INIT_PROMPT.to_string()),
        "mcp" => CommandAction::Output(session.run_command("mcp", arg).await?),
        "ext" => CommandAction::Output(run_ext_direct(session, arg).await?),
        other => {
            if let Some(output) = session.run_extension_command(other, arg).await? {
                CommandAction::Output(output)
            } else if let Some(skill) = session.resources().skill(other) {
                CommandAction::Input(skill.body.clone())
            } else if let Some(template) = session.resources().template(other) {
                CommandAction::Input(template.render_args(arg))
            } else {
                CommandAction::Output(format!(
                    "unknown command: /{other}; commands: {}; prompt templates are also available as /<name> [args]",
                    command_names()
                ))
            }
        }
    };
    Ok(action)
}

/// Writer wrapper that shares a writer across the REPL loop and the renderer.
struct SharedWriter<W: Write>(Rc<RefCell<W>>);

impl<W: Write> Write for SharedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.borrow_mut().flush()
    }
}

fn write_out<W: Write>(out: &Rc<RefCell<W>>, text: &str) {
    let mut guard = out.borrow_mut();
    let _ = guard.write_all(text.as_bytes());
    let _ = guard.flush();
}

fn writeln_out<W: Write>(out: &Rc<RefCell<W>>, text: &str) {
    let mut guard = out.borrow_mut();
    let _ = guard.write_all(text.as_bytes());
    let _ = guard.write_all(b"\n");
    let _ = guard.flush();
}

fn drain_ui_commands(
    ui: &mut ReplUiPump,
    ui_rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiCommand>,
    ui_rx_open: &mut bool,
    write: &dyn Fn(&str),
) {
    while *ui_rx_open {
        match ui_rx.try_recv() {
            Ok(command) => ui.handle_command(command, write),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                *ui_rx_open = false;
                break;
            }
        }
    }
}

fn approval_prompt(approval: &ApprovalRequest) -> String {
    let arguments = serde_json::to_string(&approval.request.arguments)
        .unwrap_or_else(|_| approval.request.arguments.to_string());
    let arguments = if arguments.chars().count() > 200 {
        let preview: String = arguments.chars().take(197).collect();
        format!("{preview}...")
    } else {
        arguments
    };
    format!(
        "approve tool {} {}? [y/N/a]",
        approval.request.tool_name, arguments
    )
}

fn answer_approval(
    out: &Rc<RefCell<impl Write>>,
    approval: ApprovalRequest,
    answer: &str,
) -> Option<PermissionRule> {
    let normalized = answer.trim().to_ascii_lowercase();
    if normalized.starts_with('y') {
        let _ = approval.respond_to.send(PermissionDecision::allow());
        writeln_out(out, "(approved)");
        None
    } else if normalized == "a" || normalized == "always" {
        let rule = always_allow_rule(&approval.request.tool_name, &approval.request.arguments);
        let _ = approval.respond_to.send(PermissionDecision::allow());
        writeln_out(out, "(approved)");
        Some(rule)
    } else {
        let _ = approval
            .respond_to
            .send(PermissionDecision::deny("denied by user"));
        writeln_out(out, "(denied)");
        None
    }
}

enum PendingPrompt {
    Approval(ApprovalRequest),
    UserInput(UserInputRequest),
}

/// Interactive line REPL reading from stdin.
pub async fn run_repl(session: CodingSession) -> Result<(), LoomError> {
    // Only an interactive terminal treats typed lines as steering input during a
    // turn; piped scripts must run their lines strictly in order.
    let steer_during_turn = std::io::stdin().is_terminal();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let lines = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|line| (line, rx))
    });
    run_repl_with_lines_mode(session, lines, std::io::stdout(), steer_during_turn).await
}

/// Testable REPL loop driven by a stream of input lines and a writer.
pub async fn run_repl_with_lines<W: Write>(
    session: CodingSession,
    lines: impl futures::Stream<Item = String>,
    out: W,
) -> Result<(), LoomError> {
    run_repl_with_lines_mode(session, lines, out, true).await
}

/// Like [`run_repl_with_lines`], with explicit control over whether lines
/// arriving during a running turn are treated as steering input.
pub async fn run_repl_with_lines_mode<W: Write>(
    mut session: CodingSession,
    lines: impl futures::Stream<Item = String>,
    out: W,
    steer_during_turn: bool,
) -> Result<(), LoomError> {
    let mut lines = std::pin::pin!(lines);
    let out = Rc::new(RefCell::new(out));
    let mut approval_rx = session.install_interactive_broker();
    let mut user_input_rx = session.install_interactive_user_input();
    let (ui_broker, mut ui_rx) = repl_ui::channel();
    let broker: Arc<dyn loom_app_server::ExtensionUiBroker> = Arc::new(ui_broker.clone());
    session.set_extension_ui_broker(Some(broker));
    let mut ui = ReplUiPump::new(ui_broker);
    let mut ui_rx_open = true;
    let write_ui = |text: &str| write_out(&out, text);
    let workspace = session.workspace().to_path_buf();
    let blob_store = session.blob_store();

    writeln_out(
        &out,
        &format!(
            "loom — session {} — model {} ({})  (/quit to exit)",
            session.session_id(),
            session.model(),
            session.provider_name()
        ),
    );
    for line in session.take_extension_errors() {
        writeln_out(&out, &format!("extension error: {line}"));
    }

    loop {
        if ui.wants_line() {
            tokio::select! {
                maybe_cmd = ui_rx.recv(), if ui_rx_open => match maybe_cmd {
                    Some(command) => ui.handle_command(command, &write_ui),
                    None => ui_rx_open = false,
                },
                maybe_line = lines.next() => match maybe_line {
                    Some(line) => ui.handle_line(&line, &write_ui),
                    None => {
                        ui.handle_eof(&write_ui);
                        write_out(&out, "\n");
                        break;
                    }
                },
            }
            continue;
        }
        write_out(&out, "> ");
        let Some(line) = lines.next().await else {
            write_out(&out, "\n");
            break;
        };
        session.reload_extensions();
        for line in session.take_extension_errors() {
            writeln_out(&out, &format!("extension error: {line}"));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("/ext")
            && (rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace()))
        {
            if let Err(error) =
                run_ext_interactive(&mut session, rest.trim(), &mut lines, &out).await
            {
                writeln_out(&out, &format!("error: {error}"));
            }
            continue;
        }
        let turn_text = if is_command(trimmed) {
            let command = handle_command(&mut session, trimmed);
            futures::pin_mut!(command);
            let mut command_lines_open = true;
            let outcome = loop {
                let wants_line = ui.wants_line() && command_lines_open;
                tokio::select! {
                    outcome = &mut command => break outcome,
                    maybe_cmd = ui_rx.recv(), if ui_rx_open => match maybe_cmd {
                        Some(command) => ui.handle_command(command, &write_ui),
                        None => ui_rx_open = false,
                    },
                    maybe_line = lines.next(), if wants_line => match maybe_line {
                        Some(line) => ui.handle_line(&line, &write_ui),
                        None => {
                            ui.handle_eof(&write_ui);
                            command_lines_open = false;
                        }
                    },
                }
            };
            drain_ui_commands(&mut ui, &mut ui_rx, &mut ui_rx_open, &write_ui);
            match outcome {
                Ok(CommandAction::Output(text)) => {
                    writeln_out(&out, &text);
                    continue;
                }
                Ok(CommandAction::Quit) => break,
                Ok(CommandAction::Input(text)) => text,
                Err(error) => {
                    writeln_out(&out, &format!("error: {error}"));
                    continue;
                }
            }
        } else {
            trimmed.to_string()
        };

        let input = match try_build_input(&turn_text, &workspace, blob_store.as_ref()).await {
            Ok(input) => input,
            Err(error) => {
                writeln_out(&out, &format!("error: {error}"));
                continue;
            }
        };
        let mut new_rules: Vec<PermissionRule> = Vec::new();
        let turn_result = {
            let cancel = CancellationToken::new();
            let steer = steer_during_turn.then(|| session.steering_handle());
            let mut renderer = Renderer::new(SharedWriter(Rc::clone(&out)));
            let mut on_event = |event: &loom_core::AgentEvent| renderer.render(event);
            let turn_fut = session.run_turn(input, cancel.clone(), &mut on_event);
            futures::pin_mut!(turn_fut);
            let mut lines_open = true;
            let mut pending_prompts: std::collections::VecDeque<PendingPrompt> =
                std::collections::VecDeque::new();
            loop {
                let ui_wants_line = ui.wants_line();
                tokio::select! {
                    result = &mut turn_fut => break result,
                    maybe_cmd = ui_rx.recv(), if ui_rx_open => match maybe_cmd {
                        Some(command) => ui.handle_command(command, &write_ui),
                        None => ui_rx_open = false,
                    },
                    Some(approval) = approval_rx.recv() => {
                        let auto_allowed = new_rules.iter().any(|rule| {
                            matches!(rule.decision, PermissionDecision::Allow)
                                && rule.matches(&approval.request)
                        });
                        if auto_allowed {
                            let _ = approval.respond_to.send(PermissionDecision::allow());
                            writeln_out(&out, "(approved)");
                        } else if lines_open {
                            writeln_out(&out, &approval_prompt(&approval));
                            pending_prompts.push_back(PendingPrompt::Approval(approval));
                        } else {
                            let _ = approval
                                .respond_to
                                .send(PermissionDecision::deny("no input available for approval"));
                        }
                    }
                    Some(request) = user_input_rx.recv() => {
                        if lines_open {
                            write_out(&out, &format!("{}\n> ", request.prompt));
                            pending_prompts.push_back(PendingPrompt::UserInput(request));
                        } else {
                            let _ = request
                                .respond_to
                                .send(Err("no input available".to_string()));
                        }
                    }
                    maybe_line = lines.next(), if lines_open && (ui_wants_line || steer_during_turn || !pending_prompts.is_empty()) => {
                        match maybe_line {
                            Some(line) => {
                                if ui.wants_line() {
                                    ui.handle_line(&line, &write_ui);
                                } else {
                                match pending_prompts.pop_front() {
                                    Some(PendingPrompt::Approval(approval)) => {
                                        if let Some(rule) = answer_approval(&out, approval, &line) {
                                            new_rules.push(rule);
                                        }
                                    }
                                    Some(PendingPrompt::UserInput(request)) => {
                                        let _ = request.respond_to.send(Ok(line));
                                    }
                                    None => {
                                        let trimmed = line.trim();
                                        if trimmed == "/quit" {
                                            cancel.cancel();
                                        } else if !trimmed.is_empty()
                                            && let Some(steer) = &steer
                                        {
                                            match try_build_input(
                                                trimmed,
                                                &workspace,
                                                blob_store.as_ref(),
                                            )
                                            .await
                                            {
                                                Ok(input) => {
                                                    steer.steer(input);
                                                    writeln_out(
                                                        &out,
                                                        "(queued steering input)",
                                                    );
                                                }
                                                Err(error) => writeln_out(
                                                    &out,
                                                    &format!("error: {error}"),
                                                ),
                                            }
                                        }
                                    }
                                }
                                }
                            }
                            None => {
                                ui.handle_eof(&write_ui);
                                // No client input can answer pending prompts: fail closed.
                                while let Some(prompt) = pending_prompts.pop_front() {
                                    match prompt {
                                        PendingPrompt::Approval(approval) => {
                                            let _ = approval.respond_to.send(PermissionDecision::deny(
                                                "no input available for approval",
                                            ));
                                        }
                                        PendingPrompt::UserInput(request) => {
                                            let _ = request
                                                .respond_to
                                                .send(Err("no input available".to_string()));
                                        }
                                    }
                                }
                                lines_open = false;
                            }
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        cancel.cancel();
                        writeln_out(&out, "\n[cancelling...]");
                    }
                }
            }
        };
        drain_ui_commands(&mut ui, &mut ui_rx, &mut ui_rx_open, &write_ui);
        for rule in new_rules {
            if let Err(error) = session.add_permission_rule(rule) {
                writeln_out(
                    &out,
                    &format!("(failed to persist permission rule: {error})"),
                );
            }
        }
        if let Err(error) = turn_result {
            writeln_out(&out, &format!("error: {error}"));
        }
        for line in session.take_extension_errors() {
            writeln_out(&out, &format!("extension error: {line}"));
        }
    }
    session.set_extension_ui_broker(None);
    ui.shutdown("line REPL closed");
    Ok(())
}
