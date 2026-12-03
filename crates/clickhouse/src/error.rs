//! ClickHouse exception text → [`DbError`].
//!
//! The server reports errors as `Code: 62. DB::Exception: Syntax error: failed at position 8 ('FRM'):
//! FRM t. Expected one of: ... (SYNTAX_ERROR) (version 24.8.14.39 (official build))`, in the body of a
//! non-200 response, or at the end of a stream that already started.

use sag_core::DbError;

/// Whether a line of output is (or ends with) an exception the server appended to a stream.
pub fn find_exception(line: &[u8]) -> Option<usize> {
    let pos = memchr::memmem::find(line, b"DB::Exception")?;
    // Prefer the `Code: N.` that precedes it.
    let head = &line[..pos];
    match memchr::memmem::rfind(head, b"Code: ") {
        Some(c) => Some(c),
        None => Some(pos),
    }
}

/// Parses exception text. `statement` is the query as sent, to turn the byte offset the server reports
/// into a character position.
pub fn parse_exception(text: &str, statement: Option<&str>) -> DbError {
    let mut t = text.trim();
    let mut number: Option<&str> = None;
    if let Some(rest) = t.strip_prefix("Code: ") {
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if end > 0 {
            number = Some(&rest[..end]);
            t = rest[end..].trim_start_matches('.').trim_start();
        }
    }
    if let Some(rest) = t.strip_prefix("DB::Exception:") {
        t = rest.trim_start();
    }
    // `(version 24.8.14.39 (official build))` at the end.
    if let Some(i) = t.rfind(" (version ") {
        t = t[..i].trim_end();
    }
    // `(SYNTAX_ERROR)` at the end: the error's name.
    let mut name: Option<&str> = None;
    if t.ends_with(')')
        && let Some(open) = t.rfind(" (")
    {
        let candidate = &t[open + 2..t.len() - 1];
        if !candidate.is_empty() && candidate.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            name = Some(candidate);
            t = t[..open].trim_end();
        }
    }
    // Syntax errors list every token the parser expected; that goes to the detail.
    let mut detail = None;
    if let Some(i) = t.find(" Expected one of: ").or_else(|| t.find(" Expected "))
        && t.starts_with("Syntax error")
    {
        detail = Some(t[i + 1..].trim_end_matches('.').to_string());
        t = t[..i].trim_end();
    }
    let message = t.trim_end_matches('.').to_string();
    let code = match (number, name) {
        (Some(n), Some(nm)) => Some(format!("{n} ({nm})")),
        (Some(n), None) => Some(n.to_string()),
        (None, Some(nm)) => Some(nm.to_string()),
        (None, None) => None,
    };
    let position = byte_position(&message).and_then(|p| match statement {
        Some(s) => char_position(s, p),
        None => Some(p),
    });
    DbError { message, code, detail, hint: None, position }
}

/// `failed at position N` (1-based byte offset).
fn byte_position(message: &str) -> Option<usize> {
    let i = message.find("failed at position ")?;
    let rest = &message[i + "failed at position ".len()..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// A 1-based byte offset into `s` as a 1-based character position.
fn char_position(s: &str, byte_pos: usize) -> Option<usize> {
    if byte_pos == 0 {
        return None;
    }
    let offset = (byte_pos - 1).min(s.len());
    let mut idx = offset;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    Some(s[..idx].chars().count() + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_syntax_error() {
        let text = "Code: 62. DB::Exception: Syntax error: failed at position 8 ('FRM'): FRM t. Expected one of: \
                    token, Comma, FROM. (SYNTAX_ERROR) (version 24.8.14.39 (official build))\n";
        let e = parse_exception(text, Some("SELECT FRM t"));
        assert_eq!(e.code.as_deref(), Some("62 (SYNTAX_ERROR)"));
        assert_eq!(e.message, "Syntax error: failed at position 8 ('FRM'): FRM t");
        assert_eq!(e.detail.as_deref(), Some("Expected one of: token, Comma, FROM"));
        assert_eq!(e.position, Some(8));
    }

    #[test]
    fn position_counts_characters() {
        let e = parse_exception(
            "Code: 62. DB::Exception: Syntax error: failed at position 12 ('x'): x. (SYNTAX_ERROR)",
            Some("SELECT 'é' x"),
        );
        // 'é' is two bytes: byte 12 is character 11.
        assert_eq!(e.position, Some(11));
    }

    #[test]
    fn parses_plain_errors() {
        let e = parse_exception(
            "Code: 60. DB::Exception: Unknown table expression identifier 'nope' in scope SELECT * FROM nope. \
             (UNKNOWN_TABLE) (version 24.8.14.39 (official build))",
            None,
        );
        assert_eq!(e.code.as_deref(), Some("60 (UNKNOWN_TABLE)"));
        assert_eq!(e.message, "Unknown table expression identifier 'nope' in scope SELECT * FROM nope");
        assert_eq!(e.position, None);
        let e = parse_exception(
            "Code: 516. DB::Exception: default: Authentication failed: password is incorrect, or there is no user with such name. (AUTHENTICATION_FAILED) (version 24.8.14.39 (official build))",
            None,
        );
        assert_eq!(e.code.as_deref(), Some("516 (AUTHENTICATION_FAILED)"));
        assert!(e.message.starts_with("default: Authentication failed"));
        let e = parse_exception("something odd", None);
        assert_eq!(e.message, "something odd");
        assert_eq!(e.code, None);
    }

    #[test]
    fn finds_exceptions_in_lines() {
        assert_eq!(find_exception(b"Code: 395. DB::Exception: boom"), Some(0));
        assert_eq!(find_exception(b"12\tCode: 395. DB::Exception: boom"), Some(3));
        assert_eq!(find_exception(b"12\tfine"), None);
    }
}
