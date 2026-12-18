//! Visual-mode key handling.

use super::motion;
use super::{Motion, Operator, VimMode, VimState, find_kind, motion_for_char, parse_text_object};
use crate::editor::Editor;

impl VimState {
    pub(super) fn handle_visual_char(&mut self, ch: char, editor: &mut Editor) -> bool {
        if self.pending_register {
            self.pending_register = false;
            if ch.is_ascii_lowercase() {
                self.selected_register = Some(ch);
            } else if ch == '"' {
                self.selected_register = None;
            } else {
                self.reset_pending();
            }
            return false;
        }
        if let Some(kind) = self.pending_find.take() {
            if ch.is_control() {
                self.reset_pending();
                return false;
            }
            self.last_find = Some((kind, ch));
            let count = self.total_count();
            self.reset_pending();
            if let Some(target) =
                motion::resolve_cursor_motion(editor, &Motion::Find { kind, ch }, count)
            {
                editor.set_cursor(target);
            }
            return false;
        }
        if let Some(prefix) = self.pending_text_prefix.take() {
            let Some(object) = parse_text_object(prefix, ch) else {
                self.reset_pending();
                return false;
            };
            let Some(range) = motion::resolve_text_object(editor, object) else {
                self.reset_pending();
                return false;
            };
            self.reset_pending();
            self.visual_anchor = Some(range.start);
            let end = if range.end > range.start {
                range.end - 1
            } else {
                range.start
            };
            editor.set_cursor(end);
            return false;
        }
        if self.pending_g {
            self.pending_g = false;
            if ch == 'g' {
                let count = self.count.take().unwrap_or(1).max(1);
                self.reset_pending();
                if let Some(target) =
                    motion::resolve_cursor_motion(editor, &Motion::FirstLine, count)
                {
                    editor.set_cursor(target);
                }
            } else {
                self.reset_pending();
            }
            return false;
        }
        if ch.is_ascii_digit() && !(ch == '0' && self.count.is_none()) {
            let digit = ch.to_digit(10).unwrap_or(0) as usize;
            let current = self.count.unwrap_or(0);
            self.count = Some(current.saturating_mul(10).saturating_add(digit));
            return false;
        }
        if ch == '"' {
            self.pending_register = true;
            return false;
        }
        match ch {
            'v' => {
                if self.mode == VimMode::Visual {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    self.reset_pending();
                    motion::clamp_normal_cursor(editor);
                } else {
                    self.mode = VimMode::Visual;
                    self.reset_pending();
                }
                false
            }
            'V' => {
                if self.mode == VimMode::VisualLine {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    self.reset_pending();
                    motion::clamp_normal_cursor(editor);
                } else {
                    self.mode = VimMode::VisualLine;
                    self.reset_pending();
                }
                false
            }
            'o' => {
                let cursor = editor.cursor();
                if let Some(anchor) = self.visual_anchor {
                    editor.set_cursor(anchor);
                    self.visual_anchor = Some(cursor);
                }
                self.reset_pending();
                false
            }
            'd' | 'x' => {
                self.reset_pending_for_visual_operator();
                self.apply_visual_operator(editor, Operator::Delete)
            }
            'c' | 's' => {
                self.reset_pending_for_visual_operator();
                self.apply_visual_operator(editor, Operator::Change)
            }
            'y' => {
                self.reset_pending_for_visual_operator();
                self.apply_visual_operator(editor, Operator::Yank);
                false
            }
            'i' | 'a' => {
                self.pending_text_prefix = Some(ch);
                false
            }
            'f' | 'F' | 't' | 'T' => {
                self.pending_find = Some(find_kind(ch));
                false
            }
            'g' => {
                self.pending_g = true;
                false
            }
            'G' => {
                let count = self.count.take().unwrap_or(0);
                self.reset_pending();
                if let Some(target) =
                    motion::resolve_cursor_motion(editor, &Motion::LastLine, count)
                {
                    editor.set_cursor(target);
                }
                false
            }
            ';' | ',' => {
                let Some((kind, find_ch)) = self.last_find else {
                    self.reset_pending();
                    return false;
                };
                let count = self.count.take().unwrap_or(1).max(1);
                let effective = if ch == ',' { kind.reversed() } else { kind };
                self.reset_pending();
                if let Some(target) = motion::resolve_cursor_motion(
                    editor,
                    &Motion::Find {
                        kind: effective,
                        ch: find_ch,
                    },
                    count,
                ) {
                    editor.set_cursor(target);
                }
                false
            }
            _ => {
                if let Some(motion) = motion_for_char(ch) {
                    let count = self.count.take().unwrap_or(1).max(1);
                    self.reset_pending();
                    if let Some(target) = motion::resolve_cursor_motion(editor, &motion, count) {
                        editor.set_cursor(target);
                    }
                } else {
                    self.reset_pending();
                }
                false
            }
        }
    }

    fn reset_pending_for_visual_operator(&mut self) {
        self.count = None;
        self.pending_g = false;
        self.pending_find = None;
        self.pending_text_prefix = None;
        self.pending_register = false;
        self.pending_replace = false;
    }
}
