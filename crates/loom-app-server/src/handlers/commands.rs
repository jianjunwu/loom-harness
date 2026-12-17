use std::sync::Arc;

use loom_core::LoomError;
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{
    CommandListParams, CommandRunParams, ExtensionListParams, ExtensionReloadParams,
};
use loom_protocol::results::{
    CommandListResult, CommandRunResult, ExtensionListResult, ExtensionReloadResult,
};
use serde_json::Value;

use super::control::ensure_idle;
use super::session::load_or_get;
use super::{parse_params, to_value};
use crate::error::map_loom_error;
use crate::server::ConnectionState;

fn map_backend_error(error: LoomError) -> RpcError {
    map_loom_error(error, error_codes::INTERNAL_ERROR)
}

pub(super) async fn command_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: CommandListParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    let session_id = runtime.shared.session_id.clone();
    let result = if let Ok(mut backend) = runtime.backend.try_lock() {
        let result = backend.list_commands(&session_id).await;
        drop(backend);
        runtime.shared.state.lock().await.commands = Some(result.clone());
        result
    } else {
        let cached = runtime.shared.state.lock().await.commands.clone();
        match cached {
            Some(result) => result,
            None => {
                let mut backend = runtime.backend.lock().await;
                let result = backend.list_commands(&session_id).await;
                drop(backend);
                runtime.shared.state.lock().await.commands = Some(result.clone());
                result
            }
        }
    };
    let commands = result.map_err(map_backend_error)?;
    to_value(CommandListResult { commands })
}

pub(super) async fn command_run(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: CommandRunParams = parse_params(request)?;
    if params.name.trim().is_empty() {
        return Err(RpcError::invalid_params("name must not be empty"));
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_idle(&runtime, "cannot run a command while a turn is running").await?;
    let session_id = runtime.shared.session_id.clone();
    let mut backend = runtime.backend.lock().await;
    ensure_idle(&runtime, "cannot run a command while a turn is running").await?;
    let output = backend
        .run_command(&session_id, &params.name, &params.arguments)
        .await
        .map_err(map_backend_error)?;
    drop(backend);
    to_value(CommandRunResult { output })
}

pub(super) async fn extension_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ExtensionListParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    let session_id = runtime.shared.session_id.clone();
    let result = if let Ok(mut backend) = runtime.backend.try_lock() {
        let result = backend.list_extensions(&session_id).await;
        drop(backend);
        runtime.shared.state.lock().await.extensions = Some(result.clone());
        result
    } else {
        let cached = runtime.shared.state.lock().await.extensions.clone();
        match cached {
            Some(result) => result,
            None => {
                let mut backend = runtime.backend.lock().await;
                let result = backend.list_extensions(&session_id).await;
                drop(backend);
                runtime.shared.state.lock().await.extensions = Some(result.clone());
                result
            }
        }
    };
    let (generation, extensions) = result.map_err(map_backend_error)?;
    to_value(ExtensionListResult {
        generation,
        extensions,
    })
}

pub(super) async fn extension_reload(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ExtensionReloadParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_idle(&runtime, "cannot reload extensions while a turn is running").await?;
    let session_id = runtime.shared.session_id.clone();
    let mut backend = runtime.backend.lock().await;
    ensure_idle(&runtime, "cannot reload extensions while a turn is running").await?;
    let reloaded = backend.reload_extensions();
    let commands = backend.list_commands(&session_id).await;
    let extensions = backend.list_extensions(&session_id).await;
    let models = backend.models();
    drop(backend);
    // Extension generations are immutable; pending UI from the old generation
    // must not survive a reload.
    state
        .extension_ui
        .close_session(&session_id, "extensions_reloaded")
        .await;
    {
        let mut state = runtime.shared.state.lock().await;
        state.commands = Some(commands);
        state.extensions = Some(extensions);
        state.models = Some(models);
    }
    to_value(ExtensionReloadResult { reloaded })
}
