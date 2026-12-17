//! Pure key and paste handling for each modal dialog.

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    InteractionKind, InteractionResolution, ModelSummary, PendingInteraction, SessionListEntry,
};

use crate::editor::Composer;
use crate::input::KeyStroke;

use super::effects::{Effect, SessionTarget};
use super::modals::{
    ApprovalChoice, MODAL_SCROLL_PAGE, Modal, PickerMode, THINKING_LEVELS, filter_models,
    filter_sessions, new_session_target,
};

/// Result of offering one key press to the topmost modal.
pub(crate) enum ModalKeyOutcome {
    /// Key was ignored or only mutated modal-local state.
    None,
    /// Keep the modal open and emit one effect.
    Effect(Effect),
    /// Pop the modal.
    Close,
    /// Pop the modal and emit one effect.
    CloseWith(Effect),
}

enum PickerAction {
    Stay,
    Close,
    CloseWith(Effect),
    Mode(PickerMode),
    ModeWith(PickerMode, Effect),
}

fn ctrl(key: KeyStroke) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

fn alt(key: KeyStroke) -> bool {
    key.modifiers.contains(KeyModifiers::ALT)
}

fn ctrl_alt(key: KeyStroke) -> bool {
    ctrl(key) || alt(key)
}

fn plain_char(key: KeyStroke) -> Option<char> {
    if ctrl_alt(key) {
        return None;
    }
    match key.code {
        KeyCode::Char(ch) if !ch.is_control() => Some(ch),
        _ => None,
    }
}

fn move_selection(selected: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let max = len as isize - 1;
    (selected as isize + delta).clamp(0, max) as usize
}

