use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{BackendFactory, BackendRequest, PlanState, SessionBackend, SteerSink};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, ModelProvider,
    PermissionBroker, PermissionMode, UserInputBroker,
};
use loom_protocol::SessionUsageSummary;
use loom_protocol::results::{CommandInfo, ExtensionInfo, ModelSummary};
use loom_session::SessionStore;

use crate::config::{self, Config};
use crate::session::{CodingSession, SteerHandle};

struct SessionSteerSink(SteerHandle);

impl SteerSink for SessionSteerSink {
    fn steer(&self, input: AgentInput) {
        self.0.steer(input);
    }
}

/// Adapts [`CodingSession`] to the app-server's [`SessionBackend`] contract.
struct CodingSessionBackend {
    session: CodingSession,
}

#[async_trait]
impl SessionBackend for CodingSessionBackend {
    fn session_id(&self) -> String {
        self.session.session_id().to_string()
    }

    fn model(&self) -> Option<String> {
        Some(self.session.model().to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.session.store()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.session.set_permission_broker(broker);
    }

    fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.session.set_user_input_broker(broker);
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(SessionSteerSink(self.session.steering_handle()))
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        // `CodingSession::run_turn` takes a plain `&mut dyn FnMut(&AgentEvent)`;
        // the wrapper re-borrows each event for the HRTB callback so lifetimes
        // stay local to this call.
        let mut forward = |event: &AgentEvent| on_event(event);
        self.session.run_turn(input, cancel, &mut forward).await
    }

    fn reload_extensions(&mut self) -> bool {
        self.session.reload_extensions()
    }

    async fn compact(&mut self) -> Result<bool, LoomError> {
        self.session
            .compact(true)
            .await
            .map(|entry| entry.is_some())
    }

    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        let report = self.session.cost_report().ok()?;
        let mut summary = SessionUsageSummary {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            cost_usd: None,
        };
        for model in &report.models {
            summary.input_tokens += model.input_tokens;
            summary.output_tokens += model.output_tokens;
            summary.cache_read_input_tokens += model.cache_read_input_tokens;
            summary.cache_creation_input_tokens += model.cache_creation_input_tokens;
        }
        if report.priced {
            summary.cost_usd = Some(report.total_usd);
        }
        Some(summary)
    }

    fn models(&self) -> Vec<ModelSummary> {
        self.session
            .model_infos()
            .into_iter()
            .map(|info| ModelSummary {
                id: info.id,
                provider: info.provider,
                context_window: info.effective.context_window,
                max_output_tokens: info.effective.max_output_tokens,
            })
            .collect()
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        if !self
            .session
            .model_infos()
            .iter()
            .any(|info| info.id == model)
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {model}"),
            ));
        }
        self.session.switch_model(model)
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        if !PermissionMode::BUILTIN_MODES.contains(&mode) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown permission mode: {mode}"),
            ));
        }
        self.session.set_permission_mode(PermissionMode::new(mode))
    }

    async fn fork(&mut self, from_entry_id: Option<String>) -> Result<(), LoomError> {
        let entry_id = match from_entry_id {
            Some(entry_id) => entry_id,
            None => self
                .session
                .load_session()?
                .leaf
                .ok_or_else(|| LoomError::session("session has no leaf to fork"))?,
        };
        self.session.fork(&entry_id).await?;
        Ok(())
    }

    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(self.session.command_infos())
    }

    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<String, LoomError> {
        self.session.run_command(name, arguments).await
    }

    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok(self.session.extension_infos())
    }

    async fn plan(&mut self, active: Option<bool>) -> Result<PlanState, LoomError> {
        if let Some(active) = active {
            self.session.set_plan_mode(active);
        }
        Ok(PlanState {
            active: self.session.is_plan_mode(),
            contents: self.session.plan_contents(),
        })
    }
}

/// Builds the backend factory used by `serve`: creates new sessions or
/// resumes persisted ones in `workspace` under the layered config.
pub fn app_server_factory(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
) -> BackendFactory {
    Arc::new(move |request: BackendRequest| {
        let mut session_config = config.clone();
        let catalog = config::build_catalog(&session_config);
        if let Some(provider) = &provider_override {
            if let Some(model) = &request.model
                && catalog.get(model).is_none()
            {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown model: {model}"),
                ));
            }
            if let Some(model) = &request.model {
                session_config.model = Some(model.clone());
            }
            let session = match request.session_id {
                Some(session_id) if request.model.is_some() => {
                    CodingSession::resume_with_provider_explicit_model(
                        workspace.clone(),
                        session_config,
                        &session_id,
                        provider.clone(),
                    )
                }
                Some(session_id) => CodingSession::resume_with_provider(
                    workspace.clone(),
                    session_config,
                    &session_id,
                    provider.clone(),
                ),
                None => CodingSession::new_with_provider(
                    workspace.clone(),
                    session_config,
                    provider.clone(),
                ),
            }
            .map_err(map_missing_session)?;
            return Ok(Box::new(CodingSessionBackend { session }));
        }
        // Real providers are built by CodingSession from the resolved model so
        // set_model and persisted ModelChange select the matching adapter.
        let resolved = crate::session::resolve_requested_model_with_env(
            &mut session_config,
            &catalog,
            request.model.as_deref(),
            &|key| std::env::var(key).ok(),
        )?;
        let session = match request.session_id {
            Some(session_id) if request.model.is_some() => {
                CodingSession::resume_with_config_and_resolved_explicit_model(
                    workspace.clone(),
                    session_config,
                    &session_id,
                    resolved,
                )
            }
            Some(session_id) => CodingSession::resume_with_config_and_resolved(
                workspace.clone(),
                session_config,
                &session_id,
                resolved,
            ),
            None => CodingSession::new_with_config_and_resolved(
                workspace.clone(),
                session_config,
                resolved,
            ),
        }
        .map_err(map_missing_session)?;
        Ok(Box::new(CodingSessionBackend { session }))
    })
}

fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}
