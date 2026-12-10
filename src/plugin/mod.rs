//! Godot Neovim Plugin - Main module

/// Plugin version: Cargo.toml version for release, build datetime for debug
const VERSION: &str = env!("BUILD_VERSION");

mod actions;
mod async_commands;
mod commands;
mod editing;
mod editor;
mod editor_tree;
pub(crate) mod filetype;
mod input;
mod insert_escape;
mod keys;
mod leader;
mod lsp_startup;
mod macros;
mod marks;
mod motions;
mod neovim;
mod recovery;
mod registers;
mod search;
mod state;
mod ui;
mod visual;

use crate::lsp::GodotLspClient;
use crate::neovim::NeovimClient;
use crate::settings;
use crate::sync::SyncManager;
use godot::classes::{
    CodeEdit, ConfirmationDialog, EditorInterface, EditorPlugin, IEditorPlugin, Label,
    ProjectSettings,
};
use godot::global::Key;
use godot::prelude::*;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

/// Type of editor currently active
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum EditorType {
    /// ScriptEditor (GDScript, C#, etc.)
    #[default]
    Script,
    /// ShaderEditor (gdshader)
    Shader,
    /// TextFile editor (txt, md, json, etc.)
    #[allow(dead_code)]
    TextFile,
    /// Unknown or no editor
    Unknown,
}

/// Help query for goto_help()
#[derive(Debug, Clone)]
pub struct HelpQuery {
    /// Class name (e.g., "Node", "Vector2")
    pub class_name: String,
    /// Member name (e.g., "get_name", "position") - None for class-level help
    pub member_name: Option<String>,
    /// Member type for constructing the help query
    pub member_type: HelpMemberType,
}

/// Type of member for help query
#[derive(Debug, Clone, PartialEq)]
pub enum HelpMemberType {
    /// Class documentation (class_name:ClassName)
    Class,
    /// Method documentation (class_method:ClassName:method)
    Method,
    /// Property documentation (class_property:ClassName:property)
    Property,
    /// Signal documentation (class_signal:ClassName:signal)
    Signal,
    /// Constant documentation (class_constant:ClassName:constant)
    Constant,
}

impl HelpQuery {
    /// Convert to goto_help() query string
    pub fn to_help_string(&self) -> String {
        match self.member_type {
            HelpMemberType::Class => format!("class_name:{}", self.class_name),
            HelpMemberType::Method => {
                if let Some(ref member) = self.member_name {
                    format!("class_method:{}:{}", self.class_name, member)
                } else {
                    format!("class_name:{}", self.class_name)
                }
            }
            HelpMemberType::Property => {
                if let Some(ref member) = self.member_name {
                    format!("class_property:{}:{}", self.class_name, member)
                } else {
                    format!("class_name:{}", self.class_name)
                }
            }
            HelpMemberType::Signal => {
                if let Some(ref member) = self.member_name {
                    format!("class_signal:{}:{}", self.class_name, member)
                } else {
                    format!("class_name:{}", self.class_name)
                }
            }
            HelpMemberType::Constant => {
                if let Some(ref member) = self.member_name {
                    format!("class_constant:{}:{}", self.class_name, member)
                } else {
                    format!("class_name:{}", self.class_name)
                }
            }
        }
    }
}

/// Main editor plugin for godot-neovim
#[derive(GodotClass)]
#[class(tool, init, base=EditorPlugin)]
pub struct GodotNeovimPlugin {
    editor_plugin: Base<EditorPlugin>,
    pending_neovim_switch: bool,
    pending_cursor_sync: bool,
    pending_switch_path: String,
    pending_switch_input: Vec<async_commands::PendingInput>,

