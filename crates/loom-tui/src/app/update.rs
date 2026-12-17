//! Pure state transitions: terminal input, session events, client events, and
//! RPC outcomes.

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ActiveTurn, ClientError, ClientEvent, CommandKind, ContextUsage, ExtensionListResult,
    PendingInteractions, PromptContent, SessionCursor, SessionEvent, SessionEventParams,
    SessionStatus, Snapshot, StreamingBehavior,
};
use loom_protocol::SessionListEntry;

use crate::input::{KeyAction, KeyStroke, TermInput, default_action};
use crate::transcript::NoticeLevel;

use super::effects::{Activity, AttachmentChip, Effect, OpenedSession, RpcOutcome, SessionTarget};
use super::modal_keys::ModalKeyOutcome;
use super::modals::{Modal, filter_models};
use super::state::{AppState, fork_choices_from_snapshot};

impl AppState {
    /// Apply one terminal input event.
    pub fn handle_term(&mut self, input: TermInput) -> Vec<Effect> {
        match input {
            TermInput::Resize { width, height } => {
                self.set_viewport(width as usize, height as usize);
                Vec::new()
            }
            TermInput::Paste(text) => self.handle_paste(&text),
            TermInput::Key(key) => self.handle_key(key),
            TermInput::FocusGained | TermInput::FocusLost => Vec::new(),
        }
    }

    /// Apply one session event notification.
    ///
    /// Events for another session id are ignored. Duplicate sequence numbers
    /// covered by the cursor are dropped; a sequence gap is accepted and the
    /// cursor moves past it so the live UI keeps updating until the refresh on
    /// agent end reconciles session metadata.
    pub fn handle_session_event(&mut self, params: &SessionEventParams) -> Vec<Effect> {
        if params.session_id != self.session_id {
            return Vec::new();
        }
        if let Some(cursor) = self.cursor.as_mut() {
            match cursor.advance(params) {
                loom_app_client::CursorAdvance::Ignored
                | loom_app_client::CursorAdvance::Duplicate => return Vec::new(),
                loom_app_client::CursorAdvance::Advanced => {}
                loom_app_client::CursorAdvance::Gap { .. } => {
                    cursor.seq = params.seq;
                }
            }
        }
        let event = &params.event;
        self.transcript.apply_event(event);
        match event {
            SessionEvent::AgentStart => {
                self.running = true;
                self.activity = Activity::Working;
            }
            SessionEvent::AgentEnd { .. } => {
                self.running = false;
                self.activity = Activity::Idle;
                self.active_turn = None;
                return vec![Effect::RefreshSnapshot];
            }
            SessionEvent::StateChanged { info } => {
                self.info = info.clone();
                self.context = info.context.clone();
            }
            SessionEvent::TurnStart { turn_id, index } => {
                self.active_turn = Some(ActiveTurn {
                    turn_id: turn_id.clone(),
                    index: *index,
                });
                if self.running && !matches!(self.activity, Activity::Compacting) {
                    self.activity = Activity::Working;
                }
            }
            SessionEvent::TurnEnd { context, .. } => {
                if let Some(context) = context {
                    self.set_context(Some(context.clone()));
                }
                self.active_turn = None;
                if self.running && matches!(self.activity, Activity::Retrying { .. }) {
                    self.activity = Activity::Working;
                }
            }
            SessionEvent::MessageEnd {
                context: Some(context),
                ..
            } => {
                self.set_context(Some(context.clone()));
            }
            SessionEvent::CompactionStart { .. } => {
                self.activity = Activity::Compacting;
            }
            SessionEvent::CompactionEnd { context, .. } => {
                self.set_context(context.clone());
                self.activity = if self.running {
                    Activity::Working
                } else {
                    Activity::Idle
                };
            }
            SessionEvent::RetryStart {
                attempt, delay_ms, ..
            } => {
                self.activity = Activity::Retrying {
                    attempt: *attempt,
                    delay_ms: *delay_ms,
                };
            }
            SessionEvent::RetryEnd { .. } => {
                self.activity = if self.running {
                    Activity::Working
                } else {
                    Activity::Idle
                };
            }
            SessionEvent::InteractionPending { interaction } => {
                self.pending.apply(event);
                self.ensure_interaction_modal(interaction);
            }
            SessionEvent::InteractionResolved { interaction_id, .. } => {
                self.pending.apply(event);
                self.modals.remove_interaction(interaction_id);
                self.ensure_pending_modals();
            }
            SessionEvent::Error { error, .. } => {
                self.status_hint = Some(error.message.clone());
            }
            _ => {}
        }
        Vec::new()
    }

