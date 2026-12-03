//! Small shared widgets: vector icons, icon buttons, badges, segmented controls, toasts.

use std::time::{Duration, Instant};

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, Vec2, pos2, vec2};
use sag_core::DbKind;

use crate::logos;
use crate::theme::{self, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    ChevronRight,
    ChevronDown,
    Plus,
    Close,
    Refresh,
    Play,
    PlayAll,
    Stop,
    Table,
    View,
    Key,
    Schema,
    Function,
    Index,
    Trigger,
    Gear,
    Filter,
    Check,
    ArrowLeft,
    ArrowRight,
    Code,
    Unplug,
    Folder,
    Eye,
    Copy,
    Columns,
    Sequence,
    Type,
    Lock,
    Dot,
    Bookmark,
}

/// Paints an icon into `rect` with strokes of `color`.
pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let s = rect.width().min(rect.height());
    let u = s / 16.0; // design grid: 16 units
    let p = |x: f32, y: f32| pos2(c.x + (x - 8.0) * u, c.y + (y - 8.0) * u);
    let st = Stroke::new((1.3 * u).max(1.0), color);
    let line = |a: Pos2, b: Pos2| painter.line_segment([a, b], st);
    let poly = |pts: Vec<Pos2>| painter.add(Shape::line(pts, st));
    let rr =
        |r: Rect, radius: f32| painter.rect_stroke(r, CornerRadius::same(radius as u8), st, egui::StrokeKind::Middle);
    match icon {
        Icon::ChevronRight => {
            poly(vec![p(6.0, 4.0), p(10.0, 8.0), p(6.0, 12.0)]);
        }
        Icon::ChevronDown => {
            poly(vec![p(4.0, 6.0), p(8.0, 10.0), p(12.0, 6.0)]);
        }
        Icon::Plus => {
            line(p(8.0, 3.5), p(8.0, 12.5));
            line(p(3.5, 8.0), p(12.5, 8.0));
        }
        Icon::Close => {
            line(p(4.5, 4.5), p(11.5, 11.5));
            line(p(11.5, 4.5), p(4.5, 11.5));
        }
        Icon::Refresh => {
            let n = 18;
            let pts: Vec<Pos2> = (0..=n)
                .map(|i| {
                    let a = std::f32::consts::PI * (0.15 + 1.55 * i as f32 / n as f32);
                    p(8.0 + 4.5 * a.cos(), 8.0 - 4.5 * a.sin())
                })
                .collect();
            let end = *pts.last().unwrap();
            poly(pts);
            let tip = p(
                8.0 + 4.5 * (0.15f32 * std::f32::consts::PI).cos(),
                8.0 - 4.5 * (0.15f32 * std::f32::consts::PI).sin(),
            );
            line(tip, tip + vec2(-2.6 * u, -0.6 * u));
            line(tip, tip + vec2(0.4 * u, -2.6 * u));
            let _ = end;
        }
        Icon::Play => {
            painter.add(Shape::convex_polygon(vec![p(5.0, 3.5), p(12.5, 8.0), p(5.0, 12.5)], color, Stroke::NONE));
        }
        Icon::PlayAll => {
            painter.add(Shape::convex_polygon(vec![p(3.0, 3.5), p(9.0, 8.0), p(3.0, 12.5)], color, Stroke::NONE));
            painter.add(Shape::convex_polygon(vec![p(8.0, 3.5), p(14.0, 8.0), p(8.0, 12.5)], color, Stroke::NONE));
        }
        Icon::Stop => {
            painter.rect_filled(
                Rect::from_min_max(p(4.5, 4.5), p(11.5, 11.5)),
                CornerRadius::same((1.5 * u) as u8),
                color,
            );
        }
        Icon::Table => {
            rr(Rect::from_min_max(p(2.5, 3.0), p(13.5, 13.0)), 1.5 * u);
            line(p(2.5, 6.5), p(13.5, 6.5));
            line(p(2.5, 9.8), p(13.5, 9.8));
            line(p(6.5, 6.5), p(6.5, 13.0));
        }
        Icon::View => {
            rr(Rect::from_min_max(p(2.5, 3.0), p(13.5, 13.0)), 1.5 * u);
            line(p(2.5, 6.5), p(13.5, 6.5));
            painter.circle_stroke(p(8.0, 9.8), 1.8 * u, st);
        }
        Icon::Key => {
            painter.circle_stroke(p(5.5, 8.0), 2.6 * u, st);
            line(p(8.1, 8.0), p(14.0, 8.0));
            line(p(12.0, 8.0), p(12.0, 10.5));
            line(p(14.0, 8.0), p(14.0, 10.0));
        }
        Icon::Schema => {
            let w = 5.0;
            let top = Rect::from_center_size(p(8.0, 4.5), vec2(2.0 * w * u, 3.0 * u));
            painter.add(egui::epaint::EllipseShape::stroke(top.center(), top.size() / 2.0, st));
            line(p(8.0 - w, 4.5), p(8.0 - w, 11.5));
            line(p(8.0 + w, 4.5), p(8.0 + w, 11.5));
            let arc = |y: f32| {
                let n = 12;
                (0..=n)
                    .map(|i| {
                        let a = std::f32::consts::PI * i as f32 / n as f32;
                        p(8.0 - w * a.cos(), y + 1.5 * a.sin())
                    })
                    .collect::<Vec<_>>()
            };
            poly(arc(8.0));
            poly(arc(11.5));
        }
        Icon::Function => {
            painter.text(c, Align2::CENTER_CENTER, "ƒ", FontId::proportional(13.0 * u), color);
        }
        Icon::Index => {
            line(p(4.0, 4.0), p(12.0, 4.0));
            line(p(4.0, 8.0), p(10.0, 8.0));
            line(p(4.0, 12.0), p(7.0, 12.0));
        }
        Icon::Trigger => {
            poly(vec![p(9.5, 2.5), p(5.0, 9.0), p(8.5, 9.0), p(6.5, 13.5), p(11.5, 7.0), p(8.0, 7.0), p(9.5, 2.5)]);
        }
        Icon::Gear => {
            painter.circle_stroke(c, 2.2 * u, st);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let (sn, cs) = a.sin_cos();
                line(pos2(c.x + cs * 4.2 * u, c.y + sn * 4.2 * u), pos2(c.x + cs * 6.0 * u, c.y + sn * 6.0 * u));
            }
            painter.circle_stroke(c, 4.2 * u, st);
        }
        Icon::Filter => {
            poly(vec![p(2.5, 3.5), p(13.5, 3.5), p(9.0, 8.5), p(9.0, 13.0), p(7.0, 12.0), p(7.0, 8.5), p(2.5, 3.5)]);
        }
        Icon::Check => {
            poly(vec![p(3.5, 8.5), p(6.5, 11.5), p(12.5, 4.5)]);
        }
        Icon::ArrowLeft => {
            line(p(3.5, 8.0), p(12.5, 8.0));
            poly(vec![p(7.5, 4.0), p(3.5, 8.0), p(7.5, 12.0)]);
        }
        Icon::ArrowRight => {
            line(p(3.5, 8.0), p(12.5, 8.0));
            poly(vec![p(8.5, 4.0), p(12.5, 8.0), p(8.5, 12.0)]);
        }
        Icon::Code => {
            poly(vec![p(5.5, 4.5), p(2.5, 8.0), p(5.5, 11.5)]);
            poly(vec![p(10.5, 4.5), p(13.5, 8.0), p(10.5, 11.5)]);
        }
        Icon::Unplug => {
            poly(vec![p(3.0, 13.0), p(5.0, 11.0)]);
            rr(Rect::from_center_size(p(7.0, 9.0), vec2(4.0 * u, 4.0 * u)), u);
            line(p(10.5, 5.5), p(13.0, 3.0));
            rr(Rect::from_center_size(p(9.5, 6.5), vec2(3.0 * u, 3.0 * u)), u);
        }
        Icon::Bookmark => {
            poly(vec![p(4.5, 2.5), p(11.5, 2.5), p(11.5, 13.5), p(8.0, 10.5), p(4.5, 13.5), p(4.5, 2.5)]);
        }
        Icon::Folder => {
            poly(vec![p(2.5, 4.0), p(6.5, 4.0), p(8.0, 5.5), p(13.5, 5.5), p(13.5, 12.5), p(2.5, 12.5), p(2.5, 4.0)]);
        }
        Icon::Eye => {
            let n = 16;
            let up: Vec<Pos2> = (0..=n)
                .map(|i| {
                    let t = i as f32 / n as f32;
                    p(2.0 + 12.0 * t, 8.0 - 4.0 * (std::f32::consts::PI * t).sin())
                })
                .collect();
            let down: Vec<Pos2> = (0..=n)
                .map(|i| {
                    let t = i as f32 / n as f32;
                    p(2.0 + 12.0 * t, 8.0 + 4.0 * (std::f32::consts::PI * t).sin())
                })
                .collect();
            poly(up);
            poly(down);
            painter.circle_stroke(c, 1.8 * u, st);
        }
        Icon::Copy => {
            rr(Rect::from_min_max(p(5.5, 5.5), p(13.0, 13.0)), u);
            poly(vec![p(10.5, 3.0), p(3.0, 3.0), p(3.0, 10.5)]);
        }
        Icon::Columns => {
            rr(Rect::from_min_max(p(2.5, 3.0), p(13.5, 13.0)), 1.5 * u);
            line(p(6.2, 3.0), p(6.2, 13.0));
            line(p(9.8, 3.0), p(9.8, 13.0));
        }
        Icon::Sequence => {
            painter.text(c, Align2::CENTER_CENTER, "#", FontId::proportional(12.0 * u), color);
        }
        Icon::Type => {
            painter.text(c, Align2::CENTER_CENTER, "T", FontId::proportional(12.0 * u), color);
        }
        Icon::Lock => {
            rr(Rect::from_min_max(p(3.5, 7.5), p(12.5, 13.5)), u);
            let n = 10;
            let arc: Vec<Pos2> = (0..=n)
                .map(|i| {
                    let a = std::f32::consts::PI * i as f32 / n as f32;
                    p(8.0 - 2.8 * a.cos(), 7.5 - 3.5 * a.sin())
                })
                .collect();
            poly(arc);
        }
        Icon::Dot => {
            painter.circle_filled(c, 3.0 * u, color);
        }
    }
}

