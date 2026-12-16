use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{Message, Usage};
use loom_session::{
    EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, latest_usage, record_usage,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-usage-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
    }
}

fn usage_entry(id: &str, parent: Option<&str>, value: Usage) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Usage {
            usage: value,
            model: None,
        },
    )
}

#[test]
fn latest_usage_is_none_on_empty_session() {
    let session = Session {
        id: "s".to_string(),
        entries: vec![],
        leaf: None,
    };
    assert_eq!(latest_usage(&session).unwrap(), None);
}

#[test]
fn latest_usage_reads_last_usage_on_current_path_only() {
    let entries = vec![
        SessionEntry::new(
            "u1",
            None,
            EntryKind::Message {
                message: Message::user("q"),
            },
        ),
        usage_entry("g1", Some("u1"), usage(10, 1)),
        usage_entry("g2", Some("g1"), usage(20, 2)),
        // Sibling branch usage that is not on the current path.
        SessionEntry::new(
            "u2",
            Some("u1".to_string()),
            EntryKind::Message {
                message: Message::user("other branch"),
            },
        ),
        usage_entry("g3", Some("u2"), usage(999, 999)),
    ];
    let session = Session {
        id: "s".to_string(),
        entries,
        leaf: Some("g2".to_string()),
    };
    assert_eq!(latest_usage(&session).unwrap(), Some(usage(20, 2)));

    let other_branch = Session {
        id: "s".to_string(),
        entries: session.entries.clone(),
        leaf: Some("g3".to_string()),
    };
    assert_eq!(latest_usage(&other_branch).unwrap(), Some(usage(999, 999)));
}

#[test]
fn latest_usage_resets_at_latest_compaction() {
    let entries = vec![
        usage_entry("g1", None, usage(100, 10)),
        SessionEntry::new(
            "c1",
            Some("g1".to_string()),
            EntryKind::Compaction {
                summary: "summary".to_string(),
                replaces_up_to: "g1".to_string(),
                tokens_before: Some(100),
                first_kept_entry_id: None,
            },
        ),
        usage_entry("g2", Some("c1"), usage(20, 2)),
    ];
    let session = Session {
        id: "s".to_string(),
        entries,
        leaf: Some("g2".to_string()),
    };
    assert_eq!(latest_usage(&session).unwrap(), Some(usage(20, 2)));

    let stale = Session {
        id: "s".to_string(),
        entries: session.entries[..2].to_vec(),
        leaf: Some("c1".to_string()),
    };
    assert_eq!(latest_usage(&stale).unwrap(), None);
}

#[test]
fn record_usage_appends_entry_with_model_and_updates_leaf() {
    let tmp = TempDir::new();
    let store = FileSessionStore::new(tmp.path().join("sessions"));
    let session = store.create().unwrap();
    let id = session.id;
    let first = store
        .append(
            &id,
            EntryKind::Message {
                message: Message::user("hi"),
            },
        )
        .unwrap();

    let value = Usage {
        input_tokens: 42,
        output_tokens: 7,
        cache_read_input_tokens: Some(5),
        cache_creation_input_tokens: Some(3),
    };
    let entry = record_usage(&store, &id, &value, Some("claude")).unwrap();
    assert_eq!(entry.parent_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(
        entry.kind,
        EntryKind::Usage {
            usage: value,
            model: Some("claude".to_string()),
        }
    );

    let loaded = store.load(&id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(entry.id.as_str()));
    assert_eq!(latest_usage(&loaded).unwrap(), Some(value));

    let anonymous = record_usage(&store, &id, &usage(1, 2), None).unwrap();
    let loaded = store.load(&id).unwrap();
    assert_eq!(
        anonymous.kind,
        EntryKind::Usage {
            usage: usage(1, 2),
            model: None,
        }
    );
    assert_eq!(latest_usage(&loaded).unwrap(), Some(usage(1, 2)));
}
