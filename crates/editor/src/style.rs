use egui::{Color32, FontId};

use crate::lexer::TokenKind;

/// Colours and metrics of the editor.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorStyle {
    pub bg: Color32,
    /// Code text: identifiers, punctuation.
    pub text: Color32,
    pub line_number: Color32,
    /// The line number of the line with the cursor.
    pub line_number_active: Color32,
    /// Background of the line with the cursor.
    pub current_line: Color32,
    /// Background of the block that Cmd/Ctrl+Enter would run.
    pub block_highlight: Color32,
    /// The bar in the gutter beside that block.
    pub block_marker: Color32,
    pub selection: Color32,
    pub cursor: Color32,
    pub keyword: Color32,
    pub string: Color32,
    pub number: Color32,
    pub comment: Color32,
    pub function: Color32,
    pub operator: Color32,
    /// Bind parameters and variables (`$1`, `:name`, `@var`).
    pub variable: Color32,
    pub error_underline: Color32,
    /// Find matches; the current one gets `search_match_current`.
    pub search_match: Color32,
    pub search_match_current: Color32,
    pub popup_bg: Color32,
    pub popup_border: Color32,
    pub popup_selected: Color32,
    /// Secondary text in popups and bars (details, counts).
    pub popup_detail: Color32,
    pub font: FontId,
    /// Height of a line, in points.
    pub line_height: f32,
}

impl EditorStyle {
    /// The default dark theme, after the original app's "charcoal" palette.
    pub fn charcoal() -> Self {
        let font = FontId::monospace(12.0);
        EditorStyle {
            bg: Color32::from_rgb(0x0f, 0x0f, 0x0f),
            text: Color32::from_rgb(0xe8, 0xe9, 0xef),
            line_number: Color32::from_rgb(0x5c, 0x5e, 0x66),
            line_number_active: Color32::from_rgb(0xcc, 0xce, 0xd7),
            current_line: Color32::from_rgba_unmultiplied(255, 255, 255, 6),
            block_highlight: Color32::from_rgba_unmultiplied(255, 255, 255, 7),
            block_marker: Color32::from_rgba_unmultiplied(255, 255, 255, 46),
            selection: Color32::from_rgba_unmultiplied(255, 255, 255, 56),
            cursor: Color32::from_rgb(0xf9, 0xfa, 0xff),
            keyword: Color32::from_rgb(0xe6, 0x8c, 0xc6),
            string: Color32::from_rgb(0xe5, 0xa3, 0x67),
            number: Color32::from_rgb(0xe5, 0xa3, 0x67),
            comment: Color32::from_rgb(0x77, 0x79, 0x82),
            function: Color32::from_rgb(0x9c, 0xc4, 0xf0),
            operator: Color32::from_rgb(0xb4, 0xb6, 0xc0),
            variable: Color32::from_rgb(0xa8, 0xd8, 0xb0),
            error_underline: Color32::from_rgb(0xf0, 0x5d, 0x5d),
            search_match: Color32::from_rgba_unmultiplied(0xe5, 0xa3, 0x67, 50),
            search_match_current: Color32::from_rgba_unmultiplied(0xe5, 0xa3, 0x67, 120),
            popup_bg: Color32::from_rgb(0x18, 0x18, 0x18),
            popup_border: Color32::from_rgb(0x27, 0x27, 0x27),
            popup_selected: Color32::from_rgb(0x2a, 0x2a, 0x2e),
            popup_detail: Color32::from_rgb(0x92, 0x94, 0x9f),
            line_height: (font.size * 1.6).round(),
            font,
        }
    }

    /// The colour of a token.
    pub fn color(&self, kind: TokenKind) -> Color32 {
        match kind {
            TokenKind::Keyword => self.keyword,
            TokenKind::String => self.string,
            TokenKind::Number => self.number,
            TokenKind::Comment => self.comment,
            TokenKind::Function => self.function,
            TokenKind::Operator => self.operator,
            TokenKind::Variable => self.variable,
            TokenKind::Identifier | TokenKind::QuotedIdentifier | TokenKind::Punctuation => self.text,
        }
    }

    /// A key that changes whenever anything affecting text layout changes.
    pub(crate) fn layout_key(&self) -> u64 {
        let colors = [
            self.text,
            self.keyword,
            self.string,
            self.number,
            self.comment,
            self.function,
            self.operator,
            self.variable,
        ];
        crate::text::hash_of(&(colors, &self.font, self.line_height.to_bits()))
    }
}

impl Default for EditorStyle {
    fn default() -> Self {
        Self::charcoal()
    }
}
