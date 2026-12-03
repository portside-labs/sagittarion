//! MySQL errors → [`DbError`].

use sag_core::DbError;

/// The server's error number, if `e` is a server error.
pub fn server_code(e: &mysql_async::Error) -> Option<u16> {
    match e {
        mysql_async::Error::Server(s) => Some(s.code),
        _ => None,
    }
}

/// Converts a driver error. Server errors become [`DbError`] with `code` = `number (SQLSTATE)` and, for
/// syntax errors, the position the server points at in `sql`.
pub fn convert(e: mysql_async::Error, sql: Option<&str>) -> anyhow::Error {
    match e {
        mysql_async::Error::Server(s) => {
            let position = sql.and_then(|q| syntax_error_position(&s.message, q));
            DbError {
                code: Some(if s.state.is_empty() { s.code.to_string() } else { format!("{} ({})", s.code, s.state) }),
                message: s.message,
                detail: None,
                hint: None,
                position,
            }
            .into()
        }
        other => anyhow::anyhow!("{}", innermost(&other)),
    }
}

/// The most specific message in an error chain: mysql_async repeats each cause in its own message.
fn innermost(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cur = e;
    loop {
        // `io::Error::source` skips the wrapped error itself.
        let next = match cur.downcast_ref::<std::io::Error>().and_then(|io| io.get_ref()) {
            Some(inner) => Some(inner as &(dyn std::error::Error + 'static)),
            None => cur.source(),
        };
        match next {
            Some(n) => cur = n,
            None => return cur.to_string(),
        }
    }
}

/// `... near 'FRM t' at line 1` → the 1-based character position of `FRM t` in `sql`.
pub fn syntax_error_position(message: &str, sql: &str) -> Option<usize> {
    let end = message.rfind("' at line ")?;
    let line: usize = {
        let rest = &message[end + "' at line ".len()..];
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        rest[..digits].parse().ok()?
    };
    let start = message[..end].find("near '")? + "near '".len();
    let snippet = &message[start..end];
    // Byte offset of the start of `line` (1-based).
    let mut line_start = 0usize;
    for _ in 1..line {
        line_start += sql[line_start..].find('\n')? + 1;
    }
    let byte = if snippet.is_empty() {
        // The statement ended where more was expected.
        sql.trim_end().len()
    } else {
        // The server quotes at most 80 characters; match on a prefix that survived.
        let probe: String = snippet.chars().take(40).collect();
        line_start + sql[line_start..].find(probe.as_str())?
    };
    Some(sql[..byte].chars().count() + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_syntax_error_positions() {
        let m = "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server \
                 version for the right syntax to use near 'FRM t' at line 1";
        assert_eq!(syntax_error_position(m, "SELECT 1 FRM t"), Some(10));
        let m = "You have an error in your SQL syntax; check the manual that corresponds to your MariaDB server \
                 version for the right syntax to use near 'FRM t' at line 2";
        assert_eq!(syntax_error_position(m, "SELECT 'é',\n  1 FRM t"), Some(17));
        let m = "You have an error in your SQL syntax; ... near '' at line 1";
        assert_eq!(syntax_error_position(m, "SELECT * FROM"), Some(14));
        assert_eq!(syntax_error_position("Table 'x.y' doesn't exist", "SELECT * FROM y"), None);
    }

    #[test]
    fn converts_server_errors() {
        let e = mysql_async::Error::Server(mysql_async::ServerError {
            code: 1146,
            message: "Table 'db.nope' doesn't exist".into(),
            state: "42S02".into(),
        });
        let any = convert(e, Some("SELECT * FROM nope"));
        let db = any.downcast_ref::<DbError>().unwrap();
        assert_eq!(db.code.as_deref(), Some("1146 (42S02)"));
        assert_eq!(db.message, "Table 'db.nope' doesn't exist");
        assert_eq!(db.position, None);
        let io = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other("connection reset")));
        assert_eq!(convert(io, None).to_string(), "connection reset");
    }
}
