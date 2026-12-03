//! The connect screen: saved connections (grouped, coloured), a chooser for the kind of a new connection,
//! and the form for each kind, with SSH and TLS settings.

use std::path::PathBuf;
use std::sync::Arc;

use egui::{Align, Color32, Layout, Rect, RichText, Sense, Ui, pos2, vec2};
use sag_connect::Opened;
use sag_core::config::{SshAuth, SslMode, opt};
use sag_core::kind::Endpoint;
use sag_core::{ConnectionConfig, DbKind, ServerInfo, SshProfile};

use crate::results::child;
use crate::session::UiEnv;
use crate::store::{self, Store};
use crate::task::{self, Task};
use crate::theme::{self, GROUP_COLORS, Theme};
use crate::widgets::{self, ButtonKind, Icon};

/// What connecting needs besides the connection: SSH trust and profiles.
#[derive(Clone)]
pub struct ConnectBase {
    pub known_hosts: PathBuf,
    pub verifier: Arc<dyn sag_connect::sag_ssh::HostKeyVerifier>,
    pub profiles: Vec<SshProfile>,
}

/// Connects in the background, reading saved secrets from the keychain first.
pub fn open(
    ctx: &egui::Context,
    config: ConnectionConfig,
    base: ConnectBase,
    store: &Store,
) -> Task<(ConnectionConfig, Opened)> {
    Task::spawn(ctx, open_future(config, base, store))
}

/// The work of [`open`], as a future.
pub fn open_future(
    config: ConnectionConfig,
    base: ConnectBase,
    store: &Store,
) -> impl std::future::Future<Output = anyhow::Result<(ConnectionConfig, Opened)>> + Send + 'static {
    let saved = saved_fields(store, &config.id);
    let profile_saved: Vec<(String, Vec<&'static str>)> =
        base.profiles.iter().map(|p| (p.id.clone(), saved_fields(store, &p.id))).collect();
    async move {
        let profiles = base.profiles.clone();
        let (config, profiles) = tokio::task::spawn_blocking(move || {
            let mut config = config;
            store::fill_secrets(&config.id, &mut config.secrets, &saved);
            let mut profiles = profiles;
            for p in &mut profiles {
                if config.ssh_profile_id.as_deref() != Some(p.id.as_str()) {
                    continue;
                }
                let fields =
                    profile_saved.iter().find(|(id, _)| *id == p.id).map(|(_, f)| f.clone()).unwrap_or_default();
                if p.password.is_none() && fields.contains(&"ssh_password") {
                    p.password = Store::read_secret(&p.id, "ssh_password");
                }
                if p.passphrase.is_none() && fields.contains(&"ssh_passphrase") {
                    p.passphrase = Store::read_secret(&p.id, "ssh_passphrase");
                }
            }
            (config, profiles)
        })
        .await?;
        let env = sag_connect::Env { known_hosts: base.known_hosts, verifier: base.verifier, ssh_profiles: profiles };
        let opened = sag_connect::connect(&config, &env).await?;
        Ok((config, opened))
    }
}

fn saved_fields(store: &Store, owner: &str) -> Vec<&'static str> {
    store::SECRET_FIELDS.iter().copied().filter(|f| store.has_secret(owner, f)).collect()
}

pub enum ConnectEvent {
    None,
    Connect(Box<ConnectionConfig>),
    ManageProfiles,
}

struct Draft {
    config: ConnectionConfig,
    is_new: bool,
}

#[derive(Default)]
pub struct ConnectScreen {
    search: String,
    draft: Option<Draft>,
    choosing_kind: bool,
    test_task: Option<Task<ServerInfo>>,
    test_result: Option<Result<String, String>>,
    confirm_delete: Option<String>,
    browse_task: Option<Task<Option<(BrowseField, PathBuf)>>>,
    group_input: String,
}

#[derive(Debug, Clone, Copy)]
enum BrowseField {
    Path,
    CaCert,
    ClientCert,
    ClientKey,
    SshKey,
    PrivateKey,
}

impl ConnectScreen {
    pub fn new_connection(&mut self) {
        self.draft = None;
        self.choosing_kind = true;
        self.test_result = None;
    }

