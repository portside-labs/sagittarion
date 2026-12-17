//! An open connection: its driver, schema tree, completion cache and tabs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use egui::{Align, Align2, Layout, Rect, RichText, Sense, Ui, pos2, vec2};
use parking_lot::Mutex;
use sag_connect::sag_ssh::SshSession;
use sag_core::{
    Capabilities, Catalog, ConnectionConfig, Dialect, Driver, ListRequest, ObjectKind, ObjectRef, ObjectSummary,
    ServerInfo, TableDetails, TableRef,
};
use sag_editor::{CompletionItem, CompletionKind, CompletionSource};

use crate::library::{FolderDialog, Library, LibraryView, SaveDialog, SaveOutcome};
use crate::query_tab::{QueryTab, shortcut};
use crate::results::child;
use crate::sidebar::Tree;
use crate::store::{SavedTab, Settings};
use crate::styles::Styles;
use crate::table_tab::TableTab;
use crate::task::{Task, runtime};
use crate::theme::{self, Theme};
use crate::widgets::{self, Icon, Toasts};

/// What tabs need of their connection.
pub struct Conn {
    pub driver: Arc<dyn Driver>,
    pub caps: Capabilities,
    pub read_only: bool,
    pub cache: Arc<SchemaCache>,
}

/// What every view needs of the app.
pub struct UiEnv<'a> {
    pub theme: &'a Theme,
    pub styles: &'a Styles,
    pub settings: &'a Settings,
    pub toasts: &'a mut Toasts,
    pub library: &'a mut Library,
}

/// Requests from tabs and the sidebar, handled by the session.
pub enum Action {
    OpenTable {
        table: TableRef,
        kind: Option<ObjectKind>,
    },
    NewQuery {
        title: Option<String>,
        sql: String,
        run: bool,
    },
    ShowDefinition(ObjectRef),
    RefreshSchema,
    /// Edits were applied to `table` from the table tab `from`.
    TableChanged {
        table: TableRef,
        from: u64,
    },
    ToggleColumns(Option<String>, String),
    Copy(String),
    InsertText(String),
    /// Save the query tab `tab` to the library (as a new query with `as_new`, or when not linked yet).
    SaveQuery {
        tab: u64,
        as_new: bool,
    },
    /// Open a saved query (the tab already showing it, if any), and maybe run it.
    OpenSaved {
        id: String,
        run: bool,
    },
    EditSaved(String),
    DuplicateSaved(String),
    DeleteSaved(String),
    RenameSavedFolder(String),
}

/// What the sidebar shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarView {
    #[default]
    Schema,
    Saved,
}

pub enum Tab {
    Query(Box<QueryTab>),
    Table(Box<TableTab>),
}

impl Tab {
    pub fn id(&self) -> u64 {
        match self {
            Tab::Query(q) => q.id,
            Tab::Table(t) => t.id,
        }
    }

    pub fn title(&self) -> String {
        match self {
            Tab::Query(q) => q.title.clone(),
            Tab::Table(t) => t.title(),
        }
    }

    pub fn busy(&self) -> bool {
        match self {
            Tab::Query(q) => q.is_running(),
            Tab::Table(_) => false,
        }
    }

    pub fn has_unsaved(&self) -> bool {
        match self {
            Tab::Query(_) => false,
            Tab::Table(t) => t.has_edits(),
        }
    }
}

// --- Completion cache --------------------------------------------------------------------------------------

/// (schema, lowercase table name) → (name, type) of each column; `None` while loading.
type ColumnMap = HashMap<(Option<String>, String), Option<Vec<(String, String)>>>;

#[derive(Default)]
struct CacheInner {
    schemas: Vec<String>,
    default_schema: Option<String>,
    /// (schema, kind) → names.
    objects: HashMap<(Option<String>, ObjectKind), Vec<String>>,
    columns: ColumnMap,
}

impl CacheInner {
    fn key(&self, t: &TableRef) -> (Option<String>, String) {
        let schema = t.schema.clone().or_else(|| {
            let has = |s: &Option<String>| {
                self.objects
                    .iter()
                    .any(|((sc, _), names)| sc == s && names.iter().any(|n| n.eq_ignore_ascii_case(&t.name)))
            };
            if has(&self.default_schema) {
                self.default_schema.clone()
            } else {
                self.objects
                    .iter()
                    .find(|(_, names)| names.iter().any(|n| n.eq_ignore_ascii_case(&t.name)))
                    .map(|((s, _), _)| s.clone())
                    .unwrap_or_else(|| self.default_schema.clone())
            }
        });
        (schema, t.name.to_lowercase())
    }
}

