//! The SQL editor widget.
//!
//! An egui `TextEdit` does the text editing proper (caret movement, selection, typing, clipboard, IME),
//! with a layouter that hands it galleys from the incremental [`Document`]. Everything else is layered
//! around it:
//! - keys are intercepted before the `TextEdit` sees them (run, indent, comments, bracket pairs, undo,
//!   completion and find), keeping the order of the frame's events (see [`EditorState::intercept`]);
//! - undo is a list of replacements of our own, as egui's undoer copies the whole text per step;
//! - the gutter, the current line, the run block, find matches, the error marker and the completion
//!   popup are painted by hand.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use egui::cache::{ComputerMut, FrameCache};
use egui::mutex::Mutex;
use egui::text::{CCursor, CCursorRange, LayoutJob};
use egui::text_edit::TextEditState;
use egui::{
    Align, Align2, Area, Color32, Context, CornerRadius, Event, EventFilter, Frame, Galley, Id, Key, Layout, Margin,
    Modifiers, Order, Pos2, Rect, Response, Role, ScrollArea, Sense, Shape, Stroke, TextBuffer, TextEdit, Ui,
    UiBuilder, Vec2, WidgetInfo, pos2, vec2,
};
use sag_core::dialect::KeywordCase;
use sag_core::{Dialect, TableRef};

use crate::complete::{self, Candidate, CompletionKind, CompletionSource};
use crate::doc::{Change, Document, Formats};
use crate::edit::{self, Edit, Sel};
use crate::find;
use crate::lexer::TokenKind;
use crate::style::EditorStyle;
use crate::undo::UndoStack;

/// Left edge of a completion label inside its row (the kind glyph sits before it).
const POPUP_LABEL_X: f32 = 26.0;

/// What Cmd/Ctrl+Enter and friends ask the caller to run. Ranges are byte offsets into the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRequest {
    /// Cmd/Ctrl+Enter: the selection, or the block of non-blank lines around the cursor.
    Range(Range<usize>),
    /// Cmd/Ctrl+Shift+Enter: everything.
    All,
    /// Cmd/Ctrl+E: explain the selection or block.
    Explain(Range<usize>),
}

pub struct EditorOutput {
    /// The response of the text area (focus, hover, `changed()`).
    pub response: egui::Response,
    /// The text was edited this frame (by the user, not by the caller).
    pub changed: bool,
    pub run: Option<RunRequest>,
    /// The caret, in bytes.
    pub cursor: usize,
    /// The selection, in bytes, when there is one.
    pub selection: Option<Range<usize>>,
}

/// A code editor for SQL (and MongoDB shell and Redis commands): highlighting, a gutter, run keys,
/// auto-indent, comment toggling, bracket pairing, completion, an error marker and find/replace.
///
/// It fills the space it is given and scrolls itself. State lives in egui's memory under `id`.
pub struct SqlEditor<'a> {
    id: Id,
    text: &'a mut String,
    dialect: Dialect,
    style: &'a EditorStyle,
    source: Option<&'a dyn CompletionSource>,
    error: Option<(usize, &'a str)>,
    read_only: bool,
    placeholder: Option<&'a str>,
    label: &'a str,
    keyword_case: KeywordCase,
}

impl<'a> SqlEditor<'a> {
    pub fn new(id: Id, text: &'a mut String, dialect: Dialect, style: &'a EditorStyle) -> Self {
        SqlEditor {
            id,
            text,
            dialect,
            style,
            source: None,
            error: None,
            read_only: false,
            placeholder: None,
            label: "SQL editor",
            keyword_case: KeywordCase::AsTyped,
        }
    }

    /// Recase SQL keywords as they are typed (and as completion inserts them). Default: as typed.
    pub fn keyword_case(mut self, case: KeywordCase) -> Self {
        self.keyword_case = case;
        self
    }

    /// Where table and column names for completion come from. Without one, only keywords complete.
    pub fn completions(mut self, src: &'a dyn CompletionSource) -> Self {
        self.source = Some(src);
        self
    }

    /// Marks an error at `char_pos` (a char offset, as databases report positions): the token there is
    /// underlined, and hovering it shows `message`.
    pub fn error_at(mut self, char_pos: usize, message: &'a str) -> Self {
        self.error = Some((char_pos, message));
        self
    }

    /// Text can be selected, copied and run, not changed.
    pub fn read_only(mut self, yes: bool) -> Self {
        self.read_only = yes;
        self
    }

    /// Shown, dimmed, while the text is empty.
    pub fn placeholder(mut self, text: &'a str) -> Self {
        self.placeholder = Some(text);
        self
    }

    /// The accessible name of the text area (default "SQL editor").
    pub fn label(mut self, label: &'a str) -> Self {
        self.label = label;
        self
    }

    pub fn show(self, ui: &mut Ui) -> EditorOutput {
        let SqlEditor { id, text, dialect, style, source, error, read_only, placeholder, label, keyword_case } = self;
        let ctx = ui.ctx().clone();
        let arc = state_arc(&ctx, id);
        let mut guard = arc.lock();
        let st = &mut *guard;
        let now = ctx.input(|i| i.time);

        st.begin(&ctx, id, text, dialect, now);
        st.keyword_case =
            if matches!(dialect, Dialect::Mongo | Dialect::Redis) { KeywordCase::AsTyped } else { keyword_case };
        let mut frame = FrameInfo::default();
        if ctx.memory(|m| m.has_focus(id)) {
            st.intercept(&ctx, text, &mut frame, Opts { dialect, read_only, now });
        }

        // The editor takes all the space it is given.
        let avail = ui.available_size();
        let size = vec2(avail.x.max(40.0), if avail.y.is_finite() { avail.y.max(40.0) } else { 300.0 });
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::ZERO, style.bg);
        let mut ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)));
        ui.set_clip_rect(rect.intersect(ui.clip_rect()));

        if st.find.is_some() {
            st.find_bar(&mut ui, text, style, id, read_only, now, &mut frame);
        }
        if st.push_cursor {
            st.push_cursor = false;
            push_text_edit_cursor(&ctx, id, &st.doc, st.sel);
        }

        let gutter = gutter_width(&ctx, style, st.doc.line_count());
        let escape_for_us = st.popup.is_some() || st.find.is_some();
        let scroll = ScrollArea::vertical().id_salt(id.with("scroll")).auto_shrink([false; 2]).show(&mut ui, |ui| {
            let viewport_h = ui.available_height();
            let bg_slot = ui.painter().add(Shape::Noop);
            let mut changes: Vec<Change> = Vec::new();
            let output = {
                let doc = &mut st.doc;
                let mut layouter = |ui: &Ui, buf: &dyn TextBuffer, wrap_width: f32| {
                    if let Some(c) = doc.sync(buf.as_str()) {
                        changes.push(c);
                    }
                    doc.galley(ui.ctx(), style, wrap_width)
                };
                let opts = TextEditOpts { id, gutter, min_height: viewport_h, escape: escape_for_us, style };
                if read_only {
                    let mut ro: &str = text.as_str();
                    show_text_edit(ui, &mut ro, &mut layouter, opts)
                } else {
                    show_text_edit(ui, text, &mut layouter, opts)
                }
            };
            ui.ctx().accesskit_node_builder(id, |n| n.set_label(label));

            // Catch changes made without a new layout (e.g. middle-click paste).
            let stale = match st.doc.sync(text) {
                Some(c) => {
                    changes.push(c);
                    ui.ctx().request_repaint();
                    true
                }
                None => false,
            };
            let te_focused = output.response.has_focus();
            let new_sel = output
                .state
                .cursor
                .char_range()
                .filter(|_| te_focused || !changes.is_empty())
                .map(|r| Sel::new(st.doc.char_to_byte(r.secondary.index.0), st.doc.char_to_byte(r.primary.index.0)))
                .unwrap_or(st.sel);
            st.had_focus = te_focused;
            if !changes.is_empty() {
                frame.edited = true;
                st.record_changes(changes, new_sel, now);
                ui.ctx().request_repaint();
            }
            st.sel = clamp_sel(&st.doc.text, new_sel);

            let origin = output.galley_pos - vec2(output.galley.rect.left(), 0.0);
            if !stale && st.doc.laid_out().is_some() {
                if let Some(r) = st.scroll_to.take() {
                    let rects = st.char_rects(r);
                    if let Some(rect) = rects.iter().copied().reduce(Rect::union) {
                        // Jumps (set_cursor, find) centre their target unless it is already in view.
                        let rect = rect.translate(origin.to_vec2()).expand2(vec2(0.0, style.line_height));
                        if !ui.clip_rect().contains_rect(rect) {
                            ui.scroll_to_rect(rect, Some(Align::Center));
                        }
                    }
                }
                let focused = output.response.has_focus();
                let deco = Decorations { origin, gutter, full: ui.max_rect(), focused, read_only };
                let (under, over) = st.paint_decorations(ui, style, &deco, error, placeholder);
                ui.painter().set(bg_slot, Shape::Vec(under));
                ui.painter().extend(over);
                if let Some((rect, message)) = st.error_hover(ui, &deco, error) {
                    egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), id.with("error"), rect)
                        .gap(4.0)
                        .show(|ui| ui.label(message));
                }
            }
            (output.response.response, origin)
        });
        let (mut response, origin) = scroll.inner;

        if frame.edited {
            response.mark_changed();
        }

        // Completion: open, refresh or close it after this frame's edits.
        let focused = ctx.memory(|m| m.has_focus(id));
        st.update_popup(&ctx, &frame, focused && !read_only, source, dialect);
        if let Some(clicked) = st.show_popup(&ctx, id, style, origin, scroll.inner_rect) {
            st.popup.as_mut().unwrap().selected = clicked;
            st.accept(text, now);
            frame.edited = true;
            response.mark_changed();
            ctx.memory_mut(|m| m.request_focus(id));
            ctx.request_repaint();
        }
        if focused {
            let filter = EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: st.popup.is_some() || st.find.is_some(),
            };
            ctx.memory_mut(|m| m.set_focus_lock_filter(id, filter));
        }
        if st.push_cursor {
            ctx.request_repaint();
        }

        let selection = (!st.sel.is_empty()).then(|| st.sel.range());
        EditorOutput { response, changed: frame.edited, run: frame.run.take(), cursor: st.sel.head, selection }
    }
}

