use std::collections::BTreeMap;

use loom_core::{
    ContentBlock, ErrorKind, LoomError, MediaKind, MediaSource, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, Role, StopReason, Usage,
};
use serde_json::{Map, Value, json};
use tracing::Instrument;

use crate::auth::{AuthStyle, ProviderAuth, apply_headers, request_headers};
use crate::errors::{SendOutcome, classify_stream_read_error, send_once};
use crate::images::{OPENAI_MEDIA_LIMITS, validate_request_media};
use crate::params::{insert_openai_tool_choice, insert_stop_openai, insert_top_p, merge_extra};
use crate::shared::{
    NextOutcome, join_text_blocks, join_text_blocks_iter, json_f32, media_kind_label,
    next_stream_or_cancel, outbound_blocks, provider_error_from_message, reasoning_effort,
    stream_protocol_error, unsupported_media,
};
use crate::sse::SseDecoder;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
/// Chat-completions tool messages are text-only. When a tool result carries
/// media, the text stays in the tool message and the media moves into an
/// extra user message appended after the consecutive tool messages.
const TOOL_MEDIA_REPLACEMENT: &str = "(see attached image)";
const TOOL_MEDIA_FOLLOWUP_NOTE: &str = "(images attached in the following user message)";
const TOOL_MEDIA_CAPTION: &str = "(images attached from the preceding tool results)";

#[derive(Clone)]
pub struct OpenAiProvider {
    client: reqwest::Client,
    auth: ProviderAuth,
    base_url: String,
}

impl OpenAiProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::from_api_key(api_key)
    }

    pub fn from_api_key(api_key: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            auth: ProviderAuth::api_key(api_key),
            base_url: DEFAULT_BASE_URL.to_string(),
        }
    }

    pub fn from_env() -> Result<Self, LoomError> {
        match std::env::var("OPENAI_API_KEY") {
            Ok(api_key) if !api_key.trim().is_empty() => Ok(Self::from_api_key(api_key)),
            _ => Err(LoomError::config("OPENAI_API_KEY is not set or is empty")),
        }
    }

    /// Replace the provider authentication (API key or OAuth). An auth-level
    /// base URL, when set, overrides the provider base URL.
    pub fn with_auth(mut self, auth: ProviderAuth) -> Self {
        if let Some(base_url) = auth.base_url() {
            self.base_url = base_url.to_string();
        }
        self.auth = auth;
        self
    }

    /// Add a custom request header; overrides colliding auth/default headers.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.auth = self.auth.with_header(name, value);
        self
    }

    /// Add multiple custom request headers.
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.auth = self.auth.with_headers(headers);
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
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

