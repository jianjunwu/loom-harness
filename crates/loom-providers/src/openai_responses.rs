use std::collections::BTreeMap;

use loom_core::{
    ContentBlock, LoomError, MediaKind, MediaSource, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, Role, StopReason, Usage,
};
use serde_json::{Map, Value, json};
use tracing::Instrument;

use crate::auth::{AuthStyle, ProviderAuth, apply_headers, request_headers};
use crate::errors::{SendOutcome, classify_stream_read_error, send_once};
use crate::images::{OPENAI_MEDIA_LIMITS, validate_request_media};
use crate::params::{insert_responses_tool_choice, insert_top_p, merge_extra};
use crate::shared::{
    NextOutcome, json_f32, media_kind_label, next_stream_or_cancel, outbound_blocks,
    provider_error_from_message, stream_protocol_error, unsupported_media,
};
use crate::sse::SseDecoder;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const REASONING_EFFORT: &str = "medium";

#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
    auth: ProviderAuth,
    base_url: String,
}

impl OpenAiResponsesProvider {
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

impl ModelProvider for OpenAiResponsesProvider {
    fn name(&self) -> &str {
        "openai-responses"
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
                provider = "openai-responses",
                model = %request.model,
                status = tracing::field::Empty,
            );
            if let Err(error) = validate_request_media(&request, OPENAI_MEDIA_LIMITS) {
                yield ModelEvent::Error(error);
                return;
            }
            let body = match build_responses_request(&request) {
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
            )
            .await
            {
                Ok(headers) => headers,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };
            let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
            let url = format!("{}/responses", base_url.trim_end_matches('/'));

            // One attempt only: retries are owned by the core RetryMiddleware.
            let outcome = send_once("openai-responses", &cancel, || {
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

            let mut state = ResponsesState {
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
                            let (events, done) = handle_responses_payload(&payload, &mut state);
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
                            let (events, done) = handle_responses_payload(&payload, &mut state);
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
                        let error = classify_stream_read_error("openai-responses", &error);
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
                    "openai-responses stream ended before response.completed",
                ));
            }
        })
    }
}

/// Map a `ModelRequest` into a Responses API request body. Messages become
/// input items: user messages are content-part arrays (`input_text` /
/// `input_image`), assistant text becomes an assistant `output_text` item,
/// assistant `ToolCall` blocks become flat `function_call` items keyed by
/// their call id, and tool results become `function_call_output` items whose
/// output is plain text or, when nested media is present, an input-part array.
pub fn build_responses_request(request: &ModelRequest) -> Result<Value, LoomError> {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("stream".into(), Value::Bool(true));
    if let Some(system) = &request.system
        && !system.is_empty()
    {
        body.insert("instructions".into(), Value::String(system.clone()));
    }
    if let Some(max_tokens) = request.params.max_tokens {
        body.insert("max_output_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.params.temperature {
        body.insert("temperature".into(), json_f32(temperature));
    }
    insert_top_p(&mut body, request.params.top_p);
    // The Responses API has no `stop` parameter; `params.stop` is intentionally
    // ignored and callers needing provider-specific options use `params.extra`.
    insert_responses_tool_choice(&mut body, request.params.tool_choice.as_ref());
    if let Some(thinking) = &request.params.thinking
        && thinking.enabled
    {
        body.insert("reasoning".into(), json!({"effort": REASONING_EFFORT}));
    }
    if let Some(schema) = &request.params.response_schema {
        // Strict mode is left off so schemas with optional fields stay valid.
        body.insert(
            "text".into(),
            json!({
                "format": {
                    "type": "json_schema",
                    "name": "response",
                    "schema": schema,
                }
            }),
        );
    }

    let mut input = Vec::new();
    for message in &request.messages {
        match message.role {
            // Canonical system prompt travels in `instructions`; legacy
            // Role::System entries are dropped to avoid double-sending it.
            Role::System => {}
            Role::User => {
                if let Some(item) = responses_user_item(&message.content)? {
                    input.push(item);
                }
            }
            Role::Assistant => {
                map_responses_assistant(message, "openai-responses", &request.model, &mut input)
            }
            Role::Tool => map_responses_tool_results(&message.content, &mut input)?,
        }
    }
    body.insert("input".into(), Value::Array(input));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    merge_extra(&mut body, request.params.extra.as_ref());

    Ok(Value::Object(body))
}

fn responses_user_item(blocks: &[ContentBlock]) -> Result<Option<Value>, LoomError> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                parts.push(json!({"type": "input_text", "text": text}));
            }
            ContentBlock::Hint { hint } => {
                parts.push(json!({"type": "input_text", "text": hint}));
            }
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => {
                parts.push(responses_media_part(*kind, media_type, source)?);
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(json!({"role": "user", "content": parts})))
    }
}

