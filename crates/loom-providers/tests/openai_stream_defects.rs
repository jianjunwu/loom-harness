use futures::StreamExt;
use loom_core::{CancellationToken, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest};
use loom_providers::OpenAiProvider;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request() -> ModelRequest {
    ModelRequest {
        model: "gpt-4o".into(),
        system: None,
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

async fn stream_openai(sse: &str) -> Vec<ModelEvent> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let provider = OpenAiProvider::new("test-key").with_base_url(server.uri());
    provider.stream(request()).collect().await
}

#[tokio::test]
async fn missing_finish_reason_is_a_stream_protocol_error() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let events = stream_openai(sse).await;
    let last = events.last().expect("terminal event");
    assert!(
        matches!(last, ModelEvent::Error(error) if error.message.contains("finish_reason")),
        "missing finish reason must not finalize as a message: {events:?}"
    );
}
