//! Wire layer for the loom app-server protocol: JSON-RPC 2.0 envelopes, an
//! LF-only line codec, and the serializable params, results, and streaming
//! event types. Contains no session, provider, or transport runtime logic.

pub mod codec;
pub mod error_codes;
pub mod events;
pub mod jsonrpc;
pub mod methods;
pub mod params;
pub mod results;

pub use codec::{
    DEFAULT_MAX_FRAME_BYTES, FrameError, is_blank, parse_frame_bytes, strip_line_ending,
};
#[cfg(feature = "io")]
pub use codec::{read_frame, write_frame};
pub use events::{
    ContextUsage, MessageDelta, SessionEvent, SessionEventParams, SessionInfo, SessionPlanState,
    SessionUsageSummary, ToolUpdate, TruncatedOutput,
};
pub use jsonrpc::{
    Incoming, JSONRPC_VERSION, Notification, Request, RequestId, Response, RpcError,
    parse_incoming, to_line, try_to_line,
};
pub use params::{
    ArtifactReadParams, AttachmentAbortParams, AttachmentBeginParams, AttachmentChunkParams,
    AttachmentCommitParams, ClientInfo, CommandListParams, CommandRunParams,
    DEFAULT_FILE_SEARCH_LIMIT, DEFAULT_SESSION_HISTORY_LIMIT, EXTENSION_API_VERSION,
    ExtensionListParams, ExtensionReloadParams, FileSearchCancelParams, FileSearchParams,
    InitializeParams, InitializeResult, InteractionResolveParams, MAX_FILE_SEARCH_LIMIT,
    MAX_FILE_SEARCH_QUERY_BYTES, MAX_SESSION_HISTORY_LIMIT, ModelListParams, PROTOCOL_VERSION,
    PromptContent, ServerCapabilities, ServerInfo, SessionCancelParams, SessionCompactParams,
    SessionCreateParams, SessionDeleteParams, SessionForkParams, SessionHistoryParams,
    SessionListParams, SessionLoadParams, SessionPlanParams, SessionPromptParams,
    SessionResumeParams, SessionSetModelParams, SessionSetNameParams,
    SessionSetPermissionModeParams, SessionSetThinkingParams, SessionSubscribeParams,
    SessionSwitchLeafParams, SessionTreeParams, StreamingBehavior, StreamingCapabilities,
    WorkspaceInfo,
};
pub use results::{
    ActiveTurn, ArtifactReadResult, AttachmentAbortResult, AttachmentBeginResult,
    AttachmentBeginState, AttachmentChunkResult, AttachmentCommitResult, AttachmentRef,
    CancelStatus, CommandInfo, CommandKind, CommandListResult, CommandRunResult, CompactStatus,
    ExtensionInfo, ExtensionListResult, ExtensionReloadResult, FileSearchCancelResult,
    FileSearchMatch, FileSearchResult, InteractionResolveResult, InteractionResolveStatus,
    ModelListResult, ModelSummary, SNAPSHOT_MESSAGE_LIMIT, SessionCancelResult,
    SessionCompactResult, SessionDeleteResult, SessionForkResult, SessionHistoryResult,
    SessionIdResult, SessionListEntry, SessionListResult, SessionLoadResult, SessionPlanResult,
    SessionPromptResult, SessionSetModelResult, SessionSetNameResult,
    SessionSetPermissionModeResult, SessionSetThinkingResult, SessionStatus,
    SessionSubscribeResult, SessionSwitchLeafResult, SessionTreeNode, SessionTreeResult, Snapshot,
    SnapshotMessage,
};
