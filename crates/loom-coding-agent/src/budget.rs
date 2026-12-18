use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::middleware::ModelCallNext;
use loom_core::{Message, Middleware, ModelEvent, ModelRequest, ModelStream};
use loom_subagent::RolloutBudget;

/// Request-only reminder injection. Unlike Codex's history-persisted
/// reminders, loom requests are rebuilt from the session log on every call, so
/// no acknowledgement state is needed: the reminder is recomputed from the
/// current remaining tokens each request and never lands in the session JSONL.
pub struct BudgetMiddleware {
    budget: Arc<RolloutBudget>,
}

impl BudgetMiddleware {
    pub fn new(budget: Arc<RolloutBudget>) -> Self {
        Self { budget }
    }

    fn reminder_message(threshold: u64) -> Message {
        Message::user(format!(
            "<rollout_budget> You have {threshold} weighted tokens left in the shared session token budget. </rollout_budget>"
        ))
    }
}

#[async_trait]
impl Middleware for BudgetMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        if self.budget.reminder_at_remaining().is_some() {
            // The threshold decides whether to remind; the message reports the
            // current remaining amount so it stays accurate after compaction.
            let remaining = self.budget.remaining_tokens().floor() as u64;
            request.messages.push(Self::reminder_message(remaining));
        }
        let stream = next(request).await;
        let budget = Arc::clone(&self.budget);
        Box::pin(async_stream::stream! {
            futures::pin_mut!(stream);
            while let Some(event) = stream.next().await {
                match event {
                    ModelEvent::Message(message) => {
                        if let Some(usage) = &message.usage {
                            budget.record_usage(usage);
                        }
                        // The agent loop stops reading a response stream at its
                        // terminal Message, so an exhaustion error must replace
                        // the Message instead of following it.
                        match budget.check_exhausted() {
                            Ok(()) => yield ModelEvent::Message(message),
                            Err(error) => {
                                yield ModelEvent::Error(error);
                                return;
                            }
                        }
                    }
                    other => yield other,
                }
            }
        })
    }
}
