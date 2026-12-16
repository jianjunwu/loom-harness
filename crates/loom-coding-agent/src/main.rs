use std::sync::Arc;

use loom_app_server::ServerConfig;
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{self, Config};
use loom_coding_agent::headless;
use loom_coding_agent::repl::{self, CliArgs};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, ErrorKind, LoomError, ModelEvent, ModelProvider, ModelRequest, ModelStream,
};

/// Provider used when a headless prompt is a slash command that never calls
/// the model; it avoids requiring provider credentials or network setup.
struct CommandOnlyProvider;

impl ModelProvider for CommandOnlyProvider {
    fn name(&self) -> &str {
        "command-only"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        Box::pin(futures::stream::iter(vec![ModelEvent::Error(
            LoomError::new(
                ErrorKind::InvalidRequest,
                "model calls are unavailable while running a slash command",
            ),
        )]))
    }
}

/// Resolves the configured model and builds a provider, mirroring the
/// app-server's resolution rules: an explicit model must exist in the catalog
/// and ignores `LOOM_MODEL`; otherwise environment overrides apply.
fn resolve_headless_provider(
    config: &mut Config,
    requested_model: Option<&str>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    let catalog = config::build_catalog(config);
    if let Some(model) = requested_model {
        if catalog.get(model).is_none() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {model}"),
            ));
        }
        config.model = Some(model.to_string());
        let resolved = config::resolve_model_with_env(config, &catalog, &|_| None)?;
        return config::build_provider_with_config(config, &resolved);
    }
    let resolved =
        config::resolve_model_with_env(config, &catalog, &|key| std::env::var(key).ok())?;
    config.model = Some(resolved.model.clone());
    config::build_provider_with_config(config, &resolved)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("ext") {
        if let Err(error) = loom_coding_agent::ext_cli::run_ext(&args[1..]).await {
            match error {
                loom_coding_agent::ext_cli::ExtCliError::Usage(message) => {
                    eprintln!(
                        "error: {message}\n\n{}",
                        loom_coding_agent::ext_cli::usage()
                    );
                    std::process::exit(2);
                }
                loom_coding_agent::ext_cli::ExtCliError::Failed(message) => {
                    eprintln!("error: {message}");
                    std::process::exit(1);
                }
            }
        }
        return;
    }
    let parsed: CliArgs = match repl::parse_cli_args(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("error: {message}\n\n{}", repl::usage());
            std::process::exit(2);
        }
    };

    if parsed.help {
        println!("{}", repl::usage());
        return;
    }
    if parsed.version {
        println!("loom {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let workspace = match parsed.workspace.clone() {
        Some(workspace) => workspace,
        None => match std::env::current_dir() {
            Ok(workspace) => workspace,
            Err(error) => {
                eprintln!("error: failed to determine current directory: {error}");
                std::process::exit(1);
            }
        },
    };

    if let Some(prompt) = parsed.print.clone() {
        let mut config = match Config::load(&workspace) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };
        if let Some(model) = &parsed.model {
            config.model = Some(model.clone());
        }
        if let Some(mode) = &parsed.permission_mode {
            config.permission_mode = Some(mode.clone());
        }
        let command_only = prompt.trim_start().starts_with('/');
        let provider: Arc<dyn ModelProvider> = if command_only {
            Arc::new(CommandOnlyProvider)
        } else {
            match resolve_headless_provider(&mut config, parsed.model.as_deref()) {
                Ok(provider) => provider,
                Err(error) => {
                    eprintln!("error: {error}");
                    std::process::exit(1);
                }
            }
        };
        let session = match parsed.session.as_deref() {
            Some(id) => CodingSession::resume_with_provider(&workspace, config, id, provider),
            None => CodingSession::new_with_provider(&workspace, config, provider),
        };
        let mut session = match session {
            Ok(session) => session,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };
        let outcome = match headless::run_headless(
            &mut session,
            &prompt,
            parsed.output_format,
            &mut std::io::stdout(),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };
        if outcome.end_reason == AgentEndReason::Completed {
            return;
        }
        std::process::exit(1);
    }

    if parsed.app_server {
        let config = match Config::load(&workspace) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };
        // stdout carries only protocol frames in app-server mode.
        let catalog = config::build_catalog(&config);
        let models: loom_app_server::server::ModelListSource = Arc::new(move || {
            catalog
                .iter()
                .map(|info| loom_protocol::results::ModelSummary {
                    id: info.id.clone(),
                    provider: info.provider.clone(),
                    context_window: info.effective.context_window,
                    max_output_tokens: info.effective.max_output_tokens,
                })
                .collect()
        });
        let sessions_dir = loom_coding_agent::session::sessions_dir(&workspace);
        let journal_dir = sessions_dir.join("journal");
        let store: Arc<dyn loom_session::SessionStore> =
            Arc::new(loom_session::FileSessionStore::new(sessions_dir));
        let server_config = ServerConfig::new(Arc::new(FileBlobStore::for_workspace(&workspace)))
            .with_journal_dir(journal_dir)
            .with_store(store)
            .with_models(models);
        let factory = app_server_factory(workspace, config, None);
        if let Err(error) = loom_app_server::serve(
            tokio::io::stdin(),
            tokio::io::stdout(),
            server_config,
            factory,
        )
        .await
        {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
        return;
    }

    let session = match &parsed.resume {
        Some(id) => CodingSession::resume(&workspace, id),
        None => CodingSession::new(&workspace),
    };
    let session = match session {
        Ok(session) => session,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    };

    if let Err(error) = repl::run_repl(session).await {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}
