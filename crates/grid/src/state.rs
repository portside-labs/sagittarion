//! What the grid remembers between frames. Owned by the app, one per result view.

use egui::{Rect, Shape};

use crate::MenuTarget;
use crate::scroll::RowScroll;
use crate::selection::{CellPos, Selection};
use crate::widget::Geo;

/// Scroll position, column widths, selection and the in-place editor of one grid.
///
/// The app owns it (one per result view) and passes it to [`crate::Grid::new`] every frame. Call
/// [`GridState::reset`] when a new result replaces the old one.
#[derive(Default)]
pub struct GridState {
    pub(crate) scroll: RowScroll,
    pub(crate) scroll_x: f64,
    /// Column widths in points; grows as columns appear.
    pub(crate) widths: Vec<f32>,
    /// Columns the user sized by hand: automatic sizing leaves them alone.
    pub(crate) user_sized: Vec<bool>,
    /// Rows from the top already sampled for column widths.
    pub(crate) sampled_rows: u64,
    pub(crate) selection: Selection,
    pub(crate) edit: Option<Edit>,
    pub(crate) edit_seq: u64,
    pub(crate) drag: Option<Drag>,
    pub(crate) reveal: Option<Reveal>,
    pub(crate) menu_target: Option<MenuTarget>,
    /// Rows that fit in the view, as of the last frame (for paging).
    pub(crate) page_rows: u64,
    /// Where everything was in the last frame.
    pub(crate) last_geo: Option<Geo>,
    pub(crate) scratch: Scratch,
}

/// Buffers reused from frame to frame so painting does not allocate them anew.
#[derive(Default)]
pub(crate) struct Scratch {
    pub col_x: Vec<f64>,
    /// Shapes for the body, the row numbers and the header.
    pub body: Vec<Shape>,
    pub rownums: Vec<Shape>,
    pub header: Vec<Shape>,
    pub text: String,
    pub row_states: Vec<crate::RowState>,
    pub kinds: Vec<sag_core::ValueKind>,
    /// Glyphs laid out so far, for drawing text without shaping it again.
    pub glyphs: crate::glyphs::Glyphs,
    /// Size of the last frame's text mesh, to allocate the next one at once.
    pub text_triangles: usize,
}

/// The in-place editor.
pub(crate) struct Edit {
    pub row: u64,
    pub col: usize,
    pub text: String,
    /// The cell's text when editing started; filled from the model on the first frame. Committing
    /// unchanged text emits nothing.
    pub original: Option<String>,
    /// Distinguishes one editing session from the next (the text editor's id).
    pub seq: u64,
    /// The editor has been given keyboard focus.
    pub focused: bool,
}

/// What the primary button is doing since it went down on the grid.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Drag {
    /// Stretching the selection to the cell under the pointer.
    Cells,
    /// Stretching a whole-row selection from the row numbers.
    Rows,
    /// Resizing a column by its header edge.
    Resize {
        col: usize,
        grab_x: f32,
        start_width: f32,
    },
    /// Dragging a scrollbar thumb, held `grab` points from its start.
    VThumb {
        grab: f32,
    },
    HThumb {
        grab: f32,
    },
    /// Held on a scrollbar track: pages toward the pointer, again every so often.
    VTrack {
        next: f64,
    },
    HTrack {
        next: f64,
    },
    /// Pressed on a header; a click there sorts.
    Header {
        col: usize,
    },
    /// Pressed somewhere that does nothing.
    Idle,
}

/// Scroll so this row and/or column is in view, once the view's size is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reveal {
    pub row: Option<u64>,
    pub col: Option<usize>,
}

impl GridState {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new result: forget widths, scroll position, selection and any edit.
    pub fn reset(&mut self) {
        let scratch = std::mem::take(&mut self.scratch);
        let seq = self.edit_seq;
        *self = Self::default();
        self.scratch = scratch;
        self.edit_seq = seq;
    }

    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    /// Changing the selection from the app does not emit [`crate::GridEvent::SelectionChanged`].
    pub fn selection_mut(&mut self) -> &mut Selection {
        &mut self.selection
    }

    /// The active cell (row, column): where the last selected rectangle started. Editing, Enter
    /// and the inspector act on it.
    pub fn cursor(&self) -> Option<(u64, usize)> {
        self.selection.cursor().map(|p| (p.row, p.col))
    }

