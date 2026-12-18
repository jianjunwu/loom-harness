//! Async runner wiring [`AppState`], the app client, and the terminal session.

mod effects;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::time::{Duration, Instant};

use crossterm::event::EventStream as TermEventStream;
use futures::StreamExt;
use loom_app_client::{
    AppClient, ClientError, ClientEvent, EventStream as ClientEventStream, SessionEventParams,
};
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval_at, sleep_until};

use crate::app::{AppState, Effect, OpenedSession, RpcOutcome, SessionTarget};
use crate::error::TuiError;
use crate::frame::FrameCoalescer;
use crate::input::convert_event;
use crate::notify::{NotificationSettings, resolve_notifications};
use crate::term::{CapabilityProfile, TerminalMode, TerminalSession};
use crate::theme::{Theme, ThemeMode, resolve_theme};

pub use effects::mime_for_path;
use effects::{execute_effect, open_session};

const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const TICK_INTERVAL: Duration = Duration::from_millis(100);
const WORKER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

/// Options for one interactive TUI run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    /// Workspace root shown by the UI.
    pub workspace: String,
    /// Theme selection resolved before entering the terminal.
    pub theme_mode: ThemeMode,
    /// Session to create or resume on startup.
    pub start: SessionTarget,
    /// Model to apply to the initial session when it differs from the
    /// snapshot's reported model.
    pub model_override: Option<String>,
    /// Explicit terminal display mode; `None` selects from the capability
    /// profile.
    pub terminal_mode: Option<TerminalMode>,
    /// Terminal notification settings applied against the detected profile.
    pub notifications: NotificationSettings,
}

impl RunOptions {
    /// Create options with automatic theme detection and no model override.
    pub fn new(workspace: impl Into<String>, start: SessionTarget) -> Self {
        Self {
            workspace: workspace.into(),
            theme_mode: ThemeMode::Auto,
            start,
            model_override: None,
            terminal_mode: None,
            notifications: NotificationSettings::default(),
        }
    }

    /// Set the theme mode.
    pub fn with_theme_mode(mut self, theme_mode: ThemeMode) -> Self {
        self.theme_mode = theme_mode;
        self
    }

    /// Set the model override applied to the initial session.
    pub fn with_model_override(mut self, model: impl Into<String>) -> Self {
        self.model_override = Some(model.into());
        self
    }

    /// Set an explicit terminal display mode, overriding capability detection.
    pub fn with_terminal_mode(mut self, mode: TerminalMode) -> Self {
        self.terminal_mode = Some(mode);
        self
    }

    /// Set terminal notification settings.
    pub fn with_notifications(mut self, notifications: NotificationSettings) -> Self {
        self.notifications = notifications;
        self
    }
}

/// Whether an initial model override request should be sent.
pub(crate) fn model_override_needed(current: Option<&str>, target: &str) -> bool {
    current != Some(target)
}

/// Run the interactive terminal UI until the user quits or the client
/// disconnects.
///
/// The theme is resolved and the client is initialized before entering the
/// terminal, so setup errors leave the terminal untouched. The initial session
/// is opened and, when `model_override` differs from the snapshot model,
/// `session/set_model` is sent before the first frame; its `state_changed`
/// event updates the footer once the event loop drains it.
///
/// The function returns `Ok(())` on user quit (including terminal input
/// stream end) and `Err(TuiError::Client(ClientError::Disconnected))` after
/// the client disconnects, drawing one final frame with the disconnect notice.
/// The terminal is always restored before returning.
pub async fn run_tui(
    client: AppClient,
    mut events: ClientEventStream,
    options: RunOptions,
) -> Result<(), TuiError> {
    let theme = resolve_theme(
        options.theme_mode,
        &|key| std::env::var(key).ok(),
        std::io::stdin().is_terminal(),
    );
    client.initialize().await?;
    let opened = open_session(&client, &options.start).await?;
    let OpenedSession {
        session_id,
        snapshot,
        commands,
        models,
    } = opened;
    let mut state = AppState::from_snapshot(&snapshot, options.workspace.clone());
    state.set_commands(commands);
    state.set_models(models);
    if let Some(model) = options.model_override.as_deref()
        && model_override_needed(state.info.model.as_deref(), model)
    {
        client.session_set_model(&session_id, model).await?;
    }

    let profile = CapabilityProfile::detect();
    let resolved = resolve_notifications(&options.notifications, &profile);
    let mode = resolved.profile.preferred_mode(options.terminal_mode);
    state.set_notification_settings(options.notifications);
    state.notify_pending_interactions();
    let mut session = TerminalSession::enter_with_profile(mode, resolved.profile)?;
    state.terminal_mode = session.mode();
    let (width, height) = session.size()?;
    state.set_viewport(width as usize, height as usize);
    let mut term_events = TermEventStream::new();
    let result = event_loop(
        &mut session,
        &mut state,
        &theme,
        &mut events,
        &mut term_events,
        &client,
    )
    .await;
    drop(session);
    result
}

