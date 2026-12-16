//! Offline end-to-end demo: two conversation turns, one scheduled trigger,
//! and a memory recall readout using only in-process reference backends.

use std::sync::Arc;

use loom_core::{
    CancellationToken, MemoryBackend, MemoryQuery, ModelEvent, PromptSection, ScheduledTrigger,
    ScriptedProvider, TriggerKind, WorkspaceInfo,
};
use loom_pa::{FileMemoryBackend, InProcessScheduler, LocalWorkspace, PersonalAssistant};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;

    let workspace = LocalWorkspace::new(
        WorkspaceInfo {
            id: "demo".to_string(),
            name: "Demo Workspace".to_string(),
            description: Some("Offline personal-assistant demo".to_string()),
        },
        dir.path().join("workspace"),
    )
    .with_trusted(true)
    .with_section(PromptSection::new(
        "style",
        "Style",
        "Keep replies short and friendly.",
    ));

    let memory = Arc::new(FileMemoryBackend::new(dir.path().join("memory")));
    let scheduler = Arc::new(InProcessScheduler::new());

    let scripted = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "Hi! I'll remember that you like green tea.",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "You told me you like green tea.",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "Reminder acknowledged: drink water.",
        ))],
    ]));

    let mut assistant = PersonalAssistant::new(
        workspace,
        memory.clone(),
        scheduler,
        scripted.clone(),
        "demo-model",
    );

    let cancel = CancellationToken::new();

    let reply = assistant
        .respond("I like green tea.", cancel.clone())
        .await?;
    println!("turn 1: {reply}");

    let reply = assistant.respond("What do I like?", cancel.clone()).await?;
    println!("turn 2: {reply}");

    let trigger_id = assistant
        .schedule(
            ScheduledTrigger::new("morning-check", TriggerKind::OneShot { after_seconds: 0 })
                .with_payload(serde_json::json!({"prompt": "Remind me to drink water"})),
        )
        .await?;
    println!("scheduled trigger: {trigger_id}");

    if let Some(event) = assistant.next_scheduled().await {
        let reply = assistant.handle_trigger(event, cancel.clone()).await?;
        println!("scheduled reply: {reply}");
    }

    println!("stored memories:");
    for item in memory.recall(MemoryQuery::new("green tea")).await? {
        println!("  [{}] {}", item.id.unwrap_or_default(), item.text);
    }

    let requests = scripted.requests();
    println!(
        "model requests: {} (last system prompt contains # Memory: {})",
        requests.len(),
        requests
            .last()
            .and_then(|request| request.system.as_deref())
            .is_some_and(|system| system.contains("# Memory"))
    );

    Ok(())
}