/// An icon by itself, sized like text.
pub fn icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_icon(ui.painter(), rect, icon, color);
    resp
}

/// A borderless square button with an icon; filled on hover.
/// Describes a custom-painted widget to screen readers (AccessKit) and UI tests.
pub fn a11y(resp: &Response, typ: egui::Role, enabled: bool, label: &str) {
    resp.widget_info(|| egui::WidgetInfo::labeled(typ, enabled, label));
}

/// Like [`a11y`], for a toggle or selectable item.
pub fn a11y_selected(resp: &Response, typ: egui::Role, enabled: bool, selected: bool, label: &str) {
    resp.widget_info(|| egui::WidgetInfo::selected(typ, enabled, selected, label));
}

pub fn icon_button(ui: &mut Ui, theme: &Theme, icon: Icon, tooltip: &str) -> Response {
    icon_button_sized(ui, theme, icon, tooltip, 24.0, true)
}

pub fn icon_button_sized(ui: &mut Ui, theme: &Theme, icon: Icon, tooltip: &str, size: f32, enabled: bool) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), sense);
    a11y(&resp, egui::Role::Button, enabled, tooltip);
    if ui.is_rect_visible(rect) {
        let fill = if !enabled {
            Color32::TRANSPARENT
        } else if resp.is_pointer_button_down_on() {
            theme.p.bg_fill_press
        } else if resp.hovered() {
            theme.p.bg_fill_hover
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
        let color = if !enabled {
            theme.p.text_dim
        } else if resp.hovered() {
            theme.p.text
        } else {
            theme.p.text_muted
        };
        paint_icon(ui.painter(), rect.shrink(size * 0.22), icon, color);
    }
    let resp = if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp };
    if tooltip.is_empty() { resp } else { resp.on_hover_text(tooltip) }
}

