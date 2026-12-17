//! The editor's model of its text: lines with their lexer state and tokens, and a laid-out galley per
//! line.
//!
//! An edit re-lexes only the lines it touches (plus any following lines whose start state changed, e.g.
//! after opening a block comment) and re-lays out only those lines; the whole-text galley the `TextEdit`
//! needs is then stitched together from the per-line galleys, which is cheap. This keeps typing in a
//! megabyte-sized script fast, where re-lexing and re-laying out everything would not be.

use std::ops::Range;
use std::sync::Arc;

use egui::text::{CCursor, LayoutJob, LayoutSection, TextFormat, TextWrapping};
use egui::{Context, Galley, Rect, vec2};
use sag_core::Dialect;

use crate::lexer::{LexState, Lexer, Tok, TokenKind};
use crate::style::EditorStyle;
use crate::text;

#[derive(Clone)]
pub(crate) struct Line {
    /// Byte offset of the line start.
    pub start: usize,
    /// Char offset of the line start.
    pub char_start: usize,
    /// Lexer state at the line start.
    pub state_in: LexState,
    /// Tokens, relative to the line start.
    pub tokens: Vec<Tok>,
    /// The line laid out with the current settings; `None` when it needs (re)doing.
    pub galley: Option<Arc<Galley>>,
}

/// A change to the text: `removed` at `at` was replaced by `inserted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub at: usize,
    pub removed: String,
    pub inserted: String,
}

pub(crate) struct Document {
    pub text: String,
    lexer: Lexer,
    pub lines: Vec<Line>,
    /// Bumped on every change to the text (or the dialect).
    pub version: u64,
    layout_key: Option<(u64, u32, u32)>,
    /// The font texture's text options and how full it was after the last layout. Galleys point into that
    /// texture, and egui rebuilds it when the options or fonts change (light and dark themes render text
    /// differently) or when it fills up; then they must be laid out again.
    atlas: Option<(egui::epaint::text::TextOptions, f32)>,
    merged: Option<Arc<Galley>>,
    /// First row of each line in the merged galley; one more entry than lines.
    row_start: Vec<u32>,
}

impl Document {
    pub fn new(text: &str, dialect: Dialect) -> Self {
        let mut d = Document {
            text: String::new(),
            lexer: Lexer::new(dialect),
            lines: Vec::new(),
            version: 0,
            layout_key: None,
            atlas: None,
            merged: None,
            row_start: Vec::new(),
        };
        d.reset(text);
        d
    }

    pub fn dialect(&self) -> Dialect {
        self.lexer.dialect()
    }

    pub fn set_dialect(&mut self, dialect: Dialect) {
        if self.lexer.dialect() != dialect {
            self.lexer = Lexer::new(dialect);
            let text = std::mem::take(&mut self.text);
            self.reset(&text);
        }
    }

    /// Replaces everything, re-lexing from scratch.
    pub fn reset(&mut self, text: &str) {
        self.text.clear();
        self.text.push_str(text);
        self.lines.clear();
        let mut state = LexState::Normal;
        let mut start = 0;
        let mut char_start = 0;
        loop {
            let end = memchr_newline(&self.text, start);
            let line = &self.text[start..end];
            let state_in = state.clone();
            let mut tokens = Vec::new();
            self.lexer.lex_line(line, &mut state, &mut tokens);
            self.lines.push(Line { start, char_start, state_in, tokens, galley: None });
            if end == self.text.len() {
                break;
            }
            char_start += char_count(line) + 1;
            start = end + 1;
        }
        self.version += 1;
        self.merged = None;
    }

    /// Brings the model in line with `new`, returning what changed.
    pub fn sync(&mut self, new: &str) -> Option<Change> {
        let d = text::diff(&self.text, new)?;
        let removed = self.text[d.old_range()].to_owned();
        let inserted = new[d.new_range()].to_owned();
        self.replace(d.old_range(), &inserted);
        debug_assert_eq!(self.text, new);
        Some(Change { at: d.start, removed, inserted })
    }

