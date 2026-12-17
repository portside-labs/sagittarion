//! The window: open connections (tabs across the top or a rail down the left), the connect screen, the
//! active session's workspace, dialogs and toasts.

use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use egui::{Color32, Key, KeyboardShortcut, Modifiers, Rect, Sense, Ui, pos2, vec2};
use sag_connect::Opened;
use sag_core::{ConnectionConfig, DbKind, SshProfile};

use crate::chrome::Chrome;
use crate::connect_screen::{self, ConnectBase, ConnectEvent, ConnectScreen, group_color, now_ms};
use crate::dialogs::{self, ProfilesDialog};
use crate::hostkey::{Question, UiVerifier};
use crate::session::{Session, SessionEvent, UiEnv};
use crate::store::{OpenConnection, Settings, Store, Workspace};
use crate::styles::Styles;
use crate::task::Task;
use crate::theme::{self, Theme};
use crate::widgets::{self, Icon, Toasts};

struct Connecting {
    id: String,
    task: Task<(ConnectionConfig, Opened)>,
    restore: Option<OpenConnection>,
    activate: bool,
}

/// A manual reconnect of an open session (by its key).
struct Reconnecting {
    key: u64,
    task: Task<(ConnectionConfig, Opened)>,
}

pub struct SagApp {
    store: Store,
    settings: Settings,
    /// Whether the system was light or dark when the theme was last built.
    applied_system: Option<egui::Theme>,
    applied: Option<Settings>,
    theme: Theme,
    styles: Styles,
    connections: Vec<ConnectionConfig>,
    profiles: Vec<SshProfile>,
    sessions: Vec<Session>,
    active: usize,
    show_connect: bool,
    connect_screen: ConnectScreen,
    connecting: Vec<Connecting>,
    reconnecting: Vec<Reconnecting>,
    toasts: Toasts,
    verifier: Arc<UiVerifier>,
    questions: Receiver<Question>,
    question: Option<Question>,
    settings_open: bool,
    profiles_dialog: Option<ProfilesDialog>,
    next_key: u64,
    saved_workspace: String,
    last_workspace_check: Instant,
    title: String,
    confirm_disconnect: Option<u64>,
    chrome: Chrome,
    /// Groups whose tabs are folded away in the strip.
    collapsed_strip_groups: std::collections::HashSet<String>,
    library: crate::library::Library,
}

