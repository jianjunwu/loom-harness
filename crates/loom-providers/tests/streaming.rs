use std::time::Duration;

use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, StopReason, Usage,
};
use loom_providers::{AnthropicProvider, OpenAiProvider, RetryConfig};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn anthropic_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: Some("stream system prompt".into()),
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

fn openai_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: Some("stream system prompt".into()),
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

fn request_json(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).expect("request body is valid JSON")
}

#[tokio::test]
async fn anthropic_happy_path_streams_events_and_sends_expected_request() {
    let server = MockServer::start().await;
    let sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-5","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":3,"cache_creation_input_tokens":2}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think."}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig123"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hello "}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"world"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":25}}

event: message_stop
data: {"type":"message_stop"}

"#;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;

    let expected = vec![
        ModelEvent::ThinkingDelta {
            delta: "Let me ".into(),
        },
        ModelEvent::ThinkingDelta {
            delta: "think.".into(),
        },
        ModelEvent::BlockEnd { index: 0 },
        ModelEvent::TextDelta {
            delta: "Hello ".into(),
        },
        ModelEvent::TextDelta {
            delta: "world".into(),
        },
        ModelEvent::BlockEnd { index: 1 },
        ModelEvent::ToolCallStart {
            index: 2,
            id: "toolu_1".into(),
            name: "read".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 2,
            delta: "{\"path\":".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 2,
            delta: "\"a.txt\"}".into(),
        },
        ModelEvent::BlockEnd { index: 2 },
        ModelEvent::Message(Message {
            role: loom_core::Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Let me think.".into(),
                    signature: Some("sig123".into()),
                },
                ContentBlock::Text {
                    text: "Hello world".into(),
                },
                ContentBlock::ToolCall {
                    id: "toolu_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                },
            ],
            stop_reason: Some(StopReason::ToolUse),
            usage: Some(Usage {
                input_tokens: 10,
                output_tokens: 25,
                cache_read_input_tokens: Some(3),
                cache_creation_input_tokens: Some(2),
            }),
        }),
    ];
    assert_eq!(events, expected);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = request_json(&requests[0]);
    assert_eq!(body["model"], "claude-sonnet-4-5");
    assert_eq!(body["stream"], true);
    assert_eq!(body["system"], "stream system prompt");
    assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
}

#[tokio::test]
async fn anthropic_retries_429_with_retry_after_then_succeeds() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":0}}}

data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}

data: {"type":"content_block_stop","index":0}

data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}

data: {"type":"message_stop"}

