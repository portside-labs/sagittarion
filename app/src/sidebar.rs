//! The schema tree: schemas → kinds → objects → columns, loaded lazily and drawn as a virtual list so a
//! database with 100,000 tables scrolls as smoothly as one with ten. The flattened rows are rebuilt only
//! when something they show changes, so a frame costs the visible rows, not the whole tree.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use egui::{Align2, Color32, Rect, RichText, Sense, Ui, pos2, vec2};
use sag_core::{
    Catalog, ColumnInfo, Dialect, ListRequest, ObjectKind, ObjectRef, ObjectSummary, TableRef, ddl, format,
};

use crate::session::{Action, Conn};
use crate::task::{self, Task};
use crate::theme::Theme;
use crate::widgets::{self, Icon};

const PAGE: usize = 1000;
const ROW_H: f32 = 24.0;

type GroupKey = (Option<String>, ObjectKind);

struct Group {
    items: Vec<ObjectSummary>,
    task: Option<Task<Vec<ObjectSummary>>>,
    limit: usize,
    error: Option<String>,
    /// The server-side filter the items were loaded with.
    filter: Option<String>,
    loaded: bool,
}

impl Group {
    fn truncated(&self) -> bool {
        self.loaded && self.items.len() >= self.limit
    }
}

enum Cols {
    Loading(Task<sag_core::TableDetails>),
    Ready(Vec<ColumnInfo>),
    Failed(String),
}

#[derive(Default)]
pub struct Tree {
    pub filter: String,
    pub catalog: Option<Catalog>,
    catalog_task: Option<Task<Catalog>>,
    pub error: Option<String>,
    expanded: HashSet<String>,
    groups: HashMap<GroupKey, Group>,
    columns: HashMap<(Option<String>, String), Cols>,
    selected: Option<String>,
    first_load: bool,
    filter_changed_at: Option<f64>,
    /// Bumped whenever something the rows show changes (besides the filter, which is compared).
    generation: u64,
    rows_cache: Option<(u64, String, Arc<Vec<Row>>)>,
}

enum Row {
    Schema { name: String, total: u64, system: bool },
    Kind { schema: Option<String>, kind: ObjectKind, count: Option<u64>, depth: u8 },
    Object { key: GroupKey, index: usize, depth: u8 },
    Column { info: ColumnInfo, depth: u8 },
    More { key: GroupKey, depth: u8 },
    Note { text: String, depth: u8, error: bool },
    Spinner { depth: u8 },
}

fn schema_key(s: &str) -> String {
    format!("s:{s}")
}

fn kind_key(s: &Option<String>, k: ObjectKind) -> String {
    format!("k:{}:{k:?}", s.as_deref().unwrap_or(""))
}

fn object_key(s: &Option<String>, name: &str) -> String {
    format!("o:{}:{name}", s.as_deref().unwrap_or(""))
}

/// Opens in a data tab.
pub fn opens_as_table(kind: ObjectKind) -> bool {
    kind.is_relation() || kind == ObjectKind::Key
}

impl Tree {
    /// Reloads the catalog and every loaded group.
    pub fn refresh(&mut self, ctx: &egui::Context, conn: &Conn) {
        let driver = conn.driver.clone();
        self.catalog_task = Some(Task::spawn(ctx, async move { driver.catalog().await }));
        let keys: Vec<GroupKey> = self.groups.iter().filter(|(_, g)| g.loaded).map(|(k, _)| k.clone()).collect();
        for k in keys {
            self.load_group(ctx, conn, k);
        }
        self.columns.clear();
        conn.cache.clear_columns();
        self.generation += 1;
    }

    pub fn start(&mut self, ctx: &egui::Context, conn: &Conn) {
        self.first_load = true;
        self.refresh(ctx, conn);
    }

