use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use loom_core::{
    AgentEndReason, AgentEvent, ArtifactRef, ContentBlock, LoomError, MediaKind, MediaSource, Role,
    StopReason, ToolResult, Usage,
};
use loom_protocol::{MessageDelta, SessionEvent, ToolUpdate, TruncatedOutput};
use uuid::Uuid;

const TRUNCATION_MARKER: &str = "full output stored as artifact ";

/// Hard cap for each text block in a `tool_end` event: large tool output stays
/// in the session transcript/artifact store, and the event carries at most a
/// head+tail preview so one tool result cannot overflow the 4 MiB frame limit.
const TOOL_PREVIEW_BYTES: usize = 32 * 1024;

/// Stateful translation of one turn's core [`AgentEvent`] stream into
/// protocol [`SessionEvent`]s. Owns the assistant message id across deltas,
/// tracks tool start times for durations, and closes open turns with a
/// terminal `turn_end` carrying the end reason.
pub struct Translator {
    turn_id: String,
    index: Arc<AtomicUsize>,
    turn_open: bool,
    current_message_id: Option<String>,
    last_usage: Option<Usage>,
    last_stop_reason: Option<StopReason>,
    pending_turn_end: Option<PendingTurnEnd>,
    tool_starts: HashMap<String, Instant>,
    agent_end_emitted: bool,
}

struct PendingTurnEnd {
    index: usize,
    usage: Option<Usage>,
    stop_reason: Option<StopReason>,
}

impl Translator {
    pub fn new(turn_id: String, index: Arc<AtomicUsize>) -> Self {
        Self {
            turn_id,
            index,
            turn_open: false,
            current_message_id: None,
            last_usage: None,
            last_stop_reason: None,
            pending_turn_end: None,
            tool_starts: HashMap::new(),
            agent_end_emitted: false,
        }
    }

