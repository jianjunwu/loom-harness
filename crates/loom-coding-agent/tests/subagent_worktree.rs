use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride, SubagentSettings, WorktreeCleanup};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent,
    Role, StopReason, Usage,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
        },
    );
    config
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_calls(calls: Vec<(&str, &str, Value)>) -> Vec<ModelEvent> {
    let content = calls
        .into_iter()
        .map(|(id, name, arguments)| ContentBlock::tool_call(id, name, arguments))
        .collect();
    vec![ModelEvent::Message(Message {
        provider: None,
        model: None,
        role: Role::Assistant,
        content,
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(Usage::default()),
    })]
}

fn delegate_results(session: &CodingSession) -> Vec<(String, bool)> {
    let projected = session.project().unwrap();
    let mut results = Vec::new();
    for message in projected
        .iter()
        .filter(|message| message.role == Role::Tool)
    {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } = block
                && tool_name.as_deref() == Some("delegate")
            {
                let text = content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((text, *is_error));
            }
        }
    }
    results
}

fn child_session_id(result_text: &str) -> String {
    result_text
        .lines()
        .find_map(|line| line.strip_prefix("subagent session: "))
        .expect("delegate result names the child session")
        .trim()
        .to_string()
}

fn worktree_path_from_result(result_text: &str) -> PathBuf {
    result_text
        .lines()
        .find_map(|line| line.strip_prefix("worktree: "))
        .map(|line| PathBuf::from(line.trim()))
        .expect("delegate result names the worktree path")
}

fn git(workspace: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);
    (dir, workspace)
}

fn worktree_entries(workspace: &Path) -> Vec<PathBuf> {
    let root = workspace.join(".loom").join("worktrees");
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if entry.file_type().unwrap().is_dir() {
                paths.push(entry.path());
            }
        }
    }
    paths
}

fn runtime_worktree_registered(workspace: &Path, child_id: &str) -> bool {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout).contains(child_id)
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

#[test]
fn worktree_cleanup_config_parses_merges_and_resolves() {
    let parsed: Config = toml::from_str(
        r#"
[subagent]
worktree_cleanup = "clean_on_success"
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.subagent.worktree_cleanup,
        Some(WorktreeCleanup::CleanOnSuccess)
    );
    assert_eq!(
        parsed.subagent.resolved_worktree_cleanup(),
        WorktreeCleanup::CleanOnSuccess
    );
    assert_eq!(
        SubagentSettings::default().resolved_worktree_cleanup(),
        WorktreeCleanup::Keep
    );
    let clean: Config = toml::from_str(
        r#"
[subagent]
worktree_cleanup = "clean"
"#,
    )
    .unwrap();
    assert_eq!(
        clean.subagent.resolved_worktree_cleanup(),
        WorktreeCleanup::Clean
    );
    let keep: Config = toml::from_str(
        r#"
[subagent]
worktree_cleanup = "keep"
"#,
    )
    .unwrap();
    assert_eq!(
        keep.subagent.resolved_worktree_cleanup(),
        WorktreeCleanup::Keep
    );
    assert!(toml::from_str::<Config>("[subagent]\nworktree_cleanup = \"nope\"\n").is_err());

    let base = Config {
        trust_project: true,
        subagent: SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: Some(WorktreeCleanup::Clean),
            default_background: None,
            budget: None,
        },
        ..Config::default()
    };
    let overlay = Config {
        subagent: SubagentSettings {
            max_concurrent: Some(1),
            max_turns: None,
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            default_background: None,
            budget: None,
        },
        ..Config::default()
    };
    let merged = base.merged_with(&overlay);
    assert_eq!(merged.subagent.max_concurrent, Some(1));
    assert_eq!(merged.subagent.max_turns, Some(5));
    assert_eq!(
        merged.subagent.worktree_cleanup,
        Some(WorktreeCleanup::Clean)
    );
    let override_cleanup = Config {
        subagent: SubagentSettings {
            worktree_cleanup: Some(WorktreeCleanup::CleanOnSuccess),
            default_background: None,
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    assert_eq!(
        base.merged_with(&override_cleanup)
            .subagent
            .worktree_cleanup,
        Some(WorktreeCleanup::CleanOnSuccess)
    );
}

#[tokio::test]
async fn failed_worktree_creation_leaves_no_child_session_or_metadata() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("not-a-repo");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true}),
        )]),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider).unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].0);
    assert!(
        results[0].0.contains("delegation failed:"),
        "{}",
        results[0].0
    );
    assert_eq!(
        session.sessions().unwrap().len(),
        1,
        "failed worktree creation must not leave an orphan child session"
    );
    assert!(
        worktree_entries(&workspace).is_empty(),
        "no worktree should exist after failed creation"
    );
}

#[tokio::test]
async fn worktree_diff_summary_does_not_mutate_real_index() {
    let (_dir, workspace) = git_repo();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider).unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "{}", results[0].0);
    assert!(results[0].0.contains("new.txt"), "{}", results[0].0);
    assert!(
        results[0].0.contains("--- subagent diff ---"),
        "{}",
        results[0].0
    );
    let worktree = worktree_path_from_result(&results[0].0);
    let status = git(&worktree, &["status", "--porcelain"]);
    assert_eq!(status, "?? new.txt\n", "{status}");
    let staged = git(&worktree, &["diff", "--cached", "--name-only"]);
    assert!(staged.trim().is_empty(), "real index was mutated: {staged}");
    assert!(worktree.exists());
}

#[tokio::test]
async fn clean_on_success_removes_worktree_and_keeps_diff_summary() {
    let (_dir, workspace) = git_repo();
    let mut config = test_config();
    config.subagent.worktree_cleanup = Some(WorktreeCleanup::CleanOnSuccess);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::new_with_provider(&workspace, config, provider).unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "{}", results[0].0);
    assert!(results[0].0.contains("wrote"), "{}", results[0].0);
    assert!(results[0].0.contains("new.txt"), "{}", results[0].0);
    assert!(
        results[0].0.contains("--- subagent diff ---"),
        "{}",
        results[0].0
    );
    let worktree = worktree_path_from_result(&results[0].0);
    let child_id = child_session_id(&results[0].0);
    assert!(!worktree.exists(), "{}", worktree.display());
    assert!(!runtime_worktree_registered(&workspace, &child_id));
}

#[tokio::test]
async fn clean_on_success_keeps_worktree_on_child_failure() {
    let (_dir, workspace) = git_repo();
    let mut config = test_config();
    config.subagent.worktree_cleanup = Some(WorktreeCleanup::CleanOnSuccess);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "fail", "worktree": true}),
        )]),
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::InvalidRequest,
            "child boom",
        ))],
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::new_with_provider(&workspace, config, provider).unwrap();

    assert_eq!(
        run(&mut session, "delegate failing work").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].0);
    let kept = worktree_entries(&workspace);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(kept[0].is_dir());
    assert!(runtime_worktree_registered(
        &workspace,
        kept[0].file_name().unwrap().to_str().unwrap()
    ));
}

#[tokio::test]
async fn clean_removes_worktree_on_child_failure() {
    let (_dir, workspace) = git_repo();
    let mut config = test_config();
    config.subagent.worktree_cleanup = Some(WorktreeCleanup::Clean);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "fail", "worktree": true}),
        )]),
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::InvalidRequest,
            "child boom",
        ))],
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::new_with_provider(&workspace, config, provider).unwrap();

    assert_eq!(
        run(&mut session, "delegate failing work").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].0);
    assert!(
        worktree_entries(&workspace).is_empty(),
        "{:?}",
        worktree_entries(&workspace)
    );
}
