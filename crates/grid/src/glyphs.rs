//! Fast single-line text for cells and row numbers.
//!
//! egui shapes every new string with harfrust, which compiles a shaping plan per call: about 10 µs
//! a string, so a screen of new cells (scrolling far, dragging the scrollbar across fifty million
//! rows) costs several milliseconds. Cell text rarely needs shaping, though: it is Latin, Greek,
//! Cyrillic, CJK, digits and punctuation, one glyph per character. So each character is laid out
//! once by egui (at each of the four sub-pixel offsets egui renders glyphs at) and kept; a cell's
//! text is then just those glyphs copied side by side into one mesh for the whole frame, handed to
//! egui as a single galley so the font texture's coordinates are resolved as usual.
//!
//! Text that needs real shaping (combining marks, right-to-left and Indic scripts, emoji, control
//! characters) goes through egui's own layout instead; [`is_simple`] decides.

use std::collections::HashMap;
use std::sync::Arc;

use egui::epaint::text::{FontsView, Galley, LayoutJob, PlacedRow, TextFormat, TextOptions};
use egui::epaint::{Mesh, Vertex};
use egui::{Color32, FontId, Pos2, Rect, Shape};

/// Sub-pixel positions a glyph is drawn at (as egui does).
const BINS: usize = 4;

/// Whether a character draws as one glyph that needs no shaping with its neighbours.
fn simple_char(c: char) -> bool {
    match c as u32 {
        0x20..=0x7E | 0xA0..=0x2FF => true,
        // Greek, Cyrillic, Armenian.
        0x370..=0x58F => true,
        // General punctuation (not the zero-width and direction controls), super/subscripts,
        // currency, letterlike symbols, arrows, maths, technical, box drawing, shapes, dingbats.
        0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F => false,
        0x2000..=0x2BFF => true,
        // CJK punctuation, kana, ideographs, Hangul syllables, full-width forms.
        0x3000..=0x9FFF | 0xAC00..=0xD7A3 | 0xFF01..=0xFFEF => true,
        _ => false,
    }
}

/// Whether `text` can be drawn glyph by glyph (see the module docs).
pub(crate) fn is_simple(text: &str) -> bool {
    text.chars().all(simple_char)
}

/// One character, laid out by egui at one sub-pixel offset.
struct Sprite {
    advance: f32,
    /// Relative to the pen position, rounded down to a whole pixel; uv in font-texture pixels.
    vertices: Box<[Vertex]>,
    indices: Box<[u32]>,
}

struct Face {
    font: FontId,
    /// Height of a line, as egui lays it out.
    height: f32,
    ascii: Vec<Option<Sprite>>,
    other: HashMap<(char, u8), Sprite>,
}

/// One measured line: each character with its pen position and advance.
#[derive(Clone, Copy)]
struct Placed {
    c: char,
    x: f32,
    advance: f32,
}

/// The glyph cache, and the line being placed.
#[derive(Default)]
pub(crate) struct Glyphs {
    ppp: f32,
    fill: f32,
    options: Option<TextOptions>,
    faces: Vec<Face>,
    /// A galley of ours, cloned to carry the frame's glyphs to egui.
    template: Option<Arc<Galley>>,
    line: Vec<Placed>,
    line_face: usize,
}

fn make_sprite(f: &mut FontsView<'_>, font: &FontId, c: char, bin: usize, ppp: f32) -> (Sprite, Arc<Galley>) {
    let mut job = LayoutJob::default();
    let mut utf8 = [0u8; 4];
    let lead = bin as f32 / (BINS as f32 * ppp);
    job.append(
        c.encode_utf8(&mut utf8),
        lead,
        TextFormat { font_id: font.clone(), color: Color32::PLACEHOLDER, ..Default::default() },
    );
    job.break_on_newline = false;
    let galley = f.layout_job(job);
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut advance = 0.0;
    for row in &galley.rows {
        let base = vertices.len() as u32;
        let offset = row.pos.to_vec2();
        vertices.extend(row.visuals.mesh.vertices.iter().map(|v| Vertex { pos: v.pos + offset, ..*v }));
        indices.extend(row.visuals.mesh.indices.iter().map(|i| i + base));
        advance += row.glyphs.iter().map(|g| g.advance_width).sum::<f32>();
    }
    (Sprite { advance, vertices: vertices.into(), indices: indices.into() }, galley)
}