    /// Replaces `range` (bytes) with `ins`, re-lexing only what is needed.
    pub fn replace(&mut self, range: Range<usize>, ins: &str) {
        let (at, old_end) = (range.start, range.end);
        let a = self.line_of_byte(at);
        let b = self.line_of_byte(old_end);
        let old_b_end = self.line_end(b);
        let removed_chars = char_count(&self.text[at..old_end]);
        let delta_b = ins.len() as isize - (old_end - at) as isize;
        let delta_c = char_count(ins) as isize - removed_chars as isize;
        self.text.replace_range(at..old_end, ins);

        // Re-lex the lines the change covers.
        let region_end = (old_b_end as isize + delta_b) as usize;
        let mut state = self.lines[a].state_in.clone();
        let mut new_lines = Vec::new();
        let mut s = self.lines[a].start;
        let mut cs = self.lines[a].char_start;
        loop {
            let e = memchr_newline(&self.text[..region_end], s);
            let line = &self.text[s..e];
            let state_in = state.clone();
            let mut tokens = Vec::new();
            self.lexer.lex_line(line, &mut state, &mut tokens);
            new_lines.push(Line { start: s, char_start: cs, state_in, tokens, galley: None });
            if e == region_end {
                break;
            }
            cs += char_count(line) + 1;
            s = e + 1;
        }
        let n_new = new_lines.len();
        self.lines.splice(a..=b, new_lines);
        for l in &mut self.lines[a + n_new..] {
            l.start = (l.start as isize + delta_b) as usize;
            l.char_start = (l.char_start as isize + delta_c) as usize;
        }
        // Lines after it only need re-lexing while their start state differs from before.
        let mut j = a + n_new;
        while j < self.lines.len() && self.lines[j].state_in != state {
            let end = if j + 1 < self.lines.len() { self.lines[j + 1].start - 1 } else { self.text.len() };
            let line = &self.text[self.lines[j].start..end];
            let mut tokens = Vec::with_capacity(self.lines[j].tokens.len());
            let state_in = state.clone();
            self.lexer.lex_line(line, &mut state, &mut tokens);
            let l = &mut self.lines[j];
            l.state_in = state_in;
            l.tokens = tokens;
            l.galley = None;
            j += 1;
        }
        self.version += 1;
        self.merged = None;
    }

    // --- Lines and offsets ---------------------------------------------------------------------------

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The line holding byte `b` (a `\n` belongs to the line it ends).
    pub fn line_of_byte(&self, b: usize) -> usize {
        self.lines.partition_point(|l| l.start <= b).saturating_sub(1)
    }

    pub fn line_of_char(&self, c: usize) -> usize {
        self.lines.partition_point(|l| l.char_start <= c).saturating_sub(1)
    }

    /// Byte offset of the end of line `i` (its `\n`, or the end of the text).
    pub fn line_end(&self, i: usize) -> usize {
        if i + 1 < self.lines.len() { self.lines[i + 1].start - 1 } else { self.text.len() }
    }

    pub fn line_range(&self, i: usize) -> Range<usize> {
        self.lines[i].start..self.line_end(i)
    }

    pub fn line_text(&self, i: usize) -> &str {
        &self.text[self.line_range(i)]
    }

    pub fn char_len(&self) -> usize {
        let last = self.lines.len() - 1;
        self.lines[last].char_start + char_count(self.line_text(last))
    }

    pub fn char_to_byte(&self, c: usize) -> usize {
        let i = self.line_of_char(c);
        let l = &self.lines[i];
        let line = self.line_text(i);
        l.start + text::char_to_byte(line, c - l.char_start)
    }

    pub fn byte_to_char(&self, b: usize) -> usize {
        let b = text::floor_boundary(&self.text, b);
        let i = self.line_of_byte(b);
        let l = &self.lines[i];
        l.char_start + char_count(&self.text[l.start..b])
    }

    /// The token at byte `b` (one that contains it, or ends exactly there when `at_end`).
    pub fn token_at(&self, b: usize) -> Option<(Range<usize>, TokenKind)> {
        let i = self.line_of_byte(b);
        let l = &self.lines[i];
        let rel = (b - l.start) as u32;
        let k = l.tokens.partition_point(|t| t.end <= rel);
        let t = l.tokens.get(k).filter(|t| t.start <= rel)?;
        Some((l.start + t.start as usize..l.start + t.end as usize, t.kind))
    }

