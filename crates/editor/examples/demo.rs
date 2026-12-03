//! Try the editor: `cargo run -p sag-editor --example demo --release`.
//!
//! A fake schema completes (columns arrive 400 ms after they are asked for, like a real connection), the
//! dialect can be switched, and a 1 MB script can be loaded to feel the speed. With `SAG_DEMO_BENCH=1`
//! it loads the big script, types into it for a while and prints frame times.

#[path = "../tests/support/mod.rs"]
mod support;

use std::time::{Duration, Instant};

use eframe::egui;
use sag_core::Dialect;
use sag_editor::{EditorStyle, RunRequest, SqlEditor};

const DIALECTS: &[(Dialect, &str)] = &[
    (Dialect::Postgres, "PostgreSQL"),
    (Dialect::MySql, "MySQL"),
    (Dialect::Sqlite, "SQLite"),
    (Dialect::TSql, "SQL Server"),
    (Dialect::DuckDb, "DuckDB"),
    (Dialect::ClickHouse, "ClickHouse"),
    (Dialect::Snowflake, "Snowflake"),
    (Dialect::Mongo, "MongoDB"),
    (Dialect::Redis, "Redis"),
];

struct Demo {
    text: String,
    dialect: Dialect,
    style: EditorStyle,
    source: support::FakeSource,
    read_only: bool,
    show_error: bool,
    last_run: String,
    bench: Option<Bench>,
}

struct Bench {
    started: Instant,
    /// Time in `ui` per frame, ms.
    frames: Vec<f64>,
    /// eframe's CPU time for the whole previous frame (ui, tessellation, painting), ms.
    cpu: Vec<f64>,
    typed: usize,
    start_len: usize,
}

impl Demo {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let bench = std::env::var_os("SAG_DEMO_BENCH").is_some();
        let source = support::FakeSource::new(Some(Duration::from_millis(400)), Some(cc.egui_ctx.clone()));
        Demo {
            text: if bench { support::big_script(1 << 20) } else { support::SAMPLE.to_string() },
            dialect: Dialect::Postgres,
            style: EditorStyle::charcoal(),
            source,
            read_only: false,
            show_error: false,
            last_run: String::new(),
            bench: bench.then(|| Bench {
                started: Instant::now(),
                frames: Vec::new(),
                cpu: Vec::new(),
                typed: 0,
                start_len: 0,
            }),
        }
    }
}

impl eframe::App for Demo {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let editor_id = egui::Id::unique("demo-editor");
        let ctx = ui.ctx().clone();
        if let Some(b) = &mut self.bench {
            // Type a character a frame into the middle of the script.
            if b.typed == 0 {
                b.start_len = self.text.len();
                sag_editor::set_cursor(&ctx, editor_id, self.text.len() / 2);
            } else {
                ctx.input_mut(|i| i.events.push(egui::Event::Text("x".into())));
            }
            b.typed += 1;
            if let Some(c) = frame.info().cpu_usage {
                b.cpu.push(c as f64 * 1e3);
            }
            ctx.request_repaint();
        }
        let t0 = Instant::now();

        egui::Panel::top("bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let name = DIALECTS.iter().find(|d| d.0 == self.dialect).map_or("?", |d| d.1);
                egui::ComboBox::from_label("Dialect").selected_text(name).show_ui(ui, |ui| {
                    for &(d, n) in DIALECTS {
                        if ui.selectable_value(&mut self.dialect, d, n).clicked() {
                            self.text = support::sample_for(d).to_string();
                        }
                    }
                });
                ui.checkbox(&mut self.read_only, "Read-only");
                ui.checkbox(&mut self.show_error, "Error marker");
                if ui.button("Insert snippet").clicked() {
                    sag_editor::insert_at_cursor(&ctx, editor_id, &mut self.text, "SELECT * FROM users LIMIT 10;");
                }
                if ui.button("Load 1 MB script").clicked() {
                    self.text = support::big_script(1 << 20);
                }
                if ui.button("Jump to end").clicked() {
                    sag_editor::set_cursor(&ctx, editor_id, self.text.len());
                }
            });
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.label(&self.last_run);
        });
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            let error_pos = self.text.find("interval").map(|b| self.text[..b].chars().count());
            let mut editor = SqlEditor::new(editor_id, &mut self.text, self.dialect, &self.style)
                .completions(&self.source)
                .read_only(self.read_only)
                .placeholder("Write a query… (Cmd/Ctrl+Enter runs it)");
            if self.show_error
                && let Some(p) = error_pos
            {
                editor = editor.error_at(p, "syntax error at or near \"interval\"");
            }
            let out = editor.show(ui);
            if let Some(run) = out.run {
                self.last_run = match run {
                    RunRequest::Range(r) => format!("Run {r:?}: {:?}", ellipsis(&self.text[r.clone()])),
                    RunRequest::Explain(r) => format!("Explain {r:?}: {:?}", ellipsis(&self.text[r.clone()])),
                    RunRequest::All => format!("Run all ({} bytes)", self.text.len()),
                };
            } else if out.changed || self.last_run.is_empty() || self.last_run.starts_with("cursor") {
                self.last_run = format!("cursor {} selection {:?}", out.cursor, out.selection);
            }
        });

        if let Some(b) = &mut self.bench {
            b.frames.push(t0.elapsed().as_secs_f64() * 1e3);
            if b.started.elapsed() > Duration::from_secs(5) {
                let stats = |v: &[f64]| {
                    let mut f = v[3.min(v.len())..].to_vec();
                    f.sort_by(f64::total_cmp);
                    if f.is_empty() {
                        return "n/a".to_string();
                    }
                    let pct = |p: f64| f[((f.len() - 1) as f64 * p) as usize];
                    format!("median {:.2} ms, p95 {:.2} ms, max {:.2} ms", pct(0.5), pct(0.95), pct(1.0))
                };
                println!(
                    "bench: {} bytes, {} lines, {} frames typing a char each ({} chars went in)\n  ui pass:        {}\n  whole frame cpu: {}",
                    self.text.len(),
                    self.text.lines().count(),
                    b.frames.len(),
                    self.text.len() - b.start_len,
                    stats(&b.frames),
                    stats(&b.cpu),
                );
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                self.bench = None;
            }
        }
    }
}

fn ellipsis(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 60 { format!("{}…", s.chars().take(60).collect::<String>()) } else { s.to_string() }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([960.0, 640.0]).with_title("sag-editor demo"),
        ..Default::default()
    };
    eframe::run_native("sag-editor demo", options, Box::new(|cc| Ok(Box::new(Demo::new(cc)))))
}
