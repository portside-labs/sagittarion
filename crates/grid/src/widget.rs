//! The grid widget: layout, pointer and keyboard handling, the in-place editor.

use std::hash::{Hash, Hasher};
use std::ops::Range;

use egui::{
    Align2, CursorIcon, Event, EventFilter, Frame, Id, Key, Margin, Modifiers, Pos2, Rect, Response, Sense, TextEdit,
    Ui, UiBuilder, pos2, vec2,
};

use crate::measure::{fit_column, row_number_width, size_columns};
use crate::paint;
use crate::scroll::{RowScroll, Thumb, reveal_x};
use crate::selection::CellPos;
use crate::state::{Drag, GridState, Reveal};
use crate::style::GridStyle;
use crate::text::selection_to_tsv;
use crate::{COPY_CELL_LIMIT, GridEvent, GridModel, GridOutput, MenuTarget, RowState, SET_NULL_LIMIT};

/// Half the width of the zone around a column's right edge that resizes it.
const EDGE_GRAB: f32 = 3.5;
/// Delay before a held scrollbar track starts repeating, and the repeat interval.
const TRACK_DELAY: f64 = 0.35;
const TRACK_REPEAT: f64 = 0.05;

/// The result grid. Build one per frame with [`Grid::new`] and call [`Grid::show`].
pub struct Grid<'a> {
    model: &'a dyn GridModel,
    state: &'a mut GridState,
    style: &'a GridStyle,
    editable: bool,
    sort: Option<(usize, bool)>,
    salt: u64,
    empty_text: &'a str,
}

impl<'a> Grid<'a> {
    pub fn new(model: &'a dyn GridModel, state: &'a mut GridState, style: &'a GridStyle) -> Self {
        Self { model, state, style, editable: false, sort: None, salt: 0, empty_text: "No rows" }
    }

    /// Allow editing cells in place (double-click, Enter, F2 or typing), setting NULL
    /// (Cmd/Ctrl+Backspace) and deleting whole rows (Delete).
    pub fn editable(mut self, yes: bool) -> Self {
        self.editable = yes;
        self
    }

    /// Show a sort arrow on this column, pointing down when `descending`.
    pub fn sort_indicator(mut self, col: Option<(usize, bool)>) -> Self {
        self.sort = col;
        self
    }

    /// Distinguishes grids shown in the same `Ui` (focus and popups are keyed by it).
    pub fn id_salt(mut self, id: impl Hash) -> Self {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        id.hash(&mut h);
        self.salt = h.finish();
        self
    }

    /// Text shown when the result has columns but no rows (default "No rows").
    pub fn empty_text(mut self, text: &'a str) -> Self {
        self.empty_text = text;
        self
    }

    /// Shows the grid in all the space `ui` has left. `context_menu` fills the menu opened by a
    /// right-click on a cell, a header or a row number (the selection has already moved there).
    pub fn show(self, ui: &mut Ui, mut context_menu: impl FnMut(&mut Ui, &MenuTarget)) -> GridOutput {
        let id = ui.make_persistent_id(("sag_grid", self.salt));
        let avail = ui.available_rect_before_wrap();
        let rect = Rect::from_min_size(avail.min, avail.size().max(vec2(40.0, 40.0)));
        let response = ui.interact(rect, id, Sense::click_and_drag());
        ui.advance_cursor_after_rect(rect);

        let mut run = Run::new(self, ui, id, rect);
        let geo = run.layout(rect);
        let geo = run.apply_reveal(geo, rect);

        let selection_before = run.state.selection.clone();
        let mut hover = Hover::default();
        let geo = if ui.is_enabled() { run.input(ui, &response, geo, rect, &mut hover) } else { geo };

        let focused = response.has_focus() || run.state.edit.as_ref().is_some_and(|e| e.focused);
        paint::paint(ui, &mut run, &geo, &hover, focused);
        run.editor(ui, &geo);

        if run.state.selection != selection_before {
            run.events.push(GridEvent::SelectionChanged);
        }

        // Context menu, on whatever the last right-click was on.
        if let Some(target) = run.state.menu_target {
            egui::Popup::context_menu(&response).show(|ui| context_menu(ui, &target));
        }

        // The header's tooltip, under the header hovered (anchored to the whole grid, it would sit at
        // the grid's left edge).
        if let Some(col) = hover.header
            && run.state.drag.is_none()
            && hover.edge.is_none()
        {
            let h = run.model.column(col);
            let cell = Rect::from_x_y_ranges(
                geo.col_left(&run.col_x, col)..=geo.col_left(&run.col_x, col + 1),
                geo.header.y_range(),
            )
            .intersect(geo.header);
            let mut tip = egui::Tooltip::for_enabled(&response);
            tip.popup = tip.popup.anchor(cell);
            tip.show(|ui| {
                ui.strong(h.name);
                if !h.type_name.is_empty() {
                    ui.label(h.type_name);
                }
            });
        }

        let events = run.finish(geo);
        GridOutput { response, events }
    }
}

/// What the pointer is over, for painting.
#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Hover {
    pub row: Option<u64>,
    pub header: Option<usize>,
    pub edge: Option<usize>,
    pub vbar: bool,
    pub hbar: bool,
}

/// Where things are this frame.
#[derive(Clone, Debug)]
pub(crate) struct Geo {
    pub rect: Rect,
    pub corner: Rect,
    pub header: Rect,
    pub rownums: Rect,
    pub body: Rect,
    pub vbar: Option<Rect>,
    pub hbar: Option<Rect>,
    pub row_h: f32,
    pub rows: u64,
    pub cols: usize,
    pub scroll: RowScroll,
    pub scroll_x: f64,
    pub content_w: f64,
    pub content_h: f64,
    pub vis_rows: Range<u64>,
    pub vis_cols: Range<usize>,
    pub ppp: f32,
    pub min_thumb: f32,
}

/// What a point of the grid is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hit {
    Cell(u64, usize),
    RowNumber(u64),
    Header(usize),
    /// The right edge of a column's header: drag to resize.
    Edge(usize),
    Corner,
    VBar,
    HBar,
    /// Inside the grid, on nothing (past the last row or column).
    Blank,
    Outside,
}

