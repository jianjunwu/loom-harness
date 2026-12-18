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
        let mut effects = Vec::new();
        if !self.modals.is_empty() {
            effects.extend(self.file_search.reset());
        }
        let clears_or_quits =
            self.keymap.resolve(&DEFAULT_LOOKUP_CONTEXTS, key) == Some(Action::ClearOrQuit);
        if !clears_or_quits {
            self.quit_armed = false;
            self.status_hint = None;
        }
        match self.dispatch_key(key) {
            DispatchOutcome::Handled(mut handled) => {
                effects.append(&mut handled);
                effects
            }
            DispatchOutcome::Declined => effects,
        }
    }

    fn dispatch_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        let handlers: [fn(&mut AppState, KeyStroke) -> DispatchOutcome; 4] = [
            Self::dispatch_modal_key,
            Self::dispatch_palette_key,
            Self::dispatch_file_palette_key,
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
                if let Some(modal) = self.modals.pop() {
                    self.cleanup_closed_modal(&modal);
                }
                DispatchOutcome::Handled(Vec::new())
            }
            ModalKeyOutcome::CloseWith(effect) => {
                if let Some(modal) = self.modals.pop() {
                    self.cleanup_closed_modal(&modal);
                }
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

    fn dispatch_file_palette_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !self.file_search.is_open() {
            return DispatchOutcome::Declined;
        }
        match self.keymap.resolve(&[Context::Palette], key) {
            Some(Action::PaletteDismiss) => {
                let effects = self.file_search.dismiss();
                DispatchOutcome::Handled(effects)
            }
            Some(Action::PalettePrev) if !self.file_search.matches().is_empty() => {
                self.file_search.move_selection(-1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteNext) if !self.file_search.matches().is_empty() => {
                self.file_search.move_selection(1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteAccept) if !self.file_search.matches().is_empty() => {
                let effects = self.accept_file_search();
                DispatchOutcome::Handled(effects)
            }
            _ => DispatchOutcome::Declined,
        }
    }

    fn accept_file_search(&mut self) -> Vec<Effect> {
        let Some(path) = self
            .file_search
            .selected_match()
            .map(|found| found.path.clone())
        else {
            return Vec::new();
        };
        let Some(token) = self.file_search.token().cloned() else {
            return Vec::new();
        };
        let mention = crate::file_search::mention_text(&path);
        self.composer
            .replace_range(token.start, token.end, &mention);
        let effects = self.file_search.reset();
        self.sync_palette();
        effects
    }

    fn dispatch_main_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        match self.keymap.resolve(&DEFAULT_LOOKUP_CONTEXTS, key) {
            Some(action) => DispatchOutcome::Handled(self.perform_action(action, key)),
            None => {
                let (handled, effects) = self.delegate_edit(key);
                if handled {
                    DispatchOutcome::Handled(effects)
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
                let effects = self.file_search.reset();
                self.open_help();
                effects
            }
            Action::Cancel => {
                if self.running {
                    vec![Effect::Cancel]
                } else {
                    self.palette.reset();
                    self.file_search.reset()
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
                    Vec::new()
                } else {
                    self.delegate_edit(key).1
                }
            }
            Action::ScrollBottom => {
                if self.composer.is_empty() {
                    self.transcript.scroll_bottom();
                    Vec::new()
                } else {
                    self.delegate_edit(key).1
                }
            }
            Action::HistoryPrev => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    let mut effects = Vec::new();
                    if self.composer.history_prev() {
                        self.sync_palette();
                        effects.extend(self.sync_file_search());
                    }
                    effects
                } else {
                    self.delegate_edit(key).1
                }
            }
            Action::HistoryNext => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    let mut effects = Vec::new();
                    if self.composer.history_next() {
                        self.sync_palette();
                        effects.extend(self.sync_file_search());
                    }
                    effects
                } else {
                    self.delegate_edit(key).1
                }
            }
            Action::Complete => Vec::new(),
            Action::Suspend => {
                if self.composer.is_empty() {
                    vec![Effect::Suspend]
                } else {
                    self.delegate_edit(key).1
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
            return self.file_search.reset();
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

    pub(super) fn delegate_edit(&mut self, key: KeyStroke) -> (bool, Vec<Effect>) {
        let width = self.composer_width();
        let handled = self.composer.handle_edit_key(key, width);
        let mut effects = Vec::new();
        if handled {
            self.sync_palette();
            effects.extend(self.sync_file_search());
        }
        (handled, effects)
    }

    fn page_rows(&self) -> usize {
        self.viewport_height.saturating_sub(1).max(1)
    }
}
