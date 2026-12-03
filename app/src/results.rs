//! The results of a query: one chip per statement outcome, the grid for row results (sorted and searched
//! in the background, so millions of rows never block a frame), messages, errors, export and an inspector.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use egui::{Align, Layout, Rect, RichText, Sense, Ui, UiBuilder, vec2};
use sag_core::export::ExportFormat;
use sag_core::{Dialect, Outcome, ResultSet, Run, Snapshot, TableRef, ValueKind, format};
use sag_grid::{Grid, GridEvent, GridModel, GridState, MenuTarget};

use crate::export::{self, ExportJob, Rows};
use crate::grid_model::{ResultModel, RowView, visible_columns};
use crate::styles::Styles;
use crate::task::{self, Task};
use crate::theme::{self, Theme};
use crate::widgets::{self, ButtonKind, Icon, Toasts};

/// Lays out `f` in `rect`.
pub fn child<R>(ui: &mut Ui, rect: Rect, f: impl FnOnce(&mut Ui) -> R) -> R {
    ui.scope_builder(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)), f).inner
}

/// The grid view of one row result.
pub struct ResultView {
    pub grid: GridState,
    pub cols: Vec<usize>,
    snap: Option<Snapshot>,
    pub sort: Option<(usize, bool)>,
    pub find: String,
    find_applied: String,
    pub view: Option<RowView>,
    view_task: Option<Task<RowView>>,
    /// The view was computed while rows were still arriving: redo it when they stop.
    stale: bool,
}

impl ResultView {
    pub fn new(rs: &ResultSet) -> ResultView {
        ResultView {
            grid: GridState::default(),
            cols: visible_columns(&rs.columns),
            snap: None,
            sort: None,
            find: String::new(),
            find_applied: String::new(),
            view: None,
            view_task: None,
            stale: false,
        }
    }

    /// The current snapshot, refreshed when rows arrived.
    pub fn snapshot(&mut self, rs: &ResultSet) -> &Snapshot {
        let rows = rs.row_count();
        if self.snap.as_ref().is_none_or(|s| s.rows != rows) {
            self.snap = Some(rs.snapshot());
        }
        self.snap.as_ref().unwrap()
    }

    pub fn is_computing(&self) -> bool {
        self.view_task.as_ref().is_some_and(|t| t.is_running())
    }

    /// Re-sorts/filters in the background.
    pub fn recompute(&mut self, ctx: &egui::Context, rs: &ResultSet) {
        if self.sort.is_none() && self.find_applied.is_empty() {
            self.view = None;
            self.view_task = None;
            self.stale = false;
            return;
        }
        let snap = rs.snapshot();
        let sort = self.sort.map(|(c, d)| (self.cols[c], d));
        let find = (!self.find_applied.is_empty()).then(|| (self.find_applied.clone(), self.cols.clone()));
        self.stale = !rs.is_finished();
        if let Some(t) = self.view_task.take() {
            t.abort();
        }
        self.view_task = Some(Task::blocking(ctx, move || Ok(compute_view(&snap, sort, find))));
    }

    /// Picks up a finished computation; recomputes once a streaming result completes.
    pub fn poll(&mut self, ctx: &egui::Context, rs: &ResultSet) {
        if let Some(r) = task::take(&mut self.view_task) {
            match r {
                Ok(v) => self.view = Some(v),
                Err(e) => tracing::warn!("sorting results: {e}"),
            }
        }
        if self.stale && rs.is_finished() && self.view_task.is_none() {
            self.recompute(ctx, rs);
        }
    }

    pub fn toggle_sort(&mut self, ctx: &egui::Context, rs: &ResultSet, col: usize) {
        self.sort = match self.sort {
            Some((c, false)) if c == col => Some((col, true)),
            Some((c, true)) if c == col => None,
            _ => Some((col, false)),
        };
        self.recompute(ctx, rs);
    }

    pub fn apply_find(&mut self, ctx: &egui::Context, rs: &ResultSet) {
        let f = self.find.trim().to_string();
        if f != self.find_applied {
            self.find_applied = f;
            self.recompute(ctx, rs);
        }
    }

