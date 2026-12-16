use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};

use crate::error::LoomError;
use crate::event::ModelEvent;
use crate::message::{ContentBlock, Message};
use crate::middleware::{Middleware, ModelCallNext};
use crate::provider::{ModelRequest, ModelStream};

/// Why compaction was requested. Carried into the handler so apps can log or
/// budget differently for proactive checks and overflow recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CompactionTrigger {
    Threshold { estimated_tokens: usize },
    Overflow { attempt: usize },
}

/// App-supplied compaction strategy. Returns replacement messages when
/// compaction occurred, or `None` when there is nothing to compact.
#[async_trait]
pub trait CompactionHandler: Send + Sync {
    async fn compact(&self, trigger: CompactionTrigger) -> Result<Option<Vec<Message>>, LoomError>;
}

/// Rough chars/4 token estimate. Deterministic and provider-agnostic: good
/// enough to decide when to try compaction before a call.
pub fn estimate_request_tokens(request: &ModelRequest) -> usize {
    let mut chars = request.system.as_deref().map_or(0, |s| s.chars().count());
    for message in &request.messages {
        chars = chars.saturating_add(estimate_blocks_chars(&message.content));
    }
    chars.div_ceil(4)
}

fn estimate_blocks_chars(blocks: &[ContentBlock]) -> usize {
    blocks.iter().fold(0usize, |acc, block| {
        let block_chars = match block {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
            ContentBlock::ToolCall {
                name, arguments, ..
            } => name.chars().count() + arguments.to_string().chars().count(),
            ContentBlock::ToolResult { content, .. } => estimate_blocks_chars(content),
            // Image payloads are base64 and wildly overstate token usage.
            ContentBlock::Image { .. } => 0,
            ContentBlock::Hint { hint } => hint.chars().count(),
            ContentBlock::Custom { kind, data } => {
                kind.chars().count() + data.to_string().chars().count()
            }
        };
        acc.saturating_add(block_chars)
    })
}

/// Middleware that proactively compacts on a token estimate and recovers from
/// provider context-overflow errors by compacting and retrying the call.
pub struct CompactionMiddleware {
    handler: Arc<dyn CompactionHandler>,
    max_overflow_retries: usize,
    check_before_call: bool,
}

impl CompactionMiddleware {
    pub fn new(handler: Arc<dyn CompactionHandler>) -> Self {
        Self {
            handler,
            max_overflow_retries: 1,
            check_before_call: true,
        }
    }

    pub fn with_max_overflow_retries(mut self, retries: usize) -> Self {
        self.max_overflow_retries = retries;
        self
    }

    pub fn with_check_before_call(mut self, check: bool) -> Self {
        self.check_before_call = check;
        self
    }

    pub fn max_overflow_retries(&self) -> usize {
        self.max_overflow_retries
    }

    pub fn check_before_call(&self) -> bool {
        self.check_before_call
    }
}

#[async_trait]
impl Middleware for CompactionMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        if self.check_before_call {
            let estimated_tokens = estimate_request_tokens(&request);
            // A failing proactive check must not block the call: the provider
            // overflow path is the safety net.
            if let Ok(Some(messages)) = self
                .handler
                .compact(CompactionTrigger::Threshold { estimated_tokens })
                .await
            {
                request.messages = messages;
            }
        }

        let handler = self.handler.clone();
        let max_retries = self.max_overflow_retries;
        let initial = next(request.clone()).await;

        Box::pin(
            async_stream::stream! {
                let mut request = request;
                let mut attempt: usize = 0;
                let mut stream = initial;
                // Only the first event is inspected: once content has been
                // emitted the caller has seen it, so a retry would duplicate it.
                while let Some(first) = stream.next().await {
                    match first {
                        ModelEvent::Error(err)
                            if err.is_context_overflow() && attempt < max_retries =>
                        {
                            match handler
                                .compact(CompactionTrigger::Overflow { attempt: attempt + 1 })
                                .await
                            {
                                Ok(Some(messages)) => {
                                    request.messages = messages;
                                    attempt += 1;
                                    stream = next(request.clone()).await;
                                }
                                Ok(None) | Err(_) => {
                                    yield ModelEvent::Error(err);
                                    break;
                                }
                            }
                        }
                        other => {
                            yield other;
                            while let Some(event) = stream.next().await {
                                yield event;
                            }
                            break;
                        }
                    }
                }
            }
            .boxed(),
        )
    }
}