    pub fn edit(&mut self, c: &ConnectionConfig) {
        self.draft = Some(Draft { config: c.clone(), is_new: false });
        self.group_input = c.group.clone().unwrap_or_default();
        self.choosing_kind = false;
        self.test_result = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        env: &mut UiEnv<'_>,
        store: &mut Store,
        connections: &mut Vec<ConnectionConfig>,
        profiles: &[SshProfile],
        group_colors: &mut std::collections::BTreeMap<String, String>,
        collapsed: &mut std::collections::BTreeSet<String>,
        base: &ConnectBase,
        connecting: Option<&str>,
    ) -> ConnectEvent {
        let theme = env.theme;
        let mut event = ConnectEvent::None;
        let ctx = ui.ctx().clone();
        self.poll(env);
        if connections.is_empty() && self.draft.is_none() {
            self.choosing_kind = true;
        }

        let full = ui.available_rect_before_wrap();
        let list_w = 300.0f32.min(full.width() * 0.4);
        let list_rect = Rect::from_min_max(full.min, pos2(full.left() + list_w, full.bottom()));
        let form_rect = Rect::from_min_max(pos2(list_rect.right(), full.top()), full.max);
        ui.painter().rect_filled(list_rect, 0.0, theme.p.bg_panel);
        ui.painter().vline(list_rect.right() - 0.5, list_rect.y_range(), egui::Stroke::new(1.0, theme.p.border));

        // Saved connections.
        child(ui, list_rect.shrink2(vec2(10.0, 12.0)), |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Connections").font(theme.strong_font(theme.ui_size + 2.0)).color(theme.p.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::icon_button(ui, theme, Icon::Plus, "New connection").clicked() {
                        self.new_connection();
                    }
                });
            });
            ui.add_space(8.0);
            if connections.len() > 6 {
                widgets::text_input(ui, theme, &mut self.search, "Search", ui.available_width(), false);
                ui.add_space(6.0);
            }
            let q = self.search.trim().to_lowercase();
            let mut groups: Vec<Option<String>> =
                connections.iter().map(|c| c.group.clone().filter(|g| !g.trim().is_empty())).collect();
            groups.sort();
            groups.dedup();
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for g in &groups {
                    let members: Vec<usize> = connections
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.group.clone().filter(|x| !x.trim().is_empty()) == *g)
                        .filter(|(_, c)| {
                            q.is_empty() || c.name.to_lowercase().contains(&q) || c.target().to_lowercase().contains(&q)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    if members.is_empty() {
                        continue;
                    }
                    let mut open = true;
                    if let Some(name) = g {
                        let color = group_color(group_colors, name);
                        open = !collapsed.contains(name);
                        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
                        widgets::a11y_selected(&resp, egui::Role::Button, true, open, name);
                        let p = ui.painter();
                        widgets::paint_icon(
                            p,
                            Rect::from_center_size(pos2(rect.left() + 8.0, rect.center().y), vec2(11.0, 11.0)),
                            if open { Icon::ChevronDown } else { Icon::ChevronRight },
                            theme.p.text_faint,
                        );
                        p.circle_filled(pos2(rect.left() + 22.0, rect.center().y), 4.5, color);
                        p.text(
                            pos2(rect.left() + 32.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            name,
                            theme.strong_font(theme.ui_size - 1.0),
                            theme.p.text_muted,
                        );
                        p.text(
                            pos2(rect.right() - 6.0, rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            members.len().to_string(),
                            theme.small_font(),
                            theme.p.text_dim,
                        );
                        if resp.clicked() {
                            if open {
                                collapsed.insert(name.clone());
                            } else {
                                collapsed.remove(name);
                            }
                        }
                        resp.context_menu(|ui| {
                            ui.label(RichText::new("Group colour").font(theme.small_font()).color(theme.p.text_faint));
                            ui.horizontal(|ui| {
                                for c in GROUP_COLORS {
                                    let (r, s) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                                    ui.painter().circle_filled(r.center(), 8.0, c);
                                    if s.clicked() {
                                        group_colors.insert(name.clone(), theme::to_hex(c));
                                        ui.close();
                                    }
                                }
                            });
                        });
                    }
                    if !open && q.is_empty() {
                        continue;
                    }
                    for i in members {
                        let c = &connections[i];
                        let selected = self.draft.as_ref().is_some_and(|d| d.config.id == c.id && !d.is_new);
                        let busy = connecting == Some(c.id.as_str());
                        let resp = connection_row(
                            ui,
                            theme,
                            c,
                            selected,
                            busy,
                            g.as_ref().map(|n| group_color(group_colors, n)),
                        );
                        if resp.double_clicked() {
                            event = ConnectEvent::Connect(Box::new(c.clone()));
                        } else if resp.clicked() {
                            let c = c.clone();
                            self.edit(&c);
                        }
                        let id = c.id.clone();
                        let cc = c.clone();
                        resp.context_menu(|ui| {
                            if ui.button("Connect").clicked() {
                                event = ConnectEvent::Connect(Box::new(cc.clone()));
                                ui.close();
                            }
                            if ui.button("Edit").clicked() {
                                self.edit(&cc);
                                ui.close();
                            }
                            if ui.button("Duplicate").clicked() {
                                let mut d = cc.clone();
                                d.id = uuid::Uuid::new_v4().to_string();
                                d.name = format!("{} copy", cc.name);
                                d.created_at = now_ms();
                                d.last_used_at = None;
                                self.draft = Some(Draft { config: d, is_new: true });
                                self.choosing_kind = false;
                                ui.close();
                            }
                            ui.separator();
                            if ui.button(RichText::new("Delete").color(theme::DANGER)).clicked() {
                                self.confirm_delete = Some(id.clone());
                                ui.close();
                            }
                        });
                    }
                    ui.add_space(6.0);
                }
                if connections.is_empty() {
                    widgets::hint(ui, theme, "No saved connections yet.");
                }
            });
        });

        // Form or kind chooser.
        child(ui, form_rect, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt("connect-form").show(ui, |ui| {
                let w = (form_rect.width() - 80.0).clamp(320.0, 640.0);
                let pad = ((form_rect.width() - w) / 2.0).max(16.0);
                ui.add_space(28.0);
                ui.horizontal(|ui| {
                    ui.add_space(pad);
                    ui.vertical(|ui| {
                        ui.set_width(w);
                        if self.choosing_kind || self.draft.is_none() {
                            if let Some(kind) = kind_chooser(ui, theme, w) {
                                let mut c = ConnectionConfig::new(kind);
                                c.created_at = now_ms();
                                self.draft = Some(Draft { config: c, is_new: true });
                                self.group_input.clear();
                                self.choosing_kind = false;
                                self.test_result = None;
                            }
                        } else {
                            if let Some(e) = self.form(ui, env, store, connections, profiles, base, &ctx, connecting) {
                                event = e;
                            }
                        }
                    });
                });
                ui.add_space(40.0);
            });
        });

        // Delete confirmation.
        if let Some(id) = self.confirm_delete.clone() {
            let name = connections.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default();
            let mut decision = None;
            let m = egui::Modal::new(egui::Id::unique("confirm-delete-conn")).show(&ctx, |ui| {
                ui.set_width(380.0);
                widgets::heading(ui, theme, &format!("Delete \u{201c}{name}\u{201d}?"));
                widgets::hint(ui, theme, "The connection and its saved passwords are removed. This can't be undone.");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if widgets::button(ui, theme, None, "Delete", ButtonKind::Danger).clicked() {
                        decision = Some(true);
                    }
                    if widgets::button(ui, theme, None, "Cancel", ButtonKind::Ghost).clicked() {
                        decision = Some(false);
                    }
                });
            });
            if m.should_close() {
                decision = Some(false);
            }
            if let Some(yes) = decision {
                self.confirm_delete = None;
                if yes {
                    connections.retain(|c| c.id != id);
                    store.remove_secrets(&id);
                    if let Err(e) = store.save_connections(connections) {
                        env.toasts.error("Couldn't save connections", format!("{e:#}"));
                    }
                    if self.draft.as_ref().is_some_and(|d| d.config.id == id) {
                        self.draft = None;
                    }
                }
            }
        }
        ui.allocate_rect(full, Sense::hover());
        event
    }

    fn poll(&mut self, env: &mut UiEnv<'_>) {
        if let Some(r) = task::take(&mut self.test_task) {
            self.test_result = Some(match r {
                Ok(info) => Ok(if info.label.is_empty() { info.version } else { info.label }),
                Err(e) => Err(sag_core::error::error_message(&e)),
            });
        }
        if let Some(r) = task::take(&mut self.browse_task) {
            match r {
                Ok(Some((field, path))) => {
                    if let Some(d) = &mut self.draft {
                        let p = path.display().to_string();
                        let c = &mut d.config;
                        match field {
                            BrowseField::Path => {
                                if c.name.trim().is_empty() {
                                    c.name =
                                        path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                                }
                                c.path = p;
                            }
                            BrowseField::CaCert => c.tls.ca_cert = p,
                            BrowseField::ClientCert => c.tls.client_cert = p,
                            BrowseField::ClientKey => c.tls.client_key = p,
                            BrowseField::SshKey => c.ssh.key_path = p,
                            BrowseField::PrivateKey => c.set_option(opt::PRIVATE_KEY_PATH, p),
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => env.toasts.error("Couldn't open the file dialog", format!("{e:#}")),
            }
        }
    }

    fn browse(&mut self, ctx: &egui::Context, field: BrowseField, save: bool) {
        self.browse_task = Some(Task::spawn(ctx, async move {
            let d = rfd::AsyncFileDialog::new();
            let h = if save { d.set_title("New database file").save_file().await } else { d.pick_file().await };
            Ok(h.map(|h| (field, h.path().to_path_buf())))
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn form(
        &mut self,
        ui: &mut Ui,
        env: &mut UiEnv<'_>,
        store: &mut Store,
        connections: &mut Vec<ConnectionConfig>,
        profiles: &[SshProfile],
        base: &ConnectBase,
        ctx: &egui::Context,
        connecting: Option<&str>,
    ) -> Option<ConnectEvent> {
        let theme = env.theme;
        let mut event = None;
        let mut browse: Option<(BrowseField, bool)> = None;
        let Some(draft) = &mut self.draft else { return None };
        let kind = draft.config.kind;

        ui.horizontal(|ui| {
            widgets::kind_badge(ui, kind, 34.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                let title =
                    if draft.is_new { format!("New {} connection", kind.label()) } else { draft.config.name.clone() };
                ui.label(RichText::new(title).font(theme.strong_font(theme.ui_size + 5.0)).color(theme.p.text));
                ui.label(RichText::new(kind.blurb()).font(theme.small_font()).color(theme.p.text_faint));
            });
        });
        ui.add_space(4.0);
        if draft.is_new && ui.link(RichText::new("Choose another kind").font(theme.small_font())).clicked() {
            self.choosing_kind = true;
            return None;
        }
        ui.add_space(10.0);

        let c = &mut draft.config;
        let fw = ui.available_width() - 150.0;
        let form = |ui: &mut Ui, id: &str, f: &mut dyn FnMut(&mut Ui)| {
            egui::Grid::new(id).num_columns(2).spacing(vec2(14.0, 9.0)).min_col_width(120.0).show(ui, |ui| f(ui));
        };
        let label = |ui: &mut Ui, t: &str| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(t).color(theme.p.text_muted));
            });
        };

        widgets::heading(ui, theme, "General");
        let mut group = self.group_input.clone();
        form(ui, "general", &mut |ui| {
            label(ui, "Name");
            let hint = c.target();
            widgets::text_input(ui, theme, &mut c.name, &hint, fw, false);
            ui.end_row();
            label(ui, "Group");
            ui.horizontal(|ui| {
                widgets::text_input(ui, theme, &mut group, "None", fw - 34.0, false);
                let existing: Vec<String> = {
                    let mut v: Vec<String> =
                        connections.iter().filter_map(|x| x.group.clone()).filter(|g| !g.is_empty()).collect();
                    v.sort();
                    v.dedup();
                    v
                };
                if !existing.is_empty() {
                    ui.menu_button("▾", |ui| {
                        for g in existing {
                            if ui.button(&g).clicked() {
                                group = g.clone();
                                ui.close();
                            }
                        }
                    });
                }
            });
            ui.end_row();
        });
        self.group_input = group;
        let cid = c.id.clone();
        let saved = |field: &str| store.has_secret(&cid, field);

        match kind.endpoint() {
            Endpoint::Network => {
                widgets::heading(ui, theme, "Server");
                let mongo_url = kind == DbKind::MongoDb && !c.url.trim().is_empty();
                form(ui, "server", &mut |ui| {
                    if kind == DbKind::MongoDb {
                        label(ui, "Connection string");
                        widgets::text_input(
                            ui,
                            theme,
                            &mut c.url,
                            "mongodb+srv://… (optional; overrides the fields below)",
                            fw,
                            true,
                        );
                        ui.end_row();
                    }
                    if !mongo_url {
                        label(ui, "Host");
                        ui.horizontal(|ui| {
                            widgets::text_input(ui, theme, &mut c.host, "localhost", fw - 90.0, false);
                            let mut port = if c.port == 0 { String::new() } else { c.port.to_string() };
                            if widgets::text_input(ui, theme, &mut port, &kind.default_port().to_string(), 80.0, false)
                                .changed()
                            {
                                c.port = port.trim().parse().unwrap_or(0);
                            }
                        });
                        ui.end_row();
                        if kind == DbKind::SqlServer {
                            label(ui, "Instance");
                            let mut v = c.option(opt::INSTANCE).to_string();
                            if widgets::text_input(ui, theme, &mut v, "Default instance", fw, false).changed() {
                                c.set_option(opt::INSTANCE, v);
                            }
                            ui.end_row();
                        }
                    }
                    label(ui, if kind == DbKind::Redis { "User (ACL)" } else { "User" });
                    widgets::text_input(
                        ui,
                        theme,
                        &mut c.user,
                        if kind == DbKind::Redis { "default" } else { kind.default_user() },
                        fw,
                        false,
                    );
                    ui.end_row();
                    label(ui, "Password");
                    secret_input(ui, theme, &mut c.secrets.password, saved("password"), fw);
                    ui.end_row();
                    label(
                        ui,
                        match kind {
                            DbKind::Redis => "Database index",
                            DbKind::MongoDb => "Default database",
                            _ => "Database",
                        },
                    );
                    let hint = match kind {
                        DbKind::Postgres => "postgres",
                        DbKind::CockroachDb => "defaultdb",
                        DbKind::Redis => "0",
                        DbKind::ClickHouse => "default",
                        DbKind::SqlServer => "master",
                        _ => "optional",
                    };
                    widgets::text_input(ui, theme, &mut c.database, hint, fw, false);
                    ui.end_row();
                    if kind == DbKind::MongoDb && !mongo_url {
                        label(ui, "DNS seed list");
                        let mut srv = c.option_bool(opt::SRV);
                        if ui.checkbox(&mut srv, "mongodb+srv (Atlas)").changed() {
                            c.set_option(opt::SRV, if srv { "true" } else { "" });
                        }
                        ui.end_row();
                        label(ui, "Auth database");
                        let mut v = c.option(opt::AUTH_SOURCE).to_string();
                        if widgets::text_input(ui, theme, &mut v, "admin", fw, false).changed() {
                            c.set_option(opt::AUTH_SOURCE, v);
                        }
                        ui.end_row();
                        label(ui, "Replica set");
                        let mut v = c.option(opt::REPLICA_SET).to_string();
                        if widgets::text_input(ui, theme, &mut v, "optional", fw, false).changed() {
                            c.set_option(opt::REPLICA_SET, v);
                        }
                        ui.end_row();
                    }
                });
                if mongo_url {
                    widgets::hint(
                        ui,
                        theme,
                        "A password in the connection string is moved to the keychain when you save.",
                    );
                }
                if kind.supports_tls() {
                    widgets::heading(ui, theme, "Encryption");
                    form(ui, "tls", &mut |ui| {
                        label(ui, "TLS");
                        egui::ComboBox::from_id_salt("tls-mode")
                            .selected_text(c.tls.mode.label())
                            .width(180.0)
                            .show_ui(ui, |ui| {
                                for m in SslMode::ALL {
                                    ui.selectable_value(&mut c.tls.mode, m, m.label()).on_hover_text(m.hint());
                                }
                            });
                        ui.end_row();
                        if c.tls.mode.enabled() {
                            label(ui, "");
                            widgets::hint(ui, theme, c.tls.mode.hint());
                            ui.end_row();
                            if kind == DbKind::SqlServer {
                                label(ui, "");
                                let mut trust = c.option_bool(opt::TRUST_CERT);
                                if ui.checkbox(&mut trust, "Trust the server certificate").changed() {
                                    c.set_option(opt::TRUST_CERT, if trust { "true" } else { "" });
                                }
                                ui.end_row();
                            }
                            for (lbl, field, val) in [
                                ("CA certificate", BrowseField::CaCert, &mut c.tls.ca_cert),
                                ("Client certificate", BrowseField::ClientCert, &mut c.tls.client_cert),
                                ("Client key", BrowseField::ClientKey, &mut c.tls.client_key),
                            ] {
                                label(ui, lbl);
                                ui.horizontal(|ui| {
                                    widgets::text_input(ui, theme, val, "optional", fw - 80.0, true);
                                    if widgets::button(ui, theme, Some(Icon::Folder), "", ButtonKind::Normal)
                                        .on_hover_text("Choose file")
                                        .clicked()
                                    {
                                        browse = Some((field, false));
                                    }
                                });
                                ui.end_row();
                            }
                        }
                    });
                }
            }
            Endpoint::File => {
                widgets::heading(ui, theme, "Database file");
                form(ui, "file", &mut |ui| {
                    if kind == DbKind::Sqlite {
                        label(ui, "Location");
                        widgets::segmented(
                            ui,
                            theme,
                            &mut c.tunnel,
                            &[(false, "This computer"), (true, "Remote host (SSH)")],
                        );
                        ui.end_row();
                    }
                    label(ui, "Path");
                    ui.horizontal(|ui| {
                        let hint = if c.tunnel {
                            "~/data/app.db (on the SSH host)"
                        } else if kind == DbKind::DuckDb {
                            "Empty for an in-memory database"
                        } else {
                            "/path/to/database.db"
                        };
                        widgets::text_input(
                            ui,
                            theme,
                            &mut c.path,
                            hint,
                            fw - if c.tunnel { 0.0 } else { 150.0 },
                            true,
                        );
                        if !c.tunnel {
                            if widgets::button(ui, theme, Some(Icon::Folder), "Open…", ButtonKind::Normal).clicked() {
                                browse = Some((BrowseField::Path, false));
                            }
                            if widgets::button(ui, theme, Some(Icon::Plus), "New…", ButtonKind::Ghost)
                                .on_hover_text("Create a new database file")
                                .clicked()
                            {
                                browse = Some((BrowseField::Path, true));
                                c.set_option(opt::CREATE, "true");
                            }
                        }
                    });
                    ui.end_row();
                    label(ui, "");
                    let mut create = c.option_bool(opt::CREATE);
                    if ui.checkbox(&mut create, "Create the file if it doesn't exist").changed() {
                        c.set_option(opt::CREATE, if create { "true" } else { "" });
                    }
                    ui.end_row();
                    if kind == DbKind::Sqlite {
                        label(ui, "");
                        let mut fk = c.option_bool(opt::FOREIGN_KEYS);
                        if ui.checkbox(&mut fk, "Enforce foreign keys").changed() {
                            c.set_option(opt::FOREIGN_KEYS, if fk { "true" } else { "" });
                        }
                        ui.end_row();
                    }
                });
            }
            Endpoint::Url => {
                widgets::heading(ui, theme, "Database");
                form(ui, "url", &mut |ui| {
                    label(ui, "URL");
                    widgets::text_input(ui, theme, &mut c.url, "libsql://my-db-org.turso.io", fw, true);
                    ui.end_row();
                    label(ui, "Auth token");
                    secret_input(ui, theme, &mut c.secrets.token, saved("token"), fw);
                    ui.end_row();
                });
            }
            Endpoint::Account => {
                widgets::heading(ui, theme, "Account");
                form(ui, "account", &mut |ui| {
                    label(ui, "Account");
                    let mut v = c.option(opt::ACCOUNT).to_string();
                    if widgets::text_input(ui, theme, &mut v, "myorg-myaccount", fw, false).changed() {
                        c.set_option(opt::ACCOUNT, v.trim());
                    }
                    ui.end_row();
                    label(ui, "User");
                    widgets::text_input(ui, theme, &mut c.user, "", fw, false);
                    ui.end_row();
                    label(ui, "Authentication");
                    let mut auth = if c.option(opt::AUTH) == "keypair" { 1 } else { 0 };
                    if widgets::segmented(ui, theme, &mut auth, &[(0, "Access token"), (1, "Key pair")]) {
                        c.set_option(opt::AUTH, if auth == 1 { "keypair" } else { "pat" });
                    }
                    ui.end_row();
                    if auth == 0 {
                        label(ui, "Token");
                        secret_input(ui, theme, &mut c.secrets.token, saved("token"), fw);
                        ui.end_row();
                    } else {
                        label(ui, "Private key");
                        ui.horizontal(|ui| {
                            let mut v = c.option(opt::PRIVATE_KEY_PATH).to_string();
                            if widgets::text_input(ui, theme, &mut v, "rsa_key.p8", fw - 80.0, true).changed() {
                                c.set_option(opt::PRIVATE_KEY_PATH, v);
                            }
                            if widgets::button(ui, theme, Some(Icon::Folder), "", ButtonKind::Normal).clicked() {
                                browse = Some((BrowseField::PrivateKey, false));
                            }
                        });
                        ui.end_row();
                        label(ui, "Key passphrase");
                        secret_input(ui, theme, &mut c.secrets.key_passphrase, saved("key_passphrase"), fw);
                        ui.end_row();
                    }
                    for (lbl, key, hint) in [("Warehouse", opt::WAREHOUSE, "optional"), ("Role", opt::ROLE, "optional")]
                    {
                        label(ui, lbl);
                        let mut v = c.option(key).to_string();
                        if widgets::text_input(ui, theme, &mut v, hint, fw, false).changed() {
                            c.set_option(key, v);
                        }
                        ui.end_row();
                    }
                    label(ui, "Database");
                    widgets::text_input(ui, theme, &mut c.database, "optional", fw, false);
                    ui.end_row();
                    label(ui, "Schema");
                    let mut v = c.option(opt::SCHEMA).to_string();
                    if widgets::text_input(ui, theme, &mut v, "optional", fw, false).changed() {
                        c.set_option(opt::SCHEMA, v);
                    }
                    ui.end_row();
                });
            }
            Endpoint::ConnectionString => {
                widgets::heading(ui, theme, "Data source");
                form(ui, "odbc", &mut |ui| {
                    label(ui, "DSN or connection string");
                    ui.add(
                        egui::TextEdit::multiline(&mut c.url)
                            .hint_text("DSN=warehouse  or  Driver={PostgreSQL Unicode};Server=…;Database=…")
                            .font(egui::FontId::monospace(theme.code_size))
                            .desired_width(fw)
                            .desired_rows(3),
                    );
                    ui.end_row();
                    label(ui, "User");
                    widgets::text_input(ui, theme, &mut c.user, "optional", fw, false);
                    ui.end_row();
                    label(ui, "Password");
                    secret_input(ui, theme, &mut c.secrets.password, saved("password"), fw);
                    ui.end_row();
                });
                widgets::hint(ui, theme, "A PWD= in the connection string is moved to the keychain when you save.");
            }
        }

        // SSH.
        // SQLite chooses "Remote host (SSH)" under Database file; the SSH fields only show then.
        let ssh_capable = kind.supports_tunnel() || (kind == DbKind::Sqlite && c.tunnel);
        if ssh_capable {
            widgets::heading(ui, theme, "SSH");
            form(ui, "ssh", &mut |ui| {
                if kind != DbKind::Sqlite {
                    label(ui, "");
                    ui.checkbox(&mut c.tunnel, "Connect through an SSH tunnel");
                    ui.end_row();
                }
                if !c.tunnel {
                    return;
                }
                label(ui, "Profile");
                ui.horizontal(|ui| {
                    let current = c
                        .ssh_profile_id
                        .as_ref()
                        .and_then(|id| profiles.iter().find(|p| p.id == *id))
                        .map(|p| p.name.clone());
                    egui::ComboBox::from_id_salt("ssh-profile")
                        .selected_text(current.unwrap_or_else(|| "None (enter below)".into()))
                        .width(fw - 100.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut c.ssh_profile_id, None, "None (enter below)");
                            for p in profiles {
                                ui.selectable_value(
                                    &mut c.ssh_profile_id,
                                    Some(p.id.clone()),
                                    format!("{} · {}", p.name, p.ssh.target()),
                                );
                            }
                        });
                    if widgets::button(ui, theme, None, "Manage…", ButtonKind::Ghost).clicked() {
                        event = Some(ConnectEvent::ManageProfiles);
                    }
                });
                ui.end_row();
                if c.ssh_profile_id.is_some() {
                    return;
                }
                label(ui, "Host");
                ui.horizontal(|ui| {
                    widgets::text_input(ui, theme, &mut c.ssh.host, "bastion.example.com", fw - 90.0, false);
                    let mut port = c.ssh.port.to_string();
                    if widgets::text_input(ui, theme, &mut port, "22", 80.0, false).changed() {
                        c.ssh.port = port.trim().parse().unwrap_or(22);
                    }
                });
                ui.end_row();
                label(ui, "User");
                widgets::text_input(ui, theme, &mut c.ssh.user, "", fw, false);
                ui.end_row();
                label(ui, "Authentication");
                widgets::segmented(
                    ui,
                    theme,
                    &mut c.ssh.auth,
                    &[(SshAuth::Password, "Password"), (SshAuth::Key, "Private key"), (SshAuth::Agent, "Agent")],
                );
                ui.end_row();
                match c.ssh.auth {
                    SshAuth::Password => {
                        label(ui, "SSH password");
                        secret_input(ui, theme, &mut c.secrets.ssh_password, saved("ssh_password"), fw);
                        ui.end_row();
                    }
                    SshAuth::Key => {
                        label(ui, "Key file");
                        ui.horizontal(|ui| {
                            widgets::text_input(
                                ui,
                                theme,
                                &mut c.ssh.key_path,
                                "~/.ssh/id_ed25519 (default keys if empty)",
                                fw - 80.0,
                                true,
                            );
                            if widgets::button(ui, theme, Some(Icon::Folder), "", ButtonKind::Normal).clicked() {
                                browse = Some((BrowseField::SshKey, false));
                            }
                        });
                        ui.end_row();
                        label(ui, "Passphrase");
                        secret_input(ui, theme, &mut c.secrets.ssh_passphrase, saved("ssh_passphrase"), fw);
                        ui.end_row();
                    }
                    SshAuth::Agent => {
                        label(ui, "");
                        widgets::hint(ui, theme, "Keys come from the running SSH agent.");
                        ui.end_row();
                    }
                }
            });
        }

        widgets::heading(ui, theme, "Options");
        form(ui, "options", &mut |ui| {
            label(ui, "");
            ui.checkbox(&mut c.read_only, "Read-only").on_hover_text("Refuse writes where the database supports it");
            ui.end_row();
            // A local file database has nothing to keep in the keychain.
            let has_secrets = !matches!(kind, DbKind::Sqlite | DbKind::DuckDb) || c.tunnel;
            if has_secrets {
                label(ui, "");
                ui.checkbox(&mut c.save_secrets, "Save passwords in the system keychain");
                ui.end_row();
            }
        });

        // Actions.
        ui.add_space(18.0);
        let testing = self.test_task.as_ref().is_some_and(|t| t.is_running());
        let is_connecting = connecting == Some(c.id.as_str());
        let mut save = false;
        let mut connect = false;
        ui.horizontal(|ui| {
            if widgets::button_enabled(
                ui,
                theme,
                Some(Icon::ArrowRight),
                if is_connecting { "Connecting…" } else { "Connect" },
                ButtonKind::Primary,
                connecting.is_none(),
            )
            .clicked()
            {
                save = true;
                connect = true;
            }
            if widgets::button_enabled(
                ui,
                theme,
                None,
                if testing { "Testing…" } else { "Test" },
                ButtonKind::Normal,
                !testing,
            )
            .clicked()
            {
                let mut cfg = c.clone();
                normalize(&mut cfg, &self.group_input);
                self.test_result = None;
                let fut = open_future(cfg, base.clone(), store);
                self.test_task = Some(Task::spawn(ctx, async move {
                    let (_, opened) = fut.await?;
                    let info = opened.driver.info();
                    opened.driver.close().await;
                    Ok(info)
                }));
            }
            if widgets::button(ui, theme, Some(Icon::Check), "Save", ButtonKind::Ghost).clicked() {
                save = true;
            }
            if testing || is_connecting {
                widgets::spinner(ui, theme, 16.0);
            }
        });
        if let Some(r) = &self.test_result {
            ui.add_space(8.0);
            match r {
                Ok(v) => {
                    ui.horizontal(|ui| {
                        widgets::icon(ui, Icon::Check, 14.0, theme::OK);
                        ui.label(RichText::new(format!("Connected · {v}")).color(theme::OK));
                    });
                }
                Err(e) => {
                    ui.add(egui::Label::new(RichText::new(e).color(theme::DANGER)).wrap().selectable(true));
                }
            }
        }

        if let Some((field, save_dialog)) = browse {
            self.browse(ctx, field, save_dialog);
        }
        if save {
            let draft = self.draft.as_mut().unwrap();
            normalize(&mut draft.config, &self.group_input);
            let cfg = draft.config.clone();
            if let Err(e) = persist(store, connections, &cfg) {
                env.toasts.error("Couldn't save the connection", format!("{e:#}"));
            } else {
                draft.is_new = false;
                if !connect {
                    env.toasts.success("Saved", None);
                }
            }
            if connect {
                event = Some(ConnectEvent::Connect(Box::new(cfg)));
            }
        }
        event
    }
}

