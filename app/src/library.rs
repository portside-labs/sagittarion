//! Saved queries: SQL kept between launches (`queries.json` in the config folder), shared by every
//! connection and organised in folders (`Marketing/Programs`). The sidebar's Saved view lists them; a query
//! tab saved here stays linked to its query, so ⌘S updates it.

use std::collections::{BTreeSet, HashSet};

use egui::{Align2, Color32, Rect, RichText, Sense, Ui, pos2, vec2};
use sag_core::DbKind;
use serde::{Deserialize, Serialize};

use crate::session::Action;
use crate::theme::Theme;
use crate::widgets::{self, ButtonKind, Icon};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedQuery {
    pub id: String,
    pub name: String,
    /// Folder path, `/`-separated; empty for none.
    pub folder: String,
    pub sql: String,
    /// The kind of database it was saved from, for its logo.
    pub kind: Option<DbKind>,
    /// The connection it was saved from.
    pub connection_id: Option<String>,
    /// Unix milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
}

impl Default for SavedQuery {
    fn default() -> Self {
        SavedQuery {
            id: uuid::Uuid::new_v4().to_string(),
            name: String::new(),
            folder: String::new(),
            sql: String::new(),
            kind: None,
            connection_id: None,
            created_at: 0,
            updated_at: 0,
        }
    }
}

/// Cleans a folder path typed by hand: `/`-separated, no empty or padded parts.
pub fn clean_folder(path: &str) -> String {
    path.split('/').map(str::trim).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/")
}

/// Every saved query, and whether they changed since the last save to disk.
#[derive(Default)]
pub struct Library {
    items: Vec<SavedQuery>,
    dirty: bool,
}

impl Library {
    pub fn new(items: Vec<SavedQuery>) -> Library {
        Library { items, dirty: false }
    }

    pub fn items(&self) -> &[SavedQuery] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn get(&self, id: &str) -> Option<&SavedQuery> {
        self.items.iter().find(|q| q.id == id)
    }

    /// True (once) when something changed that should be written to disk.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// Every folder, with the folders that contain them, sorted.
    pub fn folders(&self) -> Vec<String> {
        let mut out = BTreeSet::new();
        for q in &self.items {
            let mut path = String::new();
            for part in q.folder.split('/').filter(|p| !p.is_empty()) {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(part);
                out.insert(path.clone());
            }
        }
        // By path parts, so `Marketing/Programs` stays under `Marketing` (before `Marketing Ops`).
        let mut out: Vec<String> = out.into_iter().collect();
        out.sort_by_cached_key(|p| p.split('/').map(str::to_lowercase).collect::<Vec<_>>());
        out
    }

    /// Another query (not `except`) with this name in this folder, ignoring case.
    pub fn name_taken(&self, folder: &str, name: &str, except: Option<&str>) -> bool {
        self.items.iter().any(|q| {
            Some(q.id.as_str()) != except && q.folder == folder && q.name.trim().eq_ignore_ascii_case(name.trim())
        })
    }

    pub fn insert(&mut self, mut q: SavedQuery) -> String {
        let now = crate::connect_screen::now_ms();
        q.created_at = now;
        q.updated_at = now;
        q.folder = clean_folder(&q.folder);
        let id = q.id.clone();
        self.items.push(q);
        self.dirty = true;
        id
    }

    /// Replaces a query's SQL; false when there is no such query.
    pub fn set_sql(&mut self, id: &str, sql: &str) -> bool {
        let Some(q) = self.items.iter_mut().find(|q| q.id == id) else { return false };
        if q.sql != sql {
            q.sql = sql.to_string();
            q.updated_at = crate::connect_screen::now_ms();
            self.dirty = true;
        }
        true
    }

    pub fn rename(&mut self, id: &str, name: &str, folder: &str) {
        if let Some(q) = self.items.iter_mut().find(|q| q.id == id) {
            q.name = name.trim().to_string();
            q.folder = clean_folder(folder);
            q.updated_at = crate::connect_screen::now_ms();
            self.dirty = true;
        }
    }

