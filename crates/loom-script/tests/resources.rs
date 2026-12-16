use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_core::LoomError;
use loom_script::{
    EntrySink, ExtensionHost, ExtensionOptions, RegisteredSkill, RegisteredTemplate,
};
use serde_json::{Value, json};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    write_file(
        &workspace.join(".loom").join("extensions").join(name),
        source,
    );
}

#[derive(Default)]
struct RecordingSink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingSink {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

impl EntrySink for RecordingSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

#[tokio::test]
async fn skills_templates_and_commands_are_exposed_and_executable() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "resources.lua",
        r#"
loom.register_skill{
  name = "review",
  description = "Review code",
  instructions = "Inspect the diff and report risks.",
}
loom.register_template{
  name = "summarize",
  description = "Summarize $1",
  template = "Summarize $1 in ${2:-one sentence}.",
}
loom.register_command{
  name = "hello",
  description = "Greets and records",
  execute = function(args, ctx)
    local id = ctx.append_entry{ namespace = "commands", data = { args = args } }
    return "hello " .. args .. ":" .. id
  end,
}
"#,
    );
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let host = ExtensionHost::load_with_options(
        dir.path(),
        None,
        ExtensionOptions::default()
            .with_entry_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(
        set.skills(),
        vec![RegisteredSkill::new(
            "review",
            "Review code",
            "Inspect the diff and report risks.",
        )]
    );
    assert_eq!(
        set.templates(),
        vec![RegisteredTemplate::new(
            "summarize",
            "Summarize $1",
            "Summarize $1 in ${2:-one sentence}.",
        )]
    );
    let commands = set.commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "hello");
    assert_eq!(commands[0].description, "Greets and records");

    assert_eq!(
        set.run_command("hello", "world").await.unwrap(),
        Some("hello world:entry-1".to_string())
    );
    assert_eq!(set.run_command("missing", "").await.unwrap(), None);
    assert_eq!(
        sink.entries(),
        vec![("commands".to_string(), json!({"args": "world"}))]
    );
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn skills_and_templates_override_by_name_across_extensions() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "a_first.lua",
        r#"
loom.register_skill{ name = "shared", description = "first", instructions = "one" }
loom.register_template{ name = "shared", description = "first", template = "one" }
"#,
    );
    write_script(
        dir.path(),
        "b_second.lua",
        r#"
loom.register_skill{ name = "shared", description = "second", instructions = "two" }
loom.register_template{ name = "shared", description = "second", template = "two" }
"#,
    );
    let host = ExtensionHost::load_with_options(
        dir.path(),
        None,
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert_eq!(
        set.skills(),
        vec![RegisteredSkill::new("shared", "second", "two")]
    );
    assert_eq!(
        set.templates(),
        vec![RegisteredTemplate::new("shared", "second", "two")]
    );
}

#[test]
fn package_manifest_grants_resource_registration_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".loom").join("extensions").join("pkg");
    write_file(
        &root.join("manifest.toml"),
        r#"name = "pkg"
version = "0.2.0"
api_version = ">=1,<2"
entry = "main.lua"
requires = ["skill:register", "template:register", "command:register"]
"#,
    );
    write_file(
        &root.join("main.lua"),
        r#"
loom.register_skill{ name = "pkg_skill", instructions = "pkg" }
loom.register_template{ name = "pkg_template", template = "pkg $1" }
loom.register_command{ name = "pkg_cmd", execute = function() return "pkg" end }
"#,
    );
    let host = ExtensionHost::load_with_options(
        dir.path(),
        None,
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(set.skills().len(), 1);
    assert_eq!(set.templates().len(), 1);
    assert_eq!(set.commands().len(), 1);
    let info = &set.extensions()[0];
    assert_eq!(info.name, "pkg");
    assert_eq!(info.version, "0.2.0");
    assert_eq!(
        info.capabilities,
        vec![
            "skill:register".to_string(),
            "template:register".to_string(),
            "command:register".to_string(),
        ]
    );
    assert!(info.errors.is_empty(), "{:?}", info.errors);
}
