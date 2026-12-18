//! Vim operator execution, registers, paste, replace, and dot repeat.

use super::motion::{self, RangeSpec};
use super::{ChangeTarget, InsertEntry, LastChange, Operator, RegisterContent, VimMode, VimState};
use crate::editor::Editor;
use crate::width::sanitize_text;

fn insert_plain_text(editor: &mut Editor, text: &str) {
    for ch in text.chars() {
        if ch == '\n' {
            editor.newline();
        } else {
            editor.insert_char(ch);
        }
    }
}

fn first_line_non_blank_offset(text: &str) -> usize {
    let line = text.split('\n').next().unwrap_or("");
    line.chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .count()
}

/// Move the cursor (and for `o`/`O`, open a line) before entering Insert mode.
pub(super) fn apply_insert_entry(editor: &mut Editor, entry: InsertEntry) {
    match entry {
        InsertEntry::Insert => editor.finish_change_group(),
        InsertEntry::Append => {
            let len = editor.atoms().len();
            let cursor = editor.cursor();
            let on_content = cursor < len && !motion::is_newline_atom(&editor.atoms()[cursor]);
            if on_content {
                editor.set_cursor(cursor + 1);
            } else {
                editor.finish_change_group();
            }
        }
        InsertEntry::InsertLineStart => {
            let (start, _) = motion::line_bounds(editor.atoms(), editor.cursor());
            editor.set_cursor(start);
        }
        InsertEntry::AppendLineEnd => {
            let (_, end) = motion::line_bounds(editor.atoms(), editor.cursor());
            editor.set_cursor(end);
        }
        InsertEntry::OpenBelow => {
            if editor.atoms().is_empty() {
                editor.finish_change_group();
                return;
            }
            let len = editor.atoms().len();
            let cursor = editor.cursor();
            let (_, line_end) = motion::line_bounds(editor.atoms(), cursor);
            let has_newline = line_end < len && motion::is_newline_atom(&editor.atoms()[line_end]);
            if has_newline {
                if line_end + 1 < len {
                    // There is a following line: insert an empty line before it.
                    let index = line_end + 1;
                    editor.insert_line_break(index, index);
                } else {
                    // The current line already ends with a trailing newline.
                    editor.set_cursor(len);
                }
            } else {
                let insert_at = line_end;
                editor.insert_line_break(insert_at, insert_at + 1);
            }
        }
        InsertEntry::OpenAbove => {
            if editor.atoms().is_empty() {
                editor.finish_change_group();
                return;
            }
            let (start, _) = motion::line_bounds(editor.atoms(), editor.cursor());
            editor.insert_line_break(start, start);
        }
    }
}

impl VimState {
    pub(super) fn replace_chars(&mut self, editor: &mut Editor, ch: char, count: usize) -> bool {
        let replacement = sanitize_text(&ch.to_string());
        if replacement.is_empty() {
            return false;
        }
        let (cursor, available) = {
            let atoms = editor.atoms();
            let cursor = editor.cursor();
            if cursor >= atoms.len() {
                return false;
            }
            let (_, line_end) = motion::line_bounds(atoms, cursor);
            (cursor, line_end.saturating_sub(cursor))
        };
        if available == 0 {
            return false;
        }
        let count = count.max(1).min(available);
        let start = cursor;
        let end = start + count;
        let text = replacement.repeat(count);
        editor.replace_range(start, end, &text);
        let after = editor.cursor();
        editor.set_cursor(after.saturating_sub(1));
        motion::clamp_normal_cursor(editor);
        true
    }

