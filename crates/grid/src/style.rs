//! Everything the grid paints with.

use egui::{Color32, FontFamily, FontId};

/// Colours, fonts and sizes for the grid. [`GridStyle::charcoal`] matches the original app's
/// default (charcoal) theme; build other themes by changing its fields.
#[derive(Clone, Debug, PartialEq)]
pub struct GridStyle {
    // ---- sizes
    /// Height of a data row (and of the header row).
    pub row_height: f32,
    pub header_height: f32,
    /// Horizontal padding inside a cell.
    pub cell_padding: f32,
    /// Horizontal padding inside a row-number cell.
    pub row_number_padding: f32,
    /// Narrowest a column can be made, by dragging or by auto-sizing.
    pub min_column_width: f32,
    /// Widest a column is made by automatic sizing (dragging can go wider).
    pub max_auto_column_width: f32,
    /// Widest a double-click on a column edge fits a column to its content.
    pub max_fit_column_width: f32,
    /// At most this many characters of a value are laid out for a cell.
    pub max_cell_chars: usize,
    /// Width of the scrollbar gutters.
    pub scrollbar_width: f32,
    /// Thumb thickness at rest and when hovered or dragged.
    pub scrollbar_thumb: f32,
    pub scrollbar_thumb_hover: f32,
    /// A scrollbar thumb is never shorter than this.
    pub scrollbar_min_thumb: f32,

    // ---- fonts
    pub cell_font: FontId,
    /// NULL is drawn in this font, slanted.
    pub null_font: FontId,
    pub bytes_font: FontId,
    pub header_font: FontId,
    pub row_number_font: FontId,
    /// The small type glyph in the header.
    pub type_font: FontId,

    // ---- surfaces and lines
    pub background: Color32,
    pub header_background: Color32,
    pub row_number_background: Color32,
    /// The thin lines between cells.
    pub grid_line: Color32,
    pub header_line: Color32,

    // ---- text
    pub text: Color32,
    pub header_text: Color32,
    /// Header text of a column under the pointer.
    pub header_text_hover: Color32,
    pub row_number_text: Color32,
    pub null_text: Color32,
    pub bool_text: Color32,
    pub bytes_text: Color32,
    pub number_text: Color32,
    pub type_text: Color32,
    pub type_background: Color32,
    pub empty_text: Color32,

    // ---- states
    pub hover_row: Color32,
    /// The row holding the cursor when one cell is selected.
    pub cursor_row: Color32,
    /// Wash over the cells of a selection of more than one cell.
    pub range_fill: Color32,
    /// Selected text inside the cell editor.
    pub selection: Color32,
    /// Outline of the cursor cell while the grid has keyboard focus, and while it has not.
    pub cursor_outline: Color32,
    pub cursor_outline_unfocused: Color32,
    /// Row numbers and headers of selected rows and columns.
    pub selected_header_background: Color32,
    pub selected_header_text: Color32,
    /// A cell with a pending edit.
    pub dirty_fill: Color32,
    pub new_row_fill: Color32,
    pub deleted_row_fill: Color32,
    pub deleted_text: Color32,
    pub invalid_fill: Color32,
    pub invalid_stroke: Color32,

    // ---- header decorations
    pub sort_arrow: Color32,
    pub key_icon: Color32,
    pub resize_handle: Color32,

    // ---- scrollbars
    pub scrollbar: Color32,
    pub scrollbar_hover: Color32,

    // ---- cell editor
    pub editor_background: Color32,
    pub editor_border: Color32,
    pub editor_text: Color32,
}

impl Default for GridStyle {
    fn default() -> Self {
        Self::charcoal()
    }
}

/// `rgba(r, g, b, a)` as CSS writes it (unmultiplied alpha).
const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied_const(r, g, b, (a * 255.0 + 0.5) as u8)
}

const fn hex(rgb: u32) -> Color32 {
    Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

impl GridStyle {
    /// The original app's charcoal theme.
    pub fn charcoal() -> Self {
        let text = hex(0xf9faff);
        let text_muted = hex(0xccced7);
        let text_faint = hex(0x92949f);
        let accent = hex(0xffffff);
        Self {
            row_height: 26.0,
            header_height: 26.0,
            cell_padding: 8.0,
            row_number_padding: 6.0,
            min_column_width: 60.0,
            max_auto_column_width: 420.0,
            max_fit_column_width: 800.0,
            max_cell_chars: 500,
            scrollbar_width: 10.0,
            scrollbar_thumb: 6.0,
            scrollbar_thumb_hover: 8.0,
            scrollbar_min_thumb: 24.0,

            cell_font: FontId::new(12.5, FontFamily::Monospace),
            null_font: FontId::new(12.5, FontFamily::Proportional),
            bytes_font: FontId::new(11.5, FontFamily::Proportional),
            header_font: FontId::new(12.5, FontFamily::Proportional),
            row_number_font: FontId::new(11.0, FontFamily::Monospace),
            type_font: FontId::new(9.5, FontFamily::Monospace),

            background: hex(0x0f0f0f),
            header_background: hex(0x121212),
            row_number_background: hex(0x181818),
            grid_line: hex(0x1d1d1d),
            header_line: hex(0x272727),

            text,
            header_text: text_muted,
            header_text_hover: text,
            row_number_text: text_faint,
            null_text: text_faint,
            bool_text: text,
            bytes_text: hex(0xb39ddb),
            number_text: text,
            type_text: text_faint,
            type_background: rgba(255, 255, 255, 0.06),
            empty_text: hex(0x6d6f79),

            hover_row: rgba(255, 255, 255, 0.025),
            cursor_row: rgba(91, 147, 255, 0.07),
            range_fill: rgba(255, 255, 255, 0.16),
            selection: rgba(255, 255, 255, 0.22),
            cursor_outline: accent,
            cursor_outline_unfocused: hex(0x6d6f79),
            selected_header_background: hex(0x262a33),
            selected_header_text: text,
            dirty_fill: rgba(230, 162, 60, 0.28),
            new_row_fill: rgba(62, 207, 142, 0.12),
            deleted_row_fill: rgba(255, 95, 87, 0.14),
            deleted_text: text_muted,
            invalid_fill: rgba(255, 95, 87, 0.22),
            invalid_stroke: hex(0xff5f57),

            sort_arrow: accent,
            key_icon: hex(0xe6a23c),
            resize_handle: accent,

            scrollbar: hex(0x3a3e47),
            scrollbar_hover: hex(0x4a4f5a),

            editor_background: hex(0x0c0c0c),
            editor_border: accent,
            editor_text: text,
        }
    }
}
