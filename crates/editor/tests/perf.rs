//! Frame times with a 1 MB script, headless (egui pass + tessellation, no GPU). Run with
//! `cargo test -p sag-editor --release --test perf -- --ignored --nocapture`.

mod support;

use std::time::Instant;

use egui::{Context, Event, Id, Key, Modifiers, Pos2, RawInput, Rect, vec2};
use sag_core::Dialect;
use sag_editor::{EditorStyle, SqlEditor};
use support::FakeSource;

struct Bench {
    ctx: Context,
    text: String,
    style: EditorStyle,
    src: FakeSource,
    time: f64,
    id: Id,
}

impl Bench {
    fn new(text: String) -> Self {
        Bench {
            ctx: Context::default(),
            text,
            style: EditorStyle::charcoal(),
            src: FakeSource::new(None, None),
            time: 0.0,
            id: Id::unique("perf-editor"),
        }
    }

    /// One frame with these events; returns ms spent (egui pass + tessellation).
    fn frame(&mut self, mut events: Vec<Event>, modifiers: Modifiers) -> f64 {
        self.time += 1.0 / 60.0;
        events.insert(0, Event::ModifiersChanged(modifiers));
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0))),
            time: Some(self.time),
            focused: true,
            events,
            ..Default::default()
        };
        let start = Instant::now();
        let (text, style, src, id) = (&mut self.text, &self.style, &self.src, self.id);
        let out = self.ctx.run_ui(raw, |ui| {
            SqlEditor::new(id, text, Dialect::Postgres, style).completions(src).show(ui);
        });
        let _ = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        start.elapsed().as_secs_f64() * 1e3
    }

    fn key(&mut self, mods: Modifiers, key: Key) -> f64 {
        let ev = Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: mods };
        let t = self.frame(vec![ev], mods);
        let up = Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: mods };
        self.frame(vec![up], Modifiers::NONE);
        t
    }
}

fn stats(name: &str, mut v: Vec<f64>) {
    v.sort_by(f64::total_cmp);
    let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    println!(
        "{name:<34} median {:>6.2} ms   p95 {:>6.2} ms   max {:>6.2} ms   (n={})",
        p(0.5),
        p(0.95),
        p(1.0),
        v.len()
    );
}

#[test]
#[ignore]
fn big_script_frame_times() {
    let text = support::big_script(1 << 20);
    println!("script: {} bytes, {} lines", text.len(), text.lines().count());
    let mut b = Bench::new(text);

    let t = Instant::now();
    b.frame(vec![], Modifiers::NONE);
    println!("{:<34} {:>6.2} ms", "first frame (lex + lay out all)", t.elapsed().as_secs_f64() * 1e3);

    let mid = b.text.len() / 2;
    let mid = mid + b.text[mid..].find("SELECT u.email").unwrap() + "SELECT u.email".len();
    sag_editor::set_cursor(&b.ctx, b.id, mid);
    for _ in 0..3 {
        b.frame(vec![], Modifiers::NONE);
    }
    stats("idle frame (focused)", (0..60).map(|_| b.frame(vec![], Modifiers::NONE)).collect());

    // Typing a word char per frame (opens and refines the completion popup as it goes).
    let typing: Vec<f64> = (0..200)
        .map(|i| {
            let c = if i % 8 == 7 { " " } else { "x" };
            b.frame(vec![Event::Text(c.into())], Modifiers::NONE)
        })
        .collect();
    stats("typing (char per frame)", typing);

    stats("Enter (auto-indent)", (0..30).map(|_| b.key(Modifiers::NONE, Key::Enter)).collect());
    stats("Backspace", (0..30).map(|_| b.key(Modifiers::NONE, Key::Backspace)).collect());
    stats("Cmd+Enter (run block)", (0..20).map(|_| b.key(Modifiers::COMMAND, Key::Enter)).collect());
    stats("Cmd+/ (toggle comment)", (0..20).map(|_| b.key(Modifiers::COMMAND, Key::Slash)).collect());
    stats("Cmd+Z (undo)", (0..20).map(|_| b.key(Modifiers::COMMAND, Key::Z)).collect());
    stats("arrow down", (0..60).map(|_| b.key(Modifiers::NONE, Key::ArrowDown)).collect());
    stats(
        "scroll (wheel)",
        (0..60)
            .map(|_| {
                let ev = Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -120.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: Modifiers::NONE,
                };
                b.frame(vec![Event::PointerMoved(Pos2::new(600.0, 400.0)), ev], Modifiers::NONE)
            })
            .collect(),
    );

    // Paste 100 KB.
    let chunk = b.text[..100 * 1024].to_string();
    stats("paste 100 KB", vec![b.frame(vec![Event::Paste(chunk)], Modifiers::NONE)]);

    // Completion in the middle of the script.
    stats(
        "typing 'u.' (columns popup)",
        vec![
            b.frame(vec![Event::Text(" u".into())], Modifiers::NONE),
            b.frame(vec![Event::Text(".".into())], Modifiers::NONE),
        ],
    );

    // Select all: egui paints the selection into every selected row.
    b.key(Modifiers::COMMAND, Key::A);
    stats("idle with everything selected", (0..20).map(|_| b.frame(vec![], Modifiers::NONE)).collect());
    stats("Tab on everything (indent 44k lines)", vec![b.key(Modifiers::NONE, Key::Tab)]);
    stats("Cmd+Z of that", vec![b.key(Modifiers::COMMAND, Key::Z)]);
}