    pub fn translate(&mut self, event: &AgentEvent) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        if !matches!(event, AgentEvent::TurnEnd { .. })
            && let Some(pending) = self.pending_turn_end.take()
        {
            // The core loop emits turn_end without an end reason before
            // agent_end; hold it until the next event so abnormal terminal
            // turns can carry their reason on the final turn_end.
            let reason = match event {
                AgentEvent::AgentEnd { reason } => match reason {
                    AgentEndReason::Cancelled | AgentEndReason::Error => Some(reason.clone()),
                    AgentEndReason::Completed | AgentEndReason::MaxTurns => None,
                },
                AgentEvent::Error { .. } => Some(AgentEndReason::Error),
                _ => None,
            };
            events.push(self.turn_end_event(pending, reason));
        }
        let translated = match event {
            AgentEvent::AgentStart => vec![SessionEvent::AgentStart],
            AgentEvent::TurnStart { turn } => {
                self.index.store(*turn, Ordering::SeqCst);
                self.turn_open = true;
                // Usage and stop reason belong to the turn that produced the
                // last assistant message; a new turn must not inherit them.
                self.last_usage = None;
                self.last_stop_reason = None;
                vec![SessionEvent::TurnStart {
                    turn_id: self.turn_id.clone(),
                    index: *turn,
                }]
            }
            AgentEvent::MessageStart { message } => {
                // User messages are synthesized by the app-server for prompts
                // and follow-ups; backend echoes would duplicate them.
                if message.role == Role::User {
                    Vec::new()
                } else {
                    let message_id = Uuid::new_v4().simple().to_string();
                    self.current_message_id = Some(message_id.clone());
                    vec![SessionEvent::MessageStart {
                        message_id,
                        role: message.role,
                        turn_id: self.turn_id.clone(),
                    }]
                }
            }
            AgentEvent::MessageUpdate { delta } => {
                let message_id = self.ensure_message_id();
                vec![SessionEvent::MessageDelta {
                    message_id,
                    delta: MessageDelta::from(delta.clone()),
                }]
            }
            AgentEvent::MessageEnd { message } => {
                if message.role == Role::User {
                    return events;
                }
                let message_id = self
                    .current_message_id
                    .take()
                    .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
                // Tool-result messages carry no usage/stop reason; only the
                // assistant message should feed the turn's summary fields.
                if message.role == Role::Assistant {
                    self.last_usage = message.usage;
                    self.last_stop_reason = message.stop_reason.clone();
                }
                // The wire event must stay under the frame limit even when
                // the persisted message holds a multi-megabyte tool output or
                // inline base64 media. Only the transcript keeps the full body.
                let mut bounded = message.clone();
                bounded.content = preview_blocks(&message.content, message.role == Role::Tool);
                vec![SessionEvent::MessageEnd {
                    message_id,
                    message: bounded,
                }]
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                self.tool_starts
                    .insert(tool_call_id.clone(), Instant::now());
                vec![SessionEvent::ToolStart {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: arguments.clone(),
                }]
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                update,
            } => {
                let parsed = parse_tool_update(update);
                vec![SessionEvent::ToolUpdate {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    update: parsed,
                }]
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                let duration_ms = self
                    .tool_starts
                    .remove(tool_call_id)
                    .map(|start| start.elapsed().as_millis() as u64);
                let truncated = find_truncation(result);
                let preview = preview_result(result);
                vec![SessionEvent::ToolEnd {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    result: preview,
                    is_error: *is_error,
                    error: result.error.clone(),
                    duration_ms,
                    truncated,
                }]
            }
            AgentEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
            } => vec![SessionEvent::RetryStart {
                attempt: *attempt,
                delay_ms: *delay_ms,
                reason: reason.clone(),
                status_code: reason
                    .details
                    .as_ref()
                    .and_then(|details| details.get("http_status"))
                    .and_then(|value| value.as_u64())
                    .and_then(|value| u16::try_from(value).ok()),
                provider_code: reason.provider_code.clone(),
            }],
            AgentEvent::RetryEnd { attempt, outcome } => vec![SessionEvent::RetryEnd {
                attempt: *attempt,
                outcome: *outcome,
            }],
            AgentEvent::CompactionStart { trigger } => {
                vec![SessionEvent::CompactionStart {
                    trigger: trigger.clone(),
                }]
            }
            AgentEvent::CompactionEnd {
                trigger,
                outcome,
                error,
            } => vec![SessionEvent::CompactionEnd {
                trigger: trigger.clone(),
                outcome: *outcome,
                error: error.clone(),
            }],
            AgentEvent::TurnEnd { turn } => {
                self.turn_open = false;
                self.pending_turn_end = Some(PendingTurnEnd {
                    index: *turn,
                    usage: self.last_usage,
                    stop_reason: self.last_stop_reason.clone(),
                });
                Vec::new()
            }
            AgentEvent::AgentEnd { reason } => {
                self.agent_end_emitted = true;
                let mut events = Vec::new();
                if self.turn_open {
                    self.turn_open = false;
                    let index = self.index.load(Ordering::SeqCst);
                    // Only terminal abnormal ends are attributed to the
                    // synthesized turn_end; normal completion leaves reason unset.
                    let reason = match reason {
                        AgentEndReason::Cancelled | AgentEndReason::Error => Some(reason.clone()),
                        AgentEndReason::Completed | AgentEndReason::MaxTurns => None,
                    };
                    events.push(SessionEvent::TurnEnd {
                        turn_id: self.turn_id.clone(),
                        index,
                        usage: self.last_usage,
                        stop_reason: self.last_stop_reason.clone(),
                        reason,
                    });
                }
                events.push(SessionEvent::AgentEnd {
                    reason: reason.clone(),
                });
                events
            }
            AgentEvent::Error { error } => vec![SessionEvent::Error {
                error: error.clone(),
                turn_id: Some(self.turn_id.clone()),
            }],
            AgentEvent::Custom(_) => Vec::new(),
        };
        events.extend(translated);
        events
    }

    fn turn_end_event(
        &self,
        pending: PendingTurnEnd,
        reason: Option<AgentEndReason>,
    ) -> SessionEvent {
        SessionEvent::TurnEnd {
            turn_id: self.turn_id.clone(),
            index: pending.index,
            usage: pending.usage,
            stop_reason: pending.stop_reason,
            reason,
        }
    }

    /// Events emitted when `run_turn` itself fails (as opposed to a provider
    /// error streamed as an event): `error`, a closing `turn_end` with reason
    /// `error` if a turn is open, and `agent_end`.
    pub fn fail(&mut self, error: LoomError) -> Vec<SessionEvent> {
        let mut events = vec![SessionEvent::Error {
            error,
            turn_id: Some(self.turn_id.clone()),
        }];
        if let Some(pending) = self.pending_turn_end.take() {
            events.push(self.turn_end_event(pending, Some(AgentEndReason::Error)));
        } else if self.turn_open {
            self.turn_open = false;
            let index = self.index.load(Ordering::SeqCst);
            events.push(SessionEvent::TurnEnd {
                turn_id: self.turn_id.clone(),
                index,
                usage: self.last_usage,
                stop_reason: self.last_stop_reason.clone(),
                reason: Some(AgentEndReason::Error),
            });
        }
        // A backend may emit a terminal agent_end and then fail afterwards
        // (for example when persisting a later entry fails). Clients treat
        // agent_end as the end of the run, so do not synthesize a second one.
        if !self.agent_end_emitted {
            self.agent_end_emitted = true;
            events.push(SessionEvent::AgentEnd {
                reason: AgentEndReason::Error,
            });
        }
        events
    }

    fn ensure_message_id(&mut self) -> String {
        self.current_message_id.clone().unwrap_or_else(|| {
            let id = Uuid::new_v4().simple().to_string();
            self.current_message_id = Some(id.clone());
            id
        })
    }
}