    /// Neovim client for ScriptEditor
    #[init(val = None)]
    script_neovim: Option<Mutex<NeovimClient>>,
    /// Neovim client for ShaderEditor (separate instance)
    #[init(val = None)]
    shader_neovim: Option<Mutex<NeovimClient>>,
    #[init(val = None)]
    mode_label: Option<Gd<Label>>,
    /// Separate mode label for ShaderEditor (independent from ScriptEditor)
    #[init(val = None)]
    shader_mode_label: Option<Gd<Label>>,
    /// Recording indicator label for ScriptEditor
    #[init(val = None)]
    recording_label: Option<Gd<Label>>,
    /// Separate recording indicator label for ShaderEditor
    #[init(val = None)]
    shader_recording_label: Option<Gd<Label>>,
    #[init(val = None)]
    current_editor: Option<Gd<CodeEdit>>,
    /// Type of the current editor (Script, Shader, Unknown)
    #[init(val = EditorType::Unknown)]
    current_editor_type: EditorType,
    /// Current mode cached from last update
    #[init(val = String::from("n"))]
    current_mode: String,
    /// Current cursor position (line, col) - 0-indexed from grid
    #[init(val = (0, 0))]
    current_cursor: (i64, i64),
    /// Last key sent to Neovim (for detecting sequences like zz, zt, zb)
    #[init(val = String::new())]
    last_key: String,
    /// Timestamp when last_key was set (for timeout detection)
    #[init(val = None)]
    last_key_time: Option<Instant>,
    /// Flag indicating Insert mode exit is in progress (vscode-neovim style)
    /// When true, keys are buffered in pending_keys_after_exit
    #[init(val = false)]
    is_exiting_insert_mode: bool,
    /// Keys pressed during Insert mode exit (vscode-neovim style)
    /// These are sent after exit completes to prevent key loss
    #[init(val = String::new())]
    pending_keys_after_exit: String,
    /// Command line input buffer for ':' commands
    #[init(val = String::new())]
    command_buffer: String,
    /// Flag indicating command-line mode is active
    #[init(val = false)]
    command_mode: bool,
    /// Last find character (for ;/, repeat)
    #[init(val = None)]
    last_find_char: Option<char>,
    /// Last find direction (true = forward f/t, false = backward F/T)
    #[init(val = true)]
    last_find_forward: bool,
    /// Last find was till (t/T) vs on (f/F)
    #[init(val = false)]
    last_find_till: bool,
    /// Pending operator waiting for character input (f, F, t, T, r)
    #[init(val = None)]
    pending_char_op: Option<char>,
    /// Command history for ':' commands
    #[init(val = Vec::new())]
    command_history: Vec<String>,
    /// Current position in command history (None = not browsing history)
    #[init(val = None)]
    command_history_index: Option<usize>,
    /// Temporary buffer for current input when browsing history
    #[init(val = String::new())]
    command_history_temp: String,
    /// Flag indicating search mode is active (/ or ?)
    #[init(val = false)]
    search_mode: bool,
    /// Search input buffer for '/' and '?' commands
    #[init(val = String::new())]
    search_buffer: String,
    /// Search direction (true = forward /, false = backward ?)
    #[init(val = true)]
    search_forward: bool,
    /// Marks storage: char -> (line, col) - 0-indexed
    #[init(val = HashMap::new())]
    marks: HashMap<char, (i32, i32)>,
    #[init(val = HashMap::new())]
    file_marks: HashMap<char, (String, i32, i32)>,
    #[init(val = None)]
    pending_file_mark: Option<(String, i32, Option<i32>)>,
    /// Pending mark operation: Some('m') for set mark, Some('\'') for jump to line, Some('`') for jump to position
    #[init(val = None)]
    pending_mark_op: Option<char>,
    /// Macro storage: char -> Vec of key sequences
    #[init(val = HashMap::new())]
    macros: HashMap<char, Vec<String>>,
    /// Currently recording macro (None if not recording)
    #[init(val = None)]
    recording_macro: Option<char>,
    /// Buffer for keys being recorded
    #[init(val = Vec::new())]
    macro_buffer: Vec<String>,
    /// Last played macro register (for @@)
    #[init(val = None)]
    last_macro: Option<char>,
    /// Flag to prevent recursive macro recording
    #[init(val = false)]
    playing_macro: bool,
    /// Pending macro operation: Some('q') for record, Some('@') for play
    #[init(val = None)]
    pending_macro_op: Option<char>,
    /// Set to true after `<C-r>` in insert/replace mode while waiting for
    /// the register-name keystroke. The next key event is captured by the
    /// pending handler and sent as `<C-r>{reg}` atomically — preventing the
    /// register-name char from being inserted into Godot's buffer as text.
    /// Mirrors the normal-mode `selected_register` pattern.
    #[init(val = false)]
    pending_insert_register: bool,
    /// Named registers storage: char -> content
    #[init(val = HashMap::new())]
    registers: HashMap<char, String>,
    /// Currently selected register for next yank/paste (None = default/system clipboard)
    #[init(val = None)]
    selected_register: Option<char>,
    /// Jump list: stores (line, col) positions for Ctrl+O/Ctrl+I navigation
    #[init(val = Vec::new())]
    jump_list: Vec<(i32, i32)>,
    /// Current position in jump list (index into jump_list, or len() if at end)
    #[init(val = 0)]
    jump_list_pos: usize,
    /// Count prefix buffer for commands like 3dd, 5yy
    #[init(val = String::new())]
    count_buffer: String,
    /// Last synced cursor position: (line, col) for detecting external cursor changes
    /// Used to prevent sync loops between Godot and Neovim
    #[init(val = (-1, -1))]
    last_synced_cursor: (i64, i64),
    /// Flag indicating script changed signal was received (for deferred processing)
    /// Uses Cell for interior mutability to avoid borrow conflicts with signal callbacks
    #[init(val = Cell::new(false))]
    script_changed_pending: Cell<bool>,
    /// Pending documentation lookup query (for deferred goto_help to avoid borrow conflicts)
    #[init(val = None)]
    pending_help_query: Option<HelpQuery>,
    /// Pending file path to open (for deferred cmd_edit to avoid borrow conflicts)
    #[init(val = None)]
    pending_file_path: Option<String>,
    /// Expected script path after script change (for verifying correct CodeEdit)
    #[init(val = None)]
    expected_script_path: Option<String>,
    /// Retry count for finding the correct CodeEdit after script change
    #[init(val = 0)]
    script_change_retry_count: u32,
    /// Script switch ID for cancellation (incremented on each script change)
    /// Used to detect and skip stale deferred operations when rapid switching occurs
    #[init(val = 0)]
    script_switch_id: u64,
    /// Pending script switch ID (the ID when deferred call was initiated)
    /// If this doesn't match script_switch_id, the operation is stale
    #[init(val = 0)]
    pending_switch_id: u64,
    /// Current script path (for LSP and buffer name)
    #[init(val = String::new())]
    current_script_path: String,
    /// Whether LSP is connected
    #[init(val = false)]
    lsp_connected: bool,
    /// Direct LSP client for Godot LSP server
    #[init(val = None)]
    godot_lsp: Option<Arc<GodotLspClient>>,
    #[init(val = None)]
    pending_lsp: Option<lsp_startup::PendingLsp>,
    /// Temporary version display flag (cleared on next operation)
    #[init(val = false)]
    show_version: bool,
    /// Buffer synchronization manager (ComradeNeovim-style changedtick sync)
    #[init(val = SyncManager::new())]
    sync_manager: SyncManager,
    /// Flag to skip cursor sync in on_script_changed (set by cmd_close)
    #[init(val = false)]
    cursor_synced_before_close: bool,
    /// Flag to grab focus after script change (set by on_script_close)
    #[init(val = false)]
    focus_after_script_change: bool,
    /// Flag to grab focus on ShaderEditor after closing a shader tab
    #[init(val = false)]
    pub(super) focus_shader_after_close: bool,
    /// Flag to skip on_script_changed processing during :qa (Close All)
    /// Reset when operation completes (detected in process())
    #[init(val = false)]
    closing_all_tabs: bool,
    /// Flag to close tab in next frame (set by ZZ/:wq after save signal)
    /// Ensures save completes before close
    #[init(val = false)]
    pending_close_after_save: bool,
    /// Buffers to delete from Neovim after :qa completes
    /// Collected during closing_all_tabs to avoid sync commands during dialog processing
    #[init(val = Vec::new())]
    pending_buffer_deletions: Vec<String>,
    /// Last Neovim line we synced to (to prevent repeated clamping syncs)
    /// This is separate from last_synced_cursor because we need to track the NEOVIM line,
    /// not the Godot line, to prevent loops when user clicks on clamped line with different columns
    #[init(val = -1)]
    last_nvim_synced_line: i64,
    /// Flag to ignore caret_changed during sync_cursor_from_grid
    /// Prevents RPC calls during caret update (which causes timeout on rapid key presses)
    #[init(val = false)]
    syncing_from_grid: bool,
    /// Flag to skip viewport sync when cursor was changed by user interaction (click)
    /// This prevents Neovim from overriding user's scroll position
    #[init(val = false)]
    user_cursor_sync: bool,
    /// Last known visible line count (for detecting editor resize)
    /// Used to resize Neovim UI when Godot editor size changes
    #[init(val = 0)]
    last_visible_lines: i32,
    /// Flag to skip grid_cursor_goto sync after buffer switch
    /// When buffer is switched, viewport values may be the same as before close,
    /// causing take_viewport() to return None and grid_cursor_goto to be used
    /// This flag prevents incorrect cursor positioning after :q and reopen
    #[init(val = false)]
    skip_grid_cursor_after_switch: bool,
    /// Flag to sync cursor at insert mode entry even across frame boundaries
    /// Set when entering insert mode without a viewport_change in the same frame
    /// (e.g., cw: mode_change arrives Frame N, buf_lines+viewport arrive Frame N+1).
    /// Without this, the is_insert && !entering_insert guard skips the cursor sync in N+1,
    /// leaving the cursor at Godot's auto-moved position instead of the Neovim position.
    #[init(val = false)]
    pending_insert_cursor_sync: bool,
    /// Flag to apply cursor correction after Ctrl+B
    /// With ext_multigrid, Ctrl+B at end of file reports wrong viewport height,
    /// causing cursor to barely move. This flag triggers correction after viewport sync.
    #[init(val = false)]
    pending_page_up_correction: bool,
    /// Flag indicating mouse is being dragged (for visual mode sync on release)
    #[init(val = false)]
    mouse_dragging: bool,
    /// Flag to skip Neovim's visual selection update after mouse drag sync
    /// Set when syncing mouse selection to Neovim, cleared after sync completes
    #[init(val = false)]
    mouse_selection_syncing: bool,
    /// Visual mode subtype: 'v' for char, 'V' for line, '\x16' for block
    /// Neovim returns "visual" for all visual modes, so we track the key pressed
    #[init(val = 'v')]
    visual_mode_type: char,
    /// Timestamps of recent timeout errors for recovery detection
    #[init(val = Vec::new())]
    timeout_timestamps: Vec<Instant>,
    /// Recovery dialog is currently shown
    #[init(val = false)]
    recovery_dialog_open: bool,
    /// Recovery dialog reference
    #[init(val = None)]
    recovery_dialog: Option<Gd<ConfirmationDialog>>,
    /// Timestamp of last key sent to Neovim (for detecting no-response)
    #[init(val = None)]
    last_key_send_time: Option<Instant>,
    /// Number of pending keys without response
    #[init(val = 0)]
    pending_key_count: u32,
    /// Whether the plugin has been activated via set_plugin_active(true)
    /// GDExtension plugins are auto-loaded by Godot regardless of the addon enabled state,
    /// so we use this flag to defer initialization until plugin.gd calls set_plugin_active.
    #[init(val = false)]
    plugin_active: bool,
    /// GDScript input handler Callable (when set, delegates input dispatch to GDScript)
    /// This enables GDScript-based keybinding customization without recompiling the GDExtension.
    #[init(val = None)]
    input_handler: Option<Callable>,
    /// Insert-mode keys whose GDScript keymap binding differs from the default
    /// action_send_keys. Registered by godot_neovim_input.gd via
    /// set_custom_dispatch_keys(). These are routed through the (deferred)
    /// GDScript dispatch; all other Ctrl/Alt insert-mode keys are sent to
    /// Neovim synchronously to preserve keystroke ordering (see dispatch.rs).
    #[init(val = std::collections::HashSet::new())]
    custom_insert_keys: std::collections::HashSet<String>,
    /// Insert-mode Escape bindings and the contiguous text typed so far.
    insert_escape_keys: Vec<String>,
    insert_escape_pending: Option<insert_escape::PendingEscape>,
    /// Replace-mode counterpart of custom_insert_keys.
    #[init(val = std::collections::HashSet::new())]
    custom_replace_keys: std::collections::HashSet<String>,
    /// Retry count for a Godot-side edit (normal/visual mode) that could not
    /// be pushed to Neovim yet because Neovim had edits Godot had not applied.
    /// Retried from process() after Neovim events are drained.
    #[init(val = None)]
    pending_godot_edit_sync: Option<u32>,
    /// Normal-mode keys whose keymap binding differs from action_send_keys.
    /// Only modifier combinations (<C-x>, <A-x>, <D-x>) are looked up: they
    /// are dispatched through the keymap instead of being sent to Neovim.
    #[init(val = std::collections::HashSet::new())]
    custom_normal_keys: std::collections::HashSet<String>,
    #[init(val = Vec::new())]
    leader_bindings: Vec<(String, String)>,
    #[init(val = None)]
    leader_pending: Option<leader::PendingLeader>,
    /// Visual-mode counterpart of custom_normal_keys.
    #[init(val = std::collections::HashSet::new())]
    custom_visual_keys: std::collections::HashSet<String>,
}

#[godot_api]
impl IEditorPlugin for GodotNeovimPlugin {
    fn enter_tree(&mut self) {
        crate::verbose_print!(
            "[godot-neovim] v{} loaded (waiting for activation via plugin.gd)",
            VERSION
        );

        // Add to group so plugin.gd can discover this instance and call set_plugin_active.
        // GDExtension EditorPlugin classes are auto-loaded by Godot regardless of the addon
        // enabled state, so we must not initialize here. Actual initialization happens in
        // activate_plugin_impl(), called from set_plugin_active(true) by plugin.gd.
        self.base_mut().add_to_group("godot_neovim");
    }

    fn exit_tree(&mut self) {
        crate::verbose_print!("[godot-neovim] Plugin exiting tree");
        if self.plugin_active {
            self.deactivate_plugin_impl();
        }
        crate::verbose_print!("[godot-neovim] Plugin exit complete");
    }

