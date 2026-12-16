use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::prompt::build_system_prompt;
use loom_coding_agent::session::CodingSession;
use loom_packages::{InstallOptions, PackageConfig, PackageManager, PackageScope};
use loom_protocol::results::CommandKind;
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn toml_list(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("\"{item}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

#[allow(clippy::too_many_arguments)]
fn write_package_source(
    dir: &Path,
    name: &str,
    version: &str,
    requires: &[&str],
    skills: &[&str],
    prompts: &[&str],
    main_lua: &str,
) {
    let mut manifest = format!("name = \"{name}\"\nversion = \"{version}\"\n");
    manifest.push_str("description = \"Test package\"\n");
    if !requires.is_empty() {
        manifest.push_str(&format!("requires = {}\n", toml_list(requires)));
    }
    if !skills.is_empty() {
        manifest.push_str(&format!("skills = {}\n", toml_list(skills)));
    }
    if !prompts.is_empty() {
        manifest.push_str(&format!("prompts = {}\n", toml_list(prompts)));
    }
    write_file(&dir.join("manifest.toml"), &manifest);
    write_file(&dir.join("main.lua"), main_lua);
}

fn test_config(trust_project: bool) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project,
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

fn session_with(workspace: &Path, config: Config) -> (CodingSession, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::new_with_provider(workspace, config, provider.clone()).unwrap();
    (session, provider)
}

fn project_manager(workspace: &Path) -> PackageManager {
    PackageManager::new(
        PackageConfig::new(workspace.join("config"), workspace).with_project_trusted(true),
    )
}

async fn install_project(workspace: &Path, source: &Path) {
    project_manager(workspace)
        .install(
            PackageScope::Project,
            &format!("local:{}", source.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap();
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

const PACKAGE_TOOL: &str = r#"
loom.register_tool{
  name = "pkg_tool",
  description = "Package tool",
  execute = function(args, ctx) return "from-package" end,
}
"#;

#[tokio::test]
async fn installed_package_loads_extension_and_bundled_resources() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/demo-pkg");
    write_package_source(
        &source,
        "demo-pkg",
        "1.0.0",
        &["tool:register"],
        &["skills/guide", "skills/inline.md"],
        &["prompts/review.md"],
        PACKAGE_TOOL,
    );
    write_file(
        &source.join("skills/guide/SKILL.md"),
        "---\nname: pkg-guide\ndescription: Package guide\n---\nUse the package guide.\n",
    );
    write_file(
        &source.join("skills/inline.md"),
        "---\nname: pkg-inline\ndescription: Inline skill\n---\nInline body.\n",
    );
    write_file(
        &source.join("prompts/review.md"),
        "---\ndescription: Package review\n---\nReview $1 carefully.\n",
    );

    // Disk resources are overridden by same-named bundled package entries.
    write_file(
        &workspace.join(".loom/skills/pkg-guide/SKILL.md"),
        "---\nname: pkg-guide\ndescription: Disk guide\n---\nDisk body.\n",
    );
    write_file(
        &workspace.join(".loom/prompts/review.md"),
        "---\ndescription: Disk review\n---\nDisk review body.\n",
    );

    install_project(&workspace, &source).await;
    assert!(
        workspace
            .join(".loom/packages/demo-pkg/1.0.0/manifest.toml")
            .is_file()
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let resources = session.resources().clone();
    let guide = resources.skill("pkg-guide").expect("bundled dir skill");
    assert_eq!(guide.description, "Package guide");
    assert_eq!(guide.body, "Use the package guide.");
    let inline = resources.skill("pkg-inline").expect("bundled file skill");
    assert_eq!(inline.description, "Inline skill");
    let review = resources.template("review").expect("bundled prompt");
    assert_eq!(review.description.as_deref(), Some("Package review"));
    assert_eq!(review.render_args("diff"), "Review diff carefully.");

    let prompt = build_system_prompt(&workspace, &[], &resources);
    assert!(prompt.contains("- pkg-guide: Package guide"), "{prompt}");
    assert!(prompt.contains("- pkg-inline: Inline skill"), "{prompt}");

    let commands = session.command_infos();
    let by_name: Vec<(&str, CommandKind)> = commands
        .iter()
        .map(|info| (info.name.as_str(), info.kind))
        .collect();
    assert!(
        by_name.contains(&("pkg-guide", CommandKind::Skill)),
        "{by_name:?}"
    );
    assert!(
        by_name.contains(&("pkg-inline", CommandKind::Skill)),
        "{by_name:?}"
    );
    assert!(
        by_name.contains(&("review", CommandKind::Template)),
        "{by_name:?}"
    );

    assert_eq!(
        session.run_command("pkg-guide", "").await.unwrap(),
        "Use the package guide."
    );
    assert_eq!(
        session.run_command("review", "src").await.unwrap(),
        "Review src carefully."
    );

    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"pkg_tool".to_string()), "{names:?}");
        let (_, extensions) = session.extension_infos();
        assert!(
            extensions.iter().any(|info| info.name == "demo-pkg"),
            "{extensions:?}"
        );
    }
    #[cfg(not(feature = "scripting"))]
    {
        assert!(!tool_names(&session).contains(&"pkg_tool".to_string()));
    }

    let errors = session.take_extension_errors();
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn reload_picks_up_package_install_file_edits_and_remove() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/reload-pkg");
    write_package_source(
        &source,
        "reload-pkg",
        "1.0.0",
        &["tool:register"],
        &["skills/reload-skill.md"],
        &["prompts/reload-prompt.md"],
        r#"
loom.register_tool{
  name = "reload_tool",
  description = "Reload tool",
  execute = function(args, ctx) return "loaded" end,
}
"#,
    );
    write_file(
        &source.join("skills/reload-skill.md"),
        "---\nname: reload-skill\ndescription: Reload skill\n---\nSkill v1.\n",
    );
    write_file(
        &source.join("prompts/reload-prompt.md"),
        "---\ndescription: Reload prompt\n---\nPrompt v1 $1.\n",
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    assert!(session.resources().skill("reload-skill").is_none());
    assert!(session.resources().template("reload-prompt").is_none());
    assert!(!session.reload_extensions());

    install_project(&workspace, &source).await;
    assert!(session.reload_extensions());
    assert_eq!(
        session.resources().skill("reload-skill").unwrap().body,
        "Skill v1."
    );
    assert_eq!(
        session.run_command("reload-prompt", "now").await.unwrap(),
        "Prompt v1 now."
    );
    #[cfg(feature = "scripting")]
    assert!(
        tool_names(&session).contains(&"reload_tool".to_string()),
        "{:?}",
        tool_names(&session)
    );
    assert!(!session.reload_extensions(), "reload is idempotent");

    let installed = workspace.join(".loom/packages/reload-pkg/1.0.0");
    write_file(
        &installed.join("prompts/reload-prompt.md"),
        "---\ndescription: Reload prompt\n---\nPrompt v2 $1.\n",
    );
    assert!(session.reload_extensions());
    assert_eq!(
        session.run_command("reload-prompt", "now").await.unwrap(),
        "Prompt v2 now."
    );
    assert!(!session.reload_extensions());

    write_file(
        &installed.join("skills/reload-skill.md"),
        "---\nname: reload-skill\ndescription: Reload skill\n---\nSkill v2.\n",
    );
    assert!(session.reload_extensions());
    assert_eq!(
        session.resources().skill("reload-skill").unwrap().body,
        "Skill v2."
    );

    let removed = project_manager(&workspace)
        .remove(PackageScope::Project, "reload-pkg")
        .unwrap();
    assert_eq!(removed.name, "reload-pkg");
    assert!(session.reload_extensions());
    assert!(session.resources().skill("reload-skill").is_none());
    assert!(session.resources().template("reload-prompt").is_none());
    #[cfg(feature = "scripting")]
    assert!(!tool_names(&session).contains(&"reload_tool".to_string()));
    assert!(!session.reload_extensions());
}

#[test]
fn untrusted_project_packages_are_not_discovered() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let package = workspace.join(".loom/packages/untrusted/1.0.0");
    write_file(
        &package.join("manifest.toml"),
        "name = \"untrusted\"\nversion = \"1.0.0\"\nskills = [\"s.md\"]\n",
    );
    write_file(&package.join("main.lua"), "");
    write_file(
        &package.join("s.md"),
        "---\nname: untrusted-skill\ndescription: Untrusted\n---\nBody.\n",
    );

    let (session, _provider) = session_with(&workspace, test_config(false));
    assert!(session.resources().skill("untrusted-skill").is_none());
}

#[test]
fn invalid_bundled_resources_and_escapes_are_reported_without_crashing() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();

    // A valid manifest with one good and several broken bundled paths.
    let bad = workspace.join(".loom/packages/bad-pkg/1.0.0");
    write_file(
        &bad.join("manifest.toml"),
        "name = \"bad-pkg\"\nversion = \"1.0.0\"\nskills = [\"skills/ok.md\", \"skills/link.md\", \"skills/missing.md\"]\nprompts = [\"prompts/not-markdown.txt\"]\n",
    );
    write_file(&bad.join("main.lua"), "");
    write_file(
        &bad.join("skills/ok.md"),
        "---\nname: ok-skill\ndescription: Ok\n---\nOk body.\n",
    );
    let outside = dir.path().join("outside.md");
    write_file(
        &outside,
        "---\nname: escaped-skill\ndescription: Escaped\n---\nEscaped body.\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, bad.join("skills/link.md")).unwrap();
    write_file(&bad.join("prompts/not-markdown.txt"), "plain text");

    // A manifest with a lexical traversal path is rejected by manifest parsing
    // and skipped during discovery.
    let traversal = workspace.join(".loom/packages/escape-pkg/1.0.0");
    write_file(
        &traversal.join("manifest.toml"),
        "name = \"escape-pkg\"\nversion = \"1.0.0\"\nskills = [\"../outside.md\"]\n",
    );
    write_file(&traversal.join("main.lua"), "");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real = dir.path().join("linked-source");
        write_file(
            &real.join("manifest.toml"),
            "name = \"linked-pkg\"\nversion = \"1.0.0\"\nskills = [\"s.md\"]\n",
        );
        write_file(&real.join("main.lua"), "");
        write_file(
            &real.join("s.md"),
            "---\nname: linked-skill\ndescription: Linked\n---\nLinked body.\n",
        );
        symlink(&real, workspace.join(".loom/packages/linked-pkg")).unwrap();

        let manifest_link = workspace.join(".loom/packages/linked-manifest/1.0.0");
        write_file(&manifest_link.join("main.lua"), "");
        symlink(
            real.join("manifest.toml"),
            manifest_link.join("manifest.toml"),
        )
        .unwrap();
    }

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let resources = session.resources().clone();
    assert!(resources.skill("ok-skill").is_some());
    assert!(resources.skill("escaped-skill").is_none());
    assert!(resources.skill("linked-skill").is_none());
    assert!(resources.skill("ok-skill").is_some());

    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(
        errors.iter().any(|error| error.contains("missing.md")),
        "{joined}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("bundled prompt must be a markdown file")),
        "{joined}"
    );
    #[cfg(unix)]
    assert!(
        errors
            .iter()
            .any(|error| error.contains("symbolic links are not allowed")),
        "{joined}"
    );
    assert!(
        !errors.iter().any(|error| error.contains("escaped-skill")),
        "escape-pkg manifest must be skipped: {joined}"
    );
    assert!(session.take_extension_errors().is_empty());
}

#[test]
fn packages_registry_is_user_layer_only() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    write_file(
        &user_path,
        "[packages]\nregistry = \"file:///tmp/user-index.json\"\n",
    );
    write_file(
        &project_path,
        "[packages]\nregistry = \"/tmp/project-index.json\"\n",
    );

    let both = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(
        both.packages.registry.as_deref(),
        Some("file:///tmp/user-index.json")
    );
    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert!(project_only.packages.registry.is_none());
}