    fn load_group(&mut self, ctx: &egui::Context, conn: &Conn, key: GroupKey) {
        let filter = self.server_filter(key.1);
        let g = self.groups.entry(key.clone()).or_insert_with(|| Group {
            items: Vec::new(),
            task: None,
            limit: PAGE,
            error: None,
            filter: None,
            loaded: false,
        });
        let req =
            ListRequest { schema: key.0.clone(), kind: Some(key.1), filter: filter.clone(), limit: Some(g.limit) };
        g.filter = filter;
        let driver = conn.driver.clone();
        g.task = Some(Task::spawn(ctx, async move { driver.list_objects(&req).await }));
        self.generation += 1;
    }

    /// The filter to send to the server for a group: only for Redis keys and groups too big to load whole.
    fn server_filter(&self, kind: ObjectKind) -> Option<String> {
        let f = self.filter.trim();
        if f.is_empty() {
            return None;
        }
        Some(if kind == ObjectKind::Key { format!("*{f}*") } else { f.to_string() })
    }

    fn poll(&mut self, ctx: &egui::Context, conn: &Conn) {
        if let Some(r) = task::take(&mut self.catalog_task) {
            self.generation += 1;
            match r {
                Ok(cat) => {
                    conn.cache.set_catalog(&cat);
                    if self.first_load {
                        self.first_load = false;
                        self.auto_expand(ctx, conn, &cat);
                    }
                    self.error = None;
                    self.catalog = Some(cat);
                }
                Err(e) => self.error = Some(sag_core::error::error_message(&e)),
            }
        }
        let mut finished = Vec::new();
        let mut changed = false;
        for (k, g) in self.groups.iter_mut() {
            if let Some(r) = task::take(&mut g.task) {
                changed = true;
                g.loaded = true;
                match r {
                    Ok(items) => {
                        g.items = items;
                        g.error = None;
                        finished.push(k.clone());
                    }
                    Err(e) => g.error = Some(sag_core::error::error_message(&e)),
                }
            }
        }
        for k in finished {
            if k.1.is_relation() && self.groups[&k].filter.is_none() {
                conn.cache.set_objects(k.0.clone(), k.1, &self.groups[&k].items);
            }
        }
        let mut done = Vec::new();
        for (k, c) in self.columns.iter_mut() {
            if let Cols::Loading(t) = c
                && let Some(r) = t.poll()
            {
                *c = match r {
                    Ok(d) => {
                        conn.cache.store_details(&d);
                        Cols::Ready(d.columns)
                    }
                    Err(e) => Cols::Failed(sag_core::error::error_message(&e)),
                };
                done.push(k.clone());
            }
        }
        if changed || !done.is_empty() {
            self.generation += 1;
        }
        // Filter typed: reload groups that need the server to filter (debounced).
        if let Some(at) = self.filter_changed_at {
            let now = ctx.input(|i| i.time);
            if now - at > 0.3 {
                self.filter_changed_at = None;
                let keys: Vec<GroupKey> = self
                    .groups
                    .iter()
                    .filter(|(k, g)| g.loaded && (g.truncated() || g.filter.is_some() || k.1 == ObjectKind::Key))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in keys {
                    if self.groups[&k].filter != self.server_filter(k.1) {
                        self.load_group(ctx, conn, k);
                    }
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(320));
            }
        }
    }

    fn auto_expand(&mut self, ctx: &egui::Context, conn: &Conn, cat: &Catalog) {
        let schema = if cat.flat {
            cat.schemas.first().map(|s| s.name.clone())
        } else {
            let d = cat.default_schema.clone().filter(|d| cat.schemas.iter().any(|s| s.name == *d));
            let d = d.or_else(|| {
                (cat.schemas.iter().filter(|s| !s.system).count() == 1)
                    .then(|| cat.schemas.iter().find(|s| !s.system).unwrap().name.clone())
            });
            if let Some(d) = &d {
                self.expanded.insert(schema_key(d));
            }
            d
        };
        self.generation += 1;
        if cat.schemas.is_empty() && !cat.flat {
            return;
        }
        let kinds = self.kinds_for(conn, cat, schema.as_deref());
        if let Some((k, _)) = kinds.iter().find(|(k, c)| {
            matches!(k, ObjectKind::Table | ObjectKind::Collection | ObjectKind::Key) && c.is_none_or(|n| n > 0)
        }) {
            self.expanded.insert(kind_key(&schema, *k));
            self.load_group(ctx, conn, (schema.clone(), *k));
        }
    }