impl Glyphs {
    /// Starts a frame: forgets every glyph if the font texture was rebuilt (egui clears it when
    /// full, and when fonts or text options change) or the scale changed.
    pub fn begin(&mut self, f: &mut FontsView<'_>, ppp: f32) {
        let fill = f.font_atlas_fill_ratio();
        let options = *f.options();
        if ppp != self.ppp || fill < self.fill || self.options != Some(options) {
            self.faces.clear();
            self.template = None;
        }
        self.ppp = ppp;
        self.fill = fill;
        self.options = Some(options);
    }

    /// Ends a frame (after the last glyph was placed).
    pub fn end(&mut self, f: &mut FontsView<'_>) {
        self.fill = f.font_atlas_fill_ratio();
    }

    /// The slot of a font.
    pub fn face(&mut self, f: &mut FontsView<'_>, font: &FontId) -> usize {
        if let Some(i) = self.faces.iter().position(|face| &face.font == font) {
            return i;
        }
        let (_, galley) = make_sprite(f, font, ' ', 0, self.ppp);
        let mut ascii = Vec::new();
        ascii.resize_with(128 * BINS, || None);
        self.faces.push(Face { font: font.clone(), height: galley.size().y, ascii, other: HashMap::new() });
        self.template.get_or_insert(galley);
        self.faces.len() - 1
    }

    /// Height of a line in this font.
    pub fn height(&self, face: usize) -> f32 {
        self.faces[face].height
    }