    /// The block of non-blank lines around `cursor` (bytes): the same as [`sag_core::split::block_at`], but
    /// without scanning the whole text.
    pub fn block_at(&self, cursor: usize) -> Option<Range<usize>> {
        let cursor = cursor.min(self.text.len());
        // A blank line inside a function body, comment or string doesn't end the block.
        let blank = |i: usize| self.line_text(i).trim().is_empty() && self.lines[i].state_in == LexState::Normal;
        let n = self.lines.len();
        let mut cur = self.line_of_byte(cursor);
        if blank(cur) {
            let mut up = cur;
            while up > 0 && blank(up) {
                up -= 1;
            }
            if !blank(up) {
                cur = up;
            } else {
                let mut down = cur;
                while down < n - 1 && blank(down) {
                    down += 1;
                }
                if blank(down) {
                    return None;
                }
                cur = down;
            }
        }
        let (mut a, mut b) = (cur, cur);
        while a > 0 && !blank(a - 1) {
            a -= 1;
        }
        while b < n - 1 && !blank(b + 1) {
            b += 1;
        }
        Some(self.lines[a].start..self.line_end(b))
    }

    // --- Layout --------------------------------------------------------------------------------------

    /// The galley of the whole text, laid out for `wrap_width`. Only lines that changed since the last
    /// call are laid out again.
    pub fn galley(&mut self, ctx: &Context, style: &EditorStyle, wrap_width: f32) -> Arc<Galley> {
        let ppp = ctx.pixels_per_point();
        let key = (style.layout_key(), wrap_width.round().to_bits(), ppp.to_bits());
        let (options, fill) = ctx.fonts(|f| (*f.options(), f.font_atlas_fill_ratio()));
        let rebuilt = self.atlas.is_some_and(|(o, f)| o != options || fill < f);
        if self.layout_key != Some(key) || rebuilt {
            for l in &mut self.lines {
                l.galley = None;
            }
            self.merged = None;
            self.layout_key = Some(key);
        }
        self.atlas = Some((options, fill));
        if let Some(m) = &self.merged {
            return m.clone();
        }
        let formats = Formats::new(style);
        let wrap = TextWrapping { max_width: wrap_width, ..Default::default() };
        ctx.fonts_mut(|fonts| {
            for i in 0..self.lines.len() {
                if self.lines[i].galley.is_none() {
                    let job = self.line_job(i, &formats, wrap);
                    self.lines[i].galley = Some(fonts.layout_job(job));
                }
            }
        });
        let mut galleys = Vec::with_capacity(self.lines.len());
        self.row_start.clear();
        let mut rows = 0u32;
        for l in &self.lines {
            let g = l.galley.clone().expect("laid out above");
            self.row_start.push(rows);
            rows += g.rows.len() as u32;
            galleys.push(g);
        }
        self.row_start.push(rows);
        let job = LayoutJob {
            text: self.text.clone(),
            sections: vec![LayoutSection::new(
                egui::text::ByteIndex(0)..egui::text::ByteIndex(self.text.len()),
                formats.base.clone(),
            )],
            wrap,
            keep_trailing_whitespace: true,
            ..Default::default()
        };
        let merged = Arc::new(Galley::concat(Arc::new(job), &galleys, ppp));
        self.merged = Some(merged.clone());
        merged
    }

    fn line_job(&self, i: usize, formats: &Formats, wrap: TextWrapping) -> LayoutJob {
        let line = self.line_text(i);
        let mut sections: Vec<LayoutSection> = Vec::new();
        let mut section_fmt: Vec<usize> = Vec::new();
        let mut pos = 0usize;
        let mut add = |sections: &mut Vec<LayoutSection>, start: usize, end: usize, fmt: Option<usize>| {
            // `None`: whitespace, which takes on the previous section's format.
            if let Some(last) = sections.last_mut() {
                let last_fmt = *section_fmt.last().unwrap();
                if fmt.is_none() || fmt == Some(last_fmt) {
                    last.byte_range.end = egui::text::ByteIndex(end);
                    return;
                }
            }
            let f = fmt.unwrap_or(BASE);
            sections.push(LayoutSection::new(
                egui::text::ByteIndex(start)..egui::text::ByteIndex(end),
                formats.get(f).clone(),
            ));
            section_fmt.push(f);
        };
        for t in &self.lines[i].tokens {
            let (s, e) = (t.start as usize, t.end as usize);
            if s > pos {
                add(&mut sections, pos, s, None);
            }
            add(&mut sections, s, e, Some(kind_index(t.kind)));
            pos = e;
        }
        if pos < line.len() || sections.is_empty() {
            add(&mut sections, pos, line.len(), None);
        }
        LayoutJob { text: line.to_owned(), sections, wrap, keep_trailing_whitespace: true, ..Default::default() }
    }

    /// The merged galley from the last [`Self::galley`] call, if the text has not changed since.
    pub fn laid_out(&self) -> Option<&Arc<Galley>> {
        self.merged.as_ref()
    }