    /// Renames a folder and everything in it (`to` may be another folder's path, merging the two).
    pub fn rename_folder(&mut self, from: &str, to: &str) {
        let to = clean_folder(to);
        for q in &mut self.items {
            if q.folder == from {
                q.folder = to.clone();
                self.dirty = true;
            } else if let Some(rest) = q.folder.strip_prefix(from).and_then(|r| r.strip_prefix('/')) {
                q.folder = clean_folder(&format!("{to}/{rest}"));
                self.dirty = true;
            }
        }
    }

    pub fn remove(&mut self, id: &str) -> Option<SavedQuery> {
        let i = self.items.iter().position(|q| q.id == id)?;
        self.dirty = true;
        Some(self.items.remove(i))
    }

    /// A copy named "… copy" in the same folder.
    pub fn duplicate(&mut self, id: &str) -> Option<String> {
        let q = self.get(id)?.clone();
        let mut name = format!("{} copy", q.name);
        let mut n = 2;
        while self.name_taken(&q.folder, &name, None) {
            name = format!("{} copy {n}", q.name);
            n += 1;
        }
        Some(self.insert(SavedQuery { id: SavedQuery::default().id, name, ..q }))
    }
}

// --- The Saved view in the sidebar ---------------------------------------------------------------------------

const ROW_H: f32 = 26.0;

/// The sidebar's list of saved queries: a search box and the folders.
#[derive(Default)]
pub struct LibraryView {
    pub search: String,
    /// Put the caret in the search box on the next frame.
    pub focus_search: bool,
    collapsed: HashSet<String>,
}

enum Row<'a> {
    Folder { path: String, name: String, depth: usize, count: usize },
    Query { q: &'a SavedQuery, depth: usize, show_folder: bool },
}

