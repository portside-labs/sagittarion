//! Painting: only what is in view, collected into a few shape lists and handed to egui at once.

use std::sync::Arc;

use egui::epaint::text::{FontsView, Galley, LayoutJob, TextFormat, TextWrapping};
use egui::{Align2, Color32, FontId, Pos2, Rect, Shape, Stroke, StrokeKind, Ui, pos2, vec2};
use sag_core::ValueKind;

use crate::glyphs::is_simple;
use crate::measure::{BADGE_H, BADGE_MIN_W, BADGE_PAD, HEADER_GAP, KEY_ICON_W, SORT_ARROW_W, kind_icon};
use crate::text::{CellClass, preview};
use crate::widget::{Geo, Hover, Run};
use crate::{CellState, RowState};

/// One point: grid lines are this thick.
const LINE: f32 = 1.0;

/// Lays out `text` on one line, cut with `…` at `max_w`. The colour is left as a placeholder so one
/// galley serves every state the cell is drawn in.
fn layout(f: &mut FontsView<'_>, text: &str, font: &FontId, italics: bool, max_w: f32) -> Arc<Galley> {
    let mut job = LayoutJob::single_section(
        text.to_owned(),
        TextFormat { font_id: font.clone(), color: Color32::PLACEHOLDER, italics, ..Default::default() },
    );
    job.wrap = TextWrapping::truncate_at_width(max_w.max(1.0));
    job.break_on_newline = false;
    f.layout_job(job)
}

fn hline(shapes: &mut Vec<Shape>, x0: f32, x1: f32, y: f32, color: Color32) {
    if x1 > x0 {
        shapes.push(Shape::rect_filled(Rect::from_min_max(pos2(x0, y), pos2(x1, y + LINE)), 0.0, color));
    }
}

fn vline(shapes: &mut Vec<Shape>, x: f32, y0: f32, y1: f32, color: Color32) {
    if y1 > y0 {
        shapes.push(Shape::rect_filled(Rect::from_min_max(pos2(x, y0), pos2(x + LINE, y1)), 0.0, color));
    }
}

