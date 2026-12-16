use std::pin::Pin;

use futures::future::Either;
use futures::{Stream, StreamExt};
use loom_core::{CancellationToken, ContentBlock, LoomError};

/// Classify provider error messages that describe an over-long request as
/// `ContextOverflow` so callers can compact instead of surfacing a generic
/// provider failure.
pub(crate) fn provider_error_from_message(message: String) -> LoomError {
    let error = LoomError::provider(message);
    if error.is_context_overflow() {
        match error {
            LoomError::Provider(message) => LoomError::context_overflow(message),
            other => other,
        }
    } else {
        error
    }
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
