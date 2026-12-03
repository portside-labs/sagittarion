//! A table tab: pages of a table or view (sorted and filtered by the server), staged edits applied in one
//! transaction, and the table's structure.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use egui::{Align, Layout, Rect, RichText, Sense, Ui, vec2};
use sag_core::export::ExportFormat;
use sag_core::{
    BrowseInfo, BrowseRequest, Change, ExecContext, ObjectKind, Outcome, ResultSet, Run, Snapshot, SortDir,
    TableDetails, TableRef, Value, format,
};
use sag_grid::{Grid, GridEvent, GridModel, GridState, MenuTarget};

use crate::export::{self, ExportJob, Rows};
use crate::grid_model::{Edits, TableModel, visible_columns};
use crate::results::{Inspector, InspectorAction, child, inspector_ui};
use crate::session::{Action, Conn, UiEnv};
use crate::store::PAGE_SIZES;
use crate::task::{self, Task};
use crate::theme;
use crate::widgets::{self, ButtonKind, Icon};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Data,
    Structure,
}

struct Page {
    rs: Arc<ResultSet>,
    info: BrowseInfo,
    snap: Snapshot,
    cols: Vec<usize>,
    key: Vec<usize>,
}

pub struct TableTab {
    pub id: u64,
    pub table: TableRef,
    pub kind: Option<ObjectKind>,
    pub mode: Mode,
    details: Option<TableDetails>,
    details_task: Option<Task<TableDetails>>,
    details_error: Option<String>,
    pub page_size: u64,
    offset: u64,
    order: Option<(String, SortDir)>,
    filter: String,
    filter_applied: Option<String>,
    run: Option<Arc<Run>>,
    browse_task: Option<Task<BrowseInfo>>,
    page: Option<Page>,
    error: Option<String>,
    total: Option<u64>,
    count_task: Option<Task<Option<u64>>>,
    edits: Edits,
    grid: GridState,
    apply_task: Option<Task<u64>>,
    confirm_apply: Option<Vec<Change>>,
    inspector: Option<Inspector>,
    export_task: Option<Task<Option<(PathBuf, u64)>>>,
    started: bool,
    /// When the first page started loading (egui time), for the loading animation.
    loading_since: Option<f64>,
}

enum Menu {
    Copy(bool),
    CopyAs(ExportFormat),
    Inspect(u64, usize),
    SetNull(u64, usize),
    AddRow,
    DeleteRows,
    SortBy(usize, SortDir),
    FilterBy(u64, usize),
}

impl TableTab {
    pub fn new(id: u64, table: TableRef, kind: Option<ObjectKind>, page_size: u64) -> TableTab {
        TableTab {
            id,
            table,
            kind,
            mode: Mode::Data,
            loading_since: None,
            details: None,
            details_task: None,
            details_error: None,
            page_size,
            offset: 0,
            order: None,
            filter: String::new(),
            filter_applied: None,
            run: None,
            browse_task: None,
            page: None,
            error: None,
            total: None,
            count_task: None,
            edits: Edits::default(),
            grid: GridState::default(),
            apply_task: None,
            confirm_apply: None,
            inspector: None,
            export_task: None,
            started: false,
        }
    }

    pub fn title(&self) -> String {
        self.table.name.clone()
    }

    pub fn has_edits(&self) -> bool {
        !self.edits.is_empty()
    }

    fn is_view(&self) -> bool {
        self.kind.is_some_and(|k| !matches!(k, ObjectKind::Table | ObjectKind::Collection | ObjectKind::Key))
            || self.details.as_ref().is_some_and(|d| d.is_view())
    }

    fn can_edit(&self, conn: &Conn) -> bool {
        conn.caps.edit
            && !conn.read_only
            && !self.is_view()
            && self.page.as_ref().is_some_and(|p| !p.info.key.is_empty())
    }

    fn load_details(&mut self, ctx: &egui::Context, conn: &Conn) {
        let driver = conn.driver.clone();
        let table = self.table.clone();
        self.details_error = None;
        self.details_task = Some(Task::spawn(ctx, async move { driver.table_details(&table).await }));
    }

    /// Loads the current page.
    pub fn load(&mut self, ctx: &egui::Context, conn: &Conn) {
        if let Some(r) = &self.run {
            r.cancel.cancel();
        }
        let (key_columns, rowid) = match &self.details {
            Some(d) => (d.key_columns(), d.rowid.clone()),
            None => (Vec::new(), None),
        };
        let req = BrowseRequest {
            table: self.table.clone(),
            offset: self.offset,
            limit: Some(self.page_size),
            order_by: self.order.clone().into_iter().collect(),
            filter: self.filter_applied.clone(),
            key_columns,
            rowid,
        };
        let repaint = ctx.clone();
        let run = Arc::new(Run::new(Some(Arc::new(move || repaint.request_repaint()))));
        self.run = Some(run.clone());
        self.error = None;
        let driver = conn.driver.clone();
        let read_only = conn.read_only;
        let limit = self.page_size;
        self.browse_task = Some(Task::spawn(ctx, async move {
            let ectx = ExecContext { run: run.clone(), statement: String::new(), max_rows: Some(limit), read_only };
            let info = driver.browse(&req, &ectx).await;
            run.finish();
            info
        }));
    }