impl SagApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> SagApp {
        SagApp::with_store(cc, Store::open())
    }

    /// The app with its settings and connections in `store` (tests use a temporary one).
    pub fn with_store(cc: &eframe::CreationContext<'_>, store: Store) -> SagApp {
        let ctx = cc.egui_ctx.clone();
        let settings = store.load_settings();
        ctx.set_theme(settings.appearance.preference());
        let theme = theme_of(&settings, ctx.system_theme());
        theme::install_fonts(&ctx, settings.code_font);
        theme.apply(&ctx);
        let styles = Styles::new(&theme);
        let (verifier, questions) = UiVerifier::new(ctx.clone());
        let connections = store.load_connections();
        let profiles = store.load_profiles();
        let mut app = SagApp {
            applied: Some(settings.clone()),
            applied_system: ctx.system_theme(),
            settings,
            theme,
            styles,
            connections,
            profiles,
            sessions: Vec::new(),
            active: 0,
            show_connect: true,
            connect_screen: ConnectScreen::default(),
            connecting: Vec::new(),
            reconnecting: Vec::new(),
            toasts: Toasts::default(),
            verifier: Arc::new(verifier),
            questions,
            question: None,
            settings_open: false,
            profiles_dialog: None,
            next_key: 1,
            saved_workspace: String::new(),
            last_workspace_check: Instant::now(),
            title: String::new(),
            confirm_disconnect: None,
            chrome: Chrome::new(cc),
            collapsed_strip_groups: Default::default(),
            library: crate::library::Library::new(store.load_library()),
            store,
        };
        if app.settings.restore_workspace {
            app.restore_workspace(&ctx);
        }
        app
    }

    #[cfg(test)]
    pub fn sessions_mut(&mut self) -> &mut Vec<Session> {
        &mut self.sessions
    }

    #[cfg(test)]
    pub fn chrome_mut(&mut self) -> &mut Chrome {
        &mut self.chrome
    }

    #[cfg(test)]
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    #[cfg(test)]
    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }

    fn base(&self) -> ConnectBase {
        ConnectBase {
            known_hosts: self.store.known_hosts_path(),
            verifier: self.verifier.clone(),
            profiles: self.profiles.clone(),
        }
    }

    fn restore_workspace(&mut self, ctx: &egui::Context) {
        let ws = self.store.load_workspace();
        self.saved_workspace = serde_json::to_string(&ws).unwrap_or_default();
        for oc in ws.connections {
            let Some(cfg) = self.connections.iter().find(|c| c.id == oc.connection_id).cloned() else { continue };
            let activate = ws.active.as_deref() == Some(cfg.id.as_str());
            self.start_connect(ctx, cfg, Some(oc), activate);
        }
    }

    fn start_connect(
        &mut self,
        ctx: &egui::Context,
        cfg: ConnectionConfig,
        restore: Option<OpenConnection>,
        activate: bool,
    ) {
        if self.connecting.iter().any(|c| c.id == cfg.id) {
            return;
        }
        let id = cfg.id.clone();
        let task = connect_screen::open(ctx, cfg, self.base(), &self.store);
        self.connecting.push(Connecting { id, task, restore, activate });
    }

    fn poll_connecting(&mut self, ctx: &egui::Context) {
        let mut i = 0;
        while i < self.connecting.len() {
            let Some(r) = self.connecting[i].task.poll() else {
                i += 1;
                continue;
            };
            let c = self.connecting.remove(i);
            match r {
                Ok((cfg, opened)) => {
                    let key = self.next_key;
                    self.next_key += 1;
                    if let Some(saved) = self.connections.iter_mut().find(|x| x.id == cfg.id) {
                        saved.last_used_at = Some(now_ms());
                        let _ = self.store.save_connections(&self.connections);
                    }
                    let mut s = Session::new(ctx, key, cfg, opened.driver, opened.ssh);
                    match &c.restore {
                        Some(oc) => s.restore_tabs(&oc.tabs, oc.active_tab, &self.settings),
                        None => {
                            s.new_query(None, String::new(), self.settings.default_limit);
                        }
                    }
                    self.sessions.push(s);
                    if c.restore.is_none() || c.activate || self.sessions.len() == 1 {
                        self.active = self.sessions.len() - 1;
                        self.show_connect = false;
                    }
                }
                Err(e) => {
                    let name =
                        self.connections.iter().find(|x| x.id == c.id).map(|x| x.name.clone()).unwrap_or_default();
                    self.toasts.error(format!("Couldn't connect to {name}"), sag_core::error::error_message(&e));
                    if c.restore.is_none() {
                        if let Some(cfg) = self.connections.iter().find(|x| x.id == c.id).cloned() {
                            self.connect_screen.edit(&cfg);
                        }
                        self.show_connect = true;
                    }
                }
            }
        }
    }

    /// Opens a session's connection again in the background; its tabs stay as they are.
    fn start_reconnect(&mut self, ctx: &egui::Context, key: u64) {
        if self.reconnecting.iter().any(|r| r.key == key) {
            return;
        }
        let Some(s) = self.sessions.iter_mut().find(|s| s.key == key) else { return };
        // The saved connection, in case it was edited since; the session's own copy if it was deleted.
        let cfg = self.connections.iter().find(|c| c.id == s.config.id).cloned().unwrap_or_else(|| s.config.clone());
        s.reconnecting = true;
        let task = connect_screen::open(ctx, cfg, self.base(), &self.store);
        self.reconnecting.push(Reconnecting { key, task });
    }

    fn poll_reconnecting(&mut self, ctx: &egui::Context) {
        let mut i = 0;
        while i < self.reconnecting.len() {
            let Some(r) = self.reconnecting[i].task.poll() else {
                i += 1;
                continue;
            };
            let key = self.reconnecting.remove(i).key;
            let Some(s) = self.sessions.iter_mut().find(|s| s.key == key) else {
                // Disconnected meanwhile: the new connection is not wanted.
                if let Ok((_, opened)) = r {
                    crate::task::runtime().spawn(async move { opened.driver.close().await });
                }
                continue;
            };
            match r {
                Ok((cfg, opened)) => {
                    s.replace_connection(ctx, cfg, opened.driver, opened.ssh);
                    self.toasts.info(format!("Reconnected to {}", s.label()));
                }
                Err(e) => {
                    s.reconnecting = false;
                    self.toasts
                        .error(format!("Couldn't reconnect to {}", s.label()), sag_core::error::error_message(&e));
                }
            }
        }
    }

    fn workspace(&self) -> Workspace {
        Workspace {
            connections: self
                .sessions
                .iter()
                .filter(|s| self.connections.iter().any(|c| c.id == s.config.id))
                .map(|s| OpenConnection {
                    connection_id: s.config.id.clone(),
                    tabs: s.saved_tabs(),
                    active_tab: s.active,
                })
                .collect(),
            active: self.sessions.get(self.active).map(|s| s.config.id.clone()),
        }
    }

    fn save_workspace_if_changed(&mut self, force: bool) {
        if !force && self.last_workspace_check.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_workspace_check = Instant::now();
        let ws = self.workspace();
        let json = serde_json::to_string(&ws).unwrap_or_default();
        if json != self.saved_workspace {
            self.store.save_workspace(&ws);
            self.saved_workspace = json;
        }
    }

    fn apply_settings(&mut self, ctx: &egui::Context) {
        // The system can switch between light and dark at any time; with "System" the theme follows it.
        let system = ctx.system_theme();
        if self.applied.as_ref() == Some(&self.settings) && system == self.applied_system {
            return;
        }
        let system_changed = system != self.applied_system;
        self.applied_system = system;
        let old = self.applied.take();
        if old.as_ref().is_none_or(|o| o.appearance != self.settings.appearance) {
            ctx.set_theme(self.settings.appearance.preference());
        }
        if old.as_ref().is_none_or(|o| o.code_font != self.settings.code_font) {
            theme::install_fonts(ctx, self.settings.code_font);
        }
        let looks_changed = system_changed
            || old.as_ref().is_none_or(|o| {
                o.theme != self.settings.theme
                    || o.light_theme != self.settings.light_theme
                    || o.appearance != self.settings.appearance
                    || o.syntax != self.settings.syntax
                    || o.accent != self.settings.accent
                    || o.ui_size != self.settings.ui_size
                    || o.code_size != self.settings.code_size
            });
        if looks_changed {
            self.theme = theme_of(&self.settings, system);
            self.theme.apply(ctx);
            self.styles = Styles::new(&self.theme);
        }
        if old.as_ref() != Some(&self.settings) {
            self.store.save_settings(&self.settings);
        }
        self.applied = Some(self.settings.clone());
    }

    fn disconnect(&mut self, key: u64) {
        if let Some(i) = self.sessions.iter().position(|s| s.key == key) {
            let mut s = self.sessions.remove(i);
            s.close();
            if self.active >= self.sessions.len() {
                self.active = self.sessions.len().saturating_sub(1);
            } else if i < self.active {
                self.active -= 1;
            }
            if self.sessions.is_empty() {
                self.show_connect = true;
            }
        }
        self.save_workspace_if_changed(true);
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let cmd = |k: Key| KeyboardShortcut::new(Modifiers::COMMAND, k);
        let cmd_shift = |k: Key| KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, k);
        let (new_tab, close_tab, refresh, refresh_schema, settings) = ctx.input_mut(|i| {
            (
                i.consume_shortcut(&cmd(Key::T)),
                i.consume_shortcut(&cmd(Key::W)),
                i.consume_shortcut(&cmd(Key::R)),
                i.consume_shortcut(&cmd_shift(Key::R)),
                i.consume_shortcut(&cmd(Key::Comma)),
            )
        });
        let (save_as, save, find_saved) = ctx.input_mut(|i| {
            (i.consume_shortcut(&cmd_shift(Key::S)), i.consume_shortcut(&cmd(Key::S)), i.consume_shortcut(&cmd(Key::P)))
        });
        if settings {
            self.settings_open = true;
        }
        if self.show_connect {
            return;
        }
        let limit = self.settings.default_limit;
        let Some(s) = self.sessions.get_mut(self.active) else { return };
        if new_tab {
            s.new_query(None, String::new(), limit);
        }
        if save || save_as {
            s.save_active_query(&mut self.library, &mut self.toasts, save_as);
        }
        if find_saved {
            s.find_saved();
        }
        if close_tab {
            s.close_active_tab();
        }
        if refresh_schema {
            s.refresh_schema(ctx);
        } else if refresh {
            s.refresh_active(ctx);
        }
        // Cmd/Ctrl+1…9 switch tabs.
        let keys = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
        for (n, k) in keys.iter().enumerate() {
            if ctx.input_mut(|i| i.consume_shortcut(&cmd(*k))) && n < s.tabs.len() {
                s.active = n;
            }
        }
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let t = match self.sessions.get(self.active).filter(|_| !self.show_connect) {
            Some(s) => format!("{} — Sagittarion", s.label()),
            None => "Sagittarion".to_string(),
        };
        if t != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(t.clone()));
            self.title = t;
        }
    }

    /// Open connections across the top, grouped like browser tab groups. On macOS this is the title bar too.
    fn connection_strip(&mut self, ui: &mut Ui) -> Option<StripAction> {
        let ctx = ui.ctx().clone();
        let lights = self.chrome.lights(&ctx);
        let height = self.chrome.bar_height(&ctx);
        let mut action = None;
        egui::Panel::top("connections")
            .exact_size(height)
            .frame(egui::Frame::NONE.fill(self.theme.p.bg_titlebar))
            .show(ui, |ui| {
                let theme = &self.theme;
                let bar = ui.max_rect();
                self.chrome.title_bar_area(ui, bar);
                ui.painter().hline(bar.x_range(), bar.bottom() - 0.5, egui::Stroke::new(1.0, theme.p.border));

                // The settings button on the right; tabs take the room up to it.
                let gear = Rect::from_center_size(pos2(bar.right() - 23.0, bar.center().y), vec2(26.0, 26.0));
                let shortcut = crate::query_tab::shortcut(",");
                if strip_button(ui, theme, gear, Icon::Gear, &format!("Settings ({shortcut})"), false).clicked() {
                    action = Some(StripAction::Settings);
                }
                let left = lights.map_or(bar.left() + 8.0, |l| bar.left() + l.right + 16.0);
                let mut ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(Rect::from_min_max(pos2(left, bar.top()), pos2(gear.left() - 8.0, bar.bottom()))),
                );
                ui.set_clip_rect(ui.max_rect());
                let mut x = left;
                let y = bar.center().y + 1.0;

                // Groups (in the order their first connection was opened), each followed by its tabs.
                let mut seen: Vec<&str> = Vec::new();
                for (i, s) in self.sessions.iter().enumerate() {
                    let Some(g) = s.config.group.as_deref() else {
                        let active = !self.show_connect && i == self.active;
                        x = connection_tab(&mut ui, theme, s, x, y, active, &mut action, i) + 4.0;
                        continue;
                    };
                    if seen.contains(&g) {
                        continue;
                    }
                    seen.push(g);
                    let color = group_color(&self.settings.group_colors, g);
                    let members: Vec<usize> = (i..self.sessions.len())
                        .filter(|&j| self.sessions[j].config.group.as_deref() == Some(g))
                        .collect();
                    let collapsed = self.collapsed_strip_groups.contains(g);
                    let start = x;
                    let (end, clicked) =
                        group_label(&mut ui, theme, g, color, x, y, collapsed.then_some(members.len()));
                    if clicked {
                        if collapsed {
                            self.collapsed_strip_groups.remove(g);
                        } else {
                            self.collapsed_strip_groups.insert(g.to_string());
                        }
                    }
                    x = end + 4.0;
                    if !collapsed {
                        for &j in &members {
                            let active = !self.show_connect && j == self.active;
                            x = connection_tab(&mut ui, theme, &self.sessions[j], x, y, active, &mut action, j) + 4.0;
                        }
                        // A hairline under the group, from its label to its last tab.
                        ui.painter().hline(start + 3.0..=x - 4.0, bar.bottom() - 0.5, egui::Stroke::new(1.0, color));
                    }
                    x += 6.0;
                }

                // Connections still opening.
                for c in &self.connecting {
                    if c.restore.is_some() || c.activate {
                        let saved = self.connections.iter().find(|x| x.id == c.id);
                        let name = saved.map(|x| x.name.clone()).unwrap_or_default();
                        x = pending_tab(&mut ui, theme, &name, saved.map(|x| x.kind), x, y) + 4.0;
                    }
                }

                let plus = Rect::from_min_size(pos2(x, y - 13.0), vec2(26.0, 26.0));
                if strip_button(&mut ui, theme, plus, Icon::Plus, "Connections", self.show_connect).clicked() {
                    action = Some(StripAction::ShowConnect);
                }
            });
        action
    }

    /// Open connections down the left.
    fn connection_rail(&mut self, ui: &mut Ui) -> Option<StripAction> {
        let lights = self.chrome.lights(ui.ctx());
        let (width, top) = match lights {
            // The traffic lights sit above the first connection.
            Some(l) => ((l.right + 10.0).max(56.0), self.chrome.bar_height(ui.ctx())),
            None => (56.0, 10.0),
        };
        let theme = &self.theme;
        let mut action = None;
        egui::Panel::left("connection-rail")
            .exact_size(width)
            .resizable(false)
            .frame(egui::Frame::NONE.fill(theme.p.bg_titlebar).inner_margin(egui::Margin {
                left: 8,
                right: 8,
                top: top as i8,
                bottom: 10,
            }))
            .show(ui, |ui| {
                self.chrome.title_bar_area(ui, ui.max_rect().expand2(vec2(8.0, top)));
                ui.vertical_centered(|ui| {
                    for (i, s) in self.sessions.iter().enumerate() {
                        let active = !self.show_connect && i == self.active;
                        let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
                        widgets::a11y_selected(&resp, egui::Role::Tab, true, active, &s.label());
                        if active {
                            ui.painter().rect(
                                rect,
                                8.0,
                                theme.p.bg_active,
                                egui::Stroke::new(1.5, theme.accent),
                                egui::StrokeKind::Inside,
                            );
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, 8.0, theme.p.bg_hover);
                        }
                        widgets::paint_kind_badge(ui.painter(), rect.shrink(6.0), s.config.kind);
                        if let Some(g) = s.config.group.as_deref() {
                            let c = group_color(&self.settings.group_colors, g);
                            ui.painter().rect_filled(
                                Rect::from_min_size(pos2(rect.left() - 6.0, rect.top() + 10.0), vec2(3.0, 20.0)),
                                1.5,
                                c,
                            );
                        }
                        let resp = resp.on_hover_text(format!("{}\n{}", s.label(), s.config.target()));
                        if resp.clicked() {
                            action = Some(StripAction::Activate(i));
                        }
                        if resp.middle_clicked() {
                            action = Some(StripAction::Close(s.key));
                        }
                        if s.is_busy() || s.reconnecting {
                            ui.painter().circle_filled(pos2(rect.right() - 4.0, rect.top() + 4.0), 3.5, theme.info);
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Reconnect").clicked() {
                                action = Some(StripAction::Reconnect(s.key));
                                ui.close();
                            }
                            if ui.button("Disconnect").clicked() {
                                action = Some(StripAction::Close(s.key));
                                ui.close();
                            }
                        });
                        ui.add_space(4.0);
                    }
                    if widgets::icon_button_sized(ui, theme, Icon::Plus, "Connections", 32.0, true).clicked() {
                        action = Some(StripAction::ShowConnect);
                    }
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                        if widgets::icon_button_sized(ui, theme, Icon::Gear, "Settings", 32.0, true).clicked() {
                            action = Some(StripAction::Settings);
                        }
                    });
                });
            });
        action
    }
}