fn single_line_paste(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

fn handle_single_line_key(composer: &mut Composer, key: KeyStroke, width: usize) -> bool {
    // Up/Down are list navigation in pickers, never single-line cursor moves.
    if matches!(key.code, KeyCode::Up | KeyCode::Down) {
        return false;
    }
    composer.handle_edit_key(key, width)
}

fn filter_line_count(contents: Option<&str>) -> usize {
    contents.map_or(0, |text| text.lines().count())
}

fn close_resolved(
    interaction: &PendingInteraction,
    resolution: InteractionResolution,
) -> ModalKeyOutcome {
    ModalKeyOutcome::CloseWith(Effect::ResolveInteraction {
        interaction_id: interaction.id.clone(),
        resolution,
    })
}

impl Modal {
    pub(crate) fn handle_key(&mut self, key: KeyStroke, width: usize) -> ModalKeyOutcome {
        match self {
            Self::Approval {
                interaction,
                selected,
            } => approval_key(interaction, selected, key),
            Self::AskUser {
                interaction,
                composer,
                selected_option,
            } => ask_user_key(interaction, composer, selected_option, key, width),
            Self::SessionPicker {
                entries,
                filter,
                selected,
                mode,
                current_session,
            } => session_picker_key(
                entries,
                filter,
                selected,
                mode,
                current_session.as_deref(),
                key,
                width,
            ),
            Self::ModelPicker {
                models,
                selected,
                filter,
                ..
            } => model_picker_key(models, selected, filter, key, width),
            Self::ThinkingPicker { selected, .. } => thinking_picker_key(selected, key),
            Self::PermissionModePicker {
                modes, selected, ..
            } => permission_mode_key(modes, selected, key),
            Self::ForkPicker { choices, selected } => fork_picker_key(choices, selected, key),
            Self::PlanView { contents, scroll } => {
                let lines = filter_line_count(contents.as_deref());
                scroll_view_key(lines, scroll, key)
            }
            Self::Info { body, scroll, .. } => {
                let lines = filter_line_count(Some(body.as_str()));
                scroll_view_key(lines, scroll, key)
            }
        }
    }

    /// Route pasted text to the topmost modal's text input, when it has one.
    pub(crate) fn handle_paste(&mut self, text: &str) {
        match self {
            Self::AskUser {
                composer,
                selected_option,
                ..
            } => {
                *selected_option = None;
                composer.insert_str(text);
            }
            Self::SessionPicker {
                filter,
                selected,
                mode,
                ..
            } => match mode {
                PickerMode::Browse => {
                    filter.insert_str(&single_line_paste(text));
                    *selected = 0;
                }
                PickerMode::Rename { name, .. } => name.insert_str(&single_line_paste(text)),
                PickerMode::ConfirmDelete { .. } => {}
            },
            Self::ModelPicker {
                filter, selected, ..
            } => {
                filter.insert_str(&single_line_paste(text));
                *selected = 0;
            }
            _ => {}
        }
    }
}

fn approval_key(
    interaction: &PendingInteraction,
    selected: &mut ApprovalChoice,
    key: KeyStroke,
) -> ModalKeyOutcome {
    match key.code {
        KeyCode::Left if !ctrl_alt(key) => {
            *selected = selected.prev();
            return ModalKeyOutcome::None;
        }
        KeyCode::BackTab if !ctrl(key) => {
            *selected = selected.prev();
            return ModalKeyOutcome::None;
        }
        KeyCode::Right | KeyCode::Tab if !ctrl_alt(key) => {
            *selected = selected.next();
            return ModalKeyOutcome::None;
        }
        KeyCode::Esc if !ctrl(key) => {
            return close_resolved(
                interaction,
                InteractionResolution::Denied {
                    reason: Some("denied by user".to_string()),
                },
            );
        }
        KeyCode::Enter if !ctrl(key) && !alt(key) => {
            let resolution = match *selected {
                ApprovalChoice::Approve => InteractionResolution::Approved,
                ApprovalChoice::ApproveAlways => InteractionResolution::ApprovedAlways,
                ApprovalChoice::Deny => InteractionResolution::Denied {
                    reason: Some("denied by user".to_string()),
                },
            };
            return close_resolved(interaction, resolution);
        }
        _ => {}
    }
    if let Some(ch) = plain_char(key) {
        match ch.to_ascii_lowercase() {
            'y' => return close_resolved(interaction, InteractionResolution::Approved),
            'a' => return close_resolved(interaction, InteractionResolution::ApprovedAlways),
            'n' => {
                return close_resolved(
                    interaction,
                    InteractionResolution::Denied {
                        reason: Some("denied by user".to_string()),
                    },
                );
            }
            _ => {}
        }
    }
    ModalKeyOutcome::None
}

fn ask_user_options(interaction: &PendingInteraction) -> &[String] {
    match &interaction.kind {
        InteractionKind::UserInput { options, .. } => options,
        _ => &[],
    }
}

fn ask_user_key(
    interaction: &PendingInteraction,
    composer: &mut Composer,
    selected_option: &mut Option<usize>,
    key: KeyStroke,
    width: usize,
) -> ModalKeyOutcome {
    if matches!(key.code, KeyCode::Esc if !ctrl(key)) {
        return close_resolved(
            interaction,
            InteractionResolution::Denied {
                reason: Some("cancelled".to_string()),
            },
        );
    }
    let options = ask_user_options(interaction);
    if !options.is_empty()
        && let Some(index) = *selected_option
    {
        match key.code {
            KeyCode::Up if !ctrl_alt(key) => {
                *selected_option = Some(move_selection(index, -1, options.len()));
                return ModalKeyOutcome::None;
            }
            KeyCode::Down if !ctrl_alt(key) => {
                *selected_option = Some(move_selection(index, 1, options.len()));
                return ModalKeyOutcome::None;
            }
            KeyCode::Enter if !ctrl(key) && !alt(key) => {
                if let Some(answer) = options.get(index).cloned() {
                    return close_resolved(interaction, InteractionResolution::Answered { answer });
                }
            }
            _ => {}
        }
    }
    match key.code {
        KeyCode::Enter if alt(key) => {
            composer.newline();
            *selected_option = None;
            return ModalKeyOutcome::None;
        }
        KeyCode::Enter if !ctrl(key) => {
            let answer = composer.expanded_text();
            if answer.trim().is_empty() {
                return ModalKeyOutcome::None;
            }
            return close_resolved(interaction, InteractionResolution::Answered { answer });
        }
        _ => {}
    }
    if composer.handle_edit_key(key, width) {
        *selected_option = None;
    }
    ModalKeyOutcome::None
}

fn selected_session(
    entries: &[SessionListEntry],
    filter: &Composer,
    selected: usize,
) -> Option<SessionListEntry> {
    let filtered = filter_sessions(entries, &filter.expanded_text());
    filtered.get(selected).cloned()
}

fn session_picker_key(
    entries: &[SessionListEntry],
    filter: &mut Composer,
    selected: &mut usize,
    mode: &mut PickerMode,
    current_session: Option<&str>,
    key: KeyStroke,
    width: usize,
) -> ModalKeyOutcome {
    let action = match mode {
        PickerMode::Browse => match key.code {
            KeyCode::Esc if !ctrl(key) => PickerAction::Close,
            KeyCode::Enter if !ctrl_alt(key) => {
                let filtered = filter_sessions(entries, &filter.expanded_text());
                match filtered.get(*selected) {
                    None => PickerAction::Stay,
                    Some(entry) if current_session == Some(entry.session_id.as_str()) => {
                        PickerAction::Close
                    }
                    Some(entry) => PickerAction::CloseWith(Effect::OpenSession {
                        target: SessionTarget::Resume(entry.session_id.clone()),
                    }),
                }
            }
            KeyCode::Up if !ctrl_alt(key) => {
                let len = filter_sessions(entries, &filter.expanded_text()).len();
                *selected = move_selection(*selected, -1, len);
                PickerAction::Stay
            }
            KeyCode::Down if !ctrl_alt(key) => {
                let len = filter_sessions(entries, &filter.expanded_text()).len();
                *selected = move_selection(*selected, 1, len);
                PickerAction::Stay
            }
            _ => {
                // Single-letter shortcuts (r/d/n) apply while the filter is
                // empty; with a filter typed, Ctrl+R/D/N stay available so the
                // filter can contain those letters.
                let filter_empty = filter.is_empty();
                let shortcut = match key.code {
                    KeyCode::Char(ch) if ctrl(key) && !alt(key) => {
                        let lower = ch.to_ascii_lowercase();
                        matches!(lower, 'r' | 'd' | 'n').then_some(lower)
                    }
                    KeyCode::Char(ch) if !ctrl_alt(key) && filter_empty => {
                        let lower = ch.to_ascii_lowercase();
                        matches!(lower, 'r' | 'd' | 'n').then_some(lower)
                    }
                    _ => None,
                };
                if let Some(shortcut) = shortcut {
                    match shortcut {
                        'n' => PickerAction::CloseWith(Effect::OpenSession {
                            target: new_session_target(),
                        }),
                        'r' => match selected_session(entries, filter, *selected) {
                            None => PickerAction::Stay,
                            Some(entry) => {
                                let mut name = Composer::new();
                                name.set_text(entry.name.as_deref().unwrap_or(""));
                                PickerAction::Mode(PickerMode::Rename {
                                    session_id: entry.session_id,
                                    name,
                                })
                            }
                        },
                        'd' => match selected_session(entries, filter, *selected) {
                            None => PickerAction::Stay,
                            Some(entry) => PickerAction::Mode(PickerMode::ConfirmDelete {
                                session_id: entry.session_id,
                            }),
                        },
                        _ => PickerAction::Stay,
                    }
                } else {
                    let before = filter.expanded_text();
                    if handle_single_line_key(filter, key, width)
                        && filter.expanded_text() != before
                    {
                        *selected = 0;
                    }
                    PickerAction::Stay
                }
            }
        },
        PickerMode::Rename { session_id, name } => match key.code {
            KeyCode::Esc if !ctrl(key) => PickerAction::Mode(PickerMode::Browse),
            KeyCode::Enter if !ctrl_alt(key) => {
                let trimmed = name.expanded_text().trim().to_string();
                if trimmed.is_empty() {
                    PickerAction::Stay
                } else {
                    PickerAction::ModeWith(
                        PickerMode::Browse,
                        Effect::Rename {
                            session_id: session_id.clone(),
                            name: trimmed,
                        },
                    )
                }
            }
            KeyCode::Up | KeyCode::Down if !ctrl_alt(key) => PickerAction::Stay,
            _ => {
                handle_single_line_key(name, key, width);
                PickerAction::Stay
            }
        },
        PickerMode::ConfirmDelete { session_id } => {
            let confirm = (key.code == KeyCode::Enter && !ctrl_alt(key))
                || matches!(key.code, KeyCode::Char(ch) if !ctrl_alt(key) && ch.eq_ignore_ascii_case(&'y'));
            let cancel = (key.code == KeyCode::Esc && !ctrl(key))
                || matches!(key.code, KeyCode::Char(ch) if !ctrl_alt(key) && ch.eq_ignore_ascii_case(&'n'));
            if confirm {
                PickerAction::ModeWith(
                    PickerMode::Browse,
                    Effect::DeleteSession(session_id.clone()),
                )
            } else if cancel {
                PickerAction::Mode(PickerMode::Browse)
            } else {
                PickerAction::Stay
            }
        }
    };

    match action {
        PickerAction::Stay => ModalKeyOutcome::None,
        PickerAction::Close => ModalKeyOutcome::Close,
        PickerAction::CloseWith(effect) => ModalKeyOutcome::CloseWith(effect),
        PickerAction::Mode(new_mode) => {
            *mode = new_mode;
            ModalKeyOutcome::None
        }
        PickerAction::ModeWith(new_mode, effect) => {
            *mode = new_mode;
            ModalKeyOutcome::Effect(effect)
        }
    }
}

fn model_picker_key(
    models: &[ModelSummary],
    selected: &mut usize,
    filter: &mut Composer,
    key: KeyStroke,
    width: usize,
) -> ModalKeyOutcome {
    match key.code {
        KeyCode::Esc if !ctrl(key) => ModalKeyOutcome::Close,
        KeyCode::Enter if !ctrl_alt(key) => {
            let filtered = filter_models(models, &filter.expanded_text());
            match filtered.get(*selected) {
                Some(model) => ModalKeyOutcome::CloseWith(Effect::SetModel(model.id.clone())),
                None => ModalKeyOutcome::None,
            }
        }
        KeyCode::Up if !ctrl_alt(key) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, -1, len);
            ModalKeyOutcome::None
        }
        KeyCode::Down if !ctrl_alt(key) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, 1, len);
            ModalKeyOutcome::None
        }
        _ => {
            let before = filter.expanded_text();
            if handle_single_line_key(filter, key, width) && filter.expanded_text() != before {
                *selected = 0;
            }
            ModalKeyOutcome::None
        }
    }
}