    pub fn count(&mut self, ctx: &egui::Context, conn: &Conn) {
        let driver = conn.driver.clone();
        let table = self.table.clone();
        let filter = self.filter_applied.clone();
        self.total = None;
        self.count_task = Some(Task::spawn(ctx, async move { driver.count(&table, filter.as_deref()).await }));
    }

    /// Reloads everything (Cmd/Ctrl+R).
    pub fn refresh(&mut self, ctx: &egui::Context, conn: &Conn) {
        self.load_details(ctx, conn);
        self.started = true;
        self.edits.clear();
        self.load(ctx, conn);
        self.count(ctx, conn);
    }

    fn poll(&mut self, ctx: &egui::Context, conn: &Conn, env: &mut UiEnv<'_>, actions: &mut Vec<Action>) {
        if !self.started {
            self.started = true;
            self.load_details(ctx, conn);
        }
        if let Some(r) = task::take(&mut self.details_task) {
            let first = self.details.is_none();
            match r {
                Ok(d) => {
                    conn.cache.store_details(&d);
                    self.details = Some(d);
                }
                Err(e) => self.details_error = Some(format!("{e:#}")),
            }
            if first && self.page.is_none() {
                self.load(ctx, conn);
                self.count(ctx, conn);
            }
        }
        if let Some(r) = task::take(&mut self.browse_task) {
            match r {
                Ok(info) => {
                    let rs = self.run.as_ref().and_then(|run| {
                        run.outcomes().into_iter().find_map(|o| match o {
                            Outcome::Rows(rs) => Some(rs),
                            _ => None,
                        })
                    });
                    match rs {
                        Some(rs) => {
                            let snap = rs.snapshot();
                            let cols = visible_columns(&rs.columns);
                            let key = info.key.iter().map(|(_, i)| *i).collect();
                            let fresh_columns = self.page.as_ref().is_none_or(|p| p.cols.len() != cols.len());
                            if fresh_columns {
                                self.grid.reset();
                            }
                            self.page = Some(Page { rs, info, snap, cols, key });
                        }
                        None => {
                            let err = self.run.as_ref().and_then(|run| {
                                run.outcomes().into_iter().find_map(|o| match o {
                                    Outcome::Error { error, .. } => Some(error),
                                    _ => None,
                                })
                            });
                            self.error = Some(err.unwrap_or_else(|| "The table returned no rows".into()));
                        }
                    }
                }
                Err(e) => self.error = Some(sag_core::error::error_message(&e)),
            }
        }
        if let Some(r) = task::take(&mut self.count_task) {
            match r {
                Ok(n) => self.total = n,
                Err(e) => tracing::debug!("count {}: {e:#}", self.table.display()),
            }
        }
        if let Some(r) = task::take(&mut self.apply_task) {
            match r {
                Ok(n) => {
                    env.toasts.success(format!("Applied {} change{}", n, if n == 1 { "" } else { "s" }), None);
                    self.edits.clear();
                    self.load(ctx, conn);
                    self.count(ctx, conn);
                    actions.push(Action::TableChanged { table: self.table.clone(), from: self.id });
                }
                Err(e) => env.toasts.error("Changes not applied", sag_core::error::error_message(&e)),
            }
        }
        if let Some(r) = task::take(&mut self.export_task) {
            match r {
                Ok(Some((path, n))) => {
                    env.toasts.success(format!("Exported {}", format::rows(n)), Some(path.display().to_string()))
                }
                Ok(None) => {}
                Err(e) => env.toasts.error("Export failed", format!("{e:#}")),
            }
        }
        // Rows stream in for large pages: keep the snapshot current.
        if let Some(p) = &mut self.page
            && p.snap.rows != p.rs.row_count()
        {
            p.snap = p.rs.snapshot();
        }
    }

