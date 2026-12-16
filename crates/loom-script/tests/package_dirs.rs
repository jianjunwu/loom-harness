use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{CancellationToken, ContentBlock, ToolContext};
use loom_script::{ExtensionHost, ExtensionOptions, HostCapabilities};
use serde_json::json;
use tempfile::tempdir;

fn tool_source(name: &str, output: &str) -> String {
    format!(
        "loom.register_tool{{ name = \"{name}\", execute = function(args, ctx) return \"{output}\" end }}\n"
    )
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_package(dir: &Path, manifest: &str, entry: &str, source: &str) {
    write_file(&dir.join("manifest.toml"), manifest);
    write_file(&dir.join(entry), source);
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
    }
}

fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

fn tool_names(host: &ExtensionHost) -> Vec<String> {
    host.current()
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

#[tokio::test]
async fn explicit_package_dirs_load_after_extension_dirs_in_order_and_watch_files() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let ext_dir = workspace.join(".loom/extensions");
    write_file(
        &ext_dir.join("loose.lua"),
        &format!(
            "{}{}",
            tool_source("loose_tool", "loose"),
            tool_source("shared", "loose")
        ),
    );
    let user_pkg: PathBuf = dir.path().join("user/alpha/1.0.0");
    write_package(
        &user_pkg,
        "name = \"alpha\"\nversion = \"1.0.0\"\nrequires = [\"tool:register\"]\n",
        "main.lua",
        &format!(
            "{}{}",
            tool_source("user_tool", "user"),
            tool_source("shared", "user")
        ),
    );
    let project_pkg = dir.path().join("project/beta/0.1.0");
    write_package(
        &project_pkg,
        "name = \"beta\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        "main.lua",
        &format!(
            "{}{}",
            tool_source("project_tool", "project"),
            tool_source("shared", "project")
        ),
    );

    let host = ExtensionHost::load_with_options(
        &workspace,
        None,
        ExtensionOptions::default().with_package_dirs(vec![user_pkg.clone(), project_pkg.clone()]),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let names = tool_names(&host);
    for expected in ["loose_tool", "user_tool", "project_tool", "shared"] {
        assert!(names.contains(&expected.to_string()), "{names:?}");
    }
    // Later package directories override earlier registrations by name.
    let shared = host
        .current()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "shared")
        .expect("shared tool");
    assert_eq!(
        text_of(&shared.execute(json!({}), tool_ctx("shared")).await),
        "project"
    );
    assert!(!host.reload_if_changed());

    // Editing an entry script inside an explicit package dir triggers reload.
    write_file(
        &project_pkg.join("main.lua"),
        &format!(
            "{}{}",
            tool_source("project_tool", "project"),
            tool_source("shared", "project-v2")
        ),
    );
    assert!(host.reload_if_changed());
    let shared = host
        .current()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "shared")
        .expect("shared tool");
    assert_eq!(
        text_of(&shared.execute(json!({}), tool_ctx("shared")).await),
        "project-v2"
    );
    assert!(!host.reload_if_changed());

    // Adding a bundled resource file inside a package dir changes the
    // fingerprint and triggers a reload even though scripts did not change.
    write_file(
        &user_pkg.join("skills/guide/SKILL.md"),
        "---\nname: guide\ndescription: Guide\n---\nBody\n",
    );
    assert!(host.reload_if_changed());
    assert_eq!(host.current().generation(), 3);
    assert!(!host.reload_if_changed());
}