    fn process(&mut self, _delta: f64) {
        if !self.plugin_active {
            return;
        }

        // Shader and external editors have no ScriptEditor change signal.
        // Detect their focus changes before a count/operator key can leave
        // Neovim waiting for input while the buffer-switch RPC is pending.
        if !self.closing_all_tabs
            && !self.script_changed_pending.get()
            && !self.current_commands_pending()
        {
            self.editor_has_focus();
        }
        self.expire_leader_sequence();
        self.process_lsp_startup();
        self.process_command_results();
        self.retry_pending_neovim_switch();

        if self.insert_escape_pending.is_some()
            && (!self.is_insert_mode() || !self.editor_has_focus())
        {
            self.insert_escape_pending = None;
        }

        // Event-driven reset for closing_all_tabs flag
        // Only reset when ALL scripts are closed (not when cancelled)
        if self.closing_all_tabs {
            let editor = EditorInterface::singleton();
            if let Some(script_editor) = editor.get_script_editor() {
                let open_scripts = script_editor.get_open_scripts();

                // Only reset when all scripts are closed
                // If user cancels, the flag will be reset on next user input
                if open_scripts.is_empty() {
                    crate::verbose_print!(
                        "[godot-neovim] :qa - All scripts closed, resetting flag"
                    );
                    self.closing_all_tabs = false;

                    // Delete pending buffers from Neovim (deferred from on_script_close)
                    // These are always from ScriptEditor since on_script_close is ScriptEditor-only
                    let pending = std::mem::take(&mut self.pending_buffer_deletions);
                    for path in pending {
                        self.delete_neovim_buffer(&path, EditorType::Script);
                    }
                }
            }
        }

        // Handle deferred close after save (ZZ/:wq)
        // This ensures save completes before close by waiting one frame
        if self.pending_close_after_save {
            self.pending_close_after_save = false;
            crate::verbose_print!("[godot-neovim] process: Executing deferred close after save");
            self.cmd_close();
        }

        // Handle deferred shader focus after close
        // ShaderEditor doesn't have on_script_close signal, so we handle focus here
        if self.focus_shader_after_close {
            self.focus_shader_after_close = false;
            self.focus_shader_editor_code_edit();
        }

        // Handle deferred script change (set by on_script_changed to avoid borrow conflicts)
        if self.script_changed_pending.get() {
            self.script_changed_pending.set(false);
            self.handle_script_changed();
        }

        // Handle deferred documentation lookup (K command)
        // goto_help() triggers editor_script_changed signal synchronously, which would
        // cause a borrow conflict. We temporarily disconnect from the signal, call
        // goto_help(), then reconnect and manually trigger the handler.
        if let Some(query) = self.pending_help_query.take() {
            let editor_interface = EditorInterface::singleton();
            if let Some(mut script_editor) = editor_interface.get_script_editor() {
                // Temporarily disconnect from signal to avoid borrow conflict
                let callable = self.base().callable("on_script_changed");
                script_editor.disconnect("editor_script_changed", &callable);

                // Now safe to call goto_help() with the constructed query
                let help_string = query.to_help_string();
                script_editor.goto_help(&help_string);
                crate::verbose_print!(
                    "[godot-neovim] K: Opening help with query '{}' (deferred)",
                    help_string
                );

                // Reconnect to signal
                script_editor.connect("editor_script_changed", &callable);

                // Manually handle the script change since we missed the signal
                self.handle_script_changed();
            }
        }

        // Handle deferred file open (gf command)
        // cmd_edit() triggers editor_script_changed signal synchronously, which would
        // cause a borrow conflict. We temporarily disconnect from the signal.
        if let Some(path) = self.pending_file_path.take() {
            let editor_interface = EditorInterface::singleton();
            if let Some(mut script_editor) = editor_interface.get_script_editor() {
                // Temporarily disconnect from signal to avoid borrow conflict
                let callable = self.base().callable("on_script_changed");
                script_editor.disconnect("editor_script_changed", &callable);

                // Set expected script path for verification
                // Convert relative path to res:// path if needed
                let expected_path = if path.starts_with("res://") {
                    path.clone()
                } else {
                    format!("res://{}", path)
                };
                self.expected_script_path = Some(expected_path.clone());
                self.script_change_retry_count = 0;
                crate::verbose_print!(
                    "[godot-neovim] gf: Expected script path: '{}'",
                    expected_path
                );

                // Now safe to open the file
                crate::verbose_print!("[godot-neovim] gf: Opening file '{}' (deferred)", path);
                self.cmd_edit(&path);

                // Reconnect to signal
                script_editor.connect("editor_script_changed", &callable);

                // Manually trigger handle_script_changed since we missed the signal
                crate::verbose_print!(
                    "[godot-neovim] gf: Triggering manual script change handling"
                );
                self.handle_script_changed();
            }
        }

        // Check for pending updates from Neovim redraw events
        self.process_neovim_updates();

        // Retry a Godot-side edit that had to wait for Neovim's in-flight edits
        if self.pending_godot_edit_sync.is_some() {
            self.retry_godot_edit_sync();
        }

        // Check for key sequence timeout (like Neovim's timeoutlen)
        // Only applies in Normal mode - Insert/Replace/Visual modes don't use operator-pending
        // If last_key has been pending too long, cancel it
        if !self.is_insert_mode() && !self.is_replace_mode() && !self.is_in_visual_mode() {
            if let Some(key_time) = self.last_key_time {
                let timeoutlen = crate::settings::get_timeoutlen();
                if key_time.elapsed().as_millis() > timeoutlen as u128 {
                    if !self.last_key.is_empty() {
                        crate::verbose_print!(
                            "[godot-neovim] Key sequence timeout: '{}' ({}ms elapsed)",
                            self.last_key,
                            key_time.elapsed().as_millis()
                        );
                        // Cancel Neovim's pending operator
                        if let Some(neovim) = self.get_current_neovim() {
                            if let Ok(client) = neovim.try_lock() {
                                let _ = client.input("<Esc>");
                            }
                        }
                        // Clear directly here (not using clear_last_key() to avoid double clearing last_key_time)
                        self.last_key.clear();
                    }
                    self.last_key_time = None;

                    // Also clear related pending states on timeout
                    self.selected_register = None;
                    self.count_buffer.clear();
                }
            }
        }
    }

    fn input(&mut self, event: Gd<godot::classes::InputEvent>) {
        if !self.plugin_active {
            return;
        }

        if self.defer_input_during_switch(&event) {
            return;
        }

        // Reset closing_all_tabs flag on user input (after :qa cancel)
        // This reconnects to the current script after dialog processing completes
        if self.closing_all_tabs {
            self.closing_all_tabs = false;
            // Clear pending deletions - user cancelled, so don't delete buffers
            self.pending_buffer_deletions.clear();
            crate::verbose_print!("[godot-neovim] :qa - Resetting flag on user input (cancelled)");
            // Reconnect to current script
            self.handle_script_changed();
        }

        // Handle mouse click events - Godot controls selection, sync to Neovim on release
        if let Ok(mouse_event) = event
            .clone()
            .try_cast::<godot::classes::InputEventMouseButton>()
        {
            self.insert_escape_pending = None;
            // Only handle left mouse button when editor has focus
            if mouse_event.get_button_index() == godot::global::MouseButton::LEFT
                && self.editor_has_focus()
            {
                if mouse_event.is_pressed() {
                    // Start tracking drag
                    self.mouse_dragging = true;
                    // Reset mouse selection sync flag (new drag/click started)
                    self.mouse_selection_syncing = false;

                    // Enable selecting - let Godot handle selection natively
                    if let Some(ref mut editor) = self.current_editor {
                        editor.set_selecting_enabled(true);
                    }
                } else if self.mouse_dragging {
                    // Mouse release after drag/click - sync to Neovim
                    self.mouse_dragging = false;

                    // Use deferred call to handle sync after Godot finalizes selection
                    self.base_mut()
                        .call_deferred("sync_mouse_selection_to_neovim", &[]);
                }
            }
            return;
        }

        // Only handle key events
        let Ok(key_event) = event.try_cast::<godot::classes::InputEventKey>() else {
            return;
        };

        // Only handle key press (not release)
        if !key_event.is_pressed() {
            return;
        }

        // Check if the current editor has focus
        if !self.editor_has_focus() {
            return;
        }

        // Check if Neovim is connected
        if self.get_current_neovim().is_none() {
            crate::verbose_print!("[godot-neovim] input: No neovim");
            return;
        }

        let keycode = key_event.get_keycode();
        crate::verbose_print!(
            "[godot-neovim] input: mode={}, key={:?}, keycode_ord={}, BRACKETLEFT_ord={}",
            self.current_mode,
            keycode,
            keycode.ord(),
            Key::BRACKETLEFT.ord()
        );

        // Clear user_cursor_sync flag to allow viewport sync from Neovim
        // This flag might be set from previous mouse interactions
        self.user_cursor_sync = false;

        // Handle command-line mode input
        if self.command_mode {
            self.handle_command_mode_input(&key_event);
            return;
        }

        // Handle search mode input (/ or ?)
        if self.search_mode {
            self.handle_search_mode_input(&key_event);
            return;
        }

        // Handle pending character operator (f, F, t, T, r)
        if self.handle_pending_char_op(&key_event) {
            return;
        }

        // Handle pending mark operation (m, ', `)
        if self.handle_pending_mark_op(&key_event) {
            return;
        }

        // Handle pending macro operation (q for record, @ for play)
        if self.handle_pending_macro_op(&key_event) {
            return;
        }

        // Handle pending register selection (waiting for register char after ")
        if self.handle_pending_register(&key_event) {
            return;
        }

        // Handle insert mode
        if self.is_insert_mode() {
            let result = self.process_insert_key_event_impl(&key_event);
            self.handle_dispatch_result(result);
            return;
        }

        // Handle replace mode
        if self.is_replace_mode() {
            let result = self.process_replace_key_event_impl(&key_event);
            self.handle_dispatch_result(result);
            return;
        }

        // Handle normal/visual mode input
        let result = self.process_key_event_impl(&key_event);
        self.handle_dispatch_result(result);
    }
}

impl GodotNeovimPlugin {
    /// Execute a process_*_key_event_impl result that requests keymap dispatch.
    /// With a GDScript handler registered, defer the lookup via call_deferred
    /// (a direct Callable invocation would re-enter &mut self). Without one,
    /// resolve against the built-in default keymap (input/builtin.rs).
    fn handle_dispatch_result(&mut self, result: VarDictionary) {
        if !result.get_or_nil("needs_dispatch").to::<bool>() {
            return;
        }
        let resolved_key = result.get_or_nil("resolved_key");
        let mode = result.get_or_nil("mode");
        if self.input_handler.is_some() {
            self.base_mut()
                .call_deferred("_dispatch_key_to_gdscript", &[resolved_key, mode]);
        } else {
            let mode = mode.to::<GString>().to_string();
            let key = resolved_key.to::<GString>().to_string();
            self.dispatch_key_builtin(&mode, &key);
        }
    }
}

#[godot_api]
impl GodotNeovimPlugin {
    /// Signal emitted when a key is sent to Neovim
    /// Can be used by GDScript to implement custom key sequence display
    #[signal]
    fn key_sent(key: GString);

    #[signal]
    fn line_numbers_changed(editor: Gd<CodeEdit>, absolute: bool, relative: bool);

    /// Activate or deactivate the plugin.
    /// Called by plugin.gd's _enter_tree/_exit_tree/_disable_plugin to control the lifecycle.
    /// This is needed because GDExtension EditorPlugin classes are auto-loaded by Godot
    /// regardless of the addon's enabled/disabled state in Project Settings > Plugins.
    #[func]
    fn set_plugin_active(&mut self, active: bool) {
        if active && !self.plugin_active {
            self.plugin_active = true;
            self.activate_plugin_impl();
        } else if !active && self.plugin_active {
            self.deactivate_plugin_impl();
        }
    }

