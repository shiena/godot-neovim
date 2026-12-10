@tool
extends Node

## Test runner for godot-neovim.
##
## Test cases are JSON files in `tests/`. Each case is a Dictionary with:
##
##   id            int    Unique identifier (sorted ascending)
##   name          str    Human-readable test name
##   text          str    Initial CodeEdit text (set via direct API + sync)
##   cursor        [l,c]  Initial cursor position (0-indexed line, col)
##   keys          [str]  Optional: Neovim-notation keys via action_send_keys
##   steps         [dict] Optional: mixed key/event sequence (see _run_step)
##                          {"send": "..."} → action_send_keys
##                          {"event": "BACKSPACE", "ctrl": true} → InputEventKey
##                          {"wait": 0.1} → delay seconds
##                          {"open": "res://..."} → switch script editor tab
##                            (optional "open_wait": settle time, default 0.6)
##                          {"godot_append": "...", "path": "res://..."}
##                            → edit the CodeEdit through Godot's API, the way
##                            Godot itself inserts a signal callback: caret to
##                            the end, insert text there. "path" (optional)
##                            targets an open script that is not current.
##   initial_path  str    Optional: open this script before setting up the case.
##   ui_case       str    Optional: run a named editor UI fixture instead of steps.
##   steps also accept {"ex": "..."} through the plugin command line and
##   {"frame_probe": seconds} to measure editor responsiveness.
##   interval      float  Optional: delay between keys/events (default 0.05s)
##   sync_wait     float  Optional: post-keys Neovim sync wait (default 0.3s)
##   category      str    Optional: tag override (defaults to filename stem)
##   keymap        dict   Optional: temporary keymap bindings for this test,
##                          { mode: { key: action } } (mode: n/v/i/R).
##                          Restored after the test.
##
##   expect_text          str    Expected CodeEdit text after run
##   expect_cursor        [l,c]  Expected cursor position
##   expect_mode          str    Expected vim mode (n/i/v/V/R/c)
##   expect_macro_buffer  [str]  Expected macro buffer contents
##   expect_pending_insert_register  bool  Expected pending <C-r> state
##   expect_saved         bool   Whether the buffer matches the file on disk.
##                               The file's original content is restored
##                               after the test.
##
## Either `keys` or `steps` (not both) is required; presence of any expect_*
## determines which axes are checked.

var plugin: Node
var test_plugin: EditorPlugin
var results: Array[Dictionary] = []
var running: bool = false
var _max_command_submit_ms: float = 0.0
var _probe_frames: int = 0
var _max_probe_gap_ms: float = 0.0

# Diagnostics: ring buffer of recent steps for failure reports
var _recent_actions: Array[String] = []
const RECENT_ACTIONS_CAP := 20


func setup(p_plugin: Node, p_test_plugin: EditorPlugin) -> void:
	plugin = p_plugin
	test_plugin = p_test_plugin


# ---- Public entry points ----

func run_tests(filter: String = "") -> void:
	var cases := _load_test_cases()
	if filter != "":
		cases = cases.filter(func(t: Dictionary) -> bool: return str(t.id) == filter)
	await _run_cases(cases)


func run_test(id: int) -> void:
	var cases := _load_test_cases()
	var picked := cases.filter(func(t: Dictionary) -> bool: return int(t.id) == id)
	if picked.is_empty():
		_log("[color=red]Test %d not found[/color]" % id)
		return
	await _run_cases(picked)


## Run tests filtered by category (JSON filename stem, e.g. "insert_mode")
## and optional substring match against test name.
func run_filtered(category: String, name_pattern: String) -> void:
	var cases := _load_test_cases()
	if category != "" and category != "all":
		cases = cases.filter(func(t: Dictionary) -> bool:
			return t.get("category", "") == category)
	if name_pattern != "":
		var lower := name_pattern.to_lower()
		cases = cases.filter(func(t: Dictionary) -> bool:
			return String(t.get("name", "")).to_lower().contains(lower))
	await _run_cases(cases)


## List all test categories (filename stems) for UI population.
func list_categories() -> PackedStringArray:
	var cats := PackedStringArray()
	var base_path := "res://addons/godot-neovim-test/tests/"
	var dir := DirAccess.open(base_path)
	if not dir:
		return cats
	dir.list_dir_begin()
	var file_name := dir.get_next()
	while file_name != "":
		if file_name.ends_with(".json"):
			cats.append(file_name.trim_suffix(".json"))
		file_name = dir.get_next()
	cats.sort()
	return cats