/// A button with an icon and a label.
pub fn button(ui: &mut Ui, theme: &Theme, icon: Option<Icon>, label: &str, kind: ButtonKind) -> Response {
    button_enabled(ui, theme, icon, label, kind, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Normal,
    Primary,
    Ghost,
    Danger,
    Success,
}

pub fn button_enabled(
    ui: &mut Ui,
    theme: &Theme,
    icon: Option<Icon>,
    label: &str,
    kind: ButtonKind,
    enabled: bool,
) -> Response {
    let font = theme.ui_font();
    let galley = ui.painter().layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
    let icon_w = if icon.is_some() { 14.0 + if label.is_empty() { 0.0 } else { 6.0 } } else { 0.0 };
    let pad = vec2(10.0, 5.0);
    let size = vec2(galley.size().x + icon_w + pad.x * 2.0, (galley.size().y + pad.y * 2.0).max(26.0));
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    a11y(&resp, egui::Role::Button, enabled, label);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();
        let (fill, text, stroke) = match kind {
            ButtonKind::Primary => {
                (if pressed || hovered { theme.accent_strong } else { theme.accent }, theme.on_accent, Stroke::NONE)
            }
            ButtonKind::Danger => (
                if hovered { theme::alpha(theme::DANGER, 0.28) } else { theme::alpha(theme::DANGER, 0.16) },
                theme::DANGER,
                Stroke::NONE,
            ),
            ButtonKind::Success => (
                if hovered { theme::alpha(theme::OK, 0.30) } else { theme::alpha(theme::OK, 0.18) },
                theme::OK,
                Stroke::NONE,
            ),
            ButtonKind::Ghost => (
                if pressed {
                    theme.p.bg_fill_press
                } else if hovered {
                    theme.p.bg_fill_hover
                } else {
                    Color32::TRANSPARENT
                },
                if hovered { theme.p.text } else { theme.p.text_muted },
                Stroke::NONE,
            ),
            ButtonKind::Normal => (
                if pressed {
                    theme.p.bg_fill_press
                } else if hovered {
                    theme.p.bg_fill_hover
                } else {
                    theme.p.bg_elev
                },
                theme.p.text,
                Stroke::new(1.0, theme.p.border_strong),
            ),
        };
        let text = if enabled { text } else { theme::alpha(text, 0.45) };
        ui.painter().rect(rect, CornerRadius::same(6), fill, stroke, egui::StrokeKind::Inside);
        let mut x = rect.left() + pad.x;
        if let Some(ic) = icon {
            let r = Rect::from_center_size(pos2(x + 7.0, rect.center().y), Vec2::splat(14.0));
            paint_icon(ui.painter(), r, ic, text);
            x += icon_w;
        }
        ui.painter().text(pos2(x, rect.center().y), Align2::LEFT_CENTER, label, font, text);
    }
    if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp }
}

