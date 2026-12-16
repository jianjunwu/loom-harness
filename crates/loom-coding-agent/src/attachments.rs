use std::path::Path;

use loom_artifacts::BlobStore;
use loom_core::{AgentInput, ContentBlock, MediaKind, MediaSource};

fn attachment_media_type(path: &Path) -> Option<(MediaKind, &'static str)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some((MediaKind::Image, "image/png")),
        "jpg" | "jpeg" => Some((MediaKind::Image, "image/jpeg")),
        "gif" => Some((MediaKind::Image, "image/gif")),
        "webp" => Some((MediaKind::Image, "image/webp")),
        "pdf" => Some((MediaKind::File, "application/pdf")),
        _ => None,
    }
}

fn resolve_attachment_path(workspace: &Path, raw: &str) -> std::path::PathBuf {
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    }
}

/// Builds a user turn from one REPL line, recognizing whitespace-delimited
/// `@<path>` tokens whose target exists and has a supported attachment type
/// (images and PDF). Attachments are stored in the content-addressed blob store
/// and referenced as `MediaSource::Artifact` blocks; the model-visible request
/// materializes them later in the media middleware. Unsupported or unreadable
/// tokens stay literal text. A line with no attachments yields the same single
/// text block as before.
pub async fn build_input(line: &str, workspace: &Path, store: &dyn BlobStore) -> AgentInput {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut text_tokens: Vec<&str> = Vec::new();
    let mut media_blocks: Vec<ContentBlock> = Vec::new();

    for token in tokens {
        let Some(raw_path) = token.strip_prefix('@') else {
            text_tokens.push(token);
            continue;
        };
        if raw_path.is_empty() {
            text_tokens.push(token);
            continue;
        }
        let path = resolve_attachment_path(workspace, raw_path);
        let Some((kind, media_type)) = attachment_media_type(&path) else {
            text_tokens.push(token);
            continue;
        };
        let is_file = std::fs::metadata(&path)
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !is_file {
            text_tokens.push(token);
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                text_tokens.push(token);
                continue;
            }
        };
        let artifact = match store.put(bytes).await {
            Ok(artifact) => artifact,
            Err(_) => {
                text_tokens.push(token);
                continue;
            }
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        media_blocks.push(ContentBlock::Media {
            kind,
            media_type: media_type.to_string(),
            source: MediaSource::Artifact(artifact),
            name,
        });
    }

    if media_blocks.is_empty() {
        return AgentInput::text(line.trim());
    }
    let mut content = Vec::new();
    let text = text_tokens.join(" ");
    let text = text.trim();
    if !text.is_empty() {
        content.push(ContentBlock::text(text));
    }
    content.extend(media_blocks);
    AgentInput::new(content)
}
