//! Spreadsheet-style selection: one or more rectangles of cells.
//!
//! The last rectangle is the one that grows with Shift; where it started (its `anchor`) is the
//! *cursor*, the cell editing, Enter and the inspector act on. Its other corner (`focus`) is the one
//! Shift+arrows and Shift+click move. Rows are `u64` so a selection can cover a hundred million rows
//! without ever listing them: everything here works on spans.

use std::ops::RangeInclusive;

/// A cell, by row and column index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct CellPos {
    pub row: u64,
    pub col: usize,
}

impl CellPos {
    pub const fn new(row: u64, col: usize) -> Self {
        Self { row, col }
    }
}

/// The rows and columns a rectangle covers, all inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Bounds {
    pub top: u64,
    pub bottom: u64,
    pub left: usize,
    pub right: usize,
}

impl Bounds {
    pub fn contains(&self, row: u64, col: usize) -> bool {
        row >= self.top && row <= self.bottom && col >= self.left && col <= self.right
    }

    pub fn row_count(&self) -> u64 {
        self.bottom - self.top + 1
    }

    pub fn column_count(&self) -> usize {
        self.right - self.left + 1
    }

    pub fn cell_count(&self) -> u64 {
        self.row_count().saturating_mul(self.column_count() as u64)
    }

    /// The smallest rectangle holding both.
    pub fn union(self, o: Bounds) -> Bounds {
        Bounds {
            top: self.top.min(o.top),
            bottom: self.bottom.max(o.bottom),
            left: self.left.min(o.left),
            right: self.right.max(o.right),
        }
    }

    pub fn intersect(self, o: Bounds) -> Option<Bounds> {
        let b = Bounds {
            top: self.top.max(o.top),
            bottom: self.bottom.min(o.bottom),
            left: self.left.max(o.left),
            right: self.right.min(o.right),
        };
        (b.top <= b.bottom && b.left <= b.right).then_some(b)
    }
}

/// A rectangle of cells between two corners: `anchor` where it started, `focus` the corner that moves
/// as it grows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellRange {
    pub anchor: CellPos,
    pub focus: CellPos,
}

impl CellRange {
    pub const fn new(anchor: CellPos, focus: CellPos) -> Self {
        Self { anchor, focus }
    }

    pub const fn single(pos: CellPos) -> Self {
        Self { anchor: pos, focus: pos }
    }

    /// Whole rows from one row to another, across every column.
    pub fn rows(from: u64, to: u64, column_count: usize) -> Self {
        Self { anchor: CellPos::new(from, 0), focus: CellPos::new(to, column_count.saturating_sub(1)) }
    }

    /// Whole columns from one column to another, down every row.
    pub fn columns(from: usize, to: usize, row_count: u64) -> Self {
        Self { anchor: CellPos::new(0, from), focus: CellPos::new(row_count.saturating_sub(1), to) }
    }

    pub fn bounds(&self) -> Bounds {
        Bounds {
            top: self.anchor.row.min(self.focus.row),
            bottom: self.anchor.row.max(self.focus.row),
            left: self.anchor.col.min(self.focus.col),
            right: self.anchor.col.max(self.focus.col),
        }
    }

    pub fn contains(&self, row: u64, col: usize) -> bool {
        self.bounds().contains(row, col)
    }

    pub fn is_single(&self) -> bool {
        self.anchor == self.focus
    }
}

/// The selected cells: rectangles in the order they were made; empty when nothing is selected.
///
/// The grid keeps [`Selection::column_count`] in step with the model so that whole-row questions
/// ([`Selection::is_whole_rows`]) need no arguments.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    ranges: Vec<CellRange>,
    column_count: usize,
}

impl PartialEq for Selection {
    fn eq(&self, other: &Self) -> bool {
        self.ranges == other.ranges
    }
}

impl Eq for Selection {}

impl Selection {
    pub fn new(column_count: usize) -> Self {
        Self { ranges: Vec::new(), column_count }
    }

    /// The rectangles, oldest first. The last one is the one Shift grows.
    pub fn ranges(&self) -> &[CellRange] {
        &self.ranges
    }