    fn guard_edits(&self, env: &mut UiEnv<'_>) -> bool {
        if self.edits.is_empty() {
            true
        } else {
            env.toasts.info("Apply or discard your changes first");
            false
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, conn: &Conn, env: &mut UiEnv<'_>, actions: &mut Vec<Action>) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx, conn, env, actions);
        let theme = env.theme;
        let full = ui.available_rect_before_wrap();
        let bar = Rect::from_min_size(full.min, vec2(full.width(), 40.0));
        let status_h = 32.0;
        let body = Rect::from_min_max(
            egui::pos2(full.left(), bar.bottom()),
            egui::pos2(full.right(), full.bottom() - if self.mode == Mode::Data { status_h } else { 0.0 }),
        );
        let status = Rect::from_min_max(egui::pos2(full.left(), full.bottom() - status_h), full.max);
        ui.painter().rect_filled(bar, 0.0, theme.p.bg_panel);
        ui.painter().hline(bar.x_range(), bar.bottom() - 0.5, egui::Stroke::new(1.0, theme.p.border));

        let editable = self.can_edit(conn);
        child(ui, bar.shrink2(vec2(10.0, 7.0)), |ui| {
            ui.horizontal_centered(|ui| {
                widgets::segmented(ui, theme, &mut self.mode, &[(Mode::Data, "Data"), (Mode::Structure, "Structure")]);
                if self.mode == Mode::Data {
                    ui.add_space(6.0);
                    if conn.caps.sql_filter {
                        widgets::icon(ui, Icon::Filter, 14.0, theme.p.text_faint);
                        let hint = if conn.caps.dialect.is_sql() {
                            "WHERE …  (Enter to apply)"
                        } else {
                            "Filter (Enter to apply)"
                        };
                        let w = (ui.available_width() - 420.0).clamp(140.0, 520.0);
                        let resp = widgets::text_input(ui, theme, &mut self.filter, hint, w, true);
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            let f = self.filter.trim().to_string();
                            let f = (!f.is_empty()).then_some(f);
                            if f != self.filter_applied && self.guard_edits(env) {
                                self.filter_applied = f;
                                self.offset = 0;
                                self.load(&ctx, conn);
                                self.count(&ctx, conn);
                            }
                        }
                    }
                    if widgets::icon_button(
                        ui,
                        theme,
                        Icon::Refresh,
                        &format!("Reload ({})", crate::query_tab::shortcut("R")),
                    )
                    .clicked()
                        && self.guard_edits(env)
                    {
                        self.load(&ctx, conn);
                        self.count(&ctx, conn);
                    }
                    if editable && widgets::icon_button(ui, theme, Icon::Plus, "Add row").clicked() {
                        self.add_row();
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.mode == Mode::Data && !self.edits.is_empty() {
                        let n = self.edits.count();
                        let applying = self.apply_task.as_ref().is_some_and(|t| t.is_running());
                        if widgets::button_enabled(
                            ui,
                            theme,
                            Some(Icon::Check),
                            &format!("Apply {n}"),
                            ButtonKind::Success,
                            !applying,
                        )
                        .clicked()
                        {
                            match self.changes() {
                                Ok(c) => self.confirm_apply = Some(c),
                                Err(e) => env.toasts.error("Cannot apply", e),
                            }
                        }
                        if widgets::button(ui, theme, None, "Discard", ButtonKind::Ghost).clicked() {
                            self.edits.clear();
                        }
                        if applying {
                            widgets::spinner(ui, theme, 14.0);
                        }
                    }
                    if self.mode == Mode::Data
                        && !editable
                        && self.page.is_some()
                        && !conn.read_only
                        && conn.caps.edit
                        && !self.is_view()
                    {
                        widgets::icon(ui, Icon::Lock, 14.0, theme.p.text_faint)
                            .on_hover_text("No primary key or unique row id: rows can't be edited here.");
                    }
                    if conn.read_only {
                        widgets::icon(ui, Icon::Lock, 14.0, theme.p.text_faint).on_hover_text("Read-only connection");
                    }
                });
            });
        });

        match self.mode {
            Mode::Data => self.data_ui(ui, body, status, conn, env, editable),
            Mode::Structure => self.structure_ui(ui, body, conn, env),
        }
        self.confirm_ui(&ctx, conn, env);
        ui.allocate_rect(full, Sense::hover());
    }

    fn add_row(&mut self) {
        if let Some(p) = &self.page {
            self.edits.inserted.push(vec![Value::Default; p.rs.columns.len()]);
            let row = p.snap.rows + self.edits.inserted.len() as u64 - 1;
            self.grid.select_cell(row, 0);
            self.grid.scroll_to(row, Some(0));
        }
    }

    /// Where the grid drew a cell in the last frame.
    #[cfg(test)]
    pub fn cell_rect(&self, row: u64, col: usize) -> Option<egui::Rect> {
        self.grid.cell_rect(row, col)
    }

    /// Whether staged edits are being applied.
    #[cfg(test)]
    pub fn is_applying(&self) -> bool {
        self.apply_task.is_some() || !self.edits.is_empty()
    }

    /// Whether the first page of rows has arrived.
    #[cfg(test)]
    pub fn is_loaded(&self) -> bool {
        self.page.as_ref().is_some_and(|p| p.rs.is_finished())
    }

