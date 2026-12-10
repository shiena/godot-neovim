## GDScript input handler for GodotNeovim.
##
## Dispatches resolved key sequences to plugin action methods based on keymaps.
## Register this handler with the plugin to enable GDScript-based key dispatch,
## which allows customizing key bindings without recompiling the GDExtension.
##
## Usage (automatic):
##   The plugin automatically instantiates and sets up this handler on startup.
##
## Usage (manual):
##   var input_handler = GodotNeovimInput.new()
##   input_handler.setup(plugin)
class_name GodotNeovimInput
extends RefCounted

## Reference to the GodotNeovimPlugin instance.
var plugin: Object

## Mode-specific keymaps: { mode_string: { key_string: action_or_callable } }
## Modes: "n" (normal), "v"/"V"/"\x16" (visual variants), "i" (insert), "R" (replace)
var keymaps: Dictionary = {}

## Visual mode keys (all visual variants share the same keymap)
const VISUAL_MODES: PackedStringArray = ["v", "V", "\u0016"]

## Insert mode aliases — Neovim may report either "i" or "insert"
const INSERT_MODES: PackedStringArray = ["i", "insert"]

## Replace mode aliases — Neovim may report either "R" or "replace"
const REPLACE_MODES: PackedStringArray = ["R", "replace"]


func _init() -> void:
	pass


## Initialize the input handler with a plugin reference.
## Call this after instantiation (ClassDB.instantiate cannot pass constructor args).
func setup(p_plugin: Object) -> void:
	plugin = p_plugin

	var settings := EditorInterface.get_editor_settings()
	for entry: String in ["leader", "local_leader"]:
		var path := "godot_neovim/" + entry
		var default_key := "<Space>" if entry == "leader" else ","
		if not settings.has_setting(path):
			settings.set_setting(path, default_key)
		settings.set_initial_value(path, default_key, false)
	settings.settings_changed.connect(_on_settings_changed)

	# Load default keymaps
	keymaps["n"] = GodotNeovimDefaultKeymaps.get_normal_keymap()
	var visual_map := GodotNeovimDefaultKeymaps.get_visual_keymap()
	for mode in VISUAL_MODES:
		keymaps[mode] = visual_map.duplicate()
	var insert_map := GodotNeovimDefaultKeymaps.get_insert_keymap()
	for mode in INSERT_MODES:
		keymaps[mode] = insert_map.duplicate()
	var replace_map := GodotNeovimDefaultKeymaps.get_replace_keymap()
	for mode in REPLACE_MODES:
		keymaps[mode] = replace_map.duplicate()

	# Load custom keymaps from EditorSettings (godot_neovim/custom_keymaps)
	_load_custom_keymaps_from_settings()

	# Tell Rust which insert/replace keys have non-default bindings
	_push_custom_dispatch_keys()

	# Note: input handler registration is done by plugin.gd after setup() returns,
	# to avoid re-entrant borrow issues with &mut self.



## Dispatch callback, invoked via call_deferred from Rust input() to avoid re-entrant borrow.
## Rust handles mouse, key filtering, mode routing, and key resolution in input().
## This method only does keymap lookup and action dispatch.
## [param resolved_key] Key string in Neovim notation (e.g., "gd", "<C-f>", "ZZ")
## [param mode] Current vim mode ("n", "v", "V", etc.)
func _on_dispatch(resolved_key: String, mode: String) -> void:
	# Look up action in keymap
	var keymap: Dictionary = _get_keymap_for_mode(mode)
	var action = keymap.get(resolved_key, "")

	# All plugin calls use call_deferred to avoid re-entrant &mut self borrow.
	# _dispatch_key_to_gdscript holds &mut self while calling this method,
	# so direct plugin calls would cause a borrow conflict in godot-rs.
	if action is Callable:
		action.call_deferred()
	elif action is String and action != "":
		if action == "action_send_keys":
			# action_send_keys requires the key notation argument; without it
			# the deferred call fails with "too few arguments" and the key is
			# silently dropped (all default insert/replace entries use this).
			plugin.call_deferred(&"action_send_keys", resolved_key)
		else:
			plugin.call_deferred(action)
	else:
		# Key not in keymap - send directly to Neovim
		plugin.call_deferred(&"action_send_keys", resolved_key)


## Get the keymap for a given mode.
func _get_keymap_for_mode(mode: String) -> Dictionary:
	if keymaps.has(mode):
		return keymaps[mode]
	# Fallback to normal mode keymap
	return keymaps.get("n", {})



