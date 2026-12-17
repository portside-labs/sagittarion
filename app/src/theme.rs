//! The window's look: palettes from the original app, fonts, and the egui style built from them.

use std::sync::Arc;

use egui::epaint::Shadow;
use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke, TextStyle, Vec2};
use serde::{Deserialize, Serialize};

pub use crate::palettes::{Palette, Syntax, SyntaxId, ThemeId};

// Status colours on a dark background, and deeper ones that stay readable on a light one.
const DANGER: Color32 = Color32::from_rgb(0xff, 0x5f, 0x57);
const WARN: Color32 = Color32::from_rgb(0xe6, 0xa2, 0x3c);
const OK: Color32 = Color32::from_rgb(0x66, 0xc8, 0x87);
const INFO: Color32 = Color32::from_rgb(0x5b, 0x93, 0xff);
const DANGER_LIGHT: Color32 = Color32::from_rgb(0xd2, 0x2f, 0x24);
const WARN_LIGHT: Color32 = Color32::from_rgb(0xa2, 0x60, 0x00);
const OK_LIGHT: Color32 = Color32::from_rgb(0x1a, 0x7f, 0x45);
const INFO_LIGHT: Color32 = Color32::from_rgb(0x25, 0x63, 0xeb);

/// Light or dark, chosen outright or following the operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Appearance::System => "System",
            Appearance::Light => "Light",
            Appearance::Dark => "Dark",
        }
    }

    /// What egui is told, so it follows the system and gives the native window (title bar, traffic lights) the
    /// same look.
    pub fn preference(self) -> egui::ThemePreference {
        match self {
            Appearance::System => egui::ThemePreference::System,
            Appearance::Light => egui::ThemePreference::Light,
            Appearance::Dark => egui::ThemePreference::Dark,
        }
    }

    /// Whether to paint light, given what the system uses (`None` when it doesn't say, which means dark).
    pub fn is_light(self, system: Option<egui::Theme>) -> bool {
        match self {
            Appearance::System => system == Some(egui::Theme::Light),
            Appearance::Light => true,
            Appearance::Dark => false,
        }
    }
}

/// Colours offered for connection groups (they tint the group's tabs).
pub const GROUP_COLORS: [Color32; 6] = [
    Color32::from_rgb(0x5b, 0x93, 0xff),
    Color32::from_rgb(0x3e, 0xcf, 0x8e),
    Color32::from_rgb(0xe6, 0xa2, 0x3c),
    Color32::from_rgb(0xff, 0x5f, 0x57),
    Color32::from_rgb(0xb5, 0x7b, 0xee),
    Color32::from_rgb(0x38, 0xbd, 0xf8),
];

/// Fonts for code, bundled so they look the same everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodeFont {
    #[default]
    JetbrainsMono,
    FiraCode,
    IbmPlexMono,
    SourceCodePro,
}

impl CodeFont {
    pub const ALL: [CodeFont; 4] =
        [CodeFont::JetbrainsMono, CodeFont::FiraCode, CodeFont::IbmPlexMono, CodeFont::SourceCodePro];

    pub fn label(self) -> &'static str {
        match self {
            CodeFont::JetbrainsMono => "JetBrains Mono",
            CodeFont::FiraCode => "Fira Code",
            CodeFont::IbmPlexMono => "IBM Plex Mono",
            CodeFont::SourceCodePro => "Source Code Pro",
        }
    }

    fn key(self) -> &'static str {
        match self {
            CodeFont::JetbrainsMono => "jetbrains-mono",
            CodeFont::FiraCode => "fira-code",
            CodeFont::IbmPlexMono => "ibm-plex-mono",
            CodeFont::SourceCodePro => "source-code-pro",
        }
    }

    fn bytes(self) -> &'static [u8] {
        match self {
            CodeFont::JetbrainsMono => include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"),
            CodeFont::FiraCode => include_bytes!("../assets/fonts/FiraCode-Regular.ttf"),
            CodeFont::IbmPlexMono => include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf"),
            CodeFont::SourceCodePro => include_bytes!("../assets/fonts/SourceCodePro-Regular.ttf"),
        }
    }
}

/// The family for bold UI text (headings, tab titles).
pub fn strong_family() -> FontFamily {
    FontFamily::Name("strong".into())
}

