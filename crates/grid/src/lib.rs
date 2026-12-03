//! sag-grid: Sagittarion's result grid.
//!
//! A custom-painted, virtualized data grid for egui that stays smooth with a hundred million rows
//! and hundreds of columns:
//!
//! * The vertical position is a row index plus a pixel offset ([`RowScroll`]), so it is exact at any
//!   depth; only the rows and columns in view are touched each frame. The grid draws its own
//!   scrollbars rather than using `egui::ScrollArea`.
//! * Data is read through the [`GridModel`] trait, one cell at a time, so the grid does not care how
//!   (or where) the result is stored. Painting asks the model for the visible cells only.
//! * Selection works as in a spreadsheet ([`Selection`]): rectangles, Shift to stretch, Cmd/Ctrl to
//!   add, row numbers for whole rows, drag to select with auto-scroll. Cmd/Ctrl+C copies
//!   tab-separated text ([`selection_to_tsv`]).
//! * With [`Grid::editable`], cells edit in place; the grid only reports what the user did
//!   ([`GridEvent`]) and the app decides what it means.
//!
//! ```no_run
//! # use sag_grid::*;
//! # fn demo(ui: &mut egui::Ui, model: &dyn GridModel, state: &mut GridState) {
//! let style = GridStyle::charcoal();
//! let out = Grid::new(model, state, &style).sort_indicator(Some((0, false))).show(ui, |ui, target| {
//!     if ui.button("Copy").clicked() {
//!         ui.close();
//!     }
//!     let _ = target;
//! });
//! for event in out.events {
//!     if let GridEvent::HeaderClicked { col } = event {
//!         // toggle sorting on `col`
//!         let _ = col;
//!     }
//! }
//! # }
//! ```

mod glyphs;
mod measure;
mod paint;
pub mod scroll;
pub mod selection;
mod state;
mod style;
pub mod synthetic;
mod text;
mod widget;

pub use scroll::RowScroll;
pub use selection::{Bounds, CellPos, CellRange, SelectedRows, Selection};
pub use state::GridState;
pub use style::GridStyle;
pub use text::{push_tsv_field, selection_to_tsv, tsv_needs_quotes};
pub use widget::Grid;

use sag_core::{Cell, ValueKind};

/// What the grid shows: rows of cells under named columns.
///
/// Rows are addressed by display index; when the app sorts or filters, it hands the grid a model
/// that maps display rows to stored ones. Methods are called for visible cells every frame, so they
/// should be cheap (no allocation, no locking that can block).
pub trait GridModel {
    fn row_count(&self) -> u64;

    fn column_count(&self) -> usize;

    fn column(&self, col: usize) -> ColumnHeader<'_>;

    fn cell(&self, row: u64, col: usize) -> Cell<'_>;

    /// Staged inserts and deletes.
    fn row_state(&self, _row: u64) -> RowState {
        RowState::Normal
    }

    /// Staged edits and values the app has rejected.
    fn cell_state(&self, _row: u64, _col: usize) -> CellState {
        CellState::Normal
    }

    /// Whether this cell may be edited in place (when the grid is [`Grid::editable`]). Rows staged
    /// for deletion are never edited, whatever this says.
    fn can_edit(&self, _row: u64, _col: usize) -> bool {
        true
    }

    /// The text the in-place editor starts from. Defaults to the cell's plain text (NULL is empty).
    fn edit_text(&self, row: u64, col: usize) -> String {
        let mut s = String::new();
        text::push_plain(&mut s, self.cell(row, col));
        s
    }
}

/// A column as the header shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColumnHeader<'a> {
    pub name: &'a str,
    /// The type as the database names it; shown in the header's tooltip.
    pub type_name: &'a str,
    pub kind: ValueKind,
    /// Part of the primary key: the header shows a key.
    pub key: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RowState {
    #[default]
    Normal,
    /// Staged for insertion.
    New,
    /// Staged for deletion.
    Deleted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CellState {
    #[default]
    Normal,
    /// Holds a staged edit.
    Edited,
    /// The app rejected the value (e.g. it does not parse for the column's type).
    Invalid,
}

/// What a context menu was opened on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MenuTarget {
    Cell { row: u64, col: usize },
    Header { col: usize },
    RowNumber { row: u64 },
}

/// What happened in the grid this frame.
#[derive(Debug)]
pub struct GridOutput {
    /// The response for the whole grid area.
    pub response: egui::Response,
    pub events: Vec<GridEvent>,
}

/// Something the user did that the app acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GridEvent {
    /// A column header was clicked: the app toggles sorting and hands the grid a reordered model.
    HeaderClicked { col: usize },
    /// The in-place editor was committed with changed text. The app parses it for the column.
    CommitEdit { row: u64, col: usize, text: String },
    /// Cmd/Ctrl+Backspace (or Delete) on an editable cell: set it to NULL. One event per selected
    /// editable cell.
    SetNull { row: u64, col: usize },
    /// Delete or Backspace with whole rows selected in an editable grid.
    DeleteRows { rows: Vec<u64> },
    /// Double-click, Enter or F2 on a cell that is not edited in place: open the inspector. In an
    /// editable grid this also comes for values the one-line editor does not take (line breaks,
    /// or longer than [`INLINE_EDIT_LIMIT`]); the inspector edits those.
    Activate { row: u64, col: usize },
    /// The user changed the selection.
    SelectionChanged,
    /// The selection was copied to the clipboard (Cmd/Ctrl+C), `cells` values in all.
    Copied { cells: u64, with_header: bool },
    /// A copy was refused: the selection holds more than [`COPY_CELL_LIMIT`] values.
    CopyTooLarge { cells: u64 },
}

/// The most values Cmd/Ctrl+C puts on the clipboard. A selection of a whole 50-million-row result
/// would make gigabytes of text; the app can offer an export instead.
pub const COPY_CELL_LIMIT: u64 = 10_000_000;

/// Values longer than this (in bytes) are not edited in place; see [`GridEvent::Activate`].
pub const INLINE_EDIT_LIMIT: usize = 10_000;

/// The most [`GridEvent::SetNull`] events one keystroke makes.
pub const SET_NULL_LIMIT: u64 = 100_000;
