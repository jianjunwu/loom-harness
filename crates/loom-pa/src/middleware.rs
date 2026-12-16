use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ContentBlock, MemoryBackend, MemoryQuery, Message, Middleware, ModelCallNext, ModelRequest,
    ModelStream, PromptSection, Role, render_memory_section,
};

/// Middleware that recalls memories from the last user message and appends
/// them as a rendered `# Memory` section to the request's system prompt.
#[derive(Clone)]
pub struct MemoryMiddleware {
    backend: Arc<dyn MemoryBackend>,
    limit: Option<usize>,
}

impl MemoryMiddleware {
    pub fn new(backend: Arc<dyn MemoryBackend>) -> Self {
        Self {
            backend,
            limit: None,
        }
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }
}

#[async_trait]
impl Middleware for MemoryMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        if let Some(query) = last_user_text(&request.messages)
            && let Ok(items) = self
                .backend
                .recall(MemoryQuery {
                    query,
                    limit: self.limit,
                })
                .await
            && let Some(section) = render_memory_section(&items)
        {
            append_section(&mut request, &section);
        }
        // Recall is best-effort: a backend error or empty result must never
        // block or alter the model call beyond leaving the prompt unchanged.
        next(request).await
    }
}

/// Text of the most recent user message, joining `Text` and `Hint` blocks.
/// Returns `None` when there is no user message or it carries no text.
fn last_user_text(messages: &[Message]) -> Option<String> {
    let message = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)?;
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Hint { hint } => Some(hint.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn append_section(request: &mut ModelRequest, section: &PromptSection) {
    let rendered = format!("# {}\n{}", section.title, section.body);
    request.system = Some(match request.system.take() {
        Some(existing) if !existing.is_empty() => format!("{existing}\n\n{rendered}"),
        _ => rendered,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{LoomError, MemoryEvent, MemoryItem, ModelEvent, ModelParams};
    use std::sync::Mutex;

    struct FakeMemory {
        queries: Mutex<Vec<MemoryQuery>>,
        result: Result<Vec<MemoryItem>, LoomError>,
    }

    impl FakeMemory {
        fn returning(items: Vec<MemoryItem>) -> Arc<Self> {
            Arc::new(Self {
                queries: Mutex::new(Vec::new()),
                result: Ok(items),
            })
        }

        fn failing(err: LoomError) -> Arc<Self> {
            Arc::new(Self {
                queries: Mutex::new(Vec::new()),
                result: Err(err),
            })
        }

        fn queries(&self) -> Vec<MemoryQuery> {
            self.queries.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl MemoryBackend for FakeMemory {
        async fn observe(&self, _event: MemoryEvent) -> Result<(), LoomError> {
            Ok(())
        }

        async fn recall(&self, query: MemoryQuery) -> Result<Vec<MemoryItem>, LoomError> {
            self.queries.lock().unwrap().push(query);
            self.result.clone()
        }
    }

    fn request(system: Option<&str>, messages: Vec<Message>) -> ModelRequest {
        ModelRequest {
            model: "test-model".to_string(),
            system: system.map(str::to_string),
            messages,
            tools: Vec::new(),
            params: ModelParams::default(),
            cancel: loom_core::CancellationToken::new(),
        }
    }

    /// Runs the middleware against a terminal `next` that records the
    /// forwarded request and returns an empty stream.
    async fn run(middleware: &MemoryMiddleware, request: ModelRequest) -> Option<String> {
        let seen: Arc<Mutex<Option<ModelRequest>>> = Arc::new(Mutex::new(None));
        let capture = seen.clone();
        let next: ModelCallNext = Arc::new(move |request| {
            let capture = capture.clone();
            Box::pin(async move {
                *capture.lock().unwrap() = Some(request);
                let stream: ModelStream = Box::pin(futures::stream::empty::<ModelEvent>());
                stream
            })
        });
        let mut stream = middleware.model_call(request, next).await;
        assert!(futures::StreamExt::next(&mut stream).await.is_none());
        let forwarded = seen.lock().unwrap().take().expect("next was called");
        forwarded.system
    }

    #[tokio::test]
    async fn appends_memory_section_using_last_user_text_and_hints() {
        let backend = FakeMemory::returning(vec![MemoryItem::new("likes green tea")]);
        let middleware = MemoryMiddleware::new(backend.clone());
        let messages = vec![
            Message::user("old question"),
            Message::assistant_text("old answer"),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text("what do I like"),
                    ContentBlock::hint("prefers tea"),
                ],
            ),
        ];

        let system = run(&middleware, request(Some("# Role\nbase"), messages))
            .await
            .unwrap();
        assert_eq!(system, "# Role\nbase\n\n# Memory\n- likes green tea");
        let queries = backend.queries();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].query, "what do I like\nprefers tea");
        assert_eq!(queries[0].limit, None);
    }

    #[tokio::test]
    async fn limit_is_forwarded() {
        let backend = FakeMemory::returning(vec![MemoryItem::new("note")]);
        let middleware = MemoryMiddleware::new(backend.clone()).with_limit(2);
        run(
            &middleware,
            request(Some("base"), vec![Message::user("hello")]),
        )
        .await;
        assert_eq!(backend.queries()[0].limit, Some(2));
    }

    #[tokio::test]
    async fn replaces_empty_or_missing_system_without_leading_blank() {
        let backend = FakeMemory::returning(vec![MemoryItem::new("note")]);
        let middleware = MemoryMiddleware::new(backend);

        let from_none = run(&middleware, request(None, vec![Message::user("hello")]))
            .await
            .unwrap();
        assert_eq!(from_none, "# Memory\n- note");

        let from_empty = run(&middleware, request(Some(""), vec![Message::user("hello")]))
            .await
            .unwrap();
        assert_eq!(from_empty, "# Memory\n- note");
    }

    #[tokio::test]
    async fn no_user_text_skips_recall() {
        let backend = FakeMemory::returning(vec![MemoryItem::new("note")]);
        let middleware = MemoryMiddleware::new(backend.clone());

        let system = run(
            &middleware,
            request(Some("base"), vec![Message::assistant_text("hi")]),
        )
        .await
        .unwrap();
        assert_eq!(system, "base");
        assert!(backend.queries().is_empty());

        // A user message without text blocks (e.g. only a tool result) skips
        // recall rather than falling back to an older user message.
        let messages = vec![
            Message::user("earlier"),
            Message::new(Role::User, vec![ContentBlock::thinking("no text")]),
        ];
        let system = run(&middleware, request(Some("base"), messages))
            .await
            .unwrap();
        assert_eq!(system, "base");
        assert!(backend.queries().is_empty());
    }

    #[tokio::test]
    async fn recall_error_leaves_request_unchanged() {
        let backend = FakeMemory::failing(LoomError::tool("memory offline"));
        let middleware = MemoryMiddleware::new(backend.clone());
        let system = run(
            &middleware,
            request(Some("base"), vec![Message::user("hello")]),
        )
        .await
        .unwrap();
        assert_eq!(system, "base");
        assert_eq!(backend.queries().len(), 1);
    }

    #[tokio::test]
    async fn empty_recall_leaves_request_unchanged() {
        let backend = FakeMemory::returning(Vec::new());
        let middleware = MemoryMiddleware::new(backend);
        let system = run(
            &middleware,
            request(Some("base"), vec![Message::user("hello")]),
        )
        .await
        .unwrap();
        assert_eq!(system, "base");
    }
}
