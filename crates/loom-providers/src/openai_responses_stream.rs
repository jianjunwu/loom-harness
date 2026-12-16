use std::collections::BTreeMap;

use loom_core::{ContentBlock, LoomError, Message, ModelEvent, Role, StopReason, Usage};
use serde_json::{Value, json};

use crate::shared::{provider_error_from_message, stream_protocol_error};

#[derive(Debug, Default)]
struct ResponsesTextState {
    text: String,
    delta_emitted: bool,
}

#[derive(Debug, Default)]
struct ResponsesToolState {
    call_id: String,
    name: String,
    arguments: String,
    start_emitted: bool,
    args_emitted: bool,
}

#[derive(Debug)]
enum ResponsesSlot {
    Thinking(ResponsesTextState),
    Text(ResponsesTextState),
    Tool(ResponsesToolState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    Thinking,
    Text,
    Tool,
}

#[derive(Debug, Default)]
pub(crate) struct ResponsesState {
    /// Content blocks in assigned block-index order. Responses `output_index`
    /// values map to these sequential indices; items without content never
    /// allocate a slot so empty or unknown outputs do not shift later blocks.
    slots: Vec<ResponsesSlot>,
    output_slots: BTreeMap<usize, usize>,
    model: String,
}

impl ResponsesState {
    pub(crate) fn new(model: String) -> Self {
        Self {
            model,
            ..Default::default()
        }
    }

    fn slot_index(&mut self, output_index: usize, kind: SlotKind) -> Option<usize> {
        if let Some(&index) = self.output_slots.get(&output_index) {
            let matches = matches!(
                (&self.slots[index], kind),
                (ResponsesSlot::Thinking(_), SlotKind::Thinking)
                    | (ResponsesSlot::Text(_), SlotKind::Text)
                    | (ResponsesSlot::Tool(_), SlotKind::Tool)
            );
            return matches.then_some(index);
        }
        let index = self.slots.len();
        self.slots.push(match kind {
            SlotKind::Thinking => ResponsesSlot::Thinking(ResponsesTextState::default()),
            SlotKind::Text => ResponsesSlot::Text(ResponsesTextState::default()),
            SlotKind::Tool => ResponsesSlot::Tool(ResponsesToolState::default()),
        });
        self.output_slots.insert(output_index, index);
        Some(index)
    }

    fn push_text_delta(&mut self, output_index: usize, delta: &str, events: &mut Vec<ModelEvent>) {
        if delta.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Text) else {
            return;
        };
        let ResponsesSlot::Text(entry) = &mut self.slots[index] else {
            return;
        };
        entry.text.push_str(delta);
        entry.delta_emitted = true;
        events.push(ModelEvent::TextDelta {
            index,
            delta: delta.to_string(),
        });
    }