impl LibraryView {
    fn rows<'a>(&self, library: &'a Library) -> Vec<Row<'a>> {
        let mut rows = Vec::new();
        let needle = self.search.trim().to_lowercase();
        let mut items: Vec<&SavedQuery> = library.items().iter().collect();
        items.sort_by_key(|a| a.name.to_lowercase());
        if !needle.is_empty() {
            // Matches by name first, then by folder or SQL.
            let words: Vec<&str> = needle.split_whitespace().collect();
            let hits = |s: &str| words.iter().all(|w| s.contains(w));
            let mut by_name = Vec::new();
            let mut by_text = Vec::new();
            for q in items {
                if hits(&q.name.to_lowercase()) {
                    by_name.push(q);
                } else if hits(&format!("{} {}", q.folder.to_lowercase(), q.sql.to_lowercase())) {
                    by_text.push(q);
                }
            }
            for q in by_name.into_iter().chain(by_text) {
                rows.push(Row::Query { q, depth: 0, show_folder: true });
            }
            return rows;
        }
        // Folders first (nested), then the queries in no folder.
        let folders = library.folders();
        let count =
            |path: &str| items.iter().filter(|q| q.folder == path || q.folder.starts_with(&format!("{path}/"))).count();
        for path in &folders {
            // Hidden when a folder above it is collapsed.
            let mut hidden = false;
            let mut acc = String::new();
            for part in path.split('/') {
                if !acc.is_empty() {
                    if self.collapsed.contains(&acc) {
                        hidden = true;
                        break;
                    }
                    acc.push('/');
                }
                acc.push_str(part);
            }
            if hidden {
                continue;
            }
            let depth = path.matches('/').count();
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            rows.push(Row::Folder { path: path.clone(), name, depth, count: count(path) });
        }
        let mut ordered = Vec::with_capacity(rows.len() + items.len());
        place(&mut ordered, rows, &items, &self.collapsed);
        for q in items.iter().filter(|q| q.folder.is_empty()) {
            ordered.push(Row::Query { q, depth: 0, show_folder: false });
        }
        ordered
    }

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: &Theme,
        library: &Library,
        linked: Option<&str>,
        actions: &mut Vec<Action>,
    ) {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            let w = ui.available_width() - 8.0;
            let resp = widgets::text_input(ui, theme, &mut self.search, "Search saved queries", w, false);
            if std::mem::take(&mut self.focus_search) {
                resp.request_focus();
            }
            if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.search.clear();
            }
        });
        ui.add_space(6.0);

        if library.len() == 0 {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                widgets::icon(ui, Icon::Bookmark, 22.0, theme.p.text_faint);
                ui.add_space(6.0);
                ui.label(RichText::new("No saved queries yet").color(theme.p.text_muted));
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!("Press {} in a query tab to keep it here.", crate::query_tab::shortcut("S")))
                        .font(theme.small_font())
                        .color(theme.p.text_dim),
                );
            });
            return;
        }

        let rows = self.rows(library);
        if rows.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(16.0);
                ui.label(RichText::new("No matches").font(theme.small_font()).color(theme.p.text_dim));
            });
            return;
        }
        let mut toggle: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt("saved-queries").show_rows(
            ui,
            ROW_H,
            rows.len(),
            |ui, range| {
                for row in &rows[range] {
                    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                    let p = ui.painter();
                    let cy = rect.center().y;
                    let depth = match row {
                        Row::Folder { depth, .. } | Row::Query { depth, .. } => *depth,
                    };
                    let x0 = rect.left() + 8.0 + depth as f32 * 14.0;
                    let selected = matches!(row, Row::Query { q, .. } if linked == Some(q.id.as_str()));
                    if selected {
                        p.rect_filled(rect.shrink2(vec2(4.0, 1.0)), 5.0, theme.p.bg_fill_selected);
                    } else if resp.hovered() {
                        p.rect_filled(rect.shrink2(vec2(4.0, 1.0)), 5.0, theme.p.bg_hover);
                    }
                    match row {
                        Row::Folder { path, name, count, .. } => {
                            widgets::a11y_selected(&resp, egui::Role::TreeItem, true, false, name);
                            let open = !self.collapsed.contains(path);
                            widgets::paint_icon(
                                p,
                                Rect::from_center_size(pos2(x0 + 6.0, cy), vec2(12.0, 12.0)),
                                if open { Icon::ChevronDown } else { Icon::ChevronRight },
                                theme.p.text_faint,
                            );
                            widgets::paint_icon(
                                p,
                                Rect::from_center_size(pos2(x0 + 22.0, cy), vec2(14.0, 14.0)),
                                Icon::Folder,
                                theme.p.text_faint,
                            );
                            clip_text(p, rect, x0 + 34.0, name, theme.ui_font(), theme.p.tree_heading, 40.0);
                            p.text(
                                pos2(rect.right() - 12.0, cy),
                                Align2::RIGHT_CENTER,
                                count.to_string(),
                                theme.small_font(),
                                theme.p.tree_meta,
                            );
                            if resp.clicked() {
                                toggle = Some(path.clone());
                            }
                            resp.context_menu(|ui| {
                                if ui.button("Rename folder…").clicked() {
                                    actions.push(Action::RenameSavedFolder(path.clone()));
                                    ui.close();
                                }
                            });
                        }
                        Row::Query { q, show_folder, .. } => {
                            widgets::a11y_selected(&resp, egui::Role::TreeItem, true, selected, &q.name);
                            let icon = Rect::from_center_size(pos2(x0 + 22.0, cy), vec2(14.0, 14.0));
                            match q.kind {
                                Some(kind) => {
                                    if !crate::logos::paint(p, icon.shrink(0.5), kind, theme.p.text_faint) {
                                        widgets::paint_icon(p, icon, Icon::Code, theme.p.text_faint);
                                    }
                                }
                                None => widgets::paint_icon(p, icon, Icon::Code, theme.p.text_faint),
                            }
                            let meta = show_folder.then(|| q.folder.clone()).filter(|f| !f.is_empty());
                            let meta_w =
                                meta.as_ref().map_or(10.0, |m| (m.chars().count() as f32 * 6.0).min(110.0) + 16.0);
                            clip_text(p, rect, x0 + 34.0, &q.name, theme.ui_font(), theme.p.tree_text, meta_w);
                            if let Some(m) = meta {
                                p.text(
                                    pos2(rect.right() - 12.0, cy),
                                    Align2::RIGHT_CENTER,
                                    sag_core::format::one_line(&m, 18),
                                    theme.small_font(),
                                    theme.p.tree_meta,
                                );
                            }
                            let resp = resp.on_hover_ui_at_pointer(|ui| preview(ui, theme, q));
                            if resp.clicked() {
                                actions.push(Action::OpenSaved { id: q.id.clone(), run: false });
                            }
                            resp.context_menu(|ui| {
                                let mut item = |ui: &mut Ui, label: &str, a: Action| {
                                    if ui.button(label).clicked() {
                                        actions.push(a);
                                        ui.close();
                                    }
                                };
                                item(ui, "Open", Action::OpenSaved { id: q.id.clone(), run: false });
                                item(ui, "Open and run", Action::OpenSaved { id: q.id.clone(), run: true });
                                ui.separator();
                                item(ui, "Rename or move…", Action::EditSaved(q.id.clone()));
                                item(ui, "Duplicate", Action::DuplicateSaved(q.id.clone()));
                                item(ui, "Copy SQL", Action::Copy(q.sql.clone()));
                                item(ui, "Insert into editor", Action::InsertText(q.sql.clone()));
                                ui.separator();
                                item(ui, "Delete…", Action::DeleteSaved(q.id.clone()));
                            });
                        }
                    }
                }
            },
        );
        if let Some(path) = toggle
            && !self.collapsed.remove(&path)
        {
            self.collapsed.insert(path);
        }
    }
}

