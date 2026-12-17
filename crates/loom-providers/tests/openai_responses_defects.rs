use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
};
use loom_providers::OpenAiResponsesProvider;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: None,
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

async fn stream_responses(sse: &str) -> Vec<ModelEvent> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    provider.stream(request("gpt-4.1")).collect().await
}

fn message_of(events: &[ModelEvent]) -> &Message {
    events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("terminal message")
}

#[tokio::test]
async fn missing_output_index_correlates_items_by_id_instead_of_dropping_tools() {
    let sse = concat!(
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"summary_index\":0,\"delta\":\"think\"}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read\"}}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"a\\\":1}\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n"
    );
    let events = stream_responses(sse).await;
    let message = message_of(&events);
    assert_eq!(
        message.content,
        vec![
            ContentBlock::Thinking {
                thinking: "think".into(),
                signature: None,
            },
            ContentBlock::tool_call("call_1", "read", serde_json::json!({"a": 1})),
        ]
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::ToolCallStart { id, name, .. } if id == "call_1" && name == "read")),
        "tool call start should be emitted while streaming: {events:?}"
    );
}
