//! Editing commands as pure functions of the text and the selection (byte offsets), so they can be
//! tested without a UI: auto-indent, indent/outdent, comment toggling and bracket pairing.

use std::ops::Range;

pub(crate) const INDENT: &str = "  ";

/// A selection in bytes: `anchor` stays put while `head` moves (it is where the caret is).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sel {
    pub anchor: usize,
    pub head: usize,
}

impl Sel {
    pub fn caret(at: usize) -> Self {
        Sel { anchor: at, head: at }
    }
    pub fn new(anchor: usize, head: usize) -> Self {
        Sel { anchor, head }
    }
    pub fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// Replacements of ranges of the original text (sorted, non-overlapping) and the selection after them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub changes: Vec<(Range<usize>, String)>,
    pub sel: Sel,
}

impl Edit {
    /// Applies the changes to `text`: back to front when there are few, else in one pass (indenting
    /// thousands of lines must not move the rest of the text once per line).
    pub fn apply(&self, text: &mut String) {
        if self.changes.len() <= 8 {
            for (r, s) in self.changes.iter().rev() {
                text.replace_range(r.clone(), s);
            }
            return;
        }
        let added: usize = self.changes.iter().map(|(_, s)| s.len()).sum();
        let mut out = String::with_capacity(text.len() + added);
        let mut pos = 0;
        for (r, s) in &self.changes {
            out.push_str(&text[pos..r.start]);
            out.push_str(s);
            pos = r.end;
        }
        out.push_str(&text[pos..]);
        *text = out;
    }

    /// Applies to a copy (for tests).
    #[cfg(test)]
    pub fn applied(&self, text: &str) -> String {
        let mut t = text.to_string();
        self.apply(&mut t);
        t
    }
}

fn line_start(text: &str, pos: usize) -> usize {
    text[..pos].rfind('\n').map_or(0, |p| p + 1)
}

fn line_end(text: &str, pos: usize) -> usize {
    text[pos..].find('\n').map_or(text.len(), |p| pos + p)
}

fn leading_ws(s: &str) -> &str {
    let n = s.bytes().take_while(|&c| c == b' ' || c == b'\t').count();
    &s[..n]
}

fn closer_of(open: char) -> Option<char> {
    match open {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '\'' => Some('\''),
        '"' => Some('"'),
        _ => None,
    }
}

/// Enter: a newline that keeps the line's indentation, one level more after an opening bracket, and
/// splits `(|)` onto three lines. Whitespace around the caret goes: trailing on the line above, leading
/// on the line below, and a line of nothing but whitespace is left empty.
pub fn newline_and_indent(text: &str, sel: Sel) -> Edit {
    let r = sel.range();
    let ls = line_start(text, r.start);
    let le = line_end(text, r.end);
    let before = &text[ls..r.start];
    let after = &text[r.end..le];
    let indent = leading_ws(&text[ls..line_end(text, ls)]);
    let last = before.trim_end().chars().last();
    let close = last.filter(|c| matches!(c, '(' | '[' | '{')).and_then(closer_of);
    let from = if before.trim().is_empty() { ls } else { r.start - (before.len() - before.trim_end().len()) };
    let to = r.end + (after.len() - after.trim_start().len());
    let mut ins = String::from("\n");
    ins.push_str(indent);
    if close.is_some() {
        ins.push_str(INDENT);
    }
    let caret = from + ins.len();
    if close.is_some_and(|c| after.trim_start().starts_with(c)) {
        ins.push('\n');
        ins.push_str(indent);
    }
    Edit { changes: vec![(from..to, ins)], sel: Sel::caret(caret) }
}

/// The lines a selection touches, as (line start) offsets. A selection ending at the start of a line
/// does not include that line.
fn touched_lines(text: &str, sel: Sel) -> Vec<usize> {
    let r = sel.range();
    let mut end = r.end;
    if end > r.start && line_start(text, end) == end {
        end -= 1;
    }
    let mut out = vec![line_start(text, r.start)];
    let mut p = out[0];
    while let Some(nl) = text[p..end.max(p)].find('\n') {
        p = p + nl + 1;
        out.push(p);
    }
    out
}