impl ModelProvider for OpenAiProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let client = self.client.clone();
        let auth = self.auth.clone();
        let base_url = self.base_url.clone();

        Box::pin(async_stream::stream! {
            // Debug-level span: libraries only emit spans; the host installs
            // the subscriber/exporter and decides filtering.
            let request_span = tracing::debug_span!(
                "provider.request",
                provider = "openai",
                model = %request.model,
                status = tracing::field::Empty,
            );
            if let Err(error) = validate_request_media(&request, OPENAI_MEDIA_LIMITS) {
                yield ModelEvent::Error(error);
                return;
            }
            let body = match build_openai_request(&request) {
                Ok(body) => body,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };
            let cancel = request.cancel.clone();
            let headers = match request_headers(
                &auth,
                &client,
                AuthStyle::Bearer,
                &[("content-type", "application/json")],
                &cancel,
            )
            .await
            {
                Ok(headers) => headers,
                Err(error) if error.kind == ErrorKind::Cancelled => return,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };
            let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
            let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));

            // One attempt only: retries are owned by the core RetryMiddleware.
            let outcome = send_once("openai", &cancel, || {
                apply_headers(client.post(&url), &headers).body(body_text.clone())
            })
            .instrument(request_span.clone())
            .await;

            let response = match outcome {
                SendOutcome::Cancelled => return,
                SendOutcome::Error(error) => {
                    if let Some(status) = crate::errors::http_status_of(&error) {
                        request_span.record("status", status);
                    }
                    {
                        let _enter = request_span.enter();
                        tracing::debug!(error = %error, "provider request failed");
                    }
                    yield ModelEvent::Error(error);
                    return;
                }
                SendOutcome::Response(response) => {
                    request_span.record("status", response.status().as_u16());
                    response
                }
            };

            let mut state = OpenAiState {
                model: request.model.clone(),
                ..Default::default()
            };
            let mut decoder = SseDecoder::new();
            let byte_stream = response.bytes_stream();
            futures::pin_mut!(byte_stream);
            let mut terminated = false;
            let mut cancelled = false;

            'read: loop {
                match next_stream_or_cancel(byte_stream.as_mut(), &cancel)
                    .instrument(request_span.clone())
                    .await
                {
                    NextOutcome::Cancelled => {
                        cancelled = true;
                        break 'read;
                    }
                    NextOutcome::Eof => {
                        for payload in decoder.finish() {
                            let events = handle_openai_payload(&payload, &mut state);
                            let done = events.iter().any(is_terminal_event);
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
                            let events = handle_openai_payload(&payload, &mut state);
                            let done = events.iter().any(is_terminal_event);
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
                        let error = classify_stream_read_error("openai", &error);
                        {
                            let _enter = request_span.enter();
                            tracing::debug!(error = %error, "provider stream read failed");
                        }
                        yield ModelEvent::Error(error);
                        terminated = true;
                        break 'read;
                    }
                }
            }

            if !cancelled && !terminated {
                yield ModelEvent::Error(stream_protocol_error(
                    "openai stream ended before [DONE]",
                ));
            }
        })
    }
}

fn is_terminal_event(event: &ModelEvent) -> bool {
    matches!(event, ModelEvent::Message(_) | ModelEvent::Error(_))
}

pub fn build_openai_request(request: &ModelRequest) -> Result<Value, LoomError> {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if let Some(max_tokens) = request.params.max_tokens {
        body.insert("max_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.params.temperature {
        body.insert("temperature".into(), json_f32(temperature));
    }
    insert_top_p(&mut body, request.params.top_p);
    insert_stop_openai(&mut body, request.params.stop.as_deref());
    insert_openai_tool_choice(&mut body, request.params.tool_choice.as_ref());
    if let Some(thinking) = &request.params.thinking
        && thinking.enabled
    {
        // Chat completions expose a single reasoning-effort lever; derive it
        // from the configured thinking budget.
        body.insert(
            "reasoning_effort".into(),
            json!(reasoning_effort(thinking.budget_tokens)),
        );
    }
    if let Some(schema) = &request.params.response_schema {
        // Strict mode is left off so schemas with optional fields stay valid.
        body.insert(
            "response_format".into(),
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "response",
                    "schema": schema,
                }
            }),
        );
    }

    let mut messages: Vec<Value> = Vec::new();
    // v2 carries the canonical system prompt in `ModelRequest::system`; it is
    // prepended as the first message, and legacy `Role::System` entries are
    // ignored to avoid double-sending it.
    if let Some(system) = &request.system
        && !system.is_empty()
    {
        messages.push(json!({"role": "system", "content": system}));
    }
    let input = &request.messages;
    let mut index = 0;
    while index < input.len() {
        let message = &input[index];
        match message.role {
            Role::System => {
                index += 1;
            }
            Role::User => {
                let content = openai_user_content(&message.content)?;
                messages.push(json!({"role": "user", "content": content}));
                index += 1;
            }
            Role::Assistant => {
                let blocks: Vec<&ContentBlock> =
                    outbound_blocks(message, "openai", &request.model).collect();
                let content_text = join_text_blocks_iter(blocks.iter().copied(), "\n");
                let tool_calls: Vec<Value> = blocks
                    .iter()
                    .filter_map(|block| match *block {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let arguments = serde_json::to_string(arguments)
                                .unwrap_or_else(|_| "{}".to_string());
                            Some(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": arguments,
                                }
                            }))
                        }
                        _ => None,
                    })
                    .collect();
                let mut object = Map::new();
                object.insert("role".into(), json!("assistant"));
                let content_value = if content_text.is_empty() && !tool_calls.is_empty() {
                    Value::Null
                } else {
                    Value::String(content_text)
                };
                object.insert("content".into(), content_value);
                if !tool_calls.is_empty() {
                    object.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                messages.push(Value::Object(object));
                index += 1;
            }
            Role::Tool => {
                // Consume all consecutive tool messages so media from every
                // tool result in the run is collected into one follow-up user
                // message placed after the last tool message.
                let mut collected_media = Vec::new();
                while index < input.len() && input[index].role == Role::Tool {
                    for block in &input[index].content {
                        if let ContentBlock::ToolResult {
                            tool_call_id,
                            content,
                            ..
                        } = block
                        {
                            let mapped = map_openai_tool_result(content)?;
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_call_id,
                                "content": mapped.text,
                            }));
                            collected_media.extend(mapped.media);
                        }
                    }
                    index += 1;
                }
                if !collected_media.is_empty() {
                    let mut parts = Vec::with_capacity(collected_media.len() + 1);
                    parts.push(json!({"type": "text", "text": TOOL_MEDIA_CAPTION}));
                    parts.extend(collected_media);
                    messages.push(json!({"role": "user", "content": parts}));
                }
            }
        }
    }
    body.insert("messages".into(), Value::Array(messages));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    merge_extra(&mut body, request.params.extra.as_ref());

    Ok(Value::Object(body))
}

