//! What the grid reads: a result snapshot seen through an optional row order (sorting/finding), and a table
//! page with staged edits on top.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use sag_core::{Cell, ColumnMeta, Snapshot, Value};
use sag_grid::{CellState, ColumnHeader, GridModel, RowState};

/// Rows in display order. When computed from a sort of a result that was still streaming, rows that
/// arrived later follow in arrival order.
#[derive(Debug, Clone)]
pub struct RowView {
    pub rows: Arc<Vec<u32>>,
    /// Rows of the snapshot the view was computed from.
    pub covers: u64,
    /// Only matching rows (find): later rows are not shown either.
    pub filtered: bool,
}

impl RowView {
    pub fn row_count(&self, total: u64) -> u64 {
        if self.filtered { self.rows.len() as u64 } else { self.rows.len() as u64 + total.saturating_sub(self.covers) }
    }

    #[inline]
    pub fn map(&self, row: u64) -> u64 {
        let n = self.rows.len() as u64;
        if row < n { self.rows[row as usize] as u64 } else { self.covers + (row - n) }
    }
}

/// The visible (non-hidden) columns of a result.
pub fn visible_columns(columns: &[ColumnMeta]) -> Vec<usize> {
    columns.iter().enumerate().filter(|(_, c)| !c.hidden).map(|(i, _)| i).collect()
}

pub struct ResultModel<'a> {
    pub columns: &'a [ColumnMeta],
    /// Grid column → result column.
    pub cols: &'a [usize],
    pub snap: &'a Snapshot,
    pub view: Option<&'a RowView>,
    /// Result columns that are part of the key (marked in the header).
    pub key: &'a [usize],
}

impl ResultModel<'_> {
    /// The snapshot row shown at grid row `row`.
    #[inline]
    pub fn source_row(&self, row: u64) -> u64 {
        match self.view {
            Some(v) => v.map(row),
            None => row,
        }
    }
}

impl GridModel for ResultModel<'_> {
    fn row_count(&self) -> u64 {
        match self.view {
            Some(v) => v.row_count(self.snap.rows),
            None => self.snap.rows,
        }
    }

    fn column_count(&self) -> usize {
        self.cols.len()
    }

    fn column(&self, col: usize) -> ColumnHeader<'_> {
        let c = &self.columns[self.cols[col]];
        ColumnHeader { name: &c.name, type_name: &c.type_name, kind: c.kind, key: self.key.contains(&self.cols[col]) }
    }

    #[inline]
    fn cell(&self, row: u64, col: usize) -> Cell<'_> {
        let r = self.source_row(row);
        if r >= self.snap.rows {
            return Cell::Null;
        }
        self.snap.cell(r, self.cols[col])
    }
}

/// Edits staged in a table tab until they are applied in one transaction.
#[derive(Debug, Default, Clone)]
pub struct Edits {
    /// (page row, result column) → new value.
    pub updated: HashMap<(u64, usize), Value>,
    pub deleted: BTreeSet<u64>,
    /// New rows, one value per result column (`Value::Default` where nothing was entered).
    pub inserted: Vec<Vec<Value>>,
}

impl Edits {
    pub fn is_empty(&self) -> bool {
        self.updated.is_empty() && self.deleted.is_empty() && self.inserted.is_empty()
    }

    pub fn count(&self) -> usize {
        let rows: BTreeSet<u64> = self.updated.keys().map(|(r, _)| *r).filter(|r| !self.deleted.contains(r)).collect();
        rows.len() + self.deleted.len() + self.inserted.len()
    }

    pub fn clear(&mut self) {
        *self = Edits::default();
    }
}

pub struct TableModel<'a> {
    pub columns: &'a [ColumnMeta],
    pub cols: &'a [usize],
    pub snap: &'a Snapshot,
    pub edits: &'a Edits,
    pub key: &'a [usize],
}

impl GridModel for TableModel<'_> {
    fn row_count(&self) -> u64 {
        self.snap.rows + self.edits.inserted.len() as u64
    }

    fn column_count(&self) -> usize {
        self.cols.len()
    }

    fn column(&self, col: usize) -> ColumnHeader<'_> {
        let c = &self.columns[self.cols[col]];
        ColumnHeader { name: &c.name, type_name: &c.type_name, kind: c.kind, key: self.key.contains(&self.cols[col]) }
    }

    #[inline]
    fn cell(&self, row: u64, col: usize) -> Cell<'_> {
        let rc = self.cols[col];
        if row >= self.snap.rows {
            return self
                .edits
                .inserted
                .get((row - self.snap.rows) as usize)
                .map(|r| r[rc].as_cell())
                .unwrap_or(Cell::Null);
        }
        match self.edits.updated.get(&(row, rc)) {
            Some(v) => v.as_cell(),
            None => self.snap.cell(row, rc),
        }
    }

    fn row_state(&self, row: u64) -> RowState {
        if row >= self.snap.rows {
            RowState::New
        } else if self.edits.deleted.contains(&row) {
            RowState::Deleted
        } else {
            RowState::Normal
        }
    }

    fn cell_state(&self, row: u64, col: usize) -> CellState {
        if row < self.snap.rows && self.edits.updated.contains_key(&(row, self.cols[col])) {
            CellState::Edited
        } else {
            CellState::Normal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_view_maps_sorted_and_streamed_rows() {
        let v = RowView { rows: Arc::new(vec![2, 0, 1]), covers: 3, filtered: false };
        assert_eq!(v.row_count(5), 5);
        assert_eq!((0..5).map(|r| v.map(r)).collect::<Vec<_>>(), vec![2, 0, 1, 3, 4]);
        let f = RowView { rows: Arc::new(vec![4, 7]), covers: 10, filtered: true };
        assert_eq!(f.row_count(12), 2);
        assert_eq!(f.map(1), 7);
    }

    #[test]
    fn edit_count_ignores_updates_of_deleted_rows() {
        let mut e = Edits::default();
        e.updated.insert((1, 0), Value::Int(1));
        e.updated.insert((1, 2), Value::Int(1));
        e.updated.insert((3, 0), Value::Int(1));
        e.deleted.insert(3);
        e.inserted.push(vec![Value::Default]);
        assert_eq!(e.count(), 3);
    }
}
