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
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval_at, sleep_until};

use crate::app::{AppState, Effect, OpenedSession, RpcOutcome, SessionTarget};
use crate::error::TuiError;
use crate::frame::FrameCoalescer;
use crate::input::convert_event;
use crate::keymap::{KeyMap, default_keymap};
use crate::mouse::{MouseSettings, resolve_mouse};
use crate::notify::{NotificationSettings, resolve_notifications};
use crate::term::{
    CapabilityProfile, ControlOutcome, EmittedControl, RejectReason, TerminalMode, TerminalSession,
};
use crate::theme::{Theme, ThemeMode, resolve_theme};
use crate::vim::VimSettings;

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
    /// Resolved keymap applied to application state before the event loop.
    pub keymap: KeyMap,
    /// Resolved composer Vim modal settings (`[ui] vim` / `vim_escape`).
    pub vim: VimSettings,
    /// Mouse capture and copy-on-select settings (`[ui] mouse` / `copy_on_select`).
    pub mouse: MouseSettings,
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
            keymap: default_keymap(),
            vim: VimSettings::default(),
            mouse: MouseSettings::default(),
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

    /// Set the resolved keymap applied before the event loop starts.
    pub fn with_keymap(mut self, keymap: KeyMap) -> Self {
        self.keymap = keymap;
        self
    }

    /// Set resolved composer Vim modal editing settings.
    pub fn with_vim(mut self, vim: VimSettings) -> Self {
        self.vim = vim;
        self
    }

    /// Set resolved mouse capture and copy-on-select settings.
    pub fn with_mouse(mut self, mouse: MouseSettings) -> Self {
        self.mouse = mouse;
        self
    }
}

/// Apply run options to freshly built application state before input dispatch.
pub(crate) fn apply_run_options(state: &mut AppState, options: &RunOptions) {
    state.set_keymap(options.keymap.clone());
    state.set_vim_settings(options.vim.clone());
    state.set_mouse_settings(options.mouse);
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
    apply_run_options(&mut state, &options);
    if let Some(model) = options.model_override.as_deref()
        && model_override_needed(state.info.model.as_deref(), model)
    {
        client.session_set_model(&session_id, model).await?;
    }

    let profile = CapabilityProfile::detect();
    let resolved = resolve_notifications(&options.notifications, &profile);
    let resolved_mouse = resolve_mouse(&options.mouse, &resolved.profile);
    let mode = resolved_mouse.profile.preferred_mode(options.terminal_mode);
    state.set_notification_settings(options.notifications);
    state.set_mouse_settings(resolved_mouse.settings);
    state.notify_pending_interactions();
    let mut session = TerminalSession::enter_with_profile(mode, resolved_mouse.profile)?;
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
    let search_rpc_tx = rpc_tx.clone();
    let mut worker = tokio::spawn(async move {
        effect_worker(worker_client, effect_rx, rpc_tx).await;
    });

    let result = event_loop_inner(EventLoopInputs {
        session,
        state,
        theme,
        events,
        term_events,
        effect_tx: &effect_tx,
        rpc_rx,
        client,
        search_rpc_tx: &search_rpc_tx,
    })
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

struct EventLoopInputs<'a> {
    session: &'a mut TerminalSession,
    state: &'a mut AppState,
    theme: &'a Theme,
    events: &'a mut ClientEventStream,
    term_events: &'a mut TermEventStream,
    effect_tx: &'a mpsc::UnboundedSender<(Effect, String)>,
    rpc_rx: mpsc::UnboundedReceiver<RpcOutcome>,
    client: &'a AppClient,
    search_rpc_tx: &'a mpsc::UnboundedSender<RpcOutcome>,
}

struct LoopShared<'a> {
    effect_tx: &'a mpsc::UnboundedSender<(Effect, String)>,
    client: &'a AppClient,
    rpc_tx: &'a mpsc::UnboundedSender<RpcOutcome>,
    search_tasks: JoinSet<()>,
    pending_switches: usize,
    coalescer: FrameCoalescer,
    copy_requests: VecDeque<String>,
    start: Instant,
}