/// Names the editor completes, filled as the sidebar loads and on demand.
pub struct SchemaCache {
    driver: Arc<dyn Driver>,
    ctx: egui::Context,
    dialect: Dialect,
    inner: Arc<Mutex<CacheInner>>,
}

impl SchemaCache {
    pub fn new(driver: Arc<dyn Driver>, ctx: egui::Context, dialect: Dialect) -> SchemaCache {
        SchemaCache { driver, ctx, dialect, inner: Arc::new(Mutex::new(CacheInner::default())) }
    }

    /// Takes the schema list, and loads the table names of user schemas in the background.
    pub fn set_catalog(&self, cat: &Catalog) {
        {
            let mut g = self.inner.lock();
            g.schemas = cat.schemas.iter().filter(|s| !s.system).map(|s| s.name.clone()).collect();
            g.default_schema = cat.default_schema.clone().or_else(|| cat.schemas.first().map(|s| s.name.clone()));
        }
        let wanted: Vec<(Option<String>, Vec<ObjectKind>)> = if cat.schemas.is_empty() {
            vec![(None, vec![ObjectKind::Table, ObjectKind::View, ObjectKind::Collection])]
        } else {
            cat.schemas
                .iter()
                .filter(|s| !s.system)
                .take(40)
                .map(|s| {
                    let kinds =
                        [ObjectKind::Table, ObjectKind::View, ObjectKind::MaterializedView, ObjectKind::Collection]
                            .into_iter()
                            .filter(|k| s.count(*k).is_some_and(|n| n > 0))
                            .collect();
                    (Some(s.name.clone()), kinds)
                })
                .collect()
        };
        let driver = self.driver.clone();
        let inner = self.inner.clone();
        let ctx = self.ctx.clone();
        runtime().spawn(async move {
            for (schema, kinds) in wanted {
                for k in kinds {
                    let req = ListRequest { schema: schema.clone(), kind: Some(k), filter: None, limit: Some(20_000) };
                    if let Ok(items) = driver.list_objects(&req).await {
                        inner.lock().objects.insert((schema.clone(), k), items.into_iter().map(|o| o.name).collect());
                    }
                }
            }
            ctx.request_repaint();
        });
    }

    pub fn set_objects(&self, schema: Option<String>, kind: ObjectKind, items: &[ObjectSummary]) {
        self.inner.lock().objects.insert((schema, kind), items.iter().map(|o| o.name.clone()).collect());
    }

    pub fn store_details(&self, d: &TableDetails) {
        let mut g = self.inner.lock();
        let key = g.key(&d.table);
        g.columns.insert(key, Some(d.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect()));
    }

    pub fn clear_columns(&self) {
        self.inner.lock().columns.clear();
    }
}

impl CompletionSource for SchemaCache {
    fn schemas(&self) -> Vec<String> {
        self.inner.lock().schemas.clone()
    }

    fn tables(&self, schema: Option<&str>) -> Vec<CompletionItem> {
        let g = self.inner.lock();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for ((s, kind), names) in g.objects.iter() {
            if !kind.is_relation() && *kind != ObjectKind::Key {
                continue;
            }
            if let Some(want) = schema
                && !s.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(want))
            {
                continue;
            }
            let qualify = schema.is_none() && s.is_some() && *s != g.default_schema;
            for n in names {
                let label = if qualify {
                    format!("{}.{}", self.dialect.ident(s.as_deref().unwrap_or_default()), self.dialect.ident(n))
                } else {
                    self.dialect.ident(n)
                };
                if !seen.insert(label.clone()) {
                    continue;
                }
                let kind = if matches!(kind, ObjectKind::View | ObjectKind::MaterializedView) {
                    CompletionKind::View
                } else {
                    CompletionKind::Table
                };
                out.push(CompletionItem { label, kind, detail: s.clone() });
            }
        }
        out
    }

    fn columns(&self, table: &TableRef) -> Option<Vec<CompletionItem>> {
        let g = self.inner.lock();
        let key = g.key(table);
        let cols = g.columns.get(&key)?.as_ref()?;
        Some(
            cols.iter()
                .map(|(n, t)| CompletionItem {
                    label: self.dialect.ident(n),
                    kind: CompletionKind::Column,
                    detail: Some(t.clone()),
                })
                .collect(),
        )
    }

    fn request_columns(&self, table: &TableRef) {
        let key = {
            let mut g = self.inner.lock();
            let key = g.key(table);
            if g.columns.contains_key(&key) {
                return;
            }
            g.columns.insert(key.clone(), None);
            key
        };
        let driver = self.driver.clone();
        let ctx = self.ctx.clone();
        let inner = self.inner.clone();
        let t = TableRef { catalog: None, schema: key.0.clone(), name: table.name.clone() };
        runtime().spawn(async move {
            let cols = match driver.table_details(&t).await {
                Ok(d) => d.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect(),
                Err(_) => Vec::new(),
            };
            inner.lock().columns.insert(key, Some(cols));
            ctx.request_repaint();
        });
    }
}

