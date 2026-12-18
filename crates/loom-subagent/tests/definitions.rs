use loom_core::{ErrorKind, PermissionMode};
use loom_subagent::{SubagentDefinition, SubagentRegistry, validate_definition};

#[test]
fn default_and_named_helpers_build_sparse_definitions() {
    let default = SubagentDefinition::default();
    assert_eq!(default.name, "default");
    assert!(default.description.is_empty());
    assert_eq!(default.prompt, None);
    assert_eq!(default.model, None);
    assert_eq!(default.tools, None);
    assert!(default.disallowed_tools.is_empty());
    assert_eq!(default.permission_mode, None);
    assert_eq!(default.max_turns, None);
    assert_eq!(default.timeout_ms, None);
    assert!(default.validate().is_ok());

    let builder = SubagentDefinition::named("reviewer")
        .with_description("reviews diffs")
        .with_prompt("Be strict.")
        .with_model("anthropic/claude-haiku")
        .with_tools(vec!["read".to_string(), "grep".to_string()])
        .with_disallowed_tools(vec!["bash".to_string()])
        .with_permission_mode(PermissionMode::new(PermissionMode::DONT_ASK))
        .with_max_turns(4)
        .with_timeout_ms(1500);
    assert_eq!(builder.name, "reviewer");
    assert_eq!(builder.description, "reviews diffs");
    assert_eq!(builder.prompt.as_deref(), Some("Be strict."));
    assert_eq!(builder.model.as_deref(), Some("anthropic/claude-haiku"));
    assert_eq!(
        builder.tools,
        Some(vec!["read".to_string(), "grep".to_string()])
    );
    assert_eq!(builder.disallowed_tools, vec!["bash".to_string()]);
    assert_eq!(
        builder.permission_mode,
        Some(PermissionMode::new(PermissionMode::DONT_ASK))
    );
    assert_eq!(builder.max_turns, Some(4));
    assert_eq!(builder.timeout_ms, Some(1500));
    assert!(builder.validate().is_ok());
}

#[test]
fn definition_serde_round_trips_and_rejects_unknown_fields() {
    let definition = SubagentDefinition::named("reviewer")
        .with_description("reviews diffs")
        .with_tools(vec!["read".to_string()])
        .with_max_turns(2);
    let json = serde_json::to_value(&definition).unwrap();
    assert_eq!(json["name"], "reviewer");
    let decoded: SubagentDefinition = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, definition);

    let minimal: SubagentDefinition = serde_json::from_value(serde_json::json!({
        "name": "minimal"
    }))
    .unwrap();
    assert_eq!(minimal, SubagentDefinition::named("minimal"));

    let unknown = serde_json::from_value::<SubagentDefinition>(serde_json::json!({
        "name": "bad",
        "temperature": 0.5
    }));
    assert!(unknown.is_err());
}

#[test]
fn validation_rejects_structural_errors() {
    let empty = SubagentDefinition::named("");
    let error = validate_definition(&empty).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("name"), "{}", error.message);

    let blank = SubagentDefinition::named("   ");
    let error = blank.validate().unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    let zero_turns = SubagentDefinition::named("x").with_max_turns(0);
    let error = zero_turns.validate().unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("max_turns"), "{}", error.message);

    let zero_timeout = SubagentDefinition::named("x").with_timeout_ms(0);
    let error = zero_timeout.validate().unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("timeout_ms"), "{}", error.message);

    let custom_mode =
        SubagentDefinition::named("x").with_permission_mode(PermissionMode::new("custom-mode"));
    let error = custom_mode.validate().unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("permission_mode"),
        "{}",
        error.message
    );
    assert!(error.message.contains("custom-mode"), "{}", error.message);

    for mode in PermissionMode::BUILTIN_MODES {
        let definition =
            SubagentDefinition::named("x").with_permission_mode(PermissionMode::new(mode));
        assert!(definition.validate().is_ok(), "mode {mode} should be valid");
    }
}

#[test]
fn validation_rejects_names_with_leading_or_trailing_whitespace() {
    for name in [" reviewer", "reviewer ", "\treviewer", "reviewer\n"] {
        let definition = SubagentDefinition::named(name);
        let error = validate_definition(&definition).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains("whitespace"), "{}", error.message);

        let mut registry = SubagentRegistry::new();
        let error = registry.insert(definition).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert_eq!(registry.len(), 0);
    }
    assert!(
        SubagentDefinition::named("code reviewer")
            .validate()
            .is_ok()
    );
}

#[test]
fn registry_replaces_by_name_and_iterates_sorted() {
    let mut registry = SubagentRegistry::new();
    assert!(registry.is_empty());
    assert_eq!(registry.len(), 0);
    assert!(registry.default_definition().is_none());

    registry
        .insert(
            SubagentDefinition::named("reviewer")
                .with_description("builtin reviewer")
                .with_max_turns(2),
        )
        .unwrap();
    registry
        .register(SubagentDefinition::named("default").with_description("builtin"))
        .unwrap();
    registry
        .insert(SubagentDefinition::named("researcher"))
        .unwrap();
    assert_eq!(registry.len(), 3);
    assert_eq!(
        registry.default_definition().unwrap().description,
        "builtin"
    );

    let names: Vec<&str> = registry.iter().map(|def| def.name.as_str()).collect();
    assert_eq!(names, vec!["default", "researcher", "reviewer"]);

    // Later layers (extension, then application config) replace earlier ones.
    registry
        .register(
            SubagentDefinition::named("reviewer")
                .with_description("extension reviewer")
                .with_max_turns(3),
        )
        .unwrap();
    registry
        .register(
            SubagentDefinition::named("reviewer")
                .with_description("config reviewer")
                .with_max_turns(5),
        )
        .unwrap();
    assert_eq!(registry.len(), 3);
    let reviewer = registry.get("reviewer").unwrap();
    assert_eq!(reviewer.description, "config reviewer");
    assert_eq!(reviewer.max_turns, Some(5));
}

#[test]
fn registry_rejects_invalid_definitions_without_replacing() {
    let mut registry = SubagentRegistry::new();
    registry
        .insert(SubagentDefinition::named("reviewer").with_max_turns(2))
        .unwrap();

    let error = registry
        .register(SubagentDefinition::named("reviewer").with_max_turns(0))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(registry.len(), 1);
    assert_eq!(registry.get("reviewer").unwrap().max_turns, Some(2));

    let error = registry
        .insert(SubagentDefinition::named("bad").with_timeout_ms(0))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(registry.get("bad").is_none());
}

#[test]
fn registry_resolve_returns_clone_or_lists_available_names() {
    let mut registry = SubagentRegistry::new();
    let error = registry.resolve("missing").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("missing"), "{}", error.message);
    assert!(error.message.contains("none"), "{}", error.message);

    registry
        .insert(SubagentDefinition::named("default").with_description("base"))
        .unwrap();
    registry
        .insert(SubagentDefinition::named("reviewer").with_max_turns(3))
        .unwrap();
    let resolved = registry.resolve("reviewer").unwrap();
    assert_eq!(resolved.name, "reviewer");
    assert_eq!(resolved.max_turns, Some(3));

    let error = registry.resolve("missing").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("default, reviewer"),
        "{}",
        error.message
    );
}
