//! Session entry sink, generation clock, and per-extension context.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use loom_core::{ErrorKind, LoomError};
use serde_json::Value;

use crate::api::ExtensionId;
use crate::capability::{CapabilityGrant, SESSION_WRITE, UI_REQUEST};
use crate::event::Generation;
use crate::ui::{
    ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDocument,
};

/// Host sink for entries appended by extensions. Persistence lives outside
/// this crate; implementations attach a namespace to the session log.
pub trait EntrySink: Send + Sync {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError>;
}

/// Builds the stale write error; the message contains the required
/// `stale extension generation` phrase for hosts and tests.
pub(crate) fn stale_generation_error(
    extension_id: Option<&ExtensionId>,
    generation: Generation,
    active: Generation,
) -> LoomError {
    let subject = match extension_id {
        Some(id) => format!("extension `{id}`"),
        None => "handle".to_string(),
    };
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!(
            "stale extension generation: {subject} is at generation {generation}, active generation is {active}"
        ),
    )
}

#[derive(Debug, Clone, Copy)]
struct ClockState {
    published: u64,
    active: u64,
}

/// Tracks published and active extension generations.
///
/// Beginning a new generation makes it active so setup-time `append_entry`
/// calls pass the stale guard while the previous generation's writes fail.
/// Publishing promotes the active generation to published; dropping an
/// unfinished builder restores the previous active generation.
#[derive(Debug)]
pub struct GenerationClock {
    state: Mutex<ClockState>,
}

impl GenerationClock {
    pub fn new(generation: Generation) -> Self {
        let value = generation.get();
        Self {
            state: Mutex::new(ClockState {
                published: value,
                active: value,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ClockState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn published(&self) -> Generation {
        Generation::new(self.lock().published)
    }

    pub fn active(&self) -> Generation {
        Generation::new(self.lock().active)
    }

    pub fn is_active(&self, generation: Generation) -> bool {
        self.lock().active == generation.get()
    }

    pub fn begin_generation(&self) -> Generation {
        let mut state = self.lock();
        let next = state.published.max(state.active) + 1;
        state.active = next;
        Generation::new(next)
    }

    pub fn confirm_publish(&self, generation: Generation) -> Result<(), LoomError> {
        let mut state = self.lock();
        if state.active != generation.get() || generation.get() <= state.published {
            return Err(stale_generation_error(
                None,
                generation,
                Generation::new(state.active),
            ));
        }
        state.published = generation.get();
        Ok(())
    }

    pub fn abandon_generation(&self, generation: Generation) {
        let mut state = self.lock();
        if state.active == generation.get() {
            state.active = state.published;
        }
    }
}

/// Context handed to extension event handlers, lifecycle callbacks, and
/// commands. Carries the generation, identity, and capability grant of the
/// extension instance that registered the callback.
#[derive(Clone)]
pub struct ExtensionContext {
    extension_id: ExtensionId,
    generation: Generation,
    capabilities: CapabilityGrant,
    clock: Arc<GenerationClock>,
    entry_sink: Option<Arc<dyn EntrySink>>,
    ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
}

impl ExtensionContext {
    pub fn new(
        extension_id: ExtensionId,
        generation: Generation,
        capabilities: CapabilityGrant,
        clock: Arc<GenerationClock>,
    ) -> Self {
        Self {
            extension_id,
            generation,
            capabilities,
            clock,
            entry_sink: None,
            ui_broker: None,
        }
    }

    pub fn with_entry_sink(mut self, sink: Arc<dyn EntrySink>) -> Self {
        self.entry_sink = Some(sink);
        self
    }

    pub fn with_ui_broker(mut self, broker: Arc<dyn ExtensionUiBroker>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    pub fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn capabilities(&self) -> &CapabilityGrant {
        &self.capabilities
    }

    pub fn require_capability(&self, token: &str) -> Result<(), LoomError> {
        self.capabilities.require(token)
    }

    pub fn is_current(&self) -> bool {
        self.clock.is_active(self.generation)
    }

    /// Rejects writes and operations from a generation that is no longer
    /// active.
    pub fn ensure_current(&self) -> Result<(), LoomError> {
        if self.is_current() {
            Ok(())
        } else {
            Err(stale_generation_error(
                Some(&self.extension_id),
                self.generation,
                self.clock.active(),
            ))
        }
    }

    pub fn entry_sink(&self) -> Option<Arc<dyn EntrySink>> {
        self.entry_sink.clone()
    }

    pub fn ui_broker(&self) -> Option<Arc<dyn ExtensionUiBroker>> {
        self.ui_broker.clone()
    }

    fn authorize_ui(&self) -> Result<(), LoomError> {
        self.capabilities.require(UI_REQUEST)?;
        self.ensure_current()
    }

    fn ui_broker_required(&self) -> Result<Arc<dyn ExtensionUiBroker>, LoomError> {
        self.ui_broker.clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!("extension `{}` has no UI broker", self.extension_id),
            )
        })
    }

    fn validate_ui_handle(&self, handle: &ExtensionUiHandle) -> Result<(), LoomError> {
        if handle.extension == self.extension_id.as_str()
            && handle.generation == self.generation.get()
        {
            Ok(())
        } else {
            Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "extension UI handle does not belong to extension `{}` at generation {}",
                    self.extension_id, self.generation
                ),
            ))
        }
    }

    /// Shows a declarative UI document. Fails closed when the grant lacks
    /// `ui:request`, the generation is stale, or no broker is installed.
    pub async fn show_ui(&self, document: UiDocument) -> Result<ExtensionUiHandle, LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        let handle = broker
            .show(ExtensionUiRequest {
                extension: self.extension_id.as_str().to_string(),
                generation: self.generation.get(),
                document,
            })
            .await?;
        self.validate_ui_handle(&handle)?;
        Ok(handle)
    }

    pub async fn update_ui(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        self.validate_ui_handle(handle)?;
        broker.update(handle, document).await
    }

    pub async fn close_ui(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        self.validate_ui_handle(handle)?;
        broker.close(handle, reason).await
    }

    pub async fn wait_ui(
        &self,
        handle: &ExtensionUiHandle,
    ) -> Result<ExtensionUiResponse, LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        self.validate_ui_handle(handle)?;
        broker.wait(handle).await
    }

    /// Shows a document and waits for the client's response.
    pub async fn request_ui(&self, document: UiDocument) -> Result<ExtensionUiResponse, LoomError> {
        let handle = self.show_ui(document).await?;
        self.wait_ui(&handle).await
    }

    /// Appends an entry to the session log. Fails closed when the extension
    /// lacks `session:write`, when its generation is stale, or when no sink is
    /// attached.
    pub fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        self.capabilities.require(SESSION_WRITE)?;
        self.ensure_current()?;
        if namespace.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "entry namespace must not be empty",
            ));
        }
        let Some(sink) = &self.entry_sink else {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "extension `{}` has no session entry sink",
                    self.extension_id
                ),
            ));
        };
        sink.append_entry(namespace, data)
    }
}

/// Command handlers receive the same context shape as event handlers.
pub type CommandContext = ExtensionContext;

impl fmt::Debug for ExtensionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionContext")
            .field("extension_id", &self.extension_id)
            .field("generation", &self.generation)
            .field("capabilities", &self.capabilities)
            .field("has_entry_sink", &self.entry_sink.is_some())
            .field("has_ui_broker", &self.ui_broker.is_some())
            .finish()
    }
}