    pub(super) fn paste(
        &mut self,
        editor: &mut Editor,
        before: bool,
        register: Option<char>,
        count: usize,
    ) -> bool {
        let content = if let Some(name) = register {
            match self.registers.get(&name) {
                Some(content) => content.clone(),
                None => {
                    self.reset_pending();
                    return false;
                }
            }
        } else if let Some(content) = self.unnamed_register.clone() {
            content
        } else {
            self.reset_pending();
            return false;
        };
        let count = count.max(1);
        if content.text.is_empty() && !content.linewise {
            self.reset_pending();
            return false;
        }
        let mut edited = false;
        if content.linewise {
            let repeated = if count == 1 {
                content.text.clone()
            } else {
                let mut joined = String::new();
                for index in 0..count {
                    if index > 0 {
                        joined.push('\n');
                    }
                    joined.push_str(&content.text);
                }
                joined
            };
            let len = editor.atoms().len();
            if len == 0 {
                if !repeated.is_empty() {
                    editor.replace_range(0, 0, &repeated);
                    let offset = first_line_non_blank_offset(&repeated);
                    editor.set_cursor(offset.min(editor.atoms().len()));
                    edited = true;
                }
            } else if before {
                let cursor = editor.cursor();
                let (line_start, _) = motion::line_bounds(editor.atoms(), cursor);
                let block = format!("{repeated}\n");
                editor.replace_range(line_start, line_start, &block);
                let new_cursor = line_start + first_line_non_blank_offset(&repeated);
                editor.set_cursor(new_cursor);
                edited = true;
            } else {
                let cursor = editor.cursor();
                let (_, line_end) = motion::line_bounds(editor.atoms(), cursor);
                let has_newline =
                    line_end < len && motion::is_newline_atom(&editor.atoms()[line_end]);
                if has_newline {
                    let insert_at = line_end + 1;
                    let block = format!("{repeated}\n");
                    editor.replace_range(insert_at, insert_at, &block);
                    let new_cursor = insert_at + first_line_non_blank_offset(&repeated);
                    editor.set_cursor(new_cursor);
                } else {
                    let insert_at = len;
                    let block = format!("\n{repeated}");
                    editor.replace_range(insert_at, insert_at, &block);
                    let new_cursor = insert_at + 1 + first_line_non_blank_offset(&repeated);
                    editor.set_cursor(new_cursor);
                }
                edited = true;
            }
        } else {
            let text = if count == 1 {
                content.text.clone()
            } else {
                content.text.repeat(count)
            };
            let len = editor.atoms().len();
            let cursor = editor.cursor();
            let insert_at = if before {
                cursor.min(len)
            } else if len == 0 {
                0
            } else {
                (cursor + 1).min(len)
            };
            editor.replace_range(insert_at, insert_at, &text);
            let after = editor.cursor();
            editor.set_cursor(after.saturating_sub(1));
            edited = !text.is_empty();
        }
        if edited {
            motion::clamp_normal_cursor(editor);
        }
        self.reset_pending();
        edited
    }

    pub(super) fn apply_operator(
        &mut self,
        editor: &mut Editor,
        operator: Operator,
        target: ChangeTarget,
        register: Option<char>,
        record: bool,
    ) -> bool {
        let for_change = operator == Operator::Change;
        let Some(spec) = motion::resolve_target(editor, &target, for_change) else {
            self.reset_pending();
            return false;
        };
        self.apply_operator_spec(editor, operator, spec, Some(target), register, record)
    }

    pub(super) fn apply_visual_operator(
        &mut self,
        editor: &mut Editor,
        operator: Operator,
    ) -> bool {
        let Some(anchor) = self.visual_anchor else {
            self.reset_pending();
            return false;
        };
        let len = editor.atoms().len();
        if len == 0 {
            self.mode = VimMode::Normal;
            self.visual_anchor = None;
            self.reset_pending();
            return false;
        }
        let cursor = editor.cursor().min(len - 1);
        let anchor = anchor.min(len - 1);
        let linewise = self.mode == VimMode::VisualLine;
        let for_change = operator == Operator::Change;
        let (spec, target) = if linewise {
            let atoms = editor.atoms();
            let anchor_line = motion::line_index_of(atoms, anchor);
            let cursor_line = motion::line_index_of(atoms, cursor);
            let (start, end, text_start, text_end) =
                motion::linewise_range(atoms, anchor_line, cursor_line, for_change);
            let lines = anchor_line.abs_diff(cursor_line) + 1;
            (
                RangeSpec {
                    start,
                    end,
                    text_start,
                    text_end,
                    linewise: true,
                },
                ChangeTarget::Line { count: lines },
            )
        } else {
            let start = anchor.min(cursor);
            let end = anchor.max(cursor) + 1;
            (
                RangeSpec {
                    start,
                    end,
                    text_start: start,
                    text_end: end,
                    linewise: false,
                },
                ChangeTarget::ForwardChars { count: end - start },
            )
        };
        let register = self.selected_register.take();
        self.apply_operator_spec(editor, operator, spec, Some(target), register, true)
    }