    #[func]
    fn on_editor_resized(&mut self) {
        // Resize Neovim UI to match new editor size
        let Some(ref editor) = self.current_editor else {
            return;
        };

        // Safety check: editor might be freed during close operations
        // even though the signal is connected (timing issue with call_deferred)
        if !editor.is_instance_valid() {
            crate::verbose_print!(
                "[godot-neovim] on_editor_resized: editor is no longer valid, skipping"
            );
            return;
        }

        let visible_lines = editor.get_visible_line_count();
        if visible_lines != self.last_visible_lines && visible_lines > 0 {
            self.last_visible_lines = visible_lines;

            // Clear user_cursor_sync flag since resize might trigger caret_changed
            // but we still want to apply viewport changes from Neovim after resize
            self.user_cursor_sync = false;

            let Some(neovim) = self.get_current_neovim() else {
                return;
            };

            let Ok(client) = neovim.try_lock() else {
                return;
            };

            let width = 120i64;
            let height = (visible_lines as i64).max(10);
            crate::verbose_print!(
                "[godot-neovim] Resize on editor resize: visible_lines={}, height={}",
                visible_lines,
                height
            );
            client.ui_try_resize(width, height);
        }
    }

    #[func]
    fn on_caret_changed(&mut self) {
        // Skip if syncing from grid (to prevent RPC during caret update)
        // This happens when set_caret_line/column are called from sync_cursor_from_grid
        if self.syncing_from_grid {
            return;
        }

        // Skip during mouse drag - will sync on release
        if self.mouse_dragging {
            return;
        }

        // Skip sync in Insert/Replace modes - cursor moves with every keystroke
        // and Neovim isn't receiving the input, so syncing is meaningless and causes freezes
        if self.is_insert_mode() || self.is_replace_mode() {
            return;
        }

        // Skip sync in Visual mode - Neovim controls the selection
        // Godot's CodeEdit caret_changed fires when selection updates, causing sync loops
        // Following Master-Slave design: Neovim is master, Godot only reflects its state
        if self.is_in_visual_mode() {
            return;
        }

        let Some(ref editor) = self.current_editor else {
            return;
        };

        // Check if editor is still valid (may have been freed)
        if !editor.is_instance_valid() {
            return;
        }

        // Get current cursor position from Godot editor
        let line = editor.get_caret_line();
        let col = editor.get_caret_column();

        // Check if cursor actually changed (to prevent sync loops)
        if self.last_synced_cursor == (line as i64, col as i64) {
            return;
        }

        // Set flag to skip viewport sync from Neovim
        // This prevents Neovim from overriding user's scroll position when clicking
        self.user_cursor_sync = true;

        // Update last_synced_cursor and sync to Neovim
        self.last_synced_cursor = (line as i64, col as i64);
        self.sync_cursor_to_neovim();

        // Update mode label with new cursor position
        // Display uses 1-indexed line number
        let display_cursor = (line as i64 + 1, col as i64);
        self.update_mode_display_with_cursor(&self.current_mode.clone(), Some(display_cursor));
    }

    #[func]
    fn sync_cursor_to_neovim_deferred(&mut self) {
        // Called after mouse click to sync cursor position
        // Deferred to ensure Godot has updated the caret position first
        // Note: We sync even in insert mode because clicking should move
        // the insertion point in Neovim too

        let Some(ref editor) = self.current_editor else {
            return;
        };

        let line = editor.get_caret_line();
        let col = editor.get_caret_column();

        // Set flag to skip viewport sync from Neovim
        // This prevents Neovim from overriding user's scroll position when clicking
        self.user_cursor_sync = true;

        // Update last_synced_cursor and sync to Neovim
        self.last_synced_cursor = (line as i64, col as i64);
        self.sync_cursor_to_neovim();
    }

    /// Sync buffer to Neovim after Ctrl+/ comment toggle
    /// Called via call_deferred to ensure Godot has already processed the key
    #[func]
    fn sync_buffer_after_toggle_comment(&mut self) {
        self.sync_buffer_to_neovim_keep_undo();
        self.sync_cursor_to_neovim();

        crate::verbose_print!("[godot-neovim] Synced buffer after toggle comment");
    }

    /// Push Godot-side edits to Neovim. Connected to CodeEdit's `text_changed`.
    ///
    /// - Insert/replace mode: Godot handles typing, so every edit is pushed.
    ///   Without this, Neovim would see only the buffer state from when
    ///   insert mode was entered, so commands like `<C-w>` or `<C-r>` would
    ///   operate on stale text and the ESC sync would discard Neovim changes.
    /// - Normal/visual mode: Neovim is the master, but Godot still edits the
    ///   buffer on its own (connecting a signal, drag & drop, Replace in
    ///   Files, Trim Trailing Whitespace, hot reload, ...). Those edits are
    ///   applied to Neovim as a minimal line-range change.
    ///
    /// Skips changes that came from Neovim itself (`changed_by_nvim` flag),
    /// to avoid an echo loop with `apply_nvim_change`.
    #[func]
    fn on_text_changed_for_insert_sync(&mut self) {
        if self.sync_manager.is_changed_by_nvim() {
            return;
        }
        if self.is_insert_mode() || self.is_replace_mode() {
            self.sync_buffer_to_neovim_during_insert();
        } else {
            self.sync_godot_edit_to_neovim(false);
        }
    }

    /// Deferred clear of the changed_by_nvim echo guard. Scheduled by
    /// apply_nvim_change: Godot's TextEdit emits text_changed via
    /// call_deferred, so the flag must survive until after that emission —
    /// a synchronous clear would make the guard in
    /// on_text_changed_for_insert_sync never observe it.
    #[func]
    fn _end_nvim_change_deferred(&mut self) {
        self.sync_manager.end_nvim_change();
    }

    #[func]
    fn set_leader_bindings(&mut self, sequences: PackedStringArray, names: PackedStringArray) {
        self.leader_bindings = sequences
            .as_slice()
            .iter()
            .zip(names.as_slice())
            .map(|(sequence, name)| (sequence.to_string(), name.to_string()))
            .collect();
        self.leader_pending = None;
    }

    /// Register keys whose keymap binding differs from the default
    /// action_send_keys. Called by godot_neovim_input.gd whenever keymaps are
    /// (re)loaded or changed. Keys in this set are dispatched through the
    /// GDScript keymap (call_deferred); all other Ctrl/Alt keys in
    /// insert/replace mode are sent to Neovim synchronously so a plain
    /// character typed in the same frame cannot overtake the command.
    /// For normal/visual mode ("n"/"v") only modifier combinations are looked
    /// up, so that e.g. <C-s> or <D-s> can be bound without a Rust change.
    #[func]
    fn set_custom_dispatch_keys(&mut self, mode: GString, keys: PackedStringArray) {
        let set: std::collections::HashSet<String> =
            keys.as_slice().iter().map(|s| s.to_string()).collect();
        crate::verbose_print!(
            "[godot-neovim] Custom dispatch keys for mode '{}': {:?}",
            mode,
            set
        );
        match mode.to_string().as_str() {
            "n" => self.custom_normal_keys = set,
            "v" => self.custom_visual_keys = set,
            "i" => self.custom_insert_keys = set,
            "R" => self.custom_replace_keys = set,
            other => {
                crate::verbose_print!(
                    "[godot-neovim] set_custom_dispatch_keys: unsupported mode '{}'",
                    other
                );
            }
        }
    }

    /// Escape sequences are resolved synchronously before Godot inserts text.
    #[func]
    fn set_insert_escape_keys(&mut self, keys: PackedStringArray) {
        self.insert_escape_pending = None;
        self.insert_escape_keys = keys.as_slice().iter().map(|key| key.to_string()).collect();
    }

    #[func]
    fn action_escape(&mut self) {
        self.send_escape();
    }

    /// Sync mouse selection to Neovim on mouse release
    /// If there's a selection (drag), enter visual mode and sync selection range
    /// If no selection (click), just sync cursor position
    #[func]
    fn sync_mouse_selection_to_neovim(&mut self) {
        // Clear command-line/search mode on mouse click/drag
        // This ensures the buffer is cleared when re-entering these modes
        if self.command_mode {
            self.close_command_line();
        }
        if self.search_mode {
            self.close_search_mode();
        }

        let in_visual_mode = self.is_in_visual_mode();

        // Get selection info from editor first to avoid borrow conflicts
        let selection_info = {
            let Some(ref editor) = self.current_editor else {
                return;
            };

            if editor.has_selection() {
                Some((
                    editor.get_selection_from_line(),
                    editor.get_selection_from_column(),
                    editor.get_selection_to_line(),
                    editor.get_selection_to_column(),
                ))
            } else {
                None
            }
        };

        let cursor_pos = {
            let Some(ref editor) = self.current_editor else {
                return;
            };
            (editor.get_caret_line(), editor.get_caret_column())
        };

        // Set flag to skip viewport sync from Neovim
        self.user_cursor_sync = true;

        if let Some((from_line, from_col, to_line, to_col)) = selection_info {
            // Drag occurred - sync selection to Neovim as visual mode
            crate::verbose_print!(
                "[godot-neovim] Mouse drag selection: ({}, {}) -> ({}, {})",
                from_line + 1,
                from_col,
                to_line + 1,
                to_col
            );

            // Clamp line numbers to Neovim buffer bounds
            // Godot CodeEdit may have extra empty line after last line
            let nvim_line_count = self.sync_manager.get_line_count();
            if nvim_line_count <= 0 {
                return;
            }
            let max_line = nvim_line_count - 1;
            let safe_from_line = from_line.min(max_line).max(0);
            let safe_to_line = to_line.min(max_line).max(0);

            // Set flag to skip Neovim's visual selection update
            self.mouse_selection_syncing = true;

            // Update last synced cursor to selection end
            self.last_synced_cursor = (safe_to_line as i64, to_col as i64);

            // Use Lua function to atomically set visual selection
            // This ensures ordering: move to start -> enter visual mode -> move to end
            if let Some(neovim) = self.get_current_neovim() {
                if let Ok(client) = neovim.try_lock() {
                    // Lua function expects 1-indexed line numbers
                    match client.set_visual_selection(
                        (safe_from_line + 1) as i64,
                        from_col as i64,
                        (safe_to_line + 1) as i64,
                        to_col as i64,
                    ) {
                        Ok(mode) => {
                            crate::verbose_print!(
                                "[godot-neovim] Visual selection set via Lua, mode: {}",
                                mode
                            );
                        }
                        Err(e) => {
                            crate::verbose_print!(
                                "[godot-neovim] Failed to set visual selection: {}",
                                e
                            );
                        }
                    }
                }
            }

            // Re-apply Godot selection (Neovim response may overwrite it)
            if let Some(ref mut ed) = self.current_editor {
                ed.select(from_line, from_col, to_line, to_col);
            }
        } else {
            // Simple click - just sync cursor position
            let (line, col) = cursor_pos;

            crate::verbose_print!("[godot-neovim] Mouse click at ({}, {})", line + 1, col);

            // If in visual mode, exit first
            if in_visual_mode {
                self.send_keys("<Esc>");
            }

            // Sync cursor position
            self.last_synced_cursor = (line as i64, col as i64);
            self.sync_cursor_to_neovim();
        }
    }