# ---- Core run loop ----

func _run_cases(cases: Array) -> void:
	if running:
		return
	running = true
	test_plugin.set_running(true)
	results.clear()

	_log("=== Running %d tests ===" % cases.size())

	for i in range(cases.size()):
		test_plugin.update_progress(i, cases.size())
		await _run_single(cases[i])

	test_plugin.update_progress(cases.size(), cases.size())
	_print_summary()
	_save_results()
	running = false
	test_plugin.set_running(false)


func _run_single(t: Dictionary) -> void:
	if t.has("ui_case"):
		var suite = preload("res://addons/godot-neovim-test/editor_ui_tests.gd").new()
		add_child(suite)
		var result: Dictionary = await suite.run_case(t, plugin, test_plugin)
		if not result.has("passed"):
			result = {
				"id": t.id, "name": t.name, "category": "editor_ui", "passed": false,
				"diff": {"error": "Editor UI fixture did not complete; see the Godot log."}
			}
		results.append(result)
		_log("  %s: %s" % ["PASS" if result.passed else "FAIL", t.name])
		if not result.passed:
			_log(JSON.stringify(result.diff))
		suite.queue_free()
		return
	_log("TEST %d: %s ..." % [t.id, t.name])
	_recent_actions.clear()
	_max_command_submit_ms = 0.0
	_probe_frames = 0
	_max_probe_gap_ms = 0.0

	# 1. Ensure normal mode + clean buffer setup
	await _reset_to_normal()
	if t.has("initial_path"):
		await _run_step({"open": t.initial_path}, 0.05)
	await _setup_buffer(t)

	# 2. Set cursor
	if t.has("cursor"):
		await _set_cursor(t.cursor[0], t.cursor[1])

	# 2b. Temporary keymap bindings / original file content for save tests
	var saved_keymaps = null
	if t.has("keymap"):
		saved_keymaps = await _apply_test_keymap(t.keymap)
	var script_path := _get_current_script_path()
	var original_file := ""
	if t.has("expect_saved") and script_path != "":
		original_file = FileAccess.get_file_as_string(script_path)

	# 3. Execute steps (preferred) or keys (legacy)
	var interval: float = float(t.get("interval", 0.05))
	if t.has("steps"):
		for step in t.steps:
			await _run_step(step, interval)
	elif t.has("keys"):
		for key in t.keys:
			_record_recent("send", str(key))
			plugin.action_send_keys(key)
			await get_tree().create_timer(interval).timeout

	# 4. Wait for Neovim → Godot sync to settle
	var sync_wait: float = float(t.get("sync_wait", 0.3))
	await get_tree().create_timer(sync_wait).timeout

	# 5. Verify
	var result := _check(t)
	results.append(result)

	# 5b. Undo test-only state
	if saved_keymaps != null:
		await _restore_keymap(saved_keymaps)
	if t.has("expect_saved") and script_path != "":
		await _restore_file(script_path, original_file)

	# 6. Log result with diagnostics on failure
	var status := "[color=green]PASS[/color]" if result.passed else "[color=red]FAIL[/color]"
	_log("  %s: %s" % [status, t.name])
	if not result.passed:
		_log_failure_diagnostics(t, result)


# ---- Step execution ----