    pub fn rows(&self) -> Rows {
        match &self.view {
            Some(v) => Rows::View(v.clone()),
            None => Rows::All,
        }
    }
}

/// Sorting and finding over a snapshot. Finding keeps the sort order.
pub fn compute_view(snap: &Snapshot, sort: Option<(usize, bool)>, find: Option<(String, Vec<usize>)>) -> RowView {
    let covers = snap.rows;
    let filtered = find.is_some();
    let rows = match (sort, find) {
        (Some((c, d)), None) => snap.sort_order(c, d),
        (None, Some((needle, cols))) => snap.find_rows(&needle, Some(&cols)),
        (Some((c, d)), Some((needle, cols))) => {
            let hits = snap.find_rows(&needle, Some(&cols));
            let mut mark = vec![false; covers as usize];
            for h in hits {
                mark[h as usize] = true;
            }
            let mut order = snap.sort_order(c, d);
            order.retain(|&r| mark[r as usize]);
            order
        }
        (None, None) => (0..covers as u32).collect(),
    };
    RowView { rows: Arc::new(rows), covers, filtered }
}

/// The full value of one cell, shown beside the grid.
pub struct Inspector {
    pub column: String,
    pub type_name: String,
    pub null: bool,
    pub text: String,
    /// Where an edit goes (table tabs): page row and result column.
    pub target: Option<(u64, usize)>,
    pub editing: bool,
    original: String,
}

impl Inspector {
    pub fn new(
        column: &str,
        type_name: &str,
        kind: ValueKind,
        cell: sag_core::Cell<'_>,
        target: Option<(u64, usize)>,
    ) -> Inspector {
        let null = cell.is_null();
        let mut text = if null { String::new() } else { cell.to_plain() };
        if !null
            && (kind == ValueKind::Json || looks_like_json(&text))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            && let Ok(p) = serde_json::to_string_pretty(&v)
        {
            text = p;
        }
        Inspector {
            column: column.to_string(),
            type_name: type_name.to_string(),
            null,
            original: text.clone(),
            text,
            target,
            editing: false,
        }
    }
}

fn looks_like_json(s: &str) -> bool {
    let t = s.trim_start();
    (t.starts_with('{') || t.starts_with('[')) && s.len() < 20_000_000
}

pub enum InspectorAction {
    None,
    Close,
    Save(String),
    SetNull,
}

/// Shows the inspector in `ui`. Editing is offered when the inspector has a target and `editable`.
pub fn inspector_ui(
    ui: &mut Ui,
    theme: &Theme,
    styles: &Styles,
    insp: &mut Inspector,
    editable: bool,
) -> InspectorAction {
    let mut action = InspectorAction::None;
    ui.horizontal(|ui| {
        ui.label(RichText::new(&insp.column).font(theme.strong_font(theme.ui_size)).color(theme.p.text));
        ui.label(RichText::new(&insp.type_name).font(theme.small_font()).color(theme.p.text_faint));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::icon_button(ui, theme, Icon::Close, "Close").clicked() {
                action = InspectorAction::Close;
            }
            if widgets::icon_button(ui, theme, Icon::Copy, "Copy value").clicked() {
                ui.ctx().copy_text(insp.text.clone());
            }
        });
    });
    ui.add_space(4.0);
    let can_edit = editable && insp.target.is_some();
    if insp.null && !insp.editing {
        ui.label(RichText::new("NULL").italics().color(theme.p.text_faint));
    }
    let avail = ui.available_height() - if can_edit { 36.0 } else { 0.0 };
    egui::ScrollArea::both().max_height(avail.max(60.0)).auto_shrink([false, false]).show(ui, |ui| {
        if insp.editing {
            ui.add(
                egui::TextEdit::multiline(&mut insp.text)
                    .font(styles.editor.font.clone())
                    .desired_width(f32::INFINITY)
                    .desired_rows(12)
                    .code_editor(),
            );
        } else if !insp.null {
            let mut t = insp.text.as_str();
            ui.add(
                egui::TextEdit::multiline(&mut t)
                    .font(styles.editor.font.clone())
                    .desired_width(f32::INFINITY)
                    .code_editor(),
            );
        }
    });
    if can_edit {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if insp.editing {
                if widgets::button(ui, theme, Some(Icon::Check), "Stage change", ButtonKind::Primary).clicked() {
                    action = InspectorAction::Save(insp.text.clone());
                    insp.editing = false;
                }
                if widgets::button(ui, theme, None, "Cancel", ButtonKind::Ghost).clicked() {
                    insp.text = insp.original.clone();
                    insp.editing = false;
                }
            } else {
                if widgets::button(ui, theme, None, "Edit", ButtonKind::Normal).clicked() {
                    insp.editing = true;
                }
                if widgets::button(ui, theme, None, "Set NULL", ButtonKind::Ghost).clicked() {
                    action = InspectorAction::SetNull;
                }
            }
        });
    }
    action
}

