//! Terminal lifecycle management built on ratatui and crossterm.

use std::io::Write;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor;
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;

use crate::error::TuiError;

/// Begin synchronized output sequence (DEC mode 2026).
pub const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
/// End synchronized output sequence (DEC mode 2026).
pub const SYNC_END: &[u8] = b"\x1b[?2026l";

static PANIC_HOOK: Once = Once::new();
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Run `draw` between synchronized-output markers on `writer`.
///
/// The end marker is always written, even when `draw` returns an error, so a
/// failed frame cannot leave the terminal in synchronized-update mode. Errors
/// writing the markers themselves are ignored because the framed draw reports
/// its own output failures.
pub fn synchronized_frame<W: Write, E>(
    writer: &mut W,
    draw: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    struct SyncEnd<'a, W: Write> {
        writer: &'a mut W,
    }

    impl<W: Write> Drop for SyncEnd<'_, W> {
        fn drop(&mut self) {
            let _ = self.writer.write_all(SYNC_END);
            let _ = self.writer.flush();
        }
    }

    let _ = writer.write_all(SYNC_BEGIN);
    let _ = writer.flush();
    let guard = SyncEnd { writer };
    let result = draw();
    drop(guard);
    result
}

/// Tracks whether the alternate screen and raw mode are currently enabled.
#[derive(Debug, Default)]
struct ActiveFlag {
    active: bool,
}

impl ActiveFlag {
    fn is_active(&self) -> bool {
        self.active
    }

    fn activate(&mut self) -> bool {
        let changed = !self.active;
        self.active = true;
        changed
    }

    fn deactivate(&mut self) -> bool {
        let changed = self.active;
        self.active = false;
        changed
    }
}

fn restore_terminal_io() -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    let mut first_error: Option<std::io::Error> = None;
    let mut record = |result: std::io::Result<()>| {
        if let Err(error) = result
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    };
    record(execute!(stdout, DisableBracketedPaste));
    record(execute!(stdout, LeaveAlternateScreen));
    record(disable_raw_mode());
    record(execute!(stdout, cursor::Show));
    record(stdout.flush());
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
                let _ = restore_terminal_io();
            }
            previous(info);
        }));
    });
}

/// An entered full-screen terminal session.
///
/// Enables raw mode, the alternate screen, and bracketed paste without mouse
/// capture. Dropping the session restores the terminal best-effort. Panics
/// restore the terminal through a chained panic hook installed once.
pub struct TerminalSession {
    terminal: ratatui::Terminal<CrosstermBackend<std::io::Stdout>>,
    state: ActiveFlag,
}

impl TerminalSession {
    /// Enter raw mode, alternate screen, and bracketed paste.
    pub fn enter() -> Result<Self, TuiError> {
        let _span = tracing::debug_span!("tui.enter").entered();
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        if let Err(error) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
        let backend = CrosstermBackend::new(std::io::stdout());
        let terminal = match ratatui::Terminal::new(backend) {
            Ok(terminal) => terminal,
            Err(error) => {
                let _ = restore_terminal_io();
                return Err(error.into());
            }
        };
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        Ok(Self {
            terminal,
            state: ActiveFlag { active: true },
        })
    }

    /// Draw one frame inside synchronized output markers.
    pub fn draw<F>(&mut self, draw: F) -> Result<(), TuiError>
    where
        F: FnOnce(&mut ratatui::Frame<'_>),
    {
        let _span = tracing::debug_span!("tui.draw").entered();
        let mut stdout = std::io::stdout();
        let terminal = &mut self.terminal;
        synchronized_frame(&mut stdout, || {
            terminal.draw(draw).map(|_| ()).map_err(TuiError::from)
        })
    }

    /// Current terminal size in columns and rows.
    pub fn size(&self) -> Result<(u16, u16), TuiError> {
        let size = self.terminal.size()?;
        Ok((size.width, size.height))
    }

    /// Leave the alternate screen and raw mode.
    ///
    /// Idempotent: restoring an already-restored session is a no-op.
    pub fn restore(&mut self) -> Result<(), TuiError> {
        if !self.state.is_active() {
            return Ok(());
        }
        let _span = tracing::debug_span!("tui.restore").entered();
        restore_terminal_io()?;
        self.state.deactivate();
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Re-enter the alternate screen and raw mode after a restore.
    ///
    /// Idempotent: re-entering an active session is a no-op. Clears the
    /// ratatui terminal so stale cells from before the handoff are redrawn.
    pub fn reenter(&mut self) -> Result<(), TuiError> {
        if self.state.is_active() {
            return Ok(());
        }
        let _span = tracing::debug_span!("tui.reenter").entered();
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        if let Err(error) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
        if let Err(error) = self.terminal.clear() {
            let _ = restore_terminal_io();
            return Err(error.into());
        }
        self.state.activate();
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Suspend the process with `SIGTSTP`, restoring the terminal first.
    ///
    /// After the process resumes, the terminal is re-entered.
    #[cfg(unix)]
    pub fn suspend(&mut self) -> Result<(), TuiError> {
        let _span = tracing::debug_span!("tui.suspend").entered();
        self.restore()?;
        let raised = unsafe { libc::raise(libc::SIGTSTP) };
        let reentered = self.reenter();
        if raised != 0 {
            let error = std::io::Error::last_os_error();
            reentered?;
            return Err(TuiError::terminal(format!(
                "failed to raise SIGTSTP: {error}"
            )));
        }
        reentered
    }

    /// Suspend is a no-op on non-Unix platforms.
    #[cfg(not(unix))]
    pub fn suspend(&mut self) -> Result<(), TuiError> {
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if self.state.is_active() {
            let _ = self.restore();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synchronized_frame_writes_markers_on_success() {
        let mut writer = Vec::new();
        let result: Result<(), &str> = synchronized_frame(&mut writer, || Ok(()));
        assert_eq!(result, Ok(()));
        let mut expected = Vec::new();
        expected.extend_from_slice(SYNC_BEGIN);
        expected.extend_from_slice(SYNC_END);
        assert_eq!(writer, expected);
    }

    #[test]
    fn synchronized_frame_writes_end_marker_on_error() {
        let mut writer = Vec::new();
        let result: Result<(), &str> = synchronized_frame(&mut writer, || Err("draw failed"));
        assert_eq!(result, Err("draw failed"));
        let mut expected = Vec::new();
        expected.extend_from_slice(SYNC_BEGIN);
        expected.extend_from_slice(SYNC_END);
        assert_eq!(writer, expected);
    }

    #[test]
    fn active_flag_transitions_are_idempotent() {
        let mut flag = ActiveFlag::default();
        assert!(!flag.is_active());
        assert!(!flag.deactivate());
        assert!(flag.activate());
        assert!(!flag.activate());
        assert!(flag.is_active());
        assert!(flag.deactivate());
        assert!(!flag.deactivate());
        assert!(!flag.is_active());
    }
}