/// Every colour the app paints, resolved from the settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub id: ThemeId,
    /// Dark text on a light background.
    pub light: bool,
    pub p: Palette,
    pub syntax: Syntax,
    pub accent: Color32,
    pub accent_strong: Color32,
    pub accent_soft: Color32,
    pub selection: Color32,
    pub on_accent: Color32,
    pub danger: Color32,
    pub warn: Color32,
    pub ok: Color32,
    pub info: Color32,
    pub ui_size: f32,
    pub code_size: f32,
}

fn luminance(c: Color32) -> f32 {
    let lin = |v: u8| {
        let s = v as f32 / 255.0;
        if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

pub fn alpha(c: Color32, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (a * 255.0).round() as u8)
}

pub fn parse_hex(s: &str) -> Option<Color32> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some(Color32::from_rgb((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

pub fn to_hex(c: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b())
}

impl Theme {
    pub fn new(id: ThemeId, syntax: Option<SyntaxId>, accent: Color32, ui_size: f32, code_size: f32) -> Theme {
        let light_theme = id.is_light();
        let p = id.palette();
        // A near-white accent (the default) would vanish on a light theme; there it becomes the theme's ink, the
        // same high-contrast choice turned around.
        let accent = if light_theme && luminance(accent) > 0.6 { p.text } else { accent };
        let light = luminance(accent) > 0.45;
        let strong = mix(accent, if light { Color32::BLACK } else { Color32::WHITE }, 0.14);
        Theme {
            id,
            light: light_theme,
            p,
            syntax: syntax.unwrap_or(id.syntax()).colors(light_theme),
            accent,
            accent_strong: strong,
            accent_soft: alpha(accent, if light || light_theme { 0.12 } else { 0.18 }),
            selection: alpha(accent, if light || light_theme { 0.22 } else { 0.30 }),
            on_accent: if light { Color32::from_rgb(0x11, 0x13, 0x18) } else { Color32::WHITE },
            danger: if light_theme { DANGER_LIGHT } else { DANGER },
            warn: if light_theme { WARN_LIGHT } else { WARN },
            ok: if light_theme { OK_LIGHT } else { OK },
            info: if light_theme { INFO_LIGHT } else { INFO },
            ui_size,
            code_size,
        }
    }

    pub fn ui_font(&self) -> FontId {
        FontId::proportional(self.ui_size)
    }

    pub fn small_font(&self) -> FontId {
        FontId::proportional((self.ui_size - 1.5).max(9.0))
    }

    pub fn strong_font(&self, size: f32) -> FontId {
        FontId::new(size, strong_family())
    }

    /// Shadow under dialogs; softer on light themes, where a dark one looks like a smudge.
    pub fn window_shadow(&self) -> Shadow {
        Shadow {
            offset: [0, 10],
            blur: 30,
            spread: 0,
            color: Color32::from_black_alpha(if self.light { 40 } else { 115 }),
        }
    }

    /// Shadow under menus, popups and toasts.
    pub fn popup_shadow(&self) -> Shadow {
        Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: Color32::from_black_alpha(if self.light { 32 } else { 100 }),
        }
    }

    /// The egui style for this theme.
    pub fn apply(&self, ctx: &egui::Context) {
        let p = &self.p;
        let t = self.clone();
        ctx.all_styles_mut(move |style| {
            let s = t.ui_size;
            style.text_styles = [
                (TextStyle::Small, FontId::proportional((s - 2.0).max(8.0))),
                (TextStyle::Body, FontId::proportional(s)),
                (TextStyle::Button, FontId::proportional(s)),
                (TextStyle::Heading, FontId::new(s + 6.0, strong_family())),
                (TextStyle::Monospace, FontId::monospace(t.code_size)),
            ]
            .into();
            let sp = &mut style.spacing;
            sp.item_spacing = Vec2::new(6.0, 5.0);
            sp.button_padding = Vec2::new(9.0, 4.0);
            sp.interact_size = Vec2::new(24.0, 24.0);
            sp.menu_margin = Margin::same(5);
            sp.window_margin = Margin::same(14);
            sp.indent = 14.0;
            sp.combo_height = 320.0;
            sp.scroll = egui::style::ScrollStyle::thin();
            sp.scroll.bar_width = 8.0;
            sp.scroll.floating = true;
            style.animation_time = 0.08;

            let v = &mut style.visuals;
            v.dark_mode = !t.light;
            v.override_text_color = None;
            // Light text on a dark background drawn straight from glyph coverage looks thin and grey next to
            // native apps. A gamma of about 1/3 (egui's dark default is close to 1/2) fills out the stems the way
            // the system's font smoothing does, without blurring dark text on light buttons. Dark text on a light
            // background reads well as it is, so light themes keep egui's light default.
            v.text_options.color_transfer_function = if t.light {
                egui::epaint::FontColorTransferFunction::LIGHT_MODE_DEFAULT
            } else {
                egui::epaint::FontColorTransferFunction::Gamma(0.34)
            };
            v.panel_fill = p.bg;
            v.window_fill = p.bg_elev;
            v.window_stroke = Stroke::new(1.0, p.border_strong);
            v.window_corner_radius = CornerRadius::same(10);
            v.menu_corner_radius = CornerRadius::same(8);
            v.window_shadow = t.window_shadow();
            v.popup_shadow = t.popup_shadow();
            v.extreme_bg_color = p.bg_input;
            v.text_edit_bg_color = Some(p.bg_input);
            v.faint_bg_color = p.bg_hover;
            v.code.bg_color = p.bg_panel;
            v.hyperlink_color = t.info;
            v.warn_fg_color = t.warn;
            v.error_fg_color = t.danger;
            v.selection.bg_fill = t.selection;
            v.selection.stroke = Stroke::new(1.0, p.text);
            v.text_cursor.stroke = Stroke::new(1.5, p.text);
            v.grid.striped = false;
            v.table.striped = false;
            v.indent_has_left_vline = false;
            v.button_frame = true;
            v.collapsing_header_frame = false;
            v.interact_cursor = Some(egui::CursorIcon::PointingHand);
            v.handle_shape = egui::style::HandleShape::Circle;

            let r = CornerRadius::same(6);
            let w = &mut v.widgets;
            w.noninteractive.bg_fill = p.bg;
            w.noninteractive.weak_bg_fill = p.bg_panel;
            w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
            w.noninteractive.fg_stroke = Stroke::new(1.0, p.text_muted);
            w.noninteractive.corner_radius = r;

            w.inactive.bg_fill = p.bg_fill_hover;
            w.inactive.weak_bg_fill = p.bg_elev;
            w.inactive.bg_stroke = Stroke::new(1.0, p.border_strong);
            w.inactive.fg_stroke = Stroke::new(1.0, p.text);
            w.inactive.corner_radius = r;
            w.inactive.expansion = 0.0;

            w.hovered.bg_fill = p.bg_fill_press;
            w.hovered.weak_bg_fill = p.bg_fill_hover;
            w.hovered.bg_stroke = Stroke::new(1.0, p.border_focus);
            w.hovered.fg_stroke = Stroke::new(1.0, p.text);
            w.hovered.corner_radius = r;
            w.hovered.expansion = 0.0;

            w.active.bg_fill = p.bg_fill_press;
            w.active.weak_bg_fill = p.bg_fill_press;
            w.active.bg_stroke = Stroke::new(1.0, p.border_focus);
            w.active.fg_stroke = Stroke::new(1.0, p.text);
            w.active.corner_radius = r;
            w.active.expansion = 0.0;

            w.open.bg_fill = p.bg_fill_selected;
            w.open.weak_bg_fill = p.bg_fill_selected;
            w.open.bg_stroke = Stroke::new(1.0, p.border_focus);
            w.open.fg_stroke = Stroke::new(1.0, p.text);
            w.open.corner_radius = r;
        });
    }
}

/// Loads the bundled fonts: IBM Plex Sans for the interface, the chosen code font for code, then JetBrains Mono
/// and egui's own as fallbacks.
pub fn install_fonts(ctx: &egui::Context, code: CodeFont) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "plex-sans".into(),
        Arc::new(FontData::from_static(include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf"))),
    );
    fonts.font_data.insert(
        "plex-sans-semibold".into(),
        Arc::new(FontData::from_static(include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf"))),
    );
    for f in CodeFont::ALL {
        fonts.font_data.insert(f.key().into(), Arc::new(FontData::from_static(f.bytes())));
    }
    // Plex Sans has no ⌘ or ▾; JetBrains Mono, bundled either way, draws the symbols it lacks.
    let mut fallbacks = vec![CodeFont::JetbrainsMono.key().to_string()];
    fallbacks.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    let mono_fallbacks: Vec<String> = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();

    let mut prop = vec!["plex-sans".to_string()];
    prop.extend(fallbacks.iter().cloned());
    fonts.families.insert(FontFamily::Proportional, prop);

    let mut strong = vec!["plex-sans-semibold".to_string()];
    strong.extend(fallbacks.iter().cloned());
    fonts.families.insert(strong_family(), strong);

    let mut mono = vec![code.key().to_string()];
    mono.extend(mono_fallbacks.iter().filter(|k| k.as_str() != code.key()).cloned());
    fonts.families.insert(FontFamily::Monospace, mono);
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG contrast ratio between two colours.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    /// Text stays clearly readable on every theme: body text well past WCAG AAA, secondary labels at AAA,
    /// placeholders and comments at AA.
    #[test]
    fn text_contrast() {
        for id in ThemeId::ALL {
            let p = id.palette();
            let check = |name: &str, c: Color32, min: f32| {
                let r = contrast(c, p.bg);
                assert!(r >= min, "{id:?} {name}: {r:.2} < {min}");
            };
            check("text", p.text, 15.0);
            check("code_text", p.code_text, 15.0);
            check("text_muted", p.text_muted, 13.5);
            check("tree_text", p.tree_text, 13.5);
            check("text_faint", p.text_faint, 8.0);
            check("tree_heading", p.tree_heading, 8.0);
            check("tree_meta", p.tree_meta, 7.0);
            check("text_dim", p.text_dim, 5.0);
            check("line_number", p.line_number, 4.0);
            let r = contrast(p.text_faint, p.bg_elev);
            assert!(r >= 7.0, "{id:?} text_faint on bg_elev: {r:.2}");
            for s in SyntaxId::ALL {
                let c = s.colors(id.is_light());
                let r = contrast(c.comment, p.bg_editor);
                assert!(r >= 5.0, "{id:?} {s:?} comment: {r:.2}");
                for (name, c) in [("keyword", c.keyword), ("string", c.string), ("number", c.number)] {
                    let r = contrast(c, p.bg_editor);
                    assert!(r >= 4.5, "{id:?} {s:?} {name}: {r:.2}");
                }
            }
        }
    }

    /// Every theme is in exactly one of the light and dark lists, and on the right one.
    #[test]
    fn light_and_dark_lists() {
        for id in ThemeId::ALL {
            assert_eq!(ThemeId::LIGHT.contains(&id), id.is_light(), "{id:?}");
            assert_ne!(ThemeId::LIGHT.contains(&id), ThemeId::DARK.contains(&id), "{id:?}");
            assert_eq!(luminance(id.palette().bg) > 0.5, id.is_light(), "{id:?}");
        }
    }

    /// The default white accent stays visible on a light theme, and other accents are kept as chosen.
    #[test]
    fn accent_on_light_themes() {
        let t = Theme::new(ThemeId::Paper, None, Color32::WHITE, 13.0, 12.5);
        assert_eq!(t.accent, t.p.text);
        assert!(contrast(t.accent, t.p.bg) > 15.0);
        let blue = Color32::from_rgb(0x5b, 0x93, 0xff);
        assert_eq!(Theme::new(ThemeId::Paper, None, blue, 13.0, 12.5).accent, blue);
        assert_eq!(Theme::new(ThemeId::Charcoal, None, Color32::WHITE, 13.0, 12.5).accent, Color32::WHITE);
    }

    #[test]
    fn appearance_follows_system() {
        assert!(Appearance::System.is_light(Some(egui::Theme::Light)));
        assert!(!Appearance::System.is_light(Some(egui::Theme::Dark)));
        assert!(!Appearance::System.is_light(None));
        assert!(Appearance::Light.is_light(Some(egui::Theme::Dark)));
        assert!(!Appearance::Dark.is_light(Some(egui::Theme::Light)));
    }
}
