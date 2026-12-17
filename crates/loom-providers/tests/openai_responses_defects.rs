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

#[tokio::test]
async fn reasoning_signature_backfills_encrypted_content_from_completed_response() {
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"item_id\":\"rs_1\",\"summary_index\":0,\"delta\":\"think\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}]}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}],\"encrypted_content\":\"opaque\"},{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
    );
    let events = stream_responses(sse).await;
    let message = message_of(&events);
    let signature = match &message.content[0] {
        ContentBlock::Thinking {
            signature: Some(signature),
            ..
        } => signature,
        other => panic!("expected signed thinking block, got {other:?}"),
    };
    let parsed: serde_json::Value = serde_json::from_str(signature).unwrap();
    assert_eq!(parsed["id"], "rs_1");
    assert_eq!(parsed["type"], "reasoning");
    assert_eq!(parsed["encrypted_content"], "opaque");
}

#[tokio::test]
async fn reasoning_signature_is_captured_from_output_item_done() {
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_2\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"item_id\":\"rs_2\",\"summary_index\":0,\"delta\":\"step\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_2\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"step\"}],\"encrypted_content\":\"enc\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
    );
    let events = stream_responses(sse).await;
    let message = message_of(&events);
    let signature = match &message.content[0] {
        ContentBlock::Thinking {
            signature: Some(signature),
            ..
        } => signature,
        other => panic!("expected signed thinking block, got {other:?}"),
    };
    let parsed: serde_json::Value = serde_json::from_str(signature).unwrap();
    assert_eq!(parsed["id"], "rs_2");
    assert_eq!(parsed["encrypted_content"], "enc");
}
