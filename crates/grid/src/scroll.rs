//! Scroll maths.
//!
//! The vertical position is kept as a row index plus a pixel offset into that row, never as one
//! `f32` pixel offset: 100 million rows of 26 px is 2.6 billion pixels, where an `f32` can no longer
//! tell one pixel (or even one row) from the next. Anything that needs pixels works in `f64`.

/// The vertical scroll position: the row at the top of the view and how many pixels of it are
/// scrolled out above. `offset` is always in `0.0..row_height`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RowScroll {
    pub row: u64,
    pub offset: f32,
}

impl RowScroll {
    pub const TOP: RowScroll = RowScroll { row: 0, offset: 0.0 };

    pub fn new(row: u64, offset: f32) -> Self {
        Self { row, offset }
    }

    /// Pixels from the top of the content.
    pub fn to_px(self, row_height: f32) -> f64 {
        self.row as f64 * row_height as f64 + self.offset as f64
    }

    /// The position `px` pixels from the top of the content.
    pub fn from_px(px: f64, row_height: f32) -> Self {
        let rh = row_height as f64;
        if px.is_nan() || px <= 0.0 || rh <= 0.0 {
            return Self::TOP;
        }
        let row = (px / rh).floor();
        let mut offset = (px - row * rh) as f32;
        let mut row = row as u64;
        if offset >= row_height {
            row += 1;
            offset = 0.0;
        }
        Self { row, offset: offset.max(0.0) }
    }

    /// Moved by `delta` pixels (positive is down), clamped to `0..=max`.
    ///
    /// Works relative to the current row, so precision does not depend on how far down we are.
    pub fn scrolled_by(self, delta: f64, row_height: f32, max: RowScroll) -> Self {
        let rh = row_height as f64;
        if rh <= 0.0 {
            return Self::TOP;
        }
        let local = self.offset as f64 + delta;
        let rows = (local / rh).floor();
        let offset = (local - rows * rh) as f32;
        let row = if rows < 0.0 {
            let back = (-rows) as u64;
            if back > self.row {
                return Self::TOP;
            }
            self.row - back
        } else {
            self.row.saturating_add(rows as u64)
        };
        let mut out = Self { row, offset: offset.clamp(0.0, row_height) };
        if out.offset >= row_height {
            out.row = out.row.saturating_add(1);
            out.offset = 0.0;
        }
        out.min(max)
    }

    /// The earlier of the two positions.
    pub fn min(self, other: RowScroll) -> Self {
        if (self.row, self.offset) <= (other.row, other.offset) { self } else { other }
    }

    /// The furthest the view can scroll: the last row's bottom at the bottom of the view.
    pub fn max_for(rows: u64, row_height: f32, viewport: f32) -> Self {
        let content = rows as f64 * row_height as f64;
        Self::from_px((content - viewport as f64).max(0.0), row_height)
    }

    /// The smallest scroll that brings rows `row` fully into a view `viewport` pixels high.
    /// `None` when it already is.
    pub fn revealing(self, row: u64, row_height: f32, viewport: f32) -> Option<Self> {
        let top = row as f64 * row_height as f64;
        let bottom = top + row_height as f64;
        let cur = self.to_px(row_height);
        if top < cur {
            Some(Self::new(row, 0.0))
        } else if bottom > cur + viewport as f64 {
            Some(Self::from_px(bottom - viewport as f64, row_height))
        } else {
            None
        }
    }
}

/// The smallest horizontal offset that brings `left..right` into a view `viewport` wide, keeping
/// the left edge in view if the span is wider than the view.
pub fn reveal_x(scroll_x: f64, left: f64, right: f64, viewport: f64) -> f64 {
    if left < scroll_x {
        left
    } else if right > scroll_x + viewport {
        (right - viewport).min(left)
    } else {
        scroll_x
    }
}

/// Where a scrollbar thumb sits on its track, both relative to the track start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thumb {
    pub start: f32,
    pub len: f32,
}

impl Thumb {
    /// The thumb for content `content` long seen through `viewport`, scrolled `offset` in, on a track
    /// `track` long. The thumb is never shorter than `min_len` (or the track). `None` when everything fits.
    pub fn new(track: f32, viewport: f64, content: f64, offset: f64, min_len: f32) -> Option<Thumb> {
        if content <= viewport || track <= 0.0 {
            return None;
        }
        let len = ((track as f64 * viewport / content) as f32).max(min_len.min(track)).min(track);
        let max_offset = content - viewport;
        let t = (offset / max_offset).clamp(0.0, 1.0);
        Some(Thumb { start: ((track - len) as f64 * t) as f32, len })
    }