enum StripAction {
    Activate(usize),
    Close(u64),
    Reconnect(u64),
    ShowConnect,
    Settings,
}

/// The theme the settings call for, given whether the system is light or dark (`None`: not known, taken as dark).
pub(crate) fn theme_of(s: &Settings, system: Option<egui::Theme>) -> Theme {
    let accent = theme::parse_hex(&s.accent).unwrap_or(egui::Color32::WHITE);
    let id = if s.appearance.is_light(system) { s.light_theme } else { s.theme };
    Theme::new(id, s.syntax, accent, s.ui_size.clamp(10.0, 18.0), s.code_size.clamp(9.0, 22.0))
}

/// One connection in the strip, its left edge at `x` and centred on `y`. Returns its right edge.
#[allow(clippy::too_many_arguments)]
fn connection_tab(
    ui: &mut Ui,
    theme: &Theme,
    s: &Session,
    x: f32,
    y: f32,
    active: bool,
    action: &mut Option<StripAction>,
    index: usize,
) -> f32 {
    let label = sag_core::format::one_line(&s.label(), 28);
    let font = theme.ui_font();
    let galley = ui.painter().layout_no_wrap(label.clone(), font, theme.p.text);
    let rect = Rect::from_min_size(pos2(x, y - 13.0), vec2(TAB_TEXT_X + galley.size().x + 4.0 + 18.0 + 4.0, 26.0));
    let resp = ui.interact(rect, ui.scope_id().with(("conn-tab", s.key)), Sense::click());
    widgets::a11y_selected(&resp, egui::Role::Tab, true, active, &label);
    let close_rect = Rect::from_center_size(pos2(rect.right() - 13.0, y), vec2(18.0, 18.0));
    let close = ui.interact(close_rect, resp.id.with("close"), Sense::click());
    widgets::a11y(&close, egui::Role::Button, true, &format!("Disconnect {label}"));
    let hovered = resp.hovered() || close.hovered();
    let p = ui.painter();
    if active {
        // Raised, outlined and underlined in the accent colour, so the open connection is plain at a glance.
        p.rect(rect, 8.0, theme.p.bg_active, egui::Stroke::new(1.0, theme.p.border_strong), egui::StrokeKind::Inside);
        let bar =
            Rect::from_min_max(pos2(rect.left() + 8.0, rect.bottom() - 2.0), pos2(rect.right() - 8.0, rect.bottom()));
        p.rect_filled(bar, 1.0, theme.accent);
    } else if hovered {
        p.rect_filled(rect, 8.0, theme.p.bg_hover);
    }
    // The database's logo in its colour, softer on tabs in the background and pulsing while a query runs.
    let mut tint = widgets::kind_color(s.config.kind);
    if !(active || hovered) {
        tint = theme::alpha(tint, 0.8);
    }
    if s.is_busy() || s.reconnecting {
        let t = ui.input(|i| i.time) as f32;
        tint = theme::alpha(tint, 0.45 + 0.55 * (0.5 + 0.5 * (t * 5.0).sin()));
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }
    tab_logo(p, rect.left(), y, Some(s.config.kind), tint);
    let ink = if active || hovered { theme.p.text } else { theme.p.text_muted };
    p.galley_with_override_text_color(pos2(rect.left() + TAB_TEXT_X, y - galley.size().y / 2.0), galley, ink);
    if active || hovered {
        if close.hovered() {
            p.rect_filled(close_rect, 4.0, theme.p.bg_fill_hover);
        }
        let c = if close.hovered() { theme.p.text } else { theme::alpha(ink, 0.7) };
        widgets::paint_icon(p, close_rect.shrink(4.5), Icon::Close, c);
    }
    let resp = resp.on_hover_text(format!("{} · {}", s.config.kind.label(), s.config.target()));
    if close.clicked() || resp.middle_clicked() {
        *action = Some(StripAction::Close(s.key));
    } else if resp.clicked() {
        *action = Some(StripAction::Activate(index));
    }
    resp.context_menu(|ui| {
        if ui.button("Reconnect").clicked() {
            *action = Some(StripAction::Reconnect(s.key));
            ui.close();
        }
        if ui.button("Disconnect").clicked() {
            *action = Some(StripAction::Close(s.key));
            ui.close();
        }
    });
    rect.right()
}