/// Maps the host's tool progress payload onto the protocol update shape,
/// falling back to opaque `progress` for unknown payloads.
fn parse_tool_update(update: &serde_json::Value) -> ToolUpdate {
    serde_json::from_value(update.clone()).unwrap_or_else(|_| ToolUpdate::Progress {
        data: update.clone(),
    })
}

fn find_truncation(result: &ToolResult) -> Option<TruncatedOutput> {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .find_map(parse_truncation_note)
}

/// Trims overly large text blocks in a tool result to a head+tail preview so
/// the `tool_end` frame stays well under the protocol frame limit. Smaller
/// results are returned unchanged.
fn preview_result(result: &ToolResult) -> ToolResult {
    ToolResult {
        content: preview_blocks(&result.content, true),
        is_error: result.is_error,
        error: result.error.clone(),
    }
}

/// Bounds the content blocks carried by wire events. Text previews are
/// opt-in because only tool results are trimmed; oversized inline base64
/// media is always replaced with a text placeholder so no wire frame can
/// carry a multi-megabyte payload.
fn preview_blocks(blocks: &[ContentBlock], preview_text: bool) -> Vec<ContentBlock> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => ContentBlock::Text {
                text: if preview_text {
                    preview_text_value(text)
                } else {
                    text.clone()
                },
            },
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
            } => ContentBlock::ToolResult {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                content: preview_blocks(content, preview_text),
                is_error: *is_error,
            },
            _ => preview_media(block).unwrap_or_else(|| block.clone()),
        })
        .collect()
}

fn preview_text_value(text: &str) -> String {
    if text.len() <= TOOL_PREVIEW_BYTES.saturating_mul(2) {
        return text.to_string();
    }
    // Bound the preview by bytes on UTF-8 char boundaries so multi-byte
    // text cannot inflate the frame past the documented 32 KiB budget.
    let mut head_end = TOOL_PREVIEW_BYTES;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - TOOL_PREVIEW_BYTES;
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    format!(
        "{head}\n[... output preview truncated: showing first and last {TOOL_PREVIEW_BYTES} bytes; full output is in the session transcript ...]\n{tail}"
    )
}

fn preview_media(block: &ContentBlock) -> Option<ContentBlock> {
    let ContentBlock::Media {
        kind,
        media_type,
        source: MediaSource::Base64 { data },
        ..
    } = block
    else {
        return None;
    };
    if data.len() <= TOOL_PREVIEW_BYTES {
        return None;
    }
    let kind = match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::File => "file",
    };
    let media_type: String = media_type.chars().take(64).collect();
    Some(ContentBlock::Text {
        text: format!(
            "[... {kind} media block omitted from wire preview: {media_type} ({} base64 bytes) ...]",
            data.len()
        ),
    })
}

