//! Neovim communication: buffer sync, cursor sync, key sending

use super::GodotNeovimPlugin;
use crate::neovim::ExternalSyncStatus;
use godot::prelude::*;

impl GodotNeovimPlugin {
    fn update_line_numbers(&mut self, absolute: bool, relative: bool) {
        if let Some(editor) = self
            .current_editor
            .as_ref()
            .filter(|e| e.is_instance_valid())
        {
            let args = [
                editor.to_variant(),
                absolute.to_variant(),
                relative.to_variant(),
            ];
            self.base_mut().emit_signal("line_numbers_changed", &args);
        }
    }

    /// Switch to Neovim buffer for the current file
    /// Creates buffer if not exists, initializes content if new
    /// Returns (line, col, keep_godot_cursor): zero-based line and byte column,
    /// and whether
    /// Godot's cursor should win instead (new buffer, or Godot edited the file
    /// while it was not current — e.g. a connected signal's new callback)
    pub(super) fn switch_to_neovim_buffer(&mut self) -> Option<(i64, i64, bool)> {
        // A deferred Godot-edit retry belongs to the previous buffer
        self.pending_godot_edit_sync = None;

        // First, gather all data from editor (to avoid borrow conflicts)
        let (text, godot_line_count, use_spaces, indent_size, visible_lines, unmodified) = {
            let Some(ref editor) = self.current_editor else {
                crate::verbose_print!("[godot-neovim] switch_to_neovim_buffer: No current editor");
                return None;
            };
            (
                editor.get_text().to_string(),
                editor.get_line_count(),
                editor.is_indent_using_spaces(),
                editor.get_indent_size(),
                editor.get_visible_line_count(),
                editor.get_version() == editor.get_saved_version(),
            )
        };

        // Get absolute path for the buffer
        if self.current_script_path.is_empty() {
            crate::verbose_print!("[godot-neovim] switch_to_neovim_buffer: No script path");
            return None;
        }

        use godot::classes::ProjectSettings;
        let abs_path = if self.current_script_path.starts_with("res://") {
            ProjectSettings::singleton()
                .globalize_path(&self.current_script_path)
                .to_string()
        } else {
            self.current_script_path.clone()
        };

        // Get text from Godot and normalize: remove trailing newline to match Neovim's line count
        // Neovim treats trailing newline as implicit (eol option), not as an extra line
        let trimmed = text.trim_end_matches('\n');
        let lines: Vec<String> = if trimmed.is_empty() {
            vec!["".to_string()]
        } else {
            trimmed
                .split('\n')
                .map(|s| s.trim_end_matches('\r').to_string())
                .collect()
        };

        // Now access Neovim - access field directly to allow borrowing other fields
        let neovim_ref = match self.current_editor_type {
            super::EditorType::Shader => self.shader_neovim.as_ref(),
            _ => self.script_neovim.as_ref(),
        };
        let Some(neovim) = neovim_ref else {
            crate::verbose_print!("[godot-neovim] switch_to_neovim_buffer: No neovim");
            return None;
        };

        let Ok(client) = neovim.try_lock() else {
            crate::verbose_print!("[godot-neovim] switch_to_neovim_buffer: Failed to lock");
            return None;
        };

        crate::verbose_print!(
            "[godot-neovim] Switching to buffer: {} (text {} lines, Godot {} lines, spaces={}, indent={})",
            abs_path,
            lines.len(),
            godot_line_count,
            use_spaces,
            indent_size
        );

        if client.commands_pending() {
            if self.pending_switch_path != self.current_script_path {
                self.pending_switch_input.clear();
            }
            self.pending_switch_path = self.current_script_path.clone();
            self.pending_neovim_switch = true;
            return None;
        }
        self.pending_neovim_switch = false;

        // Switch to buffer (creates if not exists)
        // Note: Don't pass indent_opts here - they must be set AFTER filetype
        let nvim_line_count = lines.len() as i32;
        match client.switch_to_buffer(&abs_path, Some(lines), None, unmodified) {
            Ok(result) => {
                crate::verbose_print!(
                    "[godot-neovim] Buffer switched: bufnr={}, tick={}, is_new={}, content_updated={}, cursor=({}, {})",
                    result.bufnr,
                    result.tick,
                    result.is_new,
                    result.content_updated,
                    result.cursor.0,
                    result.cursor.1
                );

                // Update sync manager
                // (result.tick is taken after any external-edit update, so the
                // initial sync tick also swallows that update's echo)
                self.sync_manager.reset();
                self.sync_manager.set_initial_sync_tick(result.tick);
                self.sync_manager.set_attached(result.attached);
                self.sync_manager.set_line_count(
                    result
                        .line_count
                        .map(|n| n as i32)
                        .unwrap_or(nvim_line_count),
                );

                // For external CodeEdits, configure as scratch buffer
                if self.current_editor_type == super::EditorType::Unknown {
                    let _ = client.command("setlocal buftype=nofile");
                    let _ = client.command("setlocal bufhidden=hide");
                    let _ = client.command("setlocal noswapfile");
                    crate::verbose_print!(
                        "[godot-neovim] Configured scratch buffer for external CodeEdit"
                    );
                }

                // Set filetype for syntax highlighting based on file extension
                // This must be done BEFORE setting indent options, because filetype plugins
                // may override buffer-local indent settings
                let filetype = super::filetype::detect_filetype(&abs_path);
                let filetype_cmd = format!("set filetype={}", filetype);
                let _ = client.command(&filetype_cmd);
                crate::verbose_print!("[godot-neovim] Set filetype={}", filetype);

                // Set indent options AFTER filetype to prevent filetype plugins from overriding them
                crate::verbose_print!(
                    "[godot-neovim] Setting indent options: spaces={}, size={}",
                    use_spaces,
                    indent_size
                );
                match client.set_indent_options(use_spaces, indent_size) {
                    Ok(()) => {
                        crate::verbose_print!("[godot-neovim] Indent options set successfully");
                    }
                    Err(e) => {
                        crate::verbose_print!("[godot-neovim] Failed to set indent options: {}", e);
                    }
                }

                // Debug: verify indent settings were applied
                match client.debug_get_indent_settings() {
                    Ok(settings) => {
                        crate::verbose_print!(
                            "[godot-neovim] Neovim indent settings: {}",
                            settings
                        );
                    }
                    Err(e) => {
                        crate::verbose_print!(
                            "[godot-neovim] Failed to get indent settings: {}",
                            e
                        );
                    }
                }

                // Resize Neovim UI to match Godot editor's visible area
                // This is important for viewport commands (zz, zt, zb) to work correctly
                self.last_visible_lines = visible_lines;
                // Use reasonable default width (doesn't affect viewport commands)
                let width = 120i64;
                // Ensure at least 10 lines to avoid too small window
                let height = (visible_lines as i64).max(10);
                crate::verbose_print!(
                    "[godot-neovim] Resize on script open: visible_lines={}, height={}",
                    visible_lines,
                    height
                );
                client.ui_try_resize(width, height);

                // Force viewport_changed flag to ensure next viewport event is processed
                // This is needed because viewport values may be same as before close
                client.force_viewport_changed();

                // Mark buffer as saved in Godot (only for new buffers to prevent false dirty flag on open)
                // Don't call for existing buffers - it would clear dirty flag on tab switch
                drop(client);

                // Skip grid_cursor_goto sync until we receive viewport change
                // This prevents incorrect cursor positioning when reopening a file after :q
                // (viewport values may be same as before close, causing take_viewport() to return None)
                self.skip_grid_cursor_after_switch = true;

                if result.is_new {
                    if let Some(ref mut editor) = self.current_editor {
                        editor.tag_saved_version();
                    }
                }

                // Return cursor position (convert to 0-indexed line)
                Some((
                    result.cursor.0 - 1,
                    result.cursor.1,
                    result.is_new || result.content_updated,
                ))
            }
            Err(e) => {
                if e.requires_recovery() {
                    drop(client);
                    if self.record_connection_failure() {
                        self.show_recovery_dialog();
                    }
                }
                godot_error!("[godot-neovim] Failed to switch buffer: {}", e);
                None
            }
        }
    }