/// Where a connection tab's name starts, after its logo.
const TAB_TEXT_X: f32 = 28.0;

/// The logo of `kind` at the start of a connection tab whose left edge is `x`, centred on `y`; a dot
/// when there is no logo to draw.
fn tab_logo(p: &egui::Painter, x: f32, y: f32, kind: Option<DbKind>, tint: Color32) {
    let at = pos2(x + 15.0, y);
    let drawn = kind.is_some_and(|k| crate::logos::paint(p, Rect::from_center_size(at, vec2(14.0, 14.0)), k, tint));
    if !drawn {
        p.circle_filled(at, 4.0, tint);
    }
}

/// A connection that is still opening: its logo, muted and pulsing, and a dimmed name.
fn pending_tab(ui: &mut Ui, theme: &Theme, name: &str, kind: Option<DbKind>, x: f32, y: f32) -> f32 {
    let galley = ui.painter().layout_no_wrap(sag_core::format::one_line(name, 28), theme.ui_font(), theme.p.text_faint);
    let rect = Rect::from_min_size(pos2(x, y - 13.0), vec2(TAB_TEXT_X + galley.size().x + 10.0, 26.0));
    let t = ui.input(|i| i.time) as f32;
    ui.ctx().request_repaint_after(Duration::from_millis(33));
    let tint = theme::alpha(theme.p.text_muted, 0.45 + 0.55 * (0.5 + 0.5 * (t * 5.0).sin()));
    let p = ui.painter();
    tab_logo(p, rect.left(), y, kind, tint);
    p.galley(pos2(rect.left() + TAB_TEXT_X, y - galley.size().y / 2.0), galley, theme.p.text_faint);
    rect.right()
}