    fn data_ui(&mut self, ui: &mut Ui, body: Rect, status: Rect, conn: &Conn, env: &mut UiEnv<'_>, editable: bool) {
        let theme = env.theme;
        let ctx = ui.ctx().clone();
        let loading = self.browse_task.as_ref().is_some_and(|t| t.is_running())
            || self.details_task.is_some() && self.page.is_none();
        if self.page.is_some() {
            self.loading_since = None;
        }
        let Some(page) = &self.page else {
            child(ui, body, |ui| {
                let r = ui.available_rect_before_wrap();
                if let Some(e) = &self.error {
                    child(ui, r.shrink(18.0), |ui| {
                        ui.label(
                            RichText::new("Couldn't load rows")
                                .font(theme.strong_font(theme.ui_size + 1.0))
                                .color(theme::DANGER),
                        );
                        ui.add(egui::Label::new(RichText::new(e).color(theme.p.text)).wrap().selectable(true));
                    });
                } else if loading {
                    let now = ui.input(|i| i.time);
                    let t = (now - *self.loading_since.get_or_insert(now)) as f32;
                    match crate::stars::figure_rect(r) {
                        Some(fig) => {
                            crate::stars::paint(&ui.painter_at(r), fig, t, theme);
                            ui.painter().text(
                                egui::pos2(r.center().x, fig.bottom() + 34.0),
                                egui::Align2::CENTER_CENTER,
                                "Loading rows",
                                theme.ui_font(),
                                theme.p.text_muted,
                            );
                            ui.ctx().request_repaint();
                        }
                        None => {
                            child(ui, Rect::from_center_size(r.center(), vec2(40.0, 40.0)), |ui| {
                                widgets::spinner(ui, theme, 20.0)
                            });
                        }
                    }
                }
            });
            return;
        };

        let (grid_rect, insp_rect) = if self.inspector.is_some() {
            let w = (body.width() * 0.34).clamp(240.0, 520.0);
            (
                Rect::from_min_max(body.min, egui::pos2(body.right() - w, body.bottom())),
                Some(Rect::from_min_max(egui::pos2(body.right() - w, body.top()), body.max)),
            )
        } else {
            (body, None)
        };
        let sort = self.order.as_ref().and_then(|(name, dir)| {
            page.cols.iter().position(|&c| page.rs.columns[c].name == *name).map(|i| (i, *dir == SortDir::Desc))
        });
        let mut menu = None;
        let mut events = Vec::new();
        let base_rows = page.snap.rows;
        let mut copy_text = None;
        child(ui, grid_rect, |ui| {
            let model = TableModel {
                columns: &page.rs.columns,
                cols: &page.cols,
                snap: &page.snap,
                edits: &self.edits,
                key: &page.key,
            };
            let out = Grid::new(&model, &mut self.grid, &env.styles.grid)
                .editable(editable)
                .sort_indicator(sort)
                .id_salt(("table", self.id))
                .show(ui, |ui, target| table_menu(ui, target, editable, &mut menu));
            events = out.events;
            match &menu {
                Some(Menu::Copy(h)) => copy_text = Some(sag_grid::selection_to_tsv(&model, self.grid.selection(), *h)),
                Some(Menu::Inspect(r, c)) => {
                    let col = &page.rs.columns[page.cols[*c]];
                    let target = Some((*r, page.cols[*c]));
                    self.inspector =
                        Some(Inspector::new(&col.name, &col.type_name, col.kind, model.cell(*r, *c), target));
                }
                _ => {}
            }
            for ev in &events {
                if let GridEvent::Activate { row, col } = ev {
                    let c = &page.rs.columns[page.cols[*col]];
                    self.inspector = Some(Inspector::new(
                        &c.name,
                        &c.type_name,
                        c.kind,
                        model.cell(*row, *col),
                        Some((*row, page.cols[*col])),
                    ));
                }
            }
        });
        if let Some(t) = copy_text {
            ctx.copy_text(t);
        }
        let page_cols = page.cols.clone();
        let rs = page.rs.clone();
        if let Some(Menu::CopyAs(fmt)) = &menu {
            let rows: Vec<u64> =
                crate::gridx::selected_rows(&self.grid, base_rows).into_iter().filter(|r| *r < base_rows).collect();
            ctx.copy_text(export::to_text(
                &rs,
                &page_cols,
                &Rows::List(rows),
                *fmt,
                self.table.clone(),
                conn.caps.dialect,
            ));
        }

        // Edits from the grid.
        for ev in events {
            match ev {
                GridEvent::CommitEdit { row, col, text } => {
                    let rc = page_cols[col];
                    let kind = rs.columns[rc].kind;
                    self.stage(row, rc, Value::parse_input(&text, kind), base_rows);
                }
                GridEvent::SetNull { row, col } => self.stage(row, page_cols[col], Value::Null, base_rows),
                GridEvent::DeleteRows { rows } => self.delete_rows(rows, base_rows),
                GridEvent::HeaderClicked { col } if self.guard_edits(env) => {
                    let name = rs.columns[page_cols[col]].name.clone();
                    self.order = match self.order.take() {
                        Some((n, SortDir::Asc)) if n == name => Some((name, SortDir::Desc)),
                        Some((n, SortDir::Desc)) if n == name => None,
                        _ => Some((name, SortDir::Asc)),
                    };
                    self.offset = 0;
                    self.load(&ctx, conn);
                }
                _ => {}
            }
        }
        match menu {
            Some(Menu::SetNull(r, c)) => self.stage(r, page_cols[c], Value::Null, base_rows),
            Some(Menu::AddRow) => self.add_row(),
            Some(Menu::DeleteRows) => {
                let rows = crate::gridx::selected_rows(&self.grid, base_rows + self.edits.inserted.len() as u64);
                self.delete_rows(rows, base_rows);
            }
            Some(Menu::SortBy(c, dir)) => {
                if self.guard_edits(env) {
                    self.order = Some((rs.columns[page_cols[c]].name.clone(), dir));
                    self.offset = 0;
                    self.load(&ctx, conn);
                }
            }
            Some(Menu::FilterBy(r, c)) if self.guard_edits(env) && r < base_rows => {
                let col = &rs.columns[page_cols[c]];
                let v = self.page.as_ref().unwrap().snap.cell(r, page_cols[c]).to_value();
                let d = conn.caps.dialect;
                let cond = if v.is_null() {
                    format!("{} IS NULL", d.quote_ident(&col.name))
                } else {
                    format!("{} = {}", d.quote_ident(&col.name), d.literal(&v))
                };
                self.filter = cond.clone();
                self.filter_applied = Some(cond);
                self.offset = 0;
                self.load(&ctx, conn);
                self.count(&ctx, conn);
            }
            _ => {}
        }

        if let Some(r) = insp_rect {
            ui.painter().rect_filled(r, 0.0, theme.p.bg_panel);
            ui.painter().vline(r.left() + 0.5, r.y_range(), egui::Stroke::new(1.0, theme.p.border));
            let insp = self.inspector.as_mut().unwrap();
            let action = child(ui, r.shrink(10.0), |ui| inspector_ui(ui, theme, env.styles, insp, editable));
            match action {
                InspectorAction::Close => self.inspector = None,
                InspectorAction::Save(text) => {
                    let (row, rc) = insp.target.unwrap();
                    let kind = rs.columns[rc].kind;
                    self.stage(row, rc, Value::parse_input(&text, kind), base_rows);
                }
                InspectorAction::SetNull => {
                    let (row, rc) = insp.target.unwrap();
                    self.stage(row, rc, Value::Null, base_rows);
                    self.inspector = None;
                }
                InspectorAction::None => {}
            }
        }

        // Pager.
        ui.painter().hline(status.x_range(), status.top() + 0.5, egui::Stroke::new(1.0, theme.p.border));
        ui.painter().rect_filled(status.shrink2(vec2(0.0, 0.5)).translate(vec2(0.0, 0.5)), 0.0, theme.p.bg_panel);
        let rows_here = base_rows;
        child(ui, status.shrink2(vec2(10.0, 4.0)), |ui| {
            ui.horizontal_centered(|ui| {
                let small = theme.small_font();
                let first = if rows_here == 0 { 0 } else { self.offset + 1 };
                let last = self.offset + rows_here;
                let range = format!("{}–{}", format::group_digits(first), format::group_digits(last));
                let of = match self.total {
                    Some(t) => format!(" of {}", format::group_digits(t)),
                    None if self.count_task.is_some() => " of …".into(),
                    None => String::new(),
                };
                let has_prev = self.offset > 0;
                let has_next = match self.total {
                    Some(t) => last < t,
                    None => rows_here >= self.page_size,
                };
                if widgets::icon_button_sized(ui, theme, Icon::ArrowLeft, "Previous page", 22.0, has_prev).clicked()
                    && self.guard_edits(env)
                {
                    self.offset = self.offset.saturating_sub(self.page_size);
                    self.load(&ctx, conn);
                }
                ui.label(RichText::new(format!("{range}{of}")).font(small.clone()).color(theme.p.text_muted));
                if widgets::icon_button_sized(ui, theme, Icon::ArrowRight, "Next page", 22.0, has_next).clicked()
                    && self.guard_edits(env)
                {
                    self.offset += self.page_size;
                    self.load(&ctx, conn);
                }
                let before = self.page_size;
                egui::ComboBox::from_id_salt(("page-size", self.id))
                    .selected_text(
                        RichText::new(format!("{} / page", format::group_digits(self.page_size))).font(small.clone()),
                    )
                    .width(110.0)
                    .show_ui(ui, |ui| {
                        for n in PAGE_SIZES {
                            ui.selectable_value(&mut self.page_size, n, format::group_digits(n));
                        }
                    });
                if self.page_size != before {
                    if self.guard_edits(env) {
                        self.offset = (self.offset / self.page_size) * self.page_size;
                        self.load(&ctx, conn);
                    } else {
                        self.page_size = before;
                    }
                }
                if loading {
                    widgets::spinner(ui, theme, 14.0);
                }
                if let Some(e) = &self.error {
                    ui.label(RichText::new(format::one_line(e, 160)).font(small.clone()).color(theme::DANGER))
                        .on_hover_text(e);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let exporting = self.export_task.as_ref().is_some_and(|t| t.is_running());
                    ui.add_enabled_ui(!exporting && rows_here > 0, |ui| {
                        ui.menu_button(RichText::new("Export page").font(small.clone()), |ui| {
                            for f in ExportFormat::ALL {
                                if ui.button(f.label()).clicked() {
                                    let job = ExportJob {
                                        rs: rs.clone(),
                                        columns: page_cols.clone(),
                                        rows: Rows::All,
                                        format: f,
                                        table: self.table.clone(),
                                        dialect: conn.caps.dialect,
                                        file_stem: self.table.name.clone(),
                                    };
                                    self.export_task = Some(export::to_file(&ctx, job));
                                    ui.close();
                                }
                            }
                        });
                    });
                    if let Some(p) = &self.page {
                        ui.label(
                            RichText::new(format::one_line(&p.info.sql, 120))
                                .font(egui::FontId::monospace(theme.code_size - 1.5))
                                .color(theme.p.text_dim),
                        )
                        .on_hover_text(&p.info.sql);
                    }
                });
            });
        });
        if self.browse_task.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// Stages a new value for a page row (or a new row).
    fn stage(&mut self, row: u64, rc: usize, value: Value, base_rows: u64) {
        if row >= base_rows {
            if let Some(r) = self.edits.inserted.get_mut((row - base_rows) as usize) {
                r[rc] = value;
            }
            return;
        }
        let Some(page) = &self.page else { return };
        let original = page.snap.cell(row, rc).to_value();
        if original == value {
            self.edits.updated.remove(&(row, rc));
        } else {
            self.edits.updated.insert((row, rc), value);
        }
    }