async fn event_loop(
    session: &mut TerminalSession,
    state: &mut AppState,
    theme: &Theme,
    events: &mut ClientEventStream,
    term_events: &mut TermEventStream,
    client: &AppClient,
) -> Result<(), TuiError> {
    let (rpc_tx, rpc_rx) = mpsc::unbounded_channel::<RpcOutcome>();
    let (effect_tx, effect_rx) = mpsc::unbounded_channel::<(Effect, String)>();
    let worker_client = client.clone();
    let mut worker = tokio::spawn(async move {
        effect_worker(worker_client, effect_rx, rpc_tx).await;
    });

    let result = event_loop_inner(
        session,
        state,
        theme,
        events,
        term_events,
        &effect_tx,
        rpc_rx,
    )
    .await;

    drop(effect_tx);
    if tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, &mut worker)
        .await
        .is_err()
    {
        worker.abort();
        let _ = worker.await;
    }
    result
}

async fn effect_worker(
    client: AppClient,
    mut rx: mpsc::UnboundedReceiver<(Effect, String)>,
    tx: mpsc::UnboundedSender<RpcOutcome>,
) {
    while let Some((effect, session_id)) = rx.recv().await {
        let outcome = execute_effect(effect, &client, &session_id).await;
        if tx.send(outcome).is_err() {
            break;
        }
    }
}

async fn wait_for_frame(target: Option<tokio::time::Instant>) {
    match target {
        Some(target) => sleep_until(target).await,
        None => std::future::pending::<()>().await,
    }
}

