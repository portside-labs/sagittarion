//! Streaming parser for ClickHouse's `TabSeparated` family of output formats.
//!
//! Rows end with `\n` and fields are separated by `\t`; both are always escaped inside values, so a raw
//! newline or tab is always structure. `\N` as a whole field is NULL. Everything else that starts with a
//! backslash is an escape sequence.

use memchr::memchr;

/// Yields complete lines from a sequence of chunks, carrying a partial line over to the next chunk.
///
/// Lines that lie entirely inside a chunk are returned as slices of it (no copy); only a line that spans
/// chunks is assembled in the carry buffer.
#[derive(Debug, Default)]
pub struct Lines {
    carry: Vec<u8>,
    /// The carry buffer holds a line that was returned; clear it before the next call.
    carry_returned: bool,
}

impl Lines {
    pub fn new() -> Self {
        Lines::default()
    }

    /// The next complete line (without its `\n`) in `chunk` from `*pos`, advancing `*pos` past it. `None`
    /// when the rest of the chunk is a partial line, which is kept for the next chunk.
    #[inline]
    pub fn next<'a>(&'a mut self, chunk: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
        if self.carry_returned {
            self.carry.clear();
            self.carry_returned = false;
        }
        let rest = &chunk[*pos..];
        match memchr(b'\n', rest) {
            Some(i) => {
                *pos += i + 1;
                if self.carry.is_empty() {
                    Some(&rest[..i])
                } else {
                    self.carry.extend_from_slice(&rest[..i]);
                    self.carry_returned = true;
                    Some(&self.carry)
                }
            }
            None => {
                self.carry.extend_from_slice(rest);
                *pos = chunk.len();
                None
            }
        }
    }

    /// Bytes after the last newline once the stream has ended (normally none).
    pub fn rest(&mut self) -> Option<Vec<u8>> {
        if self.carry_returned {
            self.carry.clear();
            self.carry_returned = false;
        }
        if self.carry.is_empty() { None } else { Some(std::mem::take(&mut self.carry)) }
    }

    /// Whether a partial line is waiting for more input.
    pub fn has_partial(&self) -> bool {
        !self.carry_returned && !self.carry.is_empty()
    }
}

/// `\N`: NULL.
#[inline]
pub fn is_null(field: &[u8]) -> bool {
    field == b"\\N"
}

/// Splits a line into its fields. Calls `f(index, field)` for each; returns the number of fields.
#[inline]
pub fn for_each_field(line: &[u8], mut f: impl FnMut(usize, &[u8])) -> usize {
    let mut i = 0;
    let mut start = 0;
    loop {
        match memchr(b'\t', &line[start..]) {
            Some(p) => {
                f(i, &line[start..start + p]);
                start += p + 1;
                i += 1;
            }
            None => {
                f(i, &line[start..]);
                return i + 1;
            }
        }
    }
}

/// Splits a line into owned, unescaped fields (`None` for NULL). For headers and metadata, not hot paths.
pub fn split_owned(line: &[u8]) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut buf = Vec::new();
    for_each_field(line, |_, field| {
        if is_null(field) {
            out.push(None);
        } else {
            let bytes = unescape_into(field, &mut buf);
            out.push(Some(String::from_utf8_lossy(bytes).into_owned()));
        }
    });
    out
}