    /// Apply one event from the app client's event stream.
    pub fn handle_client_event(&mut self, event: ClientEvent) -> Vec<Effect> {
        match event {
            ClientEvent::Session(params) => self.handle_session_event(&params),
            ClientEvent::ProtocolError(error) => {
                self.transcript
                    .push_error(format!("protocol error: {}", error.message));
                Vec::new()
            }
            ClientEvent::ExtensionUiShow(_)
            | ClientEvent::ExtensionUiUpdate(_)
            | ClientEvent::ExtensionUiClose(_) => Vec::new(),
            ClientEvent::Notification { .. } => Vec::new(),
            ClientEvent::Disconnected(detail) => {
                let message = match detail {
                    Some(detail) => format!("disconnected: {detail}"),
                    None => "disconnected".to_string(),
                };
                self.transcript.push_error(message.clone());
                self.status_hint = Some(message);
                Vec::new()
            }
        }
    }

    /// Apply the result of an executed effect.
    pub fn apply_rpc(&mut self, outcome: RpcOutcome) -> Vec<Effect> {
        match outcome {
            RpcOutcome::Opened(Ok(opened)) => {
                self.apply_opened(opened);
                Vec::new()
            }
            RpcOutcome::Opened(Err(error)) => {
                self.report_error("open session", &error);
                Vec::new()
            }
            RpcOutcome::Reloaded(Ok(result)) => {
                // A stale reload from a session the user already switched away
                // from must not replace the current transcript.
                if result.snapshot.session_id == self.session_id {
                    self.apply_reloaded(&result.snapshot);
                }
                Vec::new()
            }
            RpcOutcome::Reloaded(Err(error)) => {
                self.report_error("reload session", &error);
                Vec::new()
            }
            RpcOutcome::Refreshed(Ok(result)) => {
                let snapshot = &result.snapshot;
                if snapshot.session_id == self.session_id {
                    self.info = snapshot.info.clone();
                    self.usage = snapshot.usage.clone();
                    self.context = snapshot.info.context.clone();
                    self.fork_choices = fork_choices_from_snapshot(snapshot);
                }
                Vec::new()
            }
            RpcOutcome::Refreshed(Err(error)) => {
                self.report_error("refresh snapshot", &error);
                Vec::new()
            }
            RpcOutcome::Prompt(Ok(_)) => Vec::new(),
            RpcOutcome::Prompt(Err(error)) => {
                self.report_error("prompt", &error);
                Vec::new()
            }
            RpcOutcome::Sessions(Ok(result)) => {
                self.apply_sessions(result.sessions);
                Vec::new()
            }
            RpcOutcome::Sessions(Err(error)) => {
                self.report_error("list sessions", &error);
                Vec::new()
            }
            RpcOutcome::Models(Ok(result)) => {
                self.apply_models(result.models);
                Vec::new()
            }
            RpcOutcome::Models(Err(error)) => {
                self.report_error("list models", &error);
                Vec::new()
            }
            RpcOutcome::Mutation { label, result } => {
                match result {
                    Ok(()) => {
                        // Keep an open session picker in sync after a rename.
                        if label == "rename"
                            && self
                                .modals
                                .iter()
                                .any(|modal| matches!(modal, Modal::SessionPicker { .. }))
                        {
                            return vec![Effect::LoadSessions];
                        }
                    }
                    Err(error) => self.report_error(label, &error),
                }
                Vec::new()
            }
            RpcOutcome::Fork(Ok(_)) => {
                self.modals
                    .retain(|modal| !matches!(modal, Modal::ForkPicker { .. }));
                vec![Effect::ReloadTranscript]
            }
            RpcOutcome::Fork(Err(error)) => {
                self.report_error("fork", &error);
                Vec::new()
            }
            RpcOutcome::Deleted { session_id, result } => match result {
                Ok(_) => {
                    if session_id == self.session_id {
                        vec![Effect::OpenSession {
                            target: SessionTarget::New { model: None },
                        }]
                    } else if self
                        .modals
                        .iter()
                        .any(|modal| matches!(modal, Modal::SessionPicker { .. }))
                    {
                        vec![Effect::LoadSessions]
                    } else {
                        Vec::new()
                    }
                }
                Err(error) => {
                    self.report_error("delete session", &error);
                    Vec::new()
                }
            },
            RpcOutcome::Resolved {
                interaction_id,
                result,
            } => match result {
                Ok(_) => Vec::new(),
                Err(error) => {
                    self.report_error("resolve interaction", &error);
                    let interaction = self.pending.get(&interaction_id).cloned();
                    if let Some(interaction) = interaction {
                        self.ensure_interaction_modal(&interaction);
                    }
                    Vec::new()
                }
            },
            RpcOutcome::CommandRun { name, result } => {
                match result {
                    Ok(output) => {
                        let kind = self
                            .commands
                            .iter()
                            .find(|command| command.name.eq_ignore_ascii_case(&name))
                            .map(|command| command.kind);
                        // Skills and prompt templates return prompt text: send
                        // it as a user turn. Extension and builtin commands
                        // return output to display.
                        if matches!(kind, Some(CommandKind::Skill | CommandKind::Template))
                            && !output.output.trim().is_empty()
                        {
                            let behavior = if self.running {
                                StreamingBehavior::Steer
                            } else {
                                StreamingBehavior::FollowUp
                            };
                            return vec![Effect::Prompt {
                                content: vec![PromptContent::Text {
                                    text: output.output,
                                }],
                                behavior,
                            }];
                        }
                        let text = if output.output.is_empty() {
                            "command completed".to_string()
                        } else {
                            output.output
                        };
                        self.transcript.push_notice(text, NoticeLevel::Dim);
                    }
                    Err(error) => {
                        self.report_error(&format!("/{name}"), &error);
                    }
                }
                Vec::new()
            }
            RpcOutcome::Extensions(result) => {
                match result {
                    Ok(list) => {
                        let body = extensions_report(&list);
                        self.modals.push(Modal::Info {
                            title: "Extensions".to_string(),
                            body,
                            scroll: 0,
                        });
                    }
                    Err(error) => self.report_error("list extensions", &error),
                }
                Vec::new()
            }
            RpcOutcome::ExtensionsReloaded(result) => {
                match result {
                    Ok(reloaded) => {
                        let text = if reloaded.reloaded {
                            "extensions reloaded"
                        } else {
                            "extensions unchanged"
                        };
                        self.transcript.push_notice(text, NoticeLevel::Dim);
                    }
                    Err(error) => self.report_error("reload extensions", &error),
                }
                Vec::new()
            }
            RpcOutcome::Attachment { name, result } => {
                match result {
                    Ok(commit) => self.attachments.push(AttachmentChip {
                        attachment: commit.attachment_ref,
                        name,
                    }),
                    Err(error) => {
                        self.report_error(&format!("attach {name}"), &error);
                    }
                }
                Vec::new()
            }
            RpcOutcome::Error { context, error } => {
                self.report_error(context, &error);
                Vec::new()
            }
        }
    }