    /// Rows of line `i` in the merged galley.
    pub fn line_rows(&self, i: usize) -> Range<usize> {
        match (self.row_start.get(i), self.row_start.get(i + 1)) {
            (Some(&a), Some(&b)) => a as usize..b as usize,
            _ => 0..0,
        }
    }

    pub fn line_of_row(&self, r: usize) -> usize {
        self.row_start.partition_point(|&s| s as usize <= r).saturating_sub(1).min(self.lines.len() - 1)
    }

    /// The caret rect (zero width) at char `c`, in galley coordinates.
    pub fn cursor_rect(&self, c: usize, prefer_next_row: bool) -> Option<Rect> {
        let merged = self.merged.as_ref()?;
        let i = self.line_of_char(c);
        let lg = self.lines[i].galley.as_ref()?;
        let col = c.saturating_sub(self.lines[i].char_start);
        let r = lg.pos_from_cursor(CCursor { index: egui::text::CharIndex(col), prefer_next_row });
        let row0 = *self.row_start.get(i)? as usize;
        let (m0, l0) = (merged.rows.get(row0)?, lg.rows.first()?);
        Some(r.translate(vec2(m0.pos.x - l0.pos.x, m0.pos.y - l0.pos.y)))
    }

    /// Rects covering chars `range` (galley coordinates), one per row.
    pub fn range_rects(&self, range: Range<usize>) -> Vec<Rect> {
        let mut out = Vec::new();
        let (Some(a), Some(b)) = (self.cursor_rect(range.start, true), self.cursor_rect(range.end, false)) else {
            return out;
        };
        let Some(merged) = self.merged.as_ref() else { return out };
        if (a.min.y - b.min.y).abs() < 0.5 {
            out.push(Rect::from_min_max(a.min, b.max));
            return out;
        }
        let first = merged.rows.partition_point(|r| r.max_y() <= a.center().y);
        let last = merged.rows.partition_point(|r| r.max_y() <= b.center().y);
        for (k, row) in merged.rows.iter().enumerate().take(last + 1).skip(first) {
            let x0 = if k == first { a.min.x } else { row.pos.x };
            let x1 = if k == last { b.min.x } else { row.pos.x + row.size.x.max(4.0) };
            out.push(Rect::from_min_max(egui::pos2(x0, row.min_y()), egui::pos2(x1, row.max_y())));
        }
        out
    }
}

const BASE: usize = 10;

fn kind_index(k: TokenKind) -> usize {
    match k {
        TokenKind::Keyword => 0,
        TokenKind::Identifier => 1,
        TokenKind::QuotedIdentifier => 2,
        TokenKind::String => 3,
        TokenKind::Number => 4,
        TokenKind::Comment => 5,
        TokenKind::Function => 6,
        TokenKind::Operator => 7,
        TokenKind::Punctuation => 8,
        TokenKind::Variable => 9,
    }
}

const KINDS: [TokenKind; 10] = [
    TokenKind::Keyword,
    TokenKind::Identifier,
    TokenKind::QuotedIdentifier,
    TokenKind::String,
    TokenKind::Number,
    TokenKind::Comment,
    TokenKind::Function,
    TokenKind::Operator,
    TokenKind::Punctuation,
    TokenKind::Variable,
];

pub(crate) struct Formats {
    by_kind: Vec<TextFormat>,
    pub base: TextFormat,
}

impl Formats {
    pub fn new(style: &EditorStyle) -> Self {
        let fmt = |color, italics| TextFormat {
            font_id: style.font.clone(),
            color,
            line_height: Some(style.line_height),
            italics,
            ..Default::default()
        };
        Formats {
            by_kind: KINDS.iter().map(|&k| fmt(style.color(k), k == TokenKind::Comment)).collect(),
            base: fmt(style.text, false),
        }
    }

    fn get(&self, i: usize) -> &TextFormat {
        if i == BASE { &self.base } else { &self.by_kind[i] }
    }

    /// A layout job for a whole text, highlighted (for read-only views).
    pub fn job(&self, text: &str, dialect: Dialect, wrap_width: f32) -> LayoutJob {
        let mut job = LayoutJob {
            wrap: TextWrapping { max_width: wrap_width, ..Default::default() },
            keep_trailing_whitespace: true,
            ..Default::default()
        };
        let mut pos = 0;
        for (r, kind) in crate::lexer::highlight(text, dialect) {
            if r.start > pos {
                job.append(&text[pos..r.start], 0.0, self.base.clone());
            }
            job.append(&text[r.clone()], 0.0, self.by_kind[kind_index(kind)].clone());
            pos = r.end;
        }
        if pos < text.len() || text.is_empty() {
            job.append(&text[pos..], 0.0, self.base.clone());
        }
        job
    }
}