/// A group's name before its tabs, tinted with its colour; clicking folds its tabs away (showing how many).
fn group_label(
    ui: &mut Ui,
    theme: &Theme,
    name: &str,
    color: Color32,
    x: f32,
    y: f32,
    folded: Option<usize>,
) -> (f32, bool) {
    let font = theme.strong_font(theme.ui_size);
    let text = sag_core::format::one_line(name, 22);
    let galley = ui.painter().layout_no_wrap(text.clone(), font.clone(), color);
    let count = folded.map(|n| ui.painter().layout_no_wrap(n.to_string(), font, color));
    let width = 11.0 + galley.size().x + count.as_ref().map_or(0.0, |c| 6.0 + c.size().x) + 11.0;
    let rect = Rect::from_min_size(pos2(x, y - 13.0), vec2(width, 26.0));
    let resp = ui.interact(rect, ui.scope_id().with(("group-label", name)), Sense::click());
    widgets::a11y_selected(&resp, egui::Role::Button, true, folded.is_none(), name);
    let hovered = resp.hovered();
    let fill = theme::mix(theme.p.bg_titlebar, color, if hovered { 0.3 } else { 0.22 });
    let line = if hovered { color } else { theme::mix(theme.p.bg_titlebar, color, 0.6) };
    let ink = theme::mix(color, if theme.light { Color32::BLACK } else { Color32::WHITE }, 0.4);
    let p = ui.painter();
    p.rect(rect, 8.0, fill, egui::Stroke::new(1.0, line), egui::StrokeKind::Inside);
    p.galley_with_override_text_color(pos2(rect.left() + 11.0, y - galley.size().y / 2.0), galley.clone(), ink);
    if let Some(c) = count {
        let at = pos2(rect.left() + 11.0 + galley.size().x + 6.0, y - c.size().y / 2.0);
        p.galley_with_override_text_color(at, c, theme::alpha(ink, 0.7));
    }
    let resp = resp.on_hover_text(if folded.is_some() { "Show this group's tabs" } else { "Hide this group's tabs" });
    (rect.right(), resp.clicked())
}

