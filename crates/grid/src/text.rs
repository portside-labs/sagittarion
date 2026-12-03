//! Turning cells into text: the one-line preview the grid paints, the tab-separated text it copies,
//! and how wide a column needs to be.

use std::fmt::Write as _;

use sag_core::Cell;
use sag_core::format::bytes_to_hex;

use crate::GridModel;
use crate::selection::Selection;

/// How a cell is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CellClass {
    Null,
    Bool,
    Number,
    Text,
    Bytes,
}

/// Writes the one-line preview of `cell` into `out` (which is cleared first): NULL as `NULL`, line
/// breaks and tabs as single spaces, at most `max_chars` characters (with `…` when cut), bytes as
/// `\x` hex.
pub(crate) fn preview(cell: Cell<'_>, max_chars: usize, out: &mut String) -> CellClass {
    out.clear();
    match cell {
        Cell::Null => {
            out.push_str("NULL");
            CellClass::Null
        }
        Cell::Bool(b) => {
            out.push_str(if b { "true" } else { "false" });
            CellClass::Bool
        }
        Cell::Int(i) => {
            let _ = write!(out, "{i}");
            CellClass::Number
        }
        Cell::UInt(u) => {
            let _ = write!(out, "{u}");
            CellClass::Number
        }
        Cell::Float(f) => {
            push_float(out, f);
            CellClass::Number
        }
        Cell::Text(s) => {
            push_one_line(out, s, max_chars);
            CellClass::Text
        }
        Cell::Bytes(b) => {
            let shown = b.len().min(max_chars.saturating_sub(2) / 2);
            out.push_str("\\x");
            push_hex(out, &b[..shown]);
            if shown < b.len() {
                out.push('…');
            }
            CellClass::Bytes
        }
    }
}

/// Same text as [`sag_core::format::float_to_string`], written into `out` without allocating.
pub(crate) fn push_float(out: &mut String, f: f64) {
    if f.is_nan() {
        out.push_str("NaN");
        return;
    }
    if f.is_infinite() {
        out.push_str(if f > 0.0 { "Infinity" } else { "-Infinity" });
        return;
    }
    let start = out.len();
    let _ = write!(out, "{f}");
    let s = &out[start..];
    if s.len() > 24 {
        out.truncate(start);
        let _ = write!(out, "{f:e}");
    } else if !s.contains(['.', 'e']) {
        out.push_str(".0");
    }
}

fn push_hex(out: &mut String, b: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.reserve(b.len() * 2);
    for &x in b {
        out.push(HEX[(x >> 4) as usize] as char);
        out.push(HEX[(x & 15) as usize] as char);
    }
}

/// Appends `s` on one line: each run of line breaks and tabs becomes one space; cut at `max_chars`
/// characters with `…`.
pub(crate) fn push_one_line(out: &mut String, s: &str, max_chars: usize) {
    // Fast path: plain short ASCII-ish text with nothing to collapse.
    if s.len() <= max_chars && !s.bytes().any(|b| b == b'\n' || b == b'\r' || b == b'\t') {
        out.push_str(s);
        return;
    }
    let mut n = 0;
    let mut last_space = false;
    for ch in s.chars() {
        if n >= max_chars {
            out.push('…');
            return;
        }
        match ch {
            '\n' | '\r' | '\t' => {
                if !last_space {
                    out.push(' ');
                    last_space = true;
                    n += 1;
                }
                continue;
            }
            c => {
                out.push(c);
                last_space = c == ' ';
            }
        }
        n += 1;
    }
}

/// Appends a cell's plain text, as it is copied and as an editor starts from: NULL is empty, bytes
/// are `\x` hex, floats read back exactly.
pub(crate) fn push_plain(out: &mut String, cell: Cell<'_>) {
    match cell {
        Cell::Null => {}
        Cell::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        Cell::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Cell::UInt(u) => {
            let _ = write!(out, "{u}");
        }
        Cell::Float(f) => push_float(out, f),
        Cell::Text(s) => out.push_str(s),
        Cell::Bytes(b) => out.push_str(&bytes_to_hex(b)),
    }
}

/// Whether a field must be quoted in tab-separated text: it holds a tab, a line break or a quote.
pub fn tsv_needs_quotes(text: &str) -> bool {
    text.bytes().any(|b| matches!(b, b'\t' | b'\n' | b'\r' | b'"'))
}

/// Appends `text` as one field of tab-separated text: quoted, spreadsheet style, with quotes
/// doubled, when it holds a tab, line break or quote.
pub fn push_tsv_field(out: &mut String, text: &str) {
    if tsv_needs_quotes(text) {
        out.reserve(text.len() + 2);
        out.push('"');
        for (i, part) in text.split('"').enumerate() {
            if i > 0 {
                out.push_str("\"\"");
            }
            out.push_str(part);
        }
        out.push('"');
    } else {
        out.push_str(text);
    }
}

