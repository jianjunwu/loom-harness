use std::path::PathBuf;
use std::process::ExitCode;

use futures::executor::block_on;
use loom_evals::run_paths;

fn main() -> ExitCode {
    let mut paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if paths.is_empty() {
        paths.push(PathBuf::from("evals"));
    }

    let results = block_on(run_paths(&paths));
    if results.is_empty() {
        eprintln!("no scenarios found");
        return ExitCode::from(1);
    }

    let mut failed = 0usize;
    for result in &results {
        if result.passed {
            println!("PASS {}", result.name);
        } else {
            failed += 1;
            println!("FAIL {}", result.name);
            for failure in &result.failures {
                println!("  {failure}");
            }
        }
    }

    let total = results.len();
    let passed = total - failed;
    println!("{passed} passed, {failed} failed, {total} total");

    if failed > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