    fn handle_paste(&mut self, text: &str) -> Vec<Effect> {
        self.quit_armed = false;
        self.status_hint = None;
        if let Some(modal) = self.modals.top_mut() {
            modal.handle_paste(text);
            return Vec::new();
        }
        self.composer.insert_str(text);
        self.sync_palette();
        Vec::new()
    }

    fn handle_key(&mut self, key: KeyStroke) -> Vec<Effect> {
        let ctrl_c = default_action(key) == Some(KeyAction::ClearOrQuit);
        if !ctrl_c {
            self.quit_armed = false;
            self.status_hint = None;
        }
        if !self.modals.is_empty() {
            return self.handle_modal_key(key);
        }
        if self.palette.is_active() && !self.palette.matches().is_empty() {
            let plain = !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT);
            match key.code {
                KeyCode::Up if plain => {
                    self.palette.move_selection(-1);
                    return Vec::new();
                }
                KeyCode::Down if plain => {
                    self.palette.move_selection(1);
                    return Vec::new();
                }
                KeyCode::Tab if plain => {
                    self.complete_palette();
                    return Vec::new();
                }
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => {
                    self.complete_palette();
                    return Vec::new();
                }
                KeyCode::Esc => {
                    self.palette.reset();
                    return Vec::new();
                }
                _ => {}
            }
        }
        if ctrl_c {
            return self.handle_ctrl_c();
        }
        match default_action(key) {
            Some(KeyAction::Quit) => {
                self.quit = true;
                vec![Effect::Quit]
            }
            Some(KeyAction::ToggleTools) => {
                self.options.tools_expanded = !self.options.tools_expanded;
                Vec::new()
            }
            Some(KeyAction::ToggleThinking) => {
                self.options.thinking_visible = !self.options.thinking_visible;
                Vec::new()
            }
            Some(KeyAction::Help) => {
                self.open_help();
                Vec::new()
            }
            Some(KeyAction::Cancel) => {
                if self.running {
                    vec![Effect::Cancel]
                } else {
                    self.palette.reset();
                    Vec::new()
                }
            }
            Some(KeyAction::Submit) => self.submit(false),
            Some(KeyAction::FollowUp) => self.submit(true),
            Some(KeyAction::ScrollUp) => {
                let rows = self.page_rows();
                self.transcript.scroll_up(rows);
                Vec::new()
            }
            Some(KeyAction::ScrollDown) => {
                let rows = self.page_rows();
                self.transcript.scroll_down(rows);
                Vec::new()
            }
            Some(KeyAction::ScrollTop) => {
                if self.composer.is_empty() {
                    self.transcript.scroll_top();
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Some(KeyAction::ScrollBottom) => {
                if self.composer.is_empty() {
                    self.transcript.scroll_bottom();
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Some(KeyAction::HistoryPrev) => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    if self.composer.history_prev() {
                        self.sync_palette();
                    }
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Some(KeyAction::HistoryNext) => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    if self.composer.history_next() {
                        self.sync_palette();
                    }
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Some(KeyAction::Complete) => Vec::new(),
            Some(KeyAction::Suspend) => {
                if self.composer.is_empty() {
                    vec![Effect::Suspend]
                } else {
                    self.delegate_edit(key);
                    Vec::new()
                }
            }
            Some(KeyAction::ClearOrQuit) => Vec::new(),
            None => {
                self.delegate_edit(key);
                Vec::new()
            }
        }
    }

    fn handle_modal_key(&mut self, key: KeyStroke) -> Vec<Effect> {
        let width = self.composer_width();
        let outcome = {
            let Some(modal) = self.modals.top_mut() else {
                return Vec::new();
            };
            modal.handle_key(key, width)
        };
        match outcome {
            ModalKeyOutcome::None => Vec::new(),
            ModalKeyOutcome::Effect(effect) => vec![effect],
            ModalKeyOutcome::Close => {
                self.modals.pop();
                Vec::new()
            }
            ModalKeyOutcome::CloseWith(effect) => {
                self.modals.pop();
                vec![effect]
            }
        }
    }

    fn handle_ctrl_c(&mut self) -> Vec<Effect> {
        if !self.composer.is_empty() || !self.attachments.is_empty() {
            self.composer.clear();
            self.attachments.clear();
            self.palette.reset();
            return Vec::new();
        }
        if self.quit_armed {
            self.quit = true;
            return vec![Effect::Quit];
        }
        self.quit_armed = true;
        self.status_hint = Some("press Ctrl+C again to quit".to_string());
        Vec::new()
    }

    fn complete_palette(&mut self) {
        if let Some(completed) = self.palette.complete() {
            self.composer.set_text(&completed);
            self.sync_palette();
        }
    }

    fn delegate_edit(&mut self, key: KeyStroke) -> bool {
        let width = self.composer_width();
        let handled = self.composer.handle_edit_key(key, width);
        if handled {
            self.sync_palette();
        }
        handled
    }

    fn page_rows(&self) -> usize {
        self.viewport_height.saturating_sub(1).max(1)
    }

    fn set_context(&mut self, context: Option<ContextUsage>) {
        self.context = context.clone();
        self.info.context = context;
    }

    fn apply_opened(&mut self, opened: OpenedSession) {
        let snapshot = &opened.snapshot;
        self.session_id = opened.session_id;
        self.transcript = crate::transcript::Transcript::from_snapshot(snapshot);
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.cursor = Some(SessionCursor::from_snapshot(snapshot));
        self.pending = PendingInteractions::from_snapshot(snapshot);
        self.fork_choices = fork_choices_from_snapshot(snapshot);
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.activity = if self.running {
            Activity::Working
        } else {
            Activity::Idle
        };
        self.modals.clear();
        self.attachments.clear();
        self.composer.set_text("");
        self.palette.reset();
        self.set_commands(opened.commands);
        self.set_models(opened.models);
        self.ensure_pending_modals();
    }

    fn apply_reloaded(&mut self, snapshot: &Snapshot) {
        self.session_id = snapshot.session_id.clone();
        self.transcript = crate::transcript::Transcript::from_snapshot(snapshot);
        self.info = snapshot.info.clone();
        self.usage = snapshot.usage.clone();
        self.context = snapshot.info.context.clone();
        self.cursor = Some(SessionCursor::from_snapshot(snapshot));
        self.pending = PendingInteractions::from_snapshot(snapshot);
        self.fork_choices = fork_choices_from_snapshot(snapshot);
        self.running = snapshot.status == SessionStatus::Running;
        self.active_turn = snapshot.active_turn.clone();
        self.activity = if self.running {
            Activity::Working
        } else {
            Activity::Idle
        };
        self.modals.clear();
        self.ensure_pending_modals();
    }

    fn apply_sessions(&mut self, sessions: Vec<SessionListEntry>) {
        for modal in self.modals.iter_mut() {
            if let Modal::SessionPicker {
                entries, selected, ..
            } = modal
            {
                *entries = sessions.clone();
                *selected = 0;
            }
        }
    }

    fn apply_models(&mut self, models: Vec<loom_app_client::ModelSummary>) {
        for modal in self.modals.iter_mut() {
            if let Modal::ModelPicker {
                models: picker_models,
                selected,
                filter,
                ..
            } = modal
            {
                let old_id = filter_models(picker_models, &filter.expanded_text())
                    .get(*selected)
                    .map(|model| model.id.clone());
                *picker_models = models.clone();
                let filtered = filter_models(picker_models, &filter.expanded_text());
                *selected = old_id
                    .and_then(|id| filtered.iter().position(|model| model.id == id))
                    .unwrap_or(0);
            }
        }
        self.models = models;
    }

    fn report_error(&mut self, context: &str, error: &ClientError) {
        let message = format!("{context}: {error}");
        self.transcript.push_error(message.clone());
        if error.is_disconnected() {
            self.status_hint = Some(message);
        }
    }
}

fn extensions_report(list: &ExtensionListResult) -> String {
    let mut lines = vec![format!("generation: {}", list.generation)];
    if list.extensions.is_empty() {
        lines.push("no extensions loaded".to_string());
    }
    for extension in &list.extensions {
        let mut header = extension.name.clone();
        if !extension.version.is_empty() {
            header.push_str(&format!(" {}", extension.version));
        }
        if let Some(api_version) = &extension.api_version {
            header.push_str(&format!(" (api v{api_version})"));
        }
        if let Some(source) = &extension.source {
            header.push_str(&format!(" — {source}"));
        }
        lines.push(header);
        if !extension.capabilities.is_empty() {
            lines.push(format!(
                "  capabilities: {}",
                extension.capabilities.join(", ")
            ));
        }
        for error in &extension.errors {
            lines.push(format!("  error: {error}"));
        }
    }
    lines.push("Install, update, or remove packages with `loom ext`.".to_string());
    lines.join("\n")
}