/// Everything the results area of a query tab shows.
#[derive(Default)]
pub struct ResultsPane {
    pub run: Option<Arc<Run>>,
    pub selected: usize,
    user_picked: bool,
    seen: usize,
    views: HashMap<u64, ResultView>,
    export_task: Option<Task<Option<(PathBuf, u64)>>>,
    pub inspector: Option<Inspector>,
}

enum MenuAction {
    Copy { header: bool },
    CopyAs(ExportFormat),
    Inspect { row: u64, col: usize },
    CopyColumnName(usize),
    SortBy(usize, bool),
}

impl ResultsPane {
    pub fn start(&mut self, run: Arc<Run>) {
        self.run = Some(run);
        self.selected = 0;
        self.user_picked = false;
        self.seen = 0;
        self.views.clear();
        self.inspector = None;
    }

    pub fn is_running(&self) -> bool {
        self.run.as_ref().is_some_and(|r| !r.is_done())
    }

    /// Whether the last run produced at least one result set.
    #[cfg(test)]
    pub fn has_results(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.outcomes().iter().any(|o| matches!(o, Outcome::Rows(_))))
    }

    /// Rows in the first result set of the last run.
    #[cfg(test)]
    pub fn total_rows(&self) -> u64 {
        let Some(r) = &self.run else { return 0 };
        r.outcomes()
            .iter()
            .find_map(|o| match o {
                Outcome::Rows(rs) => Some(rs.row_count()),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub fn cancel(&self) {
        if let Some(r) = &self.run {
            r.cancel.cancel();
        }
    }

    /// The first error of the last run: statement and character position, for the editor marker.
    pub fn first_error(&self) -> Option<(String, Option<usize>, String)> {
        self.run.as_ref()?.outcomes().into_iter().find_map(|o| match o {
            Outcome::Error { statement, error, position, .. } => Some((statement, position, error)),
            _ => None,
        })
    }

    fn pick_default(&mut self, outcomes: &[Outcome]) {
        if self.user_picked || outcomes.len() == self.seen {
            return;
        }
        self.seen = outcomes.len();
        let first_rows = outcomes.iter().position(|o| matches!(o, Outcome::Rows(_)));
        let first_err = outcomes.iter().position(|o| matches!(o, Outcome::Error { .. }));
        self.selected = first_err.or(first_rows).unwrap_or(outcomes.len().saturating_sub(1));
    }

    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, styles: &Styles, toasts: &mut Toasts, dialect: Dialect) {
        if let Some(r) = task::take(&mut self.export_task) {
            match r {
                Ok(Some((path, n))) => {
                    toasts.success(format!("Exported {}", format::rows(n)), Some(path.display().to_string()))
                }
                Ok(None) => {}
                Err(e) => toasts.error("Export failed", format!("{e:#}")),
            }
        }
        let Some(run) = self.run.clone() else {
            self.empty_ui(ui, theme);
            return;
        };
        let outcomes = run.outcomes();
        self.pick_default(&outcomes);
        if outcomes.is_empty() {
            self.running_ui(ui, theme, &run);
            return;
        }
        self.selected = self.selected.min(outcomes.len() - 1);
        let ctx = ui.ctx().clone();

        // Header: chips (several outcomes) or a summary, then find/export.
        let full = ui.available_rect_before_wrap();
        let bar_h = 34.0;
        let bar = Rect::from_min_size(full.min, vec2(full.width(), bar_h));
        let status_h = 24.0;
        let body = Rect::from_min_max(
            egui::pos2(full.left(), bar.bottom()),
            egui::pos2(full.right(), full.bottom() - status_h),
        );
        let status = Rect::from_min_max(egui::pos2(full.left(), full.bottom() - status_h), full.max);
        ui.painter().rect_filled(bar, 0.0, theme.p.bg_panel);
        ui.painter().hline(full.x_range(), bar.bottom() - 0.5, egui::Stroke::new(1.0, theme.p.border));
        ui.painter().hline(full.x_range(), status.top() + 0.5, egui::Stroke::new(1.0, theme.p.border));

        let selected = outcomes[self.selected].clone();
        child(ui, bar.shrink2(vec2(8.0, 6.0)), |ui| {
            ui.horizontal_centered(|ui| {
                if outcomes.len() > 1 {
                    egui::ScrollArea::horizontal().id_salt("chips").max_width((bar.width() - 330.0).max(120.0)).show(
                        ui,
                        |ui| {
                            ui.horizontal(|ui| {
                                for (i, o) in outcomes.iter().enumerate() {
                                    let (label, color) = chip_label(i, o, theme);
                                    if widgets::chip(ui, theme, &label, color, i == self.selected).clicked() {
                                        self.selected = i;
                                        self.user_picked = true;
                                    }
                                }
                            });
                        },
                    );
                } else {
                    let (label, color) = chip_label(0, &outcomes[0], theme);
                    ui.label(RichText::new(label).color(color).font(theme.small_font()));
                }
                if !run.is_done() {
                    widgets::spinner(ui, theme, 14.0);
                }
                if let Outcome::Rows(rs) = &selected {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        self.rows_toolbar(ui, theme, rs, dialect);
                    });
                }
            });
        });

        match &selected {
            Outcome::Rows(rs) => {
                let rs = rs.clone();
                let view = self.views.entry(rs.id).or_insert_with(|| ResultView::new(&rs));
                view.poll(&ctx, &rs);
                let show_insp = self.inspector.is_some();
                let (grid_rect, insp_rect) = if show_insp {
                    let w = (body.width() * 0.34).clamp(240.0, 520.0);
                    (
                        Rect::from_min_max(body.min, egui::pos2(body.right() - w, body.bottom())),
                        Some(Rect::from_min_max(egui::pos2(body.right() - w, body.top()), body.max)),
                    )
                } else {
                    (body, None)
                };
                let mut menu_action = None;
                let mut events = Vec::new();
                child(ui, grid_rect, |ui| {
                    let snap = view.snapshot(&rs).clone();
                    let model = ResultModel {
                        columns: &rs.columns,
                        cols: &view.cols,
                        snap: &snap,
                        view: view.view.as_ref(),
                        key: &[],
                    };
                    let out = Grid::new(&model, &mut view.grid, &styles.grid)
                        .editable(false)
                        .sort_indicator(view.sort)
                        .id_salt(("result", rs.id))
                        .show(ui, |ui, target| result_menu(ui, target, &mut menu_action));
                    events = out.events;
                    for ev in &events {
                        if let GridEvent::Activate { row, col } = ev {
                            let c = &rs.columns[view.cols[*col]];
                            self.inspector =
                                Some(Inspector::new(&c.name, &c.type_name, c.kind, model.cell(*row, *col), None));
                        }
                    }
                    if let Some(MenuAction::Inspect { row, col }) = &menu_action {
                        let c = &rs.columns[view.cols[*col]];
                        self.inspector =
                            Some(Inspector::new(&c.name, &c.type_name, c.kind, model.cell(*row, *col), None));
                    }
                    if let Some(MenuAction::Copy { header }) = &menu_action {
                        let text = sag_grid::selection_to_tsv(&model, view.grid.selection(), *header);
                        ui.ctx().copy_text(text);
                    }
                    if let Some(MenuAction::CopyAs(fmt)) = &menu_action {
                        let rows: Vec<u64> =
                            crate::gridx::selected_rows(&view.grid, sag_grid::GridModel::row_count(&model))
                                .into_iter()
                                .map(|r| model.source_row(r))
                                .collect();
                        let table = TableRef::bare("results");
                        ui.ctx().copy_text(export::to_text(&rs, &view.cols, &Rows::List(rows), *fmt, table, dialect));
                    }
                    if let Some(MenuAction::CopyColumnName(c)) = &menu_action {
                        ui.ctx().copy_text(rs.columns[view.cols[*c]].name.clone());
                    }
                });
                for ev in events {
                    if let GridEvent::HeaderClicked { col } = ev {
                        view.toggle_sort(&ctx, &rs, col);
                    }
                }
                if let Some(MenuAction::SortBy(c, d)) = menu_action {
                    view.sort = Some((c, d));
                    view.recompute(&ctx, &rs);
                }
                if let Some(r) = insp_rect {
                    ui.painter().rect_filled(r, 0.0, theme.p.bg_panel);
                    ui.painter().vline(r.left() + 0.5, r.y_range(), egui::Stroke::new(1.0, theme.p.border));
                    let close = child(ui, r.shrink(10.0), |ui| {
                        matches!(
                            inspector_ui(ui, theme, styles, self.inspector.as_mut().unwrap(), false),
                            InspectorAction::Close
                        )
                    });
                    if close {
                        self.inspector = None;
                    }
                }
                let view = self.views.get(&rs.id).unwrap();
                child(ui, status.shrink2(vec2(10.0, 0.0)), |ui| {
                    ui.horizontal_centered(|ui| rows_status(ui, theme, &rs, view));
                });
            }
            Outcome::Done { statement, affected, message, elapsed } => {
                child(ui, body.shrink(16.0), |ui| {
                    ui.label(
                        RichText::new(match affected {
                            Some(n) => format!("{} affected", format::rows(*n)),
                            None => "Statement executed".into(),
                        })
                        .font(theme.strong_font(theme.ui_size + 1.0))
                        .color(theme.p.text),
                    );
                    if let Some(m) = message {
                        ui.label(RichText::new(m).color(theme.p.text_muted));
                    }
                    ui.add_space(8.0);
                    sql_preview(ui, theme, statement);
                });
                child(ui, status.shrink2(vec2(10.0, 0.0)), |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.label(
                            RichText::new(format::duration(*elapsed))
                                .font(theme.small_font())
                                .color(theme.p.text_faint),
                        );
                    });
                });
            }
            Outcome::Error { statement, error, elapsed, .. } => {
                child(ui, body.shrink(16.0), |ui| {
                    ui.horizontal(|ui| {
                        widgets::icon(ui, Icon::Close, 16.0, theme::DANGER);
                        ui.label(
                            RichText::new(if error == "Cancelled" { "Cancelled" } else { "Error" })
                                .font(theme.strong_font(theme.ui_size + 1.0))
                                .color(theme::DANGER),
                        );
                    });
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical().max_height(body.height() * 0.6).show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(error).font(styles.editor.font.clone()).color(theme.p.text))
                                .wrap()
                                .selectable(true),
                        );
                    });
                    ui.add_space(8.0);
                    sql_preview(ui, theme, statement);
                    ui.add_space(6.0);
                    if widgets::button(ui, theme, Some(Icon::Copy), "Copy error", ButtonKind::Ghost).clicked() {
                        ui.ctx().copy_text(error.clone());
                    }
                });
                child(ui, status.shrink2(vec2(10.0, 0.0)), |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.label(
                            RichText::new(format::duration(*elapsed))
                                .font(theme.small_font())
                                .color(theme.p.text_faint),
                        );
                    });
                });
            }
        }
        ui.allocate_rect(full, Sense::hover());
    }

    fn rows_toolbar(&mut self, ui: &mut Ui, theme: &Theme, rs: &Arc<ResultSet>, dialect: Dialect) {
        let ctx = ui.ctx().clone();
        let view = self.views.entry(rs.id).or_insert_with(|| ResultView::new(rs));
        let exporting = self.export_task.as_ref().is_some_and(|t| t.is_running());
        ui.add_enabled_ui(!exporting && rs.row_count() > 0, |ui| {
            ui.menu_button(RichText::new("Export").font(theme.small_font()), |ui| {
                for f in ExportFormat::ALL {
                    if ui.button(f.label()).clicked() {
                        let job = ExportJob {
                            rs: rs.clone(),
                            columns: view.cols.clone(),
                            rows: view.rows(),
                            format: f,
                            table: TableRef::bare("results"),
                            dialect,
                            file_stem: "results".into(),
                        };
                        self.export_task = Some(export::to_file(&ctx, job));
                        ui.close();
                    }
                }
            });
        });
        if exporting {
            widgets::spinner(ui, theme, 14.0);
        }
        let resp = widgets::text_input(ui, theme, &mut view.find, "Find in results", 180.0, false);
        if resp.changed() {
            // Debounced: applied when typing pauses.
            ui.ctx().request_repaint_after(Duration::from_millis(260));
        }
        if resp.lost_focus()
            || (!resp.changed() && view.find.trim() != view.find_applied && resp.has_focus() && quiet_for(ui, 0.25))
        {
            view.apply_find(&ctx, rs);
        }
        if view.is_computing() {
            widgets::spinner(ui, theme, 14.0);
        }
    }

    fn empty_ui(&self, ui: &mut Ui, theme: &Theme) {
        let r = ui.available_rect_before_wrap();
        ui.painter().text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            "Run a query to see results here",
            theme.ui_font(),
            theme.p.text_dim,
        );
        ui.allocate_rect(r, Sense::hover());
    }

    /// Before the first result: the constellation (or a spinner in a small pane), the time so far and Cancel.
    fn running_ui(&self, ui: &mut Ui, theme: &Theme, run: &Run) {
        let r = ui.available_rect_before_wrap();
        let elapsed = run.elapsed();
        let text = if run.is_cancelled() {
            "Cancelling…".to_string()
        } else {
            format!("Running · {}", format::duration(elapsed))
        };
        let below = match crate::stars::figure_rect(r) {
            Some(fig) => {
                crate::stars::paint(&ui.painter_at(r), fig, elapsed.as_secs_f32(), theme);
                ui.ctx().request_repaint();
                Rect::from_center_size(egui::pos2(r.center().x, fig.bottom() + 52.0), vec2(260.0, 70.0))
            }
            None => {
                ui.ctx().request_repaint_after(Duration::from_millis(100));
                Rect::from_center_size(r.center(), vec2(260.0, 70.0))
            }
        };
        child(ui, below, |ui| {
            ui.vertical_centered(|ui| {
                if crate::stars::figure_rect(r).is_none() {
                    widgets::spinner(ui, theme, 20.0);
                }
                ui.label(RichText::new(text).color(theme.p.text_muted));
                ui.add_space(4.0);
                if !run.is_cancelled()
                    && widgets::button(ui, theme, Some(Icon::Stop), "Cancel", ButtonKind::Ghost).clicked()
                {
                    run.cancel.cancel();
                }
            });
        });
        ui.allocate_rect(r, Sense::hover());
    }
}