/// Moves passwords out of URLs and connection strings (into the in-memory secrets) and tidies the fields.
fn normalize(c: &mut ConnectionConfig, group: &str) {
    c.group = Some(group.trim().to_string()).filter(|g| !g.is_empty());
    c.name = c.name.trim().to_string();
    if c.name.is_empty() {
        c.name = c.target();
    }
    c.host = c.host.trim().to_string();
    if c.kind == DbKind::MongoDb
        && !c.url.trim().is_empty()
        && let Some((url, pw)) = strip_url_password(c.url.trim())
    {
        c.url = url;
        if c.secrets.password.as_deref().is_none_or(str::is_empty) {
            c.secrets.password = Some(pw);
        }
    }
    if c.kind == DbKind::Odbc {
        let (cs, pw) = strip_conn_string_password(&c.url);
        c.url = cs;
        if let Some(pw) = pw
            && c.secrets.password.as_deref().is_none_or(str::is_empty)
        {
            c.secrets.password = Some(pw);
        }
    }
}

/// `scheme://user:pass@host` → (`scheme://user@host`, pass).
pub fn strip_url_password(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let at = rest.find('@')?;
    let slash = rest.find('/').unwrap_or(rest.len());
    if at > slash {
        return None;
    }
    let userinfo = &rest[..at];
    let (user, pass) = userinfo.split_once(':')?;
    let pass = percent_decode(pass);
    Some((format!("{scheme}://{user}@{}", &rest[at + 1..]), pass))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Removes `PWD=…` / `Password=…` from an ODBC connection string (braced values may contain `;`).
pub fn strip_conn_string_password(cs: &str) -> (String, Option<String>) {
    let mut parts = Vec::new();
    let mut password = None;
    let mut rest = cs.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else {
            parts.push(rest.to_string());
            break;
        };
        let key = rest[..eq].trim();
        let after = &rest[eq + 1..];
        let (value, next) = if after.trim_start().starts_with('{') {
            // A braced value ends at the first `}` that is not doubled (`}}` is an escaped brace).
            let start = after.find('{').unwrap();
            let bytes = after.as_bytes();
            let mut i = start + 1;
            let mut end = None;
            while i < bytes.len() {
                if bytes[i] == b'}' {
                    if bytes.get(i + 1) == Some(&b'}') {
                        i += 2;
                        continue;
                    }
                    end = Some(i);
                    break;
                }
                i += 1;
            }
            match end {
                Some(end) => {
                    let v = &after[..end + 1];
                    let n = after[end + 1..].trim_start().trim_start_matches(';');
                    (v, n)
                }
                None => (after, ""),
            }
        } else {
            match after.find(';') {
                Some(i) => (&after[..i], &after[i + 1..]),
                None => (after, ""),
            }
        };
        if key.eq_ignore_ascii_case("pwd") || key.eq_ignore_ascii_case("password") {
            let v = value.trim();
            let v = v.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(v);
            password = Some(v.replace("}}", "}"));
        } else if !key.is_empty() {
            parts.push(format!("{key}={value}"));
        }
        rest = next.trim_start();
    }
    (parts.join(";"), password)
}

