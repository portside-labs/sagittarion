//! Column widths: measured once from the header and a sample of rows, with the real fonts.

use std::ops::Range;

use egui::FontId;
use egui::epaint::text::FontsView;
use sag_core::ValueKind;

use crate::state::GridState;
use crate::style::GridStyle;
use crate::text::{CellClass, preview, text_width};
use crate::{ColumnHeader, GridModel};

/// Rows from the top sampled when sizing columns (the visible rows are measured too).
pub(crate) const SAMPLE_ROWS: u64 = 200;

/// Space between header parts (key, name, sort arrow, type glyph).
pub(crate) const HEADER_GAP: f32 = 5.0;
pub(crate) const KEY_ICON_W: f32 = 11.0;
pub(crate) const SORT_ARROW_W: f32 = 8.0;
pub(crate) const BADGE_H: f32 = 16.0;
pub(crate) const BADGE_MIN_W: f32 = 18.0;
pub(crate) const BADGE_PAD: f32 = 4.0;

/// Character advances for one font, with the ASCII ones looked up once.
pub(crate) struct Advances {
    font: FontId,
    ascii: [f32; 128],
}

impl Advances {
    pub fn new(f: &mut FontsView<'_>, font: &FontId) -> Self {
        let mut ascii = [0.0; 128];
        for (i, a) in ascii.iter_mut().enumerate().skip(32) {
            *a = f.glyph_width(font, i as u8 as char);
        }
        Self { font: font.clone(), ascii }
    }

    pub fn width(&self, f: &mut FontsView<'_>, text: &str, limit: f32) -> f32 {
        text_width(text, limit, |c| {
            let u = c as u32;
            if u < 128 { self.ascii[u as usize] } else { f.glyph_width(&self.font, c) }
        })
    }
}

/// The fonts a column's cells are drawn in.
pub(crate) struct CellFonts {
    pub cell: Advances,
    pub null: Advances,
    pub bytes: Advances,
    pub header: Advances,
    pub type_glyph: Advances,
    /// Space a cell needs besides its text: padding on both sides and the grid line.
    pub cell_extra: f32,
}

impl CellFonts {
    pub fn new(f: &mut FontsView<'_>, style: &GridStyle) -> Self {
        Self {
            cell: Advances::new(f, &style.cell_font),
            null: Advances::new(f, &style.null_font),
            bytes: Advances::new(f, &style.bytes_font),
            header: Advances::new(f, &style.header_font),
            type_glyph: Advances::new(f, &style.type_font),
            cell_extra: 2.0 * style.cell_padding + 1.0,
        }
    }
}

/// Whether the header's type glyph is drawn as an icon rather than text.
pub(crate) fn kind_icon(kind: ValueKind) -> bool {
    matches!(kind, ValueKind::Bool | ValueKind::Date | ValueKind::Time | ValueKind::Timestamp | ValueKind::Interval)
}

/// Width of the type badge at the right of a header.
pub(crate) fn badge_width(f: &mut FontsView<'_>, fonts: &CellFonts, kind: ValueKind) -> f32 {
    if kind_icon(kind) {
        BADGE_MIN_W
    } else {
        (fonts.type_glyph.width(f, kind.glyph(), 100.0) + 2.0 * BADGE_PAD).max(BADGE_MIN_W)
    }
}

/// Width a header needs to show everything: key, name, room for a sort arrow and the type badge.
pub(crate) fn header_width(f: &mut FontsView<'_>, fonts: &CellFonts, style: &GridStyle, h: &ColumnHeader<'_>) -> f32 {
    let mut w = 2.0 * style.cell_padding + 1.0;
    if h.key {
        w += KEY_ICON_W + HEADER_GAP;
    }
    w += fonts.header.width(f, h.name, 2000.0);
    w += HEADER_GAP + SORT_ARROW_W;
    w += HEADER_GAP + badge_width(f, fonts, h.kind);
    w
}

/// Width the cells of `col` in `rows` need, padding included.
fn content_width(
    f: &mut FontsView<'_>,
    fonts: &CellFonts,
    model: &dyn GridModel,
    col: usize,
    rows: impl Iterator<Item = u64>,
    limit: f32,
    buf: &mut String,
) -> f32 {
    let pad = fonts.cell_extra;
    let mut best: f32 = 0.0;
    let text_limit = limit - pad;
    for row in rows {
        let class = preview(model.cell(row, col), 400, buf);
        let adv = match class {
            CellClass::Null => &fonts.null,
            CellClass::Bytes => &fonts.bytes,
            _ => &fonts.cell,
        };
        let w = adv.width(f, buf, text_limit);
        best = best.max(w);
        if best >= text_limit {
            break;
        }
    }
    // Whole points plus one: column edges snap to pixels, and a width that fits the text exactly could
    // lose the fraction and cut the last character.
    (best + pad).ceil() + 1.0
}

