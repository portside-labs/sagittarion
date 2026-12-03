//! The result grid over fifty million synthetic rows, a 300-column variant, and a small editable
//! table, with the time the grid takes per frame in the top bar.
//!
//! `cargo run -p sag-grid --example demo --release`
//!
//! "Stream" grows the result while you look at it; "Fling" jumps to a random place every frame
//! (the worst case: every visible cell is new).

#[path = "../tests/common/mod.rs"]
mod common;

use std::collections::VecDeque;
use std::time::Instant;

use egui::{Color32, RichText, Ui};
use sag_grid::synthetic::{EditableModel, SyntheticModel};
use sag_grid::{Grid, GridEvent, GridModel, GridOutput, GridState, GridStyle, MenuTarget, RowScroll, selection_to_tsv};

const BIG: u64 = 50_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Big,
    Wide,
    Editable,
}

/// What a context-menu item asked for; done after the grid is shown.
#[derive(Clone, Copy)]
enum Action {
    Copy { header: bool },
    SetNull,
    DeleteRows,
    Inspect,
    SortBy { col: usize, descending: bool },
}

struct Demo {
    tab: Tab,
    style: GridStyle,
    big: SyntheticModel,
    big_state: GridState,
    big_sort: Option<(usize, bool)>,
    wide: SyntheticModel,
    wide_state: GridState,
    edit: EditableModel,
    edit_state: GridState,
    edit_sort: Option<(usize, bool)>,
    streaming: bool,
    fling: bool,
    frame_no: u64,
    /// Time spent in `Grid::show`, in ms, for the last frames.
    show_ms: VecDeque<f32>,
    status: String,
}

impl Demo {
    fn new(ctx: &egui::Context) -> Self {
        common::install_fonts(ctx);
        let style = GridStyle::charcoal();
        ctx.set_theme(egui::Theme::Dark);
        ctx.global_style_mut(|s| {
            s.visuals.panel_fill = style.header_background;
        });
        Self {
            tab: Tab::Big,
            style,
            big: SyntheticModel::new(BIG),
            big_state: GridState::new(),
            big_sort: None,
            wide: SyntheticModel::with_columns(BIG, 300),
            wide_state: GridState::new(),
            edit: EditableModel::new(),
            edit_state: GridState::new(),
            edit_sort: None,
            streaming: false,
            fling: false,
            frame_no: 0,
            show_ms: VecDeque::new(),
            status: "Click a cell, then try the arrows, Shift, Cmd+A, Cmd+C, Page Down, Cmd+Down.".into(),
        }
    }

    fn top_bar(&mut self, ui: &mut Ui, cpu: Option<f32>) {
        ui.horizontal(|ui| {
            for (tab, label) in
                [(Tab::Big, "50M rows × 30"), (Tab::Wide, "50M rows × 300"), (Tab::Editable, "Editable")]
            {
                if ui.selectable_label(self.tab == tab, label).clicked() {
                    self.tab = tab;
                }
            }
            ui.separator();
            if ui.checkbox(&mut self.streaming, "Stream").changed() && self.streaming {
                self.big.set_row_count(0);
                self.big_state.reset();
            }
            ui.checkbox(&mut self.fling, "Fling");
            if self.tab == Tab::Editable {
                ui.separator();
                if ui.button("Insert row").clicked() {
                    let row = self.edit.insert_row();
                    self.edit_state.select_cell(row, 1);
                }
                if ui.add_enabled(self.edit.is_dirty(), egui::Button::new("Commit")).clicked() {
                    self.edit.commit();
                }
                if ui.add_enabled(self.edit.is_dirty(), egui::Button::new("Revert")).clicked() {
                    self.edit.revert();
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let n = self.show_ms.len().max(1) as f32;
                let avg = self.show_ms.iter().sum::<f32>() / n;
                let max = self.show_ms.iter().copied().fold(0.0, f32::max);
                let cpu = cpu.map_or(String::new(), |c| format!("   frame (cpu) {:.2} ms", c * 1000.0));
                let text = format!("grid {avg:.2} ms avg, {max:.2} max (last {} frames){cpu}", self.show_ms.len());
                let color = if max < 4.0 { Color32::from_rgb(62, 207, 142) } else { Color32::from_rgb(230, 162, 60) };
                ui.label(RichText::new(text).monospace().color(color));
            });
        });
    }