/// Moves the caret of the editor `id` to byte `byte` (and focuses it) on its next frame.
pub fn set_cursor(ctx: &Context, id: Id, byte: usize) {
    let arc = state_arc(ctx, id);
    let mut st = arc.lock();
    st.pending_sel = Some(Sel::caret(byte));
    st.focus = true;
    ctx.request_repaint();
}

/// Replaces the selection of the editor `id` with `snippet` (inserts at the caret), leaving the caret
/// after it. `text` must be the editor's text. Undoable like typing.
pub fn insert_at_cursor(ctx: &Context, id: Id, text: &mut String, snippet: &str) {
    let arc = state_arc(ctx, id);
    let mut st = arc.lock();
    let sel = match st.pending_sel.or((!st.fresh).then_some(st.sel)) {
        Some(sel) => clamp_sel(text, sel),
        None => Sel::caret(text.len()),
    };
    let r = sel.range();
    text.replace_range(r.clone(), snippet);
    st.pending_sel = Some(Sel::caret(r.start + snippet.len()));
    st.focus = true;
    ctx.request_repaint();
}

/// Highlighted, selectable, read-only code that wraps to the available width (e.g. a query in a list).
pub fn code_view(ui: &mut Ui, text: &str, dialect: Dialect, style: &EditorStyle) {
    let wrap = ui.available_width();
    let key = CodeKey { text, dialect, style, wrap };
    let job = ui.ctx().memory_mut(|m| m.caches.cache::<FrameCache<LayoutJob, CodeHighlighter>>().get(key).clone());
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.add(egui::Label::new(galley).selectable(true));
}

#[derive(Clone, Copy)]
struct CodeKey<'a> {
    text: &'a str,
    dialect: Dialect,
    style: &'a EditorStyle,
    wrap: f32,
}

impl std::hash::Hash for CodeKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.text.hash(h);
        self.dialect.hash(h);
        self.style.layout_key().hash(h);
        self.wrap.to_bits().hash(h);
    }
}

#[derive(Default)]
struct CodeHighlighter;

impl<'a> ComputerMut<CodeKey<'a>, LayoutJob> for CodeHighlighter {
    fn compute(&mut self, k: CodeKey<'a>) -> LayoutJob {
        Formats::new(k.style).job(k.text, k.dialect, k.wrap)
    }
}

// --- State ----------------------------------------------------------------------------------------------

/// The block Run takes at `cursor` in the editor `id` (blank-line separated, but never splitting a function
/// body, comment or string), from the editor's own lexing of `text`. `None` when the editor has not been
/// shown with this text yet.
pub fn block_at(ctx: &Context, id: Id, text: &str, cursor: usize) -> Option<Option<Range<usize>>> {
    let arc = ctx.data(|d| d.get_temp::<Arc<Mutex<EditorState>>>(id.with("sag-editor")))?;
    let st = arc.lock();
    (!st.fresh && st.doc.text == text).then(|| st.doc.block_at(cursor))
}

fn state_arc(ctx: &Context, id: Id) -> Arc<Mutex<EditorState>> {
    ctx.data_mut(|d| {
        d.get_temp_mut_or_insert_with(id.with("sag-editor"), || Arc::new(Mutex::new(EditorState::fresh()))).clone()
    })
}

struct Popup {
    /// Where the word being completed starts (bytes).
    from: usize,
    items: Vec<Candidate>,
    selected: usize,
    /// Opened with Ctrl+Space: stays open with nothing typed.
    explicit: bool,
    /// Columns for an `alias.` are being loaded.
    loading: bool,
    /// Some tables' columns were requested and are not in yet.
    pending: bool,
    requested: HashSet<TableRef>,
    scroll_to_selected: bool,
}

#[derive(Default)]
struct Find {
    query: String,
    replace: String,
    case_sensitive: bool,
    show_replace: bool,
    matches: Vec<Range<usize>>,
    key: Option<(u64, String, bool)>,
    /// Focus (and select) the query field on the next frame.
    focus_query: bool,
    /// The caret when the search started: typing searches from here.
    origin: usize,
}

struct EditorState {
    /// Not shown yet: the document is set up from the text on the first frame.
    fresh: bool,
    doc: Document,
    undo: UndoStack,
    /// The selection in bytes, as of the end of the last frame (or after our own edits).
    sel: Sel,
    /// Byte offsets of closing brackets and quotes inserted automatically, which typing steps over.
    closers: Vec<usize>,
    popup: Option<Popup>,
    find: Option<Find>,
    /// Keyboard events put off to the next frame to keep their order (see `intercept`).
    stash: Vec<Event>,
    /// The `TextEdit`'s caret must be set from `sel` before it is shown.
    push_cursor: bool,
    /// Bytes to scroll into view.
    scroll_to: Option<Range<usize>>,
    /// From `set_cursor` / `insert_at_cursor`, applied on the next frame.
    pending_sel: Option<Sel>,
    focus: bool,
    /// The `TextEdit` had focus at the end of the last frame. egui collapses the selection of a
    /// `TextEdit` without focus, so `sel` is the truth then, and is given back when focus returns.
    had_focus: bool,
    keyword_case: KeywordCase,
}

#[derive(Default)]
struct FrameInfo {
    run: Option<RunRequest>,
    edited: bool,
    /// The last character typed into the text this frame.
    typed: Option<char>,
    /// Text was deleted with Backspace or Delete this frame.
    deleted: bool,
    /// Ctrl+Space.
    complete: bool,
}

#[derive(Clone, Copy)]
struct Opts {
    dialect: Dialect,
    read_only: bool,
    now: f64,
}

#[derive(Debug, Clone, Copy)]
enum Cmd {
    Run,
    RunAll,
    Explain,
    Undo,
    Redo,
    Newline,
    Indent,
    Outdent,
    Comment,
    Pair(char),
    Backspace,
    Complete,
    PopupMove(i32),
    PopupAccept,
    PopupClose,
    /// A space, comma or semicolon typed (the `TextEdit` inserts it) after what may be a keyword.
    Boundary(char),
    Find {
        replace: bool,
    },
    FindStep {
        back: bool,
    },
    CloseFind,
}

impl EditorState {
    fn fresh() -> Self {
        EditorState {
            fresh: true,
            doc: Document::new("", Dialect::Postgres),
            undo: UndoStack::default(),
            sel: Sel::default(),
            closers: Vec::new(),
            popup: None,
            find: None,
            stash: Vec::new(),
            push_cursor: false,
            scroll_to: None,
            pending_sel: None,
            focus: false,
            had_focus: false,
            keyword_case: KeywordCase::AsTyped,
        }
    }

