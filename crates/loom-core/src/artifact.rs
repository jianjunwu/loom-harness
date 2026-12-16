use serde::{Deserialize, Serialize};

/// Pointer to a stored blob, echoed back to the model in the truncation note
/// and used as the handle for media attachments and `artifact/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub id: String,
    pub location: String,
    pub bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}