func _run_step(step: Dictionary, interval: float) -> void:
	if step.has("ex"):
		_record_recent("ex", str(step.ex))
		plugin.action_open_command_line()
		var viewport := EditorInterface.get_base_control().get_viewport()
		for character in String(step.ex):
			var key := InputEventKey.new()
			key.pressed = true
			key.unicode = character.unicode_at(0)
			key.keycode = character.to_upper().unicode_at(0)
			viewport.push_input(key)
		var enter := InputEventKey.new()
		enter.pressed = true
		enter.keycode = KEY_ENTER
		var started := Time.get_ticks_usec()
		viewport.push_input(enter)
		_max_command_submit_ms = maxf(_max_command_submit_ms, (Time.get_ticks_usec() - started) / 1000.0)
		await get_tree().process_frame
	elif step.has("frame_probe"):
		var deadline := Time.get_ticks_msec() + int(float(step.frame_probe) * 1000)
		var previous := Time.get_ticks_usec()
		while Time.get_ticks_msec() < deadline:
			await get_tree().process_frame
			var now := Time.get_ticks_usec()
			_max_probe_gap_ms = maxf(_max_probe_gap_ms, (now - previous) / 1000.0)
			previous = now
			_probe_frames += 1
	elif step.has("send"):
		_record_recent("send", str(step.send))
		plugin.action_send_keys(step.send)
		await get_tree().create_timer(interval).timeout
	elif step.has("event"):
		var modifiers := ""
		if step.get("ctrl", false): modifiers += "C-"
		if step.get("alt", false): modifiers += "A-"
		if step.get("shift", false): modifiers += "S-"
		if step.get("meta", false): modifiers += "M-"
		_record_recent("event", "<%s%s>" % [modifiers, step.event])
		_inject_key_event(step)
		await get_tree().create_timer(interval).timeout
	elif step.has("wait"):
		await get_tree().create_timer(float(step.wait)).timeout
	elif step.has("godot_append"):
		var target := String(step.get("path", ""))
		_record_recent("godot_append", target.get_file() if target != "" else "current")
		var ce := _get_code_edit_for(target)
		if ce:
			var last := ce.get_line_count() - 1
			ce.set_caret_line(last)
			ce.set_caret_column(ce.get_line(last).length())
			ce.insert_text_at_caret(String(step.godot_append))
		else:
			_log("[color=yellow]No CodeEdit for: %s[/color]" % target)
		await get_tree().create_timer(interval).timeout
	elif step.has("open"):
		# Switch the script editor to another script (buffer-switching tests).
		# The plugin's script-change processing is deferred with retries, so
		# wait for it to settle before the next step.
		_record_recent("open", String(step.open).get_file())
		var res = load(String(step.open))
		if res:
			EditorInterface.edit_resource(res)
		else:
			_log("[color=yellow]Cannot load script: %s[/color]" % step.open)
		await get_tree().create_timer(float(step.get("open_wait", 0.6))).timeout
	else:
		_log("[color=yellow]Unknown step type: %s[/color]" % JSON.stringify(step))


## Build an InputEventKey from a step Dictionary and dispatch it through
## Godot's input system so the plugin's input() / process_*_key_event_impl
## chain runs exactly as it would for a real keypress.
func _inject_key_event(step: Dictionary) -> void:
	var event := InputEventKey.new()
	var keycode_name := String(step.event)
	event.keycode = OS.find_keycode_from_string(keycode_name)
	if event.keycode == 0:
		_log("[color=yellow]Unknown keycode: %s[/color]" % keycode_name)
		return
	event.physical_keycode = event.keycode
	if step.has("key_label"):
		event.key_label = OS.find_keycode_from_string(String(step.key_label))
	event.ctrl_pressed = step.get("ctrl", false)
	event.alt_pressed = step.get("alt", false)
	event.shift_pressed = step.get("shift", false)
	event.meta_pressed = step.get("meta", false)
	event.pressed = true

	# Set unicode for printable letter keys so key_event_to_nvim_notation
	# can resolve them (Godot doesn't auto-fill this for synthetic events).
	if step.has("unicode"):
		event.unicode = int(step.unicode)
	elif event.keycode >= KEY_A and event.keycode <= KEY_Z:
		var ch := char(event.keycode)
		event.unicode = (ch.to_lower() if not event.shift_pressed else ch).unicode_at(0)

	# push_input (not Input.parse_input_event): deliver straight to the editor
	# viewport's shortcut/gui phases. parse_input_event goes through the OS
	# input queue where some modified nav keys (Ctrl+Left/Home) get consumed
	# before reaching the CodeEdit.
	var vp := EditorInterface.get_base_control().get_viewport()
	vp.push_input(event)


# ---- Buffer setup ----

func _reset_to_normal() -> void:
	# Cancel any pending operator / register / macro state, exit to normal.
	plugin.action_send_keys("<Esc>")
	await get_tree().create_timer(0.05).timeout