    fn kinds_for(&self, conn: &Conn, cat: &Catalog, schema: Option<&str>) -> Vec<(ObjectKind, Option<u64>)> {
        let summary = schema.and_then(|s| cat.schemas.iter().find(|x| x.name == s));
        match summary {
            Some(s) if !s.counts.is_empty() => {
                let mut v: Vec<(ObjectKind, Option<u64>)> = conn
                    .caps
                    .object_kinds
                    .iter()
                    .filter_map(|k| s.counts.iter().find(|(c, _)| c == k).map(|(k, n)| (*k, *n)))
                    .collect();
                for (k, n) in &s.counts {
                    if !v.iter().any(|(x, _)| x == k) {
                        v.push((*k, *n));
                    }
                }
                v.retain(|(_, n)| n.is_none_or(|n| n > 0));
                v
            }
            _ => conn.caps.object_kinds.iter().map(|k| (*k, None)).collect(),
        }
    }

    /// The rows to draw, rebuilt only when the tree or the filter changed since the last frame.
    fn cached_rows(&mut self, conn: &Conn) -> Arc<Vec<Row>> {
        if let Some((generation, filter, rows)) = &self.rows_cache
            && *generation == self.generation
            && *filter == self.filter
        {
            return rows.clone();
        }
        let rows = Arc::new(self.rows(conn));
        self.rows_cache = Some((self.generation, self.filter.clone(), rows.clone()));
        rows
    }

