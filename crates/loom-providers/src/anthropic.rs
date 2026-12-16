use std::collections::BTreeMap;

use loom_core::{
    ContentBlock, LoomError, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream, Role,
    StopReason, Usage,
};
use serde_json::{Map, Value, json};

use crate::images::{ANTHROPIC_MAX_IMAGE_BYTES, validate_request_images};
use crate::retry::{RetryConfig, SendOutcome, send_with_retry};
use crate::shared::{
    NextOutcome, json_f32, next_stream_or_cancel, provider_error_from_message, text_of_block,
};
use crate::sse::SseDecoder;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;
const DEFAULT_THINKING_BUDGET: u32 = 1024;

#[derive(Clone)]
pub struct AnthropicProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    retry: RetryConfig,
}

impl AnthropicProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
            retry: RetryConfig::default(),
        }
    }

    pub fn from_env() -> Result<Self, LoomError> {
        match std::env::var("ANTHROPIC_API_KEY") {
            Ok(api_key) if !api_key.trim().is_empty() => Ok(Self::new(api_key)),
            _ => Err(LoomError::config(
                "ANTHROPIC_API_KEY is not set or is empty",
            )),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_retry(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
    }

    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl ModelProvider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let client = self.client.clone();
        let api_key = self.api_key.clone();
        let base_url = self.base_url.clone();
        let retry = self.retry.clone();

        Box::pin(async_stream::stream! {
            if let Err(error) = validate_request_images(&request, ANTHROPIC_MAX_IMAGE_BYTES) {
                yield ModelEvent::Error(error);
                return;
            }
            let ModelRequest {
                model,
                system,
                messages,
                tools,
                params,
                cancel,
            } = request;
            let request = ModelRequest {
                model,
                system,
                messages,
                tools,
                params,
                cancel: cancel.clone(),
            };
            let body = build_anthropic_request(&request);
            drop(request);
            let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
            let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));

            let outcome = send_with_retry("anthropic", &retry, &cancel, || {
                client
                    .post(&url)
                    .header("x-api-key", &api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .header("content-type", "application/json")
                    .body(body_text.clone())
            })
            .await;

            let response = match outcome {
                SendOutcome::Cancelled => return,
                SendOutcome::Error(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
                SendOutcome::Response(response) => response,
            };

            let mut state = AnthropicState::default();
            let mut decoder = SseDecoder::new();
            let byte_stream = response.bytes_stream();
            futures::pin_mut!(byte_stream);
            let mut terminated = false;
            let mut cancelled = false;

            'read: loop {
                match next_stream_or_cancel(byte_stream.as_mut(), &cancel).await {
                    NextOutcome::Cancelled => {
                        cancelled = true;
                        break 'read;
                    }
                    NextOutcome::Eof => {
                        for payload in decoder.finish() {
                            let (events, done) = handle_anthropic_payload(&payload, &mut state);
                            for event in events {
                                yield event;
                            }
                            if done {
                                terminated = true;
                                break 'read;
                            }
                        }
                        break 'read;
                    }
                    NextOutcome::Item(Ok(bytes)) => {
                        for payload in decoder.push(&bytes) {
                            let (events, done) = handle_anthropic_payload(&payload, &mut state);
                            for event in events {
                                yield event;
                            }
                            if done {
                                terminated = true;
                                break 'read;
                            }
                        }
                    }
                    NextOutcome::Item(Err(error)) => {
                        yield ModelEvent::Error(LoomError::provider(format!(
                            "anthropic stream read error: {error}"
                        )));
                        terminated = true;
                        break 'read;
                    }
                }
            }

            if !cancelled && !terminated {
                yield ModelEvent::Error(LoomError::provider(
                    "anthropic stream ended before message_stop",
                ));
            }
        })
    }
}