    fn delete_rows(&mut self, mut rows: Vec<u64>, base_rows: u64) {
        rows.sort_unstable();
        for &r in rows.iter().rev() {
            if r >= base_rows {
                let i = (r - base_rows) as usize;
                if i < self.edits.inserted.len() {
                    self.edits.inserted.remove(i);
                }
            } else if !self.edits.deleted.remove(&r) {
                self.edits.deleted.insert(r);
            }
        }
    }

    /// The staged edits as changes for the driver.
    fn changes(&self) -> Result<Vec<Change>, String> {
        let page = self.page.as_ref().ok_or("Nothing loaded")?;
        if page.info.key.is_empty() {
            return Err("This table has no primary key or row id".into());
        }
        let key_of = |row: u64| -> Vec<(String, Value)> {
            page.info.key.iter().map(|(name, idx)| (name.clone(), page.snap.cell(row, *idx).to_value())).collect()
        };
        let mut out = Vec::new();
        let mut rows: Vec<u64> = self.edits.updated.keys().map(|(r, _)| *r).collect();
        rows.sort_unstable();
        rows.dedup();
        for r in rows {
            if self.edits.deleted.contains(&r) {
                continue;
            }
            let mut values: Vec<(usize, Value)> = self
                .edits
                .updated
                .iter()
                .filter(|((row, _), _)| *row == r)
                .map(|((_, c), v)| (*c, v.clone()))
                .collect();
            values.sort_by_key(|(c, _)| *c);
            out.push(Change::Update {
                table: self.table.clone(),
                key: key_of(r),
                values: values.into_iter().map(|(c, v)| (page.rs.columns[c].name.clone(), v)).collect(),
            });
        }
        for &r in &self.edits.deleted {
            out.push(Change::Delete { table: self.table.clone(), key: key_of(r) });
        }
        for row in &self.edits.inserted {
            let values: Vec<(String, Value)> = row
                .iter()
                .enumerate()
                .filter(|(i, v)| !matches!(v, Value::Default) && !page.rs.columns[*i].hidden)
                .map(|(i, v)| (page.rs.columns[i].name.clone(), v.clone()))
                .collect();
            out.push(Change::Insert { table: self.table.clone(), values });
        }
        Ok(out)
    }

