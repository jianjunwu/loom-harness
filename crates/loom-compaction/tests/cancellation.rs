use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{
    CancellationToken, CompactionTrigger, ContentBlock, LoomError, Message, Middleware,
    ModelCallNext, ModelEvent, ModelRequest,
};

struct RecordingHandler {
    seen: Mutex<Option<CancellationToken>>,
}

#[async_trait]
impl CompactionHandler for RecordingHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        panic!("middleware must call the cancellation-aware method");
    }

    async fn compact_with_cancel(
        &self,
        _trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        *self.seen.lock().unwrap() = Some(cancel.clone());
        Ok(None)
    }
}

#[test]
fn middleware_forwards_request_cancel_token_to_handler() {
    let handler = Arc::new(RecordingHandler {
        seen: Mutex::new(None),
    });
    let middleware = CompactionMiddleware::new(handler.clone());
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        cancel: cancel.clone(),
    };
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        let events = vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("ok"),
        ]))];
        Box::pin(async move { futures::stream::iter(events).boxed() })
    });

    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_)))
    );
    let seen = handler
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("handler called");
    assert!(!seen.is_cancelled());
    cancel.cancel();
    assert!(
        seen.is_cancelled(),
        "handler must receive the request's cancellation token"
    );
}