    /// Sync buffer from Godot editor to Neovim (for ESC from insert mode)
    /// Preserves undo history
    pub(super) fn sync_buffer_to_neovim_keep_undo(&mut self) {
        // First gather data from editor
        let text = {
            let Some(ref editor) = self.current_editor else {
                crate::verbose_print!("[godot-neovim] sync_buffer_to_neovim: No current editor");
                return;
            };
            editor.get_text().to_string()
        };

        // Get text from Godot editor
        // Use split('\n') and strip \r to handle both Unix and Windows line endings
        // Keep trailing empty line to match Godot's line count exactly
        let lines: Vec<String> = text
            .split('\n')
            .map(|s| s.trim_end_matches('\r').to_string())
            .collect();

        crate::verbose_print!("[godot-neovim] Syncing {} lines to Neovim", lines.len());

        // Track line count before sending to Neovim
        let line_count = lines.len() as i32;

        // Now access Neovim - access field directly to allow borrowing other fields
        let neovim_ref = match self.current_editor_type {
            super::EditorType::Shader => self.shader_neovim.as_ref(),
            _ => self.script_neovim.as_ref(),
        };
        let Some(neovim) = neovim_ref else {
            crate::verbose_print!("[godot-neovim] sync_buffer_to_neovim: No neovim");
            return;
        };

        let Ok(client) = neovim.try_lock() else {
            crate::verbose_print!("[godot-neovim] sync_buffer_to_neovim: Failed to lock");
            return;
        };

        // ESC sync: update buffer preserving undo history
        // Collect results first, then update sync_manager after releasing lock
        let update_result = client.buffer_update(lines);
        let attach_result = update_result
            .as_ref()
            .ok()
            .and_then(|_| client.buf_attach_current().ok());
        drop(client);

        match update_result {
            Ok(tick) => {
                crate::verbose_print!("[godot-neovim] Buffer updated (tick={})", tick);

                // Reset sync manager and set initial sync tick to ignore echo
                self.sync_manager.reset();
                self.sync_manager.set_initial_sync_tick(tick);
                // Set line count since reset() clears it and echo will be ignored
                self.sync_manager.set_line_count(line_count);

                // Re-attach to buffer for change notifications
                match attach_result {
                    Some(true) => {
                        self.sync_manager.set_attached(true);
                        crate::verbose_print!(
                            "[godot-neovim] buf_attach: attached with changedtick={}",
                            tick
                        );
                    }
                    Some(false) => {
                        crate::verbose_print!("[godot-neovim] buf_attach: returned false");
                    }
                    None => {
                        crate::verbose_print!("[godot-neovim] buf_attach: error or skipped");
                    }
                }
            }
            Err(e) => {
                if e.requires_recovery() && self.record_connection_failure() {
                    self.show_recovery_dialog();
                }
                godot_error!("[godot-neovim] Failed to update buffer: {}", e);
            }
        }
    }

    /// Apply an edit Godot made on its own in normal/visual mode (signal
    /// connection, drag & drop, Replace in Files, ...) to Neovim.
    ///
    /// Only the changed line range is replaced (one undo step in Neovim;
    /// nothing at all if only the implicit trailing newline differs). The
    /// push is refused while Neovim has edits Godot has not applied yet —
    /// Godot's text would otherwise revert them — and retried from process()
    /// once those events are drained. `force` skips that check.
    pub(super) fn sync_godot_edit_to_neovim(&mut self, force: bool) {
        // Buffer not attached/initialized yet (switch_to_buffer will sync it)
        if self.sync_manager.get_line_count() == 0 {
            return;
        }

        let (text, unmodified) = {
            let Some(ref editor) = self.current_editor else {
                return;
            };
            if !editor.is_instance_valid() {
                return;
            }
            (
                editor.get_text().to_string(),
                editor.get_version() == editor.get_saved_version(),
            )
        };
        let lines: Vec<String> = text
            .split('\n')
            .map(|s| s.trim_end_matches('\r').to_string())
            .collect();
        let expected_tick = (!force).then(|| self.sync_manager.last_known_tick());

        let Some(neovim) = self.get_current_neovim() else {
            return;
        };
        let Ok(client) = neovim.try_lock() else {
            // Retry next frame
            self.pending_godot_edit_sync.get_or_insert(0);
            return;
        };
        if client.commands_pending() {
            drop(client);
            self.pending_godot_edit_sync.get_or_insert(0);
            return;
        }
        let result = client.sync_external_lines(lines, expected_tick, unmodified);
        drop(client);

        match result {
            Ok(r) => match r.status {
                ExternalSyncStatus::Unchanged => {
                    self.pending_godot_edit_sync = None;
                }
                ExternalSyncStatus::Updated => {
                    self.pending_godot_edit_sync = None;
                    // Drop the echo of our own change
                    self.sync_manager.mark_pushed_tick(r.tick);
                    self.sync_manager.set_line_count(r.line_count as i32);
                    crate::verbose_print!(
                        "[godot-neovim] Synced Godot-side edit to Neovim (tick={}, lines={})",
                        r.tick,
                        r.line_count
                    );
                    // Godot moved the caret along with its edit (e.g. into a
                    // new signal callback). Earlier caret syncs may have been
                    // clamped to the old line count, so sync it again now.
                    self.sync_cursor_to_neovim();
                }
                ExternalSyncStatus::Stale => {
                    let retries = self.pending_godot_edit_sync.map_or(0, |n| n + 1);
                    self.pending_godot_edit_sync = Some(retries);
                    crate::verbose_print!(
                        "[godot-neovim] Godot-side edit deferred: Neovim has unapplied edits (tick={}, known={:?}, retry={})",
                        r.tick,
                        expected_tick,
                        retries
                    );
                }
            },
            Err(e) => {
                self.pending_godot_edit_sync = None;
                godot_warn!("[godot-neovim] Failed to sync Godot-side edit: {}", e);
            }
        }
    }

    /// Retry a deferred Godot-side edit (see sync_godot_edit_to_neovim).
    /// After a few frames, Neovim's pending edits are assumed to never reach
    /// Godot (e.g. the buffer is not attached), and Godot's text — what the
    /// user sees and what gets saved — is pushed as is.
    pub(super) fn retry_godot_edit_sync(&mut self) {
        const MAX_RETRIES: u32 = 10;
        if self.is_insert_mode() || self.is_replace_mode() {
            // The insert-mode sync owns the buffer now
            self.pending_godot_edit_sync = None;
            return;
        }
        let force = self.pending_godot_edit_sync.unwrap_or(0) >= MAX_RETRIES;
        if force {
            crate::verbose_print!(
                "[godot-neovim] Godot-side edit still deferred after {} retries, forcing",
                MAX_RETRIES
            );
        }
        self.sync_godot_edit_to_neovim(force);
    }

