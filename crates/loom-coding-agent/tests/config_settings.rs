use std::time::Duration;

use loom_coding_agent::config::{
    Config, DEFAULT_MAX_CONTEXT_IMAGES, DEFAULT_READ_MAX_IMAGE_BYTES, MediaSettings, RetrySettings,
    ToolsSettings,
};

fn parse(toml_str: &str) -> Config {
    toml::from_str(toml_str).expect("valid config TOML")
}

#[test]
fn retry_settings_parse_defaults_and_resolve() {
    let parsed = parse(
        r#"
[retry]
max_retries = 5
initial_backoff_ms = 250
max_backoff_ms = 4000
jitter = false
"#,
    );
    assert_eq!(
        parsed.retry,
        RetrySettings {
            max_retries: Some(5),
            initial_backoff_ms: Some(250),
            max_backoff_ms: Some(4000),
            jitter: Some(false),
        }
    );
    let resolved = parsed.retry.resolved();
    assert_eq!(resolved.max_retries, 5);
    assert_eq!(resolved.initial_backoff, Duration::from_millis(250));
    assert_eq!(resolved.max_backoff, Duration::from_millis(4000));
    assert!(!resolved.jitter);

    let defaults = RetrySettings::default().resolved();
    assert_eq!(defaults.max_retries, 3);
    assert_eq!(defaults.initial_backoff, Duration::from_millis(500));
    assert_eq!(defaults.max_backoff, Duration::from_millis(30_000));
    assert!(defaults.jitter);

    let partial = RetrySettings {
        max_retries: Some(1),
        ..RetrySettings::default()
    }
    .resolved();
    assert_eq!(partial.max_retries, 1);
    assert_eq!(partial.initial_backoff, defaults.initial_backoff);
    assert_eq!(partial.max_backoff, defaults.max_backoff);
    assert!(partial.jitter);
}

#[test]
fn tools_settings_parse_and_resolve_timeout() {
    let parsed = parse(
        r#"
[tools]
default_timeout_ms = 10000

[tools.timeouts]
bash = 2000
"#,
    );
    assert_eq!(parsed.tools.default_timeout_ms, Some(10_000));
    assert_eq!(parsed.tools.timeouts.get("bash"), Some(&2000));
    assert_eq!(
        parsed.tools.resolve_timeout("bash"),
        Some(Duration::from_millis(2000))
    );
    assert_eq!(
        parsed.tools.resolve_timeout("grep"),
        Some(Duration::from_millis(10_000))
    );

    let per_tool_only = ToolsSettings {
        default_timeout_ms: None,
        timeouts: [("bash".to_string(), 500)].into_iter().collect(),
    };
    assert_eq!(
        per_tool_only.resolve_timeout("bash"),
        Some(Duration::from_millis(500))
    );
    assert_eq!(per_tool_only.resolve_timeout("read"), None);
    assert_eq!(ToolsSettings::default().resolve_timeout("bash"), None);
}

#[test]
fn media_settings_parse_defaults_and_resolve() {
    let parsed = parse(
        r#"
[media]
max_context_images = 2
read_max_image_bytes = 1024
"#,
    );
    assert_eq!(
        parsed.media,
        MediaSettings {
            max_context_images: Some(2),
            read_max_image_bytes: Some(1024),
        }
    );
    assert_eq!(parsed.media.resolved_max_context_images(), 2);
    assert_eq!(parsed.media.resolved_read_max_image_bytes(), 1024);

    let defaults = MediaSettings::default();
    assert_eq!(defaults.resolved_max_context_images(), 5);
    assert_eq!(
        defaults.resolved_max_context_images(),
        DEFAULT_MAX_CONTEXT_IMAGES
    );
    assert_eq!(defaults.resolved_read_max_image_bytes(), 5 * 1024 * 1024);
    assert_eq!(
        defaults.resolved_read_max_image_bytes(),
        DEFAULT_READ_MAX_IMAGE_BYTES
    );
}

#[test]
fn load_paths_merges_retry_tools_and_media_layers() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
[retry]
max_retries = 4
initial_backoff_ms = 100
jitter = true

[tools]
default_timeout_ms = 5000

[tools.timeouts]
write = 400

[media]
max_context_images = 3
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
[retry]
max_backoff_ms = 1500
jitter = false

[tools]
default_timeout_ms = 8000

[tools.timeouts]
bash = 50

[media]
read_max_image_bytes = 2048
"#,
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    let retry = config.retry.resolved();
    assert_eq!(retry.max_retries, 4, "user value preserved");
    assert_eq!(retry.initial_backoff, Duration::from_millis(100));
    assert_eq!(retry.max_backoff, Duration::from_millis(1500));
    assert!(!retry.jitter, "project overlay wins");

    assert_eq!(config.tools.default_timeout_ms, Some(8000));
    assert_eq!(config.tools.timeouts.get("bash"), Some(&50));
    assert_eq!(
        config.tools.timeouts.get("write"),
        Some(&400),
        "per-tool maps merge instead of replacing"
    );
    assert_eq!(
        config.tools.resolve_timeout("grep"),
        Some(Duration::from_millis(8000))
    );

    assert_eq!(config.media.max_context_images, Some(3));
    assert_eq!(config.media.read_max_image_bytes, Some(2048));
    assert_eq!(config.media.resolved_max_context_images(), 3);
    assert_eq!(config.media.resolved_read_max_image_bytes(), 2048);
}