    #[func]
    fn on_settings_changed(&mut self) {
        let editor = EditorInterface::singleton();
        if let Some(editor_settings) = editor.get_editor_settings() {
            settings::on_settings_changed(&editor_settings);
        }

        // Sync indent settings to Neovim when editor settings change
        self.sync_indent_settings_to_neovim();
    }

    /// Sync current editor's indent settings to Neovim
    /// Reads directly from EditorSettings to ensure we get the latest values
    /// (CodeEdit may not have applied the new settings yet when settings_changed fires)
    fn sync_indent_settings_to_neovim(&mut self) {
        // Read directly from EditorSettings instead of CodeEdit
        // CodeEdit may have stale values when settings_changed signal fires
        let editor_interface = EditorInterface::singleton();
        let Some(editor_settings) = editor_interface.get_editor_settings() else {
            return;
        };

        // text_editor/behavior/indent/type: 0 = tabs, 1 = spaces
        let indent_type = editor_settings
            .get_setting("text_editor/behavior/indent/type")
            .to::<i32>();
        let use_spaces = indent_type == 1;

        let indent_size = editor_settings
            .get_setting("text_editor/behavior/indent/size")
            .to::<i32>();

        crate::verbose_print!(
            "[godot-neovim] Syncing indent settings: spaces={}, size={}",
            use_spaces,
            indent_size
        );

        // Sync to both Neovim instances
        if let Some(ref neovim) = self.script_neovim {
            if let Ok(client) = neovim.try_lock() {
                if let Err(e) = client.set_indent_options(use_spaces, indent_size) {
                    crate::verbose_print!(
                        "[godot-neovim] Failed to sync indent to ScriptEditor Neovim: {}",
                        e
                    );
                }
            }
        }
        if let Some(ref neovim) = self.shader_neovim {
            if let Ok(client) = neovim.try_lock() {
                if let Err(e) = client.set_indent_options(use_spaces, indent_size) {
                    crate::verbose_print!(
                        "[godot-neovim] Failed to sync indent to ShaderEditor Neovim: {}",
                        e
                    );
                }
            }
        }
    }

    #[func]
    fn on_script_changed(&mut self, script: Option<Gd<godot::classes::Script>>) {
        // Skip processing during :qa (Close All) to avoid errors
        // Flag will be reset by process() when operation completes
        if self.closing_all_tabs {
            crate::verbose_print!("[godot-neovim] Skipping on_script_changed (closing all tabs)");
            return;
        }

        // Sync cursor to Neovim before switching files
        // Skip if cursor was already synced by cmd_close (to avoid overwriting with wrong position)
        if self.cursor_synced_before_close {
            self.cursor_synced_before_close = false;
            crate::verbose_print!(
                "[godot-neovim] Skipping cursor sync (already synced before close)"
            );
        } else if !self.current_script_path.is_empty() {
            // This ensures Neovim remembers the cursor position for the current buffer
            // Check if editor is still valid (it may have been freed when closing a script)
            if let Some(ref editor) = self.current_editor {
                if editor.is_instance_valid() {
                    let line = editor.get_caret_line() as i64 + 1; // 1-indexed for Neovim
                    let char_col = editor.get_caret_column();
                    // Convert character column to byte column for Neovim
                    let line_text = editor.get_line(editor.get_caret_line()).to_string();
                    let byte_col = Self::char_col_to_byte_col(&line_text, char_col) as i64;
                    // Use script_neovim directly since on_script_changed is from ScriptEditor
                    if let Some(ref neovim) = self.script_neovim {
                        if let Ok(client) = neovim.try_lock() {
                            let _ = client.set_cursor(line, byte_col);
                            crate::verbose_print!(
                                "[godot-neovim] Synced cursor to Neovim for {}: ({}, {}) (char_col={})",
                                self.current_script_path,
                                line,
                                byte_col,
                                char_col
                            );
                        }
                    }
                }
            }
        }

        // Handle null script (e.g., when all scripts are closed or TextFile is opened)
        // TextFile resources are not Script, so they appear as null here
        let script_path = match script {
            Some(s) => {
                let path = s.get_path().to_string();
                crate::verbose_print!("[godot-neovim] on_script_changed: {}", path);
                if path.is_empty() {
                    None
                } else {
                    Some(path)
                }
            }
            None => {
                crate::verbose_print!(
                    "[godot-neovim] on_script_changed: null script (possibly TextFile or all closed)"
                );
                // Don't clear references immediately - might be TextFile
                // The deferred handler will try to get path from ItemList
                None
            }
        };

        // Store the expected script path for verification in deferred handler
        // For TextFile resources, this will be None and we'll use ItemList fallback
        self.expected_script_path = script_path;
        self.script_change_retry_count = 0;

        // Only set flag - actual handling deferred to process() to avoid borrow conflicts
        // when signals are emitted during input processing (e.g., K command opening docs)
        self.script_changed_pending.set(true);
    }

    /// Called when a script is closed in Godot
    /// Deletes the corresponding buffer from Neovim
    #[func]
    fn on_script_close(&mut self, script: Gd<godot::classes::Script>) {
        let path = script.get_path().to_string();
        if path.is_empty() {
            return;
        }

        crate::verbose_print!("[godot-neovim] on_script_close: {}", path);

        // During :qa, defer buffer deletion to avoid Viewport errors
        // Neovim commands during dialog processing can cause issues
        if self.closing_all_tabs {
            self.pending_buffer_deletions.push(path);
            crate::verbose_print!(
                "[godot-neovim] on_script_close: Deferred deletion (closing_all_tabs)"
            );
            return;
        }

        // Delete the buffer from Neovim immediately
        // on_script_close is only connected to ScriptEditor
        self.delete_neovim_buffer(&path, EditorType::Script);

        // Set flag to grab focus after script change processing completes
        // This ensures focus is set after the new CodeEdit is visible
        self.focus_after_script_change = true;
    }

    #[func]
    fn send_deferred_keys(&mut self, keys: GString) {
        self.send_keys(&keys.to_string());
    }

    #[func]
    fn handle_script_changed_deferred(&mut self) {
        if self.current_commands_pending() {
            let path = self.expected_script_path.clone().unwrap_or_default();
            if !path.is_empty() && path == self.current_script_path {
                self.clear_pending_neovim_switch();
                return;
            }
            if self.pending_switch_path != path {
                self.pending_switch_input.clear();
            }
            self.pending_switch_path = path;
            self.pending_neovim_switch = true;
            return;
        }

        // Check if this operation is stale (a newer switch was initiated)
        // This prevents processing outdated switches during rapid tab changes
        if self.pending_switch_id != self.script_switch_id {
            crate::verbose_print!(
                "[godot-neovim] Script change cancelled (stale: pending={}, current={})",
                self.pending_switch_id,
                self.script_switch_id
            );
            return;
        }

        crate::verbose_print!("[godot-neovim] Script changed (deferred processing)");

        self.find_current_code_edit();

        // For ShaderEditor and external CodeEdits (Unknown), skip ScriptEditor-based verification
        // ShaderEditor doesn't use on_script_changed signal, so path is already set in find_current_code_edit
        // Unknown editors (e.g. Dialogic) have a synthetic path and no ScriptEditor association
        if self.current_editor_type == EditorType::Shader
            || self.current_editor_type == EditorType::Unknown
        {
            crate::verbose_print!(
                "[godot-neovim] Non-ScriptEditor CodeEdit detected (type={:?}), using path: '{}'",
                self.current_editor_type,
                self.current_script_path
            );
            // Clear expected path and proceed to buffer sync
            self.expected_script_path = None;
        } else {
            // Verify we're on the expected script before syncing (ScriptEditor only)
            let editor = EditorInterface::singleton();
            let Some(script_editor) = editor.get_script_editor() else {
                crate::verbose_print!("[godot-neovim] No script editor found");
                return;
            };

            // Get the current script path from ScriptEditor (source of truth)
            // Try multiple methods:
            // 1. get_current_script() - works for Script resources
            // 2. expected_script_path from on_script_changed signal
            // 3. Tab tooltip fallback for TextFile resources
            let current_script_path = script_editor
                .get_current_script()
                .map(|s| s.get_path().to_string())
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    // Fallback 1: use expected_script_path from signal
                    // This is useful when get_current_script() returns null
                    self.expected_script_path.clone()
                })
                .or_else(|| {
                    // Fallback 2: try to get path from ScriptEditor's tab
                    self.get_script_editor_current_tab_path(&script_editor)
                })
                .unwrap_or_default();

            crate::verbose_print!(
                "[godot-neovim] Current script: '{}', Expected: '{}'",
                current_script_path,
                self.expected_script_path.as_deref().unwrap_or("(none)")
            );

            // If no path found from any source, all scripts are closed
            if current_script_path.is_empty() {
                crate::verbose_print!(
                    "[godot-neovim] No script path found (all scripts closed), clearing references"
                );
                self.current_editor = None;
                self.mode_label = None;
                self.current_script_path.clear();
                self.expected_script_path = None;
                return;
            }

            // If we have an expected path and it doesn't match, retry up to 3 times
            if let Some(ref expected_path) = self.expected_script_path {
                if !current_script_path.is_empty()
                    && !expected_path.is_empty()
                    && current_script_path != *expected_path
                {
                    self.script_change_retry_count += 1;
                    if self.script_change_retry_count < 3 {
                        crate::verbose_print!(
                            "[godot-neovim] Script mismatch, retrying ({}/3)...",
                            self.script_change_retry_count
                        );
                        // Retry in the next deferred call
                        self.base_mut()
                            .call_deferred("handle_script_changed_deferred", &[]);
                        return;
                    }
                    crate::verbose_print!(
                        "[godot-neovim] Script mismatch after retries, proceeding anyway"
                    );
                }
            }

            // Update current script path for LSP (ScriptEditor only)
            self.current_script_path = current_script_path.clone();

