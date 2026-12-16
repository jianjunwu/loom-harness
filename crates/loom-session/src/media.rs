use loom_core::{ContentBlock, MediaKind, MediaSource, Message};

/// Counts image media blocks in a projected transcript, including images nested
/// inside tool results. Only `MediaKind::Image` is budgeted; other media kinds
/// pass through untouched.
pub fn count_context_media(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|message| count_image_blocks(&message.content))
        .sum()
}

fn count_image_blocks(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult { content, .. } => count_image_blocks(content),
            ContentBlock::Media {
                kind: MediaKind::Image,
                ..
            } => 1,
            _ => 0,
        })
        .sum()
}

/// Base64 decoded byte length estimate: 3 output bytes per 4 input chars is
/// exact for well-formed base64 with optional `=` padding.
fn base64_decoded_len(data: &str) -> usize {
    let unpadded = data.trim_end_matches('=');
    (unpadded.len() * 3) / 4
}

fn placeholder(media_type: &str, source: &MediaSource) -> String {
    let (bytes, ref_id) = match source {
        MediaSource::Artifact(artifact) => (artifact.bytes, artifact.id.as_str()),
        MediaSource::Base64 { data } => (base64_decoded_len(data), "inline"),
        MediaSource::Url { url } => (0, url.as_str()),
    };
    format!("[image omitted: {media_type} {bytes} bytes; ref {ref_id}]")
}

fn replace_images(blocks: &mut [ContentBlock], to_remove: &mut usize) -> usize {
    let mut replaced = 0;
    for block in blocks.iter_mut() {
        match block {
            ContentBlock::ToolResult { content, .. } => {
                replaced += replace_images(content, to_remove);
            }
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type,
                source,
                ..
            } if *to_remove > 0 => {
                let text = placeholder(media_type, source);
                *block = ContentBlock::Text { text };
                *to_remove -= 1;
                replaced += 1;
            }
            _ => {}
        }
    }
    replaced
}

/// Caps the number of image media blocks in a projected transcript by replacing
/// the oldest images beyond `max_images` with a text placeholder. Operates on a
/// projected/cloned message list so the session log never loses media; the
/// newest `max_images` images are kept in chronological order (nested
/// tool-result content included). Returns the number of blocks replaced.
pub fn limit_context_media(messages: &mut [Message], max_images: usize) -> usize {
    let total = count_context_media(messages);
    if total <= max_images {
        return 0;
    }
    let mut to_remove = total - max_images;
    let mut replaced = 0;
    for message in messages.iter_mut() {
        replaced += replace_images(&mut message.content, &mut to_remove);
    }
    replaced
}