    fn sync_text(&mut self, output_index: usize, text: &str, events: &mut Vec<ModelEvent>) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Text) else {
            return;
        };
        let ResponsesSlot::Text(entry) = &mut self.slots[index] else {
            return;
        };
        if entry.text == text {
            return;
        }
        if entry.text.is_empty() {
            entry.text = text.to_string();
            if !entry.delta_emitted {
                entry.delta_emitted = true;
                events.push(ModelEvent::TextDelta {
                    index,
                    delta: text.to_string(),
                });
            }
            return;
        }
        if let Some(rest) = text.strip_prefix(entry.text.as_str())
            && !rest.is_empty()
        {
            entry.text.push_str(rest);
            entry.delta_emitted = true;
            events.push(ModelEvent::TextDelta {
                index,
                delta: rest.to_string(),
            });
        }
    }

    fn push_thinking_delta(
        &mut self,
        output_index: usize,
        delta: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if delta.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Thinking) else {
            return;
        };
        let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
            return;
        };
        entry.text.push_str(delta);
        entry.delta_emitted = true;
        events.push(ModelEvent::ThinkingDelta {
            index,
            delta: delta.to_string(),
        });
    }

    fn sync_thinking(&mut self, output_index: usize, text: &str, events: &mut Vec<ModelEvent>) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Thinking) else {
            return;
        };
        let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
            return;
        };
        if entry.text == text {
            return;
        }
        if entry.text.is_empty() {
            entry.text = text.to_string();
            if !entry.delta_emitted {
                entry.delta_emitted = true;
                events.push(ModelEvent::ThinkingDelta {
                    index,
                    delta: text.to_string(),
                });
            }
            return;
        }
        if let Some(rest) = text.strip_prefix(entry.text.as_str())
            && !rest.is_empty()
        {
            entry.text.push_str(rest);
            entry.delta_emitted = true;
            events.push(ModelEvent::ThinkingDelta {
                index,
                delta: rest.to_string(),
            });
        }
    }

    fn register_tool(
        &mut self,
        output_index: usize,
        call_id: &str,
        name: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if !self.output_slots.contains_key(&output_index) && call_id.is_empty() && name.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        if !call_id.is_empty() {
            entry.call_id = call_id.to_string();
        }
        if !name.is_empty() {
            entry.name = name.to_string();
        }
        if !entry.start_emitted && !entry.call_id.is_empty() && !entry.name.is_empty() {
            entry.start_emitted = true;
            events.push(ModelEvent::ToolCallStart {
                index,
                id: entry.call_id.clone(),
                name: entry.name.clone(),
            });
        }
    }

    fn push_tool_args(&mut self, output_index: usize, delta: &str, events: &mut Vec<ModelEvent>) {
        if delta.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        entry.arguments.push_str(delta);
        entry.args_emitted = true;
        events.push(ModelEvent::ToolCallArgsDelta {
            index,
            delta: delta.to_string(),
        });
    }

    fn sync_tool_args(
        &mut self,
        output_index: usize,
        arguments: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if arguments.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        if entry.arguments == arguments {
            return;
        }
        if entry.arguments.is_empty() {
            entry.arguments = arguments.to_string();
            if !entry.args_emitted {
                entry.args_emitted = true;
                events.push(ModelEvent::ToolCallArgsDelta {
                    index,
                    delta: arguments.to_string(),
                });
            }
            return;
        }
        if let Some(rest) = arguments.strip_prefix(entry.arguments.as_str())
            && !rest.is_empty()
        {
            entry.arguments.push_str(rest);
            entry.args_emitted = true;
            events.push(ModelEvent::ToolCallArgsDelta {
                index,
                delta: rest.to_string(),
            });
        } else {
            entry.arguments = arguments.to_string();
        }
    }

    fn set_text_silent(&mut self, output_index: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Text) else {
            return;
        };
        let ResponsesSlot::Text(entry) = &mut self.slots[index] else {
            return;
        };
        if entry.text.is_empty() || text.starts_with(entry.text.as_str()) {
            entry.text = text.to_string();
        }
    }

    fn set_thinking_silent(&mut self, output_index: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Thinking) else {
            return;
        };
        let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
            return;
        };
        if entry.text.is_empty() || text.starts_with(entry.text.as_str()) {
            entry.text = text.to_string();
        }
    }

    fn set_tool_silent(&mut self, output_index: usize, call_id: &str, name: &str, arguments: &str) {
        if !self.output_slots.contains_key(&output_index)
            && call_id.is_empty()
            && name.is_empty()
            && arguments.trim().is_empty()
        {
            return;
        }
        let Some(index) = self.slot_index(output_index, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        if !call_id.is_empty() {
            entry.call_id = call_id.to_string();
        }
        if !name.is_empty() {
            entry.name = name.to_string();
        }
        if !arguments.is_empty()
            && (entry.arguments.is_empty() || arguments.starts_with(entry.arguments.as_str()))
        {
            entry.arguments = arguments.to_string();
        }
    }
}