async fn event_loop_inner(inputs: EventLoopInputs<'_>) -> Result<(), TuiError> {
    let EventLoopInputs {
        session,
        state,
        theme,
        events,
        term_events,
        effect_tx,
        mut rpc_rx,
        client,
        search_rpc_tx,
    } = inputs;
    let mut shared = LoopShared {
        effect_tx,
        client,
        rpc_tx: search_rpc_tx,
        search_tasks: JoinSet::new(),
        pending_switches: 0,
        coalescer: FrameCoalescer::new(FRAME_INTERVAL),
        copy_requests: VecDeque::new(),
        start: Instant::now(),
    };
    shared.coalescer.request_immediate(Duration::ZERO);
    let mut ticker = interval_at(tokio::time::Instant::now() + TICK_INTERVAL, TICK_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut buffered_events: VecDeque<SessionEventParams> = VecDeque::new();
    let mut disconnected = false;

    let result: Result<(), TuiError> = async {
        loop {
            let frame_target = shared.coalescer.next_deadline().map(|deadline| {
                let remaining = deadline.saturating_sub(shared.start.elapsed());
                tokio::time::Instant::now() + remaining
            });

            tokio::select! {
                term = term_events.next() => {
                    match term {
                        Some(Ok(event)) => {
                            if let Some(input) = convert_event(event) {
                                let effects = state.handle_term(input);
                                dispatch_effects(effects, state, session, &mut shared)?;
                                shared.coalescer.request_immediate(shared.start.elapsed());
                            }
                        }
                        Some(Err(_)) | None => break Ok(()),
                    }
                }
                event = events.recv() => {
                    match event {
                        Some(ClientEvent::Session(params)) if shared.pending_switches > 0 => {
                            buffered_events.push_back(params);
                        }
                        Some(ClientEvent::Disconnected(detail)) => {
                            let effects =
                                state.handle_client_event(ClientEvent::Disconnected(detail));
                            dispatch_effects(effects, state, session, &mut shared)?;
                            disconnected = true;
                            shared.coalescer.request_immediate(shared.start.elapsed());
                        }
                        None => {
                            let effects =
                                state.handle_client_event(ClientEvent::Disconnected(None));
                            dispatch_effects(effects, state, session, &mut shared)?;
                            disconnected = true;
                            shared.coalescer.request_immediate(shared.start.elapsed());
                        }
                        Some(other) => {
                            let effects = state.handle_client_event(other);
                            dispatch_effects(effects, state, session, &mut shared)?;
                            shared.coalescer.request(shared.start.elapsed());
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
                                shared.pending_switches =
                                    shared.pending_switches.saturating_sub(1);
                                while let Some(params) = buffered_events.pop_front() {
                                    effects.extend(state.handle_session_event(&params));
                                }
                            }
                            dispatch_effects(effects, state, session, &mut shared)?;
                            shared.coalescer.request(shared.start.elapsed());
                        }
                        None => break Err(TuiError::terminal("effect worker stopped")),
                    }
                }
                Some(_) = shared.search_tasks.join_next(), if !shared.search_tasks.is_empty() => {}
                _ = wait_for_frame(frame_target) => {}
                _ = ticker.tick() => {
                    let effects = state.handle_tick();
                    let search_due = !effects.is_empty();
                    dispatch_effects(effects, state, session, &mut shared)?;
                    if state.activity.is_busy() || search_due {
                        shared.coalescer.request(shared.start.elapsed());
                    }
                }
            }

            if shared.coalescer.take_due(shared.start.elapsed()) {
                session.draw_state(state, theme)?;
            }
            emit_notifications(state, session)?;
            let elapsed = shared.start.elapsed();
            flush_copy_requests(
                state,
                session,
                &mut shared.copy_requests,
                &mut shared.coalescer,
                elapsed,
            )?;
            if disconnected {
                break Err(TuiError::Client(ClientError::Disconnected));
            }
            if state.quit {
                break Ok(());
            }
        }
    }
    .await;
    shared.search_tasks.abort_all();
    while shared.search_tasks.join_next().await.is_some() {}
    result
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

/// Drain queued clipboard copy requests between frames through the serialized
/// output arbiter and surface a status hint for the outcome without writing a
/// transcript notice.
fn flush_copy_requests(
    state: &mut AppState,
    session: &mut TerminalSession,
    requests: &mut VecDeque<String>,
    coalescer: &mut FrameCoalescer,
    elapsed: Duration,
) -> Result<(), TuiError> {
    drain_copy_requests(state, requests, coalescer, elapsed, |text| {
        session.copy_to_clipboard(text)
    })
}

fn drain_copy_requests(
    state: &mut AppState,
    requests: &mut VecDeque<String>,
    coalescer: &mut FrameCoalescer,
    elapsed: Duration,
    mut copy: impl FnMut(&str) -> Result<ControlOutcome, TuiError>,
) -> Result<(), TuiError> {
    while let Some(text) = requests.pop_front() {
        let outcome = copy(&text)?;
        state.status_hint = Some(copy_status_hint(outcome).to_string());
        coalescer.request_immediate(elapsed);
    }
    Ok(())
}

fn copy_status_hint(outcome: ControlOutcome) -> &'static str {
    match outcome {
        ControlOutcome::Emitted(EmittedControl::ClipboardOsc52) => "copied to clipboard",
        ControlOutcome::Unsupported(_) => "clipboard copy is not supported by this terminal",
        ControlOutcome::Rejected(RejectReason::TooLarge { .. }) => "selection is too large to copy",
        ControlOutcome::Rejected(RejectReason::Empty) => "nothing to copy",
        ControlOutcome::Emitted(_) => "copied to clipboard",
        ControlOutcome::Rejected(_) => "clipboard copy failed",
    }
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
    shared: &mut LoopShared<'_>,
) -> Result<(), TuiError> {
    let start = shared.start;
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
                    shared.coalescer.request_immediate(start.elapsed());
                    continue;
                }
                match session.set_mode(mode) {
                    Ok(()) => {
                        state.terminal_mode = session.mode();
                        state.clear_selection();
                        state.status_hint = None;
                    }
                    Err(error) => {
                        state.status_hint = Some(format!("failed to switch display mode: {error}"));
                    }
                }
                shared.coalescer.request_immediate(start.elapsed());
            }
            Effect::Suspend => {
                session.suspend()?;
                let (width, height) = session.size()?;
                state.set_viewport(width as usize, height as usize);
                shared.coalescer.request_immediate(start.elapsed());
            }
            Effect::OpenExternalEditor => {
                let initial = state.composer.expanded_text();
                session.restore()?;
                let outcome = crate::external_editor::edit_text_from_env(&initial);
                let reentered = session.reenter();
                let size = session.size();
                if let Ok((width, height)) = &size {
                    state.set_viewport(*width as usize, *height as usize);
                }
                reentered?;
                size?;
                let result = outcome.map_err(|error| format!("external editor: {error}"));
                let effects = state.apply_external_editor_result(result);
                if !effects.is_empty() {
                    dispatch_effects(effects, state, session, shared)?;
                }
                shared.coalescer.request_immediate(start.elapsed());
            }
            Effect::OpenSession { target } => {
                shared.pending_switches = shared.pending_switches.saturating_add(1);
                send_effect(
                    shared.effect_tx,
                    Effect::OpenSession { target },
                    &state.session_id,
                )?;
            }
            Effect::ReloadTranscript => {
                shared.pending_switches = shared.pending_switches.saturating_add(1);
                send_effect(
                    shared.effect_tx,
                    Effect::ReloadTranscript,
                    &state.session_id,
                )?;
            }
            Effect::FileSearch { .. } | Effect::FileSearchCancel { .. } => {
                let client = shared.client;
                let rpc_tx = shared.rpc_tx;
                spawn_file_search_effect(effect, client, rpc_tx, &mut shared.search_tasks);
            }
            Effect::CopySelection(text) => {
                shared.copy_requests.push_back(text);
                shared.coalescer.request_immediate(start.elapsed());
            }
            other => send_effect(shared.effect_tx, other, &state.session_id)?,
        }
    }
    Ok(())
}

/// Spawn a file-search or cancel effect concurrently so cancels never queue
/// behind an in-flight search on the sequential mutation worker.
fn spawn_file_search_effect(
    effect: Effect,
    client: &AppClient,
    rpc_tx: &mpsc::UnboundedSender<RpcOutcome>,
    search_tasks: &mut JoinSet<()>,
) {
    match effect {
        Effect::FileSearch { search_id, query } => {
            let client = client.clone();
            let tx = rpc_tx.clone();
            search_tasks.spawn(async move {
                let result = client.files_search(&search_id, &query, None).await;
                let _ = tx.send(RpcOutcome::FileSearch {
                    search_id,
                    query,
                    result,
                });
            });
        }
        Effect::FileSearchCancel { search_id } => {
            let client = client.clone();
            let tx = rpc_tx.clone();
            search_tasks.spawn(async move {
                let result = client.files_search_cancel(&search_id).await;
                let _ = tx.send(RpcOutcome::FileSearchCancelled { search_id, result });
            });
        }
        _ => {}
    }
}