/// Maps an offset of the original text through `changes` (sorted). `after`: an offset right at an
/// insertion moves past it; one inside a replaced range goes to its start (or past the insertion).
fn map_pos(p: usize, changes: &[(Range<usize>, String)], after: bool) -> usize {
    let mut delta: isize = 0;
    for (r, s) in changes {
        let (ins, del) = (s.len() as isize, (r.end - r.start) as isize);
        if r.start == r.end {
            if p > r.start || (p == r.start && after) {
                delta += ins;
                continue;
            }
            break;
        }
        if p >= r.end {
            delta += ins - del;
            continue;
        }
        if p <= r.start {
            break;
        }
        return (r.start as isize + delta + if after { ins } else { 0 }) as usize;
    }
    (p as isize + delta) as usize
}

/// Maps a selection through line-start edits: a selection end at a line start stays there (so selected
/// lines stay selected), anything else moves with the text.
fn map_sel(text: &str, sel: Sel, changes: &[(Range<usize>, String)]) -> Sel {
    let map = |p: usize, is_start: bool| {
        let at_line_start = line_start(text, p) == p;
        map_pos(p, changes, !(is_start && at_line_start && !sel.is_empty()))
    };
    let start_is_anchor = sel.anchor <= sel.head;
    Sel { anchor: map(sel.anchor, start_is_anchor), head: map(sel.head, !start_is_anchor) }
}

/// Tab: two spaces at the caret, or one level more on every selected line.
pub fn indent(text: &str, sel: Sel) -> Edit {
    if sel.is_empty() {
        let p = sel.head;
        return Edit { changes: vec![(p..p, INDENT.to_string())], sel: Sel::caret(p + INDENT.len()) };
    }
    let changes: Vec<_> = touched_lines(text, sel)
        .into_iter()
        .filter(|&ls| line_end(text, ls) > ls)
        .map(|ls| (ls..ls, INDENT.to_string()))
        .collect();
    let sel = map_sel(text, sel, &changes);
    Edit { changes, sel }
}

/// Shift+Tab: one level less on every selected line (or the caret's line).
pub fn outdent(text: &str, sel: Sel) -> Option<Edit> {
    let changes: Vec<_> = touched_lines(text, sel)
        .into_iter()
        .filter_map(|ls| {
            let ws = leading_ws(&text[ls..line_end(text, ls)]);
            let n =
                if ws.starts_with('\t') { 1 } else { ws.bytes().take(INDENT.len()).take_while(|&c| c == b' ').count() };
            (n > 0).then(|| (ls..ls + n, String::new()))
        })
        .collect();
    if changes.is_empty() {
        return None;
    }
    let sel = Sel { anchor: map_pos(sel.anchor, &changes, false), head: map_pos(sel.head, &changes, false) };
    Some(Edit { changes, sel })
}

/// Cmd/Ctrl+/: comments out the selected lines with `token`, or uncomments them when they all are.
pub fn toggle_comment(text: &str, sel: Sel, token: &str) -> Edit {
    let lines = touched_lines(text, sel);
    let content = |ls: usize| &text[ls..line_end(text, ls)];
    let non_blank: Vec<usize> = lines.iter().copied().filter(|&ls| !content(ls).trim().is_empty()).collect();
    let all_commented =
        !non_blank.is_empty() && non_blank.iter().all(|&ls| content(ls).trim_start().starts_with(token));
    let changes: Vec<(Range<usize>, String)> = if all_commented {
        non_blank
            .iter()
            .map(|&ls| {
                let c = content(ls);
                let at = ls + leading_ws(c).len();
                let mut end = at + token.len();
                if text[end..].starts_with(' ') {
                    end += 1;
                }
                (at..end, String::new())
            })
            .collect()
    } else {
        let targets = if non_blank.is_empty() { vec![lines[0]] } else { non_blank };
        let col = targets.iter().map(|&ls| leading_ws(content(ls)).len()).min().unwrap_or(0);
        targets.iter().map(|&ls| (ls + col..ls + col, format!("{token} "))).collect()
    };
    let sel = if all_commented {
        Sel { anchor: map_pos(sel.anchor, &changes, false), head: map_pos(sel.head, &changes, false) }
    } else {
        map_sel(text, sel, &changes)
    };
    Edit { changes, sel }
}

