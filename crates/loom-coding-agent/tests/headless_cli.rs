use std::process::Command;

use loom_coding_agent::headless::OutputFormat;
use loom_coding_agent::repl::{CliArgs, parse_cli_args, usage};

fn parse(list: &[&str]) -> Result<CliArgs, String> {
    let args: Vec<String> = list.iter().map(|value| value.to_string()).collect();
    parse_cli_args(&args)
}

fn assert_usage_error(error: &str, needles: &[&str]) {
    assert!(
        error.contains("usage"),
        "usage error must include usage line: {error}"
    );
    for needle in needles {
        assert!(error.contains(needle), "error missing `{needle}`: {error}");
    }
}

#[test]
fn print_flag_forms_and_defaults() {
    let default = parse(&[]).unwrap();
    assert!(default.print.is_none());
    assert_eq!(default.output_format, OutputFormat::Text);
    assert!(default.model.is_none());
    assert!(default.permission_mode.is_none());
    assert!(default.session.is_none());
    assert!(!default.help);
    assert!(!default.version);

    for args in [
        vec!["-p", "hello"],
        vec!["--print", "hello"],
        vec!["--print=hello"],
    ] {
        let parsed = parse(&args).unwrap();
        assert_eq!(parsed.print.as_deref(), Some("hello"), "{args:?}");
        assert_eq!(parsed.output_format, OutputFormat::Text, "{args:?}");
    }

    let spaced = parse(&["--print", "say hello"]).unwrap();
    assert_eq!(spaced.print.as_deref(), Some("say hello"));
    let spaced_eq = parse(&["--print=say hello"]).unwrap();
    assert_eq!(spaced_eq.print.as_deref(), Some("say hello"));
}

#[test]
fn output_format_forms() {
    let json = parse(&["--print", "hi", "--output-format", "json"]).unwrap();
    assert_eq!(json.output_format, OutputFormat::Json);
    let json_eq = parse(&["--output-format=json", "--print=hi"]).unwrap();
    assert_eq!(json_eq.output_format, OutputFormat::Json);
    let text = parse(&["--print", "hi", "--output-format=text"]).unwrap();
    assert_eq!(text.output_format, OutputFormat::Text);
    let explicit_text = parse(&["-p", "hi", "--output-format", "text"]).unwrap();
    assert_eq!(explicit_text.output_format, OutputFormat::Text);

    assert!(OutputFormat::parse("text").is_ok());
    assert!(OutputFormat::parse("json").is_ok());
    let error = OutputFormat::parse("yaml").unwrap_err();
    assert!(error.contains("yaml") && error.contains("text") && error.contains("json"));
}

#[test]
fn output_format_usage_errors() {
    let unknown = parse(&["--print", "hi", "--output-format", "yaml"]).unwrap_err();
    assert_usage_error(&unknown, &["output format", "yaml"]);
    let unknown_eq = parse(&["--print", "hi", "--output-format=YAML"]).unwrap_err();
    assert_usage_error(&unknown_eq, &["output format", "YAML"]);
    let missing = parse(&["--print", "hi", "--output-format"]).unwrap_err();
    assert_usage_error(&missing, &["--output-format"]);
    let empty = parse(&["--print", "hi", "--output-format="]).unwrap_err();
    assert_usage_error(&empty, &["--output-format"]);
    let leading_dash = parse(&["--print", "hi", "--output-format", "-json"]).unwrap_err();
    assert_usage_error(&leading_dash, &["--output-format"]);
    let without_print = parse(&["--output-format", "json"]).unwrap_err();
    assert_usage_error(&without_print, &["--output-format", "--print"]);
    let without_print_eq = parse(&["--output-format=text"]).unwrap_err();
    assert_usage_error(&without_print_eq, &["--output-format", "--print"]);
}

#[test]
fn print_usage_errors() {
    let missing = parse(&["--print"]).unwrap_err();
    assert_usage_error(&missing, &["--print"]);
    let missing_short = parse(&["-p"]).unwrap_err();
    assert_usage_error(&missing_short, &["--print"]);
    let empty = parse(&["--print="]).unwrap_err();
    assert_usage_error(&empty, &["--print"]);
    let leading_dash = parse(&["--print", "-x"]).unwrap_err();
    assert_usage_error(&leading_dash, &["--print"]);
    let leading_dash_eq = parse(&["--print=-x"]).unwrap_err();
    assert_usage_error(&leading_dash_eq, &["--print"]);
}