    /// Brings the state in line with the text and settings at the start of a frame.
    fn begin(&mut self, ctx: &Context, id: Id, text: &str, dialect: Dialect, now: f64) {
        if self.fresh {
            self.fresh = false;
            self.doc = Document::new(text, dialect);
            // egui's own undoer is never asked (undo keys are ours), but it keeps copies of the text: keep
            // it to one.
            let mut tes = TextEditState::load(ctx, id).unwrap_or_default();
            tes.set_undoer(egui::util::undoer::Undoer::with_settings(egui::util::undoer::Settings {
                max_undos: 1,
                stable_time: f32::INFINITY,
                auto_save_interval: f32::INFINITY,
            }));
            if let Some(r) = tes.cursor.char_range() {
                self.sel =
                    Sel::new(self.doc.char_to_byte(r.secondary.index.0), self.doc.char_to_byte(r.primary.index.0));
            }
            tes.store(ctx, id);
        }
        self.doc.set_dialect(dialect);
        // A change by the caller (or `insert_at_cursor`): undoable, as its own step.
        if let Some(c) = self.doc.sync(text) {
            let after = self.pending_sel.take().unwrap_or_else(|| {
                let m = |p| map_offset(p, c.at, c.removed.len(), c.inserted.len());
                Sel::new(m(self.sel.anchor), m(self.sel.head))
            });
            self.map_closers(c.at, c.removed.len(), c.inserted.len());
            self.undo.boundary();
            self.undo.record(c.at, c.removed, c.inserted, self.sel, after, now);
            self.undo.boundary();
            self.popup = None;
            self.set_sel(clamp_sel(text, after));
        }
        if let Some(s) = self.pending_sel.take() {
            self.set_sel(clamp_sel(text, s));
        }
        self.sel = clamp_sel(text, self.sel);
        if std::mem::take(&mut self.focus) {
            ctx.memory_mut(|m| m.request_focus(id));
        }
        if ctx.memory(|m| m.has_focus(id)) && !self.had_focus {
            self.push_cursor = true;
        }
    }

    fn set_sel(&mut self, sel: Sel) {
        self.sel = sel;
        self.push_cursor = true;
        self.scroll_to = Some(sel.head..sel.head);
    }

    fn map_closers(&mut self, at: usize, removed: usize, inserted: usize) {
        self.closers.retain_mut(|p| {
            if *p < at {
                true
            } else if *p >= at + removed {
                *p = *p - removed + inserted;
                true
            } else {
                false
            }
        });
    }

    /// Applies an edit made by a command, recording it for undo. `separate`: its own undo step.
    fn apply(&mut self, text: &mut String, e: &Edit, now: f64, separate: bool) -> bool {
        let (Some(first), Some(last)) = (e.changes.first(), e.changes.last()) else {
            self.set_sel(e.sel);
            return false;
        };
        let (a, b) = (first.0.start, last.0.end);
        let removed = text[a..b].to_owned();
        e.apply(text);
        let delta: isize = e.changes.iter().map(|(r, s)| s.len() as isize - r.len() as isize).sum();
        let new_b = (b as isize + delta) as usize;
        let inserted = text[a..new_b].to_owned();
        self.doc.replace(a..b, &inserted);
        debug_assert_eq!(self.doc.text, *text);
        self.map_closers(a, removed.len(), inserted.len());
        if separate {
            self.undo.boundary();
        }
        self.undo.record(a, removed, inserted, self.sel, e.sel, now);
        if separate {
            self.undo.boundary();
        }
        self.set_sel(e.sel);
        true
    }

    /// Records changes the `TextEdit` made (typing, deleting, pasting) for undo.
    fn record_changes(&mut self, changes: Vec<Change>, new_sel: Sel, now: f64) {
        let n = changes.len();
        for (k, c) in changes.into_iter().enumerate() {
            let before = if k == 0 { self.sel } else { Sel::caret(c.at) };
            let after = if k + 1 == n { new_sel } else { Sel::caret(c.at + c.inserted.len()) };
            self.map_closers(c.at, c.removed.len(), c.inserted.len());
            self.undo.record(c.at, c.removed, c.inserted, before, after, now);
        }
    }

    fn undo_redo(&mut self, text: &mut String, redo: bool) -> bool {
        let r = if redo { self.undo.redo() } else { self.undo.undo() };
        let Some(r) = r else { return false };
        let (range, with, sel) = if redo {
            (r.at..r.at + r.removed.len(), &r.inserted, r.sel_after)
        } else {
            (r.at..r.at + r.inserted.len(), &r.removed, r.sel_before)
        };
        text.replace_range(range.clone(), with);
        self.doc.replace(range, with);
        self.closers.clear();
        self.popup = None;
        self.set_sel(clamp_sel(text, sel));
        true
    }

    /// The range Cmd/Ctrl+Enter runs: the selection, or the block around the caret.
    fn run_range(&self) -> Option<Range<usize>> {
        if self.sel.is_empty() { self.doc.block_at(self.sel.head) } else { Some(self.sel.range()) }
    }

    /// Recases the keyword that ends at the caret, as `next` is typed after it. Only a word the lexer
    /// reads as code (not in a string, comment or quoted name, not `t.column` or a `:param`) that is a
    /// keyword wherever it appears; see [`sag_core::dialect::is_typed_keyword`].
    fn recase_keyword(&mut self, text: &mut String, next: char, now: f64) -> bool {
        if self.keyword_case == KeywordCase::AsTyped || !self.sel.is_empty() {
            return false;
        }
        let end = self.sel.head;
        let b = text.as_bytes();
        if b.get(end).is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80) {
            return false;
        }
        let mut start = end;
        while start > 0 && (b[start - 1].is_ascii_alphabetic() || b[start - 1] == b'_') {
            start -= 1;
        }
        if start == end
            || (start > 0
                && (b[start - 1].is_ascii_digit() || b[start - 1] >= 0x80 || b"$@:#.".contains(&b[start - 1])))
        {
            return false;
        }
        match self.doc.token_at(start) {
            Some((r, TokenKind::Keyword | TokenKind::Identifier | TokenKind::Function)) if r == (start..end) => {}
            _ => return false,
        }
        let mut p = start;
        while p > 0 && b[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        let mut q = p;
        while q > 0 && b[q - 1].is_ascii_alphabetic() {
            q -= 1;
        }
        let prev = (q < p).then(|| &text[q..p]);
        let word = &text[start..end];
        if !sag_core::dialect::is_typed_keyword(word, prev, next) {
            return false;
        }
        let cased = self.keyword_case.apply(word);
        if cased == word {
            return false;
        }
        let e = Edit { changes: vec![(start..end, cased)], sel: self.sel };
        self.apply(text, &e, now, false)
    }

    /// Whether the caret at `pos` is inside a string, quoted name or comment.
    fn in_literal(&self, pos: usize) -> bool {
        if pos == 0 {
            return false;
        }
        let Some((r, kind)) = self.doc.token_at(pos - 1) else { return false };
        if !matches!(kind, TokenKind::String | TokenKind::Comment | TokenKind::QuotedIdentifier) {
            return false;
        }
        if r.end > pos {
            return true;
        }
        // The token ends at the caret: inside if it is a line comment or still open at the line end.
        let line = self.doc.line_of_byte(pos);
        if r.end != self.doc.line_end(line) {
            return false;
        }
        let t = &self.doc.text[r.clone()];
        if kind == TokenKind::Comment && (t.starts_with("--") || t.starts_with('#') || t.starts_with("//")) {
            return true;
        }
        match self.doc.lines.get(line + 1) {
            Some(next) => next.state_in.is_open(),
            // The last line: open unless the token closes itself.
            None => {
                let close = match t.as_bytes().first() {
                    Some(b'[') => b']',
                    Some(&q) => q,
                    None => return false,
                };
                t.len() < 2 || t.as_bytes()[t.len() - 1] != close
            }
        }
    }

    // --- Keys -------------------------------------------------------------------------------------------

