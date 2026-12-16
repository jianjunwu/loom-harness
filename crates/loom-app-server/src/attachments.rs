use std::collections::HashMap;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_artifacts::BlobStore;
use loom_core::MediaKind;
use loom_protocol::jsonrpc::RpcError;
use loom_protocol::params::{AttachmentBeginParams, AttachmentChunkParams};
use loom_protocol::results::{
    AttachmentBeginResult, AttachmentBeginState, AttachmentChunkResult, AttachmentCommitResult,
    AttachmentRef,
};

use crate::error::storage_error;

pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_ATTACHMENT_CHUNK_BYTES: usize = 512 * 1024;
pub const MAX_ATTACHMENT_CHUNKS: usize = 64;

pub struct Upload {
    session_id: String,
    name: String,
    mime: String,
    total_bytes: usize,
    total_chunks: usize,
    sha256: String,
    chunks: Vec<Option<Vec<u8>>>,
    committed: Option<AttachmentRef>,
}

impl Upload {
    fn matches(&self, params: &AttachmentBeginParams) -> bool {
        self.session_id == params.session_id
            && self.name == params.name
            && self.mime == params.mime
            && self.total_bytes == params.total_bytes
            && self.total_chunks == params.total_chunks
            && self.sha256.eq_ignore_ascii_case(&params.sha256)
    }

    fn next_chunk_index(&self) -> usize {
        self.chunks
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.total_chunks)
    }

    fn begin_result(&self, upload_id: &str) -> AttachmentBeginResult {
        match &self.committed {
            Some(attachment_ref) => AttachmentBeginResult {
                upload_id: upload_id.to_string(),
                state: AttachmentBeginState::Committed,
                next_chunk_index: None,
                attachment_ref: Some(attachment_ref.clone()),
            },
            None => AttachmentBeginResult {
                upload_id: upload_id.to_string(),
                state: AttachmentBeginState::Staging,
                next_chunk_index: Some(self.next_chunk_index()),
                attachment_ref: None,
            },
        }
    }
}

fn validate_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn media_kind_from_mime(mime: &str) -> MediaKind {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") {
        MediaKind::Image
    } else if lower.starts_with("audio/") {
        MediaKind::Audio
    } else if lower.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::File
    }
}

pub fn begin(
    uploads: &mut HashMap<String, Upload>,
    params: &AttachmentBeginParams,
) -> Result<AttachmentBeginResult, RpcError> {
    if params.upload_id.trim().is_empty() {
        return Err(RpcError::attachment_error("upload_id must not be empty"));
    }
    if params.total_chunks == 0 || params.total_chunks > MAX_ATTACHMENT_CHUNKS {
        return Err(RpcError::attachment_error(format!(
            "total_chunks must be between 1 and {MAX_ATTACHMENT_CHUNKS}"
        )));
    }
    if params.total_bytes > MAX_ATTACHMENT_BYTES {
        return Err(RpcError::attachment_error(format!(
            "attachment exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes"
        )));
    }
    if params.total_bytes
        > params
            .total_chunks
            .saturating_mul(MAX_ATTACHMENT_CHUNK_BYTES)
    {
        return Err(RpcError::attachment_error(
            "total_bytes exceeds total_chunks * chunk capacity",
        ));
    }
    if !validate_sha256(&params.sha256) {
        return Err(RpcError::attachment_error(
            "sha256 must be 64 hex characters",
        ));
    }
    if let Some(existing) = uploads.get(&params.upload_id) {
        if !existing.matches(params) {
            return Err(RpcError::attachment_error(
                "upload_id already exists with different metadata",
            ));
        }
        return Ok(existing.begin_result(&params.upload_id));
    }
    let upload = Upload {
        session_id: params.session_id.clone(),
        name: params.name.clone(),
        mime: params.mime.clone(),
        total_bytes: params.total_bytes,
        total_chunks: params.total_chunks,
        sha256: params.sha256.to_ascii_lowercase(),
        chunks: vec![None; params.total_chunks],
        committed: None,
    };
    let result = upload.begin_result(&params.upload_id);
    uploads.insert(params.upload_id.clone(), upload);
    Ok(result)
}

pub fn chunk(
    uploads: &mut HashMap<String, Upload>,
    params: &AttachmentChunkParams,
) -> Result<AttachmentChunkResult, RpcError> {
    let upload = uploads.get_mut(&params.upload_id).ok_or_else(|| {
        RpcError::attachment_error(format!("unknown upload_id: {}", params.upload_id))
    })?;
    if upload.committed.is_some() {
        return Err(RpcError::attachment_error("upload already committed"));
    }
    if params.chunk_index >= upload.total_chunks {
        return Err(RpcError::attachment_error(format!(
            "chunk_index {} out of range",
            params.chunk_index
        )));
    }
    let decoded = STANDARD
        .decode(params.data_base64.as_bytes())
        .map_err(|_| RpcError::attachment_error("chunk data_base64 is not valid base64"))?;
    if decoded.len() > MAX_ATTACHMENT_CHUNK_BYTES {
        return Err(RpcError::attachment_error(format!(
            "chunk exceeds maximum size of {MAX_ATTACHMENT_CHUNK_BYTES} bytes"
        )));
    }
    match &upload.chunks[params.chunk_index] {
        Some(existing) if existing != &decoded => {
            return Err(RpcError::attachment_error(
                "chunk already stored with different data",
            ));
        }
        Some(_) => {}
        None => upload.chunks[params.chunk_index] = Some(decoded),
    }
    Ok(AttachmentChunkResult {
        upload_id: params.upload_id.clone(),
        next_chunk_index: upload.next_chunk_index(),
    })
}

pub async fn commit(
    uploads: &mut HashMap<String, Upload>,
    blob_store: &dyn BlobStore,
    upload_id: &str,
) -> Result<AttachmentCommitResult, RpcError> {
    let upload = uploads
        .get_mut(upload_id)
        .ok_or_else(|| RpcError::attachment_error(format!("unknown upload_id: {upload_id}")))?;
    if let Some(attachment_ref) = &upload.committed {
        return Ok(AttachmentCommitResult {
            attachment_ref: attachment_ref.clone(),
        });
    }
    let mut bytes = Vec::with_capacity(upload.total_bytes);
    for (index, slot) in upload.chunks.iter().enumerate() {
        let chunk = slot
            .as_ref()
            .ok_or_else(|| RpcError::attachment_error(format!("missing chunk {index}")))?;
        bytes.extend_from_slice(chunk);
    }
    if bytes.len() != upload.total_bytes {
        return Err(RpcError::attachment_error(format!(
            "assembled attachment is {} bytes, expected {}",
            bytes.len(),
            upload.total_bytes
        )));
    }
    let digest = sha256_hex(&bytes);
    if !digest.eq_ignore_ascii_case(&upload.sha256) {
        return Err(RpcError::attachment_error(
            "attachment sha256 does not match declared digest",
        ));
    }
    let artifact_ref = blob_store.put(bytes).await.map_err(storage_error)?;
    let attachment_ref = AttachmentRef {
        artifact_ref,
        name: upload.name.clone(),
        media_type: upload.mime.clone(),
        bytes: upload.total_bytes,
        sha256: upload.sha256.clone(),
        kind: media_kind_from_mime(&upload.mime),
    };
    upload.committed = Some(attachment_ref.clone());
    Ok(AttachmentCommitResult { attachment_ref })
}
