use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use uuid::Uuid;

use crate::entry::{EntryId, EntryKind, LeafRecord, ParsedLine, SessionEntry, parse_entry_line_at};
use crate::session::Session;

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    pub leaf: Option<EntryId>,
    pub entry_count: usize,
    pub message_count: usize,
}

pub trait SessionStore: Send + Sync {
    fn create(&self) -> Result<Session, LoomError>;
    fn load(&self, id: &str) -> Result<Session, LoomError>;
    fn list(&self) -> Result<Vec<SessionSummary>, LoomError>;
    /// Append a child of the current leaf (root entry if the session has no leaf yet) and move the leaf to it.
    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError>;
    /// Append a child of an explicit parent entry and move the leaf to the new entry.
    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError>;
    /// Move the recorded leaf pointer (branch switch).
    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError>;
    /// Fork: verify `entry_id` exists in the session, set the leaf to it, and return the reloaded session.
    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError>;
    /// Delete a session and its history. Stores that cannot delete sessions
    /// inherit this default error so existing mocks keep compiling.
    fn delete(&self, _id: &str) -> Result<(), LoomError> {
        Err(LoomError::session("session deletion is not supported"))
    }
}

#[derive(Debug, Clone)]
pub struct FileSessionStore {
    root: PathBuf,
}

impl FileSessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn session_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.jsonl"))
    }

    fn load_from_contents(id: &str, contents: &str) -> Result<Session, LoomError> {
        let mut entries: Vec<SessionEntry> = Vec::new();
        let mut leaf: Option<EntryId> = None;
        for (idx, line) in contents.lines().enumerate() {
            let line_number = idx + 1;
            match parse_entry_line_at(line, line_number)? {
                ParsedLine::Entry(entry) => entries.push(entry),
                ParsedLine::Leaf(record) => {
                    if !entries.iter().any(|entry| entry.id == record.leaf_id) {
                        return Err(LoomError::session(format!(
                            "invalid session record at line {line_number}: leaf references unknown entry {}",
                            record.leaf_id
                        )));
                    }
                    leaf = Some(record.leaf_id);
                }
            }
        }
        Ok(Session {
            id: id.to_string(),
            entries,
            leaf,
        })
    }

    fn write_lines(path: &Path, lines: &[String]) -> Result<(), LoomError> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|err| {
                LoomError::session(format!(
                    "failed to open session file {}: {err}",
                    path.display()
                ))
            })?;
        let mut buffer = String::new();
        for line in lines {
            buffer.push_str(line);
            buffer.push('\n');
        }
        file.write_all(buffer.as_bytes()).map_err(|err| {
            LoomError::session(format!(
                "failed to write session file {}: {err}",
                path.display()
            ))
        })
    }

    fn generate_entry_id(session: &Session) -> EntryId {
        loop {
            let id = Uuid::new_v4().simple().to_string();
            if session.get(&id).is_none() {
                return id;
            }
        }
    }

    fn append_entry_lines(&self, id: &str, entry: SessionEntry) -> Result<SessionEntry, LoomError> {
        let leaf = LeafRecord::new(entry.id.clone());
        let path = self.session_path(id);
        Self::write_lines(&path, &[entry.to_json_line(), leaf.to_json_line()])?;
        Ok(entry)
    }
}

pub fn validate_session_id(id: &str) -> Result<(), LoomError> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        return Err(LoomError::session(format!("invalid session id: {id}")));
    }
    Ok(())
}

impl SessionStore for FileSessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        fs::create_dir_all(&self.root).map_err(|err| {
            LoomError::session(format!(
                "failed to create session root {}: {err}",
                self.root.display()
            ))
        })?;
        loop {
            let id = Uuid::new_v4().simple().to_string();
            let path = self.session_path(&id);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => {
                    return Ok(Session {
                        id,
                        entries: Vec::new(),
                        leaf: None,
                    });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(LoomError::session(format!(
                        "failed to create session file {}: {err}",
                        path.display()
                    )));
                }
            }
        }
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(LoomError::session(format!("session not found: {id}")));
            }
            Err(err) => {
                return Err(LoomError::session(format!(
                    "failed to read session file {}: {err}",
                    path.display()
                )));
            }
        };
        Self::load_from_contents(id, &contents)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        let read_dir = match fs::read_dir(&self.root) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(LoomError::session(format!(
                    "failed to read session root {}: {err}",
                    self.root.display()
                )));
            }
        };
        let mut file_names: Vec<String> = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|err| {
                LoomError::session(format!(
                    "failed to list session root {}: {err}",
                    self.root.display()
                ))
            })?;
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if let Some(id) = file_name.strip_suffix(".jsonl") {
                let is_file = entry.file_type().map(|ft| ft.is_file()).unwrap_or(true);
                if is_file && !id.is_empty() {
                    file_names.push(format!("{id}.jsonl"));
                }
            }
        }
        file_names.sort();
        let mut summaries = Vec::with_capacity(file_names.len());
        for file_name in file_names {
            let id = file_name
                .strip_suffix(".jsonl")
                .expect("filtered to .jsonl files");
            let session = self
                .load(id)
                .map_err(|err| LoomError::session(format!("failed to load session {id}: {err}")))?;
            let message_count = session
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, EntryKind::Message { .. }))
                .count();
            summaries.push(SessionSummary {
                id: id.to_string(),
                leaf: session.leaf,
                entry_count: session.entries.len(),
                message_count,
            });
        }
        Ok(summaries)
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        let session = self.load(id)?;
        if let Some(leaf) = session.leaf.as_deref()
            && session.get(leaf).is_none()
        {
            return Err(LoomError::session(format!(
                "leaf references unknown entry: {leaf}"
            )));
        }
        let parent_id = session.leaf.clone();
        let entry_id = Self::generate_entry_id(&session);
        let entry = SessionEntry::new(entry_id, parent_id, kind);
        self.append_entry_lines(id, entry)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        let session = self.load(id)?;
        if session.get(parent_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown parent entry: {parent_id}"
            )));
        }
        let entry_id = Self::generate_entry_id(&session);
        let entry = SessionEntry::new(entry_id, Some(parent_id.clone()), kind);
        self.append_entry_lines(id, entry)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        let session = self.load(id)?;
        if session.get(leaf).is_none() {
            return Err(LoomError::session(format!("unknown leaf entry: {leaf}")));
        }
        let path = self.session_path(id);
        let record = LeafRecord::new(leaf.clone());
        Self::write_lines(&path, &[record.to_json_line()])
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        let mut session = self.load(id)?;
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let path = self.session_path(id);
        let record = LeafRecord::new(entry_id.clone());
        Self::write_lines(&path, &[record.to_json_line()])?;
        session.leaf = Some(entry_id.clone());
        Ok(session)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                Err(LoomError::session(format!("session not found: {id}")))
            }
            Err(err) => Err(LoomError::session(format!(
                "failed to delete session file {}: {err}",
                path.display()
            ))),
        }
    }
}