/// Extracts the artifact reference from the output-budget truncation note:
/// `full output stored as artifact {id} at {location} ({bytes} bytes)]`.
fn parse_truncation_note(text: &str) -> Option<TruncatedOutput> {
    let start = text.find(TRUNCATION_MARKER)? + TRUNCATION_MARKER.len();
    let rest = &text[start..];
    let (id, rest) = rest.split_once(" at ")?;
    let end = rest.rfind(" (")?;
    let location = &rest[..end];
    let tail = &rest[end + 2..];
    let size_part = tail.split(" bytes)").next()?;
    let total_bytes: usize = size_part.trim().parse().ok()?;
    Some(TruncatedOutput {
        total_bytes,
        artifact_ref: ArtifactRef {
            id: id.trim().to_string(),
            location: location.to_string(),
            bytes: total_bytes,
            sha256: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{AgentEvent, MediaKind, MediaSource, Message, Role, ToolResult};
    use loom_protocol::{MessageDelta as ProtocolDelta, ToolUpdate};

    fn translator() -> Translator {
        Translator::new("turn-1".into(), Arc::new(AtomicUsize::new(0)))
    }

    #[test]
    fn truncation_note_parses_artifact_reference() {
        let result = ToolResult::text(
            "head\n\n[output truncated: showing 10 of 99 chars; full output stored as artifact abc123 at /tmp/blobs/abc123 (42 bytes)]",
        );
        let truncated = find_truncation(&result).expect("parsed");
        assert_eq!(truncated.total_bytes, 42);
        assert_eq!(truncated.artifact_ref.id, "abc123");
        assert_eq!(truncated.artifact_ref.location, "/tmp/blobs/abc123");
        assert_eq!(truncated.artifact_ref.bytes, 42);

        let plain = ToolResult::text("no truncation here");
        assert!(find_truncation(&plain).is_none());
    }

    #[test]
    fn oversized_tool_result_is_previewed_head_and_tail() {
        let huge = "a".repeat(TOOL_PREVIEW_BYTES * 3);
        let result = ToolResult::text(huge.clone());
        let preview = preview_result(&result);
        let ContentBlock::Text { text } = &preview.content[0] else {
            panic!("expected text block");
        };
        assert!(text.len() < huge.len());
        assert!(text.starts_with(&"a".repeat(TOOL_PREVIEW_BYTES)));
        assert!(text.ends_with(&"a".repeat(TOOL_PREVIEW_BYTES)));
        assert!(text.contains("output preview truncated"));

        let small = ToolResult::text("small");
        assert_eq!(preview_result(&small), small);
    }

    #[test]
    fn oversized_multibyte_tool_result_preview_is_byte_bounded() {
        // Four-byte code points: character-counting truncation would keep
        // 128 KiB per side and blow past the 32 KiB byte budget.
        let huge = "\u{1F600}".repeat(TOOL_PREVIEW_BYTES);
        assert!(huge.len() > TOOL_PREVIEW_BYTES * 2);
        let result = ToolResult::text(huge);
        let preview = preview_result(&result);
        let ContentBlock::Text { text } = &preview.content[0] else {
            panic!("expected text block");
        };
        assert!(
            text.len() <= TOOL_PREVIEW_BYTES * 2 + 256,
            "preview byte length {} exceeds head+tail budget",
            text.len()
        );
        assert!(text.starts_with('\u{1F600}'));
        assert!(text.ends_with('\u{1F600}'));
        assert!(text.contains("output preview truncated"));
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    }

    fn serialize_wire_len(event: &SessionEvent) -> usize {
        let params = loom_protocol::SessionEventParams {
            session_id: "session-1".into(),
            seq: 1,
            event_id: "event-1".into(),
            timestamp: 1,
            event: event.clone(),
        };
        serde_json::to_vec(&params).expect("serialize event").len()
    }

    #[test]
    fn oversized_tool_result_message_end_is_wire_bounded() {
        let huge = "a".repeat(5 * 1024 * 1024);
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let events = translator.translate(&AgentEvent::MessageEnd {
            message: Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".to_string()),
                vec![ContentBlock::text(huge)],
                false,
            )]),
        });
        let [SessionEvent::MessageEnd { message, .. }] = events.as_slice() else {
            panic!("expected message_end, got {events:?}");
        };
        let ContentBlock::ToolResult { content, .. } = &message.content[0] else {
            panic!("expected tool result block");
        };
        let ContentBlock::Text { text } = &content[0] else {
            panic!("expected text preview");
        };
        assert!(text.len() <= TOOL_PREVIEW_BYTES * 2 + 256);
        assert!(text.contains("output preview truncated"));
        assert!(
            serialize_wire_len(&events[0]) < loom_protocol::DEFAULT_MAX_FRAME_BYTES,
            "serialized message_end exceeds frame limit"
        );

        let media_len = 5 * 1024 * 1024;
        let media = ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            source: MediaSource::Base64 {
                data: "A".repeat(media_len),
            },
            name: Some("large.png".to_string()),
        };
        let tool_end = translator.translate(&AgentEvent::ToolExecutionEnd {
            tool_call_id: "c2".to_string(),
            tool_name: "read".to_string(),
            result: ToolResult {
                content: vec![media.clone()],
                is_error: false,
                error: None,
            },
            is_error: false,
        });
        assert!(
            serialize_wire_len(&tool_end[0]) < loom_protocol::DEFAULT_MAX_FRAME_BYTES,
            "serialized tool_end exceeds frame limit"
        );
        let SessionEvent::ToolEnd { result, .. } = &tool_end[0] else {
            panic!("expected tool_end");
        };
        assert!(matches!(
            &result.content[0],
            ContentBlock::Text { text }
                if text.contains("image/png") && text.contains(&media_len.to_string())
        ));

        let tool_message_end = translator.translate(&AgentEvent::MessageEnd {
            message: Message::tool_results(vec![ContentBlock::tool_result(
                "c2",
                Some("read".to_string()),
                vec![media],
                false,
            )]),
        });
        assert!(
            serialize_wire_len(&tool_message_end[0]) < loom_protocol::DEFAULT_MAX_FRAME_BYTES,
            "serialized tool message_end exceeds frame limit"
        );
        let SessionEvent::MessageEnd { message, .. } = &tool_message_end[0] else {
            panic!("expected message_end");
        };
        let ContentBlock::ToolResult { content, .. } = &message.content[0] else {
            panic!("expected tool result block");
        };
        assert!(matches!(
            &content[0],
            ContentBlock::Text { text }
                if text.contains("image/png") && text.contains(&media_len.to_string())
        ));

        // Small media stays untouched on the wire.
        let small = ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            source: MediaSource::Base64 {
                data: "AAAA".to_string(),
            },
            name: Some("small.png".to_string()),
        };
        let small_result = preview_result(&ToolResult {
            content: vec![small.clone()],
            is_error: false,
            error: None,
        });
        assert_eq!(small_result.content, vec![small]);
    }

    #[test]
    fn unknown_tool_update_falls_back_to_progress() {
        let update = serde_json::json!({"kind": "custom", "x": 1});
        assert_eq!(
            parse_tool_update(&update),
            ToolUpdate::Progress {
                data: update.clone()
            }
        );
        let stdout = serde_json::json!({"kind": "stdout_delta", "delta": "hi"});
        assert_eq!(
            parse_tool_update(&stdout),
            ToolUpdate::StdoutDelta { delta: "hi".into() }
        );
    }

    #[test]
    fn message_deltas_share_assistant_message_id() {
        let mut translator = translator();
        assert!(translator.translate(&AgentEvent::AgentStart).len() == 1);
        assert_eq!(
            translator.translate(&AgentEvent::TurnStart { turn: 0 }),
            vec![SessionEvent::TurnStart {
                turn_id: "turn-1".into(),
                index: 0
            }]
        );
        let start = translator.translate(&AgentEvent::MessageStart {
            message: Message::new(Role::Assistant, vec![]),
        });
        let message_id = match &start[0] {
            SessionEvent::MessageStart { message_id, .. } => message_id.clone(),
            other => panic!("unexpected: {other:?}"),
        };
        let delta = translator.translate(&AgentEvent::MessageUpdate {
            delta: loom_core::MessageDelta::TextDelta {
                index: 0,
                delta: "hi".into(),
            },
        });
        assert_eq!(
            delta,
            vec![SessionEvent::MessageDelta {
                message_id: message_id.clone(),
                delta: ProtocolDelta::TextDelta {
                    index: 0,
                    delta: "hi".into()
                }
            }]
        );
        let end = translator.translate(&AgentEvent::MessageEnd {
            message: Message::assistant_text("hi"),
        });
        assert!(
            matches!(&end[0], SessionEvent::MessageEnd { message_id: id, .. } if *id == message_id)
        );
        // A second message gets a fresh id.
        let second = translator.translate(&AgentEvent::MessageStart {
            message: Message::new(Role::Assistant, vec![]),
        });
        assert!(
            matches!(&second[0], SessionEvent::MessageStart { message_id: id, .. } if *id != message_id)
        );
    }

    #[test]
    fn turn_end_before_abnormal_agent_end_carries_terminal_reason() {
        for reason in [
            AgentEndReason::Cancelled,
            AgentEndReason::Error,
            AgentEndReason::Completed,
            AgentEndReason::MaxTurns,
        ] {
            let mut translator = translator();
            translator.translate(&AgentEvent::TurnStart { turn: 0 });
            assert!(
                translator
                    .translate(&AgentEvent::TurnEnd { turn: 0 })
                    .is_empty(),
                "turn_end waits for the following event to determine terminal reason"
            );
            let events = translator.translate(&AgentEvent::AgentEnd {
                reason: reason.clone(),
            });
            assert_eq!(events.len(), 2, "turn_end + agent_end for {reason:?}");
            let expected = match reason {
                AgentEndReason::Cancelled | AgentEndReason::Error => Some(reason.clone()),
                AgentEndReason::Completed | AgentEndReason::MaxTurns => None,
            };
            assert!(
                matches!(
                    &events[0],
                    SessionEvent::TurnEnd {
                        reason: actual,
                        ..
                    } if *actual == expected
                ),
                "unexpected reason for {reason:?}: {:?}",
                events[0]
            );
            assert_eq!(events[1], SessionEvent::AgentEnd { reason });
        }
    }

    #[test]
    fn intermediate_turn_end_flushes_on_next_turn_start() {
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        assert!(
            translator
                .translate(&AgentEvent::TurnEnd { turn: 0 })
                .is_empty()
        );
        let events = translator.translate(&AgentEvent::TurnStart { turn: 1 });
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            SessionEvent::TurnEnd {
                index: 0,
                reason: None,
                ..
            }
        ));
        assert_eq!(
            events[1],
            SessionEvent::TurnStart {
                turn_id: "turn-1".into(),
                index: 1
            }
        );
        assert!(
            translator
                .translate(&AgentEvent::TurnEnd { turn: 1 })
                .is_empty()
        );
        let events = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error,
        });
        assert!(matches!(
            &events[0],
            SessionEvent::TurnEnd {
                index: 1,
                reason: Some(AgentEndReason::Error),
                ..
            }
        ));
    }

    #[test]
    fn agent_end_closes_open_turn_with_reason() {
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 2 });
        let events = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled,
        });
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            SessionEvent::TurnEnd {
                index: 2,
                reason: Some(AgentEndReason::Cancelled),
                ..
            }
        ));
        assert_eq!(
            events[1],
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Cancelled
            }
        );
        // A turn that was already closed is not closed twice.
        let events = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn agent_end_closes_open_turn_without_reason_on_normal_completion() {
        for reason in [AgentEndReason::Completed, AgentEndReason::MaxTurns] {
            let mut translator = translator();
            translator.translate(&AgentEvent::TurnStart { turn: 0 });
            let events = translator.translate(&AgentEvent::AgentEnd {
                reason: reason.clone(),
            });
            assert_eq!(events.len(), 2, "turn_end + agent_end for {reason:?}");
            assert!(
                matches!(&events[0], SessionEvent::TurnEnd { reason: None, .. }),
                "normal agent end must not synthesize a terminal turn reason: {:?}",
                events[0]
            );
        }
        // Error is also a terminal reason attributed to the synthesized turn end.
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let events = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error,
        });
        assert!(matches!(
            &events[0],
            SessionEvent::TurnEnd {
                reason: Some(AgentEndReason::Error),
                ..
            }
        ));
    }

    #[test]
    fn fail_closes_open_turn_and_emits_agent_end_error() {
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let events = translator.fail(LoomError::session("boom"));
        assert_eq!(events.len(), 3);
        assert!(
            matches!(&events[0], SessionEvent::Error { turn_id: Some(id), .. } if id == "turn-1")
        );
        assert!(matches!(
            &events[1],
            SessionEvent::TurnEnd {
                reason: Some(AgentEndReason::Error),
                ..
            }
        ));
        assert_eq!(
            events[2],
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Error
            }
        );
    }

    #[test]
    fn fail_after_agent_end_suppresses_duplicate_agent_end() {
        let mut translator = translator();
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        let terminal = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        assert!(
            terminal
                .iter()
                .any(|event| matches!(event, SessionEvent::AgentEnd { .. }))
        );
        let events = translator.fail(LoomError::session("late store append failure"));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, SessionEvent::Error { .. })),
            "fail must still report the error: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SessionEvent::AgentEnd { .. })),
            "fail must not emit a second agent_end after a terminal one: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SessionEvent::TurnEnd { .. })),
            "the turn was already closed by agent_end: {events:?}"
        );
    }
}