            // Verify CodeEdit content matches current script (ScriptEditor only)
            // If mismatch, retry instead of syncing wrong buffer
            if let Some(ref editor) = self.current_editor {
                let editor_lines = editor.get_line_count();
                let editor_first_line = if editor_lines > 0 {
                    editor.get_line(0).to_string()
                } else {
                    String::new()
                };

                // Get current script's source for comparison
                if let Some(current_script) = script_editor.get_current_script() {
                    let script_source = current_script.get_source_code().to_string();
                    let script_first_line = script_source.lines().next().unwrap_or("");
                    let script_lines = script_source.lines().count();

                    crate::verbose_print!(
                        "[godot-neovim] Verification - CodeEdit: {} lines, first='{}'; Script: {} lines, first='{}'",
                        editor_lines,
                        editor_first_line.chars().take(30).collect::<String>(),
                        script_lines,
                        script_first_line.chars().take(30).collect::<String>()
                    );

                    // If content doesn't match, the CodeEdit is stale - retry
                    let content_matches = editor_first_line.trim() == script_first_line.trim()
                        || editor_lines as usize == script_lines.max(1);

                    if !content_matches {
                        self.script_change_retry_count += 1;
                        if self.script_change_retry_count < 5 {
                            crate::verbose_print!(
                                "[godot-neovim] Content mismatch, retrying ({}/5)...",
                                self.script_change_retry_count
                            );
                            // Clear expected path to prevent path-based retry
                            self.expected_script_path = None;
                            // Retry
                            self.base_mut()
                                .call_deferred("handle_script_changed_deferred", &[]);
                            return;
                        }
                        crate::verbose_print!(
                            "[godot-neovim] Content mismatch after retries, proceeding anyway"
                        );
                    }
                }
            }
        }

        // Clear the expected path
        self.expected_script_path = None;

        self.reposition_mode_label();

        // Switch to Neovim buffer for this file (creates if not exists)
        // Returns cursor position from Neovim and whether buffer was newly created
        let cursor = self.switch_to_neovim_buffer();
        if self.pending_neovim_switch {
            return;
        }
        if let Some((line, col, keep_godot_cursor)) = cursor {
            if keep_godot_cursor {
                // New buffer (Godot startup): Godot restores cursor from the
                // previous session. Godot-edited buffer: Godot placed the caret
                // at its edit (e.g. a new signal callback). Sync it to Neovim.
                crate::verbose_print!("[godot-neovim] Keeping Godot cursor position");
            } else {
                // Existing buffer: apply Neovim's cursor position to Godot
                if let Some(ref mut editor) = self.current_editor {
                    let line_count = editor.get_line_count();
                    let safe_line = (line as i32).min(line_count - 1).max(0);
                    let line_text = editor.get_line(safe_line).to_string();
                    // Convert byte column from Neovim to character column for Godot
                    let char_col = Self::byte_col_to_char_col(&line_text, col as i32);
                    let line_char_count = line_text.chars().count() as i32;
                    let safe_col = char_col.min(line_char_count).max(0);

                    crate::verbose_print!(
                        "[godot-neovim] Applying cursor from Neovim: ({}, {}) -> ({}, {}) (byte_col={}, char_col={})",
                        line,
                        col,
                        safe_line,
                        safe_col,
                        col,
                        char_col
                    );

                    // Set syncing_from_grid to prevent on_caret_changed from setting user_cursor_sync
                    // This ensures zz/zt/zb viewport commands work after buffer switch
                    self.syncing_from_grid = true;
                    editor.set_caret_line(safe_line);
                    editor.set_caret_column(safe_col);
                    self.syncing_from_grid = false;
                }
            }
        }

        if let Some((path, line, col)) = self.pending_file_mark.take() {
            if path == self.current_script_path {
                self.place_mark_cursor(line, col);
            }
        }

        self.update_cursor_from_editor();
        self.sync_cursor_to_neovim();

        // If script was closed, grab focus on the new CodeEdit
        if self.focus_after_script_change {
            self.focus_after_script_change = false;
            if let Some(ref mut editor) = self.current_editor {
                if editor.is_instance_valid() {
                    editor.grab_focus();
                    crate::verbose_print!("[godot-neovim] Focused CodeEdit after script close");
                }
            }
        }
        // Editor discovery can flag the same switch we have just completed.
        if self.expected_script_path.is_none() {
            self.script_changed_pending.set(false);
        }
    }

    /// Handle input from CodeEdit's gui_input signal
    /// Float windows don't receive input through EditorPlugin.input(), so we connect to gui_input signal
    /// This allows us to intercept and consume input before CodeEdit processes it
    #[func]
    fn on_codeedit_gui_input(&mut self, event: Gd<godot::classes::InputEvent>) {
        // Only process if this is a float window
        // Main window input is handled by EditorPlugin.input()
        if !self.is_in_float_window() {
            return;
        }

        if self.defer_input_during_switch(&event) {
            return;
        }

        // Reset closing_all_tabs flag on user input (after :qa cancel)
        if self.closing_all_tabs {
            self.closing_all_tabs = false;
            self.pending_buffer_deletions.clear();
            crate::verbose_print!("[godot-neovim] :qa - Resetting flag on gui_input (cancelled)");
            self.handle_script_changed();
        }

        // Handle mouse click events
        if let Ok(mouse_event) = event
            .clone()
            .try_cast::<godot::classes::InputEventMouseButton>()
        {
            self.insert_escape_pending = None;
            if mouse_event.get_button_index() == godot::global::MouseButton::LEFT {
                if mouse_event.is_pressed() {
                    self.mouse_dragging = true;
                    self.mouse_selection_syncing = false;
                    if let Some(ref mut editor) = self.current_editor {
                        editor.set_selecting_enabled(true);
                    }
                } else if self.mouse_dragging {
                    self.mouse_dragging = false;
                    self.base_mut()
                        .call_deferred("sync_mouse_selection_to_neovim", &[]);
                }
            }
            return;
        }

        // Only handle key events
        let Ok(key_event) = event.try_cast::<godot::classes::InputEventKey>() else {
            return;
        };

        // Only handle key press (not release)
        if !key_event.is_pressed() {
            return;
        }

        // Check if Neovim is connected
        if self.get_current_neovim().is_none() {
            crate::verbose_print!("[godot-neovim] gui_input: No neovim");
            return;
        }

        // Clear user_cursor_sync flag to allow viewport sync from Neovim
        self.user_cursor_sync = false;

        // Accept the event to prevent CodeEdit from processing it
        // This must be done in Normal/Visual modes to prevent characters from being typed
        // In Insert/Replace modes, we let CodeEdit handle the input normally
        let should_consume = !self.is_insert_mode() && !self.is_replace_mode();
        if should_consume {
            if let Some(ref mut editor) = self.current_editor {
                editor.accept_event();
            }
        }

        // Handle command-line mode input
        if self.command_mode {
            self.handle_command_mode_input(&key_event);
            return;
        }

        // Handle search mode input (/ or ?)
        if self.search_mode {
            self.handle_search_mode_input(&key_event);
            return;
        }

        // Handle pending character operator (f, F, t, T, r)
        if self.handle_pending_char_op(&key_event) {
            return;
        }

        // Handle pending mark operation (m, ', `)
        if self.handle_pending_mark_op(&key_event) {
            return;
        }

        // Handle pending macro operation (q for record, @ for play)
        if self.handle_pending_macro_op(&key_event) {
            return;
        }

        // Handle pending register selection (waiting for register char after ")
        if self.handle_pending_register(&key_event) {
            return;
        }

        // Handle insert mode
        if self.is_insert_mode() {
            let result = self.process_insert_key_event_impl(&key_event);
            self.consume_float_event_unless_pass_through(&result);
            self.handle_dispatch_result(result);
            return;
        }

        // Handle replace mode
        if self.is_replace_mode() {
            let result = self.process_replace_key_event_impl(&key_event);
            self.consume_float_event_unless_pass_through(&result);
            self.handle_dispatch_result(result);
            return;
        }

        // Handle normal/visual mode input
        let result = self.process_key_event_impl(&key_event);
        self.handle_dispatch_result(result);
    }

    /// In float windows, consume the gui_input event on the CodeEdit itself
    /// unless the dispatcher asked for pass-through.
    ///
    /// mark_input_handled() (used by dispatch_handled/dispatch_key) calls
    /// set_input_as_handled on the EditorPlugin's viewport — the MAIN window's
    /// viewport — which does not stop a float window's CodeEdit from also
    /// processing the key natively. Without this, a key the dispatcher already
    /// handled in insert/replace mode (Esc, Ctrl commands, the register name
    /// after <C-r>) is processed twice: once by us, once by the CodeEdit,
    /// inserting stray characters that the insert sync then pushes to Neovim.
    fn consume_float_event_unless_pass_through(&mut self, result: &VarDictionary) {
        let pass_through = result
            .get("pass_through")
            .map(|v| v.to::<bool>())
            .unwrap_or(false);
        if pass_through {
            return;
        }
        if let Some(ref mut editor) = self.current_editor {
            if editor.is_instance_valid() {
                editor.accept_event();
            }
        }
    }

    /// Check if current CodeEdit is in a float window
    fn is_in_float_window(&self) -> bool {
        let Some(ref editor) = self.current_editor else {
            return false;
        };

        let Some(window) = editor.get_window() else {
            return false;
        };

        let main_window = EditorInterface::singleton()
            .get_base_control()
            .and_then(|c| c.get_window());

        match main_window {
            Some(ref main) => window.instance_id() != main.instance_id(),
            None => false,
        }
    }

    /// Handle input from float windows (legacy - kept for compatibility)
    /// Now using gui_input signal instead
    #[func]
    fn on_float_window_input(&mut self, _event: Gd<godot::classes::InputEvent>) {
        // Legacy handler - now using gui_input signal via on_codeedit_gui_input
    }

    /// Recovery dialog: Save all files and restart Neovim
    #[func]
    fn on_recovery_save_restart(&mut self) {
        crate::verbose_print!("[godot-neovim] Recovery: Save & Restart selected");
        self.save_all_open_scripts();
        self.restart_neovim();
        self.cleanup_recovery_dialog();
    }

    /// Recovery dialog: Cancel (do nothing)
    #[func]
    fn on_recovery_cancel(&mut self) {
        crate::verbose_print!("[godot-neovim] Recovery: Cancel selected");
        self.cleanup_recovery_dialog();
    }

    /// Recovery dialog: Handle custom action (Restart without Saving)
    #[func]
    fn on_recovery_custom_action(&mut self, action: GString) {
        let action_str = action.to_string();
        crate::verbose_print!("[godot-neovim] Recovery: Custom action: {}", action_str);
        if action_str == "restart_no_save" {
            self.restart_neovim();
        }
        self.cleanup_recovery_dialog();
    }

    // =========================================================================
    // Input handler API: GDScript-based keybinding dispatch
    // =========================================================================

    /// Register a GDScript Callable as the keymap dispatch handler.
    /// When set, input() uses process_key_event for normal/visual mode,
    /// then defers keymap lookup to this Callable via call_deferred.
    /// The Callable signature should be: func(resolved_key: String, mode: String) -> void
    #[func]
    fn set_input_handler(&mut self, handler: Callable) {
        crate::verbose_print!("[godot-neovim] GDScript input handler registered");
        self.input_handler = Some(handler);
    }

    /// Deferred dispatch: called via call_deferred from input() to avoid re-entrant borrow.
    /// Invokes the GDScript dispatch handler with the resolved key and mode.
    #[func]
    fn _dispatch_key_to_gdscript(&mut self, resolved_key: GString, mode: GString) {
        if let Some(handler) = self.input_handler.clone() {
            handler.call(&[resolved_key.to_variant(), mode.to_variant()]);
        }
    }

    /// Clear the GDScript input handler, reverting to built-in Rust handling.
    #[func]
    fn clear_input_handler(&mut self) {
        self.leader_bindings.clear();
        self.leader_pending = None;
        crate::verbose_print!("[godot-neovim] GDScript input handler cleared");
        self.input_handler = None;
    }

    /// Handle mouse events (called by GDScript input handler).
    /// Extracts mouse handling logic from input() for GDScript delegation.
    #[func]
    fn handle_mouse_event(&mut self, event: Gd<godot::classes::InputEvent>) {
        let Ok(mouse_event) = event.try_cast::<godot::classes::InputEventMouseButton>() else {
            return;
        };
        self.insert_escape_pending = None;

        if mouse_event.get_button_index() == godot::global::MouseButton::LEFT
            && self.editor_has_focus()
        {
            if mouse_event.is_pressed() {
                self.mouse_dragging = true;
                self.mouse_selection_syncing = false;
                if let Some(ref mut editor) = self.current_editor {
                    editor.set_selecting_enabled(true);
                }
            } else if self.mouse_dragging {
                self.mouse_dragging = false;
                self.base_mut()
                    .call_deferred("sync_mouse_selection_to_neovim", &[]);
            }
        }
    }

    /// Handle mode-specific input (insert/replace/command/search and pending ops).
    /// Called by GDScript when process_key_event returns mode_handler=true.
    #[func]
    fn handle_mode_input(&mut self, event: Gd<godot::classes::InputEventKey>) {
        // Command-line mode
        if self.command_mode {
            self.handle_command_mode_input(&event);
            return;
        }

        // Search mode
        if self.search_mode {
            self.handle_search_mode_input(&event);
            return;
        }

        // Pending operations
        if self.handle_pending_char_op(&event) {
            return;
        }
        if self.handle_pending_mark_op(&event) {
            return;
        }
        if self.handle_pending_macro_op(&event) {
            return;
        }
        if self.handle_pending_register(&event) {
            return;
        }

        // Insert mode
        if self.is_insert_mode() {
            let result = self.process_insert_key_event_impl(&event);
            self.handle_dispatch_result(result);
            return;
        }

        // Replace mode
        if self.is_replace_mode() {
            let result = self.process_replace_key_event_impl(&event);
            self.handle_dispatch_result(result);
        }
    }

    /// Process a key event and return dispatch information for GDScript.
    /// Returns a Dictionary with:
    /// - "needs_dispatch": bool - whether GDScript should look up the keymap
    /// - "mode": String - current vim mode ("n", "v", "V", etc.)
    /// - "resolved_key": String - resolved key in Neovim notation ("gd", "<C-f>", etc.)
    /// - "mode_handler": bool - whether to call handle_mode_input() instead
    /// - "pass_through": bool - whether to let Godot handle the key (e.g., Ctrl+/)
    #[func]
    fn process_key_event(&mut self, event: Gd<godot::classes::InputEventKey>) -> VarDictionary {
        self.process_key_event_impl(&event)
    }

    /// Get Neovim's current keymaps for a mode via RPC.
    /// Returns a Dictionary of { lhs: rhs } mappings.
    /// Only contains user-defined mappings (not built-in Neovim defaults).
    /// Requires Neovim to be connected; returns empty dict otherwise.
    #[func]
    fn get_neovim_keymaps(&self, mode: GString) -> VarDictionary {
        self.get_neovim_keymaps_impl(&mode.to_string())
    }

    // =========================================================================
    // Action API: #[func] wrappers for GDScript-callable actions
    // Implementation is in actions.rs
    // =========================================================================

    /// Send arbitrary keys to Neovim (generic action for unmapped keys)
    #[func]
    fn action_send_keys(&mut self, keys: GString) {
        self.action_send_keys_impl(&keys.to_string());
    }

    /// Undo (u)
    #[func]
    fn action_undo(&mut self) {
        self.action_undo_impl();
    }

    /// Redo (Ctrl+R)
    #[func]
    fn action_redo(&mut self) {
        self.action_redo_impl();
    }

    /// Page up (Ctrl+B)
    #[func]
    fn action_page_up(&mut self) {
        self.action_page_up_impl();
    }

    /// Page down (Ctrl+F)
    #[func]
    fn action_page_down(&mut self) {
        self.action_page_down_impl();
    }

    /// Half page down (Ctrl+D)
    #[func]
    fn action_half_page_down(&mut self) {
        self.action_half_page_down_impl();
    }

    /// Half page up (Ctrl+U)
    #[func]
    fn action_half_page_up(&mut self) {
        self.action_half_page_up_impl();
    }

    /// Scroll viewport up by one line (Ctrl+Y)
    #[func]
    fn action_scroll_viewport_up(&mut self) {
        self.action_scroll_viewport_up_impl();
    }

    /// Scroll viewport down by one line (Ctrl+E)
    #[func]
    fn action_scroll_viewport_down(&mut self) {
        self.action_scroll_viewport_down_impl();
    }

    /// Increment number under cursor (Ctrl+A)
    #[func]
    fn action_increment(&mut self) {
        self.action_increment_impl();
    }

    /// Decrement number under cursor (Ctrl+X)
    #[func]
    fn action_decrement(&mut self) {
        self.action_decrement_impl();
    }

    /// Jump back in jump list (Ctrl+O)
    #[func]
    fn action_jump_back(&mut self) {
        self.action_jump_back_impl();
    }

    /// Jump forward in jump list (Ctrl+I)
    #[func]
    fn action_jump_forward(&mut self) {
        self.action_jump_forward_impl();
    }

    /// Show file info (Ctrl+G)
    #[func]
    fn action_show_file_info(&mut self) {
        self.action_show_file_info_impl();
    }

    /// Toggle comment (Ctrl+/)
    #[func]
    fn action_toggle_comment(&mut self) {
        self.action_toggle_comment_impl();
    }

    /// Toggle a debugger breakpoint on the active script's caret line.
    #[func]
    fn action_toggle_breakpoint(&mut self) {
        if self.current_editor_type != EditorType::Script {
            return;
        }
        if let Some(editor) = self.current_editor.as_mut() {
            if editor.is_drawing_breakpoints_gutter() {
                let line = editor.get_caret_line();
                let enabled = !editor.is_line_breakpointed(line);
                editor.set_line_as_breakpoint(line, enabled);
            }
        }
    }

    /// Open forward search mode (/)
    #[func]
    fn action_open_search_forward(&mut self) {
        self.action_open_search_forward_impl();
    }

    /// Open backward search mode (?)
    #[func]
    fn action_open_search_backward(&mut self) {
        self.action_open_search_backward_impl();
    }

    /// Open command line (:)
    #[func]
    fn action_open_command_line(&mut self) {
        self.action_open_command_line_impl();
    }

    /// Search word under cursor forward (*)
    #[func]
    fn action_search_word_forward(&mut self) {
        self.action_search_word_forward_impl();
    }

    /// Search word under cursor backward (#)
    #[func]
    fn action_search_word_backward(&mut self) {
        self.action_search_word_backward_impl();
    }

    /// Search next forward (n)
    #[func]
    fn action_search_next(&mut self) {
        self.action_search_next_impl();
    }

    /// Search next backward (N)
    #[func]
    fn action_search_prev(&mut self) {
        self.action_search_prev_impl();
    }

    /// Go to definition (gd) - uses Godot LSP
    #[func]
    fn action_goto_definition(&mut self) {
        self.action_goto_definition_impl();
    }

    /// Go to file under cursor (gf)
    #[func]
    fn action_goto_file(&mut self) {
        self.action_goto_file_impl();
    }

    /// Open URL under cursor (gx)
    #[func]
    fn action_open_url(&mut self) {
        self.action_open_url_impl();
    }

    /// Go to next tab (gt)
    #[func]
    fn action_next_tab(&mut self) {
        self.action_next_tab_impl();
    }

    /// Go to previous tab (gT)
    #[func]
    fn action_prev_tab(&mut self) {
        self.action_prev_tab_impl();
    }

    /// Toggle visual block mode (gv / Ctrl+V alternative)
    #[func]
    fn action_visual_block_toggle(&mut self) {
        self.action_visual_block_toggle_impl();
    }

    /// Join lines without space (gJ)
    #[func]
    fn action_join_no_space(&mut self) {
        self.action_join_no_space_impl();
    }

    /// Move down by display line (gj)
    #[func]
    fn action_display_line_down(&mut self) {
        self.action_display_line_down_impl();
    }

    /// Move up by display line (gk)
    #[func]
    fn action_display_line_up(&mut self) {
        self.action_display_line_up_impl();
    }

    /// Insert at column 0 (gI)
    #[func]
    fn action_insert_at_column_zero(&mut self) {
        self.action_insert_at_column_zero_impl();
    }

    /// Insert at last insert position (gi)
    #[func]
    fn action_insert_at_last_position(&mut self) {
        self.action_insert_at_last_position_impl();
    }

    /// Show character info under cursor (ga)
    #[func]
    fn action_show_char_info(&mut self) {
        self.action_show_char_info_impl();
    }

    /// Repeat last substitution on all lines (g&)
    #[func]
    fn action_repeat_substitution(&mut self) {
        self.action_repeat_substitution_impl();
    }

    /// Paste and move cursor after (gp)
    #[func]
    fn action_paste_move_cursor(&mut self) {
        self.action_paste_move_cursor_impl();
    }

    /// Paste before and move cursor after (gP)
    #[func]
    fn action_paste_before_move_cursor(&mut self) {
        self.action_paste_before_move_cursor_impl();
    }

    /// Move to end of previous word (ge)
    #[func]
    fn action_word_end_backward(&mut self) {
        self.action_word_end_backward_impl();
    }

    /// Move to start of display line (g0)
    #[func]
    fn action_display_line_start(&mut self) {
        self.action_display_line_start_impl();
    }

    /// Move to end of display line (g$)
    #[func]
    fn action_display_line_end(&mut self) {
        self.action_display_line_end_impl();
    }

    /// Move to first non-blank of display line (g^)
    #[func]
    fn action_display_line_first_non_blank(&mut self) {
        self.action_display_line_first_non_blank_impl();
    }

    /// Open fold at current line (zo)
    #[func]
    fn action_fold_open(&mut self) {
        self.action_fold_open_impl();
    }

    /// Close fold at current line (zc)
    #[func]
    fn action_fold_close(&mut self) {
        self.action_fold_close_impl();
    }

    /// Toggle fold at current line (za)
    #[func]
    fn action_fold_toggle(&mut self) {
        self.action_fold_toggle_impl();
    }

    /// Open all folds (zR)
    #[func]
    fn action_fold_open_all(&mut self) {
        self.action_fold_open_all_impl();
    }

    /// Close all folds (zM)
    #[func]
    fn action_fold_close_all(&mut self) {
        self.action_fold_close_all_impl();
    }

    /// Open documentation for word under cursor (K)
    #[func]
    fn action_open_documentation(&mut self) {
        self.action_open_documentation_impl();
    }

    /// Save the current file (:w)
    #[func]
    fn action_save(&mut self) {
        self.action_save_impl();
    }

    /// Save and close (ZZ / :wq)
    #[func]
    fn action_save_and_close(&mut self) {
        self.action_save_and_close_impl();
    }

    /// Close without saving (ZQ / :q!)
    #[func]
    fn action_close_discard(&mut self) {
        self.action_close_discard_impl();
    }

    // =========================================================================
    // State query API: #[func] wrappers for GDScript
    // =========================================================================

    /// Get current Vim mode (n, i, v, V, R, etc.)
    #[func]
    fn get_vim_mode(&self) -> GString {
        self.get_current_mode_impl()
    }

    /// Get the last key pressed (for sequence detection)
    #[func]
    fn get_last_key(&self) -> GString {
        self.get_last_key_impl()
    }

    /// Check if there is a pending operation (f/t/r/m/q/@/")
    #[func]
    fn is_pending_operation(&self) -> bool {
        self.is_pending_operation_impl()
    }

    /// Get the count buffer string (for 3dd, 5j, etc.)
    #[func]
    fn get_count_prefix(&self) -> GString {
        self.get_count_buffer_impl()
    }

    /// Check if currently in insert mode
    #[func]
    fn is_in_insert_mode(&self) -> bool {
        self.is_insert_mode()
    }

    /// Check if currently in replace mode
    #[func]
    fn is_in_replace_mode(&self) -> bool {
        self.is_replace_mode()
    }

    /// Check if currently in visual mode
    #[func]
    fn is_in_visual_mode_query(&self) -> bool {
        self.is_in_visual_mode()
    }

    /// Check if command mode is active
    #[func]
    fn is_in_command_mode(&self) -> bool {
        self.command_mode
    }

    /// Check if search mode is active
    #[func]
    fn is_in_search_mode(&self) -> bool {
        self.search_mode
    }

    /// Check if a macro is currently being recorded
    #[func]
    fn is_recording_macro(&self) -> bool {
        self.is_recording_macro_impl()
    }
}