    /// The last rectangle: the one Shift grows and the cursor belongs to.
    pub fn last(&self) -> Option<&CellRange> {
        self.ranges.last()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn clear(&mut self) {
        self.ranges.clear();
    }

    /// How many columns the grid has, as last told by the grid.
    pub fn column_count(&self) -> usize {
        self.column_count
    }

    pub fn set_column_count(&mut self, n: usize) {
        self.column_count = n;
    }

    /// The active cell: where the last rectangle started. Editing, Enter and the inspector act on it.
    pub fn cursor(&self) -> Option<CellPos> {
        self.ranges.last().map(|r| r.anchor)
    }

    /// Same as [`Self::cursor`]: the fixed corner of the last rectangle.
    pub fn anchor(&self) -> Option<CellPos> {
        self.cursor()
    }

    /// The moving corner of the last rectangle (what Shift+arrows and Shift+click move).
    pub fn focus(&self) -> Option<CellPos> {
        self.ranges.last().map(|r| r.focus)
    }

    pub fn contains(&self, row: u64, col: usize) -> bool {
        self.ranges.iter().any(|r| r.contains(row, col))
    }

    /// The smallest rectangle holding every selected cell.
    pub fn bounds(&self) -> Option<Bounds> {
        self.ranges.iter().map(CellRange::bounds).reduce(Bounds::union)
    }

    pub fn is_single_cell(&self) -> bool {
        self.ranges.len() == 1 && self.ranges[0].is_single()
    }

    /// Every rectangle spans all columns: the selection is made of whole rows.
    pub fn is_whole_rows(&self) -> bool {
        self.column_count > 0
            && !self.ranges.is_empty()
            && self.ranges.iter().all(|r| {
                let b = r.bounds();
                b.left == 0 && b.right + 1 >= self.column_count
            })
    }

    /// Whether `row` is selected across every column.
    pub fn is_whole_row(&self, row: u64) -> bool {
        if self.column_count == 0 {
            return false;
        }
        let mut spans: Vec<(usize, usize)> = self
            .ranges
            .iter()
            .map(CellRange::bounds)
            .filter(|b| row >= b.top && row <= b.bottom)
            .map(|b| (b.left, b.right))
            .collect();
        merge_spans(&mut spans);
        spans.first().is_some_and(|&(a, b)| a == 0 && b + 1 >= self.column_count)
    }

    /// The rows the selection touches, as merged inclusive spans in order.
    pub fn row_spans(&self) -> Vec<RangeInclusive<u64>> {
        let mut spans: Vec<(u64, u64)> = self.ranges.iter().map(|r| (r.bounds().top, r.bounds().bottom)).collect();
        merge_spans(&mut spans);
        spans.into_iter().map(|(a, b)| a..=b).collect()
    }

    /// The rows the selection touches, in order, without listing them up front.
    pub fn rows(&self) -> SelectedRows {
        let mut spans: Vec<(u64, u64)> = self.ranges.iter().map(|r| (r.bounds().top, r.bounds().bottom)).collect();
        merge_spans(&mut spans);
        SelectedRows { spans, idx: 0, next: None }
    }

    /// How many distinct rows the selection touches.
    pub fn row_count(&self) -> u64 {
        self.row_spans().iter().map(|s| s.end() - s.start() + 1).sum()
    }

    /// The columns the selection touches, in order.
    pub fn columns(&self) -> Vec<usize> {
        let mut spans: Vec<(usize, usize)> = self.ranges.iter().map(|r| (r.bounds().left, r.bounds().right)).collect();
        merge_spans(&mut spans);
        spans.into_iter().flat_map(|(a, b)| a..=b).collect()
    }

    /// How many distinct cells are selected (overlapping rectangles count once).
    pub fn cell_count(&self) -> u64 {
        match self.ranges.len() {
            0 => 0,
            1 => self.ranges[0].bounds().cell_count(),
            _ => {
                let bounds: Vec<Bounds> = self.ranges.iter().map(CellRange::bounds).collect();
                // Cut the rows into bands where the set of rectangles covering them doesn't change.
                let mut edges: Vec<u64> = bounds.iter().flat_map(|b| [b.top, b.bottom.saturating_add(1)]).collect();
                edges.sort_unstable();
                edges.dedup();
                let mut total = 0u64;
                let mut cols: Vec<(usize, usize)> = Vec::new();
                for w in edges.windows(2) {
                    let (y0, y1) = (w[0], w[1]);
                    cols.clear();
                    cols.extend(bounds.iter().filter(|b| b.top <= y0 && b.bottom >= y0).map(|b| (b.left, b.right)));
                    merge_spans(&mut cols);
                    let width: u64 = cols.iter().map(|&(a, b)| (b - a + 1) as u64).sum();
                    total = total.saturating_add(width.saturating_mul(y1 - y0));
                }
                total
            }
        }
    }

    // ------------------------------------------------------------------------------------------
    // Changing it
    // ------------------------------------------------------------------------------------------

    /// Replaces the selection with these rectangles.
    pub fn set_ranges(&mut self, ranges: Vec<CellRange>) {
        self.ranges = ranges;
    }

    /// Just this cell.
    pub fn select_cell(&mut self, pos: CellPos) {
        self.ranges.clear();
        self.ranges.push(CellRange::single(pos));
    }

    /// Moves the corner of the last rectangle that grows, keeping where it started.
    /// Returns whether anything changed.
    pub fn extend_to(&mut self, focus: CellPos) -> bool {
        match self.ranges.last_mut() {
            None => {
                self.ranges.push(CellRange::single(focus));
                true
            }
            Some(last) if last.focus == focus => false,
            Some(last) => {
                last.focus = focus;
                true
            }
        }
    }

    /// A click on a cell: selects just that cell; with `shift`, stretches the last rectangle to it;
    /// with `add` (Cmd/Ctrl), adds the cell as a rectangle of its own, or takes a lone cell back out.
    pub fn click_cell(&mut self, pos: CellPos, shift: bool, add: bool) {
        if shift && !self.ranges.is_empty() {
            self.extend_to(pos);
        } else if add {
            if let Some(i) = self.ranges.iter().position(|r| r.anchor == pos && r.focus == pos) {
                self.ranges.remove(i);
            } else {
                self.ranges.push(CellRange::single(pos));
            }
        } else {
            self.select_cell(pos);
        }
    }

    /// A click on a row number: that whole row; with `shift`, the rows from the last rectangle's
    /// start; with `add`, one more row.
    pub fn click_row(&mut self, row: u64, shift: bool, add: bool) {
        let cols = self.column_count;
        match self.ranges.last_mut() {
            Some(last) if shift => *last = CellRange::rows(last.anchor.row, row, cols),
            _ if add => self.ranges.push(CellRange::rows(row, row, cols)),
            _ => {
                self.ranges.clear();
                self.ranges.push(CellRange::rows(row, row, cols));
            }
        }
    }

    /// A column picked from its header: that whole column; with `shift`, the columns from the last
    /// rectangle's start; with `add`, one more.
    pub fn click_column(&mut self, col: usize, row_count: u64, shift: bool, add: bool) {
        match self.ranges.last_mut() {
            Some(last) if shift => *last = CellRange::columns(last.anchor.col, col, row_count),
            _ if add => self.ranges.push(CellRange::columns(col, col, row_count)),
            _ => {
                self.ranges.clear();
                self.ranges.push(CellRange::columns(col, col, row_count));
            }
        }
    }

    pub fn select_all(&mut self, row_count: u64, column_count: usize) {
        self.ranges.clear();
        if row_count > 0 && column_count > 0 {
            self.ranges.push(CellRange::new(CellPos::new(0, 0), CellPos::new(row_count - 1, column_count - 1)));
        }
    }

    /// Every rectangle widened to whole rows (Shift+Space).
    pub fn widen_to_rows(&mut self) {
        let cols = self.column_count;
        for r in &mut self.ranges {
            *r = CellRange::rows(r.anchor.row, r.focus.row, cols);
        }
    }

    /// Every rectangle stretched to whole columns (Ctrl+Space).
    pub fn widen_to_columns(&mut self, row_count: u64) {
        for r in &mut self.ranges {
            *r = CellRange::columns(r.anchor.col, r.focus.col, row_count);
        }
    }

    /// Cuts the selection down to a grid of this size; rectangles wholly outside it go.
    pub fn clamp(&mut self, row_count: u64, column_count: usize) {
        if row_count == 0 || column_count == 0 {
            self.ranges.clear();
            return;
        }
        let clamp = |p: CellPos| CellPos::new(p.row.min(row_count - 1), p.col.min(column_count - 1));
        self.ranges.retain(|r| {
            let b = r.bounds();
            b.top < row_count && b.left < column_count
        });
        for r in &mut self.ranges {
            r.anchor = clamp(r.anchor);
            r.focus = clamp(r.focus);
        }
    }
}

/// Iterator over the distinct selected rows, ascending. See [`Selection::rows`].
#[derive(Clone, Debug)]
pub struct SelectedRows {
    spans: Vec<(u64, u64)>,
    idx: usize,
    next: Option<u64>,
}

impl Iterator for SelectedRows {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        let &(start, end) = self.spans.get(self.idx)?;
        let row = self.next.unwrap_or(start);
        if row >= end {
            self.idx += 1;
            self.next = None;
        } else {
            self.next = Some(row + 1);
        }
        Some(row)
    }
}

