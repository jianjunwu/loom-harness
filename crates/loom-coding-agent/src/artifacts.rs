use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use loom_core::{Artifact, ArtifactRef, ArtifactStore, LoomError};
use uuid::Uuid;

/// File-backed artifact store under a workspace-local directory. Files are
/// written lazily so sessions that never truncate leave no artifact directory.
pub struct FileArtifactStore {
    root: PathBuf,
}

impl FileArtifactStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[async_trait]
impl ArtifactStore for FileArtifactStore {
    async fn store(&self, artifact: Artifact) -> Result<ArtifactRef, LoomError> {
        fs::create_dir_all(&self.root).map_err(|err| {
            LoomError::tool(format!(
                "failed to create artifact directory `{}`: {err}",
                self.root.display()
            ))
        })?;
        let id = Uuid::new_v4().simple().to_string();
        let path = self.root.join(format!("{id}.json"));
        let json = serde_json::to_vec(&artifact.content).map_err(|err| {
            LoomError::tool(format!("failed to serialize artifact `{id}`: {err}"))
        })?;
        fs::write(&path, &json).map_err(|err| {
            LoomError::tool(format!(
                "failed to write artifact `{}`: {err}",
                path.display()
            ))
        })?;
        Ok(ArtifactRef {
            id,
            location: path.display().to_string(),
            bytes: json.len(),
        })
    }
}
