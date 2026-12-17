//! Settings, SSH profiles, and the SSH host key question.

use egui::{RichText, Sense, Ui, vec2};
use sag_core::config::SshAuth;
use sag_core::{SshProfile, format};

use crate::hostkey::Question;
use crate::store::{LIMITS, PAGE_SIZES, Settings, Store, limit_label};
use crate::theme::{self, Appearance, CodeFont, SyntaxId, Theme, ThemeId};
use crate::widgets::{self, ButtonKind, Icon, Toasts};

// --- Settings -------------------------------------------------------------------------------------------

const ACCENTS: [&str; 8] = ["#ffffff", "#5b93ff", "#3ecf8e", "#e6a23c", "#ff5f57", "#b57bee", "#38bdf8", "#f472b6"];

/// The settings sections, listed down the dialog's left side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Appearance,
    Layout,
    Editor,
    About,
}

impl Section {
    const ALL: [Section; 4] = [Section::Appearance, Section::Layout, Section::Editor, Section::About];

    fn label(self) -> &'static str {
        match self {
            Section::Appearance => "Appearance",
            Section::Layout => "Layout",
            Section::Editor => "Editor and data",
            Section::About => "About",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Section::Appearance => Icon::Eye,
            Section::Layout => Icon::Table,
            Section::Editor => Icon::Code,
            Section::About => Icon::Folder,
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Section::Appearance => "Colours, fonts and sizes.",
            Section::Layout => "Where connections and query results go.",
            Section::Editor => "How queries are written and how much they fetch.",
            Section::About => "This version, and where your settings are kept.",
        }
    }
}

const NAV_WIDTH: f32 = 190.0;
const LABEL_WIDTH: f32 = 150.0;
const ROW_HEIGHT: f32 = 32.0;

/// Returns false when the dialog should close.
pub fn settings(ctx: &egui::Context, theme: &Theme, s: &mut Settings, store: &Store) -> bool {
    let mut open = true;
    let section_id = egui::Id::unique("settings-section");
    let mut section: Section = ctx.data(|d| d.get_temp(section_id)).unwrap_or_default();
    let screen = ctx.content_rect();
    let size = vec2((screen.width() - 48.0).min(860.0), (screen.height() - 48.0).min(640.0));
    let frame = egui::Frame::NONE
        .fill(theme.p.bg_elev)
        .stroke(egui::Stroke::new(1.0, theme.p.border_strong))
        .corner_radius(12)
        .shadow(ctx.global_style().visuals.window_shadow);
    let m = egui::Modal::new(egui::Id::unique("settings")).frame(frame).show(ctx, |ui| {
        ui.set_width(size.x);
        ui.set_max_width(size.x);
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

        // Title.
        egui::Frame::NONE.inner_margin(egui::Margin { left: 24, right: 14, top: 14, bottom: 14 }).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Settings").font(theme.strong_font(theme.ui_size + 4.0)).color(theme.p.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::icon_button(ui, theme, Icon::Close, "Close").clicked() {
                        open = false;
                    }
                });
            });
        });
        rule(ui, theme);

        // The sections on the left, the chosen one on the right.
        let body = size.y - 56.0 - 60.0;
        ui.horizontal_top(|ui| {
            let (nav, _) = ui.allocate_exact_size(vec2(NAV_WIDTH, body), Sense::hover());
            ui.painter().rect_filled(nav, 0.0, theme.p.bg_panel);
            ui.painter().vline(nav.right() - 0.5, nav.y_range(), egui::Stroke::new(1.0, theme.p.border));
            let mut y = nav.top() + 14.0;
            for sec in Section::ALL {
                let r = egui::Rect::from_min_size(egui::pos2(nav.left() + 10.0, y), vec2(NAV_WIDTH - 20.0, 32.0));
                if nav_item(ui, theme, r, sec, sec == section) {
                    section = sec;
                }
                y += 34.0;
            }

            let content = vec2(size.x - NAV_WIDTH, body);
            ui.allocate_ui_with_layout(content, egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_min_size(content);
                egui::ScrollArea::vertical()
                    .id_salt(("settings-scroll", section as u8))
                    .max_height(body)
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        egui::Frame::NONE.inner_margin(egui::Margin { left: 32, right: 36, top: 24, bottom: 28 }).show(
                            ui,
                            |ui| {
                                ui.set_width(content.x - 68.0);
                                ui.label(
                                    RichText::new(section.label())
                                        .font(theme.strong_font(theme.ui_size + 3.0))
                                        .color(theme.p.text),
                                );
                                ui.add_space(4.0);
                                ui.label(RichText::new(section.summary()).color(theme.p.text_faint));
                                ui.add_space(22.0);
                                match section {
                                    Section::Appearance => appearance(ui, theme, s),
                                    Section::Layout => layout(ui, theme, s),
                                    Section::Editor => editor(ui, theme, s),
                                    Section::About => about(ui, theme, store),
                                }
                            },
                        );
                    });
            });
        });
        rule(ui, theme);

        // Actions.
        egui::Frame::NONE.inner_margin(egui::Margin::symmetric(20, 14)).show(ui, |ui| {
            ui.horizontal(|ui| {
                if widgets::button(ui, theme, None, "Reset to defaults", ButtonKind::Ghost)
                    .on_hover_text("Every setting here goes back to how it started; connections are kept")
                    .clicked()
                {
                    let keep = (s.group_colors.clone(), s.collapsed_groups.clone(), s.sidebar_width);
                    *s = Settings::default();
                    (s.group_colors, s.collapsed_groups, s.sidebar_width) = keep;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::button(ui, theme, None, "Done", ButtonKind::Primary).clicked() {
                        open = false;
                    }
                });
            });
        });
    });
    ctx.data_mut(|d| d.insert_temp(section_id, section));
    if m.should_close() {
        open = false;
    }
    open
}