async fn event_loop_inner(
    session: &mut TerminalSession,
    state: &mut AppState,
    theme: &Theme,
    events: &mut ClientEventStream,
    term_events: &mut TermEventStream,
    effect_tx: &mpsc::UnboundedSender<(Effect, String)>,
    mut rpc_rx: mpsc::UnboundedReceiver<RpcOutcome>,
) -> Result<(), TuiError> {
    let start = Instant::now();
    let mut coalescer = FrameCoalescer::new(FRAME_INTERVAL);
    coalescer.request_immediate(Duration::ZERO);
    let mut ticker = interval_at(tokio::time::Instant::now() + TICK_INTERVAL, TICK_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending_switches = 0usize;
    let mut buffered_events: VecDeque<SessionEventParams> = VecDeque::new();
    let mut disconnected = false;

    loop {
        let frame_target = coalescer.next_deadline().map(|deadline| {
            let remaining = deadline.saturating_sub(start.elapsed());
            tokio::time::Instant::now() + remaining
        });

        tokio::select! {
            term = term_events.next() => {
                match term {
                    Some(Ok(event)) => {
                        if let Some(input) = convert_event(event) {
                            let effects = state.handle_term(input);
                            dispatch_effects(
                                effects,
                                state,
                                session,
                                effect_tx,
                                &mut pending_switches,
                                &mut coalescer,
                                start,
                            )?;
                            coalescer.request_immediate(start.elapsed());
                        }
                    }
                    Some(Err(_)) | None => break Ok(()),
                }
            }
            event = events.recv() => {
                match event {
                    Some(ClientEvent::Session(params)) if pending_switches > 0 => {
                        buffered_events.push_back(params);
                    }
                    Some(ClientEvent::Disconnected(detail)) => {
                        let effects = state.handle_client_event(ClientEvent::Disconnected(detail));
                        dispatch_effects(
                            effects,
                            state,
                            session,
                            effect_tx,
                            &mut pending_switches,
                            &mut coalescer,
                            start,
                        )?;
                        disconnected = true;
                        coalescer.request_immediate(start.elapsed());
                    }
                    None => {
                        let effects = state.handle_client_event(ClientEvent::Disconnected(None));
                        dispatch_effects(
                            effects,
                            state,
                            session,
                            effect_tx,
                            &mut pending_switches,
                            &mut coalescer,
                            start,
                        )?;
                        disconnected = true;
                        coalescer.request_immediate(start.elapsed());
                    }
                    Some(other) => {
                        let effects = state.handle_client_event(other);
                        dispatch_effects(
                            effects,
                            state,
                            session,
                            effect_tx,
                            &mut pending_switches,
                            &mut coalescer,
                            start,
                        )?;
                        coalescer.request(start.elapsed());
                    }
                }
            }
            outcome = rpc_rx.recv() => {
                match outcome {
                    Some(outcome) => {
                        let was_switch = matches!(
                            &outcome,
                            RpcOutcome::Opened(_) | RpcOutcome::Reloaded(_)
                        );
                        let mut effects = state.apply_rpc(outcome);
                        if was_switch {
                            pending_switches = pending_switches.saturating_sub(1);
                            while let Some(params) = buffered_events.pop_front() {
                                effects.extend(state.handle_session_event(&params));
                            }
                        }
                        dispatch_effects(
                            effects,
                            state,
                            session,
                            effect_tx,
                            &mut pending_switches,
                            &mut coalescer,
                            start,
                        )?;
                        coalescer.request(start.elapsed());
                    }
                    None => break Err(TuiError::terminal("effect worker stopped")),
                }
            }
            _ = wait_for_frame(frame_target) => {}
            _ = ticker.tick() => {
                state.handle_tick();
                if state.activity.is_busy() {
                    coalescer.request(start.elapsed());
                }
            }
        }

        if coalescer.take_due(start.elapsed()) {
            session.draw_state(state, theme)?;
        }
        emit_notifications(state, session)?;
        if disconnected {
            break Err(TuiError::Client(ClientError::Disconnected));
        }
        if state.quit {
            break Ok(());
        }
    }
}

/// Emit queued notifications between frames through the serialized output
/// arbiter. Must run outside `TerminalSession::draw` so control sequences are
/// never written inside synchronized frames.
fn emit_notifications(state: &mut AppState, session: &mut TerminalSession) -> Result<(), TuiError> {
    for notification in state.take_notifications() {
        session.notify(&notification.title, &notification.body)?;
    }
    Ok(())
}

fn send_effect(
    effect_tx: &mpsc::UnboundedSender<(Effect, String)>,
    effect: Effect,
    session_id: &str,
) -> Result<(), TuiError> {
    effect_tx
        .send((effect, session_id.to_string()))
        .map_err(|_| TuiError::terminal("effect worker stopped"))
}

fn dispatch_effects(
    effects: Vec<Effect>,
    state: &mut AppState,
    session: &mut TerminalSession,
    effect_tx: &mpsc::UnboundedSender<(Effect, String)>,
    pending_switches: &mut usize,
    coalescer: &mut FrameCoalescer,
    start: Instant,
) -> Result<(), TuiError> {
    for effect in effects {
        match effect {
            Effect::Quit => state.quit = true,
            Effect::SetTerminalMode(mode) => {
                if !state.modals.is_empty()
                    || state.running
                    || state.transcript.has_unfinalized_cells()
                {
                    state.status_hint = Some(
                        "cannot switch display mode during a dialog or active turn".to_string(),
                    );
                    coalescer.request_immediate(start.elapsed());
                    continue;
                }
                match session.set_mode(mode) {
                    Ok(()) => {
                        state.terminal_mode = session.mode();
                        state.status_hint = None;
                    }
                    Err(error) => {
                        state.status_hint = Some(format!("failed to switch display mode: {error}"));
                    }
                }
                coalescer.request_immediate(start.elapsed());
            }
            Effect::Suspend => {
                session.suspend()?;
                let (width, height) = session.size()?;
                state.set_viewport(width as usize, height as usize);
                coalescer.request_immediate(start.elapsed());
            }
            Effect::OpenSession { target } => {
                *pending_switches = pending_switches.saturating_add(1);
                send_effect(effect_tx, Effect::OpenSession { target }, &state.session_id)?;
            }
            Effect::ReloadTranscript => {
                *pending_switches = pending_switches.saturating_add(1);
                send_effect(effect_tx, Effect::ReloadTranscript, &state.session_id)?;
            }
            other => send_effect(effect_tx, other, &state.session_id)?,
        }
    }
    Ok(())
}