/// The selection as text for the clipboard.
///
/// One cell on its own (without the header) is its value as it is. Anything more is tab-separated
/// lines, a line per selected row, which spreadsheets paste cell for cell; fields holding tabs, line
/// breaks or quotes are quoted. Rectangles apart from each other are laid out on the rows and
/// columns they share, with the cells in between left empty. `with_header` puts the column names
/// first. NULL copies as an empty field.
pub fn selection_to_tsv(model: &dyn GridModel, sel: &Selection, with_header: bool) -> String {
    let rows = model.row_count();
    let ncols = model.column_count();
    let mut sel = sel.clone();
    sel.clamp(rows, ncols);
    if sel.is_empty() {
        return String::new();
    }
    let cols = sel.columns();
    let mut out = String::new();
    let mut field = String::new();

    if !with_header && sel.row_count() == 1 && cols.len() == 1 {
        let row = sel.rows().next().unwrap_or(0);
        push_plain(&mut out, model.cell(row, cols[0]));
        return out;
    }

    // A rough guess saves most of the regrowth on big copies.
    let estimate = sel.cell_count().saturating_mul(8).min(64 << 20);
    out.reserve(estimate as usize);

    if with_header {
        for (i, &c) in cols.iter().enumerate() {
            if i > 0 {
                out.push('\t');
            }
            push_tsv_field(&mut out, model.column(c).name);
        }
    }
    let single_range = sel.ranges().len() == 1;
    for (line, row) in sel.rows().enumerate() {
        if line > 0 || with_header {
            out.push('\n');
        }
        for (i, &c) in cols.iter().enumerate() {
            if i > 0 {
                out.push('\t');
            }
            if !single_range && !sel.contains(row, c) {
                continue;
            }
            let cell = model.cell(row, c);
            match cell {
                Cell::Text(s) => push_tsv_field(&mut out, s),
                other => {
                    field.clear();
                    push_plain(&mut field, other);
                    push_tsv_field(&mut out, &field);
                }
            }
        }
    }
    out
}

