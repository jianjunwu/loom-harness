use loom_core::{ContentBlock, LoomError, ModelRequest};

pub const ANTHROPIC_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const OPENAI_MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

const SUPPORTED_MEDIA_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Validate every image block in the request before any provider HTTP call.
/// Walking ToolResult content recursively matters because tools can surface
/// screenshots inside nested results.
pub fn validate_request_images(
    request: &ModelRequest,
    max_image_bytes: usize,
) -> Result<(), LoomError> {
    for message in &request.messages {
        validate_blocks(&message.content, max_image_bytes)?;
    }
    Ok(())
}

fn validate_blocks(blocks: &[ContentBlock], max_image_bytes: usize) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Image { media_type, data } => {
                validate_image(media_type, data, max_image_bytes)?;
            }
            ContentBlock::ToolResult { content, .. } => {
                validate_blocks(content, max_image_bytes)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_image(media_type: &str, data: &str, max_image_bytes: usize) -> Result<(), LoomError> {
    if !SUPPORTED_MEDIA_TYPES.contains(&media_type) {
        return Err(LoomError::provider(format!(
            "unsupported image media type: {media_type}"
        )));
    }

    let trimmed = data.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Err(LoomError::provider("invalid image data: empty"));
    }
    if trimmed.len() % 4 != 0 {
        return Err(LoomError::provider(
            "invalid image data: length is not a multiple of 4",
        ));
    }

    let mut padding = 0usize;
    for &byte in trimmed.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => {
                if padding > 0 {
                    return Err(LoomError::provider(
                        "invalid image data: characters after padding",
                    ));
                }
            }
            b'=' => {
                padding += 1;
                if padding > 2 {
                    return Err(LoomError::provider("invalid image data: too much padding"));
                }
            }
            _ => {
                return Err(LoomError::provider(
                    "invalid image data: invalid base64 character",
                ));
            }
        }
    }

    let decoded_len = trimmed.len() / 4 * 3 - padding;
    if decoded_len > max_image_bytes {
        return Err(LoomError::provider(format!(
            "image exceeds maximum size of {max_image_bytes} bytes"
        )));
    }
    Ok(())
}