fn map_responses_assistant(message: &Message, provider: &str, model: &str, input: &mut Vec<Value>) {
    let blocks: Vec<&ContentBlock> = outbound_blocks(message, provider, model).collect();
    let mut texts = Vec::new();
    for block in &blocks {
        match block {
            ContentBlock::Text { text } => texts.push(text.clone()),
            ContentBlock::Hint { hint } => texts.push(hint.clone()),
            _ => {}
        }
    }
    if !texts.is_empty() {
        input.push(json!({
            "role": "assistant",
            "content": [{"type": "output_text", "text": texts.join("\n")}],
        }));
    }
    for block in &blocks {
        if let ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } = *block
        {
            let arguments = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string());
            input.push(json!({
                "type": "function_call",
                "call_id": id,
                "name": name,
                "arguments": arguments,
            }));
        }
    }
}

fn map_responses_tool_results(
    blocks: &[ContentBlock],
    input: &mut Vec<Value>,
) -> Result<(), LoomError> {
    for block in blocks {
        if let ContentBlock::ToolResult {
            tool_call_id,
            content,
            ..
        } = block
        {
            input.push(json!({
                "type": "function_call_output",
                "call_id": tool_call_id,
                "output": responses_tool_output(content)?,
            }));
        }
    }
    Ok(())
}

fn responses_tool_output(blocks: &[ContentBlock]) -> Result<Value, LoomError> {
    let mut texts = Vec::new();
    let mut media = Vec::new();
    collect_tool_output(blocks, &mut texts, &mut media)?;
    if media.is_empty() {
        return Ok(Value::String(texts.join("\n")));
    }
    let mut parts = Vec::new();
    if !texts.is_empty() {
        parts.push(json!({"type": "input_text", "text": texts.join("\n")}));
    }
    parts.extend(media);
    Ok(Value::Array(parts))
}