fn memchr_newline(s: &str, from: usize) -> usize {
    s.as_bytes()[from..].iter().position(|&c| c == b'\n').map_or(s.len(), |p| from + p)
}

pub(crate) fn char_count(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().count() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_consistent(d: &Document) {
        let fresh = Document::new(&d.text, d.dialect());
        assert_eq!(d.lines.len(), fresh.lines.len(), "line count for {:?}", d.text);
        for (a, b) in d.lines.iter().zip(&fresh.lines) {
            assert_eq!(a.start, b.start);
            assert_eq!(a.char_start, b.char_start);
            assert_eq!(a.state_in, b.state_in);
            assert_eq!(a.tokens, b.tokens);
        }
    }

    #[test]
    fn incremental_edits_match_a_fresh_lex() {
        let mut d = Document::new("select 1;\nselect 'a';\n\nselect 3", Dialect::Postgres);
        // Open a block comment: everything after becomes comment.
        d.replace(7..7, "/* ");
        check_consistent(&d);
        assert!(d.lines[3].state_in.is_open());
        // Close it again.
        d.replace(7..10, "");
        check_consistent(&d);
        // Insert lines, delete across lines, unicode.
        d.replace(0..0, "-- héllo\n日本\n");
        check_consistent(&d);
        let n = d.text.len();
        d.replace(3..n - 3, "x\ny");
        check_consistent(&d);
        d.replace(0..d.text.len(), "");
        check_consistent(&d);
        assert_eq!(d.lines.len(), 1);
        d.replace(0..0, "a\n\n'b\nc'\n");
        check_consistent(&d);
    }

    #[test]
    fn sync_reports_changes() {
        let mut d = Document::new("select 1", Dialect::Sqlite);
        let c = d.sync("select 12").unwrap();
        assert_eq!(c, Change { at: 8, removed: String::new(), inserted: "2".into() });
        assert_eq!(d.sync("select 12"), None);
        let c = d.sync("selec 12").unwrap();
        assert_eq!(c.removed, "t");
        check_consistent(&d);
    }

    #[test]
    fn offsets() {
        let d = Document::new("aé\n日本x\n\n🎉", Dialect::Postgres);
        // chars: a0 é1 \n2 日3 本4 x5 \n6 \n7 🎉8
        assert_eq!(d.char_len(), 9);
        for c in 0..=9 {
            let b = d.char_to_byte(c);
            assert_eq!(b, text::char_to_byte(&d.text, c), "char {c}");
            assert_eq!(d.byte_to_char(b), c);
        }
        assert_eq!(d.line_of_char(3), 1);
        assert_eq!(d.line_of_byte(d.char_to_byte(7)), 2);
        assert_eq!(d.line_text(1), "日本x");
    }

    #[test]
    fn block_at_matches_core() {
        let texts = [
            "select 1;\nselect 2;\n\n\nselect 3;",
            "\n\n",
            "",
            "a",
            "\n  \nselect 1\n\n",
            "x\n\ny\n \nz",
            "  \n\nselect\n  1\n\n\n-- c\nselect 2\n",
        ];
        for t in texts {
            let d = Document::new(t, Dialect::Postgres);
            for cursor in 0..=t.len() {
                assert_eq!(d.block_at(cursor), sag_core::split::block_at(t, cursor), "{t:?} at {cursor}");
            }
        }
    }

    #[test]
    fn block_spans_blank_lines_in_function_bodies() {
        let t = "create function f() returns int language plpgsql as $$\nbegin\n\n  return 1;\nend;\n$$;\n\nselect 2;";
        let d = Document::new(t, Dialect::Postgres);
        let block = d.block_at(t.find("return").unwrap()).unwrap();
        assert_eq!(&t[block], &t[..t.find("\n\nselect").unwrap()]);
        assert_eq!(&t[d.block_at(t.len()).unwrap()], "select 2;");
    }

    #[test]
    fn token_lookup() {
        let d = Document::new("select 'x'\nfrom t", Dialect::Postgres);
        assert_eq!(d.token_at(8), Some((7..10, TokenKind::String)));
        assert_eq!(d.token_at(6), None);
        assert_eq!(d.token_at(11), Some((11..15, TokenKind::Keyword)));
    }
}
