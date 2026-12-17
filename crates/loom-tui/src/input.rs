//! Terminal input conversion and the default keymap.

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

/// A key press reduced to the code and modifiers the UI cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyStroke {
    /// The key that was pressed.
    pub code: KeyCode,
    /// Modifier keys held with the key.
    pub modifiers: KeyModifiers,
}

/// Alias matching the terminal-facing naming used by the app layer.
pub type TermKey = KeyStroke;

impl KeyStroke {
    /// Create a key stroke from a key code and modifiers.
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    /// Create an unmodified character key stroke.
    pub const fn char(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::NONE)
    }

    /// Create a Ctrl+character key stroke.
    pub const fn ctrl(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    /// Create an Alt+character key stroke.
    pub const fn alt(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::ALT)
    }

    /// Whether the key is a character key.
    pub fn is_char(&self) -> bool {
        matches!(self.code, KeyCode::Char(_))
    }

    /// Whether Ctrl is held.
    pub fn is_ctrl(&self) -> bool {
        self.modifiers.contains(KeyModifiers::CONTROL)
    }
}

/// Input normalized from terminal events before reaching the app state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermInput {
    /// A key press or key repeat.
    Key(KeyStroke),
    /// Text delivered through bracketed paste.
    Paste(String),
    /// Terminal size change in columns and rows.
    Resize {
        /// New terminal width in columns.
        width: u16,
        /// New terminal height in rows.
        height: u16,
    },
    /// Terminal window gained focus.
    FocusGained,
    /// Terminal window lost focus.
    FocusLost,
}

/// Convert a crossterm event into a terminal input.
///
/// Key releases are ignored, key repeats are treated as presses, and mouse
/// events are not consumed by the keyboard-driven UI.
pub fn convert_event(event: Event) -> Option<TermInput> {
    match event {
        Event::Key(key) => match key.kind {
            KeyEventKind::Press | KeyEventKind::Repeat => {
                Some(TermInput::Key(KeyStroke::new(key.code, key.modifiers)))
            }
            KeyEventKind::Release => None,
        },
        Event::Paste(text) => Some(TermInput::Paste(text)),
        Event::Resize(width, height) => Some(TermInput::Resize { width, height }),
        Event::FocusGained => Some(TermInput::FocusGained),
        Event::FocusLost => Some(TermInput::FocusLost),
        Event::Mouse(_) => None,
    }
}

/// Semantic action bound to a key by the default keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAction {
    /// Submit the current composer content.
    Submit,
    /// Queue a follow-up message while an agent turn is active.
    FollowUp,
    /// Cancel the active turn or close the current overlay.
    Cancel,
    /// Clear composer input, or quit when the composer is empty.
    ClearOrQuit,
    /// Quit the application.
    Quit,
    /// Scroll the transcript up.
    ScrollUp,
    /// Scroll the transcript down.
    ScrollDown,
    /// Scroll to the top of the transcript.
    ScrollTop,
    /// Scroll to the bottom of the transcript.
    ScrollBottom,
    /// Recall the previous composer history entry.
    HistoryPrev,
    /// Recall the next composer history entry.
    HistoryNext,
    /// Complete the current token or path.
    Complete,
    /// Toggle the tool output visibility.
    ToggleTools,
    /// Toggle the thinking block visibility.
    ToggleThinking,
    /// Show keybinding help.
    Help,
    /// Suspend the TUI and hand control back to the shell.
    Suspend,
}