    /// Takes the frame's keyboard events that are ours before the `TextEdit` sees them.
    ///
    /// Our commands act on the text and caret as of the start of the frame, while the `TextEdit` handles
    /// what is left after us. So once an event has been left to the `TextEdit`, a later command (and every
    /// keyboard event after it) is put off to the next frame, to keep the order in which keys were
    /// pressed.
    fn intercept(&mut self, ctx: &Context, text: &mut String, frame: &mut FrameInfo, o: Opts) {
        let mut events = ctx.input_mut(|i| std::mem::take(&mut i.events));
        if !self.stash.is_empty() {
            let mut stashed = std::mem::take(&mut self.stash);
            stashed.append(&mut events);
            events = stashed;
        }
        let mut keep = Vec::with_capacity(events.len());
        let mut passed = false;
        let mut deferring = false;
        let mut swallow_space = false;
        for ev in events {
            if deferring {
                if is_keyboard(&ev) {
                    self.stash.push(ev);
                } else {
                    keep.push(ev);
                }
                continue;
            }
            if swallow_space && matches!(&ev, Event::Text(t) if t == " ") {
                swallow_space = false;
                continue;
            }
            let cmd = self.command_for(&ev, o.read_only);
            let handled = match cmd {
                Some(_) if passed => {
                    deferring = true;
                    self.stash.push(ev);
                    continue;
                }
                Some(cmd) => {
                    if matches!(cmd, Cmd::Complete) {
                        swallow_space = true;
                    }
                    self.perform(cmd, text, frame, o)
                }
                None => false,
            };
            if !handled {
                if let Event::Text(t) = &ev {
                    frame.typed = t.chars().last();
                }
                if let Event::Key { key: Key::Backspace | Key::Delete, pressed: true, .. } = &ev {
                    frame.deleted = true;
                }
                passed |= affects_text_edit(&ev);
                keep.push(ev);
            }
        }
        ctx.input_mut(|i| i.events = keep);
        if !self.stash.is_empty() {
            ctx.request_repaint();
        }
    }