/// A square button in the strip (new connection, settings).
fn strip_button(ui: &mut Ui, theme: &Theme, rect: Rect, icon: Icon, tooltip: &str, on: bool) -> egui::Response {
    let resp = ui.interact(rect, ui.scope_id().with(("strip-button", tooltip)), Sense::click());
    widgets::a11y(&resp, egui::Role::Button, true, tooltip);
    let p = ui.painter();
    if on {
        p.rect(rect, 8.0, theme.p.bg_elev, egui::Stroke::new(1.0, theme.p.border_strong), egui::StrokeKind::Inside);
    } else if resp.hovered() {
        p.rect_filled(rect, 8.0, theme.p.bg_hover);
    }
    let color = if on || resp.hovered() { theme.p.text } else { theme.p.text_muted };
    widgets::paint_icon(p, rect.shrink(6.0), icon, color);
    resp.on_hover_text(tooltip)
}

impl eframe::App for SagApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_settings(&ctx);
        self.poll_connecting(&ctx);
        self.poll_reconnecting(&ctx);
        self.shortcuts(&ctx);
        if self.question.is_none() {
            self.question = self.questions.try_recv().ok();
        }

        let strip_action =
            if self.settings.tabs_vertical { self.connection_rail(ui) } else { self.connection_strip(ui) };
        match strip_action {
            Some(StripAction::Activate(i)) => {
                self.active = i;
                self.show_connect = false;
            }
            Some(StripAction::Close(key)) => {
                if self
                    .sessions
                    .iter()
                    .find(|s| s.key == key)
                    .is_some_and(|s| s.is_busy() || s.tabs.iter().any(|t| t.has_unsaved()))
                {
                    self.confirm_disconnect = Some(key);
                } else {
                    self.disconnect(key);
                }
            }
            Some(StripAction::Reconnect(key)) => self.start_reconnect(&ctx, key),
            Some(StripAction::ShowConnect) => self.show_connect = true,
            Some(StripAction::Settings) => self.settings_open = true,
            None => {}
        }

        let mut event = None;
        let connecting_id = self.connecting.iter().find(|c| c.restore.is_none()).map(|c| c.id.clone());
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(self.theme.p.bg)).show(ui, |ui| {
            let mut env = UiEnv {
                theme: &self.theme,
                styles: &self.styles,
                settings: &self.settings,
                toasts: &mut self.toasts,
                library: &mut self.library,
            };
            if self.show_connect || self.sessions.is_empty() {
                let mut group_colors = self.settings.group_colors.clone();
                let mut collapsed = self.settings.collapsed_groups.clone();
                let base = ConnectBase {
                    known_hosts: self.store.known_hosts_path(),
                    verifier: self.verifier.clone(),
                    profiles: self.profiles.clone(),
                };
                let e = self.connect_screen.ui(
                    ui,
                    &mut env,
                    &mut self.store,
                    &mut self.connections,
                    &self.profiles,
                    &mut group_colors,
                    &mut collapsed,
                    &base,
                    connecting_id.as_deref(),
                );
                event = Some(Either::Connect(e));
                if group_colors != self.settings.group_colors || collapsed != self.settings.collapsed_groups {
                    self.settings.group_colors = group_colors;
                    self.settings.collapsed_groups = collapsed;
                }
            } else if let Some(s) = self.sessions.get_mut(self.active) {
                let mut w = self.settings.sidebar_width;
                let e = s.ui(ui, &mut env, &mut w);
                if (w - self.settings.sidebar_width).abs() > 0.5 {
                    self.settings.sidebar_width = w;
                }
                event = Some(Either::Session(s.key, e));
            }
        });
        match event {
            Some(Either::Connect(ConnectEvent::Connect(cfg))) => {
                if let Some(i) = self.sessions.iter().position(|s| s.config.id == cfg.id) {
                    // Already open: show it.
                    self.active = i;
                    self.show_connect = false;
                } else {
                    self.start_connect(&ctx, *cfg, None, true);
                }
            }
            Some(Either::Connect(ConnectEvent::ManageProfiles)) => {
                self.profiles_dialog = Some(ProfilesDialog::default())
            }
            Some(Either::Session(key, SessionEvent::Disconnect)) => {
                if self
                    .sessions
                    .iter()
                    .find(|s| s.key == key)
                    .is_some_and(|s| s.is_busy() || s.tabs.iter().any(|t| t.has_unsaved()))
                {
                    self.confirm_disconnect = Some(key);
                } else {
                    self.disconnect(key);
                }
            }
            Some(Either::Session(key, SessionEvent::Reconnect)) => self.start_reconnect(&ctx, key),
            Some(Either::Session(_, SessionEvent::NewQuery)) => {
                let limit = self.settings.default_limit;
                if let Some(s) = self.sessions.get_mut(self.active) {
                    s.new_query(None, String::new(), limit);
                }
            }
            _ => {}
        }

        // Dialogs.
        if self.settings_open {
            self.settings_open = dialogs::settings(&ctx, &self.theme, &mut self.settings, &self.store);
        }
        if let Some(d) = &mut self.profiles_dialog
            && !d.ui(&ctx, &self.theme, &mut self.profiles, &mut self.store, &mut self.toasts)
        {
            self.profiles_dialog = None;
        }
        if let Some(q) = &mut self.question
            && let Some(answer) = dialogs::host_key(&ctx, &self.theme, q)
        {
            q.answer(answer);
            self.question = None;
        }
        if let Some(key) = self.confirm_disconnect {
            let theme = &self.theme;
            let mut decision = None;
            let m = egui::Modal::new(egui::Id::unique("confirm-disconnect")).show(&ctx, |ui| {
                ui.set_width(400.0);
                widgets::heading(ui, theme, "Disconnect?");
                widgets::hint(ui, theme, "A query is still running or a tab has changes that were not applied.");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if widgets::button(ui, theme, None, "Disconnect", widgets::ButtonKind::Danger).clicked() {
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
                self.confirm_disconnect = None;
                if yes {
                    self.disconnect(key);
                }
            }
        }

        if self.library.take_dirty()
            && let Err(e) = self.store.save_library(self.library.items())
        {
            self.toasts.error("Couldn't save the query library", format!("{e:#}"));
        }
        self.toasts.show(&ctx, &self.theme);
        self.update_title(&ctx);
        self.save_workspace_if_changed(false);
        if !self.connecting.is_empty() || !self.reconnecting.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn on_exit(&mut self) {
        self.save_workspace_if_changed(true);
        self.store.save_settings(&self.settings);
        for s in &mut self.sessions {
            s.close();
        }
        // Give drivers a moment to say goodbye to their servers.
        std::thread::sleep(Duration::from_millis(150));
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.theme.p.bg.to_normalized_gamma_f32()
    }
}

enum Either {
    Connect(ConnectEvent),
    Session(u64, SessionEvent),
}