/// Saves the connection, and its secrets to the keychain (or removes them).
fn persist(store: &mut Store, connections: &mut Vec<ConnectionConfig>, cfg: &ConnectionConfig) -> anyhow::Result<()> {
    match connections.iter_mut().find(|c| c.id == cfg.id) {
        Some(c) => *c = cfg.clone(),
        None => connections.push(cfg.clone()),
    }
    store.save_connections(connections)?;
    if cfg.save_secrets {
        for f in store::SECRET_FIELDS {
            if let Some(v) = store::secret_value(&cfg.secrets, f).filter(|v| !v.is_empty()) {
                store.put_secret(&cfg.id, f, Some(v))?;
            }
        }
    } else {
        store.remove_secrets(&cfg.id);
    }
    Ok(())
}

fn secret_input(ui: &mut Ui, theme: &Theme, value: &mut Option<String>, saved: bool, width: f32) {
    let mut s = value.clone().unwrap_or_default();
    let hint = if saved { "Saved in keychain" } else { "" };
    if widgets::password_input(ui, theme, &mut s, hint, width).changed() {
        *value = Some(s).filter(|s| !s.is_empty());
    }
}

pub fn group_color(colors: &std::collections::BTreeMap<String, String>, name: &str) -> Color32 {
    if let Some(c) = colors.get(name).and_then(|h| theme::parse_hex(h)) {
        return c;
    }
    let h = name.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    GROUP_COLORS[h as usize % GROUP_COLORS.len()]
}

