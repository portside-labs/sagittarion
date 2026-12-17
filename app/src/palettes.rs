// The dark themes and code colours are generated from the original app's styles.css ([data-theme] and [data-syntax]
// blocks), with the secondary text and comment colours raised for contrast against each theme's background (see
// `tests::text_contrast` in theme.rs). The light themes and the light code colours are drawn to the same contrast
// targets. Edit with care.

use egui::Color32;

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// A theme's surfaces, lines and text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    pub bg: Color32,
    pub bg_elev: Color32,
    pub bg_panel: Color32,
    pub bg_titlebar: Color32,
    pub bg_editor: Color32,
    pub bg_hover: Color32,
    pub bg_active: Color32,
    pub bg_input: Color32,
    pub bg_fill_hover: Color32,
    pub bg_fill_press: Color32,
    pub bg_fill_selected: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub border_focus: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    pub text_faint: Color32,
    pub text_dim: Color32,
    pub line_number: Color32,
    pub code_text: Color32,
    pub tree_text_strong: Color32,
    pub tree_text: Color32,
    pub tree_meta: Color32,
    pub tree_heading: Color32,
    pub scrollbar: Color32,
    pub scrollbar_hover: Color32,
    pub bg_selected: Color32,
}

/// Code colours.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Syntax {
    pub keyword: Color32,
    pub string: Color32,
    pub number: Color32,
    pub comment: Color32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeId {
    #[default]
    Charcoal,
    Cobalt,
    Midnight,
    Plum,
    Moss,
    Umber,
    Paper,
    Mist,
    Sand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyntaxId {
    Blossom,
    Twilight,
    Iris,
    Meadow,
    Ember,
    Classic,
    Ocean,
    Mono,
}

impl ThemeId {
    pub const DARK: [ThemeId; 6] =
        [ThemeId::Charcoal, ThemeId::Cobalt, ThemeId::Midnight, ThemeId::Plum, ThemeId::Moss, ThemeId::Umber];
    pub const LIGHT: [ThemeId; 3] = [ThemeId::Paper, ThemeId::Mist, ThemeId::Sand];
    #[cfg(test)]
    pub const ALL: [ThemeId; 9] = [
        ThemeId::Charcoal,
        ThemeId::Cobalt,
        ThemeId::Midnight,
        ThemeId::Plum,
        ThemeId::Moss,
        ThemeId::Umber,
        ThemeId::Paper,
        ThemeId::Mist,
        ThemeId::Sand,
    ];

    /// Dark text on a light background.
    pub fn is_light(self) -> bool {
        matches!(self, ThemeId::Paper | ThemeId::Mist | ThemeId::Sand)
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemeId::Charcoal => "Charcoal",
            ThemeId::Cobalt => "Cobalt",
            ThemeId::Midnight => "Midnight",
            ThemeId::Plum => "Plum",
            ThemeId::Moss => "Moss",
            ThemeId::Umber => "Umber",
            ThemeId::Paper => "Paper",
            ThemeId::Mist => "Mist",
            ThemeId::Sand => "Sand",
        }
    }

    /// The theme's own code colours.
    pub fn syntax(self) -> SyntaxId {
        match self {
            ThemeId::Charcoal => SyntaxId::Blossom,
            ThemeId::Cobalt => SyntaxId::Blossom,
            ThemeId::Midnight => SyntaxId::Twilight,
            ThemeId::Plum => SyntaxId::Iris,
            ThemeId::Moss => SyntaxId::Meadow,
            ThemeId::Umber => SyntaxId::Ember,
            ThemeId::Paper => SyntaxId::Blossom,
            ThemeId::Mist => SyntaxId::Ocean,
            ThemeId::Sand => SyntaxId::Ember,
        }
    }

    pub fn palette(self) -> Palette {
        match self {
            ThemeId::Charcoal => Palette {
                bg: rgb(0x0f, 0x0f, 0x0f),
                bg_elev: rgb(0x18, 0x18, 0x18),
                bg_panel: rgb(0x12, 0x12, 0x12),
                bg_titlebar: rgb(0x14, 0x14, 0x14),
                bg_editor: rgb(0x0f, 0x0f, 0x0f),
                bg_hover: rgb(0x1a, 0x1a, 0x1a),
                bg_active: rgb(0x1d, 0x1d, 0x1d),
                bg_input: rgb(0x0c, 0x0c, 0x0c),
                bg_fill_hover: rgb(0x24, 0x24, 0x24),
                bg_fill_press: rgb(0x29, 0x29, 0x29),
                bg_fill_selected: rgb(0x26, 0x26, 0x26),
                border: rgb(0x1d, 0x1d, 0x1d),
                border_strong: rgb(0x27, 0x27, 0x27),
                border_focus: rgb(0x42, 0x42, 0x42),
                text: rgb(0xf9, 0xfa, 0xff),
                text_muted: rgb(0xda, 0xdc, 0xe4),
                text_faint: rgb(0xab, 0xad, 0xb6),
                text_dim: rgb(0x83, 0x85, 0x8e),
                line_number: rgb(0x74, 0x76, 0x7d),
                code_text: rgb(0xea, 0xeb, 0xf0),
                tree_text_strong: rgb(0xf8, 0xf9, 0xfe),
                tree_text: rgb(0xdd, 0xe0, 0xe8),
                tree_meta: rgb(0x9a, 0x9c, 0xa5),
                tree_heading: rgb(0xab, 0xad, 0xb5),
                scrollbar: rgb(0x3a, 0x3e, 0x47),
                scrollbar_hover: rgb(0x4a, 0x4f, 0x5a),
                bg_selected: rgb(0x26, 0x2a, 0x33),
            },
            ThemeId::Cobalt => Palette {
                bg: rgb(0x18, 0x19, 0x1c),
                bg_elev: rgb(0x20, 0x21, 0x26),
                bg_panel: rgb(0x1a, 0x1b, 0x1f),
                bg_titlebar: rgb(0x1c, 0x1d, 0x21),
                bg_editor: rgb(0x18, 0x19, 0x1c),
                bg_hover: rgb(0x22, 0x23, 0x28),
                bg_active: rgb(0x25, 0x26, 0x2c),
                bg_input: rgb(0x17, 0x17, 0x1a),
                bg_fill_hover: rgb(0x2c, 0x2d, 0x33),
                bg_fill_press: rgb(0x31, 0x32, 0x38),
                bg_fill_selected: rgb(0x2e, 0x2f, 0x36),
                border: rgb(0x25, 0x26, 0x2c),
                border_strong: rgb(0x2f, 0x30, 0x37),
                border_focus: rgb(0x4a, 0x4c, 0x55),
                text: rgb(0xf9, 0xfa, 0xff),
                text_muted: rgb(0xe4, 0xe6, 0xec),
                text_faint: rgb(0xb2, 0xb4, 0xbd),
                text_dim: rgb(0x8a, 0x8c, 0x94),
                line_number: rgb(0x7a, 0x7c, 0x83),
                code_text: rgb(0xf3, 0xf4, 0xf9),
                tree_text_strong: rgb(0xf8, 0xf9, 0xfe),
                tree_text: rgb(0xe7, 0xea, 0xf0),
                tree_meta: rgb(0xa2, 0xa3, 0xac),
                tree_heading: rgb(0xb2, 0xb4, 0xbd),
                scrollbar: rgb(0x3a, 0x3e, 0x47),
                scrollbar_hover: rgb(0x4a, 0x4f, 0x5a),
                bg_selected: rgb(0x26, 0x2a, 0x33),
            },
            ThemeId::Midnight => Palette {
                bg: rgb(0x10, 0x12, 0x22),
                bg_elev: rgb(0x18, 0x1a, 0x2c),
                bg_panel: rgb(0x12, 0x14, 0x24),
                bg_titlebar: rgb(0x14, 0x16, 0x27),
                bg_editor: rgb(0x10, 0x12, 0x22),
                bg_hover: rgb(0x1a, 0x1c, 0x2e),
                bg_active: rgb(0x1d, 0x1f, 0x32),
                bg_input: rgb(0x0f, 0x10, 0x20),
                bg_fill_hover: rgb(0x23, 0x26, 0x3b),
                bg_fill_press: rgb(0x28, 0x2b, 0x41),
                bg_fill_selected: rgb(0x25, 0x28, 0x3d),
                border: rgb(0x1d, 0x1f, 0x32),
                border_strong: rgb(0x26, 0x29, 0x3e),
                border_focus: rgb(0x40, 0x44, 0x60),
                text: rgb(0xf7, 0xf9, 0xff),
                text_muted: rgb(0xdd, 0xe0, 0xeb),
                text_faint: rgb(0xad, 0xaf, 0xbc),
                text_dim: rgb(0x85, 0x87, 0x94),
                line_number: rgb(0x76, 0x78, 0x84),
                code_text: rgb(0xec, 0xee, 0xfb),
                tree_text_strong: rgb(0xf6, 0xf8, 0xff),
                tree_text: rgb(0xe0, 0xe4, 0xef),
                tree_meta: rgb(0x9c, 0x9f, 0xaa),
                tree_heading: rgb(0xad, 0xaf, 0xbb),
                scrollbar: rgb(0x39, 0x3c, 0x54),
                scrollbar_hover: rgb(0x49, 0x4d, 0x66),
                bg_selected: rgb(0x25, 0x28, 0x3f),
            },
            ThemeId::Plum => Palette {
                bg: rgb(0x1b, 0x12, 0x1e),
                bg_elev: rgb(0x24, 0x1a, 0x28),
                bg_panel: rgb(0x1e, 0x14, 0x21),
                bg_titlebar: rgb(0x20, 0x16, 0x23),
                bg_editor: rgb(0x1b, 0x12, 0x1e),
                bg_hover: rgb(0x26, 0x1b, 0x2a),
                bg_active: rgb(0x2a, 0x1e, 0x2d),
                bg_input: rgb(0x1a, 0x10, 0x1c),
                bg_fill_hover: rgb(0x31, 0x25, 0x35),
                bg_fill_press: rgb(0x37, 0x29, 0x3b),
                bg_fill_selected: rgb(0x33, 0x27, 0x37),
                border: rgb(0x2a, 0x1e, 0x2d),
                border_strong: rgb(0x35, 0x28, 0x39),
                border_focus: rgb(0x53, 0x42, 0x58),
                text: rgb(0xff, 0xf7, 0xff),
                text_muted: rgb(0xe7, 0xdf, 0xe9),
                text_faint: rgb(0xb8, 0xae, 0xb9),
                text_dim: rgb(0x8f, 0x87, 0x90),
                line_number: rgb(0x7f, 0x77, 0x80),
                code_text: rgb(0xf6, 0xee, 0xf7),
                tree_text_strong: rgb(0xff, 0xf6, 0xff),
                tree_text: rgb(0xec, 0xe3, 0xed),
                tree_meta: rgb(0xa6, 0x9e, 0xa7),
                tree_heading: rgb(0xb6, 0xaf, 0xb8),
                scrollbar: rgb(0x46, 0x38, 0x4b),
                scrollbar_hover: rgb(0x58, 0x49, 0x5c),
                bg_selected: rgb(0x32, 0x24, 0x36),
            },
            ThemeId::Moss => Palette {
                bg: rgb(0x10, 0x19, 0x11),
                bg_elev: rgb(0x17, 0x21, 0x19),
                bg_panel: rgb(0x11, 0x1b, 0x13),
                bg_titlebar: rgb(0x13, 0x1d, 0x15),
                bg_editor: rgb(0x10, 0x19, 0x11),
                bg_hover: rgb(0x19, 0x23, 0x1b),
                bg_active: rgb(0x1b, 0x26, 0x1d),
                bg_input: rgb(0x0e, 0x17, 0x10),
                bg_fill_hover: rgb(0x22, 0x2e, 0x24),
                bg_fill_press: rgb(0x26, 0x33, 0x28),
                bg_fill_selected: rgb(0x23, 0x30, 0x26),
                border: rgb(0x1b, 0x26, 0x1d),
                border_strong: rgb(0x24, 0x31, 0x27),
                border_focus: rgb(0x3d, 0x4e, 0x40),
                text: rgb(0xf3, 0xfe, 0xf5),
                text_muted: rgb(0xdc, 0xe6, 0xdd),
                text_faint: rgb(0xab, 0xb5, 0xad),
                text_dim: rgb(0x83, 0x8d, 0x84),
                line_number: rgb(0x74, 0x7d, 0x75),
                code_text: rgb(0xea, 0xf5, 0xec),
                tree_text_strong: rgb(0xf2, 0xfd, 0xf4),
                tree_text: rgb(0xdf, 0xea, 0xe0),
                tree_meta: rgb(0x9b, 0xa4, 0x9d),
                tree_heading: rgb(0xab, 0xb5, 0xad),
                scrollbar: rgb(0x35, 0x42, 0x37),
                scrollbar_hover: rgb(0x45, 0x53, 0x48),
                bg_selected: rgb(0x21, 0x2e, 0x23),
            },
            ThemeId::Umber => Palette {
                bg: rgb(0x1d, 0x14, 0x0d),
                bg_elev: rgb(0x26, 0x1c, 0x13),
                bg_panel: rgb(0x1f, 0x16, 0x0e),
                bg_titlebar: rgb(0x21, 0x18, 0x10),
                bg_editor: rgb(0x1d, 0x14, 0x0d),
                bg_hover: rgb(0x28, 0x1e, 0x15),
                bg_active: rgb(0x2b, 0x21, 0x18),
                bg_input: rgb(0x1b, 0x12, 0x0b),
                bg_fill_hover: rgb(0x33, 0x28, 0x1e),
                bg_fill_press: rgb(0x38, 0x2c, 0x22),
                bg_fill_selected: rgb(0x35, 0x2a, 0x20),
                border: rgb(0x2b, 0x21, 0x18),
                border_strong: rgb(0x36, 0x2a, 0x20),
                border_focus: rgb(0x55, 0x45, 0x38),
                text: rgb(0xff, 0xf8, 0xed),
                text_muted: rgb(0xea, 0xe1, 0xd6),
                text_faint: rgb(0xbb, 0xb0, 0xa6),
                text_dim: rgb(0x93, 0x88, 0x7f),
                line_number: rgb(0x82, 0x78, 0x70),
                code_text: rgb(0xfa, 0xf0, 0xe5),
                tree_text_strong: rgb(0xff, 0xf7, 0xec),
                tree_text: rgb(0xef, 0xe5, 0xda),
                tree_meta: rgb(0xa9, 0xa0, 0x96),
                tree_heading: rgb(0xba, 0xb0, 0xa6),
                scrollbar: rgb(0x48, 0x3b, 0x30),
                scrollbar_hover: rgb(0x5a, 0x4c, 0x41),
                bg_selected: rgb(0x34, 0x27, 0x1d),
            },
            ThemeId::Paper => Palette {
                bg: rgb(0xf7, 0xf7, 0xf8),
                bg_elev: rgb(0xff, 0xff, 0xff),
                bg_panel: rgb(0xf0, 0xf0, 0xf2),
                bg_titlebar: rgb(0xeb, 0xeb, 0xed),
                bg_editor: rgb(0xff, 0xff, 0xff),
                bg_hover: rgb(0xea, 0xea, 0xed),
                bg_active: rgb(0xe3, 0xe3, 0xe7),
                bg_input: rgb(0xff, 0xff, 0xff),
                bg_fill_hover: rgb(0xe8, 0xe8, 0xec),
                bg_fill_press: rgb(0xdd, 0xdd, 0xe2),
                bg_fill_selected: rgb(0xe1, 0xe1, 0xe6),
                border: rgb(0xe4, 0xe4, 0xe8),
                border_strong: rgb(0xd3, 0xd3, 0xd9),
                border_focus: rgb(0xa6, 0xa7, 0xb0),
                text: rgb(0x11, 0x12, 0x16),
                text_muted: rgb(0x25, 0x26, 0x2d),
                text_faint: rgb(0x48, 0x49, 0x52),
                text_dim: rgb(0x65, 0x67, 0x70),
                line_number: rgb(0x75, 0x77, 0x7f),
                code_text: rgb(0x16, 0x17, 0x1c),
                tree_text_strong: rgb(0x0d, 0x0e, 0x12),
                tree_text: rgb(0x25, 0x26, 0x2d),
                tree_meta: rgb(0x4f, 0x51, 0x5b),
                tree_heading: rgb(0x48, 0x49, 0x52),
                scrollbar: rgb(0xc3, 0xc5, 0xcc),
                scrollbar_hover: rgb(0xa7, 0xaa, 0xb3),
                bg_selected: rgb(0xdd, 0xe1, 0xea),
            },
            ThemeId::Mist => Palette {
                bg: rgb(0xf4, 0xf6, 0xfa),
                bg_elev: rgb(0xff, 0xff, 0xff),
                bg_panel: rgb(0xec, 0xef, 0xf5),
                bg_titlebar: rgb(0xe7, 0xea, 0xf1),
                bg_editor: rgb(0xfb, 0xfc, 0xfe),
                bg_hover: rgb(0xe6, 0xe9, 0xf0),
                bg_active: rgb(0xde, 0xe2, 0xeb),
                bg_input: rgb(0xff, 0xff, 0xff),
                bg_fill_hover: rgb(0xe3, 0xe7, 0xef),
                bg_fill_press: rgb(0xd7, 0xdc, 0xe7),
                bg_fill_selected: rgb(0xdb, 0xe0, 0xea),
                border: rgb(0xdf, 0xe3, 0xeb),
                border_strong: rgb(0xcd, 0xd3, 0xdf),
                border_focus: rgb(0x9e, 0xa7, 0xba),
                text: rgb(0x0e, 0x12, 0x20),
                text_muted: rgb(0x21, 0x25, 0x33),
                text_faint: rgb(0x43, 0x48, 0x5a),
                text_dim: rgb(0x60, 0x67, 0x7a),
                line_number: rgb(0x70, 0x76, 0x87),
                code_text: rgb(0x13, 0x18, 0x29),
                tree_text_strong: rgb(0x0b, 0x0f, 0x1c),
                tree_text: rgb(0x21, 0x25, 0x33),
                tree_meta: rgb(0x4b, 0x51, 0x64),
                tree_heading: rgb(0x43, 0x48, 0x5a),
                scrollbar: rgb(0xbe, 0xc5, 0xd3),
                scrollbar_hover: rgb(0xa2, 0xab, 0xbd),
                bg_selected: rgb(0xd6, 0xde, 0xee),
            },
            ThemeId::Sand => Palette {
                bg: rgb(0xf8, 0xf5, 0xef),
                bg_elev: rgb(0xff, 0xfd, 0xf9),
                bg_panel: rgb(0xf1, 0xec, 0xe3),
                bg_titlebar: rgb(0xec, 0xe6, 0xdb),
                bg_editor: rgb(0xfd, 0xfb, 0xf7),
                bg_hover: rgb(0xeb, 0xe5, 0xda),
                bg_active: rgb(0xe4, 0xdd, 0xd0),
                bg_input: rgb(0xff, 0xfd, 0xf9),
                bg_fill_hover: rgb(0xe8, 0xe1, 0xd5),
                bg_fill_press: rgb(0xdd, 0xd5, 0xc7),
                bg_fill_selected: rgb(0xe1, 0xd9, 0xcc),
                border: rgb(0xe5, 0xdf, 0xd4),
                border_strong: rgb(0xd6, 0xce, 0xc0),
                border_focus: rgb(0xad, 0xa3, 0x92),
                text: rgb(0x1c, 0x16, 0x0f),
                text_muted: rgb(0x2b, 0x24, 0x1c),
                text_faint: rgb(0x50, 0x47, 0x3c),
                text_dim: rgb(0x70, 0x65, 0x59),
                line_number: rgb(0x7e, 0x74, 0x68),
                code_text: rgb(0x21, 0x1a, 0x12),
                tree_text_strong: rgb(0x18, 0x12, 0x0b),
                tree_text: rgb(0x2b, 0x24, 0x1c),
                tree_meta: rgb(0x59, 0x4f, 0x44),
                tree_heading: rgb(0x50, 0x47, 0x3c),
                scrollbar: rgb(0xcb, 0xc2, 0xb4),
                scrollbar_hover: rgb(0xb2, 0xa8, 0x98),
                bg_selected: rgb(0xe6, 0xdc, 0xcb),
            },
        }
    }
}