    /// Lightweight Godot → Neovim sync used during insert/replace mode.
    ///
    /// Pushes the current Godot buffer + cursor to Neovim without resetting
    /// the sync manager or re-attaching (unlike `sync_buffer_to_neovim_keep_undo`,
    /// which is the heavier ESC-time variant). The resulting changedtick is
    /// registered in `pending_changes` so the buf_lines echo from our own
    /// `nvim_buf_set_lines` is dropped instead of being re-applied to Godot.
    ///
    /// Called from two places:
    ///   1. `on_text_changed_for_insert_sync` — every Godot text edit in insert/
    ///      replace mode.
    ///   2. `process_insert_key_event_impl` / `process_replace_key_event_impl`
    ///      — just before forwarding a Ctrl/Alt+letter key to Neovim, so
    ///      commands like `<C-w>` operate on the freshest buffer state.
    pub(super) fn sync_buffer_to_neovim_during_insert(&mut self) {
        // Skip if the buffer isn't initialized yet (e.g., before first attach).
        if self.sync_manager.get_line_count() == 0 {
            return;
        }

        // Gather buffer text from Godot.
        let text = {
            let Some(ref editor) = self.current_editor else {
                return;
            };
            editor.get_text().to_string()
        };
        let lines: Vec<String> = text
            .split('\n')
            .map(|s| s.trim_end_matches('\r').to_string())
            .collect();
        let line_count = lines.len() as i32;

        // Push to Neovim.
        let neovim_ref = match self.current_editor_type {
            super::EditorType::Shader => self.shader_neovim.as_ref(),
            _ => self.script_neovim.as_ref(),
        };
        let Some(neovim) = neovim_ref else {
            return;
        };
        let Ok(client) = neovim.try_lock() else {
            // Lock contention is acceptable here — the next text_changed or
            // Ctrl key dispatch will re-attempt the sync.
            return;
        };
        let update_result = client.buffer_update(lines);
        drop(client);

        match update_result {
            Ok(tick) => {
                // Watermark the tick: the push's own buf_lines echo AND any
                // in-flight Neovim edits from before the push are dropped
                // (the full-buffer push already overwrote their state).
                self.sync_manager.mark_pushed_tick(tick);
                self.sync_manager.set_line_count(line_count);
                crate::verbose_print!("[godot-neovim] Insert-mode sync to Neovim (tick={})", tick);
            }
            Err(e) => {
                if e.requires_recovery() && self.record_connection_failure() {
                    self.show_recovery_dialog();
                }
                crate::verbose_print!("[godot-neovim] Insert-mode sync failed: {}", e);
            }
        }

        // Cursor position must follow so subsequent commands (<C-w>, <C-r>) act
        // at the right place. `on_caret_changed` skips this in insert mode to
        // avoid loops, so we push explicitly here.
        self.sync_cursor_to_neovim();
    }

    /// Convert character column to byte column for a given line
    /// Godot uses character positions, Neovim uses byte positions
    /// For multi-byte characters (e.g., Japanese), this conversion is essential
    pub(super) fn char_col_to_byte_col(line_text: &str, char_col: i32) -> i32 {
        if char_col <= 0 {
            return 0;
        }

        let char_col = char_col as usize;
        let mut byte_count = 0;

        for (i, ch) in line_text.chars().enumerate() {
            if i >= char_col {
                break;
            }
            byte_count += ch.len_utf8();
        }

        byte_count as i32
    }

    /// Sync cursor position from Godot editor to Neovim
    pub(super) fn sync_cursor_to_neovim(&mut self) {
        if self.current_commands_pending() {
            self.pending_cursor_sync = true;
            return;
        }
        self.pending_cursor_sync = false;
        // Skip if buffer not yet initialized (e.g., during hot reload)
        if self.sync_manager.get_line_count() == 0 {
            crate::verbose_print!(
                "[godot-neovim] sync_cursor_to_neovim: Buffer not initialized, skipping"
            );
            return;
        }

        // First gather data from editor
        let (line, char_col, byte_col) = {
            let Some(ref editor) = self.current_editor else {
                crate::verbose_print!("[godot-neovim] sync_cursor_to_neovim: No current editor");
                return;
            };
            // Get cursor from Godot (0-indexed, character position)
            let line = editor.get_caret_line();
            let char_col = editor.get_caret_column();
            // Convert character column to byte column for Neovim
            let line_text = editor.get_line(line).to_string();
            let byte_col = Self::char_col_to_byte_col(&line_text, char_col);
            (line, char_col, byte_col)
        };

        // Neovim uses 1-indexed lines, 0-indexed byte columns
        let mut nvim_line = (line + 1) as i64;
        let nvim_col = byte_col as i64;

        // Clamp line to Neovim buffer range (use cached line count for performance)
        let nvim_line_count = self.sync_manager.get_line_count() as i64;
        let clamped = nvim_line_count > 0 && nvim_line > nvim_line_count;
        if clamped {
            nvim_line = nvim_line_count;

            // Skip if we've already synced to this clamped line (prevents loop with different columns)
            if self.last_nvim_synced_line == nvim_line {
                // Still update last_synced_cursor to prevent on_caret_changed from calling us again
                // Use character column (what Godot uses) for comparison
                self.last_synced_cursor = (line as i64, char_col as i64);
                return;
            }

            crate::verbose_print!(
                "[godot-neovim] Clamping line {} to Neovim max {}",
                nvim_line,
                nvim_line_count
            );

            // Update last_synced_cursor to prevent immediate re-trigger
            self.last_synced_cursor = (line as i64, char_col as i64);
        }

        crate::verbose_print!(
            "[godot-neovim] Syncing cursor to Neovim: line={}, byte_col={} (char_col={})",
            nvim_line,
            nvim_col,
            char_col
        );

        // Now access Neovim - access field directly to allow borrowing other fields
        let neovim_ref = match self.current_editor_type {
            super::EditorType::Shader => self.shader_neovim.as_ref(),
            _ => self.script_neovim.as_ref(),
        };
        let Some(neovim) = neovim_ref else {
            crate::verbose_print!("[godot-neovim] sync_cursor_to_neovim: No neovim");
            return;
        };

        let Ok(client) = neovim.try_lock() else {
            crate::verbose_print!("[godot-neovim] sync_cursor_to_neovim: Failed to lock");
            return;
        };

        let cursor_result = client.set_cursor(nvim_line, nvim_col);
        // Release lock before potentially showing dialog
        drop(client);

        if let Err(e) = cursor_result {
            if e.requires_recovery() && self.record_connection_failure() {
                self.show_recovery_dialog();
            }
            godot_error!("[godot-neovim] Failed to sync cursor: {}", e);
        }

        // Update tracking
        // Only track last_nvim_synced_line when clamping (to prevent repeated clamping)
        // Reset to -1 for normal syncs so next clamp will work
        self.last_nvim_synced_line = if clamped { nvim_line } else { -1 };
        let final_line = if clamped { nvim_line - 1 } else { line as i64 };
        // Store character column (what Godot uses) for cursor tracking
        self.current_cursor = (final_line, char_col as i64);
    }