    fn rows(&self, conn: &Conn) -> Vec<Row> {
        let mut rows = Vec::new();
        let Some(cat) = &self.catalog else { return rows };
        let filter = self.filter.trim().to_lowercase();
        let push_kinds = |rows: &mut Vec<Row>, schema: Option<String>, depth: u8| {
            for (kind, count) in self.kinds_for(conn, cat, schema.as_deref()) {
                let key = (schema.clone(), kind);
                let group = self.groups.get(&key);
                // With a filter, hide loaded groups without matches.
                if !filter.is_empty()
                    && let Some(g) = group.filter(|g| g.loaded && g.filter.is_none() && !g.truncated())
                    && !g.items.iter().any(|o| o.name.to_lowercase().contains(&filter))
                {
                    continue;
                }
                rows.push(Row::Kind { schema: schema.clone(), kind, count, depth });
                if !self.expanded.contains(&kind_key(&schema, kind)) {
                    continue;
                }
                match group {
                    None => rows.push(Row::Spinner { depth: depth + 1 }),
                    Some(g) => {
                        if let Some(e) = &g.error {
                            rows.push(Row::Note { text: e.clone(), depth: depth + 1, error: true });
                        }
                        if !g.loaded && g.task.is_some() {
                            rows.push(Row::Spinner { depth: depth + 1 });
                        }
                        let mut shown = 0;
                        for (i, o) in g.items.iter().enumerate() {
                            if !filter.is_empty() && !o.name.to_lowercase().contains(&filter) && g.filter.is_none() {
                                continue;
                            }
                            shown += 1;
                            rows.push(Row::Object { key: key.clone(), index: i, depth: depth + 1 });
                            if opens_as_table(kind) && self.expanded.contains(&object_key(&schema, &o.name)) {
                                match self.columns.get(&(schema.clone(), o.name.clone())) {
                                    Some(Cols::Ready(cols)) => {
                                        for c in cols {
                                            rows.push(Row::Column { info: c.clone(), depth: depth + 2 });
                                        }
                                    }
                                    Some(Cols::Failed(e)) => {
                                        rows.push(Row::Note { text: e.clone(), depth: depth + 2, error: true })
                                    }
                                    _ => rows.push(Row::Spinner { depth: depth + 2 }),
                                }
                            }
                        }
                        if g.loaded && shown == 0 && g.error.is_none() {
                            rows.push(Row::Note {
                                text: if filter.is_empty() { "None".into() } else { "No matches".into() },
                                depth: depth + 1,
                                error: false,
                            });
                        }
                        if g.truncated() {
                            rows.push(Row::More { key: key.clone(), depth: depth + 1 });
                        }
                    }
                }
            }
        };
        if cat.flat || cat.schemas.is_empty() {
            push_kinds(&mut rows, cat.schemas.first().map(|s| s.name.clone()), 0);
        } else {
            let mut schemas: Vec<&sag_core::SchemaSummary> = cat.schemas.iter().collect();
            schemas.sort_by_key(|s| s.system);
            for s in schemas {
                rows.push(Row::Schema { name: s.name.clone(), total: s.total(), system: s.system });
                if self.expanded.contains(&schema_key(&s.name)) {
                    push_kinds(&mut rows, Some(s.name.clone()), 1);
                }
            }
        }
        rows
    }

    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, conn: &Conn, actions: &mut Vec<Action>) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx, conn);
        // Filter box.
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            let w = ui.available_width() - 40.0;
            let resp = widgets::text_input(ui, theme, &mut self.filter, "Filter objects", w, false);
            if resp.changed() {
                self.filter_changed_at = Some(ui.input(|i| i.time));
            }
            let spinning = self.catalog_task.is_some() || self.groups.values().any(|g| g.task.is_some());
            if spinning {
                widgets::spinner(ui, theme, 16.0);
            } else if widgets::icon_button(ui, theme, Icon::Refresh, "Refresh schema").clicked() {
                self.refresh(&ctx, conn);
            }
        });
        ui.add_space(6.0);
        if let Some(e) = &self.error {
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                ui.add(egui::Label::new(RichText::new(e).font(theme.small_font()).color(crate::theme::DANGER)).wrap());
            });
        }
        if self.catalog.is_none() {
            if self.catalog_task.is_some() {
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    widgets::spinner(ui, theme, 16.0);
                });
            }
            return;
        }

        let rows = self.cached_rows(conn);
        let mut clicked: Option<usize> = None;
        let mut toggled: Option<usize> = None;
        let mut menu_action: Option<Action> = None;
        let mut more: Option<GroupKey> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt("tree").show_rows(
            ui,
            ROW_H,
            rows.len(),
            |ui, range| {
                for i in range {
                    let row = &rows[i];
                    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                    let depth = match row {
                        Row::Schema { .. } => 0,
                        Row::Kind { depth, .. }
                        | Row::Object { depth, .. }
                        | Row::Column { depth, .. }
                        | Row::More { depth, .. }
                        | Row::Note { depth, .. }
                        | Row::Spinner { depth } => *depth,
                    };
                    let x0 = rect.left() + 8.0 + depth as f32 * 14.0;
                    let p = ui.painter();
                    let interactive =
                        matches!(row, Row::Schema { .. } | Row::Kind { .. } | Row::Object { .. } | Row::More { .. });
                    let selected = match row {
                        Row::Object { key, index, .. } => {
                            self.selected.as_deref() == Some(&object_key(&key.0, &self.groups[key].items[*index].name))
                        }
                        _ => false,
                    };
                    if interactive {
                        let label = match row {
                            Row::Schema { name, .. } => name.clone(),
                            Row::Kind { kind, .. } => kind.plural().to_string(),
                            Row::Object { key, index, .. } => self.groups[key].items[*index].name.clone(),
                            _ => "Load more".to_string(),
                        };
                        widgets::a11y_selected(&resp, egui::Role::TreeItem, true, selected, &label);
                    } else if let Row::Column { info, .. } = row {
                        widgets::a11y(&resp, egui::Role::TreeItem, true, &info.name);
                    }
                    if selected {
                        p.rect_filled(rect.shrink2(vec2(4.0, 1.0)), 5.0, theme.p.bg_fill_selected);
                    } else if interactive && resp.hovered() {
                        p.rect_filled(rect.shrink2(vec2(4.0, 1.0)), 5.0, theme.p.bg_hover);
                    }
                    let cy = rect.center().y;
                    let chevron = |open: bool| {
                        let r = Rect::from_center_size(pos2(x0 + 6.0, cy), vec2(12.0, 12.0));
                        widgets::paint_icon(
                            p,
                            r,
                            if open { Icon::ChevronDown } else { Icon::ChevronRight },
                            theme.p.text_faint,
                        );
                    };
                    let font = theme.ui_font();
                    let small = theme.small_font();
                    let text_x = x0 + 34.0;
                    let clip = |p: &egui::Painter, x: f32, text: &str, f: egui::FontId, c: Color32, right_pad: f32| {
                        let max = (rect.right() - right_pad - x).max(10.0);
                        let g = p.layout(text.to_string(), f, c, f32::INFINITY);
                        let clipped = p.with_clip_rect(
                            Rect::from_min_max(pos2(x, rect.top()), pos2(x + max, rect.bottom()))
                                .intersect(p.clip_rect()),
                        );
                        clipped.galley(pos2(x, cy - g.size().y / 2.0), g, c);
                    };
                    // A name and, right-aligned, a quieter note (a type, a signature). When they don't both
                    // fit, the note gives way first, down to 40% of the room, and both end in "…" rather than
                    // running into each other.
                    let pair = |p: &egui::Painter, x: f32, name: &str, color: Color32, note: Option<&str>| {
                        let right = rect.right() - 12.0;
                        let room = (right - x).max(10.0);
                        let gap = 10.0;
                        let fitted = |text: &str, f: &egui::FontId, c: Color32, width: f32| {
                            let mut job = egui::text::LayoutJob::single_section(
                                text.to_string(),
                                egui::TextFormat::simple(f.clone(), c),
                            );
                            job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(1.0));
                            p.layout_job(job)
                        };
                        let name_w = p.layout_no_wrap(name.to_string(), font.clone(), color).size().x;
                        let note_w = note.map_or(0.0, |n| {
                            p.layout_no_wrap(n.to_string(), small.clone(), theme.p.tree_meta).size().x
                        });
                        let (name_room, note_room) = match note {
                            None => (room, 0.0),
                            Some(_) if name_w + gap + note_w <= room => (name_w + 1.0, note_w + 1.0),
                            Some(_) => {
                                let note_room = note_w.min((room - name_w - gap).max(room * 0.4));
                                (room - note_room - gap, note_room)
                            }
                        };
                        let g = fitted(name, &font, color, name_room);
                        p.galley(pos2(x, cy - g.size().y / 2.0), g, color);
                        if let Some(n) = note {
                            let g = fitted(n, &small, theme.p.tree_meta, note_room);
                            p.galley(pos2(right - g.size().x, cy - g.size().y / 2.0), g, theme.p.tree_meta);
                        }
                    };
                    match row {
                        Row::Schema { name, total, system } => {
                            chevron(self.expanded.contains(&schema_key(name)));
                            widgets::paint_icon(
                                p,
                                Rect::from_center_size(pos2(x0 + 22.0, cy), vec2(14.0, 14.0)),
                                Icon::Schema,
                                theme.p.text_faint,
                            );
                            let color = if *system { theme.p.text_faint } else { theme.p.tree_text_strong };
                            clip(p, text_x, name, font.clone(), color, 50.0);
                            if *total > 0 {
                                p.text(
                                    pos2(rect.right() - 12.0, cy),
                                    Align2::RIGHT_CENTER,
                                    format::group_digits(*total),
                                    small.clone(),
                                    theme.p.tree_meta,
                                );
                            }
                        }
                        Row::Kind { schema, kind, count, .. } => {
                            chevron(self.expanded.contains(&kind_key(schema, *kind)));
                            widgets::paint_icon(
                                p,
                                Rect::from_center_size(pos2(x0 + 22.0, cy), vec2(14.0, 14.0)),
                                kind_icon(*kind),
                                theme.p.text_faint,
                            );
                            clip(p, text_x, kind.plural(), font.clone(), theme.p.tree_heading, 50.0);
                            if let Some(n) = count {
                                p.text(
                                    pos2(rect.right() - 12.0, cy),
                                    Align2::RIGHT_CENTER,
                                    format::group_digits(*n),
                                    small.clone(),
                                    theme.p.tree_meta,
                                );
                            }
                        }
                        Row::Object { key, index, .. } => {
                            let o = &self.groups[key].items[*index];
                            let kind = o.kind.unwrap_or(key.1);
                            if opens_as_table(kind) && kind != ObjectKind::Key {
                                chevron(self.expanded.contains(&object_key(&key.0, &o.name)));
                            }
                            widgets::paint_icon(
                                p,
                                Rect::from_center_size(pos2(x0 + 22.0, cy), vec2(14.0, 14.0)),
                                kind_icon(kind),
                                theme.p.text_faint,
                            );
                            let meta =
                                o.detail.clone().or_else(|| o.table.as_ref().map(|t| format!("on {t}"))).or_else(
                                    || o.row_estimate.filter(|n| *n > 0).map(|n| format!("≈{}", short_count(n))),
                                );
                            let meta = meta.map(|m| format::one_line(&m, 200));
                            pair(p, text_x, &o.name, theme.p.tree_text, meta.as_deref());
                            let tip = o.comment.clone().unwrap_or_default();
                            if !tip.is_empty() {
                                resp.clone().on_hover_text(tip);
                            }
                        }
                        Row::Column { info, .. } => {
                            let icon = if info.pk.is_some() { Icon::Key } else { Icon::Dot };
                            let color = if info.pk.is_some() { crate::theme::WARN } else { theme.p.text_dim };
                            let sz = if info.pk.is_some() { 12.0 } else { 6.0 };
                            widgets::paint_icon(
                                p,
                                Rect::from_center_size(pos2(x0 + 22.0, cy), vec2(sz, sz)),
                                icon,
                                color,
                            );
                            let t = format::one_line(&format::short_type(&info.data_type), 200);
                            pair(p, text_x, &info.name, theme.p.tree_text, Some(&t));
                            resp.clone().on_hover_ui(|ui| column_tip(ui, info));
                        }
                        Row::More { .. } => {
                            clip(p, text_x, "Load more…", small.clone(), theme.p.text_muted, 10.0);
                        }
                        Row::Note { text, error, .. } => {
                            clip(
                                p,
                                text_x,
                                text,
                                small.clone(),
                                if *error { crate::theme::DANGER } else { theme.p.text_dim },
                                10.0,
                            );
                            if *error {
                                resp.clone().on_hover_text(text);
                            }
                        }
                        Row::Spinner { .. } => {
                            let t = ui.input(|i| i.time) as f32;
                            let c = pos2(text_x + 6.0, cy);
                            let pts: Vec<_> = (0..=12)
                                .map(|k| {
                                    let a = t * 6.0 + k as f32 / 12.0 * 4.4;
                                    pos2(c.x + 5.0 * a.cos(), c.y + 5.0 * a.sin())
                                })
                                .collect();
                            p.add(egui::Shape::line(pts, egui::Stroke::new(1.4, theme.p.text_faint)));
                            ui.ctx().request_repaint_after(Duration::from_millis(30));
                        }
                    }
                    if resp.clicked() {
                        clicked = Some(i);
                        // A click on the chevron of a table only toggles its columns.
                        if let Some(pos) = resp.interact_pointer_pos()
                            && pos.x < x0 + 14.0
                        {
                            toggled = Some(i);
                        }
                    }
                    let d = conn.caps.dialect;
                    match row {
                        Row::Object { key, index, .. } => {
                            let o = &self.groups[key].items[*index];
                            let kind = o.kind.unwrap_or(key.1);
                            resp.context_menu(|ui| object_menu(ui, conn, o, &key.0, kind, &mut menu_action));
                        }
                        // Every group offers them all (a kind with nothing in it may have no group), its own first.
                        Row::Kind { schema, kind, .. } if !ddl::template_kinds(d).is_empty() => {
                            let mut kinds = ddl::template_kinds(d).to_vec();
                            if let Some(i) = kinds.iter().position(|k| k == kind) {
                                let own = kinds.remove(i);
                                kinds.insert(0, own);
                            }
                            resp.context_menu(|ui| new_menu(ui, d, schema.as_deref(), &kinds, &mut menu_action));
                        }
                        Row::Schema { name, system: false, .. } if !ddl::template_kinds(d).is_empty() => {
                            resp.context_menu(|ui| {
                                new_menu(ui, d, Some(name), ddl::template_kinds(d), &mut menu_action)
                            });
                        }
                        _ => {}
                    }
                    if let Row::More { key, .. } = row
                        && resp.clicked()
                    {
                        more = Some(key.clone());
                    }
                }
            },
        );

        if let Some(a) = menu_action {
            if let Action::ToggleColumns(schema, name) = &a {
                self.toggle_columns(&ctx, conn, schema.clone(), name.clone());
            } else {
                actions.push(a);
            }
        }
        if let Some(k) = more {
            if let Some(g) = self.groups.get_mut(&k) {
                g.limit *= 4;
            }
            self.load_group(&ctx, conn, k);
            return;
        }
        let Some(i) = clicked else { return };
        match &rows[i] {
            Row::Schema { name, .. } => {
                self.generation += 1;
                let k = schema_key(name);
                if !self.expanded.remove(&k) {
                    self.expanded.insert(k);
                }
            }
            Row::Kind { schema, kind, .. } => {
                self.generation += 1;
                let k = kind_key(schema, *kind);
                if !self.expanded.remove(&k) {
                    self.expanded.insert(k);
                    let key = (schema.clone(), *kind);
                    let needs = self.groups.get(&key).is_none_or(|g| !g.loaded && g.task.is_none());
                    if needs {
                        self.load_group(&ctx, conn, key);
                    }
                }
            }
            Row::Object { key, index, .. } => {
                let o = self.groups[key].items[*index].clone();
                let kind = o.kind.unwrap_or(key.1);
                self.selected = Some(object_key(&key.0, &o.name));
                if toggled == Some(i) && opens_as_table(kind) && kind != ObjectKind::Key {
                    self.toggle_columns(&ctx, conn, key.0.clone(), o.name.clone());
                } else if opens_as_table(kind) {
                    actions.push(Action::OpenTable { table: o.table_ref(), kind: Some(kind) });
                } else {
                    actions.push(Action::ShowDefinition(ObjectRef::from(&o)));
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub fn item_count_for_tests(&self) -> usize {
        self.catalog.as_ref().map_or(0, |_| self.groups.len())
            + self.groups.values().map(|g| g.items.len()).sum::<usize>()
    }

    /// Opens every schema and every kind, with room for all their objects.
    #[cfg(test)]
    pub fn expand_all_for_tests(&mut self, ctx: &egui::Context, conn: &Conn) {
        let Some(cat) = self.catalog.clone() else { return };
        self.generation += 1;
        for s in &cat.schemas {
            self.expanded.insert(schema_key(&s.name));
            for (kind, _) in self.kinds_for(conn, &cat, Some(&s.name)) {
                let schema = Some(s.name.clone());
                self.expanded.insert(kind_key(&schema, kind));
                self.groups.entry((schema.clone(), kind)).or_insert_with(|| Group {
                    items: Vec::new(),
                    task: None,
                    limit: PAGE,
                    error: None,
                    filter: None,
                    loaded: false,
                });
                self.groups.get_mut(&(schema.clone(), kind)).unwrap().limit = 1_000_000;
                self.load_group(ctx, conn, (schema, kind));
            }
        }
    }

    #[cfg(test)]
    pub fn is_loading_for_tests(&self) -> bool {
        self.catalog_task.is_some() || self.groups.values().any(|g| g.task.is_some())
    }

    fn toggle_columns(&mut self, ctx: &egui::Context, conn: &Conn, schema: Option<String>, name: String) {
        self.generation += 1;
        let k = object_key(&schema, &name);
        if self.expanded.remove(&k) {
            return;
        }
        self.expanded.insert(k);
        let ck = (schema.clone(), name.clone());
        if matches!(self.columns.get(&ck), Some(Cols::Ready(_)) | Some(Cols::Loading(_))) {
            return;
        }
        let driver = conn.driver.clone();
        let t = TableRef { catalog: None, schema, name };
        self.columns.insert(ck, Cols::Loading(Task::spawn(ctx, async move { driver.table_details(&t).await })));
    }
}

fn short_count(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{}k", n / 1000),
        1_000_000..=999_999_999 => format!("{:.1}M", n as f64 / 1e6),
        _ => format!("{:.1}B", n as f64 / 1e9),
    }
}

/// The full story of a column in the tree: its name and type as the database gives them, and what else
/// there is to know.
fn column_tip(ui: &mut Ui, c: &ColumnInfo) {
    ui.strong(&c.name);
    ui.label(&c.data_type);
    let mut facts = Vec::new();
    if c.pk.is_some() {
        facts.push("primary key".to_string());
    }
    if !c.nullable {
        facts.push("not null".to_string());
    }
    if let Some(e) = &c.extra {
        facts.push(e.clone());
    }
    if let Some(d) = &c.default {
        facts.push(format!("default {}", format::one_line(d, 60)));
    }
    if !facts.is_empty() {
        ui.weak(facts.join(" · "));
    }
    if let Some(comment) = c.comment.as_deref().filter(|s| !s.is_empty()) {
        ui.label(comment);
    }
}

pub fn kind_icon(kind: ObjectKind) -> Icon {
    match kind {
        ObjectKind::Table | ObjectKind::ForeignTable | ObjectKind::Collection => Icon::Table,
        ObjectKind::View | ObjectKind::MaterializedView => Icon::View,
        ObjectKind::Function | ObjectKind::Procedure => Icon::Function,
        ObjectKind::Index => Icon::Index,
        ObjectKind::Trigger => Icon::Trigger,
        ObjectKind::Sequence => Icon::Sequence,
        ObjectKind::Type => Icon::Type,
        ObjectKind::Key => Icon::Key,
        ObjectKind::Dictionary | ObjectKind::Stage | ObjectKind::Other => Icon::Columns,
    }
}

/// "New function" and the like: a new query tab holding a starting point for the object.
fn new_menu(ui: &mut Ui, d: Dialect, schema: Option<&str>, kinds: &[ObjectKind], action: &mut Option<Action>) {
    for &k in kinds {
        let Some(sql) = ddl::template(d, k, schema) else { continue };
        let label = format!("New {}", k.singular());
        if ui.button(&label).clicked() {
            *action = Some(Action::NewQuery { title: Some(label), sql, run: false });
            ui.close();
        }
    }
}

/// `group_schema` is the schema of the group the object is listed in, which keys what the tree has open
/// (it can differ from the object's own, e.g. SQLite's `main` against none).
fn object_menu(
    ui: &mut Ui,
    conn: &Conn,
    o: &ObjectSummary,
    group_schema: &Option<String>,
    kind: ObjectKind,
    action: &mut Option<Action>,
) {
    let mut item = |ui: &mut Ui, label: &str, a: Action| {
        if ui.button(label).clicked() {
            *action = Some(a);
            ui.close();
        }
    };
    let t = o.table_ref();
    let d = conn.caps.dialect;
    if opens_as_table(kind) {
        item(ui, "Open", Action::OpenTable { table: t.clone(), kind: Some(kind) });
        let sql = d.select_star(&t, 100);
        item(ui, "Query in new tab", Action::NewQuery { title: Some(o.name.clone()), sql, run: true });
        if kind != ObjectKind::Key {
            item(ui, "Show columns", Action::ToggleColumns(group_schema.clone(), o.name.clone()));
        }
    }
    if matches!(
        kind,
        ObjectKind::View
            | ObjectKind::MaterializedView
            | ObjectKind::Function
            | ObjectKind::Procedure
            | ObjectKind::Trigger
            | ObjectKind::Index
            | ObjectKind::Sequence
            | ObjectKind::Type
            | ObjectKind::Table
    ) {
        item(ui, "Show definition", Action::ShowDefinition(ObjectRef::from(o)));
    }
    ui.separator();
    item(ui, "Copy name", Action::Copy(o.name.clone()));
    if d.is_sql() {
        item(ui, "Copy qualified name", Action::Copy(d.qualified(&t)));
    }
    item(ui, "Insert into editor", Action::InsertText(d.qualified(&t)));
}
