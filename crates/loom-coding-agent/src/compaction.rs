use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{CompactionHandler, CompactionTrigger, LoomError, Message, Role, Usage};
use loom_session::{
    CompactionConfig, CompactionOptions, EntryKind, Session, SessionStore, Summarizer,
    compact_session_with_options, needs_compaction_with_usage,
};

/// Usage reported after the last compaction on the current path. Usage entries
/// older than the last compaction describe a pre-compaction transcript and must
/// not retrigger compaction.
pub fn latest_relevant_usage(session: &Session) -> Result<Option<Usage>, LoomError> {
    let path = session.current_path()?;
    let mut usage = None;
    for entry in path {
        match &entry.kind {
            EntryKind::Usage {
                usage: observed, ..
            } => usage = Some(*observed),
            EntryKind::Compaction { .. } => usage = None,
            _ => {}
        }
    }
    Ok(usage)
}

/// True when the most recent transcript boundary on the current path is a
/// compaction with no assistant reply yet. Re-compacting before the provider
/// has seen the compacted context would summarize the fresh summary again.
fn has_unattempted_compaction(session: &Session) -> Result<bool, LoomError> {
    for entry in session.current_path()?.iter().rev() {
        match &entry.kind {
            EntryKind::Message { message } if message.role == Role::Assistant => return Ok(false),
            EntryKind::Compaction { .. } => return Ok(true),
            _ => {}
        }
    }
    Ok(false)
}

/// Session-backed compaction handler for the core compaction middleware.
pub struct CodingCompactionHandler {
    store: Arc<dyn SessionStore>,
    session_id: String,
    config: CompactionConfig,
    summarizer: Arc<dyn Summarizer>,
}

impl CodingCompactionHandler {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: String,
        config: CompactionConfig,
        summarizer: Arc<dyn Summarizer>,
    ) -> Self {
        Self {
            store,
            session_id,
            config,
            summarizer,
        }
    }

    pub fn config(&self) -> &CompactionConfig {
        &self.config
    }

    async fn compact_forced(&self) -> Result<Option<Vec<Message>>, LoomError> {
        let options = CompactionOptions {
            force: true,
            instructions: None,
            partial_target_tokens: None,
        };
        let entry = compact_session_with_options(
            self.store.as_ref(),
            &self.session_id,
            &self.config,
            self.summarizer.as_ref(),
            &options,
        )
        .await?;
        if entry.is_none() {
            return Ok(None);
        }
        let session = self.store.load(&self.session_id)?;
        Ok(Some(session.project()?))
    }
}

#[async_trait]
impl CompactionHandler for CodingCompactionHandler {
    async fn compact(&self, trigger: CompactionTrigger) -> Result<Option<Vec<Message>>, LoomError> {
        match trigger {
            CompactionTrigger::Threshold { .. } => {
                let session = self.store.load(&self.session_id)?;
                let usage = latest_relevant_usage(&session)?;
                if usage.is_none() && has_unattempted_compaction(&session)? {
                    return Ok(None);
                }
                let projected = session.project()?;
                if !needs_compaction_with_usage(
                    &projected,
                    &self.config,
                    usage.map(|usage| usage.input_tokens),
                ) {
                    return Ok(None);
                }
                self.compact_forced().await
            }
            CompactionTrigger::Overflow { .. } => self.compact_forced().await,
        }
    }
}