/// Unescapes `field`, returning it unchanged (borrowed) when it has no backslash, or decoded into `buf`.
#[inline]
pub fn unescape_into<'a>(field: &'a [u8], buf: &'a mut Vec<u8>) -> &'a [u8] {
    let Some(first) = memchr(b'\\', field) else { return field };
    buf.clear();
    buf.reserve(field.len());
    buf.extend_from_slice(&field[..first]);
    let mut i = first;
    while i < field.len() {
        let b = field[i];
        if b != b'\\' {
            // Copy the run up to the next backslash in one go.
            let run = memchr(b'\\', &field[i..]).unwrap_or(field.len() - i);
            buf.extend_from_slice(&field[i..i + run]);
            i += run;
            continue;
        }
        let Some(&c) = field.get(i + 1) else {
            // A trailing lone backslash: keep it.
            buf.push(b'\\');
            break;
        };
        i += 2;
        let decoded = match c {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 0x08,
            b'f' => 0x0c,
            b'0' => 0,
            b'a' => 0x07,
            b'v' => 0x0b,
            b'e' => 0x1b,
            b'x' => {
                // `\xHH`
                match (field.get(i).and_then(|h| hex(*h)), field.get(i + 1).and_then(|h| hex(*h))) {
                    (Some(h), Some(l)) => {
                        i += 2;
                        (h << 4) | l
                    }
                    _ => b'x',
                }
            }
            // `\\`, `\'`, `\"`, `\/` and unknown escapes: the character itself.
            other => other,
        };
        buf.push(decoded);
    }
    buf
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a signed decimal integer without going through `str`.
#[inline]
pub fn parse_i64(b: &[u8]) -> Option<i64> {
    let (neg, digits) = match b.first()? {
        b'-' => (true, &b[1..]),
        b'+' => (false, &b[1..]),
        _ => (false, b),
    };
    if digits.is_empty() || digits.len() > 19 {
        return None;
    }
    let mut v: u64 = 0;
    for &d in digits {
        let d = d.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v * 10 + d as u64;
    }
    if neg {
        if v > i64::MAX as u64 + 1 { None } else { Some((v as i64).wrapping_neg()) }
    } else if v > i64::MAX as u64 {
        None
    } else {
        Some(v as i64)
    }
}

/// Parses an unsigned decimal integer without going through `str`.
#[inline]
pub fn parse_u64(b: &[u8]) -> Option<u64> {
    if b.is_empty() || b.len() > 20 {
        return None;
    }
    let mut v: u64 = 0;
    for &d in b {
        let d = d.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(d as u64)?;
    }
    Some(v)
}

#[inline]
pub fn parse_f64(b: &[u8]) -> Option<f64> {
    std::str::from_utf8(b).ok()?.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_across_chunks() {
        let mut lines = Lines::new();
        let mut out: Vec<Vec<u8>> = Vec::new();
        for chunk in [&b"ab\tc\nde"[..], b"f\n", b"", b"g", b"h", b"\ni\n"] {
            let mut pos = 0;
            while let Some(l) = lines.next(chunk, &mut pos) {
                out.push(l.to_vec());
            }
        }
        assert_eq!(out, vec![b"ab\tc".to_vec(), b"def".to_vec(), b"gh".to_vec(), b"i".to_vec()]);
        assert_eq!(lines.rest(), None);
    }

    #[test]
    fn lines_keep_trailing_partial() {
        let mut lines = Lines::new();
        let mut pos = 0;
        assert_eq!(lines.next(b"a\nCode: 1", &mut pos), Some(&b"a"[..]));
        assert_eq!(lines.next(b"a\nCode: 1", &mut pos), None);
        assert!(lines.has_partial());
        assert_eq!(lines.rest(), Some(b"Code: 1".to_vec()));
    }

    #[test]
    fn splits_fields() {
        let mut fields = Vec::new();
        let n = for_each_field(b"1\t\\N\t\tx", |i, f| fields.push((i, f.to_vec())));
        assert_eq!(n, 4);
        assert_eq!(fields[1].1, b"\\N");
        assert!(is_null(&fields[1].1));
        assert_eq!(fields[2].1, b"");
        assert_eq!(for_each_field(b"", |_, _| {}), 1);
    }

    #[test]
    fn unescapes() {
        let mut buf = Vec::new();
        assert_eq!(unescape_into(b"plain", &mut buf), b"plain");
        assert_eq!(unescape_into(br"a\tb\nc\\d", &mut buf), b"a\tb\nc\\d");
        assert_eq!(unescape_into(br"it\'s \0 \r\b\f", &mut buf), b"it's \0 \r\x08\x0c");
        assert_eq!(unescape_into(br"\x41\x7a\xZZ", &mut buf), b"AzxZZ");
        assert_eq!(unescape_into(br"end\", &mut buf), b"end\\");
        // A literal backslash followed by N is not NULL.
        assert!(!is_null(br"\\N"));
        assert_eq!(unescape_into(br"\\N", &mut buf), b"\\N");
        assert_eq!(split_owned(b"a\\tb\t\\N\t"), vec![Some("a\tb".to_string()), None, Some(String::new())]);
    }

    #[test]
    fn parses_numbers() {
        assert_eq!(parse_i64(b"0"), Some(0));
        assert_eq!(parse_i64(b"-9223372036854775808"), Some(i64::MIN));
        assert_eq!(parse_i64(b"9223372036854775807"), Some(i64::MAX));
        assert_eq!(parse_i64(b"9223372036854775808"), None);
        assert_eq!(parse_i64(b"-"), None);
        assert_eq!(parse_i64(b"12a"), None);
        assert_eq!(parse_u64(b"18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_u64(b"18446744073709551616"), None);
        assert_eq!(parse_u64(b"-1"), None);
        assert_eq!(parse_f64(b"1.5"), Some(1.5));
        assert!(parse_f64(b"nan").unwrap().is_nan());
        assert_eq!(parse_f64(b"-inf"), Some(f64::NEG_INFINITY));
        assert_eq!(parse_f64(b"inf"), Some(f64::INFINITY));
    }
}