/// Private helper methods for Neovim instance management
impl GodotNeovimPlugin {
    /// Get Neovim client for a specific editor type
    /// Use this when you need to borrow other fields mutably while holding the neovim reference
    pub(super) fn neovim_for(&self, editor_type: EditorType) -> Option<&Mutex<NeovimClient>> {
        match editor_type {
            EditorType::Shader => self.shader_neovim.as_ref(),
            _ => self.script_neovim.as_ref(),
        }
    }

    /// Get the current Neovim client based on current_editor_type
    /// Note: This borrows self, so you cannot mutably borrow other fields while holding the result
    pub(super) fn get_current_neovim(&self) -> Option<&Mutex<NeovimClient>> {
        self.neovim_for(self.current_editor_type)
    }

    /// Initialize the plugin. Called by plugin.gd via set_plugin_active(true).
    /// Separated from enter_tree() because GDExtension plugins are auto-loaded by Godot
    /// regardless of the addon enabled/disabled state in Project Settings.
    fn activate_plugin_impl(&mut self) {
        crate::verbose_print!("[godot-neovim] v{} activating", VERSION);

        // Initialize settings first
        settings::initialize_settings();

        // Validate Neovim path
        let validation = settings::validate_current_path();
        if !validation.is_valid() {
            godot_warn!("[godot-neovim] Neovim validation failed, plugin may not work correctly");
        }

        // Get addons path for Lua plugin
        let addons_path = ProjectSettings::singleton()
            .globalize_path("res://addons/godot-neovim")
            .to_string();

        // Initialize Neovim client for ScriptEditor
        match NeovimClient::new() {
            Ok(mut client) => {
                if let Err(e) = client.start(Some(&addons_path)) {
                    godot_error!(
                        "[godot-neovim] Failed to start Neovim for ScriptEditor: {}",
                        e
                    );
                    return;
                }
                self.script_neovim = Some(Mutex::new(client));
                crate::verbose_print!("[godot-neovim] ScriptEditor Neovim initialized");
            }
            Err(e) => {
                godot_error!(
                    "[godot-neovim] Failed to create Neovim client for ScriptEditor: {}",
                    e
                );
                return;
            }
        }

        // Initialize Neovim client for ShaderEditor (separate instance)
        match NeovimClient::new() {
            Ok(mut client) => {
                if let Err(e) = client.start(Some(&addons_path)) {
                    godot_error!(
                        "[godot-neovim] Failed to start Neovim for ShaderEditor: {}",
                        e
                    );
                    // Continue with ScriptEditor only
                } else {
                    self.shader_neovim = Some(Mutex::new(client));
                    crate::verbose_print!("[godot-neovim] ShaderEditor Neovim initialized");
                }
            }
            Err(e) => {
                godot_warn!(
                    "[godot-neovim] Failed to create Neovim client for ShaderEditor: {}",
                    e
                );
                // Continue with ScriptEditor only
            }
        }

        // Create LSP client only if use_thread is enabled in editor settings
        // (LSP server won't respond without threading enabled)
        let use_thread = EditorInterface::singleton()
            .get_editor_settings()
            .map(|settings| {
                settings
                    .get_setting("network/language_server/use_thread")
                    .try_to::<bool>()
                    .unwrap_or(false)
            })
            .unwrap_or(false);

        if use_thread {
            let lsp_client = Arc::new(GodotLspClient::new());
            self.godot_lsp = Some(lsp_client);
            self.lsp_connected = true;
            crate::verbose_print!("[godot-neovim] LSP client initialized (use_thread=true)");
        } else {
            crate::verbose_print!("[godot-neovim] LSP disabled (use_thread=false)");
        }

        // Create mode indicator label and recording indicator
        self.create_mode_label();
        self.create_recording_label();

        // Connect to script editor signals
        self.connect_script_editor_signals();

        // Connect to settings changed signal
        self.connect_settings_signals();

        // Try to find existing CodeEdit (indicates hot reload if found)
        self.find_current_code_edit();
        if self.current_editor.is_some() {
            crate::verbose_print!(
                "[godot-neovim] Found existing CodeEdit - triggering full reinitialization (hot reload)"
            );
            // Trigger full reinitialization via deferred call
            // This uses the same flow as on_script_changed for consistent behavior
            self.script_changed_pending.set(true);
        }

        // Enable process() to be called every frame for checking redraw events
        self.base_mut().set_process(true);

        crate::verbose_print!("[godot-neovim] Plugin activated successfully");
    }

