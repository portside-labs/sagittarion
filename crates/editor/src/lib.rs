//! sag-editor: Sagittarion's SQL editor widget.
//!
//! [`SqlEditor`] is the editor (highlighting, gutter, run keys, auto-indent, comment toggling, bracket
//! pairing, completion, an error marker, find/replace); [`code_view`] shows highlighted read-only code;
//! [`highlight`] is the lexer on its own.

mod complete;
mod doc;
mod edit;
mod editor;
mod find;
mod lexer;
mod style;
pub mod text;
mod undo;

pub use complete::{CompletionItem, CompletionKind, CompletionSource};
pub use editor::{EditorOutput, RunRequest, SqlEditor, block_at, code_view, insert_at_cursor, set_cursor};
pub use lexer::{TokenKind, highlight};
pub use sag_core::dialect::KeywordCase;
pub use style::EditorStyle;