/// Typing a bracket or quote: wraps a selection, inserts the closing half, or steps over a closer that
/// was inserted automatically. `None` leaves the character to the text edit.
///
/// `pending_closer`: the character after the caret was auto-inserted. `in_literal`: the caret is inside a
/// string or comment.
pub fn type_pair_char(text: &str, sel: Sel, ch: char, pending_closer: bool, in_literal: bool) -> Option<Edit> {
    let r = sel.range();
    let next = text[r.end..].chars().next();
    let prev = text[..r.start].chars().next_back();
    let is_quote = ch == '\'' || ch == '"';
    // Step over an auto-inserted closer.
    if sel.is_empty() && pending_closer && next == Some(ch) && matches!(ch, ')' | ']' | '}' | '\'' | '"') {
        return Some(Edit { changes: vec![], sel: Sel::caret(r.end + ch.len_utf8()) });
    }
    let close = closer_of(ch)?;
    if !sel.is_empty() {
        // Wrap the selection; keep it selected inside the pair.
        let changes = vec![(r.start..r.start, ch.to_string()), (r.end..r.end, close.to_string())];
        let w = ch.len_utf8();
        return Some(Edit { changes, sel: Sel::new(sel.anchor + w, sel.head + w) });
    }
    let next_ok = next.is_none_or(|c| c.is_whitespace() || matches!(c, ')' | ']' | '}' | ',' | ';'));
    if !next_ok {
        return None;
    }
    if is_quote {
        let word_before = prev.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ch);
        if in_literal || word_before {
            return None;
        }
    }
    let p = r.start;
    Some(Edit { changes: vec![(p..p, format!("{ch}{close}"))], sel: Sel::caret(p + ch.len_utf8()) })
}

