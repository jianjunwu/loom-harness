use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    CancellationToken, ContentBlock, LoomError, MemoryBackend, MemoryQuery, ModelEvent,
    ModelRequest, PromptSection, Role, ScheduledTrigger, ScriptedProvider, TriggerEvent,
    TriggerKind, Workspace, WorkspaceInfo,
};
use loom_pa::{FileMemoryBackend, InProcessScheduler, LocalWorkspace, PersonalAssistant};
use serde_json::{Value, json};

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(loom_core::Message::assistant_text(
        text,
    ))]
}

fn setup(
    responses: Vec<Vec<ModelEvent>>,
) -> (
    tempfile::TempDir,
    PersonalAssistant,
    Arc<ScriptedProvider>,
    Arc<FileMemoryBackend>,
) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = LocalWorkspace::new(
        WorkspaceInfo {
            id: "home".to_string(),
            name: "Home".to_string(),
            description: None,
        },
        dir.path().join("workspace"),
    )
    .with_trusted(true)
    .with_section(PromptSection::new(
        "house",
        "House Rules",
        "Keep the kitchen tidy.",
    ));
    let memory = Arc::new(FileMemoryBackend::new(dir.path().join("memory")));
    let scheduler = Arc::new(InProcessScheduler::new());
    let provider = Arc::new(ScriptedProvider::new(responses));
    let assistant = PersonalAssistant::new(
        workspace,
        memory.clone(),
        scheduler,
        provider.clone(),
        "scripted-model",
    );
    (dir, assistant, provider, memory)
}

fn last_user_text(request: &ModelRequest) -> String {
    let message = request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .expect("request should contain a user message");
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn respond_updates_memory_and_injects_sections_on_next_turn() {
    let (_dir, mut assistant, provider, memory) = setup(vec![
        text_response("Hello back"),
        text_response("You like green tea"),
    ]);

    let reply = assistant
        .respond("I like green tea", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(reply, "Hello back");
    assert_eq!(assistant.workspace().info().id, "home");
    assert!(assistant.workspace().is_trusted());
    assert_eq!(assistant.context().len(), 2);
    assert_eq!(assistant.context()[0].role, Role::User);
    assert_eq!(assistant.context()[1].role, Role::Assistant);

    let items = memory.recall(MemoryQuery::new("green tea")).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].text,
        "user: I like green tea\nassistant: Hello back"
    );
    assert_eq!(items[0].tags, vec!["conversation".to_string()]);

    let reply2 = assistant
        .respond("What do I like?", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(reply2, "You like green tea");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, "scripted-model");

    let first_system = requests[0].system.as_deref().unwrap();
    assert!(first_system.contains("# Role"));
    assert!(first_system.contains("You are a helpful personal assistant."));
    assert!(first_system.contains("# House Rules"));
    assert!(first_system.contains("Keep the kitchen tidy."));
    assert!(!first_system.contains("# Memory"));

    let second_system = requests[1].system.as_deref().unwrap();
    assert!(second_system.contains("# House Rules"));
    assert!(second_system.contains("# Memory"));
    assert!(second_system.contains("- user: I like green tea\nassistant: Hello back"));
    // Prior context is replayed ahead of the new user input.
    assert_eq!(requests[1].messages.len(), 3);
    assert_eq!(last_user_text(&requests[1]), "What do I like?");
    assert_eq!(
        assistant
            .memory()
            .recall(MemoryQuery::new(""))
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn handle_trigger_derives_prompt_from_payload_or_name() {
    let (_dir, mut assistant, provider, _memory) = setup(vec![
        text_response("ok-1"),
        text_response("ok-2"),
        text_response("ok-3"),
        text_response("ok-4"),
        text_response("ok-5"),
    ]);
    let cases = [
        (json!("Check email"), "[scheduled:morning] Check email"),
        (
            json!({"prompt": "Plan day"}),
            "[scheduled:morning] Plan day",
        ),
        (json!({"input": "Call mom"}), "[scheduled:morning] Call mom"),
        (
            json!({"prompt": 7, "input": "Fallback key"}),
            "[scheduled:morning] Fallback key",
        ),
        (Value::Null, "[scheduled:morning] morning"),
    ];
    for (index, (payload, expected)) in cases.into_iter().enumerate() {
        let event = TriggerEvent {
            trigger_id: format!("t-{index}"),
            name: "morning".to_string(),
            payload,
        };
        let reply = assistant
            .handle_trigger(event, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(reply, format!("ok-{}", index + 1));
        let requests = provider.requests();
        assert_eq!(last_user_text(requests.last().unwrap()), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn schedule_registers_trigger_delivered_by_next_scheduled() {
    let (_dir, mut assistant, provider, _memory) = setup(vec![text_response("Pong")]);
    let trigger = ScheduledTrigger::new("ping", TriggerKind::OneShot { after_seconds: 5 })
        .with_payload(json!({"prompt": "Ping the user"}));
    let id = assistant.schedule(trigger).await.unwrap();
    assert!(!id.is_empty());

    tokio::time::advance(Duration::from_secs(5)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    let event = assistant
        .next_scheduled()
        .await
        .expect("trigger should have fired");
    assert_eq!(event.trigger_id, id);
    assert_eq!(event.name, "ping");
    assert_eq!(event.payload, json!({"prompt": "Ping the user"}));

    let reply = assistant
        .handle_trigger(event, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(reply, "Pong");
    assert_eq!(
        last_user_text(provider.requests().last().unwrap()),
        "[scheduled:ping] Ping the user"
    );
}

#[tokio::test]
async fn provider_error_propagates_without_touching_context_or_memory() {
    let (_dir, mut assistant, _provider, memory) =
        setup(vec![vec![ModelEvent::Error(LoomError::provider("boom"))]]);
    let err = assistant
        .respond("hello", CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err, LoomError::Provider("boom".to_string()));
    assert!(assistant.context().is_empty());
    assert!(
        memory
            .recall(MemoryQuery::new(""))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn cancelled_token_returns_cancel_without_model_call() {
    let (_dir, mut assistant, provider, memory) = setup(vec![text_response("never")]);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = assistant.respond("hello", cancel).await.unwrap_err();
    assert_eq!(err, LoomError::Cancel);
    assert!(assistant.context().is_empty());
    assert!(provider.requests().is_empty());
    assert!(
        memory
            .recall(MemoryQuery::new(""))
            .await
            .unwrap()
            .is_empty()
    );
}
