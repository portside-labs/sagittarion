//! Undo history as a list of replacements, so a megabyte script costs little per step (egui's own
//! undoer keeps a full copy of the text per undo point).

use crate::edit::Sel;

/// One undoable change: `removed` at `at` became `inserted`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub at: usize,
    pub removed: String,
    pub inserted: String,
    pub sel_before: Sel,
    pub sel_after: Sel,
    time: f64,
}

#[derive(Default)]
pub(crate) struct UndoStack {
    undo: Vec<Record>,
    redo: Vec<Record>,
    /// The next record starts a new group even if it could merge with the last.
    boundary: bool,
    bytes: usize,
}

/// Typing within this many seconds of the last keystroke joins the same undo step.
const GROUP_DELAY: f64 = 0.75;
const MAX_RECORDS: usize = 1000;
const MAX_BYTES: usize = 64 << 20;

impl UndoStack {
    pub fn record(&mut self, at: usize, removed: String, inserted: String, sel_before: Sel, sel_after: Sel, time: f64) {
        if removed.is_empty() && inserted.is_empty() {
            return;
        }
        self.redo.clear();
        if !self.boundary
            && let Some(last) = self.undo.last_mut()
            && time - last.time < GROUP_DELAY
        {
            let typed = removed.is_empty()
                && !last.inserted.is_empty()
                && at == last.at + last.inserted.len()
                && inserted.chars().count() <= 2
                && !inserted.contains('\n');
            let backspace = inserted.is_empty()
                && last.inserted.is_empty()
                && at + removed.len() == last.at
                && removed.chars().count() == 1;
            let delete =
                inserted.is_empty() && last.inserted.is_empty() && at == last.at && removed.chars().count() == 1;
            if typed || backspace || delete {
                self.bytes += removed.len() + inserted.len();
                if typed {
                    last.inserted.push_str(&inserted);
                } else if backspace {
                    last.at = at;
                    last.removed.insert_str(0, &removed);
                } else {
                    last.removed.push_str(&removed);
                }
                last.sel_after = sel_after;
                last.time = time;
                return;
            }
        }
        self.boundary = false;
        self.bytes += removed.len() + inserted.len();
        self.undo.push(Record { at, removed, inserted, sel_before, sel_after, time });
        while self.undo.len() > MAX_RECORDS || (self.bytes > MAX_BYTES && self.undo.len() > 1) {
            let r = self.undo.remove(0);
            self.bytes -= r.removed.len() + r.inserted.len();
        }
    }

    /// Ends the current group: the next change is a separate undo step.
    pub fn boundary(&mut self) {
        self.boundary = true;
    }

    /// The record to revert (replace `at..at + inserted.len()` with `removed`, select `sel_before`).
    pub fn undo(&mut self) -> Option<Record> {
        let r = self.undo.pop()?;
        self.bytes -= r.removed.len() + r.inserted.len();
        self.redo.push(r.clone());
        self.boundary = true;
        Some(r)
    }

    /// The record to re-apply (replace `at..at + removed.len()` with `inserted`, select `sel_after`).
    pub fn redo(&mut self) -> Option<Record> {
        let r = self.redo.pop()?;
        self.bytes += r.removed.len() + r.inserted.len();
        self.undo.push(r.clone());
        self.boundary = true;
        Some(r)
    }

    #[cfg(test)]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    #[cfg(test)]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn undo(text: &mut String, s: &mut UndoStack) {
        let r = s.undo().unwrap();
        text.replace_range(r.at..r.at + r.inserted.len(), &r.removed);
    }
    fn redo(text: &mut String, s: &mut UndoStack) {
        let r = s.redo().unwrap();
        text.replace_range(r.at..r.at + r.removed.len(), &r.inserted);
    }

    #[test]
    fn typing_groups_and_undo_redo() {
        let mut s = UndoStack::default();
        let mut t = String::new();
        let c = Sel::caret;
        for (i, ch) in "sel".chars().enumerate() {
            t.push(ch);
            s.record(i, String::new(), ch.to_string(), c(i), c(i + 1), i as f64 * 0.1);
        }
        // A pause starts a new group.
        t.push('x');
        s.record(3, String::new(), "x".into(), c(3), c(4), 5.0);
        undo(&mut t, &mut s);
        assert_eq!(t, "sel");
        undo(&mut t, &mut s);
        assert_eq!(t, "");
        assert!(!s.can_undo());
        redo(&mut t, &mut s);
        assert_eq!(t, "sel");
        redo(&mut t, &mut s);
        assert_eq!(t, "selx");
        assert!(!s.can_redo());
    }

    #[test]
    fn backspaces_group_and_boundaries_split() {
        let mut s = UndoStack::default();
        let mut t = String::from("abcd");
        let c = Sel::caret;
        t.truncate(3);
        s.record(3, "d".into(), String::new(), c(4), c(3), 0.0);
        t.truncate(2);
        s.record(2, "c".into(), String::new(), c(3), c(2), 0.1);
        s.boundary();
        t.insert_str(0, "-- ");
        s.record(0, String::new(), "-- ".into(), c(2), c(5), 0.2);
        undo(&mut t, &mut s);
        assert_eq!(t, "ab");
        undo(&mut t, &mut s);
        assert_eq!(t, "abcd");
        // A new change clears the redo stack.
        s.record(0, String::new(), "x".into(), c(0), c(1), 1.0);
        assert!(!s.can_redo());
    }
}