// --- Session -----------------------------------------------------------------------------------------------

pub struct Session {
    /// Unique among open sessions.
    pub key: u64,
    pub config: ConnectionConfig,
    pub info: ServerInfo,
    pub conn: Conn,
    pub ssh: Option<Arc<SshSession>>,
    pub tree: Tree,
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_tab: u64,
    queries_made: usize,
    definition_tasks: Vec<Task<(ObjectRef, Option<String>)>>,
    confirm_close: Option<u64>,
    pub sidebar_view: SidebarView,
    pub library_view: LibraryView,
    save_dialog: Option<SaveDialog>,
    folder_dialog: Option<FolderDialog>,
    confirm_delete_saved: Option<String>,
    /// A manual reconnect is under way (the tab pulses until it is done).
    pub reconnecting: bool,
}

impl Session {
    pub fn new(
        ctx: &egui::Context,
        key: u64,
        config: ConnectionConfig,
        driver: Arc<dyn Driver>,
        ssh: Option<Arc<SshSession>>,
    ) -> Session {
        let info = driver.info();
        let caps = driver.capabilities();
        let cache = Arc::new(SchemaCache::new(driver.clone(), ctx.clone(), caps.dialect));
        let conn = Conn { read_only: config.read_only || info.read_only, caps, cache, driver };
        let mut tree = Tree::default();
        tree.start(ctx, &conn);
        let mut s = Session {
            key,
            config,
            info,
            conn,
            ssh,
            tree,
            tabs: Vec::new(),
            active: 0,
            next_tab: 1,
            queries_made: 0,
            definition_tasks: Vec::new(),
            confirm_close: None,
            sidebar_view: SidebarView::Schema,
            library_view: LibraryView::default(),
            save_dialog: None,
            folder_dialog: None,
            confirm_delete_saved: None,
            reconnecting: false,
        };
        s.clear_secrets();
        s
    }

    /// Secrets are only needed to connect; don't keep them in memory.
    fn clear_secrets(&mut self) {
        self.config.secrets = Default::default();
    }

    pub fn label(&self) -> String {
        if self.config.name.trim().is_empty() { self.config.target() } else { self.config.name.clone() }
    }

    fn tab_id(&mut self) -> u64 {
        self.next_tab += 1;
        self.next_tab
    }

    pub fn new_query(&mut self, title: Option<String>, sql: String, limit: u64) -> &mut QueryTab {
        self.queries_made += 1;
        let id = self.tab_id();
        let title = title.unwrap_or_else(|| format!("Query {}", self.queries_made));
        self.tabs.push(Tab::Query(Box::new(QueryTab::new(id, title, sql, limit))));
        self.active = self.tabs.len() - 1;
        match self.tabs.last_mut() {
            Some(Tab::Query(q)) => q,
            _ => unreachable!(),
        }
    }