    fn sprite<'a>(
        faces: &'a mut [Face],
        f: &mut FontsView<'_>,
        ppp: f32,
        face: usize,
        c: char,
        bin: usize,
    ) -> &'a Sprite {
        let face = &mut faces[face];
        let u = c as u32;
        if u < 128 {
            let slot = &mut face.ascii[u as usize * BINS + bin];
            if slot.is_none() {
                *slot = Some(make_sprite(f, &face.font, c, bin, ppp).0);
            }
            slot.as_ref().unwrap_or_else(|| unreachable!())
        } else {
            let font = &face.font;
            face.other.entry((c, bin as u8)).or_insert_with(|| make_sprite(f, font, c, bin, ppp).0)
        }
    }

    /// Lays out `text` (which [`is_simple`]) on one line, cut with `…` to fit `max_w`, ready for
    /// [`Glyphs::place`]. Returns its width.
    pub fn measure(&mut self, f: &mut FontsView<'_>, face: usize, text: &str, max_w: f32) -> f32 {
        let ppp = self.ppp;
        self.line.clear();
        self.line_face = face;
        let mut x = 0.0;
        let mut cut = false;
        for c in text.chars() {
            let advance = Self::sprite(&mut self.faces, f, ppp, face, c, 0).advance;
            if x + advance > max_w + 0.01 {
                cut = true;
                break;
            }
            self.line.push(Placed { c, x, advance });
            x += advance;
        }
        if cut {
            let ell = Self::sprite(&mut self.faces, f, ppp, face, '…', 0).advance;
            while let Some(last) = self.line.last() {
                if last.x + last.advance + ell <= max_w + 0.01 {
                    break;
                }
                self.line.pop();
            }
            x = self.line.last().map_or(0.0, |l| l.x + l.advance);
            if x + ell <= max_w + 0.01 {
                self.line.push(Placed { c: '…', x, advance: ell });
                x += ell;
            }
        }
        x
    }

    /// Adds the measured line's glyphs to `mesh`, starting at `pos` (top left) in `color`.
    pub fn place(&mut self, f: &mut FontsView<'_>, mesh: &mut Mesh, pos: Pos2, color: Color32) {
        let ppp = self.ppp;
        let face = self.line_face;
        for i in 0..self.line.len() {
            let Placed { c, x, .. } = self.line[i];
            if c == ' ' {
                continue;
            }
            let px = (pos.x + x) * ppp;
            let mut whole = px.floor();
            let mut bin = ((px - whole) * BINS as f32).round() as usize;
            if bin == BINS {
                whole += 1.0;
                bin = 0;
            }
            let origin = egui::vec2(whole / ppp, pos.y);
            let sprite = Self::sprite(&mut self.faces, f, ppp, face, c, bin);
            let base = mesh.vertices.len() as u32;
            mesh.vertices.extend(sprite.vertices.iter().map(|v| Vertex {
                pos: v.pos + origin,
                uv: v.uv,
                color: if v.color == Color32::PLACEHOLDER { color } else { v.color },
            }));
            mesh.indices.extend(sprite.indices.iter().map(|i| i + base));
        }
    }

    /// The glyphs placed into `mesh` as one shape, clipped by `clip`. `mesh` is left empty.
    pub fn shape(&self, mesh: &mut Mesh, clip: Rect) -> Option<Shape> {
        if mesh.is_empty() {
            return None;
        }
        let template = self.template.as_ref()?;
        let placed = template.rows.first()?;
        let mut row = (*placed.row).clone();
        let (vertices, indices) = (mesh.vertices.len(), mesh.indices.len());
        row.glyphs.clear();
        row.size = clip.size();
        row.visuals.mesh = std::mem::take(mesh);
        row.visuals.mesh_bounds = clip;
        row.visuals.glyph_index_start = 0;
        row.visuals.glyph_vertex_range = 0..vertices;
        let mut galley = (**template).clone();
        galley.rows = vec![PlacedRow { pos: Pos2::ZERO, row: Arc::new(row), ends_with_newline: false }];
        galley.elided = false;
        galley.rect = clip;
        galley.mesh_bounds = clip;
        galley.num_vertices = vertices;
        galley.num_indices = indices;
        Some(Shape::galley(Pos2::ZERO, Arc::new(galley), Color32::WHITE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_text() {
        assert!(is_simple("Margaret Wilson"));
        assert!(is_simple("Łukasz Tōkyō Zürich São Paulo"));
        assert!(is_simple("Ελλάδα Москва 東京 서울"));
        assert!(is_simple("\\x0f80c7 – 12.5 € → …"));
        assert!(!is_simple("e\u{301}"));
        assert!(!is_simple("שלום"));
        assert!(!is_simple("مرحبا"));
        assert!(!is_simple("नमस्ते"));
        assert!(!is_simple("👍🏽"));
        assert!(!is_simple("a\u{200D}b"));
        assert!(!is_simple("tab\there"));
    }

    /// Widths match egui's own layout of the same text, and cutting leaves room for the `…`.
    #[test]
    fn measures_like_egui() {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.0);
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        let font = FontId::monospace(12.5);
        ctx.fonts_mut(|f| {
            let mut g = Glyphs::default();
            g.begin(f, 2.0);
            let face = g.face(f, &font);
            for text in ["Margaret Wilson", "49999989", "Łukasz Tōkyō", "x"] {
                let w = g.measure(f, face, text, 1000.0);
                let egui_w = f.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE).size().x;
                assert!((w - egui_w).abs() < 0.25, "{text}: {w} vs {egui_w}");
                assert_eq!(g.line.len(), text.chars().count());
            }
            let full = g.measure(f, face, "abcdefghijklmnopqrstuvwxyz", 1000.0);
            let cut = g.measure(f, face, "abcdefghijklmnopqrstuvwxyz", full / 2.0);
            assert!(cut <= full / 2.0 + 0.01);
            assert_eq!(g.line.last().map(|p| p.c), Some('…'));
            assert!(g.line.len() > 5);
            assert_eq!(g.measure(f, face, "abc", 1.0), 0.0);

            let mut mesh = Mesh::default();
            g.measure(f, face, "ab c", 1000.0);
            g.place(f, &mut mesh, Pos2::new(10.3, 20.0), Color32::RED);
            // Three glyphs (the space has none), each a quad on whole pixels.
            assert_eq!(mesh.vertices.len(), 12);
            assert!(mesh.vertices.iter().all(|v| v.color == Color32::RED && (v.pos.x * 2.0).fract().abs() < 1e-3));
            let shape = g.shape(&mut mesh, Rect::from_min_size(Pos2::ZERO, egui::vec2(100.0, 100.0)));
            assert!(shape.is_some() && mesh.is_empty());
            g.end(f);
        });
    }
}