/// True when no input arrived for `secs` (for debouncing text fields).
fn quiet_for(ui: &Ui, secs: f64) -> bool {
    let id = egui::Id::unique("last-input-time");
    let now = ui.input(|i| i.time);
    let any = ui.input(|i| !i.events.is_empty());
    let last = ui.ctx().data_mut(|d| {
        let v = d.get_temp_mut_or(id, now);
        if any {
            *v = now;
        }
        *v
    });
    if now - last < secs {
        ui.ctx().request_repaint_after(Duration::from_secs_f64(secs - (now - last) + 0.01));
        false
    } else {
        true
    }
}

fn chip_label(i: usize, o: &Outcome, theme: &Theme) -> (String, egui::Color32) {
    match o {
        Outcome::Rows(rs) => {
            let n = rs.row_count();
            (format!("Result {} · {}", i + 1, format::rows(n)), theme.p.text)
        }
        Outcome::Done { affected: Some(n), .. } => {
            (format!("{} · {} affected", i + 1, format::group_digits(*n)), theme.p.text_muted)
        }
        Outcome::Done { .. } => (format!("{} · Done", i + 1), theme.p.text_muted),
        Outcome::Error { error, .. } if error == "Cancelled" => (format!("{} · Cancelled", i + 1), theme::WARN),
        Outcome::Error { .. } => (format!("{} · Error", i + 1), theme::DANGER),
    }
}