fn output_index(value: &Value) -> usize {
    value
        .get("output_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

fn function_call_id(item: &Value) -> &str {
    item.get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| item.get("id").and_then(Value::as_str))
        .unwrap_or("")
}

pub(crate) fn handle_responses_payload(
    payload: &str,
    state: &mut ResponsesState,
) -> (Vec<ModelEvent>, bool) {
    let value: Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => {
            return (
                vec![ModelEvent::Error(stream_protocol_error(format!(
                    "openai-responses stream invalid JSON: {error}"
                )))],
                true,
            );
        }
    };

    let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    let mut events = Vec::new();

    match event_type {
        "response.output_text.delta" | "response.refusal.delta" => {
            let index = output_index(&value);
            let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
            state.push_text_delta(index, delta, &mut events);
        }
        "response.output_text.done" => {
            let index = output_index(&value);
            let text = value.get("text").and_then(Value::as_str).unwrap_or("");
            state.sync_text(index, text, &mut events);
        }
        "response.refusal.done" => {
            let index = output_index(&value);
            let text = value.get("refusal").and_then(Value::as_str).unwrap_or("");
            state.sync_text(index, text, &mut events);
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            let index = output_index(&value);
            let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
            state.push_thinking_delta(index, delta, &mut events);
        }
        "response.reasoning_summary_part.done" => {
            let index = output_index(&value);
            let has_slot = state.output_slots.contains_key(&index);
            if has_slot {
                state.push_thinking_delta(index, "\n\n", &mut events);
            }
        }
        "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
            let index = output_index(&value);
            let text = value.get("text").and_then(Value::as_str).unwrap_or("");
            state.sync_thinking(index, text, &mut events);
        }
        "response.output_item.added" => {
            let index = output_index(&value);
            if let Some(item) = value.get("item")
                && item.get("type").and_then(Value::as_str) == Some("function_call")
            {
                let call_id = function_call_id(item);
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                state.register_tool(index, call_id, name, &mut events);
            }
        }
        "response.function_call_arguments.delta" => {
            let index = output_index(&value);
            let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
            state.push_tool_args(index, delta, &mut events);
        }
        "response.function_call_arguments.done" => {
            let index = output_index(&value);
            let arguments = value.get("arguments").and_then(Value::as_str).unwrap_or("");
            state.sync_tool_args(index, arguments, &mut events);
        }
        "response.output_item.done" => {
            let index = output_index(&value);
            if let Some(item) = value.get("item") {
                handle_output_item_done(item, index, state, &mut events);
            }
        }
        "response.completed" | "response.incomplete" => {
            let incomplete = event_type == "response.incomplete";
            let response = value.get("response").unwrap_or(&value);
            return finalize_responses(response, incomplete, state);
        }
        "response.failed" => {
            let error = value
                .get("response")
                .and_then(|response| response.get("error"))
                .filter(|error| !error.is_null())
                .or_else(|| value.get("error").filter(|error| !error.is_null()));
            let (message, code) = responses_stream_error_fields(error, &value);
            events.push(ModelEvent::Error(provider_error_from_message(
                format!("openai-responses stream error: {message}"),
                code,
            )));
            return (events, true);
        }
        "error" => {
            let nested = value.get("error").filter(|error| !error.is_null());
            let error = nested.unwrap_or(&value);
            let (message, code) = responses_stream_error_fields(Some(error), &value);
            events.push(ModelEvent::Error(provider_error_from_message(
                format!("openai-responses stream error: {message}"),
                code,
            )));
            return (events, true);
        }
        _ => {}
    }

    (events, false)
}

fn handle_output_item_done(
    item: &Value,
    index: usize,
    state: &mut ResponsesState,
    events: &mut Vec<ModelEvent>,
) {
    match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "function_call" => {
            let call_id = function_call_id(item);
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            state.register_tool(index, call_id, name, events);
            let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
            state.sync_tool_args(index, arguments, events);
        }
        "message" => {
            let text = message_item_text(item);
            state.sync_text(index, &text, events);
        }
        "reasoning" => {
            let text = reasoning_item_text(item);
            state.sync_thinking(index, &text, events);
        }
        _ => {}
    }
}

fn message_item_text(item: &Value) -> String {
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let mut texts = Vec::new();
    for part in content {
        match part.get("type").and_then(Value::as_str) {
            Some("output_text") | Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            Some("refusal") => {
                if let Some(text) = part.get("refusal").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            _ => {}
        }
    }
    texts.join("\n")
}

/// Reasoning items carry summaries in `summary` and optional raw reasoning in
/// `content`; prefer the summary text, matching the Responses stream events.
fn reasoning_item_text(item: &Value) -> String {
    let parts_text = |field: &str| -> String {
        item.get(field)
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    };
    let summary = parts_text("summary");
    if summary.is_empty() {
        parts_text("content")
    } else {
        summary
    }
}

fn responses_stream_error_fields<'a>(
    error: Option<&'a Value>,
    fallback: &'a Value,
) -> (String, Option<&'a str>) {
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| error.and_then(Value::as_str).map(str::to_string))
        .or_else(|| {
            fallback
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            error
                .map(|error| error.to_string())
                .unwrap_or_else(|| fallback.to_string())
        });
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .or_else(|| {
            error
                .and_then(|error| error.get("type"))
                .and_then(Value::as_str)
                .filter(|code| !code.is_empty())
        })
        .or_else(|| {
            fallback
                .get("code")
                .and_then(Value::as_str)
                .filter(|code| !code.is_empty())
        })
        .or_else(|| {
            fallback
                .get("type")
                .and_then(Value::as_str)
                .filter(|code| !code.is_empty() && *code != "error")
        });
    (message, code)
}