func _setup_buffer(t: Dictionary) -> void:
	if not t.has("text"):
		return
	var code_edit := _get_code_edit()
	if not code_edit:
		return
	# Direct API set is robust for any text content (no <, \n escaping needed).
	code_edit.set_text(String(t.text))
	# Force Godot → Neovim sync so the test starts with both buffers identical.
	if plugin.has_method("sync_buffer_for_test"):
		plugin.sync_buffer_for_test()
	else:
		# Backwards compat: fall back to the older buffer-after-toggle-comment hook.
		plugin.call_deferred("sync_buffer_after_toggle_comment")
	await get_tree().create_timer(0.15).timeout


func _set_cursor(line: int, col: int) -> void:
	plugin.action_send_keys(":call cursor(%d,%d)<CR>" % [line + 1, col + 1])
	await get_tree().create_timer(0.1).timeout


# ---- Verification ----

func _check(t: Dictionary) -> Dictionary:
	var result: Dictionary = {
		"id": t.id,
		"name": t.name,
		"category": t.get("category", ""),
		"passed": true,
		"diff": {},
	}
	if t.has("expect_max_command_submit_ms"):
		result["metrics"] = {
			"command_submit_ms": _max_command_submit_ms,
			"probe_frames": _probe_frames,
			"max_probe_gap_ms": _max_probe_gap_ms,
		}
	if (t.has("expect_max_command_submit_ms")
			and _max_command_submit_ms > float(t.expect_max_command_submit_ms)):
		result.passed = false
		result.diff["command_submit_ms"] = {
			"expected": t.expect_max_command_submit_ms,
			"actual": _max_command_submit_ms,
		}
	if t.has("expect_min_probe_frames") and _probe_frames < int(t.expect_min_probe_frames):
		result.passed = false
		result.diff["probe_frames"] = {"expected": t.expect_min_probe_frames, "actual": _probe_frames}
	if t.has("expect_max_probe_gap_ms") and _max_probe_gap_ms > float(t.expect_max_probe_gap_ms):
		result.passed = false
		result.diff["probe_gap_ms"] = {"expected": t.expect_max_probe_gap_ms, "actual": _max_probe_gap_ms}
	var code_edit := _get_code_edit()
	if not code_edit:
		result.passed = false
		result.diff["error"] = {"expected": "CodeEdit found", "actual": "null"}
		return result

	if t.has("expect_breakpoints"):
		var actual := code_edit.get_breakpointed_lines()
		if actual != PackedInt32Array(t.expect_breakpoints):
			result.passed = false
			result.diff["breakpoints"] = {"expected": t.expect_breakpoints, "actual": actual}

	if t.has("expect_text"):
		# Strip only trailing newlines (NOT spaces/tabs) so expectations
		# with trailing whitespace like "hello " remain testable.
		var actual: String = code_edit.get_text()
		while actual.ends_with("\n"):
			actual = actual.substr(0, actual.length() - 1)
		if actual != t.expect_text:
			result.passed = false
			result.diff["text"] = {"expected": t.expect_text, "actual": actual}

	if t.has("expect_cursor"):
		var line := code_edit.get_caret_line()
		var col := code_edit.get_caret_column()
		if line != t.expect_cursor[0] or col != t.expect_cursor[1]:
			result.passed = false
			result.diff["cursor"] = {
				"expected": t.expect_cursor,
				"actual": [line, col],
			}

	if t.has("expect_mode"):
		var mode: String = plugin.get_vim_mode()
		if mode != t.expect_mode:
			result.passed = false
			result.diff["mode"] = {"expected": t.expect_mode, "actual": mode}

	if t.has("expect_macro_buffer") and plugin.has_method("get_macro_buffer_for_test"):
		var actual_macro: Array = Array(plugin.get_macro_buffer_for_test())
		var expected_macro: Array = t.expect_macro_buffer
		if actual_macro != expected_macro:
			result.passed = false
			result.diff["macro_buffer"] = {
				"expected": expected_macro,
				"actual": actual_macro,
			}

	if t.has("expect_pending_insert_register") \
			and plugin.has_method("is_pending_insert_register_for_test"):
		var actual_pending: bool = plugin.is_pending_insert_register_for_test()
		var expected_pending: bool = bool(t.expect_pending_insert_register)
		if actual_pending != expected_pending:
			result.passed = false
			result.diff["pending_insert_register"] = {
				"expected": expected_pending,
				"actual": actual_pending,
			}

	if t.has("expect_saved"):
		var path := _get_current_script_path()
		var on_disk := _strip_trailing_newlines(FileAccess.get_file_as_string(path))
		var actual_saved := path != "" and on_disk == _strip_trailing_newlines(code_edit.get_text())
		if actual_saved != bool(t.expect_saved):
			result.passed = false
			result.diff["saved"] = {"expected": bool(t.expect_saved), "actual": actual_saved}

	return result