/// Backspace between an empty pair (`(|)`, `'|'`) deletes both halves.
pub fn backspace_pair(text: &str, sel: Sel) -> Option<Edit> {
    if !sel.is_empty() {
        return None;
    }
    let p = sel.head;
    let prev = text[..p].chars().next_back()?;
    let next = text[p..].chars().next()?;
    (closer_of(prev) == Some(next)).then(|| Edit {
        changes: vec![(p - prev.len_utf8()..p + next.len_utf8(), String::new())],
        sel: Sel::caret(p - prev.len_utf8()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text with `|` marking the caret, or `[`…`]`-free `<` `>` marking a selection (anchor `<`, head `>`).
    fn parse(marked: &str) -> (String, Sel) {
        let mut text = String::new();
        let (mut a, mut h) = (None, None);
        for ch in marked.chars() {
            match ch {
                '|' => {
                    a = Some(text.len());
                    h = Some(text.len());
                }
                '<' => a = Some(text.len()),
                '>' => h = Some(text.len()),
                c => text.push(c),
            }
        }
        (text, Sel::new(a.unwrap(), h.unwrap()))
    }

    fn show(text: &str, sel: Sel) -> String {
        let mut out = String::new();
        for (i, ch) in text.char_indices() {
            if sel.is_empty() && i == sel.head {
                out.push('|');
            } else if !sel.is_empty() && i == sel.anchor {
                out.push('<');
            } else if !sel.is_empty() && i == sel.head {
                out.push('>');
            }
            out.push(ch);
        }
        let i = text.len();
        if sel.is_empty() && i == sel.head {
            out.push('|');
        } else if !sel.is_empty() && i == sel.anchor {
            out.push('<');
        } else if !sel.is_empty() && i == sel.head {
            out.push('>');
        }
        out
    }

    fn run(marked: &str, f: impl Fn(&str, Sel) -> Option<Edit>) -> Option<String> {
        let (t, s) = parse(marked);
        f(&t, s).map(|e| show(&e.applied(&t), e.sel))
    }

    #[test]
    fn enter_keeps_indentation() {
        assert_eq!(run("select|", |t, s| Some(newline_and_indent(t, s))).unwrap(), "select\n|");
        assert_eq!(run("  select a,|", |t, s| Some(newline_and_indent(t, s))).unwrap(), "  select a,\n  |");
        assert_eq!(run("  select a, |  b", |t, s| Some(newline_and_indent(t, s))).unwrap(), "  select a,\n  |b");
        // Selection is replaced.
        assert_eq!(run("a <xyz> b", |t, s| Some(newline_and_indent(t, s))).unwrap(), "a\n|b");
    }

    #[test]
    fn enter_after_bracket_indents_more() {
        assert_eq!(run("  select (|", |t, s| Some(newline_and_indent(t, s))).unwrap(), "  select (\n    |");
        assert_eq!(run("in (|)", |t, s| Some(newline_and_indent(t, s))).unwrap(), "in (\n  |\n)");
        assert_eq!(run("  f(|)", |t, s| Some(newline_and_indent(t, s))).unwrap(), "  f(\n    |\n  )");
    }

    #[test]
    fn enter_on_blank_indented_line() {
        assert_eq!(run("  a\n  |", |t, s| Some(newline_and_indent(t, s))).unwrap(), "  a\n\n  |");
    }

    #[test]
    fn tab_and_shift_tab() {
        assert_eq!(run("ab|c", |t, s| Some(indent(t, s))).unwrap(), "ab  |c");
        assert_eq!(run("<a\nb\n>c", |t, s| Some(indent(t, s))).unwrap(), "<  a\n  b\n>c");
        assert_eq!(run("x<a\nb>", |t, s| Some(indent(t, s))).unwrap(), "  x<a\n  b>");
        // Empty lines are left alone.
        assert_eq!(run("<a\n\nb>", |t, s| Some(indent(t, s))).unwrap(), "<  a\n\n  b>");
        assert_eq!(run("  a|b", outdent).unwrap(), "a|b");
        assert_eq!(run("<    a\n  b\nc>", outdent).unwrap(), "<  a\nb\nc>");
        assert_eq!(run("\ta|", outdent).unwrap(), "a|");
        assert_eq!(run("a|", outdent), None);
        // Caret inside the removed indentation goes to the line start.
        assert_eq!(run(" | a", outdent).unwrap(), "|a");
    }

    #[test]
    fn comments() {
        assert_eq!(run("select| 1", |t, s| Some(toggle_comment(t, s, "--"))).unwrap(), "-- select| 1");
        assert_eq!(run("-- select| 1", |t, s| Some(toggle_comment(t, s, "--"))).unwrap(), "select| 1");
        assert_eq!(run("--select| 1", |t, s| Some(toggle_comment(t, s, "--"))).unwrap(), "select| 1");
        // Several lines, at the smallest indentation, skipping blank lines.
        assert_eq!(
            run("<  a\n\n    b\n>c", |t, s| Some(toggle_comment(t, s, "--"))).unwrap(),
            "<  -- a\n\n  --   b\n>c"
        );
        assert_eq!(
            run("<  -- a\n\n  --   b\n>c", |t, s| Some(toggle_comment(t, s, "--"))).unwrap(),
            "<  a\n\n    b\n>c"
        );
        // Mixed: some commented, some not -> comment all.
        assert_eq!(run("<-- a\nb>", |t, s| Some(toggle_comment(t, s, "--"))).unwrap(), "<-- -- a\n-- b>");
        assert_eq!(run("db.x.find()|", |t, s| Some(toggle_comment(t, s, "//"))).unwrap(), "// db.x.find()|");
        assert_eq!(run("|", |t, s| Some(toggle_comment(t, s, "#"))).unwrap(), "# |");
    }

    #[test]
    fn pairs() {
        let ty = |ch: char, pending: bool, lit: bool| move |t: &str, s: Sel| type_pair_char(t, s, ch, pending, lit);
        assert_eq!(run("count|", ty('(', false, false)).unwrap(), "count(|)");
        assert_eq!(run("in |)", ty('(', false, false)).unwrap(), "in (|))");
        // Not before a word.
        assert_eq!(run("|abc", ty('(', false, false)), None);
        // Step over an auto-inserted closer, but not a typed one.
        assert_eq!(run("count(|)", ty(')', true, false)).unwrap(), "count()|");
        assert_eq!(run("count(|)", ty(')', false, false)), None);
        // Quotes: not after a word character or inside a string.
        assert_eq!(run("where a = |", ty('\'', false, false)).unwrap(), "where a = '|'");
        assert_eq!(run("don|", ty('\'', false, false)), None);
        assert_eq!(run("'abc |", ty('\'', false, true)), None);
        assert_eq!(run("'abc|'", ty('\'', true, true)).unwrap(), "'abc'|");
        // Wrap a selection.
        assert_eq!(run("select <a + b>", ty('(', false, false)).unwrap(), "select (<a + b>)");
        assert_eq!(run("<name>", ty('"', false, false)).unwrap(), "\"<name>\"");
        // Not a pair character.
        assert_eq!(run("a|", ty('x', false, false)), None);
    }

    #[test]
    fn backspace_deletes_pairs() {
        assert_eq!(run("f(|)", backspace_pair).unwrap(), "f|");
        assert_eq!(run("'|'", backspace_pair).unwrap(), "|");
        assert_eq!(run("f(|x)", backspace_pair), None);
        assert_eq!(run("<f()>", backspace_pair), None);
        assert_eq!(run("é(|)é", backspace_pair).unwrap(), "é|é");
    }
}