/// Lays out the (visible, path-sorted) folder rows in tree order: each folder, then its subfolders, then
/// its own queries.
fn place<'a>(out: &mut Vec<Row<'a>>, folders: Vec<Row<'a>>, items: &[&'a SavedQuery], collapsed: &HashSet<String>) {
    let folders: Vec<(String, String, usize, usize)> = folders
        .into_iter()
        .filter_map(|r| match r {
            Row::Folder { path, name, depth, count } => Some((path, name, depth, count)),
            Row::Query { .. } => None,
        })
        .collect();
    let mut open: Vec<(String, usize)> = Vec::new();
    let flush = |out: &mut Vec<Row<'a>>, path: &str, depth: usize| {
        if !collapsed.contains(path) {
            for q in items.iter().filter(|q| q.folder == path) {
                out.push(Row::Query { q, depth: depth + 1, show_folder: false });
            }
        }
    };
    for (path, name, depth, count) in folders {
        while let Some((p, d)) = open.last() {
            if path.starts_with(&format!("{p}/")) {
                break;
            }
            flush(out, p, *d);
            open.pop();
        }
        out.push(Row::Folder { path: path.clone(), name, depth, count });
        open.push((path, depth));
    }
    while let Some((p, d)) = open.pop() {
        flush(out, &p, d);
    }
}

fn clip_text(p: &egui::Painter, rect: Rect, x: f32, text: &str, font: egui::FontId, color: Color32, right_pad: f32) {
    let max = (rect.right() - right_pad - x).max(10.0);
    let g = p.layout(text.to_string(), font, color, f32::INFINITY);
    let clipped = p
        .with_clip_rect(Rect::from_min_max(pos2(x, rect.top()), pos2(x + max, rect.bottom())).intersect(p.clip_rect()));
    clipped.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, color);
}

/// The start of a query's SQL, shown on hover.
fn preview(ui: &mut Ui, theme: &Theme, q: &SavedQuery) {
    ui.set_max_width(460.0);
    ui.label(RichText::new(&q.name).font(theme.strong_font(theme.ui_size)).color(theme.p.text));
    if !q.folder.is_empty() {
        ui.label(RichText::new(&q.folder).font(theme.small_font()).color(theme.p.text_faint));
    }
    ui.add_space(4.0);
    let lines: Vec<&str> = q.sql.lines().take(14).collect();
    let mut text = lines.join("\n");
    if q.sql.lines().count() > lines.len() {
        text.push_str("\n…");
    }
    ui.label(RichText::new(text).font(egui::FontId::monospace(theme.code_size - 1.0)).color(theme.p.code_text));
}

// --- Saving and renaming ---------------------------------------------------------------------------------

/// The Save query dialog: also renames and moves a saved query (`editing`).
pub struct SaveDialog {
    /// The saved query being renamed or moved; `None` saves a new one.
    pub editing: Option<String>,
    /// The tab being saved, linked to the new query once saved.
    pub tab: Option<u64>,
    pub name: String,
    pub folder: String,
    pub sql: String,
    pub kind: Option<DbKind>,
    pub connection_id: Option<String>,
    focus: bool,
}

