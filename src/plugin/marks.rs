//! Marks and jump list functionality

use super::{EditorType, GodotNeovimPlugin};
use godot::classes::{EditorInterface, ResourceLoader, Script};
use godot::prelude::*;

impl GodotNeovimPlugin {
    /// Set a mark at current position
    pub(super) fn set_mark(&mut self, mark: char) {
        let Some(ref editor) = self.current_editor else {
            return;
        };

        let line = editor.get_caret_line();
        let col = editor.get_caret_column();
        if mark.is_ascii_uppercase() {
            if self.current_editor_type == EditorType::Script
                && !self.current_script_path.is_empty()
            {
                self.file_marks
                    .insert(mark, (self.current_script_path.clone(), line, col));
            }
            return;
        }
        self.marks.insert(mark, (line, col));
        crate::verbose_print!(
            "[godot-neovim] m{}: Set mark at line {}, col {}",
            mark,
            line + 1,
            col
        );
    }

    pub(super) fn jump_to_mark(&mut self, mark: char, exact: bool) {
        let (line, col) = if mark.is_ascii_uppercase() {
            let Some((path, line, col)) = self.file_marks.get(&mark).cloned() else {
                return;
            };
            if path != self.current_script_path {
                let Some(script) = ResourceLoader::singleton()
                    .load(&path)
                    .and_then(|res| res.try_cast::<Script>().ok())
                else {
                    godot_warn!("[godot-neovim] Cannot open marked script: {}", path);
                    return;
                };
                self.add_to_jump_list();
                self.pending_file_mark = Some((path, line, exact.then_some(col)));
                EditorInterface::singleton().call_deferred("edit_script", &[script.to_variant()]);
                return;
            }
            (line, col)
        } else if let Some(position) = self.marks.get(&mark) {
            *position
        } else {
            return;
        };
        self.add_to_jump_list();
        self.place_mark_cursor(line, exact.then_some(col));
        self.sync_cursor_to_neovim();
    }

    pub(super) fn place_mark_cursor(&mut self, line: i32, col: Option<i32>) {
        let Some(editor) = self.current_editor.as_mut() else {
            return;
        };
        let line = line.min(editor.get_line_count() - 1);
        let text = editor.get_line(line).to_string();
        let col = match col {
            Some(col) => col.min(text.chars().count() as i32),
            None => text.chars().position(|c| !c.is_whitespace()).unwrap_or(0) as i32,
        };
        editor.set_caret_line(line);
        editor.set_caret_column(col);
    }

    /// Add current position to jump list
    pub(super) fn add_to_jump_list(&mut self) {
        let Some(ref editor) = self.current_editor else {
            return;
        };

        let line = editor.get_caret_line();
        let col = editor.get_caret_column();

        // Don't add duplicate consecutive entries
        if let Some(&last) = self.jump_list.last() {
            if last == (line, col) {
                return;
            }
        }

        // If we're not at the end of the list, truncate
        if self.jump_list_pos < self.jump_list.len() {
            self.jump_list.truncate(self.jump_list_pos);
        }

        self.jump_list.push((line, col));
        self.jump_list_pos = self.jump_list.len();

        // Limit jump list size
        const MAX_JUMP_LIST: usize = 100;
        if self.jump_list.len() > MAX_JUMP_LIST {
            self.jump_list.remove(0);
            self.jump_list_pos = self.jump_list.len();
        }
    }
}