impl Geo {
    /// Rounds to the physical pixel grid, so lines stay crisp while scrolling smoothly.
    pub fn snap(&self, v: f32) -> f32 {
        (v * self.ppp).round() / self.ppp
    }

    /// Top of a row on screen (rows above the view give positions above it).
    pub fn row_top(&self, row: u64) -> f32 {
        let d = row as i128 - self.scroll.row as i128;
        self.snap(self.body.top() - self.scroll.offset + (d as f64 * self.row_h as f64) as f32)
    }

    /// Left edge of a column on screen; `col == cols` gives the right edge of the last column.
    pub fn col_left(&self, col_x: &[f64], col: usize) -> f32 {
        self.snap(self.body.left() + (col_x[col] - self.scroll_x) as f32)
    }

    pub fn cell_rect(&self, col_x: &[f64], row: u64, col: usize) -> Rect {
        let top = self.row_top(row);
        Rect::from_min_max(pos2(self.col_left(col_x, col), top), pos2(self.col_left(col_x, col + 1), top + self.row_h))
    }

    /// Bottom of the last row, or of the view if the rows go on past it.
    pub fn rows_bottom(&self) -> f32 {
        if self.rows == 0 {
            return self.body.top();
        }
        if self.vis_rows.end < self.rows { self.body.bottom() } else { self.row_top(self.rows).min(self.body.bottom()) }
    }

    /// Right edge of the last column, or of the view.
    pub fn cols_right(&self, col_x: &[f64]) -> f32 {
        self.col_left(col_x, self.cols).min(self.body.right())
    }

    /// The row at `y`, if `y` is over a row in the body.
    pub fn row_at(&self, y: f32) -> Option<u64> {
        if y < self.body.top() || y >= self.body.bottom() {
            return None;
        }
        let rel = ((y - self.body.top() + self.scroll.offset) / self.row_h).floor().max(0.0) as u64;
        let row = self.scroll.row.saturating_add(rel);
        (row < self.rows).then_some(row)
    }

    /// The row nearest `y`, for drags that leave the body.
    pub fn row_at_clamped(&self, y: f32) -> Option<u64> {
        if self.rows == 0 {
            return None;
        }
        let y = y.clamp(self.body.top(), self.body.bottom() - 1.0);
        let rel = ((y - self.body.top() + self.scroll.offset) / self.row_h).floor().max(0.0) as u64;
        Some(self.scroll.row.saturating_add(rel).min(self.rows - 1))
    }

    /// The column at `x`, if `x` is over a column.
    pub fn col_at(&self, col_x: &[f64], x: f32) -> Option<usize> {
        let cx = self.scroll_x + (x - self.body.left()) as f64;
        if cx < 0.0 || cx >= self.content_w || x < self.body.left() || x >= self.body.right() {
            return None;
        }
        Some(col_x[1..].partition_point(|&r| r <= cx).min(self.cols - 1))
    }

    pub fn col_at_clamped(&self, col_x: &[f64], x: f32) -> Option<usize> {
        if self.cols == 0 {
            return None;
        }
        let x = x.clamp(self.body.left(), self.body.right() - 1.0);
        let cx = (self.scroll_x + (x - self.body.left()) as f64).clamp(0.0, self.content_w - 0.5);
        Some(col_x[1..].partition_point(|&r| r <= cx).min(self.cols - 1))
    }

    pub fn hit(&self, col_x: &[f64], pos: Pos2) -> Hit {
        if !self.rect.contains(pos) {
            return Hit::Outside;
        }
        if self.vbar.is_some_and(|r| r.contains(pos)) {
            return Hit::VBar;
        }
        if self.hbar.is_some_and(|r| r.contains(pos)) {
            return Hit::HBar;
        }
        if self.corner.contains(pos) {
            return Hit::Corner;
        }
        if self.header.contains(pos) {
            // The nearest column edge within reach resizes.
            let mut best: Option<(f32, usize)> = None;
            for c in self.vis_cols.clone() {
                let edge = self.col_left(col_x, c + 1);
                let d = (pos.x - edge).abs();
                if d <= EDGE_GRAB && edge > self.header.left() + 2.0 && best.is_none_or(|(bd, _)| d < bd) {
                    best = Some((d, c));
                }
            }
            if let Some((_, c)) = best {
                return Hit::Edge(c);
            }
            return match self.col_at(col_x, pos.x) {
                Some(c) => Hit::Header(c),
                None => Hit::Blank,
            };
        }
        if self.rownums.contains(pos) {
            return match self.row_at(pos.y) {
                Some(r) => Hit::RowNumber(r),
                None => Hit::Blank,
            };
        }
        if self.body.contains(pos) {
            return match (self.row_at(pos.y), self.col_at(col_x, pos.x)) {
                (Some(r), Some(c)) => Hit::Cell(r, c),
                _ => Hit::Blank,
            };
        }
        Hit::Blank
    }

    /// Rows that fit wholly in the view.
    pub fn page_rows(&self) -> u64 {
        ((self.body.height() / self.row_h).floor() as u64).max(1)
    }

    pub fn max_scroll(&self) -> RowScroll {
        RowScroll::max_for(self.rows, self.row_h, self.body.height())
    }

    pub fn max_scroll_x(&self) -> f64 {
        (self.content_w - self.body.width() as f64).max(0.0)
    }

    pub fn vthumb(&self) -> Option<(Rect, Thumb)> {
        let track = self.vbar?.shrink2(vec2(0.0, 2.0));
        let offset = self.scroll.to_px(self.row_h);
        Thumb::new(track.height(), self.body.height() as f64, self.content_h, offset, self.min_thumb)
            .map(|t| (track, t))
    }

    pub fn hthumb(&self) -> Option<(Rect, Thumb)> {
        let track = self.hbar?.shrink2(vec2(2.0, 0.0));
        Thumb::new(track.width(), self.body.width() as f64, self.content_w, self.scroll_x, self.min_thumb)
            .map(|t| (track, t))
    }
}