/// Width of `text` laid out on one line, given each character's advance, stopping early once it
/// reaches `limit`.
pub(crate) fn text_width(text: &str, limit: f32, mut advance: impl FnMut(char) -> f32) -> f32 {
    let mut w = 0.0;
    for c in text.chars() {
        w += advance(c);
        if w >= limit {
            return limit;
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::{CellPos, CellRange};
    use crate::{ColumnHeader, GridModel};
    use sag_core::ValueKind;

    struct M {
        cols: Vec<&'static str>,
        rows: Vec<Vec<Cell<'static>>>,
    }

    impl GridModel for M {
        fn row_count(&self) -> u64 {
            self.rows.len() as u64
        }
        fn column_count(&self) -> usize {
            self.cols.len()
        }
        fn column(&self, col: usize) -> ColumnHeader<'_> {
            ColumnHeader { name: self.cols[col], type_name: "text", kind: ValueKind::Text, key: false }
        }
        fn cell(&self, row: u64, col: usize) -> Cell<'_> {
            self.rows[row as usize][col]
        }
    }

    fn model() -> M {
        M {
            cols: vec!["id", "name", "note\twith tab"],
            rows: vec![
                vec![Cell::Int(1), Cell::Text("plain"), Cell::Null],
                vec![Cell::Int(2), Cell::Text("tab\there"), Cell::Text("line\nbreak")],
                vec![Cell::Float(2.0), Cell::Text("say \"hi\""), Cell::Bool(true)],
                vec![Cell::UInt(u64::MAX), Cell::Bytes(&[0xde, 0xad]), Cell::Text("")],
            ],
        }
    }

    fn sel(ranges: &[CellRange]) -> Selection {
        let mut s = Selection::new(3);
        s.set_ranges(ranges.to_vec());
        s
    }

    fn p(row: u64, col: usize) -> CellPos {
        CellPos::new(row, col)
    }

    #[test]
    fn tsv_quoting() {
        let mut s = String::new();
        push_tsv_field(&mut s, "plain");
        assert_eq!(s, "plain");
        for (input, want) in [
            ("a\tb", "\"a\tb\""),
            ("a\nb", "\"a\nb\""),
            ("a\r\nb", "\"a\r\nb\""),
            ("say \"hi\"", "\"say \"\"hi\"\"\""),
            ("\"", "\"\"\"\""),
            ("", ""),
        ] {
            s.clear();
            push_tsv_field(&mut s, input);
            assert_eq!(s, want, "{input:?}");
        }
    }

    #[test]
    fn single_cell_copies_raw() {
        let m = model();
        // Unquoted even though it holds a tab: one value is pasted as it is.
        assert_eq!(selection_to_tsv(&m, &sel(&[CellRange::single(p(1, 1))]), false), "tab\there");
        assert_eq!(selection_to_tsv(&m, &sel(&[CellRange::single(p(0, 2))]), false), "");
        assert_eq!(selection_to_tsv(&m, &sel(&[CellRange::single(p(2, 0))]), false), "2.0");
        assert_eq!(selection_to_tsv(&m, &sel(&[CellRange::single(p(3, 1))]), false), "\\xdead");
        // With the header it is a table.
        assert_eq!(selection_to_tsv(&m, &sel(&[CellRange::single(p(1, 1))]), true), "name\n\"tab\there\"");
    }

    #[test]
    fn rectangle_with_header() {
        let m = model();
        let s = sel(&[CellRange::new(p(0, 0), p(3, 2))]);
        let text = selection_to_tsv(&m, &s, true);
        assert_eq!(
            text,
            "id\tname\t\"note\twith tab\"\n\
             1\tplain\t\n\
             2\t\"tab\there\"\t\"line\nbreak\"\n\
             2.0\t\"say \"\"hi\"\"\"\ttrue\n\
             18446744073709551615\t\\xdead\t"
        );
    }

    #[test]
    fn disjoint_ranges_leave_gaps() {
        let m = model();
        let s = sel(&[CellRange::single(p(0, 0)), CellRange::single(p(2, 2))]);
        assert_eq!(selection_to_tsv(&m, &s, false), "1\t\n\ttrue");
    }

    #[test]
    fn out_of_range_selection_is_clamped() {
        let m = model();
        let s = sel(&[CellRange::new(p(3, 0), p(100, 0))]);
        assert_eq!(selection_to_tsv(&m, &s, false), "18446744073709551615");
        assert_eq!(selection_to_tsv(&m, &Selection::new(3), true), "");
    }

    #[test]
    fn previews() {
        let mut s = String::new();
        assert_eq!(preview(Cell::Null, 10, &mut s), CellClass::Null);
        assert_eq!(s, "NULL");
        assert_eq!(preview(Cell::Bool(false), 10, &mut s), CellClass::Bool);
        assert_eq!(s, "false");
        assert_eq!(preview(Cell::Int(-5), 10, &mut s), CellClass::Number);
        assert_eq!(s, "-5");
        assert_eq!(preview(Cell::Float(3.0), 10, &mut s), CellClass::Number);
        assert_eq!(s, "3.0");
        assert_eq!(preview(Cell::Float(0.1), 10, &mut s), CellClass::Number);
        assert_eq!(s, "0.1");
        preview(Cell::Float(1e300), 10, &mut s);
        assert_eq!(s, sag_core::format::float_to_string(1e300));
        preview(Cell::Float(f64::NEG_INFINITY), 10, &mut s);
        assert_eq!(s, "-Infinity");
        assert_eq!(preview(Cell::Text("a\r\n\tb\nc"), 10, &mut s), CellClass::Text);
        assert_eq!(s, "a b c");
        preview(Cell::Text("abcdefgh"), 3, &mut s);
        assert_eq!(s, "abc…");
        // A 10 MB value costs only what is shown.
        let big = "x".repeat(10 << 20);
        preview(Cell::Text(&big), 500, &mut s);
        assert_eq!(s.chars().count(), 501);
        assert_eq!(preview(Cell::Bytes(&[1, 2, 3, 4, 5]), 8, &mut s), CellClass::Bytes);
        assert_eq!(s, "\\x010203…");
        preview(Cell::Bytes(&[0xab]), 8, &mut s);
        assert_eq!(s, "\\xab");
    }

    #[test]
    fn floats_match_core() {
        let mut s = String::new();
        for f in [0.0, -0.0, 1.5, 2.0, 1e21, 1e-7, 123456789.125, f64::MAX, f64::MIN_POSITIVE, f64::NAN] {
            s.clear();
            push_float(&mut s, f);
            assert_eq!(s, sag_core::format::float_to_string(f), "{f}");
        }
    }

    #[test]
    fn width_estimate() {
        // A monospace font: every character is 7 px.
        assert_eq!(text_width("hello", 1000.0, |_| 7.0), 35.0);
        // Stops at the limit, so a huge value is cheap.
        let mut calls = 0;
        let w = text_width(&"x".repeat(1_000_000), 420.0, |_| {
            calls += 1;
            7.0
        });
        assert_eq!(w, 420.0);
        assert_eq!(calls, 60);
        // Wide characters count for what they are.
        assert_eq!(text_width("a日", 1000.0, |c| if c.is_ascii() { 7.0 } else { 14.0 }), 21.0);
    }
}