fn connection_row(
    ui: &mut Ui,
    theme: &Theme,
    c: &ConnectionConfig,
    selected: bool,
    busy: bool,
    group: Option<Color32>,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::click());
    widgets::a11y_selected(&resp, egui::Role::ListItem, true, selected, &c.name);
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 7.0, theme.p.bg_fill_selected);
    } else if resp.hovered() {
        p.rect_filled(rect, 7.0, theme.p.bg_hover);
    }
    if let Some(g) = group {
        p.rect_filled(
            Rect::from_min_size(pos2(rect.left() + 1.0, rect.top() + 10.0), vec2(2.5, rect.height() - 20.0)),
            1.0,
            g,
        );
    }
    widgets::paint_kind_badge(
        p,
        Rect::from_center_size(pos2(rect.left() + 24.0, rect.center().y), vec2(28.0, 28.0)),
        c.kind,
    );
    let x = rect.left() + 46.0;
    let name = if c.name.is_empty() { c.target() } else { c.name.clone() };
    let clip = p.with_clip_rect(Rect::from_min_max(rect.min, pos2(rect.right() - 8.0, rect.bottom())));
    clip.text(
        pos2(x, rect.top() + 14.0),
        egui::Align2::LEFT_CENTER,
        sag_core::format::one_line(&name, 40),
        theme.ui_font(),
        theme.p.text,
    );
    clip.text(
        pos2(x, rect.top() + 30.0),
        egui::Align2::LEFT_CENTER,
        sag_core::format::one_line(&c.target(), 48),
        theme.small_font(),
        theme.p.text_faint,
    );
    if busy {
        let t = ui.input(|i| i.time) as f32;
        let cc = pos2(rect.right() - 16.0, rect.center().y);
        let pts: Vec<_> = (0..=12)
            .map(|k| {
                let a = t * 6.0 + k as f32 / 12.0 * 4.4;
                pos2(cc.x + 6.0 * a.cos(), cc.y + 6.0 * a.sin())
            })
            .collect();
        p.add(egui::Shape::line(pts, egui::Stroke::new(1.5, theme.p.text_muted)));
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
    }
    resp.on_hover_text(c.target())
}