    /// Selects just this cell and scrolls it into view.
    pub fn select_cell(&mut self, row: u64, col: usize) {
        self.selection.select_cell(CellPos::new(row, col));
        self.reveal = Some(Reveal { row: Some(row), col: Some(col) });
    }

    /// Scrolls (as little as needed) so the row, and the column if given, are in view.
    pub fn scroll_to(&mut self, row: u64, col: Option<usize>) {
        self.reveal = Some(Reveal { row: Some(row), col });
    }

    /// The row at the top of the view.
    pub fn first_visible_row(&self) -> u64 {
        self.scroll.row
    }

    /// The exact scroll position.
    pub fn scroll_position(&self) -> RowScroll {
        self.scroll
    }

    /// Sets the scroll position; clamped to the content on the next frame.
    pub fn set_scroll_position(&mut self, pos: RowScroll) {
        self.scroll = pos;
    }

    /// Horizontal scroll, in points from the left edge of the first column.
    pub fn scroll_x(&self) -> f64 {
        self.scroll_x
    }

    pub fn set_scroll_x(&mut self, x: f64) {
        self.scroll_x = x.max(0.0);
    }

    /// Opens the in-place editor on a cell with this text (the grid need not be editable; the app
    /// asked). Any edit already open is dropped without committing.
    pub fn start_edit(&mut self, row: u64, col: usize, initial: String) {
        self.edit_seq += 1;
        self.edit = Some(Edit { row, col, text: initial, original: None, seq: self.edit_seq, focused: false });
        self.reveal = Some(Reveal { row: Some(row), col: Some(col) });
    }

    /// The cell being edited in place, if any.
    pub fn editing(&self) -> Option<(u64, usize)> {
        self.edit.as_ref().map(|e| (e.row, e.col))
    }

    /// Closes the in-place editor without committing.
    pub fn cancel_edit(&mut self) {
        self.edit = None;
    }

    /// Column widths in points, for the columns sized so far.
    pub fn column_widths(&self) -> &[f32] {
        &self.widths
    }

    /// Sets a column's width as if the user had dragged it (automatic sizing leaves it alone).
    pub fn set_column_width(&mut self, col: usize, width: f32) {
        if let Some(w) = self.widths.get_mut(col) {
            *w = width.max(1.0);
            self.user_sized[col] = true;
        }
    }

    /// The grid's body (the cells' area, without header, row numbers and scrollbars) as of the last
    /// frame.
    pub fn body_rect(&self) -> Option<Rect> {
        self.last_geo.as_ref().map(|g| g.body)
    }

    /// Where a cell was on screen in the last frame, clipped to the body; `None` if it was not in
    /// view. For placing popups next to a cell, and for tests.
    pub fn cell_rect(&self, row: u64, col: usize) -> Option<Rect> {
        let g = self.last_geo.as_ref()?;
        if !g.vis_rows.contains(&row) || !g.vis_cols.contains(&col) {
            return None;
        }
        let r = g.cell_rect(&self.scratch.col_x, row, col).intersect(g.body);
        r.is_positive().then_some(r)
    }

    /// Where a column's header was on screen in the last frame, clipped; `None` if out of view.
    pub fn header_rect(&self, col: usize) -> Option<Rect> {
        let g = self.last_geo.as_ref()?;
        if !g.vis_cols.contains(&col) {
            return None;
        }
        let x = g.col_left(&self.scratch.col_x, col)..=g.col_left(&self.scratch.col_x, col + 1);
        let r = Rect::from_x_y_ranges(x, g.header.y_range()).intersect(g.header);
        r.is_positive().then_some(r)
    }

    /// Where a row's number was on screen in the last frame, clipped; `None` if out of view.
    pub fn row_number_rect(&self, row: u64) -> Option<Rect> {
        let g = self.last_geo.as_ref()?;
        if !g.vis_rows.contains(&row) {
            return None;
        }
        let top = g.row_top(row);
        let r = Rect::from_x_y_ranges(g.rownums.x_range(), top..=top + g.row_h).intersect(g.rownums);
        r.is_positive().then_some(r)
    }

    /// Forgets the column widths; they are measured again on the next frame.
    pub fn reset_column_widths(&mut self) {
        self.widths.clear();
        self.user_sized.clear();
        self.sampled_rows = 0;
    }
}