#[test]
fn model_and_permission_mode_forms() {
    let model = parse(&["--print", "hi", "--model", "claude-sonnet-4-5"]).unwrap();
    assert_eq!(model.model.as_deref(), Some("claude-sonnet-4-5"));
    let model_eq = parse(&["--model=claude-haiku-4-5", "--print=hi"]).unwrap();
    assert_eq!(model_eq.model.as_deref(), Some("claude-haiku-4-5"));
    let repl_model = parse(&["--model", "claude-sonnet-4-5"]).unwrap();
    assert_eq!(repl_model.model.as_deref(), Some("claude-sonnet-4-5"));

    for mode in ["default", "accept-edits", "bypass", "dont-ask"] {
        let parsed = parse(&["--print", "hi", "--permission-mode", mode]).unwrap();
        assert_eq!(parsed.permission_mode.as_deref(), Some(mode));
        let parsed_eq = parse(&[&format!("--permission-mode={mode}"), "--print=hi"]).unwrap();
        assert_eq!(parsed_eq.permission_mode.as_deref(), Some(mode));
    }
    let repl_mode = parse(&["--permission-mode", "bypass"]).unwrap();
    assert_eq!(repl_mode.permission_mode.as_deref(), Some("bypass"));
    let resume_mode = parse(&["--resume", "abc", "--permission-mode=default"]).unwrap();
    assert_eq!(resume_mode.permission_mode.as_deref(), Some("default"));
}

#[test]
fn model_and_permission_mode_usage_errors() {
    let missing_model = parse(&["--model"]).unwrap_err();
    assert_usage_error(&missing_model, &["--model"]);
    let empty_model = parse(&["--model="]).unwrap_err();
    assert_usage_error(&empty_model, &["--model"]);
    let dash_model = parse(&["--model", "-x"]).unwrap_err();
    assert_usage_error(&dash_model, &["--model"]);

    let invalid_mode = parse(&["--print", "hi", "--permission-mode", "bogus"]).unwrap_err();
    assert_usage_error(&invalid_mode, &["permission mode", "bogus"]);
    let invalid_mode_eq = parse(&["--permission-mode=bogus", "--print=hi"]).unwrap_err();
    assert_usage_error(&invalid_mode_eq, &["permission mode", "bogus"]);
    let missing_mode = parse(&["--permission-mode"]).unwrap_err();
    assert_usage_error(&missing_mode, &["--permission-mode"]);
    let empty_mode = parse(&["--permission-mode="]).unwrap_err();
    assert_usage_error(&empty_mode, &["--permission-mode"]);

    let model_with_server = parse(&["--app-server", "--model", "claude-sonnet-4-5"]).unwrap_err();
    assert_usage_error(&model_with_server, &["--model", "--app-server"]);
    let mode_with_server = parse(&["--permission-mode=bypass", "--app-server"]).unwrap_err();
    assert_usage_error(&mode_with_server, &["--permission-mode", "--app-server"]);
}

#[test]
fn session_flag_forms_and_usage_errors() {
    let session = parse(&["--print", "hi", "--session", "sess-1"]).unwrap();
    assert_eq!(session.session.as_deref(), Some("sess-1"));
    let session_eq = parse(&["--session=sess-2", "--print=hi"]).unwrap();
    assert_eq!(session_eq.session.as_deref(), Some("sess-2"));

    let without_print = parse(&["--session", "sess-1"]).unwrap_err();
    assert_usage_error(&without_print, &["--session", "--print"]);
    let without_print_eq = parse(&["--session=sess-1"]).unwrap_err();
    assert_usage_error(&without_print_eq, &["--session", "--print"]);
    let missing = parse(&["--print", "hi", "--session"]).unwrap_err();
    assert_usage_error(&missing, &["--session"]);
    let empty = parse(&["--print", "hi", "--session="]).unwrap_err();
    assert_usage_error(&empty, &["--session"]);
}

#[test]
fn print_conflicts_with_app_server_and_resume() {
    let server = parse(&["--print", "hi", "--app-server"]).unwrap_err();
    assert_usage_error(&server, &["--print", "--app-server"]);
    let server_eq = parse(&["--app-server", "--print=hi"]).unwrap_err();
    assert_usage_error(&server_eq, &["--print", "--app-server"]);
    let resume = parse(&["--print", "hi", "--resume", "abc"]).unwrap_err();
    assert_usage_error(&resume, &["--print", "--resume"]);
    let resume_before = parse(&["--resume=abc", "-p", "hi"]).unwrap_err();
    assert_usage_error(&resume_before, &["--print", "--resume"]);
    let existing = parse(&["--resume", "abc", "--app-server"]).unwrap_err();
    assert_usage_error(&existing, &["--resume", "--app-server"]);
}

#[test]
fn usage_documents_headless_mode() {
    let text = usage();
    for needle in [
        "-p, --print <prompt>",
        "--output-format <fmt>",
        "--session <id>",
        "--model <id>",
        "--permission-mode <mode>",
        "HEADLESS:",
        "fail closed",
        "approval",
        "denied",
        "--permission-mode bypass",
        "--permission-mode accept-edits",
    ] {
        assert!(text.contains(needle), "usage missing `{needle}`:\n{text}");
    }
}

#[test]
fn binary_help_mentions_headless_flags() {
    let output = Command::new(env!("CARGO_BIN_EXE_loom"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    for needle in ["--print", "--output-format", "HEADLESS"] {
        assert!(
            stdout.contains(needle),
            "help missing `{needle}`:\n{stdout}"
        );
    }
}

#[test]
fn binary_invalid_args_exit_code_2() {
    let output = Command::new(env!("CARGO_BIN_EXE_loom"))
        .arg("--print")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("usage"), "stderr missing usage:\n{stderr}");
}