/// A hairline across the dialog.
fn rule(ui: &mut Ui, theme: &Theme) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(r.x_range(), r.center().y, egui::Stroke::new(1.0, theme.p.border));
}

fn nav_item(ui: &mut Ui, theme: &Theme, rect: egui::Rect, section: Section, active: bool) -> bool {
    let resp = ui.interact(rect, ui.scope_id().with(("settings-nav", section as u8)), Sense::click());
    widgets::a11y_selected(&resp, egui::Role::Tab, true, active, section.label());
    let p = ui.painter();
    if active {
        p.rect_filled(rect, 7.0, theme.p.bg_active);
    } else if resp.hovered() {
        p.rect_filled(rect, 7.0, theme.p.bg_hover);
    }
    let color = if active || resp.hovered() { theme.p.text } else { theme.p.text_muted };
    widgets::paint_icon(
        p,
        egui::Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), vec2(14.0, 14.0)),
        section.icon(),
        color,
    );
    p.text(rect.left_center() + vec2(34.0, 0.0), egui::Align2::LEFT_CENTER, section.label(), theme.ui_font(), color);
    resp.clicked()
}

/// A small heading for a few related rows.
fn group(ui: &mut Ui, theme: &Theme, title: &str, first: bool) {
    if !first {
        ui.add_space(26.0);
    }
    ui.label(RichText::new(title.to_uppercase()).font(theme.small_font()).color(theme.p.text_faint));
    ui.add_space(8.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(r.x_range(), r.center().y, egui::Stroke::new(1.0, theme.p.border));
    ui.add_space(10.0);
}

/// One setting: its name on the left, centred on the control at the right.
fn row(ui: &mut Ui, theme: &Theme, label: &str, height: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            ui.allocate_ui_with_layout(
                vec2(LABEL_WIDTH, height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_width(LABEL_WIDTH);
                    ui.label(RichText::new(label).color(theme.p.text_muted));
                },
            );
            add(ui);
        },
    );
    ui.add_space(10.0);
}