fn finalize_responses(
    response: &Value,
    event_incomplete: bool,
    state: &mut ResponsesState,
) -> (Vec<ModelEvent>, bool) {
    let usage = responses_usage(response.get("usage"));
    let status = response.get("status").and_then(Value::as_str);
    let incomplete_reason = response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str);
    let incomplete = event_incomplete
        || status == Some("incomplete")
        || response
            .get("incomplete_details")
            .is_some_and(|details| !details.is_null());
    if incomplete
        && let Some(reason) = incomplete_reason
        && reason != "max_output_tokens"
    {
        return (
            vec![ModelEvent::Error(stream_protocol_error(format!(
                "openai-responses response incomplete: {reason}"
            )))],
            true,
        );
    }

    // Merge the terminal response's output items into the streamed slots so
    // content stays ordered by the block indices already assigned to deltas;
    // items never streamed allocate slots in output order.
    if let Some(output) = response.get("output").and_then(Value::as_array) {
        for (index, item) in output.iter().enumerate() {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "reasoning" => {
                    let text = reasoning_item_text(item);
                    state.set_thinking_silent(index, &text);
                }
                "message" => {
                    let text = message_item_text(item);
                    state.set_text_silent(index, &text);
                }
                "function_call" => {
                    let call_id = function_call_id(item);
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                    state.set_tool_silent(index, call_id, name, arguments);
                }
                _ => {}
            }
        }
    }

    let mut content = Vec::new();
    for slot in &state.slots {
        match slot {
            ResponsesSlot::Thinking(entry) => {
                if !entry.text.is_empty() {
                    content.push(ContentBlock::Thinking {
                        thinking: entry.text.clone(),
                        signature: None,
                    });
                }
            }
            ResponsesSlot::Text(entry) => {
                if !entry.text.is_empty() {
                    content.push(ContentBlock::Text {
                        text: entry.text.clone(),
                    });
                }
            }
            ResponsesSlot::Tool(tool) => {
                if tool.call_id.is_empty()
                    && tool.name.is_empty()
                    && tool.arguments.trim().is_empty()
                {
                    continue;
                }
                let arguments = match parse_tool_arguments(&tool.arguments) {
                    Ok(value) => value,
                    Err(error) => return (vec![ModelEvent::Error(error)], true),
                };
                content.push(ContentBlock::ToolCall {
                    id: tool.call_id.clone(),
                    name: tool.name.clone(),
                    arguments,
                });
            }
        }
    }

    let has_tool_call = content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
    let stop_reason = if incomplete {
        // Responses reports truncation via an `incomplete` response status;
        // the harness models a token-budget cutoff as `MaxTokens`, and it wins
        // over tool calls because truncated arguments must not be executed.
        StopReason::MaxTokens
    } else if has_tool_call {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };

    (
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content,
            stop_reason: Some(stop_reason),
            usage: Some(usage),
            provider: Some("openai-responses".to_string()),
            model: Some(state.model.clone()),
        })],
        true,
    )
}

fn parse_tool_arguments(arguments: &str) -> Result<Value, LoomError> {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(trimmed)
        .map_err(|error| stream_protocol_error(format!("invalid tool arguments JSON: {error}")))
}

fn responses_usage(usage: Option<&Value>) -> Usage {
    let Some(usage) = usage.filter(|usage| usage.is_object()) else {
        return Usage::default();
    };
    let details = usage.get("input_tokens_details");
    let cached = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    let cache_write = details
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(Value::as_u64);
    // Responses input_tokens includes cached and cache-write tokens; normalize
    // to the Anthropic-style exclusive convention used by core usage/context
    // math so both are added back without double counting.
    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_sub(cached.unwrap_or(0))
        .saturating_sub(cache_write.unwrap_or(0));
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens: cached,
        cache_creation_input_tokens: cache_write,
    }
}
