#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = loom_coding_agent::frontend::cli::run(args).await;
    if code != 0 {
        std::process::exit(code);
    }
}
