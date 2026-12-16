use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use loom_core::{LoomError, MemoryBackend, MemoryEvent, MemoryItem, MemoryQuery};

/// Default recall cap when the query does not specify one.
const DEFAULT_RECALL_LIMIT: usize = 5;
/// Proactive recall runs without a user query, so keep the injection small.
const PROACTIVE_RECALL_LIMIT: usize = 3;

/// Append-only JSONL memory store: one serialized [`MemoryEvent`] per line in
/// `<root>/memory.jsonl`. Recall is a deterministic substring/token match so
/// tests and offline demos need no embedding model.
#[derive(Debug, Clone)]
pub struct FileMemoryBackend {
    root: PathBuf,
}

impl FileMemoryBackend {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn memory_file(&self) -> PathBuf {
        self.root.join("memory.jsonl")
    }

    fn store_error(err: impl Display) -> LoomError {
        LoomError::tool(format!("memory store error: {err}"))
    }
}

#[async_trait]
impl MemoryBackend for FileMemoryBackend {
    async fn observe(&self, event: MemoryEvent) -> Result<(), LoomError> {
        let mut line = serde_json::to_string(&event).map_err(Self::store_error)?;
        line.push('\n');
        let path = self.memory_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Self::store_error)?;
        }
        // Append mode keeps each observation independently parseable even if a
        // previous write failed; the dir is created lazily so construction
        // never touches the filesystem.
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(Self::store_error)?;
        file.write_all(line.as_bytes()).map_err(Self::store_error)?;
        file.flush().map_err(Self::store_error)?;
        Ok(())
    }

    async fn recall(&self, query: MemoryQuery) -> Result<Vec<MemoryItem>, LoomError> {
        let path = self.memory_file();
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(Self::store_error(err)),
        };
        if content.trim().is_empty() {
            return Ok(Vec::new());
        }

        let tokens: Vec<String> = query
            .query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();

        // Original line index is kept for both error reporting and stable ids.
        let mut scored: Vec<(usize, usize, MemoryEvent)> = Vec::new();
        for (index, line) in content.lines().enumerate() {
            let event: MemoryEvent = serde_json::from_str(line).map_err(|err| {
                LoomError::tool(format!("memory store error: invalid line {index}: {err}"))
            })?;
            let text_lower = event.text.to_lowercase();
            let kind_lower = event.kind.to_lowercase();
            let score = tokens
                .iter()
                .filter(|token| {
                    text_lower.contains(token.as_str()) || kind_lower.contains(token.as_str())
                })
                .count();
            // An empty query has no tokens and therefore matches every record.
            if tokens.is_empty() || score > 0 {
                scored.push((index, score, event));
            }
        }

        // Higher token overlap first; equal scores prefer the newest record so
        // recent context wins without relying on unstable sort semantics.
        scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));

        let limit = query.limit.unwrap_or(DEFAULT_RECALL_LIMIT);
        scored.truncate(limit);

        Ok(scored
            .into_iter()
            .map(|(index, _, event)| MemoryItem {
                id: Some(format!("mem-{index}")),
                text: event.text,
                tags: vec![event.kind],
                metadata: event.metadata,
            })
            .collect())
    }

    async fn proactive(&self, context: &str) -> Result<Vec<MemoryItem>, LoomError> {
        self.recall(MemoryQuery {
            query: context.to_string(),
            limit: Some(PROACTIVE_RECALL_LIMIT),
        })
        .await
    }
}

