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

    let workspace = match std::env::current_dir() {
        Ok(workspace) => workspace,
        Err(error) => {
            eprintln!("error: failed to determine current directory: {error}");
            std::process::exit(1);
        }
    };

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
