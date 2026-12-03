//! A query tab: the SQL editor above (or beside) the results.

use std::sync::Arc;

use egui::{Align, Layout, Rect, RichText, Sense, Ui, vec2};
use sag_core::schema::{ObjectKind, ObjectRef, TableRef};
use sag_core::{Dialect, Run, split};
use sag_editor::{RunRequest, SqlEditor};

use crate::results::{ResultsPane, child};
use crate::session::{Action, Conn, UiEnv};
use crate::store::{LIMITS, limit_label};
use crate::task::runtime;
use crate::theme;
use crate::widgets::{self, ButtonKind, Icon};

pub struct QueryTab {
    pub id: u64,
    pub title: String,
    /// The saved query this tab edits (⌘S updates it).
    pub saved: Option<String>,
    /// The object whose definition this tab was opened with; showing it again comes back here.
    pub definition: Option<ObjectRef>,
    pub sql: String,
    pub limit: u64,
    pub editor_id: egui::Id,
    pub results: ResultsPane,
    /// Error marker for the editor: char position and message.
    error_marker: Option<(usize, String)>,
    /// Statements of the last run and where each starts in `sql` (bytes), to place error markers.
    statements: Vec<(String, usize)>,
    cursor: usize,
    selection: Option<std::ops::Range<usize>>,
    /// Editor share of the height (or width with results on the right).
    split: f32,
    /// A run that changed the schema: refresh the sidebar when it ends.
    ddl: bool,
    was_running: bool,
}

impl QueryTab {
    pub fn new(id: u64, title: String, sql: String, limit: u64) -> QueryTab {
        QueryTab {
            id,
            title,
            saved: None,
            definition: None,
            sql,
            limit,
            editor_id: egui::Id::unique(("query-editor", id, rand_salt())),
            results: ResultsPane::default(),
            error_marker: None,
            statements: Vec::new(),
            cursor: 0,
            selection: None,
            split: 0.42,
            ddl: false,
            was_running: false,
        }
    }

    pub fn is_running(&self) -> bool {
        self.results.is_running()
    }

    /// Runs `range` of the editor text (bytes), or all of it.
    pub fn execute(&mut self, ctx: &egui::Context, conn: &Conn, range: Option<std::ops::Range<usize>>, explain: bool) {
        if self.is_running() {
            return;
        }
        let dialect = conn.caps.dialect;
        let range = range.unwrap_or(0..self.sql.len());
        let range = clamp_range(&self.sql, range);
        let text = &self.sql[range.clone()];
        let mut stmts: Vec<(String, usize)> = split::split(text, dialect)
            .into_iter()
            .map(|s| (s.text(text).trim().to_string(), range.start + s.range.start + leading_ws(s.text(text))))
            .filter(|(s, _)| !split::is_blank(s, dialect))
            .collect();
        if stmts.is_empty() {
            return;
        }
        if explain {
            let Some(prefix) = conn.caps.explain else { return };
            for (s, off) in &mut stmts {
                *s = format!("{prefix}{s}");
                *off = off.saturating_sub(prefix.len());
            }
        }
        self.ddl = stmts.iter().any(|(s, _)| changes_schema(s));
        self.error_marker = None;
        self.statements = stmts.clone();
        let repaint = ctx.clone();
        let run = Arc::new(Run::new(Some(Arc::new(move || repaint.request_repaint()))));
        self.results.start(run.clone());
        let driver = conn.driver.clone();
        let max_rows = (self.limit > 0).then_some(self.limit);
        let read_only = conn.read_only;
        runtime().spawn(sag_core::run_statements(
            driver,
            stmts.into_iter().map(|(s, _)| s).collect(),
            run,
            max_rows,
            read_only,
        ));
        self.was_running = true;
    }

    fn run_range(&self, ctx: &egui::Context, dialect: Dialect) -> std::ops::Range<usize> {
        if let Some(sel) = self.selection.clone().filter(|r| !r.is_empty()) {
            return sel;
        }
        let cursor = self.cursor.min(self.sql.len());
        let block = sag_editor::block_at(ctx, self.editor_id, &self.sql, cursor)
            .unwrap_or_else(|| split::block_at(&self.sql, cursor))
            .unwrap_or(0..self.sql.len());
        split::widen_to_routines(&self.sql, block, dialect)
    }

    /// The editor's Run range: the selection as it is, or the block at the cursor taking in whole any
    /// routine whose body has blank lines in it.
    fn whole_routines(&self, r: std::ops::Range<usize>, dialect: Dialect) -> std::ops::Range<usize> {
        if self.selection.as_ref().is_some_and(|s| *s == r) {
            return r;
        }
        split::widen_to_routines(&self.sql, r, dialect)
    }

    /// Re-runs the last statements (Cmd/Ctrl+R).
    pub fn rerun(&mut self, ctx: &egui::Context, conn: &Conn) {
        let range = self.run_range(ctx, conn.caps.dialect);
        self.execute(ctx, conn, Some(range), false);
    }