/// A row of theme swatches; returns the one clicked. The chosen one is outlined, strongly while it is the theme in use.
fn theme_swatches(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    ids: &[ThemeId],
    chosen: ThemeId,
    in_use: bool,
) -> Option<ThemeId> {
    let mut picked = None;
    row(ui, theme, label, 46.0, |ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        for &id in ids {
            let p = id.palette();
            let (r, resp) = ui.allocate_exact_size(vec2(58.0, 40.0), Sense::click());
            let sel = chosen == id;
            widgets::a11y_selected(&resp, egui::Role::RadioButton, true, sel, id.label());
            let stroke = match (sel, in_use) {
                (true, true) => egui::Stroke::new(2.0, theme.accent),
                (true, false) => egui::Stroke::new(2.0, theme.p.border_focus),
                _ => egui::Stroke::new(1.0, theme.p.border_strong),
            };
            ui.painter().rect(r, 7.0, p.bg, stroke, egui::StrokeKind::Inside);
            ui.painter().rect_filled(
                egui::Rect::from_min_size(r.min + vec2(6.0, 6.0), vec2(14.0, r.height() - 12.0)),
                3.0,
                p.bg_panel,
            );
            let syn = id.syntax().colors(id.is_light());
            for (i, c) in [syn.keyword, syn.string, syn.comment].into_iter().enumerate() {
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(
                        r.min + vec2(25.0, 9.0 + i as f32 * 8.0),
                        vec2(25.0 - i as f32 * 6.0, 4.0),
                    ),
                    2.0,
                    c,
                );
            }
            if resp.on_hover_text(id.label()).clicked() {
                picked = Some(id);
            }
        }
    });
    picked
}

fn appearance(ui: &mut Ui, theme: &Theme, s: &mut Settings) {
    group(ui, theme, "Colours", true);
    row(ui, theme, "Mode", ROW_HEIGHT, |ui| {
        let options = Appearance::ALL.map(|a| (a, a.label()));
        widgets::segmented(ui, theme, &mut s.appearance, &options);
    });
    // The system's choice, when following it, is spelled out under the swatches it picks from.
    let system_light = ui.ctx().system_theme().map(|t| t == egui::Theme::Light);
    let in_use = |light: bool| match s.appearance {
        Appearance::System => system_light.unwrap_or(false) == light,
        Appearance::Light => light,
        Appearance::Dark => !light,
    };
    let (dark_in_use, light_in_use) = (in_use(false), in_use(true));
    if let Some(pick) = theme_swatches(ui, theme, "Dark theme", &ThemeId::DARK, s.theme, dark_in_use) {
        s.theme = pick;
        // Picking a dark theme while light is forced means wanting to see it.
        if s.appearance == Appearance::Light {
            s.appearance = Appearance::Dark;
        }
    }
    if let Some(pick) = theme_swatches(ui, theme, "Light theme", &ThemeId::LIGHT, s.light_theme, light_in_use) {
        s.light_theme = pick;
        if s.appearance == Appearance::Dark {
            s.appearance = Appearance::Light;
        }
    }
    if s.appearance == Appearance::System {
        let now = match system_light {
            Some(true) => "The system is light now.",
            Some(false) => "The system is dark now.",
            None => "The system doesn't say whether it's light or dark, so the dark theme is used.",
        };
        ui.horizontal(|ui| {
            ui.add_space(LABEL_WIDTH + 8.0);
            ui.label(RichText::new(now).font(theme.small_font()).color(theme.p.text_faint));
        });
        ui.add_space(10.0);
    }
    row(ui, theme, "Code colours", ROW_HEIGHT, |ui| {
        egui::ComboBox::from_id_salt("syntax")
            .selected_text(s.syntax.map(|x| x.label()).unwrap_or("Theme default"))
            .width(200.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut s.syntax, None, "Theme default");
                for x in SyntaxId::ALL {
                    ui.selectable_value(&mut s.syntax, Some(x), x.label());
                }
            });
    });
    row(ui, theme, "Accent", ROW_HEIGHT, |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for a in ACCENTS {
            let c = theme::parse_hex(a).unwrap();
            let (r, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
            widgets::a11y_selected(&resp, egui::Role::RadioButton, true, s.accent.eq_ignore_ascii_case(a), a);
            ui.painter().circle_filled(r.center(), 9.0, c);
            // White (on a light theme, the ink colour) needs an edge to be seen against the dialog.
            ui.painter().circle_stroke(r.center(), 9.0, egui::Stroke::new(1.0, theme::alpha(theme.p.text, 0.14)));
            if s.accent.eq_ignore_ascii_case(a) {
                ui.painter().circle_stroke(r.center(), 11.5, egui::Stroke::new(1.5, theme.p.text));
            } else if resp.hovered() {
                ui.painter().circle_stroke(r.center(), 11.5, egui::Stroke::new(1.0, theme.p.border_strong));
            }
            if resp.clicked() {
                s.accent = a.to_string();
            }
        }
        ui.add_space(8.0);
        let mut hex = s.accent.clone();
        if widgets::text_input(ui, theme, &mut hex, "#ffffff", 84.0, true).changed() && theme::parse_hex(&hex).is_some()
        {
            s.accent = hex;
        }
    });

    group(ui, theme, "Text", false);
    row(ui, theme, "Code font", ROW_HEIGHT, |ui| {
        egui::ComboBox::from_id_salt("code-font").selected_text(s.code_font.label()).width(200.0).show_ui(ui, |ui| {
            for f in CodeFont::ALL {
                ui.selectable_value(&mut s.code_font, f, f.label());
            }
        });
    });
    row(ui, theme, "Interface size", ROW_HEIGHT, |ui| {
        ui.add(egui::Slider::new(&mut s.ui_size, 11.0..=16.0).step_by(0.5).fixed_decimals(1).suffix(" px"));
    });
    row(ui, theme, "Code size", ROW_HEIGHT, |ui| {
        ui.add(egui::Slider::new(&mut s.code_size, 10.0..=20.0).step_by(0.5).fixed_decimals(1).suffix(" px"));
    });
}