/// Shared helper so callers can locate the store without duplicating layout.
pub fn memory_file_in(root: &Path) -> PathBuf {
    root.join("memory.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn backend_in(dir: &tempfile::TempDir) -> FileMemoryBackend {
        FileMemoryBackend::new(dir.path().join("state"))
    }

    #[tokio::test]
    async fn observe_persists_and_recall_returns_match_with_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_in(&dir);
        backend
            .observe(MemoryEvent::new("conversation", "user: I like Green Tea"))
            .await
            .unwrap();
        backend
            .observe(MemoryEvent::new("conversation", "user: I also like coffee"))
            .await
            .unwrap();
        backend
            .observe(
                MemoryEvent::new("note", "green tea helps focus")
                    .with_metadata(json!({"source": "user"})),
            )
            .await
            .unwrap();

        // A fresh instance over the same root must see the persisted lines.
        let reopened = backend_in(&dir);
        let items = reopened
            .recall(MemoryQuery::new("GREEN tea"))
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        // Both matches score 2; the newer line (index 2) wins the tie.
        assert_eq!(items[0].id.as_deref(), Some("mem-2"));
        assert_eq!(items[0].text, "green tea helps focus");
        assert_eq!(items[0].tags, vec!["note".to_string()]);
        assert_eq!(items[0].metadata, json!({"source": "user"}));
        assert_eq!(items[1].id.as_deref(), Some("mem-0"));
        assert_eq!(items[1].text, "user: I like Green Tea");
        assert_eq!(items[1].tags, vec!["conversation".to_string()]);
        assert_eq!(items[1].metadata, Value::Null);
        assert_eq!(
            backend.memory_file(),
            memory_file_in(&dir.path().join("state"))
        );
    }

    #[tokio::test]
    async fn recall_ranks_more_matched_tokens_first_then_newest() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_in(&dir);
        backend
            .observe(MemoryEvent::new("conversation", "alpha only"))
            .await
            .unwrap();
        backend
            .observe(MemoryEvent::new("conversation", "alpha beta both"))
            .await
            .unwrap();
        backend
            .observe(MemoryEvent::new("note", "beta newer"))
            .await
            .unwrap();

        let items = backend
            .recall(MemoryQuery::new("alpha beta"))
            .await
            .unwrap();
        let ids: Vec<_> = items
            .iter()
            .map(|item| item.id.as_deref().unwrap())
            .collect();
        assert_eq!(ids, vec!["mem-1", "mem-2", "mem-0"]);
    }

    #[tokio::test]
    async fn recall_matches_kind_and_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_in(&dir);
        backend
            .observe(MemoryEvent::new("reminder", "drink water"))
            .await
            .unwrap();
        backend
            .observe(MemoryEvent::new("note", "unrelated"))
            .await
            .unwrap();

        let items = backend.recall(MemoryQuery::new("REMINDER")).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "drink water");
        assert_eq!(items[0].tags, vec!["reminder".to_string()]);
    }

    #[tokio::test]
    async fn recall_empty_query_matches_all_and_respects_limit() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_in(&dir);
        for i in 0..7 {
            backend
                .observe(MemoryEvent::new("note", format!("memory item {i}")))
                .await
                .unwrap();
        }

        let default_limited = backend.recall(MemoryQuery::new("")).await.unwrap();
        let ids: Vec<_> = default_limited
            .iter()
            .map(|item| item.id.as_deref().unwrap())
            .collect();
        assert_eq!(ids, vec!["mem-6", "mem-5", "mem-4", "mem-3", "mem-2"]);

        let two = backend
            .recall(MemoryQuery::new("   ").with_limit(2))
            .await
            .unwrap();
        assert_eq!(two.len(), 2);
        assert_eq!(two[0].id.as_deref(), Some("mem-6"));
        assert_eq!(two[1].id.as_deref(), Some("mem-5"));

        let none = backend
            .recall(MemoryQuery::new("memory").with_limit(0))
            .await
            .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn recall_missing_or_empty_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_in(&dir);
        assert!(
            backend
                .recall(MemoryQuery::new("anything"))
                .await
                .unwrap()
                .is_empty()
        );

        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        std::fs::write(backend.memory_file(), "").unwrap();
        assert!(
            backend
                .recall(MemoryQuery::new("anything"))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn recall_malformed_line_reports_index() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_in(&dir);
        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        let valid = serde_json::to_string(&MemoryEvent::new("note", "valid")).unwrap();
        std::fs::write(backend.memory_file(), format!("{valid}\n{{not json}}\n")).unwrap();

        let err = backend.recall(MemoryQuery::new("valid")).await.unwrap_err();
        assert!(
            matches!(&err, LoomError { kind: loom_core::ErrorKind::ToolError, message: msg, .. } if msg.starts_with("memory store error: invalid line 1:")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn observe_maps_io_errors_to_tool_errors() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("not-a-dir");
        std::fs::write(&blocked, "file").unwrap();
        let backend = FileMemoryBackend::new(&blocked);

        let err = backend
            .observe(MemoryEvent::new("note", "x"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, LoomError { kind: loom_core::ErrorKind::ToolError, message: msg, .. } if msg.starts_with("memory store error:")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn proactive_recalls_bounded_by_three() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_in(&dir);
        for i in 0..4 {
            backend
                .observe(MemoryEvent::new("note", format!("project update {i}")))
                .await
                .unwrap();
        }
        let items = backend.proactive("project status").await.unwrap();
        let ids: Vec<_> = items
            .iter()
            .map(|item| item.id.as_deref().unwrap())
            .collect();
        assert_eq!(ids, vec!["mem-3", "mem-2", "mem-1"]);
    }
}