    /// Send keys to Neovim via unbounded channel (never blocks, never drops keys)
    /// Keys are processed in order by a dedicated task
    /// State updates come via redraw events (mode_change, grid_cursor_goto)
    ///
    /// If Insert mode exit is in progress (is_exiting_insert_mode), keys are
    /// buffered in pending_keys_after_exit and sent together after exit completes.
    /// This prevents key loss during mode transitions (vscode-neovim style).
    pub(super) fn send_keys(&mut self, keys: &str) -> bool {
        if self.pending_neovim_switch {
            self.pending_switch_input
                .push(super::async_commands::PendingInput::Keys(keys.to_owned()));
            return true;
        }
        crate::verbose_print!("[godot-neovim] send_keys: {}", keys);

        // Clear user_cursor_sync flag when sending keys
        // This ensures Neovim's cursor updates are applied after keyboard input
        // (user_cursor_sync is set by mouse click to prevent viewport override)
        self.user_cursor_sync = false;

        // Track the visual submode at send time. mode_change redraw events
        // report all of v/V/Ctrl-V as "visual", so this is the only reliable
        // signal. The dispatch path also sets this from InputEventKey, but
        // keys can arrive here directly (GDScript action_send_keys, macros).
        match keys {
            "v" => self.visual_mode_type = 'v',
            "V" => self.visual_mode_type = 'V',
            "<C-v>" => self.visual_mode_type = '\x16',
            _ => {}
        }

        // nvim_input parses "<...>" notation, so a bare "<" is an incomplete
        // special key: it returns 0 bytes written and the key is silently
        // dropped (breaking << unindent). Escape it as "<lt>".
        let keys = if keys == "<" { "<lt>" } else { keys };

        // If exiting Insert mode, buffer keys to be sent after exit completes
        // This prevents key loss during the sync process (vscode-neovim style)
        if self.is_exiting_insert_mode {
            crate::verbose_print!(
                "[godot-neovim] Buffering key during Insert mode exit: {}",
                keys
            );
            self.pending_keys_after_exit.push_str(keys);
            return true;
        }

        // Send keys via channel (lock scope limited to channel send only)
        {
            let Some(neovim) = self.get_current_neovim() else {
                crate::verbose_print!("[godot-neovim] No neovim");
                return false;
            };

            // Try to get lock - channel send is instant so lock contention is minimal
            let Ok(client) = neovim.try_lock() else {
                // Even if lock fails, we can't queue without access to the channel
                // This should be rare since channel send is non-blocking
                crate::verbose_print!("[godot-neovim] Mutex busy, key may be lost: {}", keys);
                return false;
            };

            // Send keys via unbounded channel (never blocks, never drops)
            if !client.send_key_via_channel(keys) {
                godot_error!("[godot-neovim] Failed to queue keys via channel");
                return false;
            }
        }
        // Lock released here

        // Track key send time for no-response detection
        self.last_key_send_time = Some(std::time::Instant::now());
        self.pending_key_count += 1;

        crate::verbose_print!("[godot-neovim] Key queued via channel: {}", keys);

        // Emit signal for GDScript key sequence display
        self.base_mut()
            .emit_signal("key_sent", &[keys.to_variant()]);

        // Note: Modified flag sync is now event-driven via BufModifiedSet autocmd
        // No need to set pending_modified_sync here

        true
    }