fn openai_user_content(blocks: &[ContentBlock]) -> Result<Value, LoomError> {
    let all_text = blocks
        .iter()
        .all(|block| matches!(block, ContentBlock::Text { .. }));
    if all_text {
        let content: String = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        return Ok(Value::String(content));
    }
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                parts.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Hint { hint } => {
                parts.push(json!({"type": "text", "text": hint}));
            }
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => {
                parts.push(openai_media_part(*kind, media_type, source)?);
            }
            _ => {}
        }
    }
    Ok(Value::Array(parts))
}

struct OpenAiToolContent {
    text: String,
    media: Vec<Value>,
}

fn map_openai_tool_result(content: &[ContentBlock]) -> Result<OpenAiToolContent, LoomError> {
    let mut media = Vec::new();
    collect_openai_media(content, &mut media)?;
    let raw_text = join_text_blocks(content, "\n");
    let text = if media.is_empty() {
        raw_text
    } else if raw_text.is_empty() {
        TOOL_MEDIA_REPLACEMENT.to_string()
    } else {
        format!("{raw_text}\n{TOOL_MEDIA_FOLLOWUP_NOTE}")
    };
    Ok(OpenAiToolContent { text, media })
}

fn collect_openai_media(blocks: &[ContentBlock], media: &mut Vec<Value>) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => media.push(openai_media_part(*kind, media_type, source)?),
            ContentBlock::ToolResult { content, .. } => {
                collect_openai_media(content, media)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn openai_media_part(
    kind: MediaKind,
    media_type: &str,
    source: &MediaSource,
) -> Result<Value, LoomError> {
    if kind != MediaKind::Image {
        return Err(unsupported_media(format!(
            "openai does not support {} media ({media_type})",
            media_kind_label(kind)
        )));
    }
    match source {
        MediaSource::Base64 { data } => Ok(json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{media_type};base64,{data}")
            }
        })),
        MediaSource::Url { url } => Ok(json!({
            "type": "image_url",
            "image_url": { "url": url }
        })),
        MediaSource::Artifact(_) => Err(unsupported_media(format!(
            "media artifact for {media_type} must be resolved before calling openai"
        ))),
    }
}

#[derive(Debug, Default)]
struct OpenAiToolCallState {
    id: String,
    name: String,
    arguments: String,
    start_emitted: bool,
}

