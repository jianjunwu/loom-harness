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
    let (kind, body) = match rest.split_once(']') {
        Some((kind, body)) => (kind.trim(), body.strip_prefix('\n').unwrap_or(body)),
        None => (rest.trim(), ""),
    };
    let (child_session_id, body) = take_field(body, CHILD_PREFIX);
    let (definition, body) = take_field(body, DEFINITION_PREFIX);
    Some(CellKind::SubagentNotification {
        kind: kind.to_string(),
        child_session_id,
        definition,
        text: body.to_string(),
    })
}

fn take_field<'a>(body: &'a str, prefix: &str) -> (Option<String>, &'a str) {
    let Some(rest) = body.strip_prefix(prefix) else {
        return (None, body);
    };
    let (value, remaining) = match rest.split_once('\n') {
        Some((value, remaining)) => (value, remaining),
        None => (rest, ""),
    };
    let value = value.trim();
    let value = (!value.is_empty()).then(|| value.to_string());
    (value, remaining)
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
            CellKind::Tool { output, .. } => {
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
    /// Notification cells contribute their `child:` field; tool cells
    /// contribute `subagent session: <id>` lines from delegate output. Returns
    /// `None` when no reference appears.
    pub fn latest_subagent_session_id(&self) -> Option<String> {
        latest_child_session_id(self)
    }
}