fn collect_tool_output(
    blocks: &[ContentBlock],
    texts: &mut Vec<String>,
    media: &mut Vec<Value>,
) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => texts.push(text.clone()),
            ContentBlock::Hint { hint } => texts.push(hint.clone()),
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => media.push(responses_media_part(*kind, media_type, source)?),
            ContentBlock::ToolResult { content, .. } => {
                collect_tool_output(content, texts, media)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn responses_media_part(
    kind: MediaKind,
    media_type: &str,
    source: &MediaSource,
) -> Result<Value, LoomError> {
    if kind != MediaKind::Image {
        return Err(unsupported_media(format!(
            "openai-responses does not support {} media ({media_type})",
            media_kind_label(kind)
        )));
    }
    match source {
        MediaSource::Base64 { data } => Ok(json!({
            "type": "input_image",
            "image_url": format!("data:{media_type};base64,{data}"),
        })),
        MediaSource::Url { url } => Ok(json!({
            "type": "input_image",
            "image_url": url,
        })),
        MediaSource::Artifact(_) => Err(unsupported_media(format!(
            "media artifact for {media_type} must be resolved before calling openai-responses"
        ))),
    }
}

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

#[derive(Debug, Default)]
struct ResponsesState {
    /// Streamed blocks are keyed by the Responses `output_index` so deltas and
    /// the final assistant content blocks line up in source order.
    texts: BTreeMap<usize, ResponsesTextState>,
    tools: BTreeMap<usize, ResponsesToolState>,
    model: String,
}

impl ResponsesState {
    fn push_text_delta(&mut self, index: usize, delta: &str, events: &mut Vec<ModelEvent>) {
        if delta.is_empty() {
            return;
        }
        let entry = self.texts.entry(index).or_default();
        entry.text.push_str(delta);
        entry.delta_emitted = true;
        events.push(ModelEvent::TextDelta {
            index,
            delta: delta.to_string(),
        });
    }

    fn sync_text(&mut self, index: usize, text: &str, events: &mut Vec<ModelEvent>) {
        if text.is_empty() {
            return;
        }
        let entry = self.texts.entry(index).or_default();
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

    fn register_tool(
        &mut self,
        index: usize,
        call_id: &str,
        name: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        let entry = self.tools.entry(index).or_default();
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

    fn push_tool_args(&mut self, index: usize, delta: &str, events: &mut Vec<ModelEvent>) {
        if delta.is_empty() {
            return;
        }
        let entry = self.tools.entry(index).or_default();
        entry.arguments.push_str(delta);
        entry.args_emitted = true;
        events.push(ModelEvent::ToolCallArgsDelta {
            index,
            delta: delta.to_string(),
        });
    }

    fn sync_tool_args(&mut self, index: usize, arguments: &str, events: &mut Vec<ModelEvent>) {
        if arguments.is_empty() {
            return;
        }
        let entry = self.tools.entry(index).or_default();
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

fn handle_responses_payload(payload: &str, state: &mut ResponsesState) -> (Vec<ModelEvent>, bool) {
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
        "response.output_text.delta" => {
            let index = output_index(&value);
            let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
            state.push_text_delta(index, delta, &mut events);
        }
        "response.output_text.done" => {
            let index = output_index(&value);
            let text = value.get("text").and_then(Value::as_str).unwrap_or("");
            state.sync_text(index, text, &mut events);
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
            _ => {}
        }
    }
    texts.join("\n")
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
    state: &ResponsesState,
) -> (Vec<ModelEvent>, bool) {
    let usage = responses_usage(response.get("usage"));
    let mut content = Vec::new();

    if let Some(output) = response.get("output").and_then(Value::as_array)
        && !output.is_empty()
    {
        for (index, item) in output.iter().enumerate() {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "message" => {
                    let mut text = message_item_text(item);
                    if text.is_empty()
                        && let Some(entry) = state.texts.get(&index)
                    {
                        text = entry.text.clone();
                    }
                    if !text.is_empty() {
                        content.push(ContentBlock::Text { text });
                    }
                }
                "function_call" => {
                    let call_id = function_call_id(item).to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let mut arguments = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if arguments.trim().is_empty()
                        && let Some(entry) = state.tools.get(&index)
                    {
                        arguments = entry.arguments.clone();
                    }
                    let parsed = match parse_tool_arguments(&arguments) {
                        Ok(value) => value,
                        Err(error) => {
                            return (vec![ModelEvent::Error(error)], true);
                        }
                    };
                    content.push(ContentBlock::ToolCall {
                        id: call_id,
                        name,
                        arguments: parsed,
                    });
                }
                _ => {}
            }
        }
    }

    if content.is_empty() {
        match fallback_responses_content(state) {
            Ok(blocks) => content = blocks,
            Err(error) => return (vec![ModelEvent::Error(error)], true),
        }
    }

    let has_tool_call = content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
    let incomplete = event_incomplete
        || response.get("status").and_then(Value::as_str) == Some("incomplete")
        || response
            .get("incomplete_details")
            .is_some_and(|details| !details.is_null());
    let stop_reason = if has_tool_call {
        StopReason::ToolUse
    } else if incomplete {
        // Responses reports truncation via an `incomplete` response status;
        // the harness models a token-budget cutoff as `MaxTokens`.
        StopReason::MaxTokens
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

fn fallback_responses_content(state: &ResponsesState) -> Result<Vec<ContentBlock>, LoomError> {
    let mut indices: Vec<usize> = state
        .texts
        .keys()
        .chain(state.tools.keys())
        .copied()
        .collect();
    indices.sort_unstable();
    indices.dedup();
    let mut content = Vec::new();
    for index in indices {
        if let Some(tool) = state.tools.get(&index) {
            if tool.call_id.is_empty() && tool.name.is_empty() && tool.arguments.is_empty() {
                continue;
            }
            content.push(ContentBlock::ToolCall {
                id: tool.call_id.clone(),
                name: tool.name.clone(),
                arguments: parse_tool_arguments(&tool.arguments)?,
            });
        } else if let Some(text) = state.texts.get(&index)
            && !text.text.is_empty()
        {
            content.push(ContentBlock::Text {
                text: text.text.clone(),
            });
        }
    }
    Ok(content)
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
    let cached = usage
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    // Responses input_tokens includes cached tokens; normalize to the
    // Anthropic-style exclusive convention used by core usage/context math.
    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_sub(cached.unwrap_or(0));
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens: cached,
        cache_creation_input_tokens: None,
    }
}
