//! Keyboard macro recording and replay (`C-x (`, `C-x )`, `C-x e`).
//!
//! The recorder stores raw key events as they arrive and replays them through
//! the program's normal key handler. It mirrors Emacs's basic behavior: the
//! closing `C-x )` / `C-x e` keys are not part of the definition, `C-g`
//! aborts the definition and restores the previous macro, and after a call the
//! last key (`e`) repeats the macro.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A recorded keyboard macro plus its recording/execution state.
#[derive(Debug, Default)]
pub struct Kmacro {
    keys: Vec<KeyEvent>,
    /// The macro that `start` displaced, restored when the new definition is
    /// aborted or ends up empty.
    previous: Option<Vec<KeyEvent>>,
    recording: bool,
    executing: bool,
    repeat: bool,
}

impl Kmacro {
    /// The recorded keys (normalized to a press with the same code/modifiers).
    pub fn keys(&self) -> &[KeyEvent] {
        &self.keys
    }

    pub fn is_recording(&self) -> bool {
        self.recording
    }

    pub fn is_executing(&self) -> bool {
        self.executing
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Begin a fresh definition, remembering the current macro.
    pub fn start(&mut self) {
        self.previous = if self.keys.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.keys))
        };
        self.keys.clear();
        self.recording = true;
        self.repeat = false;
    }

    /// Stop defining, dropping the closing `C-x <trigger>` key sequence that
    /// was recorded as it arrived. An empty definition restores the previous
    /// macro, like Emacs's "Ignore empty macro".
    pub fn stop(&mut self, trigger: KeyCode) {
        self.recording = false;
        self.remove_closing(trigger);
        if self.keys.is_empty() {
            if let Some(previous) = self.previous.take() {
                self.keys = previous;
            }
        } else {
            self.previous = None;
        }
    }

    /// Abort the definition (`C-g`), discarding the partial macro and
    /// restoring the previous one.
    pub fn abort(&mut self) {
        self.recording = false;
        self.keys = self.previous.take().unwrap_or_default();
        self.repeat = false;
    }

    fn remove_closing(&mut self, trigger: KeyCode) {
        if self.keys.last().is_some_and(|key| key.code == trigger) {
            self.keys.pop();
            if self.keys.last().is_some_and(is_ctrl_x) {
                self.keys.pop();
            }
        }
    }

    /// Record one key while defining (`C-x (` .. `C-x )`).
    pub fn record(&mut self, key: KeyEvent) {
        if self.recording && !self.executing {
            self.keys.push(KeyEvent::new(key.code, key.modifiers));
        }
    }

    /// Whether `key` should repeat the macro (the `e` after `C-x e`).
    pub fn repeat_matches(&self, key: &KeyEvent) -> bool {
        !self.executing && self.repeat && is_plain_e(key)
    }

    pub fn arm_repeat(&mut self) {
        self.repeat = true;
    }

    pub fn disarm_repeat(&mut self) {
        self.repeat = false;
    }

    /// Take the keys to replay, marking the recorder as executing. Returns
    /// `None` when there is nothing to replay or an execution is already in
    /// progress (so a macro cannot recurse into itself).
    pub fn begin_execution(&mut self) -> Option<Vec<KeyEvent>> {
        if self.executing || self.keys.is_empty() {
            return None;
        }
        self.executing = true;
        self.repeat = false;
        Some(self.keys.clone())
    }

    pub fn end_execution(&mut self) {
        self.executing = false;
    }
}

fn is_ctrl_x(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn is_plain_e(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('e')
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_x() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)
    }

    fn define(m: &mut Kmacro) {
        m.start();
        m.record(key(KeyCode::Char('a')));
        m.record(ctrl_x());
        m.record(key(KeyCode::Char(')')));
        m.stop(KeyCode::Char(')'));
    }

    #[test]
    fn records_keys_without_the_closing_sequence() {
        let mut m = Kmacro::default();
        define(&mut m);
        assert!(!m.is_recording());
        assert_eq!(m.keys(), &[key(KeyCode::Char('a'))]);
    }

    #[test]
    fn end_and_call_drops_the_closing_e() {
        let mut m = Kmacro::default();
        m.start();
        m.record(key(KeyCode::Char('b')));
        m.record(ctrl_x());
        m.record(key(KeyCode::Char('e')));
        m.stop(KeyCode::Char('e'));
        assert_eq!(m.keys(), &[key(KeyCode::Char('b'))]);
    }

    #[test]
    fn abort_discards_the_partial_and_restores_the_previous() {
        let mut m = Kmacro::default();
        define(&mut m);
        m.start();
        m.record(key(KeyCode::Char('b')));
        m.abort();
        assert!(!m.is_recording());
        assert_eq!(m.keys(), &[key(KeyCode::Char('a'))]);
    }

    #[test]
    fn abort_without_a_previous_leaves_no_macro() {
        let mut m = Kmacro::default();
        m.start();
        m.record(key(KeyCode::Char('b')));
        m.abort();
        assert!(m.is_empty());
        assert!(m.begin_execution().is_none());
    }

    #[test]
    fn empty_definition_restores_the_previous_macro() {
        let mut m = Kmacro::default();
        define(&mut m);
        m.start();
        m.record(ctrl_x());
        m.record(key(KeyCode::Char(')')));
        m.stop(KeyCode::Char(')'));
        assert_eq!(m.keys(), &[key(KeyCode::Char('a'))]);
    }

    #[test]
    fn execution_refuses_to_recurse_and_restores_state() {
        let mut m = Kmacro::default();
        define(&mut m);
        let keys = m.begin_execution().unwrap();
        assert!(m.is_executing());
        assert!(m.begin_execution().is_none());
        assert_eq!(keys, vec![key(KeyCode::Char('a'))]);
        m.end_execution();
        assert!(!m.is_executing());
        assert!(m.begin_execution().is_some());
    }

    #[test]
    fn repeat_matches_only_a_plain_e() {
        let mut m = Kmacro::default();
        define(&mut m);
        m.arm_repeat();
        assert!(m.repeat_matches(&key(KeyCode::Char('e'))));
        assert!(!m.repeat_matches(&KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::CONTROL
        )));
        assert!(!m.repeat_matches(&KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::ALT
        )));
        m.disarm_repeat();
        assert!(!m.repeat_matches(&key(KeyCode::Char('e'))));
    }
}