/// Rows sampled for a column: the first [`SAMPLE_ROWS`] and the visible ones.
fn sample(rows: u64, visible: &Range<u64>) -> impl Iterator<Item = u64> + use<> {
    let top = 0..rows.min(SAMPLE_ROWS);
    let vis = visible.start.max(top.end).min(rows)..visible.end.min(rows);
    top.chain(vis)
}

/// Sizes columns that have no width yet, and widens automatically sized columns while the first
/// rows are still arriving. Columns already sized keep their width when more rows stream in.
pub(crate) fn size_columns(
    ctx: &egui::Context,
    model: &dyn GridModel,
    state: &mut GridState,
    style: &GridStyle,
    visible: Range<u64>,
) {
    let cols = model.column_count();
    let rows = model.row_count();
    if state.widths.len() > cols {
        state.widths.truncate(cols);
        state.user_sized.truncate(cols);
    }
    let known = state.widths.len();
    let sample_end = rows.min(SAMPLE_ROWS);
    let grow = known > 0 && state.sampled_rows < sample_end;
    if known == cols && !grow {
        return;
    }
    let max = style.max_auto_column_width.max(style.min_column_width);
    let mut buf = std::mem::take(&mut state.scratch.text);
    ctx.fonts_mut(|f| {
        let fonts = CellFonts::new(f, style);
        if grow {
            let from = state.sampled_rows;
            for col in 0..known {
                if state.user_sized[col] {
                    continue;
                }
                let w = content_width(f, &fonts, model, col, from..sample_end, max, &mut buf);
                state.widths[col] = state.widths[col].max(w.clamp(style.min_column_width, max));
            }
        }
        for col in known..cols {
            let h = model.column(col);
            let head = header_width(f, &fonts, style, &h);
            let body = content_width(f, &fonts, model, col, sample(rows, &visible), max, &mut buf);
            state.widths.push(head.max(body).clamp(style.min_column_width, max));
            state.user_sized.push(false);
        }
    });
    state.scratch.text = buf;
    state.sampled_rows = sample_end;
}

/// The width that fits `col`'s header and content (sampled rows and visible ones), for a
/// double-click on its edge.
pub(crate) fn fit_column(
    ctx: &egui::Context,
    model: &dyn GridModel,
    style: &GridStyle,
    col: usize,
    visible: Range<u64>,
    buf: &mut String,
) -> f32 {
    let rows = model.row_count();
    let max = style.max_fit_column_width.max(style.min_column_width);
    ctx.fonts_mut(|f| {
        let fonts = CellFonts::new(f, style);
        let h = model.column(col);
        let head = header_width(f, &fonts, style, &h);
        let body = content_width(f, &fonts, model, col, sample(rows, &visible), max, buf);
        head.max(body).clamp(style.min_column_width, max)
    })
}

/// Width of the row-number column: as many digits as the row count has (at least two).
pub(crate) fn row_number_width(digit: f32, style: &GridStyle, rows: u64) -> f32 {
    let digits = rows.max(1).ilog10() + 1;
    (digits.max(2) as f32 * digit + 2.0 * style.row_number_padding + 1.0).ceil()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_number_width_follows_digits() {
        let s = GridStyle::charcoal();
        let w = |rows| row_number_width(7.0, &s, rows);
        assert_eq!(w(0), w(99));
        assert!(w(100) > w(99));
        assert_eq!(w(100_000_000) - w(10_000_000), 7.0);
        assert_eq!(w(99_999_999), 8.0 * 7.0 + 12.0 + 1.0);
    }

    #[test]
    fn samples_top_rows_and_visible_ones() {
        assert_eq!(sample(1000, &(0..40)).collect::<Vec<_>>(), (0..200).collect::<Vec<_>>());
        let s: Vec<u64> = sample(1_000_000, &(5000..5040)).collect();
        assert_eq!(s.len(), 240);
        assert_eq!(s[200], 5000);
        assert_eq!(sample(50, &(0..40)).count(), 50);
        assert_eq!(sample(0, &(0..40)).count(), 0);
        // Visible rows overlapping the sample are not measured twice.
        assert_eq!(sample(1000, &(150..250)).count(), 250);
    }
}
