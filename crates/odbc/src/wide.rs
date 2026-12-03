//! Text passed to and from ODBC: `SQLWCHAR` strings, UTF-16 (unixODBC, Windows) or UTF-32 (iODBC), or
//! UTF-8 through the narrow functions for drivers without wide ones (unit size 1). Buffers are 8-byte
//! aligned.

/// A zeroed buffer aligned for any ODBC C type.
pub(crate) struct Buf {
    words: Vec<u64>,
}

impl Buf {
    pub(crate) fn new(bytes: usize) -> Buf {
        Buf { words: vec![0u64; bytes.div_ceil(8).max(1)] }
    }

    pub(crate) fn ptr(&mut self) -> *mut std::ffi::c_void {
        self.words.as_mut_ptr().cast()
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: a u64 slice viewed as bytes.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.words.len() * 8) }
    }

    pub(crate) fn len(&self) -> usize {
        self.words.len() * 8
    }
}

/// Encodes and decodes text of one unit size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wide {
    /// Bytes per unit: 2 or 4 (`SQLWCHAR`, wide functions), or 1 (UTF-8, narrow functions).
    pub(crate) unit: usize,
}

/// An encoded, NUL-terminated string to pass to ODBC.
pub(crate) struct WString {
    buf: Buf,
    /// Length in units, without the terminator.
    pub(crate) units: usize,
}

impl WString {
    pub(crate) fn ptr(&mut self) -> *mut std::ffi::c_void {
        self.buf.ptr()
    }
}

impl Wide {
    pub(crate) fn encode(self, s: &str) -> WString {
        let mut bytes = Vec::with_capacity((s.len() + 1) * self.unit);
        let mut units = 0;
        if self.unit == 1 {
            bytes.extend_from_slice(s.as_bytes());
            units = s.len();
        } else if self.unit == 2 {
            for u in s.encode_utf16() {
                bytes.extend_from_slice(&u.to_ne_bytes());
                units += 1;
            }
        } else {
            for c in s.chars() {
                bytes.extend_from_slice(&(c as u32).to_ne_bytes());
                units += 1;
            }
        }
        let mut buf = Buf::new(bytes.len() + self.unit);
        // SAFETY: the buffer holds at least `bytes.len() + unit` bytes; the tail stays zero (terminator).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.ptr().cast::<u8>(), bytes.len()) };
        WString { buf, units }
    }

    /// Appends the text in `bytes` (whole units; a trailing partial unit is ignored) to `out`.
    pub(crate) fn decode_into(self, bytes: &[u8], out: &mut String) {
        if self.unit == 1 {
            out.push_str(&String::from_utf8_lossy(bytes));
        } else if self.unit == 2 {
            let n = bytes.len() / 2;
            // Fast path: ASCII.
            let mut i = 0;
            while i < n {
                let u = u16::from_ne_bytes([bytes[2 * i], bytes[2 * i + 1]]);
                if u >= 0x80 {
                    break;
                }
                out.push(u as u8 as char);
                i += 1;
            }
            if i < n {
                let units = (i..n).map(|k| u16::from_ne_bytes([bytes[2 * k], bytes[2 * k + 1]]));
                out.extend(char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)));
            }
        } else {
            for c in bytes.as_chunks::<4>().0 {
                let u = u32::from_ne_bytes(*c);
                out.push(char::from_u32(u).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
        }
    }

    pub(crate) fn decode(self, bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() / self.unit);
        self.decode_into(bytes, &mut s);
        s
    }

    /// Decodes a NUL-terminated (or `max_units` long) string from a buffer.
    pub(crate) fn decode_nul(self, bytes: &[u8], max_units: usize) -> String {
        let mut end = 0;
        while end < max_units && (end + 1) * self.unit <= bytes.len() {
            let unit = &bytes[end * self.unit..(end + 1) * self.unit];
            if unit.iter().all(|b| *b == 0) {
                break;
            }
            end += 1;
        }
        self.decode(&bytes[..end * self.unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_utf8_utf16_and_utf32() {
        for unit in [1, 2, 4] {
            let w = Wide { unit };
            for s in ["", "plain", "ñandú", "名前", "emoji 😀 pair", "a\u{0}b"] {
                let mut e = w.encode(s);
                let len = e.units * unit;
                let expected = match unit {
                    1 => s.len(),
                    2 => s.encode_utf16().count(),
                    _ => s.chars().count(),
                };
                assert_eq!(e.units, expected);
                let bytes = unsafe { std::slice::from_raw_parts(e.ptr().cast::<u8>(), len + unit) };
                assert!(bytes[len..].iter().all(|b| *b == 0), "terminator");
                assert_eq!(w.decode(&bytes[..len]), s, "unit {unit}");
            }
        }
    }

    #[test]
    fn decodes_nul_terminated_and_bad_data() {
        let w = Wide { unit: 2 };
        let mut e = w.encode("abc");
        let bytes = unsafe { std::slice::from_raw_parts(e.ptr().cast::<u8>(), 8) }.to_vec();
        assert_eq!(w.decode_nul(&bytes, 10), "abc");
        assert_eq!(w.decode_nul(&bytes, 2), "ab");
        // A lone surrogate becomes U+FFFD instead of failing.
        let (x, lone) = ((b'x' as u16).to_ne_bytes(), 0xD800u16.to_ne_bytes());
        assert_eq!(w.decode(&[x[0], x[1], lone[0], lone[1]]), "x\u{FFFD}");
        // An odd trailing byte is ignored.
        let y = (b'y' as u16).to_ne_bytes();
        assert_eq!(w.decode(&[y[0], y[1], b'z']), "y");
        let w4 = Wide { unit: 4 };
        assert_eq!(w4.decode(&0x11_0000u32.to_ne_bytes()), "\u{FFFD}");
    }

    #[test]
    fn buffers_are_aligned() {
        let mut b = Buf::new(13);
        assert_eq!(b.ptr() as usize % 8, 0);
        assert_eq!(b.len(), 16);
    }
}
