mod app_server_support;

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use app_server_support::{create_session, spawn_server, test_config};
use loom_coding_agent::config::Config;
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        Self {
            _lock: lock,
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in this binary serializes environment access
            // through `ENV_LOCK`.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn isolated_env() -> (tempfile::TempDir, EnvGuard) {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join(".config/loom");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut env = EnvGuard::new();
    env.set("HOME", dir.path());
    env.set("LOOM_CONFIG_DIR", &config_dir);
    (dir, env)
}

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".loom")).unwrap();
    (dir, ws)
}

fn project_config() -> Config {
    let mut config = test_config();
    config.trust_project = true;
    config
}

fn write_fixtures(workspace: &Path) {
    let skill_dir = workspace.join(".loom/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nInspect the diff carefully.\n",
    )
    .unwrap();
    let prompt_dir = workspace.join(".loom/prompts");
    std::fs::create_dir_all(&prompt_dir).unwrap();
    std::fs::write(
        prompt_dir.join("summarize.md"),
        "---\ndescription: Summarize a topic\n---\nSummarize $1 in ${2:-one line}.\n",
    )
    .unwrap();
    #[cfg(feature = "scripting")]
    {
        let extension_dir = workspace.join(".loom/extensions");
        std::fs::create_dir_all(&extension_dir).unwrap();
        std::fs::write(
            extension_dir.join("hello.lua"),
            r#"
loom.register_command{
  name = "hello",
  description = "Greet someone",
  execute = function(args, ctx) return "hi " .. args end,
}
"#,
        )
        .unwrap();
    }
}

#[tokio::test]
async fn command_methods_match_repl_resolution_over_app_server() {
    let (_env_dir, _env) = isolated_env();
    let (_dir, ws) = workspace();
    write_fixtures(&ws);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut client, _handle) = spawn_server(&ws, project_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let listed = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    let commands = listed["commands"].as_array().expect("commands array");
    let entry = |name: &str| {
        commands
            .iter()
            .find(|command| command["name"] == name)
            .unwrap_or_else(|| panic!("missing command {name}: {commands:?}"))
    };
    let skill = entry("review");
    assert_eq!(skill["kind"], "skill");
    assert_eq!(skill["description"], "Review changes");
    let template = entry("summarize");
    assert_eq!(template["kind"], "template");
    assert_eq!(template["description"], "Summarize a topic");
    let mcp = entry("mcp");
    assert_eq!(mcp["kind"], "extension");
    assert_eq!(mcp["source"], "builtin");

    // Built-in command registered in the builtins snapshot runs normally
    // through command/run and reports MCP status.
    let mcp_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "mcp", "arguments": ""}),
        )
        .await;
    let mcp_output = mcp_result["output"].as_str().expect("mcp output");
    assert!(
        mcp_output.contains("no MCP servers configured"),
        "{mcp_output}"
    );
    assert!(mcp_output.contains("mcp.json"), "{mcp_output}");

    let skill_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "review", "arguments": ""}),
        )
        .await;
    assert_eq!(skill_result["output"], "Inspect the diff carefully.");

    let template_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "summarize", "arguments": "rust"}),
        )
        .await;
    assert_eq!(template_result["output"], "Summarize rust in one line.");

    let unknown = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "missing", "arguments": ""}),
        )
        .await;
    assert_eq!(unknown["code"], -32002);
    assert_eq!(unknown["data"]["kind"], "not_found");
    assert_eq!(unknown["message"], "unknown command: missing");

    #[cfg(feature = "scripting")]
    {
        let extension = entry("hello");
        assert_eq!(extension["kind"], "extension");
        assert_ne!(extension["source"], "builtin");
        let extension_result = client
            .call(
                "command/run",
                json!({"session_id": session_id, "name": "hello", "arguments": "bob"}),
            )
            .await;
        assert_eq!(extension_result["output"], "hi bob");
    }
}