    fn status_bar(&self, ui: &mut Ui, model: &dyn GridModel, state: &GridState) {
        ui.horizontal(|ui| {
            let sel = state.selection();
            let cursor =
                state.cursor().map_or("no cell".into(), |(r, c)| format!("row {}, {}", r + 1, model.column(c).name));
            ui.label(format!(
                "{} rows · {cursor} · {} cells selected · first row in view {}",
                group(model.row_count()),
                group(sel.cell_count()),
                group(state.first_visible_row() + 1)
            ));
            ui.separator();
            ui.label(RichText::new(&self.status).weak());
        });
    }
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn menu(ui: &mut Ui, target: &MenuTarget, editable: bool, action: &mut Option<Action>) {
    let mut item = |ui: &mut Ui, label: &str, a: Action| {
        if ui.button(label).clicked() {
            *action = Some(a);
            ui.close();
        }
    };
    match *target {
        MenuTarget::Cell { .. } => {
            item(ui, "Copy", Action::Copy { header: false });
            item(ui, "Copy with header", Action::Copy { header: true });
            item(ui, "Inspect value", Action::Inspect);
            if editable {
                ui.separator();
                item(ui, "Set to NULL", Action::SetNull);
            }
        }
        MenuTarget::Header { col } => {
            item(ui, "Sort ascending", Action::SortBy { col, descending: false });
            item(ui, "Sort descending", Action::SortBy { col, descending: true });
            item(ui, "Copy column", Action::Copy { header: true });
        }
        MenuTarget::RowNumber { .. } => {
            item(ui, "Copy rows", Action::Copy { header: false });
            if editable {
                item(ui, "Delete rows", Action::DeleteRows);
            }
        }
    }
}

/// splitmix64.
fn rand(i: u64) -> u64 {
    let mut x = i.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

impl eframe::App for Demo {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        self.frame_no += 1;
        if self.streaming {
            // A query result arriving in batches: the view stays where it is.
            let rows = (self.big.row_count() + 250_000).min(BIG);
            self.big.set_row_count(rows);
            if rows == BIG {
                self.streaming = false;
            }
        }
        if self.fling {
            let row = rand(self.frame_no) % BIG;
            match self.tab {
                Tab::Big => self.big_state.set_scroll_position(RowScroll::new(row, 0.0)),
                Tab::Wide => {
                    self.wide_state.set_scroll_position(RowScroll::new(row, 0.0));
                    self.wide_state.set_scroll_x((rand(self.frame_no + 1) % 40_000) as f64);
                }
                Tab::Editable => {}
            }
        }
        if self.streaming || self.fling {
            ui.ctx().request_repaint();
        }

        let cpu = frame.info().cpu_usage;
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui, cpu);
            ui.add_space(2.0);
        });

        // The status bar shows the state as of the last frame (the grid below changes it).
        egui::Panel::bottom("status").show(ui, |ui| {
            let (model, state) = self.current();
            self.status_bar(ui, model, state);
        });

        let style = self.style.clone();
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(style.background)).show(ui, |ui| {
            let mut action = None;
            let t = Instant::now();
            let out: GridOutput = match self.tab {
                Tab::Big => Grid::new(&self.big, &mut self.big_state, &style)
                    .sort_indicator(self.big_sort)
                    .id_salt("big")
                    .show(ui, |ui, target| menu(ui, target, false, &mut action)),
                Tab::Wide => Grid::new(&self.wide, &mut self.wide_state, &style)
                    .id_salt("wide")
                    .show(ui, |ui, target| menu(ui, target, false, &mut action)),
                Tab::Editable => Grid::new(&self.edit, &mut self.edit_state, &style)
                    .editable(true)
                    .sort_indicator(self.edit_sort)
                    .id_salt("edit")
                    .empty_text("No rows")
                    .show(ui, |ui, target| menu(ui, target, true, &mut action)),
            };
            let ms = t.elapsed().as_secs_f32() * 1000.0;
            self.show_ms.push_back(ms);
            while self.show_ms.len() > 120 {
                self.show_ms.pop_front();
            }
            self.handle(ui, out.events, action);
        });
    }
}

