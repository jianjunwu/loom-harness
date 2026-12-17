use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::{AgentEndReason, AgentEvent};
use loom_core::message::{ContentBlock, Role};
use loom_core::permission::PermissionMode;
use loom_core::prompt::{PromptSection, SystemPrompt};
use loom_core::provider::ModelProvider;
use loom_testing::ScriptedProvider;

use crate::error::EvalError;
use crate::scenario::Scenario;
use crate::tools::builtin_tools;

/// Outcome of running one scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioResult {
    pub name: String,
    pub passed: bool,
    /// Human-readable assertion failures; empty when `passed` is true.
    pub failures: Vec<String>,
}

impl ScenarioResult {
    fn failed(name: impl Into<String>, failure: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            passed: false,
            failures: vec![failure.into()],
        }
    }
}

/// Run one in-memory scenario and evaluate its expectations.
pub async fn run_scenario(scenario: &Scenario) -> ScenarioResult {
    let responses = match scenario.to_scripted_responses() {
        Ok(responses) => responses,
        Err(error) => return ScenarioResult::failed(scenario.name.clone(), error.to_string()),
    };

    let provider = Arc::new(ScriptedProvider::new(responses));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();

    let mut builder = Agent::builder(provider_dyn, "eval-model")
        .tools(builtin_tools())
        .permission_mode(PermissionMode::new(PermissionMode::BYPASS));
    if let Some(system_prompt) = &scenario.system_prompt {
        let mut prompt = SystemPrompt::new();
        prompt.push(PromptSection::new(
            "system",
            "System",
            system_prompt.clone(),
        ));
        builder = builder.system_prompt(prompt);
    }
    if let Some(max_turns) = scenario.max_turns {
        builder = builder.max_turns(max_turns);
    }
    let agent = builder.build();

    let cancel = CancellationToken::new();
    let mut stream = agent.run(Vec::new(), scenario.prompt.clone(), cancel);

    let mut end_reason: Option<AgentEndReason> = None;
    let mut final_text = String::new();
    let mut tool_calls: Vec<String> = Vec::new();
    let mut tool_error_count = 0usize;

    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                // A tool-call-only assistant message must not erase text from
                // an earlier assistant turn; keep the last non-empty text.
                if !text.is_empty() {
                    final_text = text;
                }
            }
            AgentEvent::ToolExecutionStart { tool_name, .. } => tool_calls.push(tool_name),
            AgentEvent::ToolExecutionEnd { is_error, .. } => {
                if is_error {
                    tool_error_count += 1;
                }
            }
            AgentEvent::AgentEnd { reason } => end_reason = Some(reason),
            _ => {}
        }
    }

    let request_count = provider.requests().len();
    let mut failures = Vec::new();
    let expect = &scenario.expect;

    if let Some(expected) = &expect.end_reason {
        match &end_reason {
            Some(actual) if actual == expected => {}
            Some(actual) => failures.push(format!(
                "end_reason: expected {}, got {}",
                end_reason_name(expected),
                end_reason_name(actual)
            )),
            None => failures.push(format!(
                "end_reason: expected {}, got none",
                end_reason_name(expected)
            )),
        }
    }
    if let Some(expected) = &expect.final_text_equals
        && final_text != *expected
    {
        failures.push(format!(
            "final_text_equals: expected {expected:?}, got {final_text:?}"
        ));
    }
    if let Some(needles) = &expect.final_text_contains {
        for needle in needles {
            if !final_text.contains(needle) {
                failures.push(format!(
                    "final_text_contains: expected final text to contain {needle:?}, got {final_text:?}"
                ));
            }
        }
    }
    if let Some(expected) = &expect.tool_calls
        && *expected != tool_calls
    {
        failures.push(format!(
            "tool_calls: expected {expected:?}, got {tool_calls:?}"
        ));
    }
    if let Some(expected) = expect.tool_error_count
        && tool_error_count != expected
    {
        failures.push(format!(
            "tool_error_count: expected {expected}, got {tool_error_count}"
        ));
    }
    if let Some(expected) = expect.request_count
        && request_count != expected
    {
        failures.push(format!(
            "request_count: expected {expected}, got {request_count}"
        ));
    }

    ScenarioResult {
        name: scenario.name.clone(),
        passed: failures.is_empty(),
        failures,
    }
}

fn end_reason_name(reason: &AgentEndReason) -> &'static str {
    match reason {
        AgentEndReason::Completed => "completed",
        AgentEndReason::Cancelled => "cancelled",
        AgentEndReason::Error => "error",
        AgentEndReason::MaxTurns => "max_turns",
    }
}

/// Run every scenario file reachable from `paths`.
///
/// File paths run as-is; directory paths are searched recursively for `*.toml`
/// files in sorted order. Load/read errors become failed [`ScenarioResult`]s so
/// callers can report them alongside assertion failures.
pub async fn run_paths(paths: &[PathBuf]) -> Vec<ScenarioResult> {
    let mut results = Vec::new();
    for path in paths {
        match collect_toml_files(path) {
            Ok(files) => {
                for file in files {
                    match crate::scenario::load_scenario(&file) {
                        Ok(scenario) => results.push(run_scenario(&scenario).await),
                        Err(error) => results.push(ScenarioResult::failed(
                            file.display().to_string(),
                            error.to_string(),
                        )),
                    }
                }
            }
            Err(error) => results.push(ScenarioResult::failed(
                path.display().to_string(),
                error.to_string(),
            )),
        }
    }
    results
}

/// Collect `*.toml` files from a file or directory path (recursive, sorted).
/// Explicit file paths run as-is regardless of extension; symbolic links are
/// rejected so explicit arguments behave like directory traversal.
pub fn collect_toml_files(path: &Path) -> Result<Vec<PathBuf>, EvalError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| EvalError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(EvalError::Invalid {
            path: Some(path.to_path_buf()),
            message: "symbolic links are not supported for eval scenario paths".to_string(),
        });
    }
    if metadata.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !metadata.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    collect_dir(path, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), EvalError> {
    let io_error = |source| EvalError::Io {
        path: dir.to_path_buf(),
        source,
    };
    let entries = std::fs::read_dir(dir).map_err(io_error)?;
    let mut entries: Vec<_> = entries
        .map(|entry| entry.map_err(io_error))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type().map_err(io_error)?;
        if file_type.is_dir() {
            collect_dir(&path, out)?;
        } else if file_type.is_file() && is_toml(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_toml(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"))
}