/// One frame of the grid: the inputs, the state, and what happened.
pub(crate) struct Run<'a> {
    pub model: &'a dyn GridModel,
    pub state: &'a mut GridState,
    pub style: &'a GridStyle,
    pub editable: bool,
    pub sort: Option<(usize, bool)>,
    pub id: Id,
    pub empty_text: &'a str,
    pub col_x: Vec<f64>,
    pub events: Vec<GridEvent>,
    pub rows: u64,
    pub cols: usize,
    pub ppp: f32,
    /// Width of a digit in the row-number font.
    pub digit_w: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Move {
    Stay,
    Down,
    Right,
    Left,
}

impl<'a> Run<'a> {
    fn new(grid: Grid<'a>, ui: &Ui, id: Id, rect: Rect) -> Self {
        let Grid { model, state, style, editable, sort, empty_text, .. } = grid;
        let rows = model.row_count();
        let cols = model.column_count();
        state.selection.set_column_count(cols);
        state.selection.clamp(rows, cols);
        if state.edit.as_ref().is_some_and(|e| e.row >= rows || e.col >= cols) {
            state.edit = None;
        }
        // A release this frame ends the drag in `input`; one missed (the grid was not shown) ends it here.
        if state.drag.is_some() && !ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released()) {
            state.drag = None;
        }

        // Size new columns from their header and a sample of rows.
        let first = state.scroll.row.min(rows);
        let visible = first..(first + (rect.height() / style.row_height).ceil() as u64 + 1).min(rows);
        size_columns(ui.ctx(), model, state, style, visible);