impl Demo {
    fn handle(&mut self, ui: &Ui, events: Vec<GridEvent>, action: Option<Action>) {
        for event in events {
            match &event {
                GridEvent::HeaderClicked { col } => self.sort(*col, None),
                GridEvent::CommitEdit { .. } | GridEvent::SetNull { .. } | GridEvent::DeleteRows { .. } => {
                    self.edit.apply(&event);
                    self.status = format!("{event:?}");
                }
                GridEvent::Activate { row, col } => {
                    let (model, _) = self.current();
                    let mut text = String::new();
                    if let sag_core::Cell::Text(t) = model.cell(*row, *col) {
                        text = t.chars().take(80).collect();
                    } else {
                        text.push_str(&format!("{:?}", model.cell(*row, *col)));
                    }
                    self.status = format!("Inspect row {} {}: {text}", row + 1, model.column(*col).name);
                }
                GridEvent::Copied { cells, with_header } => {
                    self.status =
                        format!("Copied {} values{}", group(*cells), if *with_header { " with header" } else { "" });
                }
                GridEvent::CopyTooLarge { cells } => {
                    self.status = format!("{} values is too many to copy; export instead", group(*cells));
                }
                GridEvent::SelectionChanged => {}
            }
        }
        match action {
            Some(Action::Copy { header }) => {
                let (model, state) = self.current();
                let cells = state.selection().cell_count();
                if cells > sag_grid::COPY_CELL_LIMIT {
                    self.status = format!("{} values is too many to copy", group(cells));
                } else {
                    ui.ctx().copy_text(selection_to_tsv(model, state.selection(), header));
                    self.status = format!("Copied {} values", group(cells));
                }
            }
            Some(Action::SetNull) => {
                let cells: Vec<(u64, usize)> = {
                    let sel = self.edit_state.selection();
                    let cols = sel.columns();
                    sel.rows()
                        .flat_map(|r| cols.iter().filter(move |&&c| sel.contains(r, c)).map(move |&c| (r, c)))
                        .collect()
                };
                for (row, col) in cells {
                    if self.edit.can_edit(row, col) {
                        self.edit.apply(&GridEvent::SetNull { row, col });
                    }
                }
            }
            Some(Action::DeleteRows) => {
                let rows: Vec<u64> = self.edit_state.selection().rows().collect();
                self.edit.apply(&GridEvent::DeleteRows { rows });
            }
            Some(Action::Inspect) => {
                if let Some((row, col)) = self.current().1.cursor() {
                    self.handle(ui, vec![GridEvent::Activate { row, col }], None);
                }
            }
            Some(Action::SortBy { col, descending }) => self.sort(col, Some(descending)),
            None => {}
        }
    }

    fn current(&self) -> (&dyn GridModel, &GridState) {
        match self.tab {
            Tab::Big => (&self.big, &self.big_state),
            Tab::Wide => (&self.wide, &self.wide_state),
            Tab::Editable => (&self.edit, &self.edit_state),
        }
    }

    /// Header click: ascending, then descending. The synthetic result can only sort by `id`.
    fn sort(&mut self, col: usize, descending: Option<bool>) {
        match self.tab {
            Tab::Big => {
                if col != 0 {
                    self.status = "The synthetic result sorts by id only".into();
                    return;
                }
                let desc = descending.unwrap_or(self.big_sort == Some((0, false)));
                self.big.set_descending(desc);
                self.big_sort = Some((0, desc));
            }
            Tab::Wide => self.status = "Sorting is not wired up here".into(),
            Tab::Editable => {
                let desc = descending.unwrap_or(self.edit_sort == Some((col, false)));
                self.edit.sort_by(col, desc);
                self.edit_sort = Some((col, desc));
                self.edit_state.selection_mut().clear();
            }
        }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1400.0, 860.0]).with_title("sag-grid demo"),
        ..Default::default()
    };
    eframe::run_native("sag-grid demo", options, Box::new(|cc| Ok(Box::new(Demo::new(&cc.egui_ctx)))))
}