    fn apply_operator_spec(
        &mut self,
        editor: &mut Editor,
        operator: Operator,
        spec: RangeSpec,
        target: Option<ChangeTarget>,
        register: Option<char>,
        record: bool,
    ) -> bool {
        let had_visual = matches!(self.mode, VimMode::Visual | VimMode::VisualLine);
        let text = editor.expanded_range(spec.text_start, spec.text_end);
        let content = RegisterContent {
            text,
            linewise: spec.linewise,
        };
        match operator {
            Operator::Yank => {
                if !content.text.is_empty() || spec.linewise {
                    self.store_register(register, content);
                }
                if had_visual {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    editor.set_cursor(spec.start.min(editor.atoms().len()));
                    motion::clamp_normal_cursor(editor);
                }
                self.reset_pending();
                false
            }
            Operator::Delete => {
                if spec.start == spec.end {
                    if had_visual {
                        self.mode = VimMode::Normal;
                        self.visual_anchor = None;
                        motion::clamp_normal_cursor(editor);
                    }
                    self.reset_pending();
                    return false;
                }
                if !content.text.is_empty() || spec.linewise {
                    self.store_register(register, content);
                }
                let deleted = editor.delete_range(spec.start, spec.end, false);
                if deleted {
                    motion::clamp_normal_cursor(editor);
                } else {
                    editor.set_cursor(spec.start.min(editor.atoms().len()));
                }
                if had_visual {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                }
                self.reset_pending();
                if deleted
                    && record
                    && let Some(target) = target
                {
                    self.last_change = Some(LastChange::Operator {
                        operator: Operator::Delete,
                        target,
                        register,
                        insert: None,
                    });
                }
                deleted
            }
            Operator::Change => {
                if !content.text.is_empty() || spec.linewise {
                    self.store_register(register, content);
                }
                let deleted = editor.delete_range(spec.start, spec.end, true);
                if !deleted {
                    editor.set_cursor(spec.start.min(editor.atoms().len()));
                }
                self.mode = VimMode::Insert;
                self.visual_anchor = None;
                self.insert_entry = None;
                self.insert_prefix = target.map(|target| (target, register));
                self.insert_capture.clear();
                self.escape_pending = None;
                self.reset_pending();
                deleted
            }
        }
    }

    pub(super) fn repeat_last_change(&mut self, editor: &mut Editor) -> bool {
        let Some(change) = self.last_change.clone() else {
            return false;
        };
        match change {
            LastChange::Operator {
                operator,
                target,
                register,
                insert,
            } => match operator {
                Operator::Yank => false,
                Operator::Delete => {
                    self.apply_operator(editor, Operator::Delete, target, register, false)
                }
                Operator::Change => {
                    let Some(spec) = motion::resolve_target(editor, &target, true) else {
                        self.reset_pending();
                        return false;
                    };
                    let text = editor.expanded_range(spec.text_start, spec.text_end);
                    let content = RegisterContent {
                        text,
                        linewise: spec.linewise,
                    };
                    if !content.text.is_empty() || spec.linewise {
                        self.store_register(register, content);
                    }
                    let deleted = editor.delete_range(spec.start, spec.end, true);
                    if !deleted {
                        editor.set_cursor(spec.start.min(editor.atoms().len()));
                    }
                    let inserted = match insert {
                        Some(insert_text) if !insert_text.is_empty() => {
                            insert_plain_text(editor, &insert_text);
                            let cursor = editor.cursor().saturating_sub(1);
                            editor.set_cursor(cursor);
                            true
                        }
                        _ => {
                            editor.finish_change_group();
                            false
                        }
                    };
                    motion::clamp_normal_cursor(editor);
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    self.reset_pending();
                    deleted || inserted
                }
            },
            LastChange::Insert { entry, text } => {
                apply_insert_entry(editor, entry);
                if !text.is_empty() {
                    insert_plain_text(editor, &text);
                    let cursor = editor.cursor().saturating_sub(1);
                    editor.set_cursor(cursor);
                }
                motion::clamp_normal_cursor(editor);
                self.reset_pending();
                !text.is_empty()
            }
            LastChange::Replace { ch, count } => self.replace_chars(editor, ch, count),
            LastChange::Paste {
                before,
                register,
                count,
            } => self.paste(editor, before, register, count),
        }
    }
}