    fn confirm_ui(&mut self, ctx: &egui::Context, conn: &Conn, env: &mut UiEnv<'_>) {
        let Some(changes) = &self.confirm_apply else { return };
        let theme = env.theme;
        let mut decision = None;
        let modal = egui::Modal::new(egui::Id::unique(("confirm-apply", self.id))).show(ctx, |ui| {
            ui.set_width(560.0);
            widgets::heading(
                ui,
                theme,
                &format!("Apply {} change{}?", changes.len(), if changes.len() == 1 { "" } else { "s" }),
            );
            widgets::hint(ui, theme, "They run in one transaction: if any fails, none are kept.");
            ui.add_space(6.0);
            let sql: String = changes.iter().map(|c| conn.caps.dialect.change_sql(c) + ";\n").collect();
            egui::Frame::NONE.fill(theme.p.bg_editor).corner_radius(6).inner_margin(8).show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                    sag_editor::code_view(ui, &sql, conn.caps.dialect, &env.styles.editor);
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if widgets::button(ui, theme, Some(Icon::Check), "Apply", ButtonKind::Primary).clicked() {
                    decision = Some(true);
                }
                if widgets::button(ui, theme, None, "Cancel", ButtonKind::Ghost).clicked() {
                    decision = Some(false);
                }
            });
        });
        if modal.should_close() {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                let changes = self.confirm_apply.take().unwrap();
                let driver = conn.driver.clone();
                self.apply_task = Some(Task::spawn(ctx, async move { driver.apply(&changes).await }));
            }
            Some(false) => self.confirm_apply = None,
            None => {}
        }
    }

    fn structure_ui(&mut self, ui: &mut Ui, body: Rect, conn: &Conn, env: &mut UiEnv<'_>) {
        let theme = env.theme;
        child(ui, body.shrink2(vec2(16.0, 12.0)), |ui| {
            let Some(d) = &self.details else {
                if let Some(e) = &self.details_error {
                    ui.label(RichText::new(e).color(theme::DANGER));
                } else {
                    widgets::spinner(ui, theme, 18.0);
                }
                return;
            };
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(d.table.display())
                            .font(theme.strong_font(theme.ui_size + 3.0))
                            .color(theme.p.text),
                    );
                    if let Some(k) = d.kind.or(self.kind) {
                        ui.label(RichText::new(k.singular()).font(theme.small_font()).color(theme.p.text_faint));
                    }
                    if let Some(n) = d.row_estimate {
                        ui.label(
                            RichText::new(format!("≈ {}", format::rows(n)))
                                .font(theme.small_font())
                                .color(theme.p.text_faint),
                        );
                    }
                });
                if let Some(c) = &d.comment {
                    ui.label(RichText::new(c).color(theme.p.text_muted));
                }
                section(ui, theme, &format!("Columns ({})", d.columns.len()));
                egui::Grid::new(("cols", self.id)).striped(true).spacing(vec2(18.0, 6.0)).show(ui, |ui| {
                    for h in ["", "Name", "Type", "Nullable", "Default", "Extra"] {
                        ui.label(RichText::new(h).font(theme.small_font()).color(theme.p.text_faint));
                    }
                    ui.end_row();
                    for c in &d.columns {
                        if c.pk.is_some() {
                            widgets::icon(ui, Icon::Key, 13.0, theme::WARN).on_hover_text("Primary key");
                        } else {
                            ui.label("");
                        }
                        ui.label(RichText::new(&c.name).color(theme.p.text))
                            .on_hover_text(c.comment.clone().unwrap_or_default());
                        ui.label(
                            RichText::new(&c.data_type)
                                .font(egui::FontId::monospace(theme.code_size - 0.5))
                                .color(theme.syntax.keyword),
                        );
                        ui.label(RichText::new(if c.nullable { "yes" } else { "no" }).color(theme.p.text_muted));
                        ui.label(
                            RichText::new(c.default.clone().unwrap_or_default())
                                .font(egui::FontId::monospace(theme.code_size - 1.0))
                                .color(theme.p.text_muted),
                        );
                        ui.label(RichText::new(c.extra.clone().unwrap_or_default()).color(theme.p.text_faint));
                        ui.end_row();
                    }
                });
                if !d.indexes.is_empty() {
                    section(ui, theme, &format!("Indexes ({})", d.indexes.len()));
                    egui::Grid::new(("idx", self.id)).striped(true).spacing(vec2(18.0, 6.0)).show(ui, |ui| {
                        for i in &d.indexes {
                            ui.label(RichText::new(&i.name).color(theme.p.text));
                            ui.label(
                                RichText::new(i.columns.join(", "))
                                    .font(egui::FontId::monospace(theme.code_size - 0.5))
                                    .color(theme.p.text_muted),
                            );
                            let mut tags = Vec::new();
                            if i.primary {
                                tags.push("primary");
                            } else if i.unique {
                                tags.push("unique");
                            }
                            if let Some(m) = &i.method {
                                tags.push(m);
                            }
                            ui.label(RichText::new(tags.join(" · ")).color(theme.p.text_faint));
                            ui.end_row();
                        }
                    });
                }
                if !d.foreign_keys.is_empty() {
                    section(ui, theme, &format!("Foreign keys ({})", d.foreign_keys.len()));
                    egui::Grid::new(("fks", self.id)).striped(true).spacing(vec2(18.0, 6.0)).show(ui, |ui| {
                        for f in &d.foreign_keys {
                            ui.label(RichText::new(&f.name).color(theme.p.text));
                            ui.label(
                                RichText::new(format!(
                                    "({}) → {} ({})",
                                    f.columns.join(", "),
                                    f.ref_table.display(),
                                    f.ref_columns.join(", ")
                                ))
                                .color(theme.p.text_muted),
                            );
                            let mut rules = Vec::new();
                            if let Some(u) = &f.on_update {
                                rules.push(format!("on update {u}"));
                            }
                            if let Some(dl) = &f.on_delete {
                                rules.push(format!("on delete {dl}"));
                            }
                            ui.label(RichText::new(rules.join(" · ")).color(theme.p.text_faint));
                            ui.end_row();
                        }
                    });
                }
                if !d.triggers.is_empty() {
                    section(ui, theme, &format!("Triggers ({})", d.triggers.len()));
                    for t in &d.triggers {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&t.name).color(theme.p.text));
                            if let Some(tm) = &t.timing {
                                ui.label(RichText::new(tm).color(theme.p.text_faint));
                            }
                        });
                        if let Some(def) = &t.definition {
                            sag_editor::code_view(ui, def, conn.caps.dialect, &env.styles.editor);
                        }
                    }
                }
                if !d.extra.is_empty() {
                    section(ui, theme, "Details");
                    egui::Grid::new(("extra", self.id)).spacing(vec2(18.0, 6.0)).show(ui, |ui| {
                        for (k, v) in &d.extra {
                            ui.label(RichText::new(k).color(theme.p.text_faint));
                            ui.label(RichText::new(v).color(theme.p.text_muted));
                            ui.end_row();
                        }
                    });
                }
                if let Some(ddl) = &d.ddl {
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Definition")
                                .font(theme.strong_font(theme.ui_size))
                                .color(theme.p.text_muted),
                        );
                        if widgets::icon_button(ui, theme, Icon::Copy, "Copy definition").clicked() {
                            ui.ctx().copy_text(ddl.clone());
                        }
                    });
                    ui.add_space(4.0);
                    egui::Frame::NONE.fill(theme.p.bg_editor).corner_radius(6).inner_margin(10).show(ui, |ui| {
                        sag_editor::code_view(ui, ddl, conn.caps.dialect, &env.styles.editor);
                    });
                }
                ui.add_space(20.0);
            });
        });
    }
}