/// Sorts and merges overlapping or touching inclusive spans in place.
fn merge_spans<T: Copy + Ord + num_like::Succ>(spans: &mut Vec<(T, T)>) {
    if spans.len() < 2 {
        return;
    }
    spans.sort_unstable();
    let mut out = 0;
    for i in 1..spans.len() {
        let (a, b) = spans[i];
        let prev = &mut spans[out];
        if a <= prev.1.succ() {
            if b > prev.1 {
                prev.1 = b;
            }
        } else {
            out += 1;
            spans[out] = (a, b);
        }
    }
    spans.truncate(out + 1);
}

mod num_like {
    /// `x + 1`, saturating; lets span merging treat `[0,2]` and `[3,5]` as one.
    pub trait Succ {
        fn succ(self) -> Self;
    }
    impl Succ for u64 {
        fn succ(self) -> Self {
            self.saturating_add(1)
        }
    }
    impl Succ for usize {
        fn succ(self) -> Self {
            self.saturating_add(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(row: u64, col: usize) -> CellPos {
        CellPos::new(row, col)
    }

    #[test]
    fn click_extend_and_add() {
        let mut s = Selection::new(10);
        s.click_cell(p(2, 3), false, false);
        assert!(s.is_single_cell());
        assert_eq!(s.cursor(), Some(p(2, 3)));

        // Shift stretches the last rectangle, keeping the anchor.
        s.click_cell(p(5, 1), true, false);
        assert_eq!(s.ranges().len(), 1);
        assert_eq!(s.cursor(), Some(p(2, 3)));
        assert_eq!(s.focus(), Some(p(5, 1)));
        assert_eq!(s.bounds(), Some(Bounds { top: 2, bottom: 5, left: 1, right: 3 }));
        assert!(s.contains(4, 2));
        assert!(!s.contains(6, 2));
        assert!(!s.contains(4, 0));
        assert_eq!(s.cell_count(), 4 * 3);

        // Cmd adds a lone cell, and a second Cmd-click on it takes it back out.
        s.click_cell(p(9, 9), false, true);
        assert_eq!(s.ranges().len(), 2);
        assert_eq!(s.cursor(), Some(p(9, 9)));
        assert!(s.contains(9, 9));
        s.click_cell(p(9, 9), false, true);
        assert_eq!(s.ranges().len(), 1);
        assert!(!s.contains(9, 9));

        // A plain click starts over.
        s.click_cell(p(0, 0), false, false);
        assert_eq!(s.ranges(), &[CellRange::single(p(0, 0))]);
    }

    #[test]
    fn extend_reports_change() {
        let mut s = Selection::new(3);
        assert!(s.extend_to(p(1, 1)));
        assert!(!s.extend_to(p(1, 1)));
        assert!(s.extend_to(p(4, 2)));
        assert_eq!(s.cursor(), Some(p(1, 1)));
    }

    #[test]
    fn whole_rows() {
        let mut s = Selection::new(4);
        s.click_row(10, false, false);
        assert!(s.is_whole_rows());
        assert!(s.is_whole_row(10));
        assert!(!s.is_whole_row(11));
        s.click_row(20, true, false);
        assert_eq!(s.row_spans(), vec![10..=20]);
        assert_eq!(s.row_count(), 11);
        s.click_row(30, false, true);
        assert_eq!(s.row_spans(), vec![10..=20, 30..=30]);
        assert!(s.is_whole_rows());
        assert_eq!(s.rows().collect::<Vec<_>>(), (10..=20).chain([30]).collect::<Vec<_>>());

        // A cell range is not whole rows, even if one of the rows is.
        s.click_cell(p(1, 1), false, true);
        assert!(!s.is_whole_rows());

        // Two half rows that together cover a row make it whole.
        let mut s = Selection::new(4);
        s.set_ranges(vec![CellRange::new(p(3, 0), p(3, 1)), CellRange::new(p(3, 2), p(3, 3))]);
        assert!(s.is_whole_row(3));
        assert!(!s.is_whole_rows());
    }

    #[test]
    fn huge_selection_is_cheap() {
        let mut s = Selection::new(30);
        s.select_all(100_000_000, 30);
        assert!(s.is_whole_rows());
        assert_eq!(s.row_count(), 100_000_000);
        assert_eq!(s.cell_count(), 3_000_000_000);
        assert_eq!(s.rows().nth(99_999_999), Some(99_999_999));
        assert!(s.contains(99_999_999, 29));
        assert_eq!(s.columns().len(), 30);
    }

    #[test]
    fn overlapping_cells_count_once() {
        let mut s = Selection::new(10);
        s.set_ranges(vec![CellRange::new(p(0, 0), p(3, 3)), CellRange::new(p(2, 2), p(5, 5))]);
        // 16 + 16 - 4 overlapping.
        assert_eq!(s.cell_count(), 28);
        assert_eq!(s.columns(), (0..=5).collect::<Vec<_>>());
        assert_eq!(s.row_spans(), vec![0..=5]);
        // Touching spans merge.
        s.set_ranges(vec![CellRange::new(p(0, 0), p(1, 0)), CellRange::new(p(2, 4), p(3, 4))]);
        assert_eq!(s.row_spans(), vec![0..=3]);
        assert_eq!(s.columns(), vec![0, 4]);
        assert_eq!(s.cell_count(), 4);
    }

    #[test]
    fn columns_and_widening() {
        let mut s = Selection::new(5);
        s.click_column(2, 1000, false, false);
        assert_eq!(s.bounds(), Some(Bounds { top: 0, bottom: 999, left: 2, right: 2 }));
        s.click_column(4, 1000, true, false);
        assert_eq!(s.columns(), vec![2, 3, 4]);

        s.select_cell(p(7, 1));
        s.extend_to(p(9, 2));
        s.widen_to_rows();
        assert!(s.is_whole_rows());
        assert_eq!(s.row_spans(), vec![7..=9]);
        s.select_cell(p(7, 1));
        s.widen_to_columns(50);
        assert_eq!(s.bounds(), Some(Bounds { top: 0, bottom: 49, left: 1, right: 1 }));
    }

    #[test]
    fn clamping() {
        let mut s = Selection::new(5);
        s.set_ranges(vec![CellRange::new(p(0, 0), p(10, 10)), CellRange::single(p(50, 0))]);
        s.clamp(20, 4);
        assert_eq!(s.ranges(), &[CellRange::new(p(0, 0), p(10, 3))]);
        s.clamp(0, 4);
        assert!(s.is_empty());
        s.select_all(0, 3);
        assert!(s.is_empty());
    }
}
