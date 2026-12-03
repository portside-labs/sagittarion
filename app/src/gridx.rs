//! Small helpers over the grid's selection.

use sag_grid::GridState;

/// At most this many rows are gathered for "copy rows as …" (a select-all of 50M rows is not a clipboard job).
pub const MAX_COPY_ROWS: usize = 1_000_000;

/// The rows the selection touches (grid row numbers, ascending), below `row_count`.
pub fn selected_rows(state: &GridState, row_count: u64) -> Vec<u64> {
    state.selection().rows().take_while(|&r| r < row_count).take(MAX_COPY_ROWS).collect()
}