fn thinking_picker_key(selected: &mut usize, key: KeyStroke) -> ModalKeyOutcome {
    let len = THINKING_LEVELS.len();
    match key.code {
        KeyCode::Esc if !ctrl(key) => ModalKeyOutcome::Close,
        KeyCode::Up if !ctrl_alt(key) => {
            *selected = move_selection(*selected, -1, len);
            ModalKeyOutcome::None
        }
        KeyCode::Down if !ctrl_alt(key) => {
            *selected = move_selection(*selected, 1, len);
            ModalKeyOutcome::None
        }
        KeyCode::Enter if !ctrl(key) && !alt(key) => {
            let index = (*selected).min(len - 1);
            ModalKeyOutcome::CloseWith(Effect::SetThinking(THINKING_LEVELS[index].to_string()))
        }
        _ => ModalKeyOutcome::None,
    }
}

fn permission_mode_key(modes: &[String], selected: &mut usize, key: KeyStroke) -> ModalKeyOutcome {
    match key.code {
        KeyCode::Esc if !ctrl(key) => ModalKeyOutcome::Close,
        KeyCode::Up if !ctrl_alt(key) => {
            *selected = move_selection(*selected, -1, modes.len());
            ModalKeyOutcome::None
        }
        KeyCode::Down if !ctrl_alt(key) => {
            *selected = move_selection(*selected, 1, modes.len());
            ModalKeyOutcome::None
        }
        KeyCode::Enter if !ctrl(key) && !alt(key) => match modes.get(*selected) {
            Some(mode) => ModalKeyOutcome::CloseWith(Effect::SetPermissionMode(mode.clone())),
            None => ModalKeyOutcome::None,
        },
        _ => ModalKeyOutcome::None,
    }
}