    fn command_for(&self, ev: &Event, read_only: bool) -> Option<Cmd> {
        match ev {
            Event::Key { key, physical_key, pressed: true, modifiers: m, .. } => {
                let is = |want: Key| *key == want || *physical_key == Some(want);
                let popup = self.popup.is_some();
                let has_items = self.popup.as_ref().is_some_and(|p| !p.items.is_empty());
                if m.command {
                    return match () {
                        _ if is(Key::Enter) => Some(if m.shift { Cmd::RunAll } else { Cmd::Run }),
                        _ if is(Key::E) && !m.shift => Some(Cmd::Explain),
                        _ if is(Key::Z) => Some(if m.shift { Cmd::Redo } else { Cmd::Undo }),
                        _ if is(Key::Y) => Some(Cmd::Redo),
                        _ if is(Key::F) => Some(Cmd::Find { replace: m.alt && !read_only }),
                        _ if is(Key::H) && !read_only => Some(Cmd::Find { replace: true }),
                        _ if is(Key::G) && self.find.is_some() => Some(Cmd::FindStep { back: m.shift }),
                        _ if is(Key::Slash) && !read_only => Some(Cmd::Comment),
                        _ if is(Key::I) && !read_only => Some(Cmd::Complete),
                        _ if is(Key::Space) && m.ctrl && !read_only => Some(Cmd::Complete),
                        _ => None,
                    };
                }
                if m.ctrl && is(Key::Space) && !read_only {
                    return Some(Cmd::Complete);
                }
                if *key == Key::F3 && self.find.is_some() {
                    return Some(Cmd::FindStep { back: m.shift });
                }
                if *key == Key::Escape {
                    return if popup {
                        Some(Cmd::PopupClose)
                    } else if self.find.is_some() {
                        Some(Cmd::CloseFind)
                    } else {
                        None
                    };
                }
                if read_only {
                    return None;
                }
                match key {
                    Key::ArrowUp if has_items && !m.any() => Some(Cmd::PopupMove(-1)),
                    Key::ArrowDown if has_items && !m.any() => Some(Cmd::PopupMove(1)),
                    Key::PageUp if has_items => Some(Cmd::PopupMove(-8)),
                    Key::PageDown if has_items => Some(Cmd::PopupMove(8)),
                    Key::Enter if has_items && !m.any() => Some(Cmd::PopupAccept),
                    Key::Enter if !m.ctrl => Some(Cmd::Newline),
                    Key::Tab if m.shift => Some(Cmd::Outdent),
                    Key::Tab if has_items => Some(Cmd::PopupAccept),
                    Key::Tab if !m.any() => Some(Cmd::Indent),
                    Key::Backspace if !m.any() || m.shift_only() => Some(Cmd::Backspace),
                    _ => None,
                }
            }
            Event::Text(t) if !read_only => {
                let mut cs = t.chars();
                match (cs.next(), cs.next()) {
                    (Some(c), None) if "()[]{}'\"".contains(c) => Some(Cmd::Pair(c)),
                    (Some(c), None)
                        if " ,;".contains(c) && self.keyword_case != KeywordCase::AsTyped && self.sel.is_empty() =>
                    {
                        Some(Cmd::Boundary(c))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Carries out a command; `false` leaves the event to the `TextEdit`.
    fn perform(&mut self, cmd: Cmd, text: &mut String, frame: &mut FrameInfo, o: Opts) -> bool {
        let sel = self.sel;
        match cmd {
            Cmd::Run | Cmd::Explain => {
                self.popup = None;
                frame.run = self.run_range().map(|r| match cmd {
                    Cmd::Run => RunRequest::Range(r),
                    _ => RunRequest::Explain(r),
                });
            }
            Cmd::RunAll => {
                self.popup = None;
                frame.run = Some(RunRequest::All);
            }
            Cmd::Undo | Cmd::Redo => {
                if !o.read_only && self.undo_redo(text, matches!(cmd, Cmd::Redo)) {
                    frame.edited = true;
                }
            }
            Cmd::Newline => {
                frame.edited |= self.recase_keyword(text, '\n', o.now);
                let sel = self.sel;
                let e = edit::newline_and_indent(text, sel);
                frame.edited |= self.apply(text, &e, o.now, false);
                self.popup = None;
            }
            Cmd::Indent => {
                if sel.is_empty() {
                    frame.edited |= self.recase_keyword(text, '\t', o.now);
                }
                let sel = self.sel;
                let e = edit::indent(text, sel);
                frame.edited |= self.apply(text, &e, o.now, !sel.is_empty());
            }
            Cmd::Outdent => {
                if let Some(e) = edit::outdent(text, sel) {
                    frame.edited |= self.apply(text, &e, o.now, true);
                }
                self.popup = None;
            }
            Cmd::Comment => {
                let e = edit::toggle_comment(text, sel, o.dialect.line_comment());
                frame.edited |= self.apply(text, &e, o.now, true);
                self.popup = None;
            }
            Cmd::Pair(c) => {
                if c == '(' || c == ')' {
                    frame.edited |= self.recase_keyword(text, c, o.now);
                }
                let sel = self.sel;
                let pending = self.closers.contains(&sel.head);
                let in_literal = self.in_literal(sel.head);
                let Some(e) = edit::type_pair_char(text, sel, c, pending, in_literal) else { return false };
                if e.changes.is_empty() {
                    self.closers.retain(|&p| p != sel.head);
                }
                let pair = e.changes.len() == 1 && e.changes[0].0.is_empty() && e.changes[0].1.chars().count() == 2;
                frame.edited |= self.apply(text, &e, o.now, false);
                if pair {
                    self.closers.push(e.sel.head);
                }
                frame.typed = Some(c);
            }
            Cmd::Backspace => {
                let Some(e) = edit::backspace_pair(text, sel) else { return false };
                frame.edited |= self.apply(text, &e, o.now, false);
                frame.deleted = true;
            }
            Cmd::Complete => frame.complete = true,
            Cmd::Boundary(c) => {
                frame.edited |= self.recase_keyword(text, c, o.now);
                // The `TextEdit` types the character itself.
                return false;
            }
            Cmd::PopupMove(d) => {
                if let Some(p) = &mut self.popup
                    && !p.items.is_empty()
                {
                    let n = p.items.len() as i32;
                    let i = p.selected as i32 + d;
                    p.selected = if d.abs() == 1 { i.rem_euclid(n) } else { i.clamp(0, n - 1) } as usize;
                    p.scroll_to_selected = true;
                }
            }
            Cmd::PopupAccept => {
                frame.edited |= self.accept(text, o.now);
            }
            Cmd::PopupClose => self.popup = None,
            Cmd::Find { replace } => self.open_find(replace),
            Cmd::FindStep { back } => self.find_step(back),
            Cmd::CloseFind => self.find = None,
        }
        true
    }

    // --- Completion ---------------------------------------------------------------------------------------

    /// Replaces the word at the caret with the selected suggestion.
    fn accept(&mut self, text: &mut String, now: f64) -> bool {
        let Some(p) = self.popup.take() else { return false };
        let Some(c) = p.items.get(p.selected) else { return false };
        let cursor = self.sel.head;
        let from = p.from.min(cursor);
        let redis = self.doc.dialect() == Dialect::Redis;
        let end = cursor + text[cursor..].find(|ch: char| !is_word_char(ch, redis)).unwrap_or(text.len() - cursor);
        let insert = match (c.item.kind, self.keyword_case) {
            (CompletionKind::Keyword, KeywordCase::Lower) => c.insert.to_ascii_lowercase(),
            (CompletionKind::Keyword, KeywordCase::Upper) => c.insert.to_ascii_uppercase(),
            _ => c.insert.clone(),
        };
        let e = Edit { changes: vec![(from..end, insert.clone())], sel: Sel::caret(from + insert.len()) };
        self.apply(text, &e, now, true)
    }

    /// Opens, refreshes or closes the popup after the frame's edits.
    fn update_popup(
        &mut self,
        ctx: &Context,
        frame: &FrameInfo,
        enabled: bool,
        source: Option<&dyn CompletionSource>,
        dialect: Dialect,
    ) {
        if !enabled || !self.sel.is_empty() {
            self.popup = None;
            return;
        }
        let explicit = self.popup.as_ref().is_some_and(|p| p.explicit);
        if frame.complete {
            self.refresh_popup(ctx, source, true);
        } else if let Some(c) = frame.typed.filter(|_| frame.edited) {
            let starts = match dialect {
                Dialect::Redis => !c.is_whitespace() && c != '"' && c != '\'',
                _ => c.is_alphanumeric() || c == '_' || c == '$' || c == '.',
            };
            if starts {
                self.refresh_popup(ctx, source, explicit);
            } else {
                self.popup = None;
            }
        } else if self.popup.is_some() {
            let p = self.popup.as_ref().unwrap();
            let word = p.from..self.sel.head;
            if frame.edited || frame.deleted || p.pending || p.loading {
                self.refresh_popup(ctx, source, explicit);
            } else if word.start > word.end
                || self.doc.line_of_byte(word.start) != self.doc.line_of_byte(word.end)
                || self.doc.text[word.clone()].chars().any(|c| !is_word_char(c, dialect == Dialect::Redis))
            {
                self.popup = None;
            }
        }
    }

    fn refresh_popup(&mut self, ctx: &Context, source: Option<&dyn CompletionSource>, explicit: bool) {
        let cursor = self.sel.head;
        let text = &self.doc.text;
        let block = self.doc.block_at(cursor).map(|b| window(text, b, cursor));
        let Some(c) = complete::complete(text, cursor, block, self.doc.dialect(), source, explicit) else {
            self.popup = None;
            return;
        };
        let typed = &text[c.from..cursor];
        let after_dot = text[..c.from].ends_with('.');
        if !explicit && ((typed.is_empty() && !after_dot) || typed.starts_with(|ch: char| ch.is_ascii_digit())) {
            self.popup = None;
            return;
        }
        let mut p = self.popup.take().unwrap_or_else(|| Popup {
            from: c.from,
            items: Vec::new(),
            selected: 0,
            explicit,
            loading: false,
            pending: false,
            requested: HashSet::new(),
            scroll_to_selected: true,
        });
        if p.from != c.from {
            p.selected = 0;
            p.scroll_to_selected = true;
        }
        p.from = c.from;
        p.explicit |= explicit;
        for t in &c.requests {
            if p.requested.insert(t.clone())
                && let Some(s) = source
            {
                s.request_columns(t);
            }
        }
        p.pending = !c.requests.is_empty();
        p.loading = c.loading;
        let prev = p.items.get(p.selected).map(|i| i.item.label.clone());
        p.items = c.items;
        p.selected = prev.and_then(|l| p.items.iter().position(|i| i.item.label == l)).unwrap_or(0);
        if p.items.is_empty() && !p.loading && !p.pending {
            return;
        }
        if !explicit && p.items.len() == 1 && p.items[0].insert == typed {
            return;
        }
        if p.pending || p.loading {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        self.popup = Some(p);
    }

    /// Shows the popup at the start of the word being completed; returns the index of a clicked item.
    fn show_popup(
        &mut self,
        ctx: &Context,
        id: Id,
        style: &EditorStyle,
        origin: Pos2,
        viewport: Rect,
    ) -> Option<usize> {
        let p = self.popup.as_mut()?;
        let anchor = self.doc.cursor_rect(self.doc.byte_to_char(p.from), false)?.translate(origin.to_vec2());
        if !viewport.expand(2.0).intersects(anchor) {
            return None;
        }
        let row_h = style.line_height.max(20.0);
        let rows = p.items.len().clamp(1, 10);
        let pad = 4.0;
        let height = rows as f32 * row_h + 2.0 * pad;
        let detail_font = egui::FontId::new(style.font.size * 0.92, style.font.family.clone());
        let width = ctx.fonts_mut(|f| {
            p.items
                .iter()
                .take(200)
                .map(|c| {
                    let l = f.layout_no_wrap(c.item.label.clone(), style.font.clone(), Color32::WHITE).size().x;
                    let d = c.item.detail.as_ref().map_or(0.0, |d| {
                        f.layout_no_wrap(d.clone(), detail_font.clone(), Color32::WHITE).size().x + 16.0
                    });
                    l + d
                })
                .fold(0.0, f32::max)
        }) + 40.0;
        let width = width.clamp(220.0, 480.0);
        let screen = ctx.content_rect();
        let below = anchor.max.y + 2.0;
        let y = if below + height > screen.bottom() && anchor.min.y - height - 2.0 >= screen.top() {
            anchor.min.y - height - 2.0
        } else {
            below
        };
        // Labels line up with the word being completed.
        let x = (anchor.min.x - pad - POPUP_LABEL_X).min(screen.right() - width - 4.0).max(screen.left());
        let mut clicked = None;
        Area::new(id.with("completion")).order(Order::Foreground).fixed_pos(pos2(x, y)).constrain(true).show(
            ctx,
            |ui| {
                Frame::NONE
                    .fill(style.popup_bg)
                    .stroke(Stroke::new(1.0, style.popup_border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(pad as i8))
                    .show(ui, |ui| {
                        ui.set_width(width - 2.0 * pad);
                        if p.items.is_empty() {
                            let (r, _) = ui.allocate_exact_size(vec2(width - 2.0 * pad, row_h), Sense::hover());
                            ui.painter().text(
                                r.left_center() + vec2(8.0, 0.0),
                                Align2::LEFT_CENTER,
                                "Loading columns…",
                                style.font.clone(),
                                style.popup_detail,
                            );
                            return;
                        }
                        ScrollArea::vertical().max_height(rows as f32 * row_h).auto_shrink([false, true]).show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing = Vec2::ZERO;
                                for (i, c) in p.items.iter().enumerate() {
                                    let (r, resp) =
                                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                                    resp.widget_info(|| {
                                        WidgetInfo::selected(Role::ListItem, true, i == p.selected, &c.item.label)
                                    });
                                    if i == p.selected {
                                        ui.painter().rect_filled(r, CornerRadius::same(3), style.popup_selected);
                                        if p.scroll_to_selected {
                                            ui.scroll_to_rect(r, None);
                                        }
                                    } else if resp.hovered() {
                                        ui.painter().rect_filled(
                                            r,
                                            CornerRadius::same(3),
                                            style.popup_selected.gamma_multiply(0.5),
                                        );
                                    }
                                    let (glyph, color) = kind_glyph(c.item.kind, style);
                                    let gx = r.left() + 12.0;
                                    ui.painter().text(
                                        pos2(gx, r.center().y),
                                        Align2::CENTER_CENTER,
                                        glyph,
                                        detail_font.clone(),
                                        color,
                                    );
                                    ui.painter().text(
                                        pos2(r.left() + POPUP_LABEL_X, r.center().y),
                                        Align2::LEFT_CENTER,
                                        &c.item.label,
                                        style.font.clone(),
                                        style.text,
                                    );
                                    if let Some(d) = &c.item.detail {
                                        ui.painter().text(
                                            pos2(r.right() - 8.0, r.center().y),
                                            Align2::RIGHT_CENTER,
                                            d,
                                            detail_font.clone(),
                                            style.popup_detail,
                                        );
                                    }
                                    if resp.clicked() {
                                        clicked = Some(i);
                                    }
                                }
                            },
                        );
                    });
            },
        );
        p.scroll_to_selected = false;
        clicked
    }

    // --- Find -------------------------------------------------------------------------------------------

    fn open_find(&mut self, replace: bool) {
        let selected = &self.doc.text[self.sel.range()];
        let selected = (!selected.is_empty() && !selected.contains('\n')).then(|| selected.to_string());
        let origin = self.sel.range().start;
        let f = self.find.get_or_insert_with(Find::default);
        if let Some(s) = selected {
            f.query = s;
        }
        f.show_replace |= replace;
        f.focus_query = true;
        f.origin = origin;
        f.key = None;
        self.popup = None;
    }

    fn find_refresh(&mut self) {
        let Some(f) = &mut self.find else { return };
        let key = (self.doc.version, f.query.clone(), f.case_sensitive);
        if f.key.as_ref() != Some(&key) {
            f.matches = find::find_all(&self.doc.text, &f.query, f.case_sensitive);
            f.key = Some(key);
        }
    }

    /// The match that is selected, if one is.
    fn find_current(&self) -> Option<usize> {
        let f = self.find.as_ref()?;
        let r = self.sel.range();
        let i = f.matches.partition_point(|m| m.start < r.start);
        (f.matches.get(i) == Some(&r)).then_some(i)
    }

    fn find_select(&mut self, i: usize) {
        let Some(r) = self.find.as_ref().and_then(|f| f.matches.get(i)).cloned() else { return };
        self.set_sel(Sel::new(r.start, r.end));
        self.scroll_to = Some(r);
    }

    fn find_step(&mut self, back: bool) {
        self.find_refresh();
        let Some(f) = &self.find else { return };
        let r = self.sel.range();
        let i = if back { find::prev_from(&f.matches, r.start) } else { find::next_from(&f.matches, r.start + 1) };
        if let Some(i) = i {
            self.find_select(i);
        }
    }

    fn replace_one(&mut self, text: &mut String, now: f64) -> bool {
        self.find_refresh();
        let Some(i) = self.find_current() else {
            self.find_step(false);
            return false;
        };
        let f = self.find.as_ref().unwrap();
        let (r, rep) = (f.matches[i].clone(), f.replace.clone());
        let e = Edit { changes: vec![(r.clone(), rep.clone())], sel: Sel::caret(r.start + rep.len()) };
        let changed = self.apply(text, &e, now, true);
        self.find_refresh();
        let pos = r.start + rep.len();
        if let Some(i) = self.find.as_ref().and_then(|f| find::next_from(&f.matches, pos)) {
            self.find_select(i);
        }
        changed
    }

    fn replace_all(&mut self, text: &mut String, now: f64) -> bool {
        self.find_refresh();
        let Some(f) = &self.find else { return false };
        let (Some(first), Some(last)) = (f.matches.first(), f.matches.last()) else { return false };
        let (a, b) = (first.start, last.end);
        let mut out = String::with_capacity(b - a);
        let mut pos = a;
        for m in &f.matches {
            out.push_str(&text[pos..m.start]);
            out.push_str(&f.replace);
            pos = m.end;
        }
        out.push_str(&text[pos..b]);
        let caret = a + out.len();
        self.apply(text, &Edit { changes: vec![(a..b, out)], sel: Sel::caret(caret) }, now, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn find_bar(
        &mut self,
        ui: &mut Ui,
        text: &mut String,
        style: &EditorStyle,
        id: Id,
        read_only: bool,
        now: f64,
        frame: &mut FrameInfo,
    ) {
        self.find_refresh();
        let current = self.find_current();
        let Some(f) = &mut self.find else { return };
        let show_replace = f.show_replace && !read_only;
        let row_h = 30.0;
        let height = row_h * if show_replace { 2.0 } else { 1.0 } + 4.0;
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        ui.painter().rect_filled(bar, CornerRadius::ZERO, style.popup_bg);
        ui.painter().hline(bar.x_range(), bar.bottom() - 0.5, Stroke::new(1.0, style.popup_border));
        let mut bar_ui =
            ui.new_child(UiBuilder::new().max_rect(bar.shrink2(vec2(8.0, 2.0))).layout(Layout::top_down(Align::Min)));
        let ui = &mut bar_ui;
        {
            let v = ui.visuals_mut();
            v.override_text_color = Some(style.text);
            v.selection.bg_fill = style.selection;
            v.selection.stroke.color = style.text;
            v.text_cursor.stroke.color = style.cursor;
        }
        ui.spacing_mut().item_spacing.x = 4.0;
        let qid = id.with("find-query");
        let rid = id.with("find-replace");
        #[derive(PartialEq)]
        enum Act {
            Next,
            Prev,
            One,
            All,
            Close,
            Search,
        }
        let mut acts = Vec::new();
        let count = f.matches.len();
        ui.allocate_ui_with_layout(vec2(ui.available_width(), row_h), Layout::left_to_right(Align::Center), |ui| {
            if std::mem::take(&mut f.focus_query) {
                ui.memory_mut(|m| m.request_focus(qid));
                let mut s = TextEditState::load(ui.ctx(), qid).unwrap_or_default();
                let n = f.query.chars().count();
                s.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(n))));
                s.store(ui.ctx(), qid);
            }
            let q = ui.add(find_field(&mut f.query, qid, "Find", style));
            q.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, "Find"));
            if q.changed() {
                acts.push(Act::Search);
            }
            let keys_for = |ui: &Ui, resp: &Response, acts: &mut Vec<Act>, enter: Option<Act>| {
                if resp.has_focus() || resp.lost_focus() {
                    ui.input_mut(|i| {
                        if let Some(a) = enter {
                            if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                                acts.push(Act::Prev);
                            } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                                acts.push(a);
                            }
                        }
                        if i.consume_key(Modifiers::NONE, Key::Escape) {
                            acts.push(Act::Close);
                        }
                        if i.consume_key(Modifiers::COMMAND, Key::G) || i.consume_key(Modifiers::NONE, Key::F3) {
                            acts.push(Act::Next);
                        }
                        if i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::G)
                            || i.consume_key(Modifiers::SHIFT, Key::F3)
                        {
                            acts.push(Act::Prev);
                        }
                    });
                }
            };
            keys_for(ui, &q, &mut acts, Some(Act::Next));
            let case = icon_button(ui, Icon::Case, f.case_sensitive, "Match case", style);
            if case.clicked() {
                f.case_sensitive = !f.case_sensitive;
                acts.push(Act::Search);
            }
            if icon_button(ui, Icon::Up, false, "Previous match", style).clicked() {
                acts.push(Act::Prev);
            }
            if icon_button(ui, Icon::Down, false, "Next match", style).clicked() {
                acts.push(Act::Next);
            }
            let status = match (count, current) {
                (0, _) if f.query.is_empty() => String::new(),
                (0, _) => "No results".to_string(),
                (n, Some(i)) => format!("{} of {}{}", i + 1, n, if n >= find::MAX_MATCHES { "+" } else { "" }),
                (n, None) => format!("{n}{} found", if n >= find::MAX_MATCHES { "+" } else { "" }),
            };
            ui.add_space(4.0);
            ui.label(egui::RichText::new(status).font(style.font.clone()).color(style.popup_detail));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, Icon::Close, false, "Close", style).clicked() {
                    acts.push(Act::Close);
                }
                if !read_only {
                    let r = icon_button(ui, Icon::Replace, f.show_replace, "Toggle replace", style);
                    if r.clicked() {
                        f.show_replace = !f.show_replace;
                    }
                }
            });
        });
        if show_replace {
            ui.allocate_ui_with_layout(vec2(ui.available_width(), row_h), Layout::left_to_right(Align::Center), |ui| {
                let r = ui.add(find_field(&mut f.replace, rid, "Replace", style));
                r.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, "Replace with"));
                keys_for_replace(ui, &r, &mut acts);
                if text_button(ui, "Replace", "Replace", style).clicked() {
                    acts.push(Act::One);
                }
                if text_button(ui, "All", "Replace all", style).clicked() {
                    acts.push(Act::All);
                }
            });
        }
        fn keys_for_replace(ui: &Ui, resp: &Response, acts: &mut Vec<Act>) {
            if resp.has_focus() || resp.lost_focus() {
                ui.input_mut(|i| {
                    if i.consume_key(Modifiers::NONE, Key::Enter) {
                        acts.push(Act::One);
                    }
                    if i.consume_key(Modifiers::NONE, Key::Escape) {
                        acts.push(Act::Close);
                    }
                });
            }
        }

        // Buttons take focus from the fields; give it back so Enter and Escape keep working.
        if !acts.is_empty() && ui.memory(|m| m.focused().is_none()) {
            let back = if acts.iter().any(|a| matches!(a, Act::One | Act::All)) { rid } else { qid };
            ui.memory_mut(|m| m.request_focus(back));
        }
        for a in acts {
            match a {
                Act::Search => {
                    self.find_refresh();
                    let f = self.find.as_ref().unwrap();
                    if let Some(i) = find::next_from(&f.matches, f.origin) {
                        self.find_select(i);
                    }
                }
                Act::Next => self.find_step(false),
                Act::Prev => self.find_step(true),
                Act::One => frame.edited |= self.replace_one(text, now),
                Act::All => frame.edited |= self.replace_all(text, now),
                Act::Close => {
                    self.find = None;
                    ui.memory_mut(|m| m.request_focus(id));
                    return;
                }
            }
        }
    }

    // --- Painting ---------------------------------------------------------------------------------------

    /// Rects (galley coordinates) covering a byte range, one per row.
    fn char_rects(&self, r: Range<usize>) -> Vec<Rect> {
        let (a, b) = (self.doc.byte_to_char(r.start), self.doc.byte_to_char(r.end));
        if a == b {
            return self.doc.cursor_rect(a, false).into_iter().collect();
        }
        self.doc.range_rects(a..b)
    }

    /// The byte range the error marker underlines: the token at the position, else the word or char.
    fn error_range(&self, char_pos: usize) -> Range<usize> {
        let b = self.doc.char_to_byte(char_pos.min(self.doc.char_len()));
        let text = &self.doc.text;
        if let Some((r, _)) = self.doc.token_at(b).filter(|(r, _)| r.start <= b && b < r.end) {
            return r;
        }
        let end = b + text[b..].find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(text.len() - b);
        if end > b {
            return b..end;
        }
        match text[b..].chars().next() {
            Some(c) if c != '\n' => b..b + c.len_utf8(),
            _ => {
                // At a line end: the character before.
                let prev = text[..b].chars().next_back().filter(|&c| c != '\n');
                prev.map_or(b..b, |c| b - c.len_utf8()..b)
            }
        }
    }

    fn error_hover<'m>(&self, ui: &Ui, d: &Decorations, error: Option<(usize, &'m str)>) -> Option<(Rect, &'m str)> {
        let (pos, message) = error?;
        let hover = ui.input(|i| i.pointer.hover_pos())?;
        if !ui.clip_rect().contains(hover) {
            return None;
        }
        let rects = self.char_rects(self.error_range(pos));
        rects
            .into_iter()
            .map(|r| r.translate(d.origin.to_vec2()).expand2(vec2(1.0, 2.0)))
            .find(|r| r.contains(hover))
            .map(|r| (r, message))
    }

    /// Shapes under the text (current line, run block, find matches) and over it (gutter, error marker,
    /// placeholder).
    fn paint_decorations(
        &self,
        ui: &Ui,
        style: &EditorStyle,
        d: &Decorations,
        error: Option<(usize, &str)>,
        placeholder: Option<&str>,
    ) -> (Vec<Shape>, Vec<Shape>) {
        let mut under = Vec::new();
        let mut over = Vec::new();
        let Some(galley) = self.doc.laid_out() else { return (under, over) };
        let clip = ui.clip_rect();
        let o = d.origin.to_vec2();
        let (y0, y1) = (clip.top() - o.y, clip.bottom() - o.y);
        let rows = &galley.rows;
        if rows.is_empty() {
            return (under, over);
        }
        let first_row = rows.partition_point(|r| r.max_y() < y0).min(rows.len() - 1);
        let last_row = rows.partition_point(|r| r.min_y() <= y1).saturating_sub(1).max(first_row);
        let first_line = self.doc.line_of_row(first_row);
        let last_line = self.doc.line_of_row(last_row);
        let (left, right) = (d.full.left(), d.full.right());
        let line_band = |a: usize, b: usize| -> Option<Rect> {
            let ra = self.doc.line_rows(a);
            let rb = self.doc.line_rows(b);
            let top = rows.get(ra.start)?.min_y();
            let bottom = rows.get(rb.end.saturating_sub(1).max(rb.start))?.max_y();
            Some(Rect::from_x_y_ranges(left..=right, top + o.y..=bottom + o.y))
        };
        let cursor_line = self.doc.line_of_byte(self.sel.head);
        let active = d.focused && !d.read_only;

        // The block Cmd/Ctrl+Enter would run, and the current line.
        if active {
            if let Some(run) = self.run_range() {
                let (a, b) = (self.doc.line_of_byte(run.start), self.doc.line_of_byte(run.end));
                if let Some(band) = line_band(a, b) {
                    under.push(Shape::rect_filled(band, CornerRadius::ZERO, style.block_highlight));
                    let bar = Rect::from_x_y_ranges(
                        d.origin.x - 5.0..=d.origin.x - 3.0,
                        band.top() + 2.0..=band.bottom() - 2.0,
                    );
                    over.push(Shape::rect_filled(bar, CornerRadius::same(1), style.block_marker));
                }
            }
            if self.sel.is_empty()
                && let Some(band) = line_band(cursor_line, cursor_line)
            {
                under.push(Shape::rect_filled(band, CornerRadius::ZERO, style.current_line));
            }
        }

        // Find matches in view.
        if let Some(f) = &self.find {
            let vis = self.doc.lines[first_line].start..self.doc.line_end(last_line);
            let start = f.matches.partition_point(|m| m.end < vis.start);
            let current = self.find_current();
            for (i, m) in f.matches.iter().enumerate().skip(start) {
                if m.start > vis.end {
                    break;
                }
                let color = if Some(i) == current { style.search_match_current } else { style.search_match };
                for r in self.char_rects(m.clone()) {
                    under.push(Shape::rect_filled(r.translate(o), CornerRadius::same(2), color));
                }
            }
        }

        // Line numbers, right-aligned in the gutter.
        let number_x = d.origin.x - 12.0;
        for i in first_line..=last_line {
            let Some(row) = rows.get(self.doc.line_rows(i).start) else { continue };
            let y = row.min_y() + o.y;
            let h = row.height();
            let color = if i == cursor_line && active { style.line_number_active } else { style.line_number };
            ui.fonts_mut(|f| {
                let g = f.layout_no_wrap((i + 1).to_string(), style.font.clone(), color);
                let pos = pos2(number_x - g.size().x, y + (h - g.size().y) / 2.0);
                over.push(Shape::galley(pos, g, color));
            });
        }
        let _ = d.gutter;

        // The error marker: a wavy underline.
        if let Some((pos, _)) = error {
            for r in self.char_rects(self.error_range(pos)) {
                let r = r.translate(o);
                let x1 = r.right().max(r.left() + 4.0);
                let base = r.bottom() - 2.0;
                let mut pts = Vec::new();
                let mut x = r.left();
                let mut up = true;
                while x < x1 {
                    pts.push(pos2(x, if up { base - 1.5 } else { base + 0.5 }));
                    x += 2.0;
                    up = !up;
                }
                pts.push(pos2(x1, if up { base - 1.5 } else { base + 0.5 }));
                over.push(Shape::line(pts, Stroke::new(1.2, style.error_underline)));
            }
        }

        if self.doc.text.is_empty()
            && let Some(p) = placeholder
        {
            ui.fonts_mut(|f| {
                let g = f.layout_no_wrap(p.to_string(), style.font.clone(), style.comment);
                let row_h = rows[0].height();
                over.push(Shape::galley(d.origin + vec2(0.0, (row_h - g.size().y) / 2.0), g, style.comment));
            });
        }
        (under, over)
    }
}