    /// The scroll offset that puts the thumb's start at `start` on a track `track` long.
    pub fn offset_at(start: f32, len: f32, track: f32, viewport: f64, content: f64) -> f64 {
        let room = (track - len) as f64;
        let max_offset = (content - viewport).max(0.0);
        if room <= 0.0 {
            return 0.0;
        }
        (start as f64 / room).clamp(0.0, 1.0) * max_offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RH: f32 = 26.0;

    #[test]
    fn px_roundtrip_at_100m_rows() {
        let rows = 100_000_000u64;
        for row in [0, 1, 12_345, 50_000_000, rows - 1] {
            for offset in [0.0, 0.5, 13.25, 25.75] {
                let s = RowScroll::new(row, offset);
                let back = RowScroll::from_px(s.to_px(RH), RH);
                assert_eq!(back.row, row);
                assert!((back.offset - offset).abs() < 1e-3, "{row} {offset} -> {back:?}");
            }
        }
        // An f32 cannot even tell these two rows apart; we can.
        let a = RowScroll::new(99_999_998, 0.0).to_px(RH);
        let b = RowScroll::new(99_999_999, 0.0).to_px(RH);
        assert_eq!(b - a, 26.0);
        assert_eq!(a as f32, b as f32);
    }

    #[test]
    fn scrolling_by_pixels_is_exact_far_down() {
        let rows = 100_000_000u64;
        let max = RowScroll::max_for(rows, RH, 1000.0);
        let mut s = RowScroll::new(80_000_000, 0.0);
        // A hundred small trackpad steps down then back up return exactly.
        for _ in 0..100 {
            s = s.scrolled_by(3.7, RH, max);
        }
        assert_eq!(s.row, 80_000_014);
        assert!((s.offset - 6.0).abs() < 1e-3, "{s:?}");
        for _ in 0..100 {
            s = s.scrolled_by(-3.7, RH, max);
        }
        assert_eq!(s.row, 80_000_000);
        assert!(s.offset.abs() < 1e-3);

        // Clamped at both ends.
        assert_eq!(RowScroll::new(2, 3.0).scrolled_by(-1e9, RH, max), RowScroll::TOP);
        assert_eq!(s.scrolled_by(1e12, RH, max), max);
    }

    #[test]
    fn max_scroll() {
        // 1000 px view over 100M rows: the last row ends exactly at the bottom of the view.
        let max = RowScroll::max_for(100_000_000, RH, 1000.0);
        assert_eq!(max.to_px(RH) + 1000.0, 100_000_000.0 * 26.0);
        assert_eq!(max.row, 99_999_961);
        assert!((max.offset - 14.0).abs() < 1e-3);
        // Content smaller than the view does not scroll.
        assert_eq!(RowScroll::max_for(10, RH, 1000.0), RowScroll::TOP);
    }

    #[test]
    fn growing_row_count_keeps_position() {
        let s = RowScroll::new(5_000, 7.0);
        let max_small = RowScroll::max_for(10_000, RH, 500.0);
        let max_big = RowScroll::max_for(20_000_000, RH, 500.0);
        assert_eq!(s.scrolled_by(0.0, RH, max_small), s);
        assert_eq!(s.scrolled_by(0.0, RH, max_big), s);
    }

    #[test]
    fn revealing_rows() {
        let s = RowScroll::new(100, 0.0);
        // Already visible.
        assert_eq!(s.revealing(105, RH, 260.0), None);
        // Above: goes to the top.
        assert_eq!(s.revealing(50, RH, 260.0), Some(RowScroll::new(50, 0.0)));
        // Below: its bottom at the bottom of the view.
        let r = s.revealing(200, RH, 260.0).unwrap();
        assert_eq!(r.to_px(RH) + 260.0, 201.0 * 26.0);
        // Far down a 100M-row result.
        let r = s.revealing(99_999_999, RH, 1000.0).unwrap();
        assert_eq!(r, RowScroll::max_for(100_000_000, RH, 1000.0));
    }

    #[test]
    fn horizontal_reveal() {
        assert_eq!(reveal_x(100.0, 50.0, 80.0, 300.0), 50.0);
        assert_eq!(reveal_x(100.0, 150.0, 200.0, 300.0), 100.0);
        assert_eq!(reveal_x(100.0, 350.0, 450.0, 300.0), 150.0);
        // Wider than the view: its left edge wins.
        assert_eq!(reveal_x(0.0, 500.0, 1000.0, 300.0), 500.0);
    }

    #[test]
    fn thumb_mapping() {
        // Everything fits: no thumb.
        assert_eq!(Thumb::new(500.0, 1000.0, 800.0, 0.0, 24.0), None);

        // Proportional thumb.
        let t = Thumb::new(500.0, 500.0, 1000.0, 0.0, 24.0).unwrap();
        assert_eq!(t, Thumb { start: 0.0, len: 250.0 });
        let t = Thumb::new(500.0, 500.0, 1000.0, 500.0, 24.0).unwrap();
        assert_eq!(t, Thumb { start: 250.0, len: 250.0 });

        // 100M rows: the thumb is held at its minimum size and still reaches both ends.
        let content = 100_000_000.0 * 26.0;
        let t = Thumb::new(1000.0, 1000.0, content, 0.0, 24.0).unwrap();
        assert_eq!(t.len, 24.0);
        let max = content - 1000.0;
        let t = Thumb::new(1000.0, 1000.0, content, max, 24.0).unwrap();
        assert_eq!(t.start + t.len, 1000.0);

        // Dragging the thumb maps back to the offset it shows.
        for frac in [0.0, 0.25, 0.5, 0.999, 1.0] {
            let offset = max * frac;
            let t = Thumb::new(1000.0, 1000.0, content, offset, 24.0).unwrap();
            let back = Thumb::offset_at(t.start, t.len, 1000.0, 1000.0, content);
            // One thumb pixel is ~100k rows here; f32 thumb positions resolve to well under a pixel.
            assert!((back - offset).abs() / content < 1e-6, "{frac}: {back} vs {offset}");
        }
        // Dragged past either end, clamped.
        assert_eq!(Thumb::offset_at(-50.0, 24.0, 1000.0, 1000.0, content), 0.0);
        assert_eq!(Thumb::offset_at(5000.0, 24.0, 1000.0, 1000.0, content), max);
    }
}