"#;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(json!({
                    "type": "error",
                    "error": {"type": "rate_limit_error", "message": "slow down"}
                })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new("test-key")
        .with_base_url(server.uri())
        .with_retry(RetryConfig {
            max_retries: 2,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(100),
        });
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;

    assert!(matches!(events.last(), Some(ModelEvent::Message(_))));
    assert_eq!(
        events,
        vec![
            ModelEvent::TextDelta { delta: "ok".into() },
            ModelEvent::BlockEnd { index: 0 },
            ModelEvent::Message(Message {
                role: loom_core::Role::Assistant,
                content: vec![ContentBlock::Text { text: "ok".into() }],
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: None,
                }),
            }),
        ]
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn anthropic_exhausted_500_emits_single_error_event() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"type": "error", "error": {"message": "boom"}})),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new("test-key")
        .with_base_url(server.uri())
        .with_retry(RetryConfig {
            max_retries: 1,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(5),
        });
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;

    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(LoomError::Provider(message)) => {
            assert!(message.contains("500"), "message was: {message}");
            assert!(message.contains("anthropic"), "message was: {message}");
        }
        other => panic!("expected provider error, got {other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn anthropic_401_emits_error_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "type": "error",
            "error": {"type": "authentication_error", "message": "invalid x-api-key"}
        })))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new("bad-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;

    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(LoomError::Provider(message)) => {
            assert!(message.contains("401"), "message was: {message}");
            assert!(
                message.contains("invalid x-api-key"),
                "message was: {message}"
            );
        }
        other => panic!("expected provider error, got {other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn openai_happy_path_streams_events_and_sends_expected_request() {
    let server = MockServer::start().await;
    let sse = r#"data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Think "},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"reasoning_content":"hard."},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":" world"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":""}},{"index":1,"id":"call_b","type":"function","function":{"name":"write","arguments":""}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}},{"index":1,"function":{"arguments":"{\"path\":"}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.txt\"}"}},{"index":1,"function":{"arguments":"\"b.txt\"}"}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: {"id":"chatcmpl-1","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34,"prompt_tokens_details":{"cached_tokens":5}}}

data: [DONE]

"#;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new("test-key").with_base_url(format!("{}/v1", server.uri()));
    let events: Vec<ModelEvent> = provider.stream(openai_request("gpt-4o")).collect().await;

    let expected = vec![
        ModelEvent::ThinkingDelta {
            delta: "Think ".into(),
        },
        ModelEvent::ThinkingDelta {
            delta: "hard.".into(),
        },
        ModelEvent::TextDelta {
            delta: "Hello".into(),
        },
        ModelEvent::TextDelta {
            delta: " world".into(),
        },
        ModelEvent::ToolCallStart {
            index: 0,
            id: "call_a".into(),
            name: "read".into(),
        },
        ModelEvent::ToolCallStart {
            index: 1,
            id: "call_b".into(),
            name: "write".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 0,
            delta: "{\"path\":".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 1,
            delta: "{\"path\":".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 0,
            delta: "\"a.txt\"}".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 1,
            delta: "\"b.txt\"}".into(),
        },
        ModelEvent::Message(Message {
            role: loom_core::Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Think hard.".into(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "Hello world".into(),
                },
                ContentBlock::ToolCall {
                    id: "call_a".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                },
                ContentBlock::ToolCall {
                    id: "call_b".into(),
                    name: "write".into(),
                    arguments: json!({"path": "b.txt"}),
                },
            ],
            stop_reason: Some(StopReason::ToolUse),
            usage: Some(Usage {
                // prompt_tokens (12) includes cached tokens (5); the adapter
                // normalizes to Anthropic-style exclusive input tokens.
                input_tokens: 7,
                output_tokens: 34,
                cache_read_input_tokens: Some(5),
                cache_creation_input_tokens: None,
            }),
        }),
    ];
    assert_eq!(events, expected);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = request_json(&requests[0]);
    assert_eq!(body["model"], "gpt-4o");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "stream system prompt"})
    );
    assert_eq!(
        body["messages"][1],
        json!({"role": "user", "content": "hello"})
    );
}

#[tokio::test]
async fn cancellation_during_retry_backoff_ends_silently() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new("test-key")
        .with_base_url(server.uri())
        .with_retry(RetryConfig {
            max_retries: 3,
            initial_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(10),
        });
    let request = anthropic_request("claude-sonnet-4-5");
    let cancel = request.cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        cancel.cancel();
    });

    let events: Vec<ModelEvent> = provider.stream(request).collect().await;
    assert!(events.is_empty());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn pre_cancelled_anthropic_request_yields_no_events() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template("data: {\"type\":\"message_stop\"}\n\n"))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new("test-key").with_base_url(server.uri());
    let request = anthropic_request("claude-sonnet-4-5");
    request.cancel.cancel();
    let events: Vec<ModelEvent> = provider.stream(request).collect().await;
    assert!(events.is_empty());
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty()
    );
}

#[tokio::test]
async fn pre_cancelled_openai_request_yields_no_events() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_template("data: [DONE]\n\n"))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new("test-key").with_base_url(format!("{}/v1", server.uri()));
    let request = openai_request("gpt-4o");
    request.cancel.cancel();
    let events: Vec<ModelEvent> = provider.stream(request).collect().await;
    assert!(events.is_empty());
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty()
    );
}