    pub fn open_table(&mut self, table: TableRef, kind: Option<ObjectKind>, page_size: u64) {
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Table(tt) if tt.table == table)) {
            self.active = i;
            return;
        }
        let id = self.tab_id();
        self.tabs.push(Tab::Table(Box::new(TableTab::new(id, table, kind, page_size))));
        self.active = self.tabs.len() - 1;
    }

    /// Closes a tab, asking first when it has staged edits.
    pub fn close_tab(&mut self, id: u64, force: bool) {
        let Some(i) = self.tabs.iter().position(|t| t.id() == id) else { return };
        if !force && self.tabs[i].has_unsaved() {
            self.confirm_close = Some(id);
            return;
        }
        if let Tab::Query(q) = &self.tabs[i] {
            q.results.cancel();
        }
        self.tabs.remove(i);
        if self.active >= i && self.active > 0 {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
    }

    pub fn close_active_tab(&mut self) {
        if let Some(t) = self.tabs.get(self.active) {
            let id = t.id();
            self.close_tab(id, false);
        }
    }

    pub fn refresh_schema(&mut self, ctx: &egui::Context) {
        self.tree.refresh(ctx, &self.conn);
    }

    /// Re-runs the query or reloads the table of the active tab.
    pub fn refresh_active(&mut self, ctx: &egui::Context) {
        match self.tabs.get_mut(self.active) {
            Some(Tab::Query(q)) => q.rerun(ctx, &self.conn),
            Some(Tab::Table(t)) => t.refresh(ctx, &self.conn),
            None => {}
        }
    }

    pub fn saved_tabs(&self) -> Vec<SavedTab> {
        self.tabs
            .iter()
            .map(|t| match t {
                Tab::Query(q) => SavedTab::Query {
                    title: q.title.clone(),
                    sql: q.sql.clone(),
                    limit: q.limit,
                    saved: q.saved.clone(),
                    definition: q.definition.clone(),
                },
                Tab::Table(t) => SavedTab::Table { schema: t.table.schema.clone(), name: t.table.name.clone() },
            })
            .collect()
    }

    pub fn restore_tabs(&mut self, tabs: &[SavedTab], active: usize, settings: &Settings) {
        for t in tabs {
            match t {
                SavedTab::Query { title, sql, limit, saved, definition } => {
                    let q = self.new_query(Some(title.clone()), sql.clone(), *limit);
                    q.saved = saved.clone();
                    q.definition = definition.clone();
                }
                SavedTab::Table { schema, name } => self.open_table(
                    TableRef { catalog: None, schema: schema.clone(), name: name.clone() },
                    None,
                    settings.page_size,
                ),
            }
        }
        self.queries_made = self.tabs.iter().filter(|t| matches!(t, Tab::Query(_))).count();
        self.active = active.min(self.tabs.len().saturating_sub(1));
    }

    pub fn close(&mut self) {
        for t in &self.tabs {
            if let Tab::Query(q) = t {
                q.results.cancel();
            }
        }
        // The SSH session (if any) carries the driver's traffic, so it goes only once the driver is closed.
        let driver = self.conn.driver.clone();
        let ssh = self.ssh.take();
        runtime().spawn(async move {
            driver.close().await;
            drop(ssh);
        });
    }

    /// Swaps in a fresh connection (from a manual reconnect), keeping the tabs and what is typed in them. The
    /// old connection is closed in the background; queries still running on it are stopped first.
    pub fn replace_connection(
        &mut self,
        ctx: &egui::Context,
        config: ConnectionConfig,
        driver: Arc<dyn Driver>,
        ssh: Option<Arc<SshSession>>,
    ) {
        self.close();
        let info = driver.info();
        let caps = driver.capabilities();
        let cache = Arc::new(SchemaCache::new(driver.clone(), ctx.clone(), caps.dialect));
        self.conn = Conn { read_only: config.read_only || info.read_only, caps, cache, driver };
        self.info = info;
        self.config = config;
        self.ssh = ssh;
        self.clear_secrets();
        self.reconnecting = false;
        self.tree.refresh(ctx, &self.conn);
        for t in &mut self.tabs {
            if let Tab::Table(tt) = t {
                tt.refresh(ctx, &self.conn);
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.tabs.iter().any(Tab::busy)
    }

    /// Saves the active query tab to the library (⌘S): straight away when it is linked to a saved query,
    /// otherwise (or with `as_new`) through the Save dialog.
    pub fn save_active_query(&mut self, library: &mut Library, toasts: &mut Toasts, as_new: bool) {
        if let Some(Tab::Query(q)) = self.tabs.get(self.active) {
            let tab = q.id;
            self.save_query(tab, as_new, library, toasts);
        }
    }

    fn save_query(&mut self, tab: u64, as_new: bool, library: &mut Library, toasts: &mut Toasts) {
        let Some(Tab::Query(q)) = self.tabs.iter_mut().find(|t| t.id() == tab) else { return };
        if !as_new
            && let Some(id) = q.saved.clone()
            && library.set_sql(&id, &q.sql)
        {
            toasts.info(format!("Saved “{}”", q.title));
            return;
        }
        let name = if q.saved.is_some() || !q.title.starts_with("Query ") {
            if as_new { format!("{} copy", q.title) } else { q.title.clone() }
        } else {
            String::new()
        };
        let mut d =
            SaveDialog::new(Some(tab), name, q.sql.clone(), Some(self.config.kind), Some(self.config.id.clone()));
        if let Some(saved) = q.saved.as_deref().and_then(|id| library.get(id)) {
            d.folder = saved.folder.clone();
        }
        self.save_dialog = Some(d);
    }

    /// Shows the Saved view with the caret in its search box (⌘P).
    pub fn find_saved(&mut self) {
        self.sidebar_view = SidebarView::Saved;
        self.library_view.focus_search = true;
    }

    fn open_saved(&mut self, ctx: &egui::Context, id: &str, run: bool, library: &Library, settings: &Settings) {
        let Some(saved) = library.get(id) else { return };
        let existing = self.tabs.iter().position(|t| matches!(t, Tab::Query(q) if q.saved.as_deref() == Some(id)));
        match existing {
            Some(i) => self.active = i,
            None => {
                let q = self.new_query(Some(saved.name.clone()), saved.sql.clone(), settings.default_limit);
                q.saved = Some(saved.id.clone());
            }
        }
        if run && let Some(Tab::Query(q)) = self.tabs.get_mut(self.active) {
            q.execute(ctx, &self.conn, None, false);
        }
    }

    fn handle(&mut self, ctx: &egui::Context, actions: Vec<Action>, env: &mut UiEnv<'_>) {
        let settings = env.settings;
        for a in actions {
            match a {
                Action::OpenTable { table, kind } => self.open_table(table, kind, settings.page_size),
                Action::NewQuery { title, sql, run } => {
                    self.new_query(title, sql, settings.default_limit);
                    if run && let Some(Tab::Query(q)) = self.tabs.last_mut() {
                        q.execute(ctx, &self.conn, None, false);
                    }
                }
                Action::ShowDefinition(obj) => {
                    // Already open: back to that tab, edits and all.
                    if let Some(i) =
                        self.tabs.iter().position(|t| matches!(t, Tab::Query(q) if q.definition.as_ref() == Some(&obj)))
                    {
                        self.active = i;
                        continue;
                    }
                    let driver = self.conn.driver.clone();
                    let dialect = self.conn.caps.dialect;
                    self.definition_tasks.push(Task::spawn(ctx, async move {
                        let def = driver.definition(&obj).await?.map(|def| match obj.kind {
                            Some(kind) => {
                                let name = dialect.qualified(&TableRef::new(obj.schema.as_deref(), obj.name.clone()));
                                sag_core::ddl::replaceable(dialect, kind, &name, &def)
                            }
                            None => def,
                        });
                        Ok((obj, def))
                    }));
                }
                Action::RefreshSchema => self.refresh_schema(ctx),
                // Other tabs browsing the same table reload, unless they have edits of their own.
                Action::TableChanged { table, from } => {
                    for t in &mut self.tabs {
                        if let Tab::Table(tt) = t
                            && tt.id != from
                            && tt.table == table
                            && !tt.has_edits()
                        {
                            tt.refresh(ctx, &self.conn);
                        }
                    }
                }
                Action::ToggleColumns(..) => {}
                Action::Copy(text) => {
                    ctx.copy_text(text);
                    env.toasts.info("Copied");
                }
                Action::InsertText(text) => match self.tabs.get_mut(self.active) {
                    Some(Tab::Query(q)) => sag_editor::insert_at_cursor(ctx, q.editor_id, &mut q.sql, &text),
                    _ => {
                        let q = self.new_query(None, String::new(), settings.default_limit);
                        q.sql = text;
                    }
                },
                Action::SaveQuery { tab, as_new } => self.save_query(tab, as_new, env.library, env.toasts),
                Action::OpenSaved { id, run } => self.open_saved(ctx, &id, run, env.library, settings),
                Action::EditSaved(id) => {
                    if let Some(q) = env.library.get(&id) {
                        self.save_dialog = Some(SaveDialog::edit(q));
                    }
                }
                Action::DuplicateSaved(id) => {
                    env.library.duplicate(&id);
                }
                Action::DeleteSaved(id) => self.confirm_delete_saved = Some(id),
                Action::RenameSavedFolder(path) => self.folder_dialog = Some(FolderDialog::new(&path)),
            }
        }
        let mut i = 0;
        while i < self.definition_tasks.len() {
            match self.definition_tasks[i].poll() {
                Some(r) => {
                    self.definition_tasks.remove(i);
                    match r {
                        Ok((obj, Some(def))) => {
                            let title = obj.name.clone();
                            self.new_query(Some(title), def, settings.default_limit).definition = Some(obj);
                        }
                        Ok((obj, None)) => env.toasts.info(format!("No definition available for {}", obj.name)),
                        Err(e) => env.toasts.error("Couldn't load the definition", sag_core::error::error_message(&e)),
                    }
                }
                None => i += 1,
            }
        }
    }

    /// The workspace of this connection: sidebar, tab strip and the active tab.
    pub fn ui(&mut self, ui: &mut Ui, env: &mut UiEnv<'_>, sidebar_width: &mut f32) -> SessionEvent {
        let ctx = ui.ctx().clone();
        let theme = env.theme;
        let mut actions = Vec::new();
        let mut event = SessionEvent::None;

        let sidebar = egui::Panel::left(("sidebar", self.key))
            .resizable(true)
            .default_size(*sidebar_width)
            .size_range(180.0..=560.0)
            .frame(egui::Frame::NONE.fill(theme.p.bg_panel))
            .show(ui, |ui| {
                self.sidebar_header(ui, theme, &mut event);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    let saved = format!("Saved  {}", env.library.len());
                    let saved = if env.library.len() == 0 { "Saved" } else { saved.as_str() };
                    widgets::segmented(
                        ui,
                        theme,
                        &mut self.sidebar_view,
                        &[(SidebarView::Schema, "Schema"), (SidebarView::Saved, saved)],
                    );
                });
                match self.sidebar_view {
                    SidebarView::Schema => self.tree.ui(ui, theme, &self.conn, &mut actions),
                    SidebarView::Saved => {
                        let linked = match self.tabs.get(self.active) {
                            Some(Tab::Query(q)) => q.saved.as_deref(),
                            _ => None,
                        };
                        self.library_view.ui(ui, theme, env.library, linked, &mut actions);
                    }
                }
            });
        *sidebar_width = sidebar.response.rect.width();

        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(theme.p.bg)).show(ui, |ui| {
            let full = ui.available_rect_before_wrap();
            let strip = Rect::from_min_size(full.min, vec2(full.width(), 36.0));
            let body = Rect::from_min_max(pos2(full.left(), strip.bottom()), full.max);
            self.tab_strip(ui, strip, env, &mut event);
            let conn = &self.conn;
            child(ui, body, |ui| match self.tabs.get_mut(self.active) {
                Some(Tab::Query(q)) => ui.push_id(q.id, |ui| q.ui(ui, conn, env, &mut actions)).inner,
                Some(Tab::Table(t)) => ui.push_id(t.id, |ui| t.ui(ui, conn, env, &mut actions)).inner,
                None => empty_workspace(ui, theme, &mut actions, env.settings),
            });
        });

        self.handle(&ctx, actions, env);
        self.library_dialogs(&ctx, env);
        self.confirm_close_ui(&ctx, theme);
        event
    }

    fn library_dialogs(&mut self, ctx: &egui::Context, env: &mut UiEnv<'_>) {
        let theme = env.theme;
        if let Some(d) = &mut self.save_dialog
            && let Some(outcome) = d.ui(ctx, theme, env.library)
        {
            self.save_dialog = None;
            if let SaveOutcome::Saved { id, tab, name } = outcome {
                if let Some(Tab::Query(q)) = tab.and_then(|t| self.tabs.iter_mut().find(|x| x.id() == t)) {
                    q.saved = Some(id);
                    q.title = name.clone();
                }
                env.toasts.info(format!("Saved “{name}”"));
            }
        }
        if let Some(d) = &mut self.folder_dialog
            && d.ui(ctx, theme, env.library).is_some()
        {
            self.folder_dialog = None;
        }
        if let Some(id) = self.confirm_delete_saved.clone() {
            let name = env.library.get(&id).map(|q| q.name.clone()).unwrap_or_default();
            let mut decision = None;
            let m = egui::Modal::new(egui::Id::unique(("confirm-delete-saved", self.key))).show(ctx, |ui| {
                ui.set_width(400.0);
                widgets::heading(ui, theme, &format!("Delete “{name}”?"));
                widgets::hint(ui, theme, "The saved query is removed from the library. Open tabs keep their text.");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if widgets::button(ui, theme, None, "Delete", widgets::ButtonKind::Danger).clicked() {
                        decision = Some(true);
                    }
                    if widgets::button(ui, theme, None, "Cancel", widgets::ButtonKind::Ghost).clicked() {
                        decision = Some(false);
                    }
                });
            });
            if m.should_close() {
                decision = Some(false);
            }
            if let Some(yes) = decision {
                self.confirm_delete_saved = None;
                if yes {
                    env.library.remove(&id);
                }
            }
        }
        // Linked tabs follow renames; a deleted query leaves its tabs unlinked.
        for t in &mut self.tabs {
            if let Tab::Query(q) = t
                && let Some(id) = &q.saved
            {
                match env.library.get(id) {
                    Some(saved) if saved.name != q.title => q.title = saved.name.clone(),
                    Some(_) => {}
                    None => q.saved = None,
                }
            }
        }
    }

    fn sidebar_header(&mut self, ui: &mut Ui, theme: &Theme, event: &mut SessionEvent) {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            widgets::kind_badge(ui, self.config.kind, 26.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new(self.label()).font(theme.strong_font(theme.ui_size)).color(theme.p.text));
                let sub = if self.info.version.is_empty() {
                    self.config.kind.label().to_string()
                } else {
                    self.info.label.clone()
                };
                ui.label(
                    RichText::new(sag_core::format::one_line(&sub, 40))
                        .font(theme.small_font())
                        .color(theme.p.text_faint),
                )
                .on_hover_ui(|ui| {
                    ui.label(&self.info.label);
                    for (k, v) in &self.info.details {
                        ui.label(format!("{k}: {v}"));
                    }
                });
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(6.0);
                if widgets::icon_button(ui, theme, Icon::Unplug, "Disconnect").clicked() {
                    *event = SessionEvent::Disconnect;
                }
            });
        });
        ui.add_space(4.0);
    }

    fn tab_strip(&mut self, ui: &mut Ui, strip: Rect, env: &mut UiEnv<'_>, event: &mut SessionEvent) {
        let theme = env.theme;
        ui.painter().rect_filled(strip, 0.0, theme.p.bg_titlebar);
        ui.painter().hline(strip.x_range(), strip.bottom() - 0.5, egui::Stroke::new(1.0, theme.p.border));
        let mut close = None;
        let mut activate = None;
        child(ui, strip.shrink2(vec2(6.0, 4.0)), |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let avail = ui.available_width() - 40.0;
                egui::ScrollArea::horizontal().id_salt(("tabs", self.key)).max_width(avail).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (i, t) in self.tabs.iter().enumerate() {
                            let modified = match t {
                                Tab::Query(q) => q
                                    .saved
                                    .as_deref()
                                    .and_then(|id| env.library.get(id))
                                    .is_some_and(|s| s.sql != q.sql),
                                Tab::Table(_) => false,
                            };
                            let r = tab_button(ui, theme, t, i == self.active, modified);
                            if r.clicked {
                                activate = Some(i);
                            }
                            if r.close {
                                close = Some(t.id());
                            }
                            if r.reconnect {
                                *event = SessionEvent::Reconnect;
                            }
                        }
                    });
                });
                if widgets::icon_button(ui, theme, Icon::Plus, &format!("New query ({})", shortcut("T"))).clicked() {
                    *event = SessionEvent::NewQuery;
                }
            });
        });
        if let Some(i) = activate {
            self.active = i;
        }
        if let Some(id) = close {
            self.close_tab(id, false);
        }
    }

    fn confirm_close_ui(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(id) = self.confirm_close else { return };
        let mut decision = None;
        let m = egui::Modal::new(egui::Id::unique(("confirm-close", self.key))).show(ctx, |ui| {
            ui.set_width(380.0);
            widgets::heading(ui, theme, "Discard staged changes?");
            widgets::hint(ui, theme, "This tab has edits that were not applied.");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if widgets::button(ui, theme, None, "Discard and close", widgets::ButtonKind::Danger).clicked() {
                    decision = Some(true);
                }
                if widgets::button(ui, theme, None, "Keep editing", widgets::ButtonKind::Ghost).clicked() {
                    decision = Some(false);
                }
            });
        });
        if m.should_close() {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                self.confirm_close = None;
                self.close_tab(id, true);
            }
            Some(false) => self.confirm_close = None,
            None => {}
        }
    }
}