struct Decorations {
    /// Screen position of the galley's origin.
    origin: Pos2,
    gutter: f32,
    /// The scrolled content rect (for full-width bands).
    full: Rect,
    focused: bool,
    read_only: bool,
}

struct TextEditOpts<'s> {
    id: Id,
    gutter: f32,
    min_height: f32,
    escape: bool,
    style: &'s EditorStyle,
}

fn show_text_edit(
    ui: &mut Ui,
    buf: &mut dyn TextBuffer,
    layouter: &mut dyn FnMut(&Ui, &dyn TextBuffer, f32) -> Arc<Galley>,
    o: TextEditOpts,
) -> egui::text_edit::TextEditOutput {
    let style = o.style;
    let v = ui.visuals_mut();
    v.selection.bg_fill = style.selection;
    // egui recolours selected glyphs; keep them readable.
    v.selection.stroke.color = style.text;
    v.text_cursor.stroke.color = style.cursor;
    let margin = Margin { left: o.gutter.round().clamp(0.0, 127.0) as i8, right: 10, top: 6, bottom: 6 };
    TextEdit::multiline(buf)
        .id(o.id)
        .font(style.font.clone())
        .text_color(style.text)
        .frame(Frame::NONE.inner_margin(margin))
        .desired_width(f32::INFINITY)
        .min_size(vec2(0.0, o.min_height))
        .layouter(layouter)
        .return_key(None)
        .event_filter(EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: o.escape })
        .show(ui)
}

