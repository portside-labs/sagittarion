//! Splitting a command line into arguments the way `redis-cli` does (`sdssplitargs`).

use sag_core::DbError;

/// Splits `line` into arguments. Double quotes take `\n \r \t \b \a \\ \" \xHH` escapes; single quotes only
/// `\'`. A closing quote must be followed by white space or the end of the line.
pub fn split_args(line: &str) -> Result<Vec<Vec<u8>>, DbError> {
    let b = line.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        while i < n && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            return Ok(out);
        }
        let mut cur: Vec<u8> = Vec::new();
        let mut in_dq = false;
        let mut in_sq = false;
        let mut quote_start = 0;
        loop {
            let c = b.get(i).copied();
            if in_dq {
                match c {
                    None => return Err(err("unterminated double quote", quote_start, line)),
                    Some(b'\\')
                        if b.get(i + 1) == Some(&b'x')
                            && hex(b.get(i + 2)).is_some()
                            && hex(b.get(i + 3)).is_some() =>
                    {
                        cur.push(hex(b.get(i + 2)).unwrap() * 16 + hex(b.get(i + 3)).unwrap());
                        i += 4;
                    }
                    Some(b'\\') if i + 1 < n => {
                        let e = b[i + 1];
                        cur.push(match e {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'b' => 8,
                            b'a' => 7,
                            other => other,
                        });
                        i += 2;
                    }
                    Some(b'"') => {
                        if i + 1 < n && !b[i + 1].is_ascii_whitespace() {
                            return Err(err("a closing quote must be followed by a space", i, line));
                        }
                        i += 1;
                        break;
                    }
                    Some(ch) => {
                        cur.push(ch);
                        i += 1;
                    }
                }
            } else if in_sq {
                match c {
                    None => return Err(err("unterminated single quote", quote_start, line)),
                    Some(b'\\') if b.get(i + 1) == Some(&b'\'') => {
                        cur.push(b'\'');
                        i += 2;
                    }
                    Some(b'\'') => {
                        if i + 1 < n && !b[i + 1].is_ascii_whitespace() {
                            return Err(err("a closing quote must be followed by a space", i, line));
                        }
                        i += 1;
                        break;
                    }
                    Some(ch) => {
                        cur.push(ch);
                        i += 1;
                    }
                }
            } else {
                match c {
                    None => break,
                    Some(ch) if ch.is_ascii_whitespace() => break,
                    Some(b'"') => {
                        in_dq = true;
                        quote_start = i;
                        i += 1;
                    }
                    Some(b'\'') => {
                        in_sq = true;
                        quote_start = i;
                        i += 1;
                    }
                    Some(ch) => {
                        cur.push(ch);
                        i += 1;
                    }
                }
            }
        }
        out.push(cur);
    }
}

fn hex(c: Option<&u8>) -> Option<u8> {
    match c? {
        c @ b'0'..=b'9' => Some(c - b'0'),
        c @ b'a'..=b'f' => Some(c - b'a' + 10),
        c @ b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn err(msg: &str, byte_pos: usize, line: &str) -> DbError {
    let mut e = DbError::new(format!("Invalid argument(s): {msg}"));
    e.position = Some(line[..byte_pos.min(line.len())].chars().count() + 1);
    e
}

/// Formats bytes the way `redis-cli` prints them: printable ASCII as is, the rest as `\xHH`.
pub fn escape_bytes(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len());
    for &c in b {
        match c {
            b'\\' => s.push_str("\\\\"),
            b'"' => s.push_str("\\\""),
            b'\n' => s.push_str("\\n"),
            b'\r' => s.push_str("\\r"),
            b'\t' => s.push_str("\\t"),
            0x20..=0x7e => s.push(c as char),
            _ => s.push_str(&format!("\\x{c:02x}")),
        }
    }
    s
}

/// Quotes an argument for display in a command line when it needs it.
pub fn quote_arg(b: &[u8]) -> String {
    let plain = !b.is_empty() && b.iter().all(|&c| c.is_ascii_graphic() && c != b'"' && c != b'\'' && c != b'\\');
    if plain {
        String::from_utf8_lossy(b).into_owned()
    } else if let Ok(s) = std::str::from_utf8(b) {
        if s.chars().all(|c| !c.is_control()) {
            return format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        }
        format!("\"{}\"", escape_bytes(b))
    } else {
        format!("\"{}\"", escape_bytes(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(line: &str) -> Vec<String> {
        split_args(line).unwrap().into_iter().map(|a| String::from_utf8_lossy(&a).into_owned()).collect()
    }

    #[test]
    fn plain_and_quoted() {
        assert_eq!(s("SET  key   value"), vec!["SET", "key", "value"]);
        assert_eq!(s("SET k \"hello world\""), vec!["SET", "k", "hello world"]);
        assert_eq!(s("SET k 'it\\'s'"), vec!["SET", "k", "it's"]);
        assert_eq!(s("SET k \"a\\nb\\\"c\""), vec!["SET", "k", "a\nb\"c"]);
        assert_eq!(s("SET k ''"), vec!["SET", "k", ""]);
        assert_eq!(s("  "), Vec::<String>::new());
        assert_eq!(s("SET k \"multi\nline\""), vec!["SET", "k", "multi\nline"]);
    }

    #[test]
    fn hex_escapes_make_bytes() {
        let a = split_args("SET k \"\\xff\\x00a\"").unwrap();
        assert_eq!(a[2], vec![0xff, 0x00, b'a']);
        // Single quotes keep backslashes.
        assert_eq!(split_args("GET 'a\\x41'").unwrap()[1], b"a\\x41".to_vec());
    }

    #[test]
    fn errors_point_at_the_problem() {
        let e = split_args("SET k \"abc").unwrap_err();
        assert!(e.message.contains("unterminated"));
        assert_eq!(e.position, Some(7));
        let e = split_args("SET k \"abc\"def").unwrap_err();
        assert!(e.message.contains("closing quote"));
    }

    #[test]
    fn quoting_for_display() {
        assert_eq!(quote_arg(b"user:1"), "user:1");
        assert_eq!(quote_arg(b"a b"), "\"a b\"");
        assert_eq!(quote_arg(&[0xff, b'x']), "\"\\xffx\"");
    }
}