pub(crate) fn paint(ui: &Ui, run: &mut Run<'_>, geo: &Geo, hover: &Hover, focused: bool) {
    let style = run.style;
    let model = run.model;
    let col_x = &run.col_x;
    let state = &mut *run.state;
    let sel = &state.selection;
    let painter = ui.painter();

    painter.rect_filled(geo.rect, 0.0, style.background);

    let mut body = std::mem::take(&mut state.scratch.body);
    let mut rn = std::mem::take(&mut state.scratch.rownums);
    let mut hd = std::mem::take(&mut state.scratch.header);
    let mut buf = std::mem::take(&mut state.scratch.text);
    let mut row_states = std::mem::take(&mut state.scratch.row_states);
    let mut kinds = std::mem::take(&mut state.scratch.kinds);
    let mut glyphs = std::mem::take(&mut state.scratch.glyphs);
    let mut text_mesh = egui::epaint::Mesh::default();
    text_mesh.reserve_triangles(state.scratch.text_triangles);
    let mut rn_mesh = egui::epaint::Mesh::default();
    body.clear();
    rn.clear();
    hd.clear();
    row_states.clear();
    kinds.clear();

    let rows = geo.vis_rows.clone();
    let cols = geo.vis_cols.clone();
    let row_h = geo.row_h;
    let pad = style.cell_padding;
    let single = sel.is_single_cell();
    let cursor = sel.cursor();
    let content_left = geo.col_left(col_x, 0).max(geo.body.left());
    let content_right = geo.cols_right(col_x);
    let rows_bottom = geo.rows_bottom();

    row_states.extend(rows.clone().map(|r| model.row_state(r)));
    kinds.extend(cols.clone().map(|c| model.column(c).kind));

    // ---- body: row and cell fills, selection wash
    for (i, row) in rows.clone().enumerate() {
        let top = geo.row_top(row);
        let r = Rect::from_x_y_ranges(content_left..=content_right, top..=top + row_h);
        match row_states[i] {
            RowState::New => body.push(Shape::rect_filled(r, 0.0, style.new_row_fill)),
            RowState::Deleted => body.push(Shape::rect_filled(r, 0.0, style.deleted_row_fill)),
            RowState::Normal => {}
        }
        if hover.row == Some(row) {
            body.push(Shape::rect_filled(r, 0.0, style.hover_row));
        }
        if single && cursor.is_some_and(|c| c.row == row) {
            body.push(Shape::rect_filled(r, 0.0, style.cursor_row));
        }
        for col in cols.clone() {
            match model.cell_state(row, col) {
                CellState::Normal => {}
                CellState::Edited => {
                    if row_states[i] == RowState::Normal {
                        body.push(Shape::rect_filled(geo.cell_rect(col_x, row, col), 0.0, style.dirty_fill));
                    }
                }
                CellState::Invalid => {
                    let cr = geo.cell_rect(col_x, row, col);
                    body.push(Shape::rect_filled(cr, 0.0, style.invalid_fill));
                    body.push(Shape::rect_stroke(
                        cr.shrink(0.5),
                        0.0,
                        Stroke::new(1.0, style.invalid_stroke),
                        StrokeKind::Inside,
                    ));
                }
            }
        }
    }
    if !single && !rows.is_empty() && !cols.is_empty() {
        let visible = crate::Bounds { top: rows.start, bottom: rows.end - 1, left: cols.start, right: cols.end - 1 };
        for range in sel.ranges() {
            if let Some(b) = range.bounds().intersect(visible) {
                let r = Rect::from_min_max(
                    pos2(geo.col_left(col_x, b.left), geo.row_top(b.top)),
                    pos2(geo.col_left(col_x, b.right + 1), geo.row_top(b.bottom + 1)),
                );
                body.push(Shape::rect_filled(r, 0.0, style.range_fill));
            }
        }
    }

    let rn_w = geo.rownums.width();
    let ctx = ui.ctx();
    ctx.fonts_mut(|f| {
        glyphs.begin(f, geo.ppp);
        let cell_face = glyphs.face(f, &style.cell_font);
        let bytes_face = glyphs.face(f, &style.bytes_font);
        let rn_face = glyphs.face(f, &style.row_number_font);

        // ---- body text
        let char_w = f.glyph_width(&style.cell_font, '0').max(1.0);
        for (i, row) in rows.clone().enumerate() {
            let top = geo.row_top(row);
            let deleted = row_states[i] == RowState::Deleted;
            for (j, col) in cols.clone().enumerate() {
                let left = geo.col_left(col_x, col);
                let right = geo.col_left(col_x, col + 1);
                let inner = right - left - 2.0 * pad - LINE;
                if inner < 4.0 {
                    continue;
                }
                // No more characters than could possibly show.
                let cap = ((inner / (char_w * 0.5)) as usize + 4).min(style.max_cell_chars);
                let class = preview(model.cell(row, col), cap, &mut buf);
                let (font, mut color, italics) = match class {
                    CellClass::Null => (&style.null_font, style.null_text, true),
                    CellClass::Bool => (&style.cell_font, style.bool_text, false),
                    CellClass::Number => (&style.cell_font, style.number_text, false),
                    CellClass::Text => (&style.cell_font, style.text, false),
                    CellClass::Bytes => (&style.bytes_font, style.bytes_text, false),
                };
                if deleted {
                    color = style.deleted_text;
                }
                let right_align = class == CellClass::Number || (class == CellClass::Text && kinds[j].is_numeric());
                // Most text goes glyph by glyph (see `glyphs`); NULL and booleans are the same few
                // strings every frame, which egui's own cache keeps.
                let face = match class {
                    CellClass::Text | CellClass::Number => Some(cell_face),
                    CellClass::Bytes => Some(bytes_face),
                    CellClass::Null | CellClass::Bool => None,
                };
                if let Some(face) = face.filter(|_| is_simple(&buf)) {
                    let w = glyphs.measure(f, face, &buf, inner);
                    let h = glyphs.height(face);
                    let x = if right_align { right - LINE - pad - w } else { left + pad };
                    let y = geo.snap(top + (row_h - h) * 0.5);
                    if deleted {
                        hline(&mut body, x, x + w, geo.snap(y + h * 0.55), color);
                    }
                    glyphs.place(f, &mut text_mesh, pos2(x, y), color);
                    continue;
                }
                let galley = layout(f, &buf, font, italics, inner);
                let size = galley.size();
                let x = if right_align { right - LINE - pad - size.x } else { left + pad };
                let y = geo.snap(top + (row_h - size.y) * 0.5);
                if deleted {
                    let mid = geo.snap(y + size.y * 0.55);
                    hline(&mut body, x, x + size.x, mid, color);
                }
                body.push(Shape::galley(pos2(x, y), galley, color));
            }
        }
        state.scratch.text_triangles = text_mesh.indices.len() / 3;
        body.extend(glyphs.shape(&mut text_mesh, geo.body));

        // ---- row numbers
        let rn_pad = style.row_number_padding;
        for (i, row) in rows.clone().enumerate() {
            let top = geo.row_top(row);
            let selected = if single {
                cursor.is_some_and(|c| c.row == row)
            } else {
                sel.ranges().iter().any(|r| {
                    let b = r.bounds();
                    b.top <= row && row <= b.bottom
                })
            };
            let r = Rect::from_min_max(pos2(geo.rownums.left(), top), pos2(geo.rownums.right(), top + row_h));
            let color = if selected {
                rn.push(Shape::rect_filled(r, 0.0, style.selected_header_background));
                style.selected_header_text
            } else {
                style.row_number_text
            };
            buf.clear();
            if row_states[i] == RowState::New {
                buf.push('+');
            } else {
                use std::fmt::Write as _;
                let _ = write!(buf, "{}", row + 1);
            }
            let w = glyphs.measure(f, rn_face, &buf, rn_w);
            let h = glyphs.height(rn_face);
            let x = geo.snap(r.right() - LINE - rn_pad - w);
            let y = geo.snap(top + (row_h - h) * 0.5);
            glyphs.place(f, &mut rn_mesh, pos2(x, y), color);
            hline(&mut rn, r.left(), r.right(), top + row_h - LINE, style.grid_line);
        }
        rn.extend(glyphs.shape(&mut rn_mesh, geo.rownums));

        // ---- header
        let hy = geo.header;
        for col in cols.clone() {
            let h = model.column(col);
            let left = geo.col_left(col_x, col);
            let right = geo.col_left(col_x, col + 1);
            let r = Rect::from_min_max(pos2(left, hy.top()), pos2(right, hy.bottom()));
            let selected = !single
                && sel.ranges().iter().any(|rg| {
                    let b = rg.bounds();
                    b.left <= col && col <= b.right
                });
            if selected {
                hd.push(Shape::rect_filled(r, 0.0, style.selected_header_background));
            }
            let cy = r.center().y;
            let mut x = left + pad;
            let end = right - LINE - pad;

            // Type badge at the right.
            let glyph = h.kind.glyph();
            let badge_w = if kind_icon(h.kind) {
                BADGE_MIN_W
            } else {
                let g = layout(f, glyph, &style.type_font, false, 100.0);
                let w = (g.size().x + 2.0 * BADGE_PAD).max(BADGE_MIN_W);
                if end - x > w + 20.0 {
                    let br = Rect::from_min_max(pos2(end - w, cy - BADGE_H * 0.5), pos2(end, cy + BADGE_H * 0.5));
                    hd.push(Shape::rect_filled(br, 4.0, style.type_background));
                    let gs = g.size();
                    let gp = pos2(geo.snap(br.center().x - gs.x * 0.5), geo.snap(br.center().y - gs.y * 0.5));
                    hd.push(Shape::galley(gp, g, style.type_text));
                }
                w
            };
            let show_badge = end - x > badge_w + 20.0;
            if show_badge && kind_icon(h.kind) {
                let br = Rect::from_min_max(pos2(end - badge_w, cy - BADGE_H * 0.5), pos2(end, cy + BADGE_H * 0.5));
                hd.push(Shape::rect_filled(br, 4.0, style.type_background));
                kind_glyph_icon(&mut hd, h.kind, br.center(), style.type_text);
            }
            let name_end = if show_badge { end - badge_w - HEADER_GAP } else { end };

            if h.key && name_end - x > KEY_ICON_W + 12.0 {
                key_icon(&mut hd, pos2(x, cy), style.key_icon);
                x += KEY_ICON_W + HEADER_GAP;
            }
            let sorted = run.sort.filter(|&(c, _)| c == col);
            let arrow_room = if sorted.is_some() { SORT_ARROW_W + HEADER_GAP } else { 0.0 };
            let name_w = name_end - x - arrow_room;
            let text_color = if hover.header == Some(col) { style.header_text_hover } else { style.header_text };
            let mut name_right = x;
            if name_w > 6.0 {
                let g = layout(f, h.name, &style.header_font, false, name_w);
                let size = g.size();
                name_right = x + size.x;
                hd.push(Shape::galley(pos2(geo.snap(x), geo.snap(cy - size.y * 0.5)), g, text_color));
            }
            if let Some((_, desc)) = sorted
                && name_end - name_right >= SORT_ARROW_W
            {
                let ax = name_right + HEADER_GAP;
                sort_arrow(
                    &mut hd,
                    Rect::from_center_size(pos2(ax + SORT_ARROW_W * 0.5, cy), vec2(SORT_ARROW_W, 5.0)),
                    desc,
                    style.sort_arrow,
                );
            }
            vline(&mut hd, right - LINE, hy.top(), hy.bottom(), style.grid_line);
        }
        glyphs.end(f);
    });

    // ---- body: grid lines and the cursor
    if !rows.is_empty() {
        for col in cols.clone() {
            vline(&mut body, geo.col_left(col_x, col + 1) - LINE, geo.body.top(), rows_bottom, style.grid_line);
        }
        for row in rows.clone() {
            hline(&mut body, content_left, content_right, geo.row_top(row + 1) - LINE, style.grid_line);
        }
    }
    if let Some(c) = cursor
        && rows.contains(&c.row)
        && cols.contains(&c.col)
    {
        let color = if focused { style.cursor_outline } else { style.cursor_outline_unfocused };
        body.push(Shape::rect_stroke(
            geo.cell_rect(col_x, c.row, c.col),
            0.0,
            Stroke::new(2.0, color),
            StrokeKind::Inside,
        ));
    }

    // ---- row-number column background and border
    let rn_bg = Rect::from_min_max(geo.rownums.min, pos2(geo.rownums.right(), rows_bottom.max(geo.rownums.top())));
    painter.with_clip_rect(geo.rownums).rect_filled(rn_bg, 0.0, style.row_number_background);
    vline(&mut rn, geo.rownums.right() - LINE, geo.rownums.top(), rows_bottom, style.grid_line);

    // ---- header background, edges
    let header_painter = painter.with_clip_rect(geo.header);
    header_painter.rect_filled(geo.header, 0.0, style.header_background);
    hline(&mut hd, geo.header.left(), geo.header.right(), geo.header.bottom() - LINE, style.grid_line);
    if let Some(c) = hover.edge
        && c < geo.cols
    {
        let x = geo.col_left(col_x, c + 1);
        let r = Rect::from_min_max(pos2(x - 2.0, geo.header.top()), pos2(x + 1.0, geo.header.bottom()));
        hd.push(Shape::rect_filled(r, 0.0, style.resize_handle));
    }

    painter.with_clip_rect(geo.body).extend(body.drain(..));
    painter.with_clip_rect(geo.rownums).extend(rn.drain(..));
    header_painter.extend(hd.drain(..));

    // ---- corner
    let corner = painter.with_clip_rect(geo.corner);
    corner.rect_filled(geo.corner, 0.0, style.row_number_background);
    corner.rect_filled(
        Rect::from_min_max(pos2(geo.corner.right() - LINE, geo.corner.top()), geo.corner.max),
        0.0,
        style.grid_line,
    );
    corner.rect_filled(
        Rect::from_min_max(pos2(geo.corner.left(), geo.corner.bottom() - LINE), geo.corner.max),
        0.0,
        style.grid_line,
    );

    // ---- empty result
    if geo.rows == 0 && geo.cols > 0 {
        painter.with_clip_rect(geo.body).text(
            pos2(geo.body.center().x, geo.body.top() + 40.0),
            Align2::CENTER_TOP,
            run.empty_text,
            style.header_font.clone(),
            style.empty_text,
        );
    }

    // ---- scrollbars
    let t = |id: &str, on: bool| ctx.animate_bool_with_time(run.id.with(id), on, 0.12);
    if let Some((track, th)) = geo.vthumb() {
        let a = t("vbar", hover.vbar);
        let w = egui::lerp(style.scrollbar_thumb..=style.scrollbar_thumb_hover, a);
        let cx = track.center().x;
        let r = Rect::from_min_max(
            pos2(cx - w * 0.5, track.top() + th.start),
            pos2(cx + w * 0.5, track.top() + th.start + th.len),
        );
        painter.rect_filled(r, w * 0.5, style.scrollbar.lerp_to_gamma(style.scrollbar_hover, a));
    }
    if let Some((track, th)) = geo.hthumb() {
        let a = t("hbar", hover.hbar);
        let w = egui::lerp(style.scrollbar_thumb..=style.scrollbar_thumb_hover, a);
        let cy = track.center().y;
        let r = Rect::from_min_max(
            pos2(track.left() + th.start, cy - w * 0.5),
            pos2(track.left() + th.start + th.len, cy + w * 0.5),
        );
        painter.rect_filled(r, w * 0.5, style.scrollbar.lerp_to_gamma(style.scrollbar_hover, a));
    }

    state.scratch.body = body;
    state.scratch.rownums = rn;
    state.scratch.header = hd;
    state.scratch.text = buf;
    state.scratch.row_states = row_states;
    state.scratch.kinds = kinds;
    state.scratch.glyphs = glyphs;
}