## Apply keymap changes from the keymap editor.
## Called by GodotNeovimKeymapEditor when changes are saved.
## [param p_changes] Dictionary with format: { "n": { "set": {}, "removed": [] }, "v": ... }
func apply_keymap_changes(p_changes: Dictionary) -> void:
	# Rebuild keymaps from defaults
	keymaps["n"] = GodotNeovimDefaultKeymaps.get_normal_keymap()
	var visual_map := GodotNeovimDefaultKeymaps.get_visual_keymap()
	for mode in VISUAL_MODES:
		keymaps[mode] = visual_map.duplicate()
	var insert_map := GodotNeovimDefaultKeymaps.get_insert_keymap()
	for mode in INSERT_MODES:
		keymaps[mode] = insert_map.duplicate()
	var replace_map := GodotNeovimDefaultKeymaps.get_replace_keymap()
	for mode in REPLACE_MODES:
		keymaps[mode] = replace_map.duplicate()

	# Apply changes (set overrides, remove bindings)
	for mode_key in p_changes:
		if mode_key == "v":
			# "v" entry from editor applies to all visual variants
			for vm in VISUAL_MODES:
				_apply_mode_changes(vm, p_changes[mode_key])
			continue
		if mode_key == "i":
			for im in INSERT_MODES:
				_apply_mode_changes(im, p_changes[mode_key])
			continue
		if mode_key == "R":
			for rm in REPLACE_MODES:
				_apply_mode_changes(rm, p_changes[mode_key])
			continue
		if keymaps.has(mode_key):
			_apply_mode_changes(mode_key, p_changes[mode_key])

	# Re-sync the custom-key sets with Rust after any keymap change
	_push_custom_dispatch_keys()



## Apply changes for a single mode.
func _apply_mode_changes(mode: String, mode_changes: Dictionary) -> void:
	if not keymaps.has(mode):
		return
	var removed: Array = mode_changes.get("removed", [])
	for key in removed:
		keymaps[mode].erase(key)
	var set_dict: Dictionary = mode_changes.get("set", {})
	for key in set_dict:
		keymaps[mode][key] = set_dict[key]


## Load custom keymaps from EditorSettings (godot_neovim/custom_keymaps).
## Same format as keymap_editor.gd saves.
func _load_custom_keymaps_from_settings() -> void:
	var settings := EditorInterface.get_editor_settings()
	if not settings:
		return
	var settings_key := "godot_neovim/custom_keymaps"
	if not settings.has_setting(settings_key):
		return
	var json_str: String = settings.get_setting(settings_key)
	if json_str.is_empty():
		return
	var json := JSON.new()
	if json.parse(json_str) != OK:
		push_warning("[godot-neovim] Failed to parse custom_keymaps from EditorSettings")
		return
	var data: Dictionary = json.data
	for mode_key in data:
		if mode_key == "v":
			for vm in VISUAL_MODES:
				_apply_mode_changes(vm, data[mode_key])
		elif mode_key == "i":
			for im in INSERT_MODES:
				_apply_mode_changes(im, data[mode_key])
		elif mode_key == "R":
			for rm in REPLACE_MODES:
				_apply_mode_changes(rm, data[mode_key])
		elif keymaps.has(mode_key):
			_apply_mode_changes(mode_key, data[mode_key])


## Report keys with non-default bindings to Rust.
## In insert/replace mode the Rust dispatcher sends unlisted Ctrl/Alt keys to
## Neovim synchronously (preserving keystroke ordering with same-frame plain
## characters) and only routes the listed keys through the deferred GDScript
## dispatch. In normal/visual mode the listed modifier keys (e.g. "<C-s>",
## "<D-s>") are dispatched instead of being sent to Neovim.
func _push_custom_dispatch_keys() -> void:
	if not plugin:
		return
	_push_leader_bindings()
	var escape_keys := PackedStringArray()
	for key in keymaps.get("i", {}):
		var action = keymaps["i"][key]
		if action is String and action == "action_escape":
			escape_keys.append(key)
	plugin.call_deferred(&"set_insert_escape_keys", escape_keys)
	for mode in ["n", "v", "i", "R"]:
		var custom := PackedStringArray()
		var keymap: Dictionary = keymaps.get(mode, {})
		for key in keymap:
			var action = keymap[key]
			# "action_send_keys" is the default (forward to Neovim); anything
			# else — another action string or a Callable — needs GDScript dispatch.
			if not (action is String and action == "action_send_keys"):
				custom.append(key)
		plugin.call_deferred(&"set_custom_dispatch_keys", mode, custom)


func _on_settings_changed() -> void:
	var settings := EditorInterface.get_editor_settings()
	if settings.check_changed_settings_in_group("godot_neovim"):
		_push_leader_bindings()


func _push_leader_bindings() -> void:
	var settings := EditorInterface.get_editor_settings()
	var sequences := PackedStringArray()
	var names := PackedStringArray()
	# Local bindings take precedence if both settings use the same key.
	for prefix: String in ["<LocalLeader>", "<Leader>"]:
		var setting := "local_leader" if prefix == "<LocalLeader>" else "leader"
		var key := str(settings.get_setting("godot_neovim/" + setting))
		if key.to_lower() == "<space>":
			key = " "
		if key.length() != 1:
			continue
		for name: String in keymaps.get("n", {}):
			if name.to_lower().begins_with(prefix.to_lower()) and name.length() > prefix.length():
				sequences.append(key + name.substr(prefix.length()))
				var action = keymaps["n"][name]
				names.append("" if action is String and action == "action_send_keys" else name)
	plugin.call_deferred(&"set_leader_bindings", sequences, names)


## Disconnect this input handler from the plugin.
func disconnect_handler() -> void:
	if plugin:
		var settings := EditorInterface.get_editor_settings()
		if settings.settings_changed.is_connected(_on_settings_changed):
			settings.settings_changed.disconnect(_on_settings_changed)
		plugin.clear_input_handler()