#[cfg(test)]
mod user_message_tests {
    use super::*;
    use loom_core::{Message, Role, StopReason, Usage};

    fn sample_usage() -> Usage {
        Usage {
            input_tokens: 12,
            output_tokens: 3,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        }
    }

    #[test]
    fn user_messages_are_filtered_and_tool_messages_keep_turn_usage() {
        let mut translator = Translator::new("t1".into(), Arc::new(AtomicUsize::new(0)));
        let started = translator.translate(&AgentEvent::TurnStart { turn: 1 });
        assert!(matches!(
            started.as_slice(),
            [SessionEvent::TurnStart { .. }]
        ));

        let user = Message::user("hello");
        translator.translate(&AgentEvent::MessageStart {
            message: user.clone(),
        });
        let user_end = translator.translate(&AgentEvent::MessageEnd { message: user });
        assert!(
            user_end.is_empty(),
            "backend user echoes must not duplicate synthesized messages: {user_end:?}"
        );

        let mut assistant = Message::assistant_text("hi");
        assistant.usage = Some(sample_usage());
        assistant.stop_reason = Some(StopReason::ToolUse);
        translator.translate(&AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        });
        let assistant_end = translator.translate(&AgentEvent::MessageEnd {
            message: assistant.clone(),
        });
        assert!(assistant_end.iter().any(|event| matches!(
            event,
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant
        )));

