use std::sync::Arc;

use loom_app_server::ServerConfig;
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::Config;
use loom_coding_agent::repl::{self, CliArgs};
use loom_coding_agent::session::CodingSession;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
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

    if parsed.app_server {
        let config = match Config::load(&workspace) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };
        // stdout carries only protocol frames in app-server mode.
        let server_config = ServerConfig::new(Arc::new(FileBlobStore::for_workspace(&workspace)));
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