    /// Send Escape to Neovim and force mode to normal
    /// Uses vscode-neovim style: buffers keys pressed during exit and sends them together
    pub(super) fn send_escape(&mut self) {
        use crate::neovim::BufEvent;

        self.insert_escape_pending = None;

        crate::verbose_print!("[godot-neovim] send_escape");

        // Leaving insert/replace mode invalidates a pending <C-r> register
        // capture — without this, the stale flag would silently consume the
        // first key of the next insert session as a register name.
        self.pending_insert_register = false;

        // Cancel code completion popup if open
        if let Some(ref mut editor) = self.current_editor {
            editor.cancel_code_completion();
        }

        // Set flag to buffer any keys pressed during the exit process
        // This prevents key loss when user types quickly after pressing Escape
        // Check for both short ("i", "R") and long ("insert", "replace") mode names
        let was_insert = matches!(self.current_mode.as_str(), "i" | "insert" | "R" | "replace");
        if was_insert {
            self.is_exiting_insert_mode = true;
            self.pending_keys_after_exit.clear();
            crate::verbose_print!("[godot-neovim] Exiting Insert mode - buffering enabled");
        }

        // Save cursor position BEFORE any sync (buffer sync may trigger events that move cursor)
        let saved_cursor = self
            .current_editor
            .as_ref()
            .map(|editor| (editor.get_caret_line(), editor.get_caret_column()));

        // For gi command support: sync buffer and cursor BEFORE sending Escape
        // This way Neovim will set '^' mark at the correct position when exiting insert mode
        if was_insert {
            // Sync buffer from Godot to Neovim (user was typing in Godot)
            // Use keep_undo variant to preserve undo history so 'u' works
            self.sync_buffer_to_neovim_keep_undo();

            // Set Neovim cursor to Godot's cursor position before Escape
            // This ensures Neovim's '^' mark is set at the right location
            if let Some((line, col)) = saved_cursor {
                if let Some(ref mut editor) = self.current_editor {
                    let line_text = editor.get_line(line).to_string();
                    // Convert character column to byte column for Neovim
                    let byte_col = Self::char_col_to_byte_col(&line_text, col);
                    if let Some(neovim) = self.get_current_neovim() {
                        if let Ok(client) = neovim.try_lock() {
                            // nvim_win_set_cursor uses 1-indexed line, 0-indexed byte column
                            let nvim_line = (line + 1) as i64;
                            let nvim_col = byte_col as i64;
                            let _ = client.set_cursor(nvim_line, nvim_col);
                            crate::verbose_print!(
                                "[godot-neovim] Set Neovim cursor to ({}, {}) before Escape for gi (char_col={}, byte_col={})",
                                nvim_line,
                                nvim_col,
                                col,
                                byte_col
                            );
                        }
                    }
                }
            }
        }

        // Send Escape to Neovim via channel
        // Neovim will automatically set '^' mark at current cursor position
        let escape_result = {
            let neovim_ref = match self.current_editor_type {
                super::EditorType::Shader => self.shader_neovim.as_ref(),
                _ => self.script_neovim.as_ref(),
            };
            let Some(neovim) = neovim_ref else {
                self.is_exiting_insert_mode = false;
                return;
            };

            let Ok(client) = neovim.try_lock() else {
                self.is_exiting_insert_mode = false;
                return;
            };

            client.send_key_via_channel("<Esc>")
        };

        if !escape_result {
            godot_error!("[godot-neovim] Failed to send Escape");
            self.is_exiting_insert_mode = false;
            return;
        }

        // For non-insert modes, sync buffer after Escape
        if !was_insert {
            self.sync_buffer_to_neovim_keep_undo();
        }

        // Process any buffer events triggered by sync_buffer_to_neovim
        // to prevent them from moving cursor later
        let buf_events: Vec<BufEvent> = {
            let neovim_ref = match self.current_editor_type {
                super::EditorType::Shader => self.shader_neovim.as_ref(),
                _ => self.script_neovim.as_ref(),
            };
            if let Some(neovim) = neovim_ref {
                if let Ok(client) = neovim.try_lock() {
                    // Drain buffer events (they're echoes of our sync)
                    if client.has_buf_events() {
                        let events_arc = client.get_buf_events();
                        let result = if let Ok(mut events_guard) = events_arc.try_lock() {
                            client.clear_buf_events_flag();
                            events_guard.drain(..).collect()
                        } else {
                            Vec::new()
                        };
                        result
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        };

        // Discard buffer events as echoes (but still update changedtick)
        for event in buf_events {
            match event {
                BufEvent::Lines(buf_lines_event) => {
                    // Ignore content - this is echo from our sync
                    // But still update changedtick to keep sync state valid
                    self.sync_manager
                        .on_nvim_changedtick(buf_lines_event.changedtick);
                    crate::verbose_print!(
                        "[godot-neovim] Ignoring sync echo: lines {}..{} (tick={})",
                        buf_lines_event.first_line,
                        buf_lines_event.last_line,
                        buf_lines_event.changedtick
                    );
                }
                BufEvent::ChangedTick { tick, .. } => {
                    self.sync_manager.on_nvim_changedtick(tick);
                }
                BufEvent::Detach { buf } => {
                    crate::verbose_print!("[godot-neovim] Buffer {} detached", buf);
                    self.sync_manager.set_attached(false);
                }
                BufEvent::LineNumbers { absolute, relative } => {
                    self.update_line_numbers(absolute, relative)
                }
                BufEvent::ModifiedChanged { .. } => {
                    // Ignore during escape - this is from our sync, not user edit
                }
                BufEvent::BufEnter { path, .. } => {
                    // Neovim switched to a different buffer
                    self.sync_godot_script_tab(&path);
                }
                BufEvent::SaveBuffer => {
                    // :w command - process even during escape
                    self.cmd_save();
                }
                BufEvent::CloseBuffer { bang, all } => {
                    // :q/:qa command - process even during escape
                    if all {
                        self.cmd_close_all();
                    } else if bang {
                        self.cmd_close_discard();
                    } else {
                        self.cmd_close();
                    }
                }
                BufEvent::SaveAndClose => {
                    // :wq command - process even during escape
                    self.cmd_save_and_close();
                }
                BufEvent::SaveAllAndClose => {
                    // :wqa command - process even during escape
                    self.cmd_save_all();
                    self.cmd_close_all();
                }
            }
        }

        // Restore cursor position in Godot after handling buffer events
        if let Some((line, col)) = saved_cursor {
            if let Some(ref mut editor) = self.current_editor {
                self.last_synced_cursor = (line as i64, col as i64);
                editor.set_caret_line(line);
                editor.set_caret_column(col);
            }
            self.current_cursor = (line as i64, col as i64);
        }

        // Sync cursor to Neovim (for non-insert mode exits)
        if !was_insert {
            self.sync_cursor_to_neovim();
        }

        // Force mode to normal (ESC always returns to normal mode)
        self.current_mode = "n".to_string();

        // Clear all pending states (Escape cancels everything)
        self.clear_last_key();
        self.pending_char_op = None;
        self.pending_mark_op = None;
        self.pending_macro_op = None;
        self.selected_register = None;
        self.count_buffer.clear();

        // Clear any visual selection
        self.clear_visual_selection();

        // Display cursor position (convert 0-indexed to 1-indexed for display)
        let display_cursor = (self.current_cursor.0 + 1, self.current_cursor.1);
        self.update_mode_display_with_cursor("n", Some(display_cursor));

        // Send any keys that were buffered during the exit process (vscode-neovim style)
        // This must be done AFTER exit is complete to ensure they're processed in Normal mode
        if self.is_exiting_insert_mode && !self.pending_keys_after_exit.is_empty() {
            let buffered_keys = std::mem::take(&mut self.pending_keys_after_exit);
            crate::verbose_print!(
                "[godot-neovim] Sending buffered keys after Insert mode exit: {}",
                buffered_keys
            );
            if let Some(neovim) = self.get_current_neovim() {
                if let Ok(client) = neovim.try_lock() {
                    let _ = client.send_key_via_channel(&buffered_keys);
                }
            }
        }
        self.is_exiting_insert_mode = false;

        crate::verbose_print!("[godot-neovim] Escaped to normal mode, buffer synced");
    }

    /// Process pending updates from Neovim redraw events
    // Apply one frame in dependency order: collect notifications without holding
    // the client lock during Godot calls, update liveness, apply text changes,
    // then resolve mode/cursor/viewport changes. Cursor movement must precede
    // visual selection because Godot's caret updates can clear the selection.
    pub(super) fn process_neovim_updates(&mut self) {
        use crate::neovim::BufEvent;

        // Note: Neovim UI resize is handled by resized signal (on_editor_resized)
        // No need to poll here

        // Check if current_editor is still valid before processing
        // This prevents use-after-free when switching scripts
        if let Some(ref editor) = self.current_editor {
            if !editor.is_instance_valid() {
                crate::verbose_print!("[godot-neovim] current_editor is no longer valid, clearing");
                self.current_editor = None;
                return;
            }
        }

        // Collect data from Neovim while holding lock, then release and process
        let (state_from_redraw, buf_events, viewport_change, debug_messages, keys_acked) = {
            let Some(neovim) = self.get_current_neovim() else {
                return;
            };

            let Ok(client) = neovim.try_lock() else {
                return;
            };

            if client.rpc_timed_out() {
                drop(client);
                if !self.recovery_dialog_open {
                    self.show_recovery_dialog();
                }
                return;
            }

            // Collect buffer events
            let buf_events: Vec<BufEvent> = if client.has_buf_events() {
                let events_arc = client.get_buf_events();
                let result = if let Ok(mut events_guard) = events_arc.try_lock() {
                    client.clear_buf_events_flag();
                    events_guard.drain(..).collect()
                } else {
                    Vec::new()
                };
                result
            } else {
                Vec::new()
            };

            // Get state from redraw events (mode_change, grid_cursor_goto)
            // This is non-blocking and doesn't make RPC calls
            let state_from_redraw = client.take_state();
            if let Some((ref mode, cursor)) = state_from_redraw {
                crate::verbose_print!(
                    "[godot-neovim] State from redraw: mode={}, cursor=({}, {})",
                    mode,
                    cursor.0,
                    cursor.1
                );
            }

            // Get viewport changes (win_viewport events)
            let viewport_change = client.take_viewport();

            // Get debug messages from Lua
            let debug_messages = client.take_debug_messages();

            // Keys this client's main loop confirmed since last frame. Advances
            // even when a key changes nothing on screen (no-op motion at EOF),
            // but stalls on a genuine main-loop hang — see connection.rs.
            let keys_acked = client.take_keys_processed_delta();

            (
                state_from_redraw,
                buf_events,
                viewport_change,
                debug_messages,
                keys_acked,
            )
        };
        // Lock is now released

        // Print debug messages to Godot Output panel
        for msg in debug_messages {
            godot_print!("[godot-neovim] {}", msg);
        }

        // Check for response from Neovim (any state/viewport update counts as response)
        let got_response =
            state_from_redraw.is_some() || viewport_change.is_some() || !buf_events.is_empty();

        if got_response {
            // Got response, reset pending key tracking
            self.pending_key_count = 0;
            self.last_key_send_time = None;
        } else if keys_acked > 0 {
            // No visible change, but Neovim's main loop confirmed processing
            // keys (each ack requires a deferred eval round-trip) — it is alive
            // even though the keys were no-ops (e.g. `j` at the last line, #75).
            // Subtract only the acked keys so partial progress does not disarm
            // the watchdog while other keys are still stuck in the queue.
            // May over-subtract for channel sends that bypass send_keys
            // (send_escape, pending_keys_after_exit) — saturating_sub keeps
            // that benign, and those acks are genuine life signs anyway.
            self.pending_key_count = self
                .pending_key_count
                .saturating_sub(u32::try_from(keys_acked).unwrap_or(u32::MAX));
            if self.pending_key_count == 0 {
                self.last_key_send_time = None;
            } else {
                // Fresh sign of life: restart the no-response window for the
                // keys that remain pending.
                self.last_key_send_time = Some(std::time::Instant::now());
            }
        } else if let Some(send_time) = self.last_key_send_time {
            // No response - check if we've been waiting too long
            use crate::neovim::TIMEOUT_RECOVERY_WINDOW_SECS;
            let elapsed = send_time.elapsed();
            let no_response_threshold =
                std::time::Duration::from_secs(TIMEOUT_RECOVERY_WINDOW_SECS);

            // If pending keys and no response for threshold time, treat as timeout
            // This is a clear indication that Neovim is unresponsive, so show dialog directly
            if self.pending_key_count >= 3
                && elapsed >= no_response_threshold
                && !self.current_commands_pending()
            {
                crate::verbose_print!(
                    "[godot-neovim] No response for {} keys over {:?} - triggering recovery",
                    self.pending_key_count,
                    elapsed
                );
                self.pending_key_count = 0;
                self.last_key_send_time = None;
                // Clear timeout timestamps and show dialog directly
                // (no need for 3-strike rule when we have clear evidence of no response)
                self.reset_timeout_counter();
                if !self.recovery_dialog_open {
                    self.show_recovery_dialog();
                }
            }
        }

        // Process buffer events
        for event in buf_events {
            match event {
                BufEvent::Lines(buf_lines_event) => {
                    if let Some(change) = self.sync_manager.on_nvim_buf_lines(buf_lines_event) {
                        self.apply_nvim_change(&change);
                    }
                }
                BufEvent::ChangedTick { tick, .. } => {
                    self.sync_manager.on_nvim_changedtick(tick);
                }
                BufEvent::Detach { buf } => {
                    crate::verbose_print!("[godot-neovim] Buffer {} detached", buf);
                    self.sync_manager.set_attached(false);
                }
                BufEvent::LineNumbers { absolute, relative } => {
                    self.update_line_numbers(absolute, relative)
                }
                BufEvent::ModifiedChanged { modified, .. } => {
                    crate::verbose_print!("[godot-neovim] Buffer modified changed: {}", modified);
                    // If Neovim says buffer is not modified, clear Godot's dirty flag
                    if !modified {
                        if let Some(ref mut editor) = self.current_editor {
                            editor.tag_saved_version();
                            crate::verbose_print!(
                                "[godot-neovim] Cleared Godot dirty flag (undo to unmodified)"
                            );
                        }
                    }
                }
                BufEvent::BufEnter { path, .. } => {
                    // Neovim switched to a different buffer (e.g., via Ctrl+O/Ctrl+I jump)
                    // Check if Godot needs to switch script tabs
                    self.sync_godot_script_tab(&path);
                }
                BufEvent::SaveBuffer => {
                    // :w command from Neovim - save current file
                    self.cmd_save();
                }
                BufEvent::CloseBuffer { bang, all } => {
                    // :q/:qa command from Neovim - close tab(s)
                    if all {
                        self.cmd_close_all();
                    } else if bang {
                        self.cmd_close_discard();
                    } else {
                        self.cmd_close();
                    }
                }
                BufEvent::SaveAndClose => {
                    // :wq command from Neovim - save and close
                    self.cmd_save_and_close();
                }
                BufEvent::SaveAllAndClose => {
                    // :wqa command from Neovim - save all and close all
                    self.cmd_save_all();
                    self.cmd_close_all();
                }
            }
        }

        // Track visual mode state for use in both redraw and viewport_change processing
        // Initialize from current mode - this handles cases where H/M/L are pressed in visual mode
        // without triggering a mode_change event (is_visual would otherwise stay false)
        let mut is_visual = Self::is_visual_mode(&self.current_mode);
        let mut was_visual = is_visual;
        // Use visual_mode_type since Neovim returns "visual" for all visual modes
        let mut visual_line_mode = self.visual_mode_type == 'V';

        // Track insert mode state for viewport_change processing
        // Used to skip cursor sync while in insert mode (Godot controls cursor)
        let mut is_insert = self.is_insert_mode() || self.is_replace_mode();
        let mut entering_insert = false;

        // Process state update from redraw events
        if let Some((ref mode, cursor)) = state_from_redraw {
            let old_mode = self.current_mode.clone();
            self.current_mode = mode.clone();

            // Check if entering/leaving insert/replace mode
            // Update outer variables for use in viewport_change processing
            is_insert = mode == "i" || mode == "insert" || mode == "R" || mode == "replace";
            let was_insert =
                old_mode == "i" || old_mode == "insert" || old_mode == "R" || old_mode == "replace";
            entering_insert = is_insert && !was_insert;
            let leaving_insert = was_insert && !is_insert;

            // Insert/replace mode ended on the Neovim side (e.g. InsertLeave
            // from a command, not an Esc keypress in Godot) — drop any pending
            // <C-r> register capture so it cannot consume the first key of the
            // next insert session.
            if leaving_insert {
                self.pending_insert_register = false;
            }

            // Check if entering/leaving visual mode
            was_visual = Self::is_visual_mode(&old_mode);
            is_visual = Self::is_visual_mode(mode);
            // Use visual_mode_type since Neovim returns "visual" for all visual modes
            visual_line_mode = self.visual_mode_type == 'V';
            let entering_visual = is_visual && !was_visual;
            let leaving_visual = was_visual && !is_visual;

            // Check if in operator-pending mode (d, c, y, etc. waiting for motion)
            // In operator-pending mode, grid_cursor_goto returns screen-relative position
            let was_operator_pending =
                Self::is_operator_pending_mode(&old_mode) && !Self::is_operator_pending_mode(mode);
            let is_operator_pending = Self::is_operator_pending_mode(mode);

            // Only sync cursor from grid_cursor_goto if no viewport_change
            // When ext_multigrid is enabled, grid_cursor_goto gives screen position,
            // while win_viewport gives accurate buffer position
            // IMPORTANT: Skip cursor sync during mode transitions (insert/visual) without viewport_change
            // because grid_cursor_goto gives screen-relative position which is wrong
            // Also skip after buffer switch until we receive viewport change
            // Also skip in operator-pending mode (d, c, y waiting for motion)
            // Also skip when leaving operator-pending mode (e.g., after yL completes)
            // Also skip when user_cursor_sync is set (mouse click in progress)
            let skip_grid_cursor = entering_insert
                || leaving_insert
                || entering_visual
                || leaving_visual
                || is_operator_pending
                || was_operator_pending
                || self.skip_grid_cursor_after_switch
                || self.user_cursor_sync;
            if viewport_change.is_none() && !skip_grid_cursor {
                self.current_cursor = cursor;

                // Update mode display
                let display_cursor = (cursor.0 + 1, cursor.1);
                self.update_mode_display_with_cursor(mode, Some(display_cursor));

                // Sync cursor to Godot editor
                self.sync_cursor_from_grid(cursor);
            }

            // Update mode display during mode transitions using current_cursor
            // (grid_cursor_goto is wrong during transitions, use last known buffer position)
            if skip_grid_cursor && viewport_change.is_none() {
                let display_cursor = (self.current_cursor.0 + 1, self.current_cursor.1);
                self.update_mode_display_with_cursor(mode, Some(display_cursor));

                // For visual mode entry, also sync Godot caret to current_cursor
                // This is needed for editor.select() to work correctly
                if entering_visual {
                    self.sync_cursor_from_grid(self.current_cursor);
                }
            }

            // Clear pending key state when entering Insert/Replace/Visual mode
            // This prevents 'v' from being treated as a pending operator
            if entering_insert || entering_visual {
                self.clear_last_key();
            }

            // If entering insert mode but no viewport_change in this frame, set a flag so
            // the NEXT frame's viewport_change still syncs the cursor once (handles cw, ciw,
            // etc. where the mode_change and buf_lines+viewport arrive in separate frames).
            // When entering_insert and viewport_change arrive together, the else branch in
            // viewport_change processing will clear the flag itself.
            if entering_insert && viewport_change.is_none() {
                self.pending_insert_cursor_sync = true;
            }

            // Visual selection update (only when no viewport_change)
            // When viewport_change is present, we must update visual selection AFTER
            // sync_cursor_from_grid, otherwise the cursor sync will clear the selection
            if viewport_change.is_none() {
                if is_visual {
                    self.syncing_from_grid = true;
                    if visual_line_mode {
                        self.update_visual_line_selection();
                    } else {
                        self.update_visual_selection();
                    }
                    self.syncing_from_grid = false;
                } else if was_visual {
                    self.clear_visual_selection();
                }
            }
        }

        // Apply viewport changes from Neovim (zz, zt, zb, Ctrl+F, Ctrl+B, etc.)
        // win_viewport provides both viewport position and cursor position in buffer coordinates
        if let Some((topline, botline, curline, curcol)) = viewport_change {
            // Clear skip_grid_cursor_after_switch flag - we now have valid viewport data
            self.skip_grid_cursor_after_switch = false;

            // Use curline/curcol from win_viewport for cursor sync
            // This is more accurate than grid_cursor_goto which gives screen position
            let cursor = (curline, curcol);
            self.current_cursor = cursor;

            // Skip viewport sync if this was triggered by user cursor change (click)
            // to prevent Neovim from overriding user's scroll position
            if self.user_cursor_sync {
                self.user_cursor_sync = false;
                crate::verbose_print!(
                    "[godot-neovim] Skipping viewport sync (user cursor sync): topline={}",
                    topline
                );

                // Still update mode display even when skipping viewport sync
                let display_cursor = (curline + 1, curcol);
                if let Some((ref mode, _)) = state_from_redraw {
                    self.update_mode_display_with_cursor(mode, Some(display_cursor));
                }
            } else if is_insert && !entering_insert && !self.pending_insert_cursor_sync {
                // Skip cursor sync while in insert mode (after initial entry)
                // Godot controls cursor during insert mode, syncing would override user's position
                // and cause typed characters to appear in reverse order
                // Only entering_insert (or pending_insert_cursor_sync for cross-frame entry like cw)
                // allows cursor sync to position cursor at the operation's insertion point.
                crate::verbose_print!(
                    "[godot-neovim] Skipping cursor sync (in insert mode): cursor=({}, {})",
                    curline,
                    curcol
                );

                // Still apply viewport for scroll position
                self.apply_viewport_from_neovim(topline);

                // Update mode display
                let display_cursor = (curline + 1, curcol);
                if let Some((ref mode, _)) = state_from_redraw {
                    self.update_mode_display_with_cursor(mode, Some(display_cursor));
                }
            } else {
                // Clear pending_insert_cursor_sync since we're about to sync the cursor
                self.pending_insert_cursor_sync = false;
                // Set cursor FIRST - this may trigger Godot's auto-scroll
                self.sync_cursor_from_grid(cursor);

                // Then set viewport - this OVERRIDES any auto-scroll from cursor setting
                self.apply_viewport_from_neovim(topline);

                // Update mode display with buffer position
                let display_cursor = (curline + 1, curcol);
                if let Some((ref mode, _)) = state_from_redraw {
                    self.update_mode_display_with_cursor(mode, Some(display_cursor));
                }

                // Visual selection update AFTER cursor sync when viewport_change is present
                // This prevents cursor sync from clearing the selection
                // Note: is_visual and was_visual were set in the redraw block above
                if is_visual {
                    self.syncing_from_grid = true;
                    if visual_line_mode {
                        self.update_visual_line_selection();
                    } else {
                        self.update_visual_selection();
                    }
                    self.syncing_from_grid = false;
                } else if was_visual {
                    self.clear_visual_selection();
                }

                crate::verbose_print!(
                    "[godot-neovim] win_viewport cursor: ({}, {})",
                    curline,
                    curcol
                );

                // Debug: Compare win_viewport cursor with nvim_win_get_cursor
                // This helps identify if the issue is with win_viewport or Neovim itself
                if let Some(neovim) = self.get_current_neovim() {
                    if let Ok(client) = neovim.try_lock() {
                        if let Ok((api_line, api_col)) = client.get_cursor() {
                            // api_line is 1-indexed, curline is 0-indexed
                            if api_line - 1 != curline || api_col != curcol {
                                crate::verbose_print!(
                                    "[godot-neovim] CURSOR MISMATCH: win_viewport=({}, {}), nvim_win_get_cursor=({}, {})",
                                    curline,
                                    curcol,
                                    api_line - 1,
                                    api_col
                                );
                            }
                        }
                    }
                }

                // Ctrl+B cursor correction for ext_multigrid
                // When at end of file, Neovim reports wrong viewport height (e.g., 2 lines instead of 33),
                // causing cursor to barely move. Correct by moving cursor to top of viewport.
                if self.pending_page_up_correction {
                    self.pending_page_up_correction = false;

                    let viewport_height = botline - topline;
                    // Check if cursor is near bottom of viewport (within last 3 lines)
                    if curline > topline + viewport_height - 3 {
                        // Move cursor to near top of viewport
                        // At file beginning (topline=0): move to line 0
                        // Otherwise: move to 2 lines from top
                        let corrected_line = if topline == 0 { 0 } else { topline + 2 };
                        crate::verbose_print!(
                            "[godot-neovim] Ctrl+B cursor correction: {} -> {} (topline={}, botline={})",
                            curline,
                            corrected_line,
                            topline,
                            botline
                        );

                        // Update internal cursor state
                        self.current_cursor = (corrected_line, curcol);

                        // Sync corrected cursor to Godot editor
                        self.sync_cursor_from_grid((corrected_line, curcol));

                        // Sync corrected cursor to Neovim
                        if let Some(neovim) = self.get_current_neovim() {
                            if let Ok(client) = neovim.try_lock() {
                                // set_cursor expects 1-indexed line
                                let _ = client.set_cursor(corrected_line + 1, curcol);
                            }
                        }

                        // Update mode display with corrected position
                        let display_cursor = (corrected_line + 1, curcol);
                        if let Some((ref mode, _)) = state_from_redraw {
                            self.update_mode_display_with_cursor(mode, Some(display_cursor));
                        }
                    }
                }
            }
        }
    }

    /// Apply viewport (scroll position) from Neovim to Godot editor
    /// topline is the first visible line (0-indexed)
    fn apply_viewport_from_neovim(&mut self, topline: i64) {
        // Skip if mouse selection is being synced (preserve user's viewport)
        if self.mouse_selection_syncing {
            crate::verbose_print!(
                "[godot-neovim] Skipping viewport sync (mouse selection syncing): topline={}",
                topline
            );
            return;
        }

        let Some(ref mut editor) = self.current_editor else {
            return;
        };

        // Validate topline is within editor bounds
        // This can happen during cross-buffer jumps when BufEnter triggers tab switch
        // but win_viewport arrives before Godot tab switch completes
        let line_count = editor.get_line_count();
        if topline >= line_count as i64 {
            crate::verbose_print!(
                "[godot-neovim] Skipping viewport sync (topline {} >= line_count {})",
                topline,
                line_count
            );
            return;
        }

        crate::verbose_print!(
            "[godot-neovim] Applying viewport from Neovim: topline={}",
            topline
        );

        // Use set_line_as_first_visible for direct control of which line is at the top
        // This is more reliable than set_v_scroll which uses pixel values
        editor.set_line_as_first_visible(topline as i32);
    }

    /// Apply a change from Neovim to Godot editor
    fn apply_nvim_change(&mut self, change: &crate::sync::DocumentChange) {
        crate::verbose_print!(
            "[godot-neovim] Applying nvim change: lines {}..{} -> {} new lines",
            change.first_line,
            change.last_line,
            change.new_lines.len()
        );

        // Set flag to prevent echo back to Neovim
        self.sync_manager.begin_nvim_change();

        // Prevent caret_changed from syncing Godot's cursor back to Neovim while
        // we are modifying the buffer. Buffer edits (remove_line_at, insert_line_at,
        // set_text) cause Godot to reposition the caret automatically, and without
        // this guard that stale position would be sent to Neovim, overriding the
        // correct post-change cursor that Neovim sends separately (e.g. cc → col 0).
        self.syncing_from_grid = true;

        // Scope the editor borrow: the deferred cleanup at the end needs &mut self.
        if let Some(ref mut editor) = self.current_editor {
            // Cancel code completion popup before modifying buffer
            // This prevents "Index p_from_column = -1 is out of bounds" error
            // when completion is active and buffer changes invalidate cursor position
            editor.cancel_code_completion();

            let line_count = editor.get_line_count() as i64;
            let first = change.first_line.max(0) as i32;
            let last = if change.last_line < 0 {
                line_count as i32
            } else {
                change.last_line as i32
            };

            // For full buffer replacement (first=0 and replacing ALL lines),
            // use set_text directly to avoid line count drift issues
            // Note: Only treat as full replacement when replacing the entire buffer
            let is_full_replacement = first == 0 && last as i64 >= line_count;

            if is_full_replacement && !change.new_lines.is_empty() {
                // Full buffer replacement: use set_text for reliability
                let new_text = change.new_lines.join("\n");
                editor.set_text(&new_text);
            } else if change.new_lines.is_empty() {
                // Deletion: remove lines from first to last
                let safe_last = last.min(editor.get_line_count());
                for line in (first..safe_last).rev() {
                    if line < editor.get_line_count() {
                        editor.remove_line_at(line);
                    }
                }
            } else if first == last {
                // Insertion: insert new lines at first position
                let current_line_count = editor.get_line_count();
                if first >= current_line_count {
                    // Appending at end of buffer: use set_text since insert_line_at is out of bounds
                    let text = editor.get_text().to_string();
                    let new_lines_text = change.new_lines.join("\n");
                    // An empty get_text() still represents one (empty) line, so
                    // appending always needs the "\n" separator — treating "" as
                    // "no lines" would drop the appended line (o on empty buffer).
                    let new_text = if text.ends_with('\n') {
                        format!("{}{}", text, new_lines_text)
                    } else {
                        format!("{}\n{}", text, new_lines_text)
                    };
                    editor.set_text(&new_text);
                } else {
                    // Insert within buffer
                    for (i, line_text) in change.new_lines.iter().enumerate() {
                        let insert_at = first + i as i32;
                        editor.insert_line_at(insert_at, line_text);
                    }
                }
            } else {
                // Partial replacement: delete old lines, insert new lines
                let safe_last = last.min(editor.get_line_count());
                // First, delete old lines (in reverse to maintain indices)
                for line in (first..safe_last).rev() {
                    if line < editor.get_line_count() {
                        editor.remove_line_at(line);
                    }
                }
                // Then, insert new lines
                for (i, line_text) in change.new_lines.iter().enumerate() {
                    let insert_at = first + i as i32;
                    if insert_at >= editor.get_line_count() {
                        // Need to append remaining lines
                        let text = editor.get_text().to_string();
                        let remaining_lines: Vec<&str> =
                            change.new_lines[i..].iter().map(|s| s.as_str()).collect();
                        let new_lines_text = remaining_lines.join("\n");
                        let new_text = if text.ends_with('\n') || text.is_empty() {
                            format!("{}{}", text, new_lines_text)
                        } else {
                            format!("{}\n{}", text, new_lines_text)
                        };
                        editor.set_text(&new_text);
                        break;
                    }
                    editor.insert_line_at(insert_at, line_text);
                }
            }

            // Record Godot's caret position right after the buffer edit so that the deferred
            // caret_changed (Godot's TextEdit queues the signal via call_deferred) fires with
            // last_synced_cursor already matching the transient caret. Without this, on_caret_changed
            // would call sync_cursor_to_neovim() with Godot's auto-moved caret, overriding the
            // correct cursor that Neovim sends separately via win_viewport → sync_cursor_from_grid().
            let after_line = editor.get_caret_line() as i64;
            let after_col = editor.get_caret_column() as i64;
            self.last_synced_cursor = (after_line, after_col);
        }

        self.syncing_from_grid = false;

        // Do NOT clear changed_by_nvim synchronously: Godot's TextEdit emits
        // text_changed via call_deferred — after this function returns — so a
        // synchronous clear would mean on_text_changed_for_insert_sync always
        // observes the flag already cleared and pushes Neovim's own change
        // straight back (echo loop + cursor override). Deferred calls flush
        // FIFO, so this clear runs after the queued text_changed emission.
        self.base_mut()
            .call_deferred("_end_nvim_change_deferred", &[]);
    }

    /// Convert byte column to character column for a given line
    /// Neovim uses byte positions, Godot uses character positions
    /// For multi-byte characters (e.g., Japanese), this conversion is essential
    pub(super) fn byte_col_to_char_col(line_text: &str, byte_col: i32) -> i32 {
        if byte_col <= 0 {
            return 0;
        }

        let byte_col = byte_col as usize;
        let mut char_count = 0;
        let mut byte_count = 0;

        for ch in line_text.chars() {
            if byte_count >= byte_col {
                break;
            }
            byte_count += ch.len_utf8();
            char_count += 1;
        }

        char_count
    }

    /// Sync cursor from Neovim grid position to Godot editor
    pub(super) fn sync_cursor_from_grid(&mut self, cursor: (i64, i64)) {
        let Some(ref mut editor) = self.current_editor else {
            return;
        };

        let (row, col) = cursor;

        // Grid coordinates are 0-indexed
        let line = row as i32;
        let byte_col = col as i32;

        let line_count = editor.get_line_count();
        let safe_line = line.min(line_count - 1).max(0);

        // Convert byte column to character column for multi-byte character support
        // Neovim reports byte positions, Godot expects character positions
        let line_text = editor.get_line(safe_line).to_string();
        let char_col = Self::byte_col_to_char_col(&line_text, byte_col);

        // Set flag to prevent on_caret_changed from triggering sync_cursor_to_neovim
        // This is needed because set_caret_line and set_caret_column are called separately,
        // which can trigger on_caret_changed with intermediate cursor positions
        self.syncing_from_grid = true;

        // Cancel code completion popup before modifying cursor position
        // This prevents "Index p_from_column = -1 is out of bounds" error
        // when completion is active and cursor position changes
        editor.cancel_code_completion();

        // Update last_synced_cursor BEFORE setting caret to prevent
        // caret_changed signal from triggering sync_cursor_to_neovim
        // Store character column (what Godot uses) for comparison
        self.last_synced_cursor = (safe_line as i64, char_col as i64);

        editor.set_caret_line(safe_line);
        editor.set_caret_column(char_col);

        self.syncing_from_grid = false;
    }

    /// Update cursor position from Godot editor and refresh display
    pub(super) fn update_cursor_from_editor(&mut self) {
        let Some(ref editor) = self.current_editor else {
            return;
        };

        let line = editor.get_caret_line();
        let col = editor.get_caret_column();

        self.current_cursor = (line as i64, col as i64);

        // Update mode display with current cursor
        let display_cursor = (line as i64 + 1, col as i64);
        self.update_mode_display_with_cursor(&self.current_mode.clone(), Some(display_cursor));
    }
}