        let tool_end = translator.translate(&AgentEvent::MessageEnd {
            message: Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("read".to_string()),
                vec![ContentBlock::text("ok")],
                false,
            )]),
        });
        assert!(matches!(
            tool_end.as_slice(),
            [SessionEvent::MessageEnd { .. }]
        ));

        translator.translate(&AgentEvent::TurnEnd { turn: 1 });
        let terminal = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        let (usage, stop_reason) = terminal
            .iter()
            .find_map(|event| match event {
                SessionEvent::TurnEnd {
                    usage, stop_reason, ..
                } => Some((*usage, stop_reason.clone())),
                _ => None,
            })
            .expect("turn_end event");
        assert_eq!(usage, Some(sample_usage()));
        assert_eq!(stop_reason, Some(StopReason::ToolUse));
    }
}

#[cfg(test)]
mod turn_reset_tests {
    use super::*;
    use loom_core::Message;

    #[test]
    fn turn_start_resets_usage_and_stop_reason_for_the_next_turn() {
        let mut translator = Translator::new("t1".into(), Arc::new(AtomicUsize::new(0)));
        translator.translate(&AgentEvent::TurnStart { turn: 0 });
        translator.translate(&AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        });
        let mut assistant = Message::assistant_text("hi");
        assistant.usage = Some(Usage {
            input_tokens: 12,
            output_tokens: 3,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        });
        assistant.stop_reason = Some(StopReason::ToolUse);
        translator.translate(&AgentEvent::MessageEnd { message: assistant });
        assert!(
            translator
                .translate(&AgentEvent::TurnEnd { turn: 0 })
                .is_empty()
        );

        let events = translator.translate(&AgentEvent::TurnStart { turn: 1 });
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            SessionEvent::TurnEnd {
                index: 0,
                usage: Some(Usage {
                    input_tokens: 12,
                    output_tokens: 3,
                    ..
                }),
                stop_reason: Some(StopReason::ToolUse),
                ..
            }
        ));

        // Turn 1 produces no assistant message; its turn_end must not inherit
        // turn 0's usage or stop reason.
        assert!(
            translator
                .translate(&AgentEvent::TurnEnd { turn: 1 })
                .is_empty()
        );
        let terminal = translator.translate(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        assert_eq!(terminal.len(), 2);
        assert!(matches!(
            &terminal[0],
            SessionEvent::TurnEnd {
                index: 1,
                usage: None,
                stop_reason: None,
                ..
            }
        ));
    }
}