fn section(ui: &mut Ui, theme: &crate::theme::Theme, title: &str) {
    ui.add_space(14.0);
    ui.label(RichText::new(title).font(theme.strong_font(theme.ui_size)).color(theme.p.text_muted));
    ui.add_space(4.0);
}

fn table_menu(ui: &mut Ui, target: &MenuTarget, editable: bool, menu: &mut Option<Menu>) {
    fn item(ui: &mut Ui, menu: &mut Option<Menu>, label: &str, m: Menu) {
        if ui.button(label).clicked() {
            *menu = Some(m);
            ui.close();
        }
    }
    match *target {
        MenuTarget::Cell { row, col } => {
            item(ui, menu, "Copy", Menu::Copy(false));
            item(ui, menu, "Copy with headers", Menu::Copy(true));
            ui.menu_button("Copy rows as", |ui| {
                for f in [ExportFormat::Json, ExportFormat::Csv, ExportFormat::Sql, ExportFormat::Markdown] {
                    if ui.button(f.label()).clicked() {
                        *menu = Some(Menu::CopyAs(f));
                        ui.close();
                    }
                }
            });
            ui.separator();
            item(ui, menu, if editable { "Inspect / edit value" } else { "Inspect value" }, Menu::Inspect(row, col));
            item(ui, menu, "Filter by this value", Menu::FilterBy(row, col));
            if editable {
                item(ui, menu, "Set NULL", Menu::SetNull(row, col));
                ui.separator();
                item(ui, menu, "Add row", Menu::AddRow);
                item(ui, menu, "Delete row", Menu::DeleteRows);
            }
        }
        MenuTarget::Header { col } => {
            item(ui, menu, "Sort ascending", Menu::SortBy(col, SortDir::Asc));
            item(ui, menu, "Sort descending", Menu::SortBy(col, SortDir::Desc));
        }
        MenuTarget::RowNumber { .. } => {
            item(ui, menu, "Copy rows", Menu::Copy(false));
            ui.menu_button("Copy rows as", |ui| {
                for f in [ExportFormat::Json, ExportFormat::Csv, ExportFormat::Sql, ExportFormat::Markdown] {
                    if ui.button(f.label()).clicked() {
                        *menu = Some(Menu::CopyAs(f));
                        ui.close();
                    }
                }
            });
            if editable {
                ui.separator();
                item(ui, menu, "Add row", Menu::AddRow);
                item(ui, menu, "Delete rows", Menu::DeleteRows);
            }
        }
    }
}