pub fn build_anthropic_request(request: &ModelRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert(
        "max_tokens".into(),
        json!(request.params.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)),
    );
    body.insert("stream".into(), Value::Bool(true));
    if let Some(temperature) = request.params.temperature {
        body.insert("temperature".into(), json_f32(temperature));
    }
    if let Some(thinking) = &request.params.thinking
        && thinking.enabled
    {
        body.insert(
            "thinking".into(),
            json!({
                "type": "enabled",
                "budget_tokens": thinking.budget_tokens.unwrap_or(DEFAULT_THINKING_BUDGET),
            }),
        );
    }

    let mut mapped_messages: Vec<(String, Vec<Value>)> = Vec::new();

    for message in &request.messages {
        match message.role {
            // v2 carries the canonical system prompt in `ModelRequest::system`;
            // legacy `Role::System` entries are ignored to avoid double-sending it.
            Role::System => {}
            Role::User => {
                let mut content = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text } => {
                            content.push(json!({"type": "text", "text": text}));
                        }
                        ContentBlock::Hint { hint } => {
                            content.push(json!({"type": "text", "text": hint}));
                        }
                        ContentBlock::Custom { .. } => {}
                        ContentBlock::Image { media_type, data } => {
                            content.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": media_type,
                                    "data": data,
                                }
                            }));
                        }
                        ContentBlock::ToolResult {
                            tool_call_id,
                            content: nested,
                            is_error,
                            ..
                        } => {
                            content.push(anthropic_tool_result(tool_call_id, nested, *is_error));
                        }
                        _ => {}
                    }
                }
                push_mapped_message(&mut mapped_messages, "user", content);
            }
            Role::Tool => {
                let mut content = Vec::new();
                for block in &message.content {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        content: nested,
                        is_error,
                        ..
                    } = block
                    {
                        content.push(anthropic_tool_result(tool_call_id, nested, *is_error));
                    }
                }
                push_mapped_message(&mut mapped_messages, "user", content);
            }
            Role::Assistant => {
                let mut content = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text } => {
                            content.push(json!({"type": "text", "text": text}));
                        }
                        ContentBlock::Hint { hint } => {
                            content.push(json!({"type": "text", "text": hint}));
                        }
                        ContentBlock::Custom { .. } => {}
                        ContentBlock::Thinking {
                            thinking,
                            signature: Some(signature),
                        } => {
                            content.push(json!({
                                "type": "thinking",
                                "thinking": thinking,
                                "signature": signature,
                            }));
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            content.push(json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": arguments,
                            }));
                        }
                        _ => {}
                    }
                }
                push_mapped_message(&mut mapped_messages, "assistant", content);
            }
        }
    }

    if let Some(system) = &request.system
        && !system.is_empty()
    {
        body.insert("system".into(), Value::String(system.clone()));
    }

    let messages: Vec<Value> = mapped_messages
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect();
    body.insert("messages".into(), Value::Array(messages));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    Value::Object(body)
}

fn push_mapped_message(messages: &mut Vec<(String, Vec<Value>)>, role: &str, content: Vec<Value>) {
    if content.is_empty() {
        return;
    }
    if let Some((last_role, last_content)) = messages.last_mut()
        && last_role.as_str() == role
    {
        last_content.extend(content);
        return;
    }
    messages.push((role.to_string(), content));
}

fn anthropic_tool_result(tool_call_id: &str, content: &[ContentBlock], is_error: bool) -> Value {
    let text: String = content.iter().filter_map(text_of_block).collect();
    let mut object = Map::new();
    object.insert("type".into(), json!("tool_result"));
    object.insert("tool_use_id".into(), json!(tool_call_id));
    object.insert("content".into(), json!([{"type": "text", "text": text}]));
    if is_error {
        object.insert("is_error".into(), Value::Bool(true));
    }
    Value::Object(object)
}

#[derive(Debug, Default)]
struct AnthropicUsageState {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

impl AnthropicUsageState {
    fn apply(&mut self, usage: &Value) {
        if let Some(value) = usage.get("input_tokens").and_then(Value::as_u64) {
            self.input_tokens = self.input_tokens.max(value);
        }
        if let Some(value) = usage.get("output_tokens").and_then(Value::as_u64) {
            self.output_tokens = self.output_tokens.max(value);
        }
        if let Some(value) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.cache_read_input_tokens =
                Some(self.cache_read_input_tokens.unwrap_or(0).max(value));
        }
        if let Some(value) = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.cache_creation_input_tokens =
                Some(self.cache_creation_input_tokens.unwrap_or(0).max(value));
        }
    }

    fn finish(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
        }
    }
}

#[derive(Debug)]
enum BlockState {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
}

#[derive(Debug, Default)]
struct AnthropicState {
    blocks: BTreeMap<usize, BlockState>,
    usage: AnthropicUsageState,
    stop_reason: Option<StopReason>,
}

impl AnthropicState {
    fn event_index(value: &Value) -> usize {
        value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize
    }
}

fn map_anthropic_stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        _ => StopReason::EndTurn,
    }
}

