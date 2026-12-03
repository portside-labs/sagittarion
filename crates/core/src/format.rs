//! Formatting values and quantities for display.

use std::time::Duration;

use crate::value::Cell;

/// Shortest text that reads back as the same f64, with `.0` on integral values.
pub fn float_to_string(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let s = format!("{f}");
    // Rust prints 1e300 as a long digit string; switch to exponent form for very large/small values.
    if s.len() > 24 {
        return format!("{f:e}");
    }
    if s.contains('.') || s.contains('e') || s.contains("inf") || s.contains("NaN") { s } else { format!("{s}.0") }
}

/// `\x`-prefixed hex, the way PostgreSQL shows bytea.
pub fn bytes_to_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(2 + b.len() * 2);
    s.push_str("\\x");
    push_hex(&mut s, b);
    s
}

pub fn bytes_to_hex_plain(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    push_hex(&mut s, b);
    s
}

fn push_hex(s: &mut String, b: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &x in b {
        s.push(HEX[(x >> 4) as usize] as char);
        s.push(HEX[(x & 15) as usize] as char);
    }
}

/// Parses `\xdeadbeef`, `0xDEADBEEF` or `deadbeef`.
pub fn hex_to_bytes(s: &str) -> Option<Vec<u8>> {
    let t = s.trim();
    let t = t.strip_prefix("\\x").or_else(|| t.strip_prefix("0x")).or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if !t.len().is_multiple_of(2) {
        return None;
    }
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).ok()).collect()
}

/// `1234567` → `1,234,567`.
pub fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn duration(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 1.0 {
        format!("{:.0} µs", ms * 1000.0)
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else if ms < 60_000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else {
        let s = d.as_secs();
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

/// `n rows` with grouping and the right plural.
pub fn rows(n: u64) -> String {
    format!("{} row{}", group_digits(n), if n == 1 { "" } else { "s" })
}

/// A cell as one line for the grid: newlines and tabs shown as spaces, cut at `max_chars`.
/// Returns `None` for NULL.
pub fn cell_preview(c: Cell<'_>, max_chars: usize) -> Option<String> {
    match c {
        Cell::Null => None,
        Cell::Text(s) => Some(one_line(s, max_chars)),
        Cell::Bytes(b) => {
            let shown = b.len().min(max_chars / 2);
            let mut s = bytes_to_hex(&b[..shown]);
            if shown < b.len() {
                s.push('…');
            }
            Some(s)
        }
        other => Some(other.to_plain()),
    }
}

/// A column type in the short form people write it in, for narrow places like the schema tree:
/// `character varying(255)` → `varchar(255)`, `timestamp(0) without time zone` → `timestamp(0)`,
/// `timestamp with time zone` → `timestamptz`, `double precision` → `double`. Other types are unchanged.
pub fn short_type(t: &str) -> String {
    let mut s = t
        .replace("character varying", "varchar")
        .replace("bit varying", "varbit")
        .replace("double precision", "double");
    if let Some(rest) = s.strip_prefix("character")
        && (rest.is_empty() || rest.starts_with('(') || rest.starts_with('['))
    {
        s = format!("char{rest}");
    }
    if s.contains(" without time zone") {
        s = s.replace(" without time zone", "");
    } else if s.contains(" with time zone") {
        s = s.replace(" with time zone", "");
        if let Some(rest) = s.strip_prefix("timestamp") {
            s = format!("timestamptz{rest}");
        } else if let Some(rest) = s.strip_prefix("time") {
            s = format!("timetz{rest}");
        }
    }
    s
}

/// Collapses line breaks and tabs, and cuts to `max_chars` with an ellipsis.
pub fn one_line(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars + 4));
    for (n, ch) in s.chars().enumerate() {
        if n >= max_chars {
            out.push('…');
            return out;
        }
        match ch {
            '\n' | '\r' | '\t' => {
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats() {
        assert_eq!(float_to_string(2.0), "2.0");
        assert_eq!(float_to_string(2.5), "2.5");
        assert_eq!(float_to_string(1e300), "1e300");
        assert_eq!(float_to_string(f64::NAN), "NaN");
    }

    #[test]
    fn hex_roundtrip() {
        assert_eq!(bytes_to_hex(&[0xde, 0xad]), "\\xdead");
        assert_eq!(hex_to_bytes("\\xdead"), Some(vec![0xde, 0xad]));
        assert_eq!(hex_to_bytes("0xDEAD"), Some(vec![0xde, 0xad]));
        assert_eq!(hex_to_bytes("xyz"), None);
    }

    #[test]
    fn grouping() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(1234567), "1,234,567");
        assert_eq!(rows(1), "1 row");
    }

    #[test]
    fn previews() {
        assert_eq!(one_line("a\nb\tc", 10), "a b c");
        assert_eq!(one_line("abcdef", 3), "abc…");
    }

    #[test]
    fn short_types() {
        for (long, short) in [
            ("character varying(255)", "varchar(255)"),
            ("character varying", "varchar"),
            ("character varying(64)[]", "varchar(64)[]"),
            ("character(2)", "char(2)"),
            ("timestamp(0) without time zone", "timestamp(0)"),
            ("timestamp without time zone", "timestamp"),
            ("timestamp with time zone", "timestamptz"),
            ("timestamp(3) with time zone", "timestamptz(3)"),
            ("time with time zone", "timetz"),
            ("double precision", "double"),
            ("bit varying(8)", "varbit(8)"),
            ("bigint", "bigint"),
            ("characteristic", "characteristic"),
        ] {
            assert_eq!(short_type(long), short, "{long}");
        }
    }
}