#[test]
fn invalid_explicit_package_dirs_are_recorded_and_skipped() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();

    let bad_capability = dir.path().join("bad_capability");
    write_package(
        &bad_capability,
        "name = \"bad_capability\"\nversion = \"1.0.0\"\nrequires = [\"tool:missing\"]\n",
        "main.lua",
        &tool_source("bad_capability_tool", "x"),
    );
    let bad_api = dir.path().join("bad_api");
    write_package(
        &bad_api,
        "name = \"bad_api\"\nversion = \"1.0.0\"\napi_version = \"99\"\n",
        "main.lua",
        &tool_source("bad_api_tool", "x"),
    );
    let missing_manifest = dir.path().join("missing_manifest");
    write_file(
        &missing_manifest.join("main.lua"),
        &tool_source("missing_tool", "x"),
    );
    let good = dir.path().join("good");
    write_package(
        &good,
        "name = \"good\"\nversion = \"1.0.0\"\nrequires = [\"mode:plan\", \"tool:register\"]\n",
        "main.lua",
        &tool_source("good_tool", "good"),
    );

    let host = ExtensionHost::load_with_options(
        &workspace,
        None,
        ExtensionOptions::default().with_package_dirs(vec![
            bad_capability,
            bad_api,
            missing_manifest,
            good.clone(),
        ]),
    );
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 4, "{errors:?}");
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("missing requirement: tool:missing")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("requires extension API")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("failed to read manifest")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("missing requirement: mode:plan")),
        "{errors:?}"
    );
    assert!(tool_names(&host).is_empty());

    let host = ExtensionHost::load_with_options(
        &workspace,
        None,
        ExtensionOptions::default()
            .with_host_capabilities(HostCapabilities::standard().with_modes(["plan"]))
            .with_package_dirs(vec![good]),
    );
    assert_eq!(tool_names(&host), vec!["good_tool".to_string()]);
}

#[test]
fn package_manifest_sha256_is_verified_on_load() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = tool_source("checked", "ok");
    // sha256 of the exact `source` bytes above.
    let digest = "c781db42e6c457280728a078cca70ea70815c77333194b73ba79270e80841af0";

    let mismatched = dir.path().join("mismatched");
    write_package(
        &mismatched,
        &format!(
            "name = \"mismatched\"\nversion = \"1.0.0\"\nrequires = [\"tool:register\"]\nsha256 = \"{}\"\n",
            "0".repeat(64)
        ),
        "main.lua",
        &source,
    );
    let matched = dir.path().join("matched");
    write_package(
        &matched,
        &format!(
            "name = \"matched\"\nversion = \"1.0.0\"\nrequires = [\"tool:register\"]\nsha256 = \"{}\"\n",
            digest.to_ascii_uppercase()
        ),
        "main.lua",
        &source,
    );

    let host = ExtensionHost::load_with_options(
        &workspace,
        None,
        ExtensionOptions::default().with_package_dirs(vec![mismatched, matched]),
    );
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(tool_names(&host), vec!["checked".to_string()], "{errors:?}");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("sha256 mismatch"), "{errors:?}");
}

#[cfg(unix)]
#[test]
fn symlinked_extension_roots_are_skipped_like_fingerprinting() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let real = dir.path().join("real_extensions");
    write_file(
        &real.join("linked.lua"),
        &tool_source("linked_root_tool", "linked"),
    );
    fs::create_dir_all(workspace.join(".loom")).unwrap();
    symlink(&real, workspace.join(".loom/extensions")).unwrap();
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    symlink(&real, config_dir.join("extensions")).unwrap();

    let host = ExtensionHost::load_with_options(
        &workspace,
        Some(config_dir.clone()),
        ExtensionOptions::default(),
    );
    let set = host.current();
    assert!(set.tools().is_empty(), "{:?}", tool_names(&host));
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
}

#[cfg(unix)]
#[test]
fn symlinked_package_directory_and_manifest_are_rejected() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let real = dir.path().join("real");
    write_package(
        &real,
        "name = \"real\"\nversion = \"1.0.0\"\n",
        "main.lua",
        &tool_source("real_tool", "real"),
    );
    let linked_dir = dir.path().join("linked");
    symlink(&real, &linked_dir).unwrap();

    let linked_manifest = dir.path().join("linked_manifest");
    fs::create_dir_all(&linked_manifest).unwrap();
    symlink(
        real.join("manifest.toml"),
        linked_manifest.join("manifest.toml"),
    )
    .unwrap();
    write_file(
        &linked_manifest.join("main.lua"),
        &tool_source("linked_manifest_tool", "x"),
    );

    let host = ExtensionHost::load_with_options(
        &workspace,
        None,
        ExtensionOptions::default().with_package_dirs(vec![linked_dir, linked_manifest]),
    );
    let set = host.current();
    assert!(set.tools().is_empty());
    let errors = set.load_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|error| error.message.contains("must not be a symbolic link")),
        "{errors:?}"
    );
}