    /// After a run ends: error marker, schema refresh.
    fn on_finished(&mut self, actions: &mut Vec<Action>) {
        if let Some((stmt, pos, msg)) = self.results.first_error()
            && let (Some(pos), Some((_, off))) = (pos, self.statements.iter().find(|(s, _)| *s == stmt))
        {
            let base_chars = self.sql[..(*off).min(self.sql.len())].chars().count();
            self.error_marker = Some((base_chars + pos.saturating_sub(1), msg));
        }
        if self.ddl {
            actions.push(Action::RefreshSchema);
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, conn: &Conn, env: &mut UiEnv<'_>, actions: &mut Vec<Action>) {
        let theme = env.theme;
        if self.was_running && !self.is_running() {
            self.was_running = false;
            self.on_finished(actions);
        }
        let full = ui.available_rect_before_wrap();
        let toolbar_h = 40.0;
        let toolbar = Rect::from_min_size(full.min, vec2(full.width(), toolbar_h));
        let rest = Rect::from_min_max(egui::pos2(full.left(), toolbar.bottom()), full.max);
        let right = env.settings.results_right;
        let splitter = 5.0;
        let (editor_rect, results_rect, split_rect) = if right {
            let x = rest.left() + (rest.width() * self.split).clamp(200.0, (rest.width() - 200.0).max(200.0));
            (
                Rect::from_min_max(rest.min, egui::pos2(x, rest.bottom())),
                Rect::from_min_max(egui::pos2(x + splitter, rest.top()), rest.max),
                Rect::from_min_max(egui::pos2(x, rest.top()), egui::pos2(x + splitter, rest.bottom())),
            )
        } else {
            let y = rest.top() + (rest.height() * self.split).clamp(80.0, (rest.height() - 100.0).max(80.0));
            (
                Rect::from_min_max(rest.min, egui::pos2(rest.right(), y)),
                Rect::from_min_max(egui::pos2(rest.left(), y + splitter), rest.max),
                Rect::from_min_max(egui::pos2(rest.left(), y), egui::pos2(rest.right(), y + splitter)),
            )
        };

        // Toolbar.
        ui.painter().rect_filled(toolbar, 0.0, theme.p.bg_panel);
        ui.painter().hline(toolbar.x_range(), toolbar.bottom() - 0.5, egui::Stroke::new(1.0, theme.p.border));
        let mut run_req: Option<RunRequest> = None;
        child(ui, toolbar.shrink2(vec2(10.0, 7.0)), |ui| {
            ui.horizontal_centered(|ui| {
                let running = self.is_running();
                if running {
                    if widgets::button(ui, theme, Some(Icon::Stop), "Cancel", ButtonKind::Danger).clicked() {
                        self.results.cancel();
                    }
                } else {
                    let label =
                        if self.selection.as_ref().is_some_and(|r| !r.is_empty()) { "Run selection" } else { "Run" };
                    if widgets::button(ui, theme, Some(Icon::Play), label, ButtonKind::Primary)
                        .on_hover_text(format!(
                            "{} · runs the selection, or the block at the cursor",
                            shortcut("Enter")
                        ))
                        .clicked()
                    {
                        run_req = Some(RunRequest::Range(self.run_range(ui.ctx(), conn.caps.dialect)));
                    }
                    if widgets::button(ui, theme, Some(Icon::PlayAll), "Run all", ButtonKind::Ghost)
                        .on_hover_text(shortcut("Shift+Enter"))
                        .clicked()
                    {
                        run_req = Some(RunRequest::All);
                    }
                    if conn.caps.explain.is_some()
                        && widgets::button(ui, theme, Some(Icon::Eye), "Explain", ButtonKind::Ghost)
                            .on_hover_text(shortcut("E"))
                            .clicked()
                    {
                        run_req = Some(RunRequest::Explain(self.run_range(ui.ctx(), conn.caps.dialect)));
                    }
                }
                ui.add_space(6.0);
                egui::ComboBox::from_id_salt(("limit", self.id))
                    .selected_text(RichText::new(limit_label(self.limit)).font(theme.small_font()))
                    .width(120.0)
                    .show_ui(ui, |ui| {
                        for l in LIMITS {
                            ui.selectable_value(&mut self.limit, l, limit_label(l));
                        }
                    })
                    .response
                    .on_hover_text("Rows kept per result. Large limits stream in as they arrive.");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (tip, modified) = match env.library.get(self.saved.as_deref().unwrap_or("")) {
                        Some(s) if s.sql != self.sql => (format!("Save changes to “{}” ({})", s.name, shortcut("S")), true),
                        Some(s) => (format!("Saved as “{}” · {} saves a copy", s.name, shortcut("Shift+S")), false),
                        None => (format!("Save query ({})", shortcut("S")), true),
                    };
                    let label = if self.saved.is_some() && !modified { "Saved" } else { "Save" };
                    if widgets::button(ui, theme, Some(Icon::Bookmark), label, ButtonKind::Ghost)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        actions.push(Action::SaveQuery { tab: self.id, as_new: false });
                    }
                    if let Some(obj) = &self.definition
                        && let Some(kind) = obj.kind.filter(|k| replaces(*k))
                    {
                        let name = conn.caps.dialect.qualified(&TableRef::new(obj.schema.as_deref(), obj.name.clone()));
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("Editing {}", kind.singular()))
                                .font(theme.small_font())
                                .color(theme.p.text_faint),
                        )
                        .on_hover_text(format!(
                            "This is the definition of {name}, written to replace it. Change it and press Run all ({}) to apply.",
                            shortcut("Shift+Enter")
                        ));
                    }
                    if conn.driver.in_transaction() {
                        ui.label(RichText::new("In transaction").font(theme.small_font()).color(theme::WARN))
                            .on_hover_text("Run COMMIT or ROLLBACK to end it.");
                    }
                    if conn.read_only {
                        widgets::icon(ui, Icon::Lock, 14.0, theme.p.text_faint).on_hover_text("Read-only connection");
                    }
                });
            });
        });

        // Editor.
        let dialect: Dialect = conn.caps.dialect;
        let out = child(ui, editor_rect, |ui| {
            let mut ed = SqlEditor::new(self.editor_id, &mut self.sql, dialect, &env.styles.editor)
                .keyword_case(env.settings.keyword_case);
            if env.settings.autocomplete {
                ed = ed.completions(conn.cache.as_ref());
            }
            if let Some((pos, msg)) = &self.error_marker {
                ed = ed.error_at(*pos, msg);
            }
            ed.show(ui)
        });
        self.cursor = out.cursor;
        self.selection = out.selection.clone();
        if out.changed {
            self.error_marker = None;
        }
        let editor_run = out.run.map(|r| match r {
            RunRequest::Range(r) => RunRequest::Range(self.whole_routines(r, dialect)),
            RunRequest::Explain(r) => RunRequest::Explain(self.whole_routines(r, dialect)),
            all => all,
        });
        if let Some(r) = editor_run.or(run_req) {
            let ctx = ui.ctx().clone();
            match r {
                RunRequest::Range(r) => self.execute(&ctx, conn, Some(r), false),
                RunRequest::All => self.execute(&ctx, conn, None, false),
                RunRequest::Explain(r) => self.execute(&ctx, conn, Some(r), true),
            }
        }

        // Splitter.
        let resp = ui.interact(split_rect, ui.scope_id().with(("split", self.id)), Sense::drag());
        let hovered = resp.hovered() || resp.dragged();
        ui.painter().rect_filled(split_rect, 0.0, if hovered { theme.p.border_strong } else { theme.p.border });
        if hovered {
            ui.ctx().set_cursor_icon(if right {
                egui::CursorIcon::ResizeHorizontal
            } else {
                egui::CursorIcon::ResizeVertical
            });
        }
        if resp.dragged()
            && let Some(p) = resp.interact_pointer_pos()
        {
            self.split = if right {
                ((p.x - rest.left()) / rest.width()).clamp(0.15, 0.85)
            } else {
                ((p.y - rest.top()) / rest.height()).clamp(0.12, 0.88)
            };
        }

        // Results.
        child(ui, results_rect, |ui| {
            self.results.ui(ui, theme, env.styles, env.toasts, dialect);
        });
        ui.allocate_rect(full, Sense::hover());
    }
}

