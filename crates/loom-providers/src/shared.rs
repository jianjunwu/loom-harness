use std::pin::Pin;

use futures::future::Either;
use futures::{Stream, StreamExt};
use loom_core::{CancellationToken, ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind};

/// Structured error for media kinds/sources an adapter cannot encode. Raised
/// during request validation (phase Setup) so the caller can surface it as a
/// protocol error instead of silently dropping content.
pub(crate) fn unsupported_media(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::UnsupportedMedia, message).with_phase(ErrorPhase::Setup)
}

pub(crate) fn media_kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::File => "file",
    }
}

/// Classify a provider-supplied stream error message (Anthropic `error` frames
/// and OpenAI inline error objects arrive as free-form text rather than HTTP
/// status codes) into the structured taxonomy. Overflow and rate-limit wording
/// is recovered from the message and provider code so retry and compaction
/// logic can act on it.
pub(crate) fn provider_error_from_message(
    message: String,
    provider_code: Option<&str>,
) -> LoomError {
    let mut error = LoomError::new(ErrorKind::Upstream, message).with_phase(ErrorPhase::Stream);
    if let Some(code) = provider_code.filter(|code| !code.is_empty()) {
        error = error.with_provider_code(code);
    }
    let lowered_message = error.message.to_lowercase();
    let lowered_code = error
        .provider_code
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let code_overflow = lowered_code.contains("context_length")
        || lowered_code.contains("context length")
        || lowered_code.contains("prompt_too_long");
    if error.is_context_overflow() || code_overflow {
        error.kind = ErrorKind::ContextOverflow;
        error.retryable = false;
    } else if lowered_code.contains("rate_limit")
        || lowered_message.contains("rate_limit")
        || lowered_message.contains("rate limit")
        || lowered_message.contains("too many requests")
    {
        error.kind = ErrorKind::RateLimit;
        error.retryable = true;
    }
    error
}

/// Stream decode/truncation failure: the response arrived but violated the
/// expected wire format. Not retryable because bytes may already have been
/// surfaced to the caller by the time the failure is noticed.
pub(crate) fn stream_protocol_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Upstream, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Stream)
}

pub(crate) enum NextOutcome<T> {
    Item(T),
    Eof,
    Cancelled,
}

/// Await the next stream item, racing it against cancellation.
pub(crate) async fn next_stream_or_cancel<S>(
    mut stream: Pin<&mut S>,
    cancel: &CancellationToken,
) -> NextOutcome<S::Item>
where
    S: Stream + ?Sized,
{
    if cancel.is_cancelled() {
        return NextOutcome::Cancelled;
    }
    let next_fut = stream.next();
    futures::pin_mut!(next_fut);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(next_fut, cancel_fut).await {
        Either::Left((Some(item), _)) => NextOutcome::Item(item),
        Either::Left((None, _)) => NextOutcome::Eof,
        Either::Right(_) => NextOutcome::Cancelled,
    }
}

pub(crate) fn json_f32(value: f32) -> serde_json::Value {
    // `f32` widened to `f64` by serde_json produces artifacts like
    // 0.20000000298023224; round-trip through the shortest decimal form
    // instead so 0.2 serializes as 0.2.
    serde_json::from_str::<serde_json::Value>(&value.to_string())
        .unwrap_or_else(|_| serde_json::json!(value))
}

/// Text carried by a block that providers render as plain text. Hints are
/// user-facing guidance, so they map to text like `Text`; `Custom` blocks are
/// app-only and never reach providers.
pub(crate) fn text_of_block(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::Text { text } => Some(text),
        ContentBlock::Hint { hint } => Some(hint),
        _ => None,
    }
}

pub(crate) fn join_text_blocks(blocks: &[ContentBlock], separator: &str) -> String {
    let mut out = String::new();
    let mut first = true;
    for block in blocks {
        if let Some(text) = text_of_block(block) {
            if !first {
                out.push_str(separator);
            }
            out.push_str(text);
            first = false;
        }
    }
    out
}