/// Width of the gutter (line numbers and the run-block marker), in points.
fn gutter_width(ctx: &Context, style: &EditorStyle, lines: usize) -> f32 {
    let digits = lines.max(1).ilog10() as f32 + 1.0;
    let w = ctx.fonts_mut(|f| f.glyph_width(&style.font, '0'));
    (digits.max(2.0) * w + 24.0).ceil()
}

fn push_text_edit_cursor(ctx: &Context, id: Id, doc: &Document, sel: Sel) {
    let mut s = TextEditState::load(ctx, id).unwrap_or_default();
    let range = CCursorRange {
        primary: CCursor::new(doc.byte_to_char(sel.head)),
        secondary: CCursor::new(doc.byte_to_char(sel.anchor)),
        h_pos: None,
    };
    s.cursor.set_char_range(Some(range));
    s.store(ctx, id);
}

fn clamp_sel(text: &str, s: Sel) -> Sel {
    let c = |p: usize| crate::text::floor_boundary(text, p.min(text.len()));
    Sel::new(c(s.anchor), c(s.head))
}

fn map_offset(p: usize, at: usize, removed: usize, inserted: usize) -> usize {
    if p < at {
        p
    } else if p >= at + removed {
        p - removed + inserted
    } else {
        at + inserted
    }
}