# ---- Keymap / file helpers ----

## The GodotNeovimInput instance, reached through the keymap editor dock.
func _get_input_handler() -> Object:
	# The dock may be renamed/wrapped by the editor, so match by class.
	for node in EditorInterface.get_base_control().find_children("*", "Control", true, false):
		if node is GodotNeovimKeymapEditor:
			return node.input_handler
	return null


## Apply { mode: { key: action } } on top of the current keymaps.
## Returns a deep copy of the previous keymaps for _restore_keymap().
func _apply_test_keymap(keymap: Dictionary) -> Variant:
	var handler := _get_input_handler()
	if not handler:
		_log("[color=yellow]Input handler not found; keymap not applied[/color]")
		return null
	var backup: Dictionary = handler.keymaps.duplicate(true)
	var modes_for := {
		"n": ["n"],
		"v": Array(handler.VISUAL_MODES),
		"i": Array(handler.INSERT_MODES),
		"R": Array(handler.REPLACE_MODES),
	}
	for mode in keymap:
		for m in modes_for.get(mode, [mode]):
			handler._apply_mode_changes(m, {"set": keymap[mode]})
	handler._push_custom_dispatch_keys()
	# set_custom_dispatch_keys is call_deferred
	await get_tree().process_frame
	return backup


func _restore_keymap(backup: Dictionary) -> void:
	var handler := _get_input_handler()
	if not handler:
		return
	handler.keymaps = backup
	handler._push_custom_dispatch_keys()
	await get_tree().process_frame


func _get_current_script_path() -> String:
	var se := EditorInterface.get_script_editor()
	if se and se.get_current_script():
		return se.get_current_script().resource_path
	return ""


## Put the original content back into the buffer and save it through the
## plugin, so the editor's in-memory script matches the file again.
func _restore_file(path: String, original: String) -> void:
	# Godot saves scripts with LF even when the original file used CRLF.
	# Ignore that difference to avoid triggering an external-change dialog.
	var normalized_original := original.replace("\r\n", "\n")
	if FileAccess.get_file_as_string(path).replace("\r\n", "\n") == normalized_original:
		return
	var code_edit := _get_code_edit()
	if code_edit:
		code_edit.set_text(original)
		if plugin.has_method("sync_buffer_for_test"):
			plugin.sync_buffer_for_test()
		await get_tree().create_timer(0.15).timeout
		plugin.action_save()
		await get_tree().create_timer(0.3).timeout
	if FileAccess.get_file_as_string(path).replace("\r\n", "\n") != normalized_original:
		_log("[color=yellow]Could not restore %s through the editor; writing it directly[/color]" % path)
		var f := FileAccess.open(path, FileAccess.WRITE)
		if f:
			f.store_string(original)
			f.close()


static func _strip_trailing_newlines(text: String) -> String:
	while text.ends_with("\n"):
		text = text.substr(0, text.length() - 1)
	return text


# ---- Failure diagnostics ----

func _log_failure_diagnostics(_t: Dictionary, result: Dictionary) -> void:
	for key in result.diff:
		var d: Dictionary = result.diff[key]
		_log("    [color=red]%s[/color]: expected=%s actual=%s" % [
			key, _short(d.expected), _short(d.actual)
		])

	# Buffer snapshot with cursor visualization.
	var code_edit := _get_code_edit()
	if code_edit:
		var line := code_edit.get_caret_line()
		var col := code_edit.get_caret_column()
		_log("    cursor: line=%d col=%d  mode=%s" % [line, col, plugin.get_vim_mode()])
		var lines: PackedStringArray = code_edit.get_text().split("\n")
		var first := max(0, line - 2)
		var last := min(lines.size() - 1, line + 2)
		for i in range(first, last + 1):
			var marker := ">" if i == line else " "
			var content := lines[i]
			if i == line:
				# Highlight caret column
				var safe_col := clamp(col, 0, content.length())
				content = content.substr(0, safe_col) + "|" + content.substr(safe_col)
			_log("    %s %4d: %s" % [marker, i, content])

	# Recent action trail (last N steps).
	if not _recent_actions.is_empty():
		_log("    recent: %s" % ", ".join(_recent_actions))

	# Attach diagnostics to the result for the JSON dump.
	result["diagnostics"] = {
		"buffer": code_edit.get_text() if code_edit else "",
		"cursor": [code_edit.get_caret_line(), code_edit.get_caret_column()] if code_edit else [],
		"mode": plugin.get_vim_mode(),
		"recent_actions": _recent_actions.duplicate(),
	}


