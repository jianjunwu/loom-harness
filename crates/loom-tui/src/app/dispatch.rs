//! Context-aware key dispatch.
//!
//! Contexts run in fixed precedence order: modal capture, palette completion,
//! then the main composer/transcript/global resolution. A handler that declines
//! (`DispatchOutcome::Declined`) must return before mutating state so the next
//! context sees an unchanged application state.

use crate::action::Action;
use crate::input::{DEFAULT_LOOKUP_CONTEXTS, KeyStroke};
use crate::keymap::Context;

use super::effects::Effect;
use super::modal_keys::ModalKeyOutcome;
use super::state::AppState;

/// Result of offering one key press to a context handler.
pub(crate) enum DispatchOutcome {
    /// The context consumed the key.
    Handled(Vec<Effect>),
    /// The context did not consume the key and left all state untouched.
    Declined,
}

impl AppState {
    pub(super) fn handle_key(&mut self, key: KeyStroke) -> Vec<Effect> {
        let clears_or_quits =
            self.keymap.resolve(&DEFAULT_LOOKUP_CONTEXTS, key) == Some(Action::ClearOrQuit);
        if !clears_or_quits {
            self.quit_armed = false;
            self.status_hint = None;
        }
        match self.dispatch_key(key) {
            DispatchOutcome::Handled(effects) => effects,
            DispatchOutcome::Declined => Vec::new(),
        }
    }

    fn dispatch_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        let handlers: [fn(&mut AppState, KeyStroke) -> DispatchOutcome; 3] = [
            Self::dispatch_modal_key,
            Self::dispatch_palette_key,
            Self::dispatch_main_key,
        ];
        for handler in handlers {
            if let DispatchOutcome::Handled(effects) = handler(self, key) {
                return DispatchOutcome::Handled(effects);
            }
        }
        DispatchOutcome::Declined
    }

    fn dispatch_modal_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if self.modals.is_empty() {
            return DispatchOutcome::Declined;
        }
        let action = self.keymap.resolve(&[Context::Modal], key);
        let width = self.composer_width();
        let outcome = {
            let Some(modal) = self.modals.top_mut() else {
                return DispatchOutcome::Declined;
            };
            modal.handle_key(key, action, width)
        };
        match outcome {
            ModalKeyOutcome::None => DispatchOutcome::Handled(Vec::new()),
            ModalKeyOutcome::Effect(effect) => DispatchOutcome::Handled(vec![effect]),
            ModalKeyOutcome::Close => {
                self.modals.pop();
                DispatchOutcome::Handled(Vec::new())
            }
            ModalKeyOutcome::CloseWith(effect) => {
                self.modals.pop();
                DispatchOutcome::Handled(vec![effect])
            }
        }
    }

    fn dispatch_palette_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !(self.palette.is_active() && !self.palette.matches().is_empty()) {
            return DispatchOutcome::Declined;
        }
        match self.keymap.resolve(&[Context::Palette], key) {
            Some(Action::PalettePrev) => {
                self.palette.move_selection(-1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteNext) => {
                self.palette.move_selection(1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteAccept) => {
                self.complete_palette();
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteDismiss) => {
                self.palette.reset();
                DispatchOutcome::Handled(Vec::new())
            }
            _ => DispatchOutcome::Declined,
        }
    }

    fn dispatch_main_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        match self.keymap.resolve(&DEFAULT_LOOKUP_CONTEXTS, key) {
            Some(action) => DispatchOutcome::Handled(self.perform_action(action, key)),
            None => {
                if self.delegate_edit(key) {
                    DispatchOutcome::Handled(Vec::new())
                } else {
                    DispatchOutcome::Declined
                }
            }
        }
    }

    fn perform_action(&mut self, action: Action, key: KeyStroke) -> Vec<Effect> {
        match action {
            Action::Quit => {
                self.quit = true;
                vec![Effect::Quit]
            }
            Action::ClearOrQuit => self.handle_ctrl_c(),
            Action::ToggleTools => {
                self.options.tools_expanded = !self.options.tools_expanded;
                Vec::new()
            }
            Action::ToggleThinking => {
                self.options.thinking_visible = !self.options.thinking_visible;
                Vec::new()
            }
            Action::Help => {
                self.open_help();
                Vec::new()
            }
            Action::Cancel => {
                if self.running {
                    vec![Effect::Cancel]
                } else {
                    self.palette.reset();
                    Vec::new()
                }
            }
            Action::Submit => self.submit(false),
            Action::FollowUp => self.submit(true),
            Action::ScrollUp => {
                let rows = self.page_rows();
                self.transcript.scroll_up(rows);
                Vec::new()
            }
            Action::ScrollDown => {
                let rows = self.page_rows();
                self.transcript.scroll_down(rows);
                Vec::new()
            }
            Action::ScrollTop => {
                if self.composer.is_empty() {
                    self.transcript.scroll_top();
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Action::ScrollBottom => {
                if self.composer.is_empty() {
                    self.transcript.scroll_bottom();
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Action::HistoryPrev => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    if self.composer.history_prev() {
                        self.sync_palette();
                    }
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Action::HistoryNext => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    if self.composer.history_next() {
                        self.sync_palette();
                    }
                } else {
                    self.delegate_edit(key);
                }
                Vec::new()
            }
            Action::Complete => Vec::new(),
            Action::Suspend => {
                if self.composer.is_empty() {
                    vec![Effect::Suspend]
                } else {
                    self.delegate_edit(key);
                    Vec::new()
                }
            }
            // Context-specific palette and modal actions are consumed by their
            // own context handlers.
            _ => Vec::new(),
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

    pub(super) fn delegate_edit(&mut self, key: KeyStroke) -> bool {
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
}
