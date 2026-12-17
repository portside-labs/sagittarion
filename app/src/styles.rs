//! The grid's and editor's colours and fonts, derived from the theme.

use egui::{Color32, FontFamily, FontId};
use sag_editor::EditorStyle;
use sag_grid::GridStyle;

use crate::theme::{self, Theme, alpha};

pub struct Styles {
    pub grid: GridStyle,
    pub editor: EditorStyle,
}

impl Styles {
    pub fn new(t: &Theme) -> Styles {
        Styles { grid: grid_style(t), editor: editor_style(t) }
    }
}

fn grid_style(t: &Theme) -> GridStyle {
    let p = &t.p;
    let mut g = GridStyle::charcoal();
    let code = t.code_size;
    let ui = t.ui_size;
    g.row_height = (code * 2.08).round().max(22.0);
    g.header_height = g.row_height;
    g.cell_font = FontId::new(code, FontFamily::Monospace);
    g.null_font = FontId::new(code, FontFamily::Proportional);
    g.bytes_font = FontId::new(code - 1.0, FontFamily::Monospace);
    g.header_font = FontId::new(ui - 0.5, theme::strong_family());
    g.row_number_font = FontId::new(code - 1.5, FontFamily::Monospace);
    g.type_font = FontId::new((code - 3.0).max(8.0), FontFamily::Monospace);

    g.background = p.bg_editor;
    g.header_background = p.bg_panel;
    g.row_number_background = p.bg_panel;
    g.grid_line = p.border;
    g.header_line = p.border_strong;

    g.text = p.code_text;
    g.header_text = p.text_muted;
    g.header_text_hover = p.text;
    g.row_number_text = p.text_faint;
    g.null_text = p.text_dim;
    g.number_text = p.code_text;
    g.type_text = p.text_faint;
    g.empty_text = p.text_dim;

    g.hover_row = p.bg_hover;
    g.selection = t.selection;
    g.range_fill = alpha(t.accent, 0.12);
    g.cursor_row = alpha(t.accent, 0.05);
    g.cursor_outline = t.accent;
    g.cursor_outline_unfocused = p.text_dim;
    g.selected_header_background = p.bg_fill_selected;
    g.selected_header_text = p.text;
    g.deleted_text = p.text_muted;

    g.sort_arrow = t.accent;
    g.resize_handle = t.accent;
    g.scrollbar = p.scrollbar;
    g.scrollbar_hover = p.scrollbar_hover;

    g.editor_background = p.bg_input;
    g.editor_border = t.accent;
    g.editor_text = p.text;

    g.key_icon = t.warn;
    g.invalid_stroke = t.danger;
    if t.light {
        // The grid's own defaults are drawn for a dark background.
        g.bool_text = p.code_text;
        g.bytes_text = Color32::from_rgb(0x6a, 0x3f, 0xb0);
        g.type_background = alpha(p.text, 0.06);
        g.dirty_fill = alpha(t.warn, 0.20);
        g.new_row_fill = alpha(t.ok, 0.12);
        g.deleted_row_fill = alpha(t.danger, 0.10);
        g.invalid_fill = alpha(t.danger, 0.16);
    }
    g
}

fn editor_style(t: &Theme) -> EditorStyle {
    let p = &t.p;
    let s = &t.syntax;
    let mut e = EditorStyle::charcoal();
    e.font = FontId::monospace(t.code_size);
    e.line_height = (t.code_size * 1.6).round();
    e.bg = p.bg_editor;
    e.text = p.code_text;
    e.line_number = p.line_number;
    e.line_number_active = p.text_muted;
    e.selection = t.selection;
    e.cursor = p.text;
    e.keyword = s.keyword;
    e.string = s.string;
    e.number = s.number;
    e.comment = s.comment;
    e.popup_bg = p.bg_elev;
    e.popup_border = p.border_strong;
    e.popup_selected = p.bg_fill_selected;
    e.popup_detail = p.text_faint;
    e.error_underline = t.danger;
    if t.light {
        // The editor's own defaults are white washes and pale colours, drawn for a dark background.
        e.current_line = alpha(p.text, 0.035);
        e.block_highlight = alpha(p.text, 0.04);
        e.block_marker = alpha(p.text, 0.25);
        e.function = Color32::from_rgb(0x2b, 0x5f, 0xa8);
        e.operator = p.text_faint;
        e.variable = Color32::from_rgb(0x2f, 0x7a, 0x46);
        e.search_match = alpha(t.warn, 0.18);
        e.search_match_current = alpha(t.warn, 0.40);
    }
    e
}