    /// Clean up the plugin. Called by plugin.gd via set_plugin_active(false) or from exit_tree().
    fn deactivate_plugin_impl(&mut self) {
        self.clear_pending_neovim_switch();
        crate::verbose_print!("[godot-neovim] Plugin deactivating");

        // Disable process() first
        self.base_mut().set_process(false);

        // Cleanup mode labels (check if still valid before freeing)
        if let Some(mut label) = self.mode_label.take() {
            if label.is_instance_valid() {
                label.queue_free();
            }
        }
        if let Some(mut label) = self.shader_mode_label.take() {
            if label.is_instance_valid() {
                label.queue_free();
            }
        }
        if let Some(mut label) = self.recording_label.take() {
            if label.is_instance_valid() {
                label.queue_free();
            }
        }
        if let Some(mut label) = self.shader_recording_label.take() {
            if label.is_instance_valid() {
                label.queue_free();
            }
        }

        // Restore standard line caret before disconnecting
        if let Some(ref mut editor) = self.current_editor {
            editor.set_caret_type(godot::classes::text_edit::CaretType::LINE);
        }

        // Disconnect from gui_input signal
        self.disconnect_gui_input_signal();
        self.disconnect_text_changed_signal();

        // Clear current editor reference
        self.current_editor = None;

        self.pending_lsp = None;
        // Disconnect and clear LSP client
        if let Some(ref lsp) = self.godot_lsp {
            lsp.disconnect();
        }
        self.godot_lsp = None;

        // Neovim clients will be stopped when dropped (with timeout)
        self.script_neovim = None;
        self.shader_neovim = None;

        self.pending_insert_cursor_sync = false;
        self.plugin_active = false;
        crate::verbose_print!("[godot-neovim] Plugin deactivated");
    }
}