func _record_recent(kind: String, payload: String) -> void:
	_recent_actions.append("%s(%s)" % [kind, payload])
	if _recent_actions.size() > RECENT_ACTIONS_CAP:
		_recent_actions.pop_front()


func _short(value) -> String:
	var s := JSON.stringify(value)
	if s.length() > 80:
		return s.substr(0, 77) + "..."
	return s


# ---- Editor helpers ----

func _get_code_edit() -> CodeEdit:
	var se := EditorInterface.get_script_editor()
	if not se:
		return null
	var editor := se.get_current_editor()
	if not editor:
		return null
	return editor.get_base_editor() as CodeEdit


## CodeEdit of an open script (current one when path is empty).
func _get_code_edit_for(path: String) -> CodeEdit:
	if path == "":
		return _get_code_edit()
	var se := EditorInterface.get_script_editor()
	if not se:
		return null
	var scripts := se.get_open_scripts()
	# get_open_script_editors() also lists text-file editors (TextEditor);
	# only ScriptTextEditors line up with get_open_scripts().
	var editors := se.get_open_script_editors().filter(
		func(e: ScriptEditorBase) -> bool: return e.get_class() == "ScriptTextEditor")
	for i in range(mini(scripts.size(), editors.size())):
		if scripts[i].resource_path == path:
			return editors[i].get_base_editor() as CodeEdit
	return null


# ---- Test Case Loading ----

func _load_test_cases() -> Array[Dictionary]:
	var cases: Array[Dictionary] = []
	var base_path := "res://addons/godot-neovim-test/tests/"
	var dir := DirAccess.open(base_path)
	if not dir:
		_log("[color=red]ERROR: Cannot open tests/ directory[/color]")
		return cases

	dir.list_dir_begin()
	var file_name := dir.get_next()
	while file_name != "":
		if file_name.ends_with(".json"):
			var content := FileAccess.get_file_as_string(base_path + file_name)
			var parsed = JSON.parse_string(content)
			if parsed is Array:
				var category := file_name.trim_suffix(".json")
				for c in parsed:
					if c is Dictionary:
						if not c.has("category"):
							c["category"] = category
						cases.append(c)
				_log("Loaded %d tests from %s" % [parsed.size(), file_name])
			else:
				_log("[color=yellow]WARNING: Invalid format in %s[/color]" % file_name)
		file_name = dir.get_next()

	cases.sort_custom(func(a: Dictionary, b: Dictionary) -> bool: return a.id < b.id)
	return cases


# ---- Logging & Results ----

func _log(msg: String) -> void:
	# Strip bbcode for console output, keep for the in-editor log panel.
	var plain := msg
	for tag in ["[color=green]", "[color=red]", "[color=yellow]", "[/color]"]:
		plain = plain.replace(tag, "")
	print("[godot-neovim-test] ", plain)
	test_plugin.append_log(msg)


func _print_summary() -> void:
	var passed := results.filter(func(r: Dictionary) -> bool: return r.passed).size()
	var total := results.size()
	var color := "green" if passed == total else "red"
	_log("[color=%s]=== %d / %d passed ===[/color]" % [color, passed, total])
	if passed != total:
		var failures := results.filter(func(r: Dictionary) -> bool: return not r.passed)
		for f in failures:
			_log("  failed: #%d %s" % [f.id, f.name])


func _save_results() -> void:
	var file := FileAccess.open("user://godot_neovim_test_results.json", FileAccess.WRITE)
	if file:
		file.store_string(JSON.stringify(results, "  "))
		_log("Results saved to user://godot_neovim_test_results.json")
