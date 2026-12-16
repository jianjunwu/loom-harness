//! Method and notification name constants for the app-server protocol.

pub const INITIALIZE: &str = "initialize";

pub const SESSION_CREATE: &str = "session/create";
pub const SESSION_LOAD: &str = "session/load";
pub const SESSION_SUBSCRIBE: &str = "session/subscribe";
pub const SESSION_RESUME: &str = "session/resume";
pub const SESSION_PROMPT: &str = "session/prompt";
pub const SESSION_CANCEL: &str = "session/cancel";
pub const SESSION_COMPACT: &str = "session/compact";

pub const INTERACTION_RESOLVE: &str = "interaction/resolve";

pub const ATTACHMENT_BEGIN: &str = "attachment/begin";
pub const ATTACHMENT_CHUNK: &str = "attachment/chunk";
pub const ATTACHMENT_COMMIT: &str = "attachment/commit";
pub const ATTACHMENT_ABORT: &str = "attachment/abort";

pub const ARTIFACT_READ: &str = "artifact/read";

/// Server-to-client notification carrying a [`crate::SessionEventParams`].
pub const SESSION_EVENT: &str = "session/event";