fn layout(ui: &mut Ui, theme: &Theme, s: &mut Settings) {
    group(ui, theme, "Window", true);
    row(ui, theme, "Open connections", ROW_HEIGHT, |ui| {
        widgets::segmented(ui, theme, &mut s.tabs_vertical, &[(false, "Tabs on top"), (true, "Rail on the left")]);
    });
    row(ui, theme, "Query results", ROW_HEIGHT, |ui| {
        widgets::segmented(
            ui,
            theme,
            &mut s.results_right,
            &[(false, "Below the editor"), (true, "Beside the editor")],
        );
    });
}

fn editor(ui: &mut Ui, theme: &Theme, s: &mut Settings) {
    group(ui, theme, "Writing queries", true);
    row(ui, theme, "Autocomplete", ROW_HEIGHT, |ui| {
        ui.checkbox(&mut s.autocomplete, "Suggest keywords, tables and columns while typing");
    });
    row(ui, theme, "Keyword case", ROW_HEIGHT, |ui| {
        use sag_core::dialect::KeywordCase;
        widgets::segmented(
            ui,
            theme,
            &mut s.keyword_case,
            &[(KeywordCase::Upper, "UPPERCASE"), (KeywordCase::Lower, "lowercase"), (KeywordCase::AsTyped, "As typed")],
        );
    });
    group(ui, theme, "Fetching rows", false);
    row(ui, theme, "Row limit for queries", ROW_HEIGHT, |ui| {
        egui::ComboBox::from_id_salt("limit").selected_text(limit_label(s.default_limit)).width(200.0).show_ui(
            ui,
            |ui| {
                for l in LIMITS {
                    ui.selectable_value(&mut s.default_limit, l, limit_label(l));
                }
            },
        );
    });
    row(ui, theme, "Rows per table page", ROW_HEIGHT, |ui| {
        egui::ComboBox::from_id_salt("page").selected_text(format::group_digits(s.page_size)).width(200.0).show_ui(
            ui,
            |ui| {
                for n in PAGE_SIZES {
                    ui.selectable_value(&mut s.page_size, n, format::group_digits(n));
                }
            },
        );
    });
    group(ui, theme, "Starting up", false);
    row(ui, theme, "On launch", ROW_HEIGHT, |ui| {
        ui.checkbox(&mut s.restore_workspace, "Reconnect and reopen the tabs from last time");
    });
}

fn about(ui: &mut Ui, theme: &Theme, store: &Store) {
    group(ui, theme, "Version", true);
    row(ui, theme, "Sagittarion", ROW_HEIGHT, |ui| {
        ui.label(RichText::new(env!("CARGO_PKG_VERSION")).color(theme.p.text));
    });
    group(ui, theme, "Your data", false);
    row(ui, theme, "Stored in", ROW_HEIGHT, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(store.dir().display().to_string()).font(theme.small_font()).color(theme.p.text),
            )
            .truncate(),
        );
    });
    row(ui, theme, "Passwords", ROW_HEIGHT, |ui| {
        ui.label(RichText::new("In the system keychain, never in these files").color(theme.p.text));
    });
}

// --- SSH profiles -----------------------------------------------------------------------------------------

#[derive(Default)]
pub struct ProfilesDialog {
    selected: Option<String>,
    draft: Option<SshProfile>,
}

