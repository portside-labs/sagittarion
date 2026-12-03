//! What a running query shows: the stars of Sagittarius's Teapot joined one by one over a faint, twinkling
//! field, held for a moment, then faded out to be drawn again.

use egui::{Color32, Painter, Pos2, Rect, Stroke, pos2, vec2};

use crate::theme::{self, Theme};

/// The Teapot, in a unit box (y down): γ (the spout's tip), δ, ε, λ (the lid), φ, ζ, σ and τ (the handle).
const STARS: [(f32, f32); 8] = [
    (0.02, 0.50), // γ Alnasl
    (0.24, 0.36), // δ Kaus Media
    (0.20, 0.80), // ε Kaus Australis
    (0.40, 0.06), // λ Kaus Borealis
    (0.55, 0.40), // φ
    (0.62, 0.84), // ζ Ascella
    (0.84, 0.26), // σ Nunki
    (0.95, 0.64), // τ
];

/// The lines in the order they are drawn, each from a star already lit.
const EDGES: [(usize, usize); 11] =
    [(0, 1), (1, 3), (3, 4), (4, 6), (6, 7), (7, 5), (5, 4), (4, 1), (1, 2), (2, 5), (2, 0)];

/// Seconds to draw one line; then the figure holds, fades, and starts over.
const STEP: f32 = 0.34;
const HOLD: f32 = 1.4;
const FADE: f32 = 0.9;

/// A small deterministic hash, for star positions and twinkle phases.
fn hash(mut x: u32) -> f32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x as f32 / u32::MAX as f32
}

fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn with_alpha(c: Color32, a: f32) -> Color32 {
    theme::alpha(c, a.clamp(0.0, 1.0))
}

/// Where the figure goes in a pane `r`, leaving room for a line of text and a button below it; `None` when
/// the pane is too small for it.
pub fn figure_rect(r: Rect) -> Option<Rect> {
    if r.height() < 230.0 || r.width() < 260.0 {
        return None;
    }
    let w = (r.width() * 0.30).clamp(180.0, 300.0).min((r.height() - 120.0) / 0.56);
    Some(Rect::from_center_size(r.center() - vec2(0.0, 40.0), vec2(w, w * 0.56)))
}

/// Paints the constellation in `rect` (the figure) with its field of stars around it, `t` seconds after it
/// first appeared. Fades in over the first moments, so a query that ends quickly barely shows it.
pub fn paint(painter: &Painter, rect: Rect, t: f32, theme: &Theme) {
    let appear = ease(t / 0.4);
    if appear <= 0.0 {
        return;
    }
    let star = theme.p.text;
    let line = theme.accent;

    // The field: faint stars scattered around the figure, each twinkling at its own pace.
    let field = rect.expand2(vec2(rect.width() * 0.45, rect.height() * 0.35));
    for i in 0..90u32 {
        let x = field.left() + hash(i * 3 + 1) * field.width();
        let y = field.top() + hash(i * 3 + 2) * field.height();
        let k = hash(i * 3 + 3);
        // Fainter towards the edges of the field.
        let d = ((x - field.center().x) / field.width() * 2.0).powi(2)
            + ((y - field.center().y) / field.height() * 2.0).powi(2);
        let edge = (1.0 - d).clamp(0.0, 1.0);
        let twinkle = 0.55 + 0.45 * (t * (0.8 + 1.6 * k) + k * 40.0).sin();
        let a = (0.14 + 0.45 * k) * twinkle * edge * appear;
        painter.circle_filled(pos2(x, y), 0.6 + 0.9 * k, with_alpha(star, a));
    }

    // The figure.
    let at = |i: usize| -> Pos2 {
        let (x, y) = STARS[i];
        pos2(rect.left() + x * rect.width(), rect.top() + y * rect.height())
    };
    let draw = EDGES.len() as f32 * STEP;
    let cycle = draw + HOLD + FADE;
    let tc = t % cycle;
    let fade = 1.0 - ease((tc - draw - HOLD) / FADE);
    let alpha = appear * fade;

    let mut lit = [f32::INFINITY; STARS.len()];
    for (k, &(a, b)) in EDGES.iter().enumerate() {
        let start = k as f32 * STEP;
        lit[a] = lit[a].min(start);
        lit[b] = lit[b].min(start + STEP);
        let p = ease((tc - start) / STEP);
        if p <= 0.0 {
            continue;
        }
        let (pa, pb) = (at(a), at(b));
        let tip = pa + (pb - pa) * p;
        painter.line_segment([pa, tip], Stroke::new(1.2, with_alpha(line, 0.42 * alpha)));
        if p < 1.0 {
            // The pen: a soft glow at the end of the line being drawn.
            painter.circle_filled(tip, 5.0, with_alpha(line, 0.10 * alpha));
            painter.circle_filled(tip, 1.6, with_alpha(star, 0.9 * alpha));
        }
    }
    for (i, &when) in lit.iter().enumerate() {
        let c = at(i);
        let on = ease((tc - when) / 0.25);
        let pulse = 0.85 + 0.15 * (t * 2.2 + i as f32 * 1.7).sin();
        // Unlit: a dim point; lit: brighter, larger, with a halo.
        painter.circle_filled(
            c,
            1.3 + 1.1 * on,
            with_alpha(star, (0.30 + 0.65 * on * pulse) * appear * fade.max(0.35)),
        );
        if on > 0.0 {
            painter.circle_filled(c, 7.0, with_alpha(line, 0.07 * on * alpha));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_starts_from_a_lit_star() {
        let mut lit = [false; STARS.len()];
        lit[EDGES[0].0] = true;
        for (a, b) in EDGES {
            assert!(lit[a], "line {a}–{b} starts from a star not drawn yet");
            lit[b] = true;
        }
        assert!(lit.iter().all(|&l| l), "every star is part of the figure");
    }
}