fn handle_anthropic_payload(payload: &str, state: &mut AnthropicState) -> (Vec<ModelEvent>, bool) {
    let value: Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => {
            return (
                vec![ModelEvent::Error(LoomError::provider(format!(
                    "anthropic stream invalid JSON: {error}"
                )))],
                true,
            );
        }
    };

    let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    let mut events = Vec::new();

    match event_type {
        "message_start" => {
            if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                state.usage.apply(usage);
            }
        }
        "content_block_start" => {
            let index = AnthropicState::event_index(&value);
            let Some(block) = value.get("content_block") else {
                return (events, false);
            };
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            match block_type {
                "text" => {
                    let text = block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !text.is_empty() {
                        events.push(ModelEvent::TextDelta {
                            delta: text.clone(),
                        });
                    }
                    state.blocks.insert(index, BlockState::Text { text });
                }
                "thinking" => {
                    let thinking = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let signature = block
                        .get("signature")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !thinking.is_empty() {
                        events.push(ModelEvent::ThinkingDelta {
                            delta: thinking.clone(),
                        });
                    }
                    state.blocks.insert(
                        index,
                        BlockState::Thinking {
                            thinking,
                            signature,
                        },
                    );
                }
                "tool_use" => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    events.push(ModelEvent::ToolCallStart {
                        index,
                        id: id.clone(),
                        name: name.clone(),
                    });
                    state.blocks.insert(
                        index,
                        BlockState::ToolUse {
                            id,
                            name,
                            json: String::new(),
                        },
                    );
                }
                _ => {}
            }
        }
        "content_block_delta" => {
            let index = AnthropicState::event_index(&value);
            let Some(delta) = value.get("delta") else {
                return (events, false);
            };
            let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
            match delta_type {
                "text_delta" => {
                    let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                    if let Some(BlockState::Text { text: acc }) = state.blocks.get_mut(&index) {
                        acc.push_str(text);
                    }
                    events.push(ModelEvent::TextDelta {
                        delta: text.to_string(),
                    });
                }
                "thinking_delta" => {
                    let thinking = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                    if let Some(BlockState::Thinking { thinking: acc, .. }) =
                        state.blocks.get_mut(&index)
                    {
                        acc.push_str(thinking);
                    }
                    events.push(ModelEvent::ThinkingDelta {
                        delta: thinking.to_string(),
                    });
                }
                "signature_delta" => {
                    let signature = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                    if let Some(BlockState::Thinking { signature: acc, .. }) =
                        state.blocks.get_mut(&index)
                    {
                        acc.push_str(signature);
                    }
                }
                "input_json_delta" => {
                    let partial = delta
                        .get("partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if let Some(BlockState::ToolUse { json: acc, .. }) =
                        state.blocks.get_mut(&index)
                    {
                        acc.push_str(partial);
                    }
                    events.push(ModelEvent::ToolCallArgsDelta {
                        index,
                        delta: partial.to_string(),
                    });
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            let index = AnthropicState::event_index(&value);
            events.push(ModelEvent::BlockEnd { index });
        }
        "message_delta" => {
            if let Some(stop_reason) = value
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(Value::as_str)
            {
                state.stop_reason = Some(map_anthropic_stop_reason(stop_reason));
            }
            if let Some(usage) = value.get("usage") {
                state.usage.apply(usage);
            }
        }
        "message_stop" => {
            let mut content = Vec::new();
            for block in state.blocks.values() {
                match block {
                    BlockState::Text { text } => {
                        content.push(ContentBlock::Text { text: text.clone() })
                    }
                    BlockState::Thinking {
                        thinking,
                        signature,
                    } => content.push(ContentBlock::Thinking {
                        thinking: thinking.clone(),
                        signature: if signature.is_empty() {
                            None
                        } else {
                            Some(signature.clone())
                        },
                    }),
                    BlockState::ToolUse { id, name, json } => {
                        let arguments = if json.trim().is_empty() {
                            json!({})
                        } else {
                            match serde_json::from_str::<Value>(json) {
                                Ok(value) => value,
                                Err(error) => {
                                    events.push(ModelEvent::Error(LoomError::provider(format!(
                                        "invalid tool arguments JSON: {error}"
                                    ))));
                                    return (events, true);
                                }
                            }
                        };
                        content.push(ContentBlock::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments,
                        });
                    }
                }
            }
            events.push(ModelEvent::Message(Message {
                role: Role::Assistant,
                content,
                stop_reason: Some(state.stop_reason.clone().unwrap_or(StopReason::EndTurn)),
                usage: Some(state.usage.finish()),
            }));
            return (events, true);
        }
        "error" => {
            let error = value.get("error");
            let error_type = error
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let message = error
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            events.push(ModelEvent::Error(provider_error_from_message(format!(
                "anthropic stream error ({error_type}): {message}"
            ))));
            return (events, true);
        }
        _ => {}
    }

    (events, false)
}