impl SyntaxId {
    pub const ALL: [SyntaxId; 8] = [
        SyntaxId::Blossom,
        SyntaxId::Twilight,
        SyntaxId::Iris,
        SyntaxId::Meadow,
        SyntaxId::Ember,
        SyntaxId::Classic,
        SyntaxId::Ocean,
        SyntaxId::Mono,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SyntaxId::Blossom => "Blossom",
            SyntaxId::Twilight => "Twilight",
            SyntaxId::Iris => "Iris",
            SyntaxId::Meadow => "Meadow",
            SyntaxId::Ember => "Ember",
            SyntaxId::Classic => "Classic",
            SyntaxId::Ocean => "Ocean",
            SyntaxId::Mono => "Mono",
        }
    }

    /// The colours for a dark background, or with `light`, deeper ones of the same hues for a light background.
    pub fn colors(self, light: bool) -> Syntax {
        if light {
            return self.light_colors();
        }
        match self {
            SyntaxId::Blossom => Syntax {
                keyword: rgb(0xe6, 0x8c, 0xc6),
                string: rgb(0xe5, 0xa3, 0x67),
                number: rgb(0xe5, 0xa3, 0x67),
                comment: rgb(0x8e, 0x90, 0x97),
            },
            SyntaxId::Twilight => Syntax {
                keyword: rgb(0xc5, 0xa8, 0xff),
                string: rgb(0xab, 0xdd, 0x84),
                number: rgb(0xff, 0xb0, 0x76),
                comment: rgb(0x86, 0x8f, 0xb5),
            },
            SyntaxId::Iris => Syntax {
                keyword: rgb(0xd7, 0xb2, 0xfd),
                string: rgb(0xfe, 0xce, 0x86),
                number: rgb(0xfc, 0xb3, 0xbb),
                comment: rgb(0x94, 0x8d, 0xa5),
            },
            SyntaxId::Meadow => Syntax {
                keyword: rgb(0xe9, 0xac, 0xd6),
                string: rgb(0xda, 0xd3, 0x86),
                number: rgb(0xf8, 0xa8, 0x85),
                comment: rgb(0x84, 0x94, 0x89),
            },
            SyntaxId::Ember => Syntax {
                keyword: rgb(0xff, 0x99, 0x78),
                string: rgb(0xca, 0xd3, 0x7a),
                number: rgb(0xe8, 0xa6, 0xc8),
                comment: rgb(0xa1, 0x94, 0x86),
            },
            SyntaxId::Classic => Syntax {
                keyword: rgb(0xd8, 0x82, 0xf1),
                string: rgb(0xa4, 0xd3, 0x81),
                number: rgb(0xe3, 0xa7, 0x6e),
                comment: rgb(0x95, 0x9a, 0xa5),
            },
            SyntaxId::Ocean => Syntax {
                keyword: rgb(0x73, 0xc5, 0xff),
                string: rgb(0x87, 0xe4, 0xc6),
                number: rgb(0xff, 0xd7, 0x83),
                comment: rgb(0x81, 0x92, 0xa5),
            },
            SyntaxId::Mono => Syntax {
                keyword: rgb(0xf9, 0xfa, 0xfd),
                string: rgb(0xa9, 0xab, 0xb5),
                number: rgb(0xa9, 0xab, 0xb5),
                comment: rgb(0x8e, 0x90, 0x98),
            },
        }
    }

    fn light_colors(self) -> Syntax {
        match self {
            SyntaxId::Blossom => Syntax {
                keyword: rgb(0xb4, 0x23, 0x7e),
                string: rgb(0xa7, 0x5a, 0x12),
                number: rgb(0xa7, 0x5a, 0x12),
                comment: rgb(0x67, 0x6a, 0x74),
            },
            SyntaxId::Twilight => Syntax {
                keyword: rgb(0x6b, 0x3f, 0xd4),
                string: rgb(0x3f, 0x7d, 0x1e),
                number: rgb(0xb2, 0x56, 0x0f),
                comment: rgb(0x5d, 0x66, 0x90),
            },
            SyntaxId::Iris => Syntax {
                keyword: rgb(0x8a, 0x3f, 0xd1),
                string: rgb(0x9a, 0x62, 0x00),
                number: rgb(0xc0, 0x39, 0x4f),
                comment: rgb(0x6c, 0x65, 0x80),
            },
            SyntaxId::Meadow => Syntax {
                keyword: rgb(0xa8, 0x33, 0x7f),
                string: rgb(0x6f, 0x6a, 0x00),
                number: rgb(0xb4, 0x50, 0x1f),
                comment: rgb(0x5b, 0x6d, 0x60),
            },
            SyntaxId::Ember => Syntax {
                keyword: rgb(0xc2, 0x45, 0x1c),
                string: rgb(0x5f, 0x70, 0x10),
                number: rgb(0xa8, 0x3f, 0x7d),
                comment: rgb(0x74, 0x68, 0x5a),
            },
            SyntaxId::Classic => Syntax {
                keyword: rgb(0xa6, 0x26, 0xa4),
                string: rgb(0x3b, 0x81, 0x3b),
                number: rgb(0x98, 0x68, 0x01),
                comment: rgb(0x65, 0x6a, 0x75),
            },
            SyntaxId::Ocean => Syntax {
                keyword: rgb(0x0b, 0x6f, 0xc2),
                string: rgb(0x11, 0x80, 0x6a),
                number: rgb(0xa3, 0x64, 0x00),
                comment: rgb(0x5b, 0x6c, 0x80),
            },
            SyntaxId::Mono => Syntax {
                keyword: rgb(0x11, 0x12, 0x16),
                string: rgb(0x5a, 0x5c, 0x66),
                number: rgb(0x5a, 0x5c, 0x66),
                comment: rgb(0x68, 0x6a, 0x73),
            },
        }
    }
}
