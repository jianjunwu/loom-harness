use loom_protocol::RpcError;
use thiserror::Error;

/// Error returned by every [`crate::AppClient`] operation.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ClientError {
    /// The server answered the request with a JSON-RPC error object.
    #[error("rpc error ({code}): {message}", code = .0.code, message = .0.message)]
    Rpc(RpcError),
    /// The byte transport failed while reading or writing.
    #[error("transport error: {0}")]
    Transport(String),
    /// The peer violated the protocol or the local serializer rejected a value.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The connection ended before the response arrived.
    #[error("disconnected")]
    Disconnected,
}

impl ClientError {
    /// Returns the JSON-RPC error object when this is [`ClientError::Rpc`].
    pub fn as_rpc(&self) -> Option<&RpcError> {
        match self {
            Self::Rpc(error) => Some(error),
            _ => None,
        }
    }

    /// True when the connection is closed or closed before the response.
    pub fn is_disconnected(&self) -> bool {
        matches!(self, Self::Disconnected)
    }
}
