//! Partial assistant message assembly for streamed model responses.
//!
//! Providers stream deltas; if a run is cancelled or errors mid-stream the
//! transcript and event stream still need a terminal assistant message so
//! consumers never observe an unclosed `MessageStart`. The assembler keeps the
//! best-effort content produced so far and finalizes it with an abort or error
//! stop reason.

use serde_json::Value;

use crate::event::MessageDelta;
use crate::message::{ContentBlock, Message, StopReason};
use crate::streaming_json::parse_partial_json;

#[derive(Default)]
pub(crate) struct PartialAssistant {
    blocks: Vec<Option<PartialBlock>>,
}

#[derive(Debug, Clone)]
enum PartialBlock {
    Text(String),
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        args: String,
    },
}

impl PartialAssistant {
    pub(crate) fn from_message(message: &Message) -> Self {
        let mut partial = Self::default();
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    partial.blocks.push(Some(PartialBlock::Text(text.clone())))
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => partial.blocks.push(Some(PartialBlock::Thinking {
                    thinking: thinking.clone(),
                    signature: signature.clone(),
                })),
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                } => partial.blocks.push(Some(PartialBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: arguments.to_string(),
                })),
                _ => partial.blocks.push(None),
            }
        }
        partial
    }

    pub(crate) fn apply(&mut self, delta: &MessageDelta) {
        match delta {
            MessageDelta::TextDelta { index, delta } => match self.slot(*index) {
                Some(PartialBlock::Text(text)) => text.push_str(delta),
                slot => *slot = Some(PartialBlock::Text(delta.clone())),
            },
            MessageDelta::ThinkingDelta { index, delta } => match self.slot(*index) {
                Some(PartialBlock::Thinking { thinking, .. }) => thinking.push_str(delta),
                slot => {
                    *slot = Some(PartialBlock::Thinking {
                        thinking: delta.clone(),
                        signature: None,
                    })
                }
            },
            MessageDelta::SignatureDelta { index, delta } => match self.slot(*index) {
                Some(PartialBlock::Thinking { signature, .. }) => {
                    signature.get_or_insert_with(String::new).push_str(delta);
                }
                slot => {
                    *slot = Some(PartialBlock::Thinking {
                        thinking: String::new(),
                        signature: Some(delta.clone()),
                    })
                }
            },
            MessageDelta::ToolCallStart { index, id, name } => {
                *self.slot(*index) = Some(PartialBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: String::new(),
                });
            }
            MessageDelta::ToolCallArgsDelta { index, delta } => match self.slot(*index) {
                Some(PartialBlock::ToolCall { args, .. }) => args.push_str(delta),
                slot => {
                    *slot = Some(PartialBlock::ToolCall {
                        id: String::new(),
                        name: String::new(),
                        args: delta.clone(),
                    })
                }
            },
            MessageDelta::BlockEnd { .. } => {}
        }
    }

    pub(crate) fn finish(self, stop_reason: StopReason) -> Message {
        let content = self
            .blocks
            .into_iter()
            .filter_map(|block| match block? {
                PartialBlock::Text(text) => Some(ContentBlock::Text { text }),
                PartialBlock::Thinking {
                    thinking,
                    signature,
                } => Some(ContentBlock::Thinking {
                    thinking,
                    signature,
                }),
                PartialBlock::ToolCall { id, name, args } => Some(ContentBlock::ToolCall {
                    id,
                    name,
                    arguments: partial_arguments(&args),
                }),
            })
            .collect();
        let mut message = Message::assistant(content);
        message.stop_reason = Some(stop_reason);
        message
    }

    fn slot(&mut self, index: usize) -> &mut Option<PartialBlock> {
        if index >= self.blocks.len() {
            self.blocks.resize_with(index + 1, || None);
        }
        &mut self.blocks[index]
    }
}

fn partial_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    parse_partial_json(raw).unwrap_or_else(|| Value::String(raw.to_string()))
}