        let mut col_x = std::mem::take(&mut state.scratch.col_x);
        col_x.clear();
        col_x.push(0.0);
        let mut x = 0.0;
        for &w in &state.widths {
            x += w as f64;
            col_x.push(x);
        }
        let digit_w = ui.ctx().fonts_mut(|f| f.glyph_width(&style.row_number_font, '0'));
        Self {
            model,
            state,
            style,
            editable,
            sort,
            id,
            empty_text,
            col_x,
            events: Vec::new(),
            rows,
            cols,
            ppp: ui.ctx().pixels_per_point(),
            digit_w,
        }
    }

    fn finish(self, geo: Geo) -> Vec<GridEvent> {
        self.state.scratch.col_x = self.col_x;
        self.state.last_geo = Some(geo);
        self.events
    }

    fn recompute_col_x(&mut self) {
        self.col_x.clear();
        self.col_x.push(0.0);
        let mut x = 0.0;
        for &w in &self.state.widths {
            x += w as f64;
            self.col_x.push(x);
        }
    }

    /// Lays out the grid in `rect` and clamps the scroll position to the content.
    pub fn layout(&mut self, rect: Rect) -> Geo {
        let style = self.style;
        let row_h = style.row_height;
        let header_h = style.header_height.min(rect.height());
        let rownum_w = row_number_width(self.digit_w, style, self.rows).min(rect.width() * 0.5);
        let content_w = *self.col_x.last().unwrap_or(&0.0);
        let content_h = self.rows as f64 * row_h as f64;
        let sb = style.scrollbar_width;
        let avail_w = (rect.width() - rownum_w) as f64;
        let avail_h = (rect.height() - header_h) as f64;
        let mut need_v = content_h > avail_h;
        let need_h = content_w > avail_w - if need_v { sb as f64 } else { 0.0 };
        if need_h && !need_v {
            need_v = content_h > avail_h - sb as f64;
        }
        let right = rect.right() - if need_v { sb } else { 0.0 };
        let bottom = rect.bottom() - if need_h { sb } else { 0.0 };
        let left = rect.left() + rownum_w;
        let top = rect.top() + header_h;
        let body = Rect::from_min_max(pos2(left, top), pos2(right.max(left), bottom.max(top)));

        let max = RowScroll::max_for(self.rows, row_h, body.height());
        self.state.scroll = self.state.scroll.min(max);
        let max_x = (content_w - body.width() as f64).max(0.0);
        self.state.scroll_x = self.state.scroll_x.clamp(0.0, max_x);
        let scroll = self.state.scroll;
        let scroll_x = self.state.scroll_x;

        let n = ((body.height() + scroll.offset) / row_h).ceil() as u64;
        let vis_rows = scroll.row.min(self.rows)..scroll.row.saturating_add(n).min(self.rows);
        let first_col = self.col_x[1..].partition_point(|&r| r <= scroll_x);
        let last_col = self.col_x[..self.cols].partition_point(|&l| l < scroll_x + body.width() as f64);
        let vis_cols = first_col.min(self.cols)..last_col.max(first_col).min(self.cols);
        self.state.page_rows = ((body.height() / row_h).floor() as u64).max(1);

        Geo {
            rect,
            corner: Rect::from_min_max(rect.min, pos2(left, top)),
            header: Rect::from_min_max(pos2(left, rect.top()), pos2(right, top)),
            rownums: Rect::from_min_max(pos2(rect.left(), top), pos2(left, bottom)),
            body,
            vbar: need_v.then(|| Rect::from_min_max(pos2(right, top), pos2(rect.right(), bottom))),
            hbar: need_h.then(|| Rect::from_min_max(pos2(left, bottom), pos2(right, rect.bottom()))),
            row_h,
            rows: self.rows,
            cols: self.cols,
            scroll,
            scroll_x,
            content_w,
            content_h,
            vis_rows,
            vis_cols,
            ppp: self.ppp,
            min_thumb: style.scrollbar_min_thumb,
        }
    }

    /// Scrolls a pending row/column into view.
    fn apply_reveal(&mut self, geo: Geo, rect: Rect) -> Geo {
        let Some(Reveal { row, col }) = self.state.reveal.take() else {
            return geo;
        };
        if let Some(row) = row.filter(|&r| r < self.rows)
            && let Some(s) = self.state.scroll.revealing(row, geo.row_h, geo.body.height())
        {
            self.state.scroll = s;
        }
        if let Some(col) = col.filter(|&c| c < self.cols) {
            self.state.scroll_x =
                reveal_x(self.state.scroll_x, self.col_x[col], self.col_x[col + 1], geo.body.width() as f64);
        }
        self.layout(rect)
    }

    fn can_edit(&self, row: u64, col: usize) -> bool {
        self.editable
            && row < self.rows
            && col < self.cols
            && self.model.row_state(row) != RowState::Deleted
            && self.model.can_edit(row, col)
    }

    /// Opens the in-place editor on a cell, or (read-only cells, and values too big or with line
    /// breaks for a one-line editor) asks the app to inspect it. Returns whether the editor opened.
    fn edit_or_activate(&mut self, row: u64, col: usize) -> bool {
        if self.can_edit(row, col) {
            let text = self.model.edit_text(row, col);
            if text.len() <= crate::INLINE_EDIT_LIMIT && !text.contains(['\n', '\r']) {
                self.state.start_edit(row, col, text);
                return true;
            }
        }
        self.events.push(GridEvent::Activate { row, col });
        false
    }

    fn reveal(&mut self, row: u64, col: usize) {
        self.state.reveal = Some(Reveal { row: Some(row), col: Some(col) });
    }

    // ------------------------------------------------------------------------------------------
    // Input
    // ------------------------------------------------------------------------------------------

    fn input(&mut self, ui: &mut Ui, response: &Response, mut geo: Geo, rect: Rect, hover: &mut Hover) -> Geo {
        let (pressed, down, pos, hover_pos, mods, time, dt) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.interact_pos(),
                i.pointer.hover_pos(),
                i.modifiers,
                i.time,
                i.stable_dt.clamp(1.0 / 240.0, 0.1),
            )
        });

        // A press on the grid.
        if pressed
            && response.hovered()
            && let Some(pos) = pos
        {
            self.on_press(ui, response, &geo, pos, mods, time);
            geo = self.layout(rect);
        }

        // Dragging, or let go.
        if let Some(drag) = self.state.drag {
            if down {
                if let Some(pos) = pos {
                    self.on_drag(ui, &geo, drag, pos, time, dt);
                    geo = self.layout(rect);
                }
            } else {
                self.state.drag = None;
                if let Drag::Header { col } = drag
                    && response.clicked()
                    && pos.is_some_and(|p| geo.hit(&self.col_x, p) == Hit::Header(col))
                {
                    if mods.alt {
                        let rows = self.rows;
                        self.state.selection.click_column(col, rows, mods.shift, mods.command);
                    } else {
                        self.events.push(GridEvent::HeaderClicked { col });
                    }
                }
            }
        }

        if response.double_clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            match geo.hit(&self.col_x, pos) {
                Hit::Edge(col) => {
                    let mut buf = std::mem::take(&mut self.state.scratch.text);
                    let w = fit_column(ui.ctx(), self.model, self.style, col, geo.vis_rows.clone(), &mut buf);
                    self.state.scratch.text = buf;
                    self.state.widths[col] = w;
                    self.state.user_sized[col] = true;
                    self.recompute_col_x();
                    geo = self.layout(rect);
                }
                Hit::Cell(row, col) => {
                    self.edit_or_activate(row, col);
                }
                _ => {}
            }
        }

        if response.secondary_clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            self.on_secondary(ui, response, &geo, pos);
        }

        // Wheel and trackpad.
        if ui.rect_contains_pointer(geo.rect) {
            let delta = ui.input(|i| i.smooth_scroll_delta);
            let (mut used_x, mut used_y) = (false, false);
            if delta.y != 0.0 && geo.content_h > geo.body.height() as f64 {
                self.state.scroll = self.state.scroll.scrolled_by(-delta.y as f64, geo.row_h, geo.max_scroll());
                used_y = true;
            }
            if delta.x != 0.0 && geo.content_w > geo.body.width() as f64 {
                self.state.scroll_x = (self.state.scroll_x - delta.x as f64).clamp(0.0, geo.max_scroll_x());
                used_x = true;
            }
            if used_x || used_y {
                ui.input_mut(|i| {
                    if used_x {
                        i.smooth_scroll_delta.x = 0.0;
                    }
                    if used_y {
                        i.smooth_scroll_delta.y = 0.0;
                    }
                });
                geo = self.layout(rect);
            }
        }

        if response.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    self.id,
                    EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
                )
            });
            if self.keyboard(ui, &geo) {
                geo = self.layout(rect);
            }
        }
        if self.state.reveal.is_some() {
            geo = self.apply_reveal(geo, rect);
        }

        // What the pointer is over, for painting and the cursor icon.
        match self.state.drag {
            Some(Drag::Resize { col, .. }) => {
                hover.edge = Some(col);
                ui.ctx().set_cursor_icon(CursorIcon::ResizeColumn);
            }
            Some(Drag::VThumb { .. } | Drag::VTrack { .. }) => hover.vbar = true,
            Some(Drag::HThumb { .. } | Drag::HTrack { .. }) => hover.hbar = true,
            Some(_) => {}
            None => {
                if response.hovered()
                    && let Some(p) = hover_pos
                {
                    match geo.hit(&self.col_x, p) {
                        Hit::Cell(r, _) | Hit::RowNumber(r) => hover.row = Some(r),
                        Hit::Header(c) => hover.header = Some(c),
                        Hit::Edge(c) => {
                            hover.edge = Some(c);
                            ui.ctx().set_cursor_icon(CursorIcon::ResizeColumn);
                        }
                        Hit::VBar => hover.vbar = true,
                        Hit::HBar => hover.hbar = true,
                        _ => {}
                    }
                }
            }
        }
        geo
    }

    fn on_press(&mut self, ui: &Ui, response: &Response, geo: &Geo, pos: Pos2, mods: Modifiers, time: f64) {
        let hit = geo.hit(&self.col_x, pos);
        // A press anywhere on the grid but the editor commits it.
        if self.state.edit.is_some() && !matches!(hit, Hit::VBar | Hit::HBar) {
            self.commit_edit(ui, Move::Stay, true);
        }
        response.request_focus();
        let (shift, add) = (mods.shift, mods.command);
        self.state.drag = Some(match hit {
            Hit::VBar => match geo.vthumb() {
                Some((track, t)) if pos.y >= track.top() + t.start && pos.y <= track.top() + t.start + t.len => {
                    Drag::VThumb { grab: pos.y - (track.top() + t.start) }
                }
                Some(_) => {
                    self.page_track(geo, pos, true);
                    Drag::VTrack { next: time + TRACK_DELAY }
                }
                None => Drag::Idle,
            },
            Hit::HBar => match geo.hthumb() {
                Some((track, t)) if pos.x >= track.left() + t.start && pos.x <= track.left() + t.start + t.len => {
                    Drag::HThumb { grab: pos.x - (track.left() + t.start) }
                }
                Some(_) => {
                    self.page_track(geo, pos, false);
                    Drag::HTrack { next: time + TRACK_DELAY }
                }
                None => Drag::Idle,
            },
            Hit::Edge(col) => Drag::Resize { col, grab_x: pos.x, start_width: self.state.widths[col] },
            Hit::Header(col) => Drag::Header { col },
            Hit::Corner => {
                self.state.selection.select_all(self.rows, self.cols);
                Drag::Idle
            }
            Hit::RowNumber(row) => {
                self.state.selection.click_row(row, shift, add);
                Drag::Rows
            }
            Hit::Cell(row, col) => {
                let before = self.state.selection.ranges().len();
                self.state.selection.click_cell(CellPos::new(row, col), shift, add);
                // A cell taken back out of the selection starts no drag.
                if add && self.state.selection.ranges().len() < before { Drag::Idle } else { Drag::Cells }
            }
            Hit::Blank | Hit::Outside => Drag::Idle,
        });
    }

    /// Pages the view toward the pointer held on a scrollbar track; false once the thumb is under it.
    fn page_track(&mut self, geo: &Geo, pos: Pos2, vertical: bool) -> bool {
        if vertical {
            let Some((track, t)) = geo.vthumb() else { return false };
            let thumb_top = track.top() + t.start;
            let dir = if pos.y < thumb_top {
                -1.0
            } else if pos.y > thumb_top + t.len {
                1.0
            } else {
                return false;
            };
            let page = (geo.body.height() - geo.row_h).max(geo.row_h) as f64;
            self.state.scroll = self.state.scroll.scrolled_by(dir * page, geo.row_h, geo.max_scroll());
        } else {
            let Some((track, t)) = geo.hthumb() else { return false };
            let thumb_left = track.left() + t.start;
            let dir = if pos.x < thumb_left {
                -1.0
            } else if pos.x > thumb_left + t.len {
                1.0
            } else {
                return false;
            };
            let page = (geo.body.width() * 0.9) as f64;
            self.state.scroll_x = (self.state.scroll_x + dir * page).clamp(0.0, geo.max_scroll_x());
        }
        true
    }

    fn on_drag(&mut self, ui: &Ui, geo: &Geo, drag: Drag, pos: Pos2, time: f64, dt: f32) {
        match drag {
            Drag::Cells | Drag::Rows => {
                // Held past an edge: scroll that way, faster the further out.
                let speed = |past: f32| (past / 2.0).ceil().min(48.0) as f64 * (dt as f64 * 60.0);
                let body = geo.body;
                let mut scrolled = false;
                if pos.y < body.top() {
                    self.state.scroll =
                        self.state.scroll.scrolled_by(-speed(body.top() - pos.y), geo.row_h, geo.max_scroll());
                    scrolled = true;
                } else if pos.y > body.bottom() {
                    self.state.scroll =
                        self.state.scroll.scrolled_by(speed(pos.y - body.bottom()), geo.row_h, geo.max_scroll());
                    scrolled = true;
                }
                if matches!(drag, Drag::Cells) {
                    if pos.x < body.left() {
                        self.state.scroll_x = (self.state.scroll_x - speed(body.left() - pos.x)).max(0.0);
                        scrolled = true;
                    } else if pos.x > body.right() {
                        self.state.scroll_x =
                            (self.state.scroll_x + speed(pos.x - body.right())).min(geo.max_scroll_x());
                        scrolled = true;
                    }
                }
                if scrolled {
                    ui.ctx().request_repaint();
                }
                let mut g = geo.clone();
                g.scroll = self.state.scroll;
                g.scroll_x = self.state.scroll_x;
                let Some(row) = g.row_at_clamped(pos.y) else { return };
                let col = if matches!(drag, Drag::Rows) {
                    Some(self.cols.saturating_sub(1))
                } else {
                    g.col_at_clamped(&self.col_x, pos.x)
                };
                if let Some(col) = col {
                    self.state.selection.extend_to(CellPos::new(row, col));
                }
            }
            Drag::Resize { col, grab_x, start_width } => {
                let w = (start_width + pos.x - grab_x).max(self.style.min_column_width);
                if self.state.widths[col] != w {
                    self.state.widths[col] = w;
                    self.state.user_sized[col] = true;
                    self.recompute_col_x();
                }
            }
            Drag::VThumb { grab } => {
                if let Some((track, t)) = geo.vthumb() {
                    let start = pos.y - grab - track.top();
                    let px = Thumb::offset_at(start, t.len, track.height(), geo.body.height() as f64, geo.content_h);
                    self.state.scroll = RowScroll::from_px(px, geo.row_h).min(geo.max_scroll());
                }
            }
            Drag::HThumb { grab } => {
                if let Some((track, t)) = geo.hthumb() {
                    let start = pos.x - grab - track.left();
                    self.state.scroll_x =
                        Thumb::offset_at(start, t.len, track.width(), geo.body.width() as f64, geo.content_w);
                }
            }
            Drag::VTrack { next } | Drag::HTrack { next } => {
                let vertical = matches!(drag, Drag::VTrack { .. });
                if time >= next {
                    let moved = self.page_track(geo, pos, vertical);
                    let next = if moved { time + TRACK_REPEAT } else { next };
                    self.state.drag = Some(if vertical { Drag::VTrack { next } } else { Drag::HTrack { next } });
                }
                ui.ctx().request_repaint();
            }
            Drag::Header { .. } | Drag::Idle => {}
        }
    }

    fn on_secondary(&mut self, ui: &Ui, response: &Response, geo: &Geo, pos: Pos2) {
        if self.state.edit.is_some() {
            self.commit_edit(ui, Move::Stay, true);
        }
        response.request_focus();
        let sel = &mut self.state.selection;
        // A right-click inside the selection keeps it, as in a spreadsheet; elsewhere it selects
        // what was clicked.
        self.state.menu_target = match geo.hit(&self.col_x, pos) {
            Hit::Cell(row, col) => {
                if !sel.contains(row, col) {
                    sel.select_cell(CellPos::new(row, col));
                }
                Some(MenuTarget::Cell { row, col })
            }
            Hit::RowNumber(row) => {
                if !sel.is_whole_row(row) {
                    sel.click_row(row, false, false);
                }
                Some(MenuTarget::RowNumber { row })
            }
            Hit::Header(col) | Hit::Edge(col) => {
                // Kept when the whole column is already selected; otherwise the column is selected.
                let rows = self.rows;
                let whole = sel.ranges().iter().any(|r| {
                    let b = r.bounds();
                    b.left <= col && col <= b.right && b.top == 0 && b.bottom + 1 >= rows
                });
                if !whole && rows > 0 {
                    sel.click_column(col, rows, false, false);
                }
                Some(MenuTarget::Header { col })
            }
            _ => None,
        };
    }

    /// Handles keys while the grid (not its editor) has focus. Returns whether the view may have moved.
    fn keyboard(&mut self, ui: &mut Ui, geo: &Geo) -> bool {
        let events = ui.input(|i| i.events.clone());
        if events.is_empty() {
            return false;
        }
        let mut moved = false;
        let mut started_edit = false;
        let mut skip_text = false;
        for ev in events {
            match ev {
                Event::Copy => self.copy(ui, false),
                Event::Key { key, pressed: true, modifiers, .. } => {
                    let (handled, scrolled, edit) = self.key(ui, geo, key, modifiers);
                    moved |= scrolled;
                    started_edit |= edit;
                    // Shift+Space also types a space; it was a selection command.
                    skip_text |= handled && key == Key::Space;
                }
                Event::Text(t) if !skip_text && !started_edit => {
                    let Some(cur) = self.state.selection.cursor() else { continue };
                    if t.chars().all(|c| !c.is_control()) && self.can_edit(cur.row, cur.col) {
                        self.state.start_edit(cur.row, cur.col, t);
                        started_edit = true;
                    }
                }
                _ => {}
            }
        }
        if started_edit {
            // The keys that opened the editor are not typed into it.
            ui.input_mut(|i| i.events.retain(|e| !matches!(e, Event::Text(_) | Event::Key { .. })));
        }
        moved
    }

    /// One key press. Returns (handled, view may move, started editing).
    fn key(&mut self, ui: &Ui, geo: &Geo, key: Key, m: Modifiers) -> (bool, bool, bool) {
        let rows = self.rows;
        let cols = self.cols;
        if rows == 0 || cols == 0 {
            return (false, false, false);
        }
        let cmd = m.command;
        let page = geo.page_rows().saturating_sub(1).max(1);
        match key {
            Key::A if cmd && !m.alt && !m.shift => {
                self.state.selection.select_all(rows, cols);
                return (true, false, false);
            }
            Key::C if cmd && !m.alt => {
                self.copy(ui, m.shift);
                return (true, false, false);
            }
            Key::Escape => {
                self.state.selection.clear();
                return (true, false, false);
            }
            Key::Space if m.shift && !cmd => {
                self.state.selection.widen_to_rows();
                return (true, false, false);
            }
            Key::Space if m.ctrl && !m.shift => {
                self.state.selection.widen_to_columns(rows);
                return (true, false, false);
            }
            _ => {}
        }

        let Some(cur) = self.state.selection.cursor() else {
            // Nothing selected: keys scroll the view, and arrows pick the first cell in view.
            let max = geo.max_scroll();
            let s = self.state.scroll;
            let new = match key {
                Key::PageDown => s.scrolled_by(geo.body.height() as f64, geo.row_h, max),
                Key::PageUp => s.scrolled_by(-(geo.body.height() as f64), geo.row_h, max),
                Key::Home => RowScroll::TOP,
                Key::End => max,
                Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight | Key::Tab => {
                    let row = if s.offset > 0.0 && s.row + 1 < rows { s.row + 1 } else { s.row };
                    let col = geo.vis_cols.start.min(cols - 1);
                    self.state.selection.select_cell(CellPos::new(row.min(rows - 1), col));
                    self.reveal(row.min(rows - 1), col);
                    return (true, true, false);
                }
                _ => return (false, false, false),
            };
            self.state.scroll = new;
            return (true, true, false);
        };
        let focus = self.state.selection.focus().unwrap_or(cur);
        let last_row = rows - 1;
        let last_col = cols - 1;
        let clamp =
            |r: i128, c: i128| CellPos::new(r.clamp(0, last_row as i128) as u64, c.clamp(0, last_col as i128) as usize);

        // Where an arrow-like key goes from `from`.
        let target = |from: CellPos| -> Option<CellPos> {
            let (r, c) = (from.row as i128, from.col as i128);
            Some(match key {
                Key::ArrowUp if cmd => clamp(0, c),
                Key::ArrowDown if cmd => clamp(last_row as i128, c),
                Key::ArrowLeft if cmd => clamp(r, 0),
                Key::ArrowRight if cmd => clamp(r, last_col as i128),
                Key::ArrowUp => clamp(r - 1, c),
                Key::ArrowDown => clamp(r + 1, c),
                Key::ArrowLeft => clamp(r, c - 1),
                Key::ArrowRight => clamp(r, c + 1),
                Key::PageUp => clamp(r - page as i128, c),
                Key::PageDown => clamp(r + page as i128, c),
                Key::Home if cmd => clamp(0, 0),
                Key::End if cmd => clamp(last_row as i128, last_col as i128),
                Key::Home => clamp(r, 0),
                Key::End => clamp(r, last_col as i128),
                _ => return None,
            })
        };

        match key {
            Key::Tab => {
                let to = clamp(cur.row as i128, cur.col as i128 + if m.shift { -1 } else { 1 });
                self.state.selection.select_cell(to);
                self.reveal(to.row, to.col);
                (true, true, false)
            }
            Key::Enter | Key::F2 => {
                let editing = self.edit_or_activate(cur.row, cur.col);
                (true, editing, editing)
            }
            Key::Backspace | Key::Delete if cmd => {
                self.set_null();
                (true, false, false)
            }
            Key::Backspace | Key::Delete => {
                if self.editable && self.state.selection.is_whole_rows() {
                    let rows: Vec<u64> = self.state.selection.rows().collect();
                    self.events.push(GridEvent::DeleteRows { rows });
                }
                (true, false, false)
            }
            _ => {
                let from = if m.shift { focus } else { cur };
                let Some(to) = target(from) else { return (false, false, false) };
                if m.shift {
                    self.state.selection.extend_to(to);
                } else {
                    self.state.selection.select_cell(to);
                }
                // Paging moves the view along with the cursor, so the cursor keeps its place on screen.
                if matches!(key, Key::PageUp | Key::PageDown) {
                    let delta = to.row as f64 - from.row as f64;
                    self.state.scroll =
                        self.state.scroll.scrolled_by(delta * geo.row_h as f64, geo.row_h, geo.max_scroll());
                }
                self.reveal(to.row, to.col);
                (true, true, false)
            }
        }
    }

    fn copy(&mut self, ui: &Ui, with_header: bool) {
        let mut sel = self.state.selection.clone();
        sel.clamp(self.rows, self.cols);
        if sel.is_empty() {
            return;
        }
        let cells = sel.cell_count();
        if cells > COPY_CELL_LIMIT {
            self.events.push(GridEvent::CopyTooLarge { cells });
            return;
        }
        let text = selection_to_tsv(self.model, &sel, with_header);
        ui.ctx().copy_text(text);
        self.events.push(GridEvent::Copied { cells, with_header });
    }

    fn set_null(&mut self) {
        if !self.editable {
            return;
        }
        let sel = self.state.selection.clone();
        let cols = sel.columns();
        let mut n = 0u64;
        'rows: for row in sel.rows() {
            for &col in &cols {
                if sel.contains(row, col) && self.can_edit(row, col) {
                    if n >= SET_NULL_LIMIT {
                        break 'rows;
                    }
                    self.events.push(GridEvent::SetNull { row, col });
                    n += 1;
                }
            }
        }
    }

    // ------------------------------------------------------------------------------------------
    // The in-place editor
    // ------------------------------------------------------------------------------------------

    fn commit_edit(&mut self, ui: &Ui, mv: Move, refocus: bool) {
        let Some(edit) = self.state.edit.take() else { return };
        let original = edit.original.unwrap_or_else(|| self.model.edit_text(edit.row, edit.col));
        if edit.text != original {
            self.events.push(GridEvent::CommitEdit { row: edit.row, col: edit.col, text: edit.text });
        }
        let to = match mv {
            Move::Stay => None,
            Move::Down if edit.row + 1 < self.rows => Some((edit.row + 1, edit.col)),
            Move::Right if edit.col + 1 < self.cols => Some((edit.row, edit.col + 1)),
            Move::Left if edit.col > 0 => Some((edit.row, edit.col - 1)),
            _ => None,
        };
        if let Some((r, c)) = to {
            self.state.select_cell(r, c);
        }
        if refocus {
            ui.memory_mut(|m| m.request_focus(self.id));
        }
    }

    fn editor(&mut self, ui: &mut Ui, geo: &Geo) {
        let model = self.model;
        let Some(edit) = self.state.edit.as_mut() else { return };
        if edit.original.is_none() {
            edit.original = Some(model.edit_text(edit.row, edit.col));
        }
        let (row, col, seq, was_focused) = (edit.row, edit.col, edit.seq, edit.focused);
        let edit_id = self.id.with(("edit", seq));
        let visible = geo.vis_rows.contains(&row) && geo.vis_cols.contains(&col);
        if !visible {
            // Scrolled away: the editor is not shown; it is committed if it had focus and lost it.
            if was_focused && !ui.memory(|m| m.has_focus(edit_id)) {
                self.commit_edit(ui, Move::Stay, false);
            }
            return;
        }
        let cell = geo.cell_rect(&self.col_x, row, col);
        let room = (geo.body.right() - cell.left()).max(cell.width().min(geo.body.width()));
        let width = cell.width().max(240.0).min(room);
        let rect = Rect::from_min_size(cell.min, vec2(width, geo.row_h));
        let style = self.style;

        // Take the keyboard, but not in a frame with a click: egui gives the focus up on a click that
        // is not on the focused widget, and the editor (new this frame) is not under the pointer yet.
        if !was_focused && !ui.input(|i| i.pointer.any_click() || i.pointer.any_pressed()) {
            ui.memory_mut(|m| m.request_focus(edit_id));
        }
        let has_focus = ui.memory(|m| m.has_focus(edit_id));

        // Our keys, before the text editor sees them.
        let mut action = None;
        if has_focus && was_focused {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, Key::Tab) {
                    action = Some(Move::Left);
                } else if i.consume_key(Modifiers::NONE, Key::Tab) {
                    action = Some(Move::Right);
                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                    action = Some(Move::Down);
                } else if i.consume_key(Modifiers::NONE, Key::Escape) {
                    action = Some(Move::Stay);
                }
            });
        }
        if let Some(mv) = action {
            let escape = mv == Move::Stay;
            if escape {
                self.state.edit = None;
                ui.memory_mut(|m| m.request_focus(self.id));
            } else {
                self.commit_edit(ui, mv, true);
            }
            return;
        }

        let painter = ui.painter().with_clip_rect(geo.body);
        painter.rect_filled(rect, 3.0, style.editor_background);
        painter.rect_stroke(rect, 3.0, egui::Stroke::new(2.0, style.editor_border), egui::StrokeKind::Inside);

        let Some(edit) = self.state.edit.as_mut() else { return };
        let mut child = ui.new_child(UiBuilder::new().id_salt(("sag_grid_editor", seq)).max_rect(rect));
        child.set_clip_rect(geo.body.intersect(ui.clip_rect()));
        {
            let v = child.visuals_mut();
            v.selection.bg_fill = style.selection;
            v.selection.stroke.color = style.editor_text;
            v.text_cursor.stroke = egui::Stroke::new(1.5, style.editor_text);
            v.extreme_bg_color = style.editor_background;
            v.text_edit_bg_color = Some(style.editor_background);
        }
        let pad = (style.cell_padding - 1.0).max(0.0) as i8;
        let out = TextEdit::singleline(&mut edit.text)
            .id(edit_id)
            // A custom frame replaces the theme's, margin included.
            .frame(Frame::NONE.inner_margin(Margin::symmetric(pad, 0)))
            .font(style.cell_font.clone())
            .text_color(style.editor_text)
            .desired_width(rect.width() - 2.0 * pad as f32)
            .min_size(rect.size())
            .align(Align2::LEFT_CENTER)
            .return_key(None)
            .event_filter(EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true })
            .show(&mut child);
        if has_focus {
            edit.focused = true;
        }
        if out.response.response.lost_focus() {
            // Clicked elsewhere: commit, and leave the focus where it went.
            self.commit_edit(ui, Move::Stay, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geo(rows: u64, scroll: RowScroll) -> (Geo, Vec<f64>) {
        let col_x = vec![0.0, 100.0, 250.0, 400.0];
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 300.0));
        let g = Geo {
            rect,
            corner: Rect::from_min_max(pos2(0.0, 0.0), pos2(40.0, 26.0)),
            header: Rect::from_min_max(pos2(40.0, 0.0), pos2(490.0, 26.0)),
            rownums: Rect::from_min_max(pos2(0.0, 26.0), pos2(40.0, 300.0)),
            body: Rect::from_min_max(pos2(40.0, 26.0), pos2(490.0, 300.0)),
            vbar: Some(Rect::from_min_max(pos2(490.0, 26.0), pos2(500.0, 300.0))),
            hbar: None,
            row_h: 26.0,
            rows,
            cols: 3,
            scroll,
            scroll_x: 0.0,
            content_w: 400.0,
            content_h: rows as f64 * 26.0,
            vis_rows: scroll.row..(scroll.row + 12).min(rows),
            vis_cols: 0..3,
            ppp: 1.0,
            min_thumb: 24.0,
        };
        (g, col_x)
    }

    #[test]
    fn hit_testing_far_down() {
        let (g, col_x) = geo(100_000_000, RowScroll::new(99_999_980, 10.0));
        // First visible row starts 10 px above the body.
        assert_eq!(g.row_top(99_999_980), 16.0);
        assert_eq!(g.hit(&col_x, pos2(50.0, 30.0)), Hit::Cell(99_999_980, 0));
        assert_eq!(g.hit(&col_x, pos2(50.0, 43.0)), Hit::Cell(99_999_981, 0));
        assert_eq!(g.hit(&col_x, pos2(300.0, 43.0)), Hit::Cell(99_999_981, 2));
        assert_eq!(g.hit(&col_x, pos2(20.0, 43.0)), Hit::RowNumber(99_999_981));
        assert_eq!(g.hit(&col_x, pos2(20.0, 10.0)), Hit::Corner);
        assert_eq!(g.hit(&col_x, pos2(495.0, 100.0)), Hit::VBar);
        // Past the last column: blank.
        assert_eq!(g.hit(&col_x, pos2(470.0, 100.0)), Hit::Blank);
        // Header: names, and edges for resizing.
        assert_eq!(g.hit(&col_x, pos2(60.0, 10.0)), Hit::Header(0));
        assert_eq!(g.hit(&col_x, pos2(141.0, 10.0)), Hit::Edge(0));
        assert_eq!(g.hit(&col_x, pos2(138.0, 10.0)), Hit::Edge(0));
        assert_eq!(g.hit(&col_x, pos2(130.0, 10.0)), Hit::Header(0));
        assert_eq!(g.hit(&col_x, pos2(440.0, 10.0)), Hit::Edge(2));
        assert_eq!(g.hit(&col_x, pos2(600.0, 10.0)), Hit::Outside);
    }

    #[test]
    fn short_results_end_early() {
        let (g, col_x) = geo(3, RowScroll::TOP);
        assert_eq!(g.hit(&col_x, pos2(50.0, 26.0 + 26.0 * 2.5)), Hit::Cell(2, 0));
        assert_eq!(g.hit(&col_x, pos2(50.0, 26.0 + 26.0 * 3.5)), Hit::Blank);
        assert_eq!(g.rows_bottom(), 26.0 + 78.0);
        // Drags past the end land on the last row and column.
        assert_eq!(g.row_at_clamped(1000.0), Some(2));
        assert_eq!(g.row_at_clamped(-1000.0), Some(0));
        assert_eq!(g.col_at_clamped(&col_x, 480.0), Some(2));
        assert_eq!(g.col_at_clamped(&col_x, -5.0), Some(0));
    }

    #[test]
    fn horizontal_scroll_hits() {
        let (mut g, col_x) = geo(10, RowScroll::TOP);
        g.scroll_x = 120.0;
        // x=40 is content x 120: column 1.
        assert_eq!(g.hit(&col_x, pos2(41.0, 50.0)), Hit::Cell(0, 1));
        assert_eq!(g.col_left(&col_x, 1), 20.0);
        assert_eq!(g.col_left(&col_x, 2), 170.0);
    }

    #[test]
    fn snapping() {
        let (mut g, _) = geo(10, RowScroll::new(0, 0.3));
        g.ppp = 2.0;
        assert_eq!(g.row_top(0), 25.5);
        assert_eq!(g.row_top(1), 51.5);
        assert_eq!(g.page_rows(), 10);
    }
}