impl ProfilesDialog {
    /// Returns false when the dialog should close.
    pub fn ui(
        &mut self,
        ctx: &egui::Context,
        theme: &Theme,
        profiles: &mut Vec<SshProfile>,
        store: &mut Store,
        toasts: &mut Toasts,
    ) -> bool {
        let mut open = true;
        let m = egui::Modal::new(egui::Id::unique("ssh-profiles")).show(ctx, |ui| {
            ui.set_width(640.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("SSH profiles").font(theme.strong_font(theme.ui_size + 5.0)).color(theme.p.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::icon_button(ui, theme, Icon::Close, "Close").clicked() {
                        open = false;
                    }
                });
            });
            widgets::hint(ui, theme, "Saved SSH hosts that connections can share.");
            ui.add_space(8.0);
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(200.0);
                    for p in profiles.iter() {
                        let sel = self.selected.as_deref() == Some(p.id.as_str());
                        if ui.selectable_label(sel, format!("{}\n{}", p.name, p.ssh.target())).clicked() {
                            self.selected = Some(p.id.clone());
                            self.draft = Some(p.clone());
                        }
                    }
                    ui.add_space(6.0);
                    if widgets::button(ui, theme, Some(Icon::Plus), "New profile", ButtonKind::Normal).clicked() {
                        let p = SshProfile {
                            id: uuid::Uuid::new_v4().to_string(),
                            name: "New profile".into(),
                            save_secret: true,
                            ..Default::default()
                        };
                        self.selected = Some(p.id.clone());
                        self.draft = Some(p);
                    }
                });
                ui.separator();
                ui.vertical(|ui| {
                    let Some(d) = &mut self.draft else {
                        widgets::hint(ui, theme, "Pick a profile or make a new one.");
                        return;
                    };
                    let fw = 280.0;
                    let mut save = false;
                    let mut delete = false;
                    egui::Grid::new("profile-form").num_columns(2).spacing(vec2(12.0, 8.0)).show(ui, |ui| {
                        ui.label("Name");
                        widgets::text_input(ui, theme, &mut d.name, "", fw, false);
                        ui.end_row();
                        ui.label("Host");
                        ui.horizontal(|ui| {
                            widgets::text_input(ui, theme, &mut d.ssh.host, "bastion.example.com", fw - 70.0, false);
                            let mut port = d.ssh.port.to_string();
                            if widgets::text_input(ui, theme, &mut port, "22", 60.0, false).changed() {
                                d.ssh.port = port.trim().parse().unwrap_or(22);
                            }
                        });
                        ui.end_row();
                        ui.label("User");
                        widgets::text_input(ui, theme, &mut d.ssh.user, "", fw, false);
                        ui.end_row();
                        ui.label("Authentication");
                        widgets::segmented(
                            ui,
                            theme,
                            &mut d.ssh.auth,
                            &[(SshAuth::Password, "Password"), (SshAuth::Key, "Key"), (SshAuth::Agent, "Agent")],
                        );
                        ui.end_row();
                        match d.ssh.auth {
                            SshAuth::Password => {
                                ui.label("Password");
                                let mut v = d.password.clone().unwrap_or_default();
                                let hint =
                                    if store.has_secret(&d.id, "ssh_password") { "Saved in keychain" } else { "" };
                                if widgets::password_input(ui, theme, &mut v, hint, fw).changed() {
                                    d.password = Some(v).filter(|v| !v.is_empty());
                                }
                                ui.end_row();
                            }
                            SshAuth::Key => {
                                ui.label("Key file");
                                widgets::text_input(ui, theme, &mut d.ssh.key_path, "~/.ssh/id_ed25519", fw, true);
                                ui.end_row();
                                ui.label("Passphrase");
                                let mut v = d.passphrase.clone().unwrap_or_default();
                                let hint =
                                    if store.has_secret(&d.id, "ssh_passphrase") { "Saved in keychain" } else { "" };
                                if widgets::password_input(ui, theme, &mut v, hint, fw).changed() {
                                    d.passphrase = Some(v).filter(|v| !v.is_empty());
                                }
                                ui.end_row();
                            }
                            SshAuth::Agent => {}
                        }
                        ui.label("");
                        ui.checkbox(&mut d.save_secret, "Save secrets in the keychain");
                        ui.end_row();
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if widgets::button(ui, theme, Some(Icon::Check), "Save", ButtonKind::Primary).clicked() {
                            save = true;
                        }
                        if profiles.iter().any(|p| p.id == d.id)
                            && widgets::button(ui, theme, None, "Delete", ButtonKind::Danger).clicked()
                        {
                            delete = true;
                        }
                    });
                    if save {
                        let mut p = d.clone();
                        if p.save_secret {
                            if let Some(v) = &p.password
                                && let Err(e) = store.put_secret(&p.id, "ssh_password", Some(v))
                            {
                                toasts.error("Keychain", format!("{e:#}"));
                            }
                            if let Some(v) = &p.passphrase
                                && let Err(e) = store.put_secret(&p.id, "ssh_passphrase", Some(v))
                            {
                                toasts.error("Keychain", format!("{e:#}"));
                            }
                        } else {
                            store.remove_secrets(&p.id);
                        }
                        // Keep typed secrets in memory for this session only.
                        p.password = None;
                        p.passphrase = None;
                        match profiles.iter_mut().find(|x| x.id == p.id) {
                            Some(x) => *x = p,
                            None => profiles.push(p),
                        }
                        match store.save_profiles(profiles) {
                            Ok(()) => toasts.success("Profile saved", None),
                            Err(e) => toasts.error("Couldn't save profiles", format!("{e:#}")),
                        }
                    }
                    if delete {
                        let id = d.id.clone();
                        profiles.retain(|p| p.id != id);
                        store.remove_secrets(&id);
                        let _ = store.save_profiles(profiles);
                        self.draft = None;
                        self.selected = None;
                    }
                });
            });
        });
        if m.should_close() {
            open = false;
        }
        open
    }
}