/// The coloured badge of a database kind.
pub fn kind_badge(ui: &mut Ui, kind: DbKind, size: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_kind_badge(ui.painter(), rect, kind);
    resp
}

pub fn kind_color(kind: DbKind) -> Color32 {
    let [r, g, b] = kind.color();
    Color32::from_rgb(r, g, b)
}

/// The database's logo on a tile of its colour.
pub fn paint_kind_badge(painter: &egui::Painter, rect: Rect, kind: DbKind) {
    let color = kind_color(kind);
    painter.rect_filled(rect, CornerRadius::same((rect.height() * 0.25) as u8), theme::alpha(color, 0.18));
    let logo = Rect::from_center_size(rect.center(), Vec2::splat(rect.height() * 0.6));
    if !logos::paint(painter, logo, kind, color) {
        let size = rect.height() * if kind.badge().len() > 2 { 0.36 } else { 0.46 };
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            kind.badge(),
            FontId::new(size, theme::strong_family()),
            color,
        );
    }
}

/// A row of mutually exclusive options. Returns true when the value changed.
pub fn segmented<T: PartialEq + Copy>(ui: &mut Ui, theme: &Theme, value: &mut T, options: &[(T, &str)]) -> bool {
    let mut changed = false;
    let font = theme.small_font();
    egui::Frame::NONE
        .fill(theme.p.bg_input)
        .stroke(Stroke::new(1.0, theme.p.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.horizontal(|ui| {
                for (v, label) in options {
                    let selected = *value == *v;
                    let galley = ui.painter().layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
                    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 18.0, 22.0), Sense::click());
                    a11y_selected(&resp, egui::Role::RadioButton, true, selected, label);
                    let fill = if selected {
                        theme.p.bg_fill_selected
                    } else if resp.hovered() {
                        theme.p.bg_fill_hover
                    } else {
                        Color32::TRANSPARENT
                    };
                    ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
                    let color = if selected || resp.hovered() { theme.p.text } else { theme.p.text_faint };
                    ui.painter().text(rect.center(), Align2::CENTER_CENTER, *label, font.clone(), color);
                    if resp.clicked() && !selected {
                        *value = *v;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// A one-line text input with a placeholder, filling the available width up to `width`.
pub fn text_input(ui: &mut Ui, theme: &Theme, text: &mut String, hint: &str, width: f32, mono: bool) -> Response {
    let font = if mono { FontId::monospace(theme.code_size) } else { theme.ui_font() };
    ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(egui::RichText::new(hint).color(theme.p.text_dim))
            .font(font)
            .desired_width(width)
            .margin(vec2(8.0, 5.0)),
    )
}

pub fn password_input(ui: &mut Ui, theme: &Theme, text: &mut String, hint: &str, width: f32) -> Response {
    ui.add(
        egui::TextEdit::singleline(text)
            .password(true)
            .hint_text(egui::RichText::new(hint).color(theme.p.text_dim))
            .font(theme.ui_font())
            .desired_width(width)
            .margin(vec2(8.0, 5.0)),
    )
}

/// A thin spinner.
pub fn spinner(ui: &mut Ui, theme: &Theme, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let t = ui.input(|i| i.time) as f32;
    let c = rect.center();
    let r = size * 0.38;
    let n = 20;
    let start = t * 6.0;
    let pts: Vec<Pos2> = (0..=n)
        .map(|i| {
            let a = start + i as f32 / n as f32 * std::f32::consts::PI * 1.4;
            pos2(c.x + r * a.cos(), c.y + r * a.sin())
        })
        .collect();
    ui.painter().add(Shape::line(pts, Stroke::new(1.6, theme.p.text_muted)));
    ui.ctx().request_repaint_after(Duration::from_millis(30));
}

/// A small rounded label.
pub fn chip(ui: &mut Ui, theme: &Theme, text: &str, color: Color32, selected: bool) -> Response {
    let font = theme.small_font();
    let galley = ui.painter().layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 16.0, 22.0), Sense::click());
    a11y_selected(&resp, egui::Role::Button, true, selected, text);
    let fill = if selected {
        theme.p.bg_fill_selected
    } else if resp.hovered() {
        theme.p.bg_fill_hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(11),
        fill,
        Stroke::new(1.0, if selected { theme.p.border_focus } else { theme.p.border_strong }),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, font, color);
    resp
}

/// A section heading in forms and panels.
pub fn heading(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.add_space(6.0);
    ui.label(egui::RichText::new(text).font(theme.strong_font(theme.ui_size + 1.0)).color(theme.p.text));
    ui.add_space(2.0);
}

/// Muted helper text.
pub fn hint(ui: &mut Ui, theme: &Theme, text: &str) -> Response {
    ui.label(egui::RichText::new(text).font(theme.small_font()).color(theme.p.text_faint))
}

// --- Toasts ---------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

pub struct Toast {
    kind: ToastKind,
    title: String,
    detail: Option<String>,
    at: Instant,
}

#[derive(Default)]
pub struct Toasts {
    list: Vec<Toast>,
}

impl Toasts {
    pub fn push(&mut self, kind: ToastKind, title: impl Into<String>, detail: Option<String>) {
        self.list.push(Toast { kind, title: title.into(), detail, at: Instant::now() });
        if self.list.len() > 5 {
            self.list.remove(0);
        }
    }

    pub fn info(&mut self, title: impl Into<String>) {
        self.push(ToastKind::Info, title, None);
    }

    pub fn success(&mut self, title: impl Into<String>, detail: Option<String>) {
        self.push(ToastKind::Success, title, detail);
    }

    pub fn error(&mut self, title: impl Into<String>, detail: impl Into<String>) {
        self.push(ToastKind::Error, title, Some(detail.into()));
    }

    pub fn show(&mut self, ctx: &egui::Context, theme: &Theme) {
        let now = Instant::now();
        self.list.retain(|t| {
            let ttl = if t.kind == ToastKind::Error { 9.0 } else { 4.0 };
            now.duration_since(t.at).as_secs_f32() < ttl
        });
        if self.list.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        let mut close = None;
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(Align2::RIGHT_BOTTOM, vec2(-16.0, -36.0))
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_max_width(380.0);
                for (i, t) in self.list.iter().enumerate() {
                    let color = match t.kind {
                        ToastKind::Info => theme.p.text_muted,
                        ToastKind::Success => theme::OK,
                        ToastKind::Error => theme::DANGER,
                    };
                    let resp = egui::Frame::NONE
                        .fill(theme.p.bg_elev)
                        .stroke(Stroke::new(1.0, theme.p.border_strong))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(12, 9))
                        .shadow(egui::epaint::Shadow {
                            offset: [0, 6],
                            blur: 18,
                            spread: 0,
                            color: Color32::from_black_alpha(90),
                        })
                        .show(ui, |ui| {
                            ui.set_width(340.0);
                            ui.horizontal(|ui| {
                                icon(
                                    ui,
                                    if t.kind == ToastKind::Error { Icon::Close } else { Icon::Check },
                                    14.0,
                                    color,
                                );
                                ui.label(egui::RichText::new(&t.title).color(theme.p.text));
                            });
                            if let Some(d) = &t.detail {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(d).font(theme.small_font()).color(theme.p.text_faint),
                                    )
                                    .wrap(),
                                );
                            }
                        })
                        .response;
                    if resp.interact(Sense::click()).clicked() {
                        close = Some(i);
                    }
                    ui.add_space(6.0);
                }
            });
        if let Some(i) = close {
            self.list.remove(i);
        }
    }
}