fn rand_salt() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

fn leading_ws(s: &str) -> usize {
    s.len() - s.trim_start().len()
}

fn clamp_range(s: &str, r: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let mut a = r.start.min(s.len());
    let mut b = r.end.min(s.len()).max(a);
    while !s.is_char_boundary(a) {
        a -= 1;
    }
    while !s.is_char_boundary(b) {
        b += 1;
    }
    a..b
}

/// Whether a statement changes the schema the sidebar shows.
pub fn changes_schema(sql: &str) -> bool {
    let first = sql
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("--") && !l.starts_with("//"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(first.as_str(), "CREATE" | "ALTER" | "DROP" | "RENAME" | "ATTACH" | "DETACH" | "COMMENT")
        || sql.contains("createCollection")
        || sql.contains(".drop(")
}

pub fn shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") { format!("⌘{key}") } else { format!("Ctrl+{key}") }
}

/// Kinds whose opened definition replaces the object when run (see [`sag_core::ddl::replaceable`]).
fn replaces(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::View | ObjectKind::Function | ObjectKind::Procedure | ObjectKind::Trigger)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_changes_are_detected() {
        assert!(changes_schema("-- make it\ncreate table t (a int)"));
        assert!(changes_schema("  DROP VIEW v"));
        assert!(!changes_schema("select * from t"));
        assert!(!changes_schema("insert into t values (1)"));
    }

    #[test]
    fn ranges_stay_on_char_boundaries() {
        let s = "é = 1";
        assert_eq!(clamp_range(s, 1..3), 0..3);
        assert_eq!(clamp_range(s, 0..100), 0..s.len());
    }
}