fn kind_chooser(ui: &mut Ui, theme: &Theme, width: f32) -> Option<DbKind> {
    let mut chosen = None;
    ui.label(RichText::new("New connection").font(theme.strong_font(theme.ui_size + 6.0)).color(theme.p.text));
    ui.label(RichText::new("What do you want to connect to?").color(theme.p.text_muted));
    ui.add_space(16.0);
    let cols = if width > 560.0 { 3 } else { 2 };
    let gap = 10.0;
    let tile_w = (width - gap * (cols as f32 - 1.0)) / cols as f32;
    for row in DbKind::ALL.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for &k in row {
                let (rect, resp) = ui.allocate_exact_size(vec2(tile_w, 86.0), Sense::click());
                widgets::a11y(&resp, egui::Role::Button, true, k.label());
                let p = ui.painter();
                let hovered = resp.hovered();
                p.rect(
                    rect,
                    9.0,
                    if hovered { theme.p.bg_hover } else { theme.p.bg_elev },
                    egui::Stroke::new(1.0, if hovered { theme.p.border_focus } else { theme.p.border }),
                    egui::StrokeKind::Inside,
                );
                widgets::paint_kind_badge(p, Rect::from_min_size(rect.min + vec2(12.0, 12.0), vec2(28.0, 28.0)), k);
                p.text(
                    rect.min + vec2(48.0, 26.0),
                    egui::Align2::LEFT_CENTER,
                    k.label(),
                    theme.strong_font(theme.ui_size),
                    theme.p.text,
                );
                let galley = p.layout(k.blurb().to_string(), theme.small_font(), theme.p.text_faint, tile_w - 24.0);
                p.galley(rect.min + vec2(12.0, 46.0), galley, theme.p.text_faint);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    chosen = Some(k);
                }
            }
        });
        ui.add_space(gap);
    }
    chosen
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_leave_urls() {
        assert_eq!(
            strip_url_password("mongodb+srv://bob:p%40ss@cluster0.x.mongodb.net/app?retryWrites=true"),
            Some(("mongodb+srv://bob@cluster0.x.mongodb.net/app?retryWrites=true".into(), "p@ss".into()))
        );
        assert_eq!(strip_url_password("mongodb://host:27017/db"), None);
    }

    #[test]
    fn passwords_leave_connection_strings() {
        let (cs, pw) = strip_conn_string_password("Driver={ODBC Driver 18};Server=x;UID=sa;PWD={a;b}}c};Encrypt=yes");
        assert_eq!(cs, "Driver={ODBC Driver 18};Server=x;UID=sa;Encrypt=yes");
        assert_eq!(pw.as_deref(), Some("a;b}c"));
        let (cs, pw) = strip_conn_string_password("DSN=warehouse");
        assert_eq!(cs, "DSN=warehouse");
        assert_eq!(pw, None);
    }
}
