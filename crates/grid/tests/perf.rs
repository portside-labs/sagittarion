//! Frame times for a full-screen grid (1600×1000 points at 2× scale) over fifty million rows: the
//! grid's own `show`, the whole egui frame, and tessellation, in several situations.
//!
//! `cargo test --release -p sag-grid --test perf -- --nocapture`
//!
//! In a debug build it only checks that nothing panics; in release it also checks the frame stays
//! under a (generous) budget, so a regression shows up as a failure.

mod common;

use std::time::{Duration, Instant};

use egui::{CentralPanel, Frame, RawInput, Rect, pos2, vec2};
use sag_grid::synthetic::SyntheticModel;
use sag_grid::{Grid, GridModel, GridState, GridStyle, RowScroll};

const ROWS: u64 = 50_000_000;
const SIZE: (f32, f32) = (1600.0, 1000.0);
const PPP: f32 = 2.0;

struct Bench {
    ctx: egui::Context,
    state: GridState,
    style: GridStyle,
}

#[derive(Default)]
struct Times {
    show: Vec<Duration>,
    frame: Vec<Duration>,
    tessellate: Vec<Duration>,
}

impl Bench {
    fn new() -> Self {
        let ctx = egui::Context::default();
        common::install_fonts(&ctx);
        ctx.set_pixels_per_point(PPP);
        Self { ctx, state: GridState::default(), style: GridStyle::charcoal() }
    }

    /// One frame: returns (grid show time, whole frame time, tessellation time, primitives).
    fn frame(&mut self, model: &dyn GridModel) -> (Duration, Duration, Duration, usize) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(SIZE.0, SIZE.1))),
            ..Default::default()
        };
        let mut show = Duration::ZERO;
        let t0 = Instant::now();
        let out = self.ctx.run_ui(input, |ui| {
            CentralPanel::default().frame(Frame::NONE).show(ui, |ui| {
                let t = Instant::now();
                let _ = Grid::new(model, &mut self.state, &self.style).show(ui, |_, _| {});
                show = t.elapsed();
            });
        });
        let frame = t0.elapsed();
        let mut out = out;
        out.textures_delta.clear(); // No renderer here.
        let t1 = Instant::now();
        let prims = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        let tess = t1.elapsed();
        (show, frame, tess, prims.len())
    }

    fn run(&mut self, model: &dyn GridModel, frames: usize, mut before: impl FnMut(&mut GridState, usize)) -> Times {
        let mut t = Times::default();
        for i in 0..frames {
            before(&mut self.state, i);
            let (s, f, tess, _) = self.frame(model);
            t.show.push(s);
            t.frame.push(f);
            t.tessellate.push(tess);
        }
        t
    }
}

fn stats(v: &[Duration]) -> (f64, f64, f64, f64) {
    let mut ms: Vec<f64> = v.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(f64::total_cmp);
    let mean = ms.iter().sum::<f64>() / ms.len() as f64;
    let pct = |p: f64| ms[((ms.len() - 1) as f64 * p).round() as usize];
    (mean, pct(0.5), pct(0.95), *ms.last().unwrap())
}

fn report(name: &str, t: &Times) -> f64 {
    let (sm, s50, s95, smax) = stats(&t.show);
    let (fm, f50, f95, fmax) = stats(&t.frame);
    let (tm, _, t95, _) = stats(&t.tessellate);
    println!(
        "{name:<34} show mean {sm:5.2} p50 {s50:5.2} p95 {s95:5.2} max {smax:6.2} | frame mean {fm:5.2} p50 {f50:5.2} p95 {f95:5.2} max {fmax:6.2} | tessellate mean {tm:5.2} p95 {t95:5.2}  (ms)"
    );
    f95 + t95
}

/// splitmix64, for repeatable jumps.
fn rand(i: usize) -> u64 {
    let mut x = (i as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[test]
fn full_screen_fifty_million_rows() {
    let model = SyntheticModel::new(ROWS);
    let wide = SyntheticModel::with_columns(ROWS, 300);
    let mut b = Bench::new();
    let frames = if cfg!(debug_assertions) { 20 } else { 300 };

    // Warm up: font atlas, column sizing.
    b.run(&model, 5, |_, _| {});
    println!("\n1600x1000 pt at {PPP}x, {ROWS} rows; widths {:?}", &b.state.column_widths()[..6]);

    let steady = b.run(&model, frames, |_, _| {});
    let mut worst = report("steady (nothing changes)", &steady);

    // Smooth scrolling: 9 points a frame (new rows come into view every few frames).
    let scroll = b.run(&model, frames, |s, i| s.set_scroll_position(RowScroll::from_px(i as f64 * 9.0, 26.0)));
    worst = worst.max(report("smooth scroll, 9 pt/frame", &scroll));

    // Fast flinging: 3 pages a frame (every row new every frame).
    let fling = b.run(&model, frames, |s, i| s.set_scroll_position(RowScroll::from_px(i as f64 * 3000.0, 26.0)));
    worst = worst.max(report("fling, 3000 pt/frame (all new)", &fling));

    // Dragging the scrollbar thumb: random jumps anywhere in fifty million rows.
    let jump = b.run(&model, frames, |s, i| s.set_scroll_position(RowScroll::new(rand(i) % ROWS, 0.0)));
    worst = worst.max(report("random jumps across 50M rows", &jump));

    // Everything selected.
    b.state.selection_mut().select_all(ROWS, 30);
    let all = b.run(&model, frames, |s, i| s.set_scroll_position(RowScroll::new(rand(i + 7) % ROWS, 0.0)));
    worst = worst.max(report("select all + random jumps", &all));
    b.state.selection_mut().clear();

    // Three hundred columns, scrolling sideways and down at once.
    let mut b2 = Bench::new();
    b2.run(&wide, 5, |_, _| {});
    let sideways = b2.run(&wide, frames, |s, i| {
        s.set_scroll_x((i as f64 * 211.0) % 40_000.0);
        s.set_scroll_position(RowScroll::new(rand(i) % ROWS, 0.0));
    });
    worst = worst.max(report("300 columns, jumps both ways", &sideways));

    if !cfg!(debug_assertions) {
        // Generous: the aim is well under 4 ms; this catches only real regressions.
        assert!(worst < 12.0, "p95 frame + tessellation {worst:.2} ms");
    }
}