/// ▲ or ▼ in `r`.
fn sort_arrow(shapes: &mut Vec<Shape>, r: Rect, descending: bool, color: Color32) {
    let pts = if descending {
        vec![r.left_top(), r.right_top(), r.center_bottom()]
    } else {
        vec![r.left_bottom(), r.center_top(), r.right_bottom()]
    };
    shapes.push(Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// A small key, its bow at `left` (vertically centred on it), 11 points wide.
fn key_icon(shapes: &mut Vec<Shape>, left: Pos2, color: Color32) {
    let s = Stroke::new(1.3, color);
    let c = pos2(left.x + 3.0, left.y);
    shapes.push(Shape::circle_stroke(c, 2.6, s));
    shapes.push(Shape::line_segment([pos2(c.x + 2.6, c.y), pos2(left.x + KEY_ICON_W, c.y)], s));
    shapes.push(Shape::line_segment([pos2(left.x + 8.5, c.y), pos2(left.x + 8.5, c.y + 2.6)], s));
    shapes.push(Shape::line_segment([pos2(left.x + 10.6, c.y), pos2(left.x + 10.6, c.y + 2.0)], s));
}

/// The type glyphs fonts may lack, drawn: ◐ for booleans, a calendar for dates, a clock for times.
fn kind_glyph_icon(shapes: &mut Vec<Shape>, kind: ValueKind, c: Pos2, color: Color32) {
    let s = Stroke::new(1.0, color);
    match kind {
        ValueKind::Bool => {
            let r = 4.0;
            shapes.push(Shape::circle_stroke(c, r, s));
            let pts: Vec<Pos2> = (0..=12)
                .map(|i| {
                    let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / 12.0;
                    pos2(c.x + r * a.cos(), c.y - r * a.sin())
                })
                .collect();
            shapes.push(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        ValueKind::Date | ValueKind::Timestamp => {
            let r = Rect::from_center_size(c, vec2(9.0, 8.5));
            shapes.push(Shape::rect_stroke(r, 1.5, s, StrokeKind::Inside));
            shapes.push(Shape::rect_filled(Rect::from_min_max(r.min, pos2(r.right(), r.top() + 2.5)), 1.0, color));
            shapes.push(Shape::line_segment(
                [pos2(r.left() + 2.5, r.top() - 1.2), pos2(r.left() + 2.5, r.top() + 1.0)],
                s,
            ));
            shapes.push(Shape::line_segment(
                [pos2(r.right() - 2.5, r.top() - 1.2), pos2(r.right() - 2.5, r.top() + 1.0)],
                s,
            ));
        }
        _ => {
            shapes.push(Shape::circle_stroke(c, 4.0, s));
            shapes.push(Shape::line_segment([c, pos2(c.x, c.y - 2.6)], s));
            shapes.push(Shape::line_segment([c, pos2(c.x + 2.2, c.y)], s));
        }
    }
}