pub enum SaveOutcome {
    Saved { id: String, tab: Option<u64>, name: String },
    Cancelled,
}

impl SaveDialog {
    pub fn new(
        tab: Option<u64>,
        name: String,
        sql: String,
        kind: Option<DbKind>,
        connection_id: Option<String>,
    ) -> Self {
        SaveDialog { editing: None, tab, name, folder: String::new(), sql, kind, connection_id, focus: true }
    }

    pub fn edit(q: &SavedQuery) -> Self {
        SaveDialog {
            editing: Some(q.id.clone()),
            tab: None,
            name: q.name.clone(),
            folder: q.folder.clone(),
            sql: q.sql.clone(),
            kind: q.kind,
            connection_id: q.connection_id.clone(),
            focus: true,
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context, theme: &Theme, library: &mut Library) -> Option<SaveOutcome> {
        let mut outcome = None;
        let folder = clean_folder(&self.folder);
        let taken = library.name_taken(&folder, &self.name, self.editing.as_deref());
        let valid = !self.name.trim().is_empty() && !taken;
        let m = egui::Modal::new(egui::Id::unique("save-query-dialog")).show(ctx, |ui| {
            ui.set_width(460.0);
            widgets::heading(ui, theme, if self.editing.is_some() { "Rename or move query" } else { "Save query" });
            ui.add_space(8.0);
            ui.label(RichText::new("Name").font(theme.small_font()).color(theme.p.text_muted));
            let name = widgets::text_input(ui, theme, &mut self.name, "Campaign results by week", 460.0, false);
            if std::mem::take(&mut self.focus) {
                name.request_focus();
            }
            if taken {
                ui.label(
                    RichText::new("There's already a query with this name in this folder.")
                        .font(theme.small_font())
                        .color(crate::theme::WARN),
                );
            }
            ui.add_space(10.0);
            ui.label(RichText::new("Folder").font(theme.small_font()).color(theme.p.text_muted));
            widgets::text_input(
                ui,
                theme,
                &mut self.folder,
                "None · use / for subfolders, as in Marketing/Programs",
                460.0,
                false,
            );
            let folders = library.folders();
            if !folders.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                    for f in folders.iter().take(24) {
                        if widgets::chip(ui, theme, f, theme.p.text_muted, folder == *f).clicked() {
                            self.folder = if folder == *f { String::new() } else { f.clone() };
                        }
                    }
                });
            }
            ui.add_space(10.0);
            let lines: Vec<&str> = self.sql.lines().take(6).collect();
            let more = self.sql.lines().count() > lines.len();
            egui::Frame::NONE
                .fill(theme.p.bg_input)
                .stroke(egui::Stroke::new(1.0, theme.p.border))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let mut text = lines.join("\n");
                    if more {
                        text.push_str("\n…");
                    }
                    if text.trim().is_empty() {
                        text = "(empty)".into();
                    }
                    ui.label(
                        RichText::new(text)
                            .font(egui::FontId::monospace(theme.code_size - 1.0))
                            .color(theme.p.code_text),
                    );
                });
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                let label = if self.editing.is_some() { "Save changes" } else { "Save" };
                if widgets::button_enabled(ui, theme, Some(Icon::Bookmark), label, ButtonKind::Primary, valid).clicked()
                    || (enter && valid)
                {
                    outcome = Some(self.commit(library));
                }
                if widgets::button(ui, theme, None, "Cancel", ButtonKind::Ghost).clicked() {
                    outcome = Some(SaveOutcome::Cancelled);
                }
            });
        });
        if m.should_close() && outcome.is_none() {
            outcome = Some(SaveOutcome::Cancelled);
        }
        outcome
    }

    fn commit(&self, library: &mut Library) -> SaveOutcome {
        let name = self.name.trim().to_string();
        let id = match &self.editing {
            Some(id) => {
                library.rename(id, &name, &self.folder);
                id.clone()
            }
            None => library.insert(SavedQuery {
                name: name.clone(),
                folder: self.folder.clone(),
                sql: self.sql.clone(),
                kind: self.kind,
                connection_id: self.connection_id.clone(),
                ..Default::default()
            }),
        };
        SaveOutcome::Saved { id, tab: self.tab, name }
    }
}