fn fork_picker_key(
    choices: &[super::effects::ForkChoice],
    selected: &mut usize,
    key: KeyStroke,
) -> ModalKeyOutcome {
    match key.code {
        KeyCode::Esc if !ctrl(key) => ModalKeyOutcome::Close,
        KeyCode::Up if !ctrl_alt(key) => {
            *selected = move_selection(*selected, -1, choices.len());
            ModalKeyOutcome::None
        }
        KeyCode::Down if !ctrl_alt(key) => {
            *selected = move_selection(*selected, 1, choices.len());
            ModalKeyOutcome::None
        }
        KeyCode::Enter if !ctrl(key) && !alt(key) => match choices.get(*selected) {
            Some(choice) => ModalKeyOutcome::CloseWith(Effect::Fork(choice.entry_id.clone())),
            None => ModalKeyOutcome::Close,
        },
        _ => ModalKeyOutcome::None,
    }
}

fn scroll_view_key(lines: usize, scroll: &mut usize, key: KeyStroke) -> ModalKeyOutcome {
    let max = lines.saturating_sub(1);
    match key.code {
        KeyCode::Esc if !ctrl(key) => ModalKeyOutcome::Close,
        KeyCode::Enter if !ctrl(key) && !alt(key) => ModalKeyOutcome::Close,
        KeyCode::Up if !ctrl_alt(key) => {
            *scroll = scroll.saturating_sub(1).min(max);
            ModalKeyOutcome::None
        }
        KeyCode::Down if !ctrl_alt(key) => {
            *scroll = scroll.saturating_add(1).min(max);
            ModalKeyOutcome::None
        }
        KeyCode::PageUp if !ctrl_alt(key) => {
            *scroll = scroll.saturating_sub(MODAL_SCROLL_PAGE).min(max);
            ModalKeyOutcome::None
        }
        KeyCode::PageDown if !ctrl_alt(key) => {
            *scroll = scroll.saturating_add(MODAL_SCROLL_PAGE).min(max);
            ModalKeyOutcome::None
        }
        KeyCode::Home if !ctrl_alt(key) => {
            *scroll = 0;
            ModalKeyOutcome::None
        }
        KeyCode::End if !ctrl_alt(key) => {
            *scroll = max;
            ModalKeyOutcome::None
        }
        _ => ModalKeyOutcome::None,
    }
}
