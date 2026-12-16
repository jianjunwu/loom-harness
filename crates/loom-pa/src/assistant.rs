use std::sync::Arc;

use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, MemoryBackend,
    MemoryEvent, Message, ModelProvider, PromptSection, Role, ScheduledTrigger, Scheduler,
    SystemPrompt, TriggerEvent, Workspace,
};

use crate::middleware::MemoryMiddleware;
use crate::workspace::LocalWorkspace;

const ROLE_PROMPT: &str = "You are a helpful personal assistant.";

/// Minimal personal assistant that assembles the core contracts: workspace
/// prompt sections, file-backed memory recall middleware, scheduled triggers,
/// and an agent loop with in-memory conversation context.
pub struct PersonalAssistant {
    workspace: LocalWorkspace,
    memory: Arc<dyn MemoryBackend>,
    scheduler: Arc<dyn Scheduler>,
    agent: Agent,
    context: Vec<Message>,
}

impl PersonalAssistant {
    pub fn new(
        workspace: LocalWorkspace,
        memory: Arc<dyn MemoryBackend>,
        scheduler: Arc<dyn Scheduler>,
        provider: Arc<dyn ModelProvider>,
        model: impl Into<String>,
    ) -> Self {
        let mut prompt = SystemPrompt::new();
        prompt.push(PromptSection::new("role", "Role", ROLE_PROMPT));
        for section in workspace.prompt_sections() {
            prompt.push(section);
        }
        let agent = Agent::builder(provider, model.into())
            .system_prompt(prompt)
            .middleware(Arc::new(MemoryMiddleware::new(memory.clone())))
            .build();
        Self {
            workspace,
            memory,
            scheduler,
            agent,
            context: Vec::new(),
        }
    }

    /// Run one user turn, record it in memory, and extend the transcript.
    ///
    /// A model error aborts the turn with that error and leaves `context` and
    /// memory untouched; cancellation returns [`LoomError::cancel`]. On
    /// completion the user input plus every assistant message emitted by the
    /// run are appended to `context`, and memory observes the exchange.
    pub async fn respond(
        &mut self,
        input: impl Into<String>,
        cancel: CancellationToken,
    ) -> Result<String, LoomError> {
        let input = input.into();
        let mut stream = self.agent.run(self.context.clone(), input.clone(), cancel);
        let mut assistant_messages: Vec<Message> = Vec::new();
        let mut reply = String::new();
        let mut error: Option<LoomError> = None;
        let mut end_reason: Option<AgentEndReason> = None;

        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                    let text = message_text(&message);
                    if !text.is_empty() {
                        reply = text;
                    }
                    assistant_messages.push(message);
                }
                AgentEvent::Error { error: err } => {
                    if error.is_none() {
                        error = Some(err);
                    }
                }
                AgentEvent::AgentEnd { reason } => end_reason = Some(reason),
                _ => {}
            }
        }

        if let Some(err) = error {
            return Err(err);
        }
        match end_reason {
            Some(AgentEndReason::Cancelled) => return Err(LoomError::cancel()),
            Some(AgentEndReason::Error) => {
                return Err(LoomError::provider("agent ended with error"));
            }
            Some(AgentEndReason::Completed | AgentEndReason::MaxTurns) | None => {}
        }

        self.memory
            .observe(MemoryEvent::new(
                "conversation",
                format!("user: {input}\nassistant: {reply}"),
            ))
            .await?;
        self.context.push(Message::user(input));
        self.context.extend(assistant_messages);
        Ok(reply)
    }

    /// Turn a due trigger into a user turn prefixed with `[scheduled:<name>]`.
    pub async fn handle_trigger(
        &mut self,
        event: TriggerEvent,
        cancel: CancellationToken,
    ) -> Result<String, LoomError> {
        let input = trigger_input(&event);
        let prompt = format!("[scheduled:{}] {input}", event.name);
        self.respond(prompt, cancel).await
    }

    pub async fn schedule(&self, trigger: ScheduledTrigger) -> Result<String, LoomError> {
        self.scheduler.register(trigger).await
    }

    pub async fn next_scheduled(&self) -> Option<TriggerEvent> {
        self.scheduler.next().await
    }

    pub fn workspace(&self) -> &LocalWorkspace {
        &self.workspace
    }

    pub fn memory(&self) -> &Arc<dyn MemoryBackend> {
        &self.memory
    }

    pub fn scheduler(&self) -> &Arc<dyn Scheduler> {
        &self.scheduler
    }

    pub fn context(&self) -> &[Message] {
        &self.context
    }
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Payload convention for scheduled triggers: a bare string, or an object
/// with a string `prompt` (then `input`) field; otherwise fall back to the
/// trigger name so every trigger still produces a turn.
fn trigger_input(event: &TriggerEvent) -> String {
    if let Some(text) = event.payload.as_str() {
        return text.to_string();
    }
    if let Some(object) = event.payload.as_object() {
        for key in ["prompt", "input"] {
            if let Some(text) = object.get(key).and_then(|value| value.as_str()) {
                return text.to_string();
            }
        }
    }
    event.name.clone()
}