/// Renames a folder (moving everything in it).
pub struct FolderDialog {
    pub from: String,
    pub to: String,
    focus: bool,
}

impl FolderDialog {
    pub fn new(path: &str) -> Self {
        FolderDialog { from: path.to_string(), to: path.to_string(), focus: true }
    }

    /// `Some(true)` once renamed, `Some(false)` when cancelled.
    pub fn ui(&mut self, ctx: &egui::Context, theme: &Theme, library: &mut Library) -> Option<bool> {
        let mut done = None;
        let valid = !clean_folder(&self.to).is_empty();
        let m = egui::Modal::new(egui::Id::unique("rename-folder-dialog")).show(ctx, |ui| {
            ui.set_width(420.0);
            widgets::heading(ui, theme, "Rename folder");
            widgets::hint(ui, theme, "Queries and subfolders move with it. Use / to nest it in another folder.");
            ui.add_space(8.0);
            let r = widgets::text_input(ui, theme, &mut self.to, "Folder", 420.0, false);
            if std::mem::take(&mut self.focus) {
                r.request_focus();
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                if widgets::button_enabled(ui, theme, None, "Rename", ButtonKind::Primary, valid).clicked()
                    || (enter && valid)
                {
                    library.rename_folder(&self.from, &self.to);
                    done = Some(true);
                }
                if widgets::button(ui, theme, None, "Cancel", ButtonKind::Ghost).clicked() {
                    done = Some(false);
                }
            });
        });
        if m.should_close() && done.is_none() {
            done = Some(false);
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(name: &str, folder: &str) -> SavedQuery {
        SavedQuery { name: name.into(), folder: folder.into(), sql: format!("select '{name}'"), ..Default::default() }
    }

    #[test]
    fn folders_and_tree_order() {
        let mut lib = Library::default();
        for (n, f) in [
            ("Weekly signups", "Marketing"),
            ("Spring promo", "Marketing/Programs"),
            ("Referral program", "Marketing/Programs"),
            ("Churn", "Product"),
            ("Scratch", ""),
        ] {
            lib.insert(q(n, f));
        }
        assert_eq!(lib.folders(), vec!["Marketing", "Marketing/Programs", "Product"]);
        let view = LibraryView::default();
        let names: Vec<String> = view
            .rows(&lib)
            .iter()
            .map(|r| match r {
                Row::Folder { name, depth, count, .. } => format!("{}{name}/ ({count})", "  ".repeat(*depth)),
                Row::Query { q, depth, .. } => format!("{}{}", "  ".repeat(*depth), q.name),
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "Marketing/ (3)",
                "  Programs/ (2)",
                "    Referral program",
                "    Spring promo",
                "  Weekly signups",
                "Product/ (1)",
                "  Churn",
                "Scratch",
            ]
        );

        // Search: by name first, then by SQL or folder.
        let view = LibraryView { search: "program".into(), ..Default::default() };
        let names: Vec<&str> = view
            .rows(&lib)
            .iter()
            .filter_map(|r| match r {
                Row::Query { q, .. } => Some(q.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["Referral program", "Spring promo"]);
    }

    #[test]
    fn rename_folder_moves_subfolders() {
        let mut lib = Library::default();
        let a = lib.insert(q("A", "Marketing/Programs"));
        let b = lib.insert(q("B", "Marketing"));
        let c = lib.insert(q("C", "Marketingx"));
        lib.rename_folder("Marketing", " Growth / ");
        assert_eq!(lib.get(&a).unwrap().folder, "Growth/Programs");
        assert_eq!(lib.get(&b).unwrap().folder, "Growth");
        assert_eq!(lib.get(&c).unwrap().folder, "Marketingx");
        assert!(lib.name_taken("Growth", "b", None));
        assert!(!lib.name_taken("Growth", "b", Some(&b)));
        let d = lib.duplicate(&b).unwrap();
        assert_eq!(lib.get(&d).unwrap().name, "B copy");
        assert!(lib.take_dirty());
        assert!(!lib.take_dirty());
    }
}