#[derive(Debug, Clone, Copy)]
enum OpenAiBlockKind {
    Thinking,
    Text,
    Tool(usize),
}

#[derive(Debug, Default)]
struct OpenAiState {
    text: String,
    thinking: String,
    /// Block indices are assigned by first appearance so streamed deltas line
    /// up with the blocks emitted in the final `Message`; `blocks` records the
    /// kind occupying each assigned index so final content follows that order.
    block_count: usize,
    blocks: Vec<OpenAiBlockKind>,
    thinking_block: Option<usize>,
    text_block: Option<usize>,
    tool_blocks: BTreeMap<usize, usize>,
    tool_calls: BTreeMap<usize, OpenAiToolCallState>,
    stop_reason: Option<StopReason>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    model: String,
}

impl OpenAiState {
    fn thinking_block(&mut self) -> usize {
        if let Some(index) = self.thinking_block {
            index
        } else {
            let index = self.block_count;
            self.block_count += 1;
            self.thinking_block = Some(index);
            self.blocks.push(OpenAiBlockKind::Thinking);
            index
        }
    }

    fn text_block(&mut self) -> usize {
        if let Some(index) = self.text_block {
            index
        } else {
            let index = self.block_count;
            self.block_count += 1;
            self.text_block = Some(index);
            self.blocks.push(OpenAiBlockKind::Text);
            index
        }
    }

    fn tool_block(&mut self, tool_index: usize) -> usize {
        if let Some(&index) = self.tool_blocks.get(&tool_index) {
            index
        } else {
            let index = self.block_count;
            self.block_count += 1;
            self.tool_blocks.insert(tool_index, index);
            self.blocks.push(OpenAiBlockKind::Tool(tool_index));
            index
        }
    }

    fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
        }
    }

    fn finalize(&self) -> Vec<ModelEvent> {
        let mut content = Vec::new();
        for kind in &self.blocks {
            match *kind {
                OpenAiBlockKind::Thinking => {
                    if !self.thinking.is_empty() {
                        content.push(ContentBlock::Thinking {
                            thinking: self.thinking.clone(),
                            signature: None,
                        });
                    }
                }
                OpenAiBlockKind::Text => {
                    if !self.text.is_empty() {
                        content.push(ContentBlock::Text {
                            text: self.text.clone(),
                        });
                    }
                }
                OpenAiBlockKind::Tool(tool_index) => {
                    let Some(tool_call) = self.tool_calls.get(&tool_index) else {
                        continue;
                    };
                    let trimmed = tool_call.arguments.trim();
                    let arguments = if trimmed.is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(value) => value,
                            Err(error) => {
                                return vec![ModelEvent::Error(stream_protocol_error(format!(
                                    "invalid tool arguments JSON: {error}"
                                )))];
                            }
                        }
                    };
                    content.push(ContentBlock::ToolCall {
                        id: tool_call.id.clone(),
                        name: tool_call.name.clone(),
                        arguments,
                    });
                }
            }
        }
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content,
            stop_reason: Some(self.stop_reason.clone().unwrap_or(StopReason::EndTurn)),
            usage: Some(self.usage()),
            provider: Some("openai".to_string()),
            model: Some(self.model.clone()),
        })]
    }
}

fn map_openai_finish_reason(reason: &str) -> Option<StopReason> {
    match reason {
        "stop" => Some(StopReason::EndTurn),
        "tool_calls" | "function_call" => Some(StopReason::ToolUse),
        "length" => Some(StopReason::MaxTokens),
        "content_filter" => Some(StopReason::EndTurn),
        _ => None,
    }
}