// --- Host keys ------------------------------------------------------------------------------------------

/// Asks about a host key. Returns `Some(answer)` once the user decided.
pub fn host_key(ctx: &egui::Context, theme: &Theme, q: &Question) -> Option<bool> {
    let p = &q.prompt;
    let mut answer = None;
    let m = egui::Modal::new(egui::Id::unique(("host-key", &p.host, p.port, &p.fingerprint))).show(ctx, |ui| {
        ui.set_width(520.0);
        if p.changed {
            ui.horizontal(|ui| {
                widgets::icon(ui, Icon::Close, 18.0, theme.danger);
                ui.label(RichText::new("The host key has changed").font(theme.strong_font(theme.ui_size + 4.0)).color(theme.danger));
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "{}:{} presents a different {} key than the one on record. Someone may be intercepting the connection, \
                     or the server was reinstalled. Only trust the new key if you know why it changed.",
                    p.host, p.port, p.key_type
                ))
                .color(theme.p.text),
            );
        } else {
            ui.label(RichText::new("Trust this host?").font(theme.strong_font(theme.ui_size + 4.0)).color(theme.p.text));
            ui.add_space(4.0);
            ui.label(RichText::new(format!("This is the first connection to {}:{}. Check the fingerprint with the server's owner.", p.host, p.port)).color(theme.p.text_muted));
        }
        ui.add_space(10.0);
        egui::Grid::new("hk").num_columns(2).spacing(vec2(12.0, 6.0)).show(ui, |ui| {
            ui.label(RichText::new("Key type").color(theme.p.text_faint));
            ui.label(RichText::new(&p.key_type).monospace());
            ui.end_row();
            ui.label(RichText::new("Fingerprint").color(theme.p.text_faint));
            ui.label(RichText::new(&p.fingerprint).monospace().color(theme.p.text));
            ui.end_row();
            if let Some(prev) = &p.previous_fingerprint {
                ui.label(RichText::new("On record").color(theme.p.text_faint));
                ui.label(RichText::new(prev).monospace().color(theme.p.text_muted));
                ui.end_row();
            }
        });
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            let (label, kind) = if p.changed { ("Trust the new key", ButtonKind::Danger) } else { ("Trust and connect", ButtonKind::Primary) };
            if widgets::button(ui, theme, None, label, kind).clicked() {
                answer = Some(true);
            }
            if widgets::button(ui, theme, None, "Cancel", ButtonKind::Ghost).clicked() {
                answer = Some(false);
            }
        });
    });
    if m.should_close() && answer.is_none() {
        answer = Some(false);
    }
    answer
}
