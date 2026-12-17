use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{
    ArtifactReadParams, AttachmentAbortParams, AttachmentBeginParams, AttachmentChunkParams,
    AttachmentCommitParams,
};
use loom_protocol::results::{ArtifactReadResult, AttachmentAbortResult};
use serde_json::Value;

use super::{parse_params, to_value};
use crate::error::storage_error;
use crate::server::ConnectionState;

pub(super) async fn attachment_begin(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentBeginParams = parse_params(request)?;
    let mut uploads = state.uploads.lock().await;
    let result = crate::attachments::begin(&mut uploads, &params)?;
    to_value(result)
}

pub(super) async fn attachment_chunk(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentChunkParams = parse_params(request)?;
    let mut uploads = state.uploads.lock().await;
    let result = crate::attachments::chunk(&mut uploads, &params)?;
    to_value(result)
}

pub(super) async fn attachment_commit(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentCommitParams = parse_params(request)?;
    let mut uploads = state.uploads.lock().await;
    let result = crate::attachments::commit(
        &mut uploads,
        state.config.blob_store.as_ref(),
        &params.upload_id,
    )
    .await?;
    to_value(result)
}

pub(super) async fn attachment_abort(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: AttachmentAbortParams = parse_params(request)?;
    state.uploads.lock().await.remove(&params.upload_id);
    to_value(AttachmentAbortResult {})
}

pub(super) async fn artifact_read(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ArtifactReadParams = parse_params(request)?;
    // The stored blob length is authoritative; the client-supplied
    // ref.bytes is ignored so spoofed values cannot skew total_bytes or
    // pagination offsets.
    let total_bytes = state
        .config
        .blob_store
        .len(&params.artifact_ref)
        .await
        .map_err(storage_error)?;
    let total_bytes = usize::try_from(total_bytes).unwrap_or(usize::MAX);
    let limit = params.limit.min(state.config.max_artifact_read_bytes);
    let bytes = state
        .config
        .blob_store
        .read(&params.artifact_ref, params.offset, limit)
        .await
        .map_err(storage_error)?;
    let end = params.offset.saturating_add(bytes.len());
    // An empty read (limit 0 or offset at EOF) makes no progress, so it must
    // not advertise a next offset that would repeat forever.
    let next_offset = if !bytes.is_empty() && end < total_bytes {
        Some(end)
    } else {
        None
    };
    to_value(ArtifactReadResult {
        data_base64: STANDARD.encode(bytes),
        total_bytes,
        next_offset,
    })
}
