//! Normal-mode Leader and LocalLeader sequence resolution.
use super::GodotNeovimPlugin;
use godot::classes::InputEventKey;
use godot::global::Key;
use godot::prelude::*;
use std::time::{Duration, Instant};

pub(super) struct PendingLeader {
    input: String,
    path: String,
    deadline: Instant,
}

fn match_sequence<'a>(bindings: &'a [(String, String)], input: &str) -> (Option<&'a str>, bool) {
    let mut exact = None;
    let mut longer = false;
    for (sequence, name) in bindings {
        if sequence == input {
            exact.get_or_insert(name.as_str());
        } else if sequence.starts_with(input) {
            longer = true;
        }
    }
    (exact, longer)
}

impl GodotNeovimPlugin {
    fn finish_leader(&mut self, input: &str) {
        let (exact, _) = match_sequence(&self.leader_bindings, input);
        if let Some(name) = exact.filter(|name| !name.is_empty()) {
            let result = self.dispatch_key(name);
            self.handle_dispatch_result(result);
        } else {
            self.send_keys(input);
        }
    }

    pub(super) fn expire_leader_sequence(&mut self) {
        if self.leader_pending.is_none() {
            return;
        }
        if !self.editor_has_focus()
            || !matches!(self.current_mode.as_str(), "n" | "normal")
            || self.command_mode
            || self.search_mode
            || self
                .leader_pending
                .as_ref()
                .is_some_and(|p| p.path != self.current_script_path)
        {
            self.leader_pending = None;
        } else if self
            .leader_pending
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.deadline)
        {
            let pending = self.leader_pending.take().unwrap();
            self.finish_leader(&pending.input);
        }
    }

    pub(super) fn resolve_leader(&mut self, event: &Gd<InputEventKey>) -> Option<VarDictionary> {
        if self.leader_bindings.is_empty() || !matches!(self.current_mode.as_str(), "normal" | "n")
        {
            return None;
        }
        if matches!(
            event.get_keycode(),
            Key::SHIFT | Key::CTRL | Key::ALT | Key::META
        ) {
            return None;
        }
        self.expire_leader_sequence();
        let key = self.key_event_to_nvim_string(event);
        let previous = self.leader_pending.take();
        let mut input = previous
            .as_ref()
            .map(|p| p.input.clone())
            .unwrap_or_default();
        if let Some(key) = key.as_deref() {
            input.push_str(key);
            let (exact, longer) = match_sequence(&self.leader_bindings, &input);
            if longer {
                self.leader_pending = Some(PendingLeader {
                    input,
                    path: self.current_script_path.clone(),
                    deadline: Instant::now()
                        + Duration::from_millis(crate::settings::get_timeoutlen()),
                });
                return Some(self.dispatch_handled());
            }
            if exact.is_some() {
                self.finish_leader(&input);
                return Some(self.dispatch_handled());
            }
        }
        if let Some(previous) = previous {
            self.finish_leader(&previous.input);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_prefixes_exact_matches_and_collisions() {
        let bindings = [
            (" b".into(), "<LocalLeader>b".into()),
            (" b".into(), "<Leader>b".into()),
            (" bs".into(), "<Leader>bs".into()),
        ];
        assert_eq!(match_sequence(&bindings, " "), (None, true));
        assert_eq!(
            match_sequence(&bindings, " b"),
            (Some("<LocalLeader>b"), true)
        );
        assert_eq!(
            match_sequence(&bindings, " bs"),
            (Some("<Leader>bs"), false)
        );
        assert_eq!(match_sequence(&bindings, " x"), (None, false));
    }
}