/// Keeps the text completion reads to a window around the caret in a huge block.
fn window(text: &str, b: Range<usize>, cursor: usize) -> Range<usize> {
    const HALF: usize = 32 * 1024;
    if b.len() <= 2 * HALF {
        return b;
    }
    let mut lo = crate::text::floor_boundary(text, cursor.saturating_sub(HALF).max(b.start));
    if lo > b.start {
        lo = text[lo..cursor].find('\n').map_or(lo, |p| lo + p + 1);
    }
    let mut hi = crate::text::floor_boundary(text, (cursor + HALF).min(b.end));
    hi = text[hi..b.end].find('\n').map_or(b.end, |p| hi + p);
    lo..hi.max(cursor)
}

fn is_word_char(c: char, redis: bool) -> bool {
    if redis { !c.is_whitespace() && c != '"' && c != '\'' } else { c.is_alphanumeric() || c == '_' || c == '$' }
}

fn is_keyboard(ev: &Event) -> bool {
    matches!(ev, Event::Key { .. } | Event::Text(_) | Event::Paste(_) | Event::Copy | Event::Cut | Event::Ime(_))
}

/// Whether the `TextEdit` would act on the event (move the caret or change the text).
fn affects_text_edit(ev: &Event) -> bool {
    match ev {
        Event::Text(_) | Event::Paste(_) | Event::Cut | Event::Ime(_) => true,
        Event::Key { key, pressed: true, modifiers: m, .. } => {
            m.command
                || m.ctrl
                || m.mac_cmd
                || matches!(
                    key,
                    Key::ArrowLeft
                        | Key::ArrowRight
                        | Key::ArrowUp
                        | Key::ArrowDown
                        | Key::Home
                        | Key::End
                        | Key::PageUp
                        | Key::PageDown
                        | Key::Backspace
                        | Key::Delete
                        | Key::Tab
                        | Key::Enter
                )
        }
        _ => false,
    }
}

fn kind_glyph(kind: CompletionKind, style: &EditorStyle) -> (&'static str, Color32) {
    match kind {
        CompletionKind::Keyword => ("k", style.keyword),
        CompletionKind::Schema => ("s", style.operator),
        CompletionKind::Table => ("t", style.function),
        CompletionKind::View => ("v", style.function),
        CompletionKind::Column => ("c", style.string),
        CompletionKind::Function => ("f", style.variable),
        CompletionKind::Snippet => ("›", style.comment),
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Case,
    Up,
    Down,
    Close,
    Replace,
}

fn icon_button(ui: &mut Ui, icon: Icon, on: bool, label: &str, style: &EditorStyle) -> Response {
    let (r, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, on, label));
    let resp = resp.on_hover_text(label);
    let p = ui.painter();
    if on {
        p.rect_filled(r, CornerRadius::same(4), style.popup_selected);
    } else if resp.hovered() {
        p.rect_filled(r, CornerRadius::same(4), style.popup_selected.gamma_multiply(0.6));
    }
    let color = if on || resp.hovered() { style.text } else { style.popup_detail };
    let s = Stroke::new(1.4, color);
    let c = r.center();
    match icon {
        Icon::Case => {
            p.text(c, Align2::CENTER_CENTER, "Aa", egui::FontId::proportional(12.0), color);
        }
        Icon::Up => {
            p.line(vec![c + vec2(-4.0, 2.0), c + vec2(0.0, -2.0), c + vec2(4.0, 2.0)], s);
        }
        Icon::Down => {
            p.line(vec![c + vec2(-4.0, -2.0), c + vec2(0.0, 2.0), c + vec2(4.0, -2.0)], s);
        }
        Icon::Close => {
            p.line_segment([c + vec2(-4.0, -4.0), c + vec2(4.0, 4.0)], s);
            p.line_segment([c + vec2(-4.0, 4.0), c + vec2(4.0, -4.0)], s);
        }
        Icon::Replace => {
            // Two stacked chevrons pointing right-down: "and replace".
            p.line(vec![c + vec2(-4.0, -4.0), c + vec2(-4.0, 1.0), c + vec2(3.0, 1.0)], s);
            p.line(vec![c + vec2(0.5, -2.0), c + vec2(3.5, 1.0), c + vec2(0.5, 4.0)], s);
        }
    }
    resp
}

fn find_field<'b>(buf: &'b mut String, id: Id, hint: &'static str, style: &EditorStyle) -> TextEdit<'b> {
    TextEdit::singleline(buf)
        .id(id)
        .font(style.font.clone())
        .text_color(style.text)
        .background_color(style.bg)
        .hint_text(hint)
        .desired_width(220.0)
        .margin(Margin::symmetric(6, 4))
        .return_key(None)
}

fn text_button(ui: &mut Ui, text: &str, label: &str, style: &EditorStyle) -> Response {
    let font = egui::FontId::proportional(12.0);
    let g = ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font, style.text));
    let size = vec2(g.size().x + 16.0, 24.0);
    let (r, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    let fill = if resp.hovered() { style.popup_selected } else { style.popup_selected.gamma_multiply(0.6) };
    ui.painter().rect_filled(r, CornerRadius::same(4), fill);
    ui.painter().galley(r.center() - g.size() / 2.0, g, style.text);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_map_through_changes() {
        assert_eq!(map_offset(3, 5, 2, 4), 3);
        assert_eq!(map_offset(8, 5, 2, 4), 10);
        assert_eq!(map_offset(6, 5, 2, 4), 9);
    }

    #[test]
    fn completion_window_stays_on_lines() {
        let line = "select 1 from t where x = 1\n";
        let text = line.repeat(10_000);
        let cursor = text.len() / 2 + 3;
        let w = window(&text, 0..text.len(), cursor);
        assert!(w.start <= cursor && cursor <= w.end);
        assert!(w.len() < 80 * 1024);
        assert!(w.start == 0 || text.as_bytes()[w.start - 1] == b'\n');
        assert!(w.end == text.len() || text.as_bytes()[w.end] == b'\n');
    }

    #[test]
    fn literal_detection() {
        let mut st = EditorState::fresh();
        st.doc = Document::new("select 'ab', \"q\" -- c\nx 'open", Dialect::Postgres);
        let t = st.doc.text.clone();
        assert!(st.in_literal(t.find("ab").unwrap() + 1));
        assert!(!st.in_literal(t.find("',").unwrap() + 1));
        assert!(st.in_literal(t.find("c\n").unwrap() + 1));
        assert!(st.in_literal(t.len()));
        assert!(!st.in_literal(2));
    }
}
