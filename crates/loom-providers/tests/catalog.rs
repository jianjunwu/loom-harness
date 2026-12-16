use loom_providers::{ModelCapabilities, ModelCatalog, ModelInfo};

fn capabilities(context_window: usize, max_output_tokens: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![],
        output_modalities: vec![],
        tool_call: false,
        reasoning: false,
        prompt_caching: false,
        pricing: None,
    }
}

#[test]
fn builtin_catalog_lookups_and_override() {
    let mut catalog = ModelCatalog::builtin();
    assert_eq!(catalog.len(), 6);
    assert!(!catalog.is_empty());

    let sonnet = catalog.get("claude-sonnet-4-5").unwrap();
    assert_eq!(sonnet.provider, "anthropic");
    assert_eq!(sonnet.declared.context_window, 200_000);
    assert_eq!(sonnet.declared.max_output_tokens, 64_000);

    let haiku = catalog.get("claude-haiku-4-5").unwrap();
    assert_eq!(haiku.provider, "anthropic");
    assert_eq!(haiku.declared.max_output_tokens, 64_000);

    let opus = catalog.get("claude-opus-4-1").unwrap();
    assert_eq!(opus.declared.max_output_tokens, 32_000);

    let gpt4o = catalog.get("gpt-4o").unwrap();
    assert_eq!(gpt4o.provider, "openai");
    assert_eq!(gpt4o.declared.context_window, 128_000);
    assert_eq!(gpt4o.declared.max_output_tokens, 16_384);

    assert_eq!(
        catalog.get("gpt-4o-mini").unwrap().declared.context_window,
        128_000
    );
    let gpt41 = catalog.get("gpt-4.1").unwrap();
    assert_eq!(gpt41.declared.context_window, 1_047_576);
    assert_eq!(gpt41.declared.max_output_tokens, 32_768);

    assert!(catalog.get("missing").is_none());
    assert_eq!(catalog.iter().count(), 6);

    catalog.insert(ModelInfo::new(
        "claude-sonnet-4-5",
        "custom",
        capabilities(1_000, 100),
    ));
    assert_eq!(catalog.len(), 6);
    let overridden = catalog.get("claude-sonnet-4-5").unwrap();
    assert_eq!(overridden.provider, "custom");
    assert_eq!(overridden.declared.context_window, 1_000);

    catalog.insert(ModelInfo::new(
        "my-model",
        "custom",
        capabilities(4096, 1024),
    ));
    assert_eq!(catalog.len(), 7);
    assert!(catalog.remove("my-model"));
    assert!(!catalog.remove("my-model"));
    assert_eq!(catalog.len(), 6);

    let empty = ModelCatalog::new();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(ModelCatalog::default().is_empty());
}