/// Map a key stroke to its default semantic action.
///
/// Context-sensitive keys (Home/End, Up/Down, Enter) are still mapped here so
/// the app layer can decide whether the composer or the transcript consumes
/// them. Plain `?` help is handled by the app layer and is not mapped.
pub fn default_action(key: KeyStroke) -> Option<KeyAction> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Enter if alt => Some(KeyAction::FollowUp),
        KeyCode::Enter => Some(KeyAction::Submit),
        KeyCode::Esc => Some(KeyAction::Cancel),
        KeyCode::Char(ch) if ctrl => match ch.to_ascii_lowercase() {
            'c' => Some(KeyAction::ClearOrQuit),
            'd' => Some(KeyAction::Quit),
            'o' => Some(KeyAction::ToggleTools),
            't' => Some(KeyAction::ToggleThinking),
            'z' => Some(KeyAction::Suspend),
            '?' | '/' => Some(KeyAction::Help),
            _ => None,
        },
        KeyCode::PageUp => Some(KeyAction::ScrollUp),
        KeyCode::PageDown => Some(KeyAction::ScrollDown),
        KeyCode::Home => Some(KeyAction::ScrollTop),
        KeyCode::End => Some(KeyAction::ScrollBottom),
        KeyCode::Up => Some(KeyAction::HistoryPrev),
        KeyCode::Down => Some(KeyAction::HistoryNext),
        KeyCode::Tab => Some(KeyAction::Complete),
        KeyCode::F(1) => Some(KeyAction::Help),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key_event(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
    }

    #[test]
    fn keystroke_helpers() {
        assert_eq!(
            KeyStroke::char('a'),
            KeyStroke::new(KeyCode::Char('a'), KeyModifiers::NONE)
        );
        assert_eq!(
            KeyStroke::ctrl('c'),
            KeyStroke::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        );
        assert_eq!(
            KeyStroke::alt('x'),
            KeyStroke::new(KeyCode::Char('x'), KeyModifiers::ALT)
        );
        assert!(KeyStroke::char('a').is_char());
        assert!(!KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE).is_char());
        assert!(KeyStroke::ctrl('d').is_ctrl());
        assert!(!KeyStroke::char('d').is_ctrl());
    }

    #[test]
    fn converts_key_press_and_repeat_but_ignores_release() {
        let press = key_event(KeyCode::Char('a'), KeyModifiers::NONE, KeyEventKind::Press);
        assert_eq!(
            convert_event(press),
            Some(TermInput::Key(KeyStroke::char('a')))
        );

        let repeat = key_event(
            KeyCode::Char('a'),
            KeyModifiers::SHIFT,
            KeyEventKind::Repeat,
        );
        assert_eq!(
            convert_event(repeat),
            Some(TermInput::Key(KeyStroke::new(
                KeyCode::Char('a'),
                KeyModifiers::SHIFT
            )))
        );

        let release = key_event(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert_eq!(convert_event(release), None);
    }

    #[test]
    fn converts_paste_resize_focus_and_ignores_mouse() {
        assert_eq!(
            convert_event(Event::Paste("hello".into())),
            Some(TermInput::Paste("hello".into()))
        );
        assert_eq!(
            convert_event(Event::Resize(80, 24)),
            Some(TermInput::Resize {
                width: 80,
                height: 24
            })
        );
        assert_eq!(
            convert_event(Event::FocusGained),
            Some(TermInput::FocusGained)
        );
        assert_eq!(convert_event(Event::FocusLost), Some(TermInput::FocusLost));

        let mouse = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(convert_event(mouse), None);
    }

    #[test]
    fn default_keymap() {
        let enter = KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(default_action(enter), Some(KeyAction::Submit));
        let alt_enter = KeyStroke::new(KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(default_action(alt_enter), Some(KeyAction::FollowUp));
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(KeyAction::Cancel)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('c')),
            Some(KeyAction::ClearOrQuit)
        );
        assert_eq!(default_action(KeyStroke::ctrl('d')), Some(KeyAction::Quit));
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::PageUp, KeyModifiers::NONE)),
            Some(KeyAction::ScrollUp)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::PageDown, KeyModifiers::NONE)),
            Some(KeyAction::ScrollDown)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Home, KeyModifiers::NONE)),
            Some(KeyAction::ScrollTop)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::End, KeyModifiers::NONE)),
            Some(KeyAction::ScrollBottom)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Up, KeyModifiers::NONE)),
            Some(KeyAction::HistoryPrev)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Down, KeyModifiers::NONE)),
            Some(KeyAction::HistoryNext)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE)),
            Some(KeyAction::Complete)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('o')),
            Some(KeyAction::ToggleTools)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('t')),
            Some(KeyAction::ToggleThinking)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('z')),
            Some(KeyAction::Suspend)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::F(1), KeyModifiers::NONE)),
            Some(KeyAction::Help)
        );
        assert_eq!(default_action(KeyStroke::ctrl('?')), Some(KeyAction::Help));
    }

    #[test]
    fn non_matching_keys_are_unmapped() {
        assert_eq!(default_action(KeyStroke::char('?')), None);
        assert_eq!(default_action(KeyStroke::char('a')), None);
        assert_eq!(default_action(KeyStroke::ctrl('x')), None);
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Backspace, KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::F(2), KeyModifiers::NONE)),
            None
        );
    }
}
