//! Subagent notification parsing and child-session lookup in transcripts.
//!
//! The server projects subagent notifications as user-role messages framed
//! with a `[subagent notification: <kind>]` first line. They arrive both in
//! snapshots/history and as live `message_end` events; parsing lives here so
//! every reconstruction path produces the same notification cell and the side
//! panel can find the latest child session without scanning rendered rows.

use loom_core::{ContentBlock, Message, Role};
use loom_protocol::SnapshotMessage;

use super::{CellKind, Transcript};

pub(super) const NOTIFICATION_PREFIX: &str = "[subagent notification: ";
const CHILD_PREFIX: &str = "child: ";
const DEFINITION_PREFIX: &str = "definition: ";
const DELEGATE_SESSION_PREFIX: &str = "subagent session:";

/// Whether `message` is a user message whose first text block carries the
/// subagent notification framing.
pub(crate) fn is_subagent_notification_message(message: &Message) -> bool {
    if message.role != Role::User {
        return false;
    }
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.starts_with(NOTIFICATION_PREFIX)),
            _ => None,
        })
        .unwrap_or(false)
}

pub(super) fn parse_notification(text: &str) -> Option<CellKind> {
    let rest = text.strip_prefix(NOTIFICATION_PREFIX)?;
    let (header, mut body) = match rest.split_once('\n') {
        Some((header, body)) => (header, body),
        None => (rest, ""),
    };
    let Some(kind) = header.strip_suffix(']') else {
        return Some(CellKind::SubagentNotification {
            kind: header.trim().to_string(),
            child_session_id: None,
            definition: None,
            text: String::new(),
        });
    };
    // Canonical frames put a child header first and a definition header only
    // after it. Values must be single non-empty tokens so ordinary body prose
    // starting with `child:` or `definition:` is not mistaken for metadata.
    let mut child_session_id = None;
    let mut definition = None;
    if let Some((child, remaining)) = take_header(body, CHILD_PREFIX) {
        child_session_id = Some(child);
        body = remaining;
        if let Some((name, remaining)) = take_header(body, DEFINITION_PREFIX) {
            definition = Some(name);
            body = remaining;
        }
    }
    Some(CellKind::SubagentNotification {
        kind: kind.trim().to_string(),
        child_session_id,
        definition,
        text: body.to_string(),
    })
}

fn take_header<'a>(body: &'a str, prefix: &str) -> Option<(String, &'a str)> {
    let rest = body.strip_prefix(prefix)?;
    let (value, remaining) = match rest.split_once('\n') {
        Some((value, remaining)) => (value, remaining),
        None => (rest, ""),
    };
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return None;
    }
    Some((value.to_string(), remaining))
}

/// Latest child session referenced by a delegate tool output or a notification.
///
/// The scan walks cells in reverse so the most recently appended notification
/// or completed delegate call wins, and lines within a tool output in reverse
/// for the same reason.
pub(super) fn latest_child_session_id(transcript: &Transcript) -> Option<String> {
    for cell in transcript.cells().iter().rev() {
        match cell.kind() {
            CellKind::SubagentNotification {
                child_session_id, ..
            } => {
                if let Some(id) = child_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    return Some(id.to_string());
                }
            }
            CellKind::Tool { name, output, .. } if name == "delegate" => {
                if let Some(id) = latest_delegate_session(output) {
                    return Some(id);
                }
            }
            _ => {}
        }
    }
    None
}

fn latest_delegate_session(output: &str) -> Option<String> {
    for line in output.lines().rev() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(DELEGATE_SESSION_PREFIX) else {
            continue;
        };
        let id = rest.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    None
}

impl Transcript {
    /// Reconstruct a transcript from a page of snapshot messages.
    ///
    /// Used by the read-only subagent side panel, which receives
    /// `session/history` pages instead of a full session snapshot.
    pub fn from_snapshot_messages(messages: &[SnapshotMessage]) -> Self {
        let mut transcript = Self::new();
        for entry in messages {
            transcript.push_snapshot_message(&entry.message);
        }
        transcript.generation = transcript.generation.wrapping_add(1);
        transcript
    }

    /// Most recent child session id referenced in this transcript.
    ///
    /// Notification cells contribute their `child:` field; delegate tool cells
    /// contribute `subagent session: <id>` lines from output. Returns `None`
    /// when no reference appears.
    pub fn latest_subagent_session_id(&self) -> Option<String> {
        latest_child_session_id(self)
    }
}