fn sql_preview(ui: &mut Ui, theme: &Theme, sql: &str) {
    let text = format::one_line(sql.trim(), 300);
    ui.label(RichText::new(text).font(egui::FontId::monospace(theme.code_size - 0.5)).color(theme.p.text_faint));
}

fn rows_status(ui: &mut Ui, theme: &Theme, rs: &ResultSet, view: &ResultView) {
    let st = rs.status();
    let small = theme.small_font();
    let muted = theme.p.text_faint;
    let mut parts = vec![format::rows(rs.row_count())];
    if let Some(v) = &view.view
        && v.filtered
    {
        parts[0] = format!("{} of {}", format::group_digits(v.rows.len() as u64), format::rows(rs.row_count()));
    }
    let elapsed = st.elapsed.unwrap_or_else(|| rs.started.elapsed());
    parts.push(format::duration(elapsed));
    if let Some(f) = st.first_rows
        && st.finished
        && elapsed > Duration::from_millis(500)
    {
        parts.push(format!("first rows {}", format::duration(f)));
    }
    parts.push(format::bytes(rs.memory_bytes()));
    ui.label(RichText::new(parts.join("  ·  ")).font(small.clone()).color(muted));
    if st.truncated {
        ui.label(RichText::new("Row limit reached").font(small.clone()).color(theme::WARN))
            .on_hover_text("More rows are available. Raise the limit next to Run to fetch them.");
    }
    if st.cancelled {
        ui.label(RichText::new("Cancelled").font(small.clone()).color(theme::WARN));
    }
    if !st.finished {
        ui.label(RichText::new("Loading…").font(small).color(theme.p.text_muted));
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}

fn result_menu(ui: &mut Ui, target: &MenuTarget, action: &mut Option<MenuAction>) {
    match target {
        MenuTarget::Cell { row, col } => {
            if ui.button("Copy").clicked() {
                *action = Some(MenuAction::Copy { header: false });
                ui.close();
            }
            if ui.button("Copy with headers").clicked() {
                *action = Some(MenuAction::Copy { header: true });
                ui.close();
            }
            ui.menu_button("Copy rows as", |ui| {
                for f in [ExportFormat::Json, ExportFormat::Csv, ExportFormat::Sql, ExportFormat::Markdown] {
                    if ui.button(f.label()).clicked() {
                        *action = Some(MenuAction::CopyAs(f));
                        ui.close();
                    }
                }
            });
            ui.separator();
            if ui.button("Inspect value").clicked() {
                *action = Some(MenuAction::Inspect { row: *row, col: *col });
                ui.close();
            }
        }
        MenuTarget::Header { col } => {
            if ui.button("Sort ascending").clicked() {
                *action = Some(MenuAction::SortBy(*col, false));
                ui.close();
            }
            if ui.button("Sort descending").clicked() {
                *action = Some(MenuAction::SortBy(*col, true));
                ui.close();
            }
            ui.separator();
            if ui.button("Copy column name").clicked() {
                *action = Some(MenuAction::CopyColumnName(*col));
                ui.close();
            }
        }
        MenuTarget::RowNumber { .. } => {
            if ui.button("Copy rows").clicked() {
                *action = Some(MenuAction::Copy { header: false });
                ui.close();
            }
            ui.menu_button("Copy rows as", |ui| {
                for f in [ExportFormat::Json, ExportFormat::Csv, ExportFormat::Sql, ExportFormat::Markdown] {
                    if ui.button(f.label()).clicked() {
                        *action = Some(MenuAction::CopyAs(f));
                        ui.close();
                    }
                }
            });
        }
    }
}