fn handle_openai_payload(payload: &str, state: &mut OpenAiState) -> Vec<ModelEvent> {
    if payload.trim() == "[DONE]" {
        return state.finalize();
    }

    let value: Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => {
            return vec![ModelEvent::Error(stream_protocol_error(format!(
                "openai stream invalid JSON: {error}"
            )))];
        }
    };

    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| error.as_str().map(str::to_string))
            .unwrap_or_else(|| error.to_string());
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| !code.is_empty())
            .or_else(|| {
                error
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|code| !code.is_empty())
            });
        return vec![ModelEvent::Error(provider_error_from_message(
            format!("openai stream error: {message}"),
            code,
        ))];
    }

    if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
        let prompt_details = usage.get("prompt_tokens_details");
        let cached = prompt_details
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
            .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64));
        let cache_write = prompt_details
            .and_then(|details| details.get("cache_write_tokens"))
            .and_then(Value::as_u64);
        if let Some(cached) = cached {
            state.cache_read_input_tokens = Some(cached);
        }
        if let Some(cache_write) = cache_write {
            state.cache_creation_input_tokens = Some(cache_write);
        }
        if let Some(prompt_tokens) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            // OpenAI's prompt_tokens includes cached and cache-write tokens;
            // normalize to the Anthropic-style exclusive convention so context
            // and cost math add both back without double counting.
            state.input_tokens = prompt_tokens
                .saturating_sub(cached.unwrap_or(0))
                .saturating_sub(cache_write.unwrap_or(0));
        }
        if let Some(value) = usage.get("completion_tokens").and_then(Value::as_u64) {
            state.output_tokens = value;
        }
    }

    let mut events = Vec::new();
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(delta) = choice.get("delta").filter(|delta| delta.is_object()) {
                // Compatible providers disagree on the reasoning field name;
                // use the first non-empty one so duplicated fields don't repeat.
                let reasoning = ["reasoning_content", "reasoning", "reasoning_text"]
                    .into_iter()
                    .find_map(|field| {
                        delta
                            .get(field)
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                    });
                if let Some(reasoning) = reasoning {
                    let index = state.thinking_block();
                    state.thinking.push_str(reasoning);
                    events.push(ModelEvent::ThinkingDelta {
                        index,
                        delta: reasoning.to_string(),
                    });
                }
                if let Some(content) = delta.get("content").and_then(Value::as_str)
                    && !content.is_empty()
                {
                    let index = state.text_block();
                    state.text.push_str(content);
                    events.push(ModelEvent::TextDelta {
                        index,
                        delta: content.to_string(),
                    });
                }
                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for (position, tool_call) in tool_calls.iter().enumerate() {
                        let tool_index = tool_call
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|index| index as usize)
                            .unwrap_or(position);
                        let block_index = state.tool_block(tool_index);
                        let id = tool_call
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty());
                        let function = tool_call.get("function");
                        let name = function
                            .and_then(|function| function.get("name"))
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty());
                        let arguments = function
                            .and_then(|function| function.get("arguments"))
                            .and_then(Value::as_str);

                        let entry = state.tool_calls.entry(tool_index).or_default();
                        if let Some(id) = id {
                            entry.id = id.to_string();
                        }
                        if let Some(name) = name {
                            entry.name = name.to_string();
                        }
                        if !entry.start_emitted && !entry.id.is_empty() && !entry.name.is_empty() {
                            entry.start_emitted = true;
                            events.push(ModelEvent::ToolCallStart {
                                index: block_index,
                                id: entry.id.clone(),
                                name: entry.name.clone(),
                            });
                        }
                        if let Some(arguments) = arguments
                            && !arguments.is_empty()
                        {
                            if !entry.start_emitted {
                                entry.start_emitted = true;
                                events.push(ModelEvent::ToolCallStart {
                                    index: block_index,
                                    id: entry.id.clone(),
                                    name: entry.name.clone(),
                                });
                            }
                            entry.arguments.push_str(arguments);
                            events.push(ModelEvent::ToolCallArgsDelta {
                                index: block_index,
                                delta: arguments.to_string(),
                            });
                        }
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
                && let Some(stop_reason) = map_openai_finish_reason(reason)
            {
                state.stop_reason = Some(stop_reason);
            }
        }
    }

    events
}