pub enum SessionEvent {
    None,
    Disconnect,
    /// Open the connection again, keeping the tabs.
    Reconnect,
    NewQuery,
}

struct TabResponse {
    clicked: bool,
    close: bool,
    reconnect: bool,
}

/// `modified`: a query tab whose text differs from the saved query it is linked to.
fn tab_button(ui: &mut Ui, theme: &Theme, tab: &Tab, active: bool, modified: bool) -> TabResponse {
    let title = sag_core::format::one_line(&tab.title(), 32);
    let font = theme.ui_font();
    let galley = ui.painter().layout_no_wrap(title.clone(), font.clone(), theme.p.text);
    let w = galley.size().x + 22.0 + 30.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 28.0), Sense::click());
    widgets::a11y_selected(&resp, egui::Role::Tab, true, active, &title);
    let hovered = resp.hovered();
    let fill = if active {
        theme.p.bg_active
    } else if hovered {
        theme.p.bg_hover
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    let icon = match tab {
        Tab::Query(q) if q.saved.is_some() => Icon::Bookmark,
        Tab::Query(_) => Icon::Code,
        Tab::Table(_) => Icon::Table,
    };
    let ic = Rect::from_center_size(pos2(rect.left() + 14.0, rect.center().y), vec2(13.0, 13.0));
    if tab.busy() {
        let t = ui.input(|i| i.time) as f32;
        let c = ic.center();
        let pts: Vec<_> = (0..=12)
            .map(|k| {
                let a = t * 6.0 + k as f32 / 12.0 * 4.4;
                pos2(c.x + 5.0 * a.cos(), c.y + 5.0 * a.sin())
            })
            .collect();
        ui.painter().add(egui::Shape::line(pts, egui::Stroke::new(1.4, theme.p.text_muted)));
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
    } else {
        widgets::paint_icon(ui.painter(), ic, icon, if active { theme.p.text_muted } else { theme.p.text_faint });
    }
    let color = if active { theme.p.text } else { theme.p.text_muted };
    ui.painter().text(pos2(rect.left() + 26.0, rect.center().y), Align2::LEFT_CENTER, &title, font, color);
    if tab.has_unsaved() {
        ui.painter().circle_filled(pos2(rect.right() - 14.0, rect.center().y), 3.5, theme::WARN);
    } else if modified {
        ui.painter().circle_filled(pos2(rect.right() - 14.0, rect.center().y), 3.5, theme.p.text_muted);
    }
    let close_rect = Rect::from_center_size(pos2(rect.right() - 14.0, rect.center().y), vec2(18.0, 18.0));
    let close_resp = ui.interact(close_rect, resp.id.with("close"), Sense::click());
    widgets::a11y(&close_resp, egui::Role::Button, true, &format!("Close {title}"));
    if hovered || active || close_resp.hovered() {
        if close_resp.hovered() {
            ui.painter().rect_filled(close_rect, 4.0, theme.p.bg_fill_hover);
        }
        if !(tab.has_unsaved() || modified) || close_resp.hovered() {
            widgets::paint_icon(ui.painter(), close_rect.shrink(4.0), Icon::Close, theme.p.text_faint);
        }
    }
    let middle = resp.clicked_by(egui::PointerButton::Middle);
    let mut menu_close = false;
    let mut reconnect = false;
    resp.context_menu(|ui| {
        if ui.button("Reconnect").clicked() {
            reconnect = true;
            ui.close();
        }
        if ui.button("Close tab").clicked() {
            menu_close = true;
            ui.close();
        }
    });
    TabResponse {
        clicked: resp.clicked() && !close_resp.clicked(),
        close: close_resp.clicked() || middle || menu_close,
        reconnect,
    }
}

fn empty_workspace(ui: &mut Ui, theme: &Theme, actions: &mut Vec<Action>, settings: &Settings) {
    let r = ui.available_rect_before_wrap();
    child(ui, Rect::from_center_size(r.center(), vec2(360.0, 200.0)), |ui| {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("Pick a table in the sidebar, or start a query").color(theme.p.text_muted));
            ui.add_space(10.0);
            if widgets::button(ui, theme, Some(Icon::Plus), "New query", widgets::ButtonKind::Normal).clicked() {
                actions.push(Action::NewQuery { title: None, sql: String::new(), run: false });
            }
            ui.add_space(14.0);
            for (keys, what) in [
                (shortcut("T"), "New query"),
                (shortcut("Enter"), "Run the statement at the cursor"),
                (shortcut("S"), "Save the query to your library"),
                (shortcut("P"), "Find a saved query"),
                (shortcut("W"), "Close tab"),
                (shortcut("Shift+R"), "Refresh schema"),
            ] {
                ui.label(RichText::new(format!("{keys}   {what}")).font(theme.small_font()).color(theme.p.text_dim));
            }
            let _ = settings;
        });
    });
    ui.allocate_rect(r, Sense::hover());
}
