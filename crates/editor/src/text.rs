//! Byte/char offset conversions and text diffing.
//!
//! egui cursors count `char`s; everything else (the lexer, `sag_core::split`, the app) works in bytes.

use std::ops::Range;

/// The byte offset of char index `c` in `s`, clamped to `s.len()`.
pub fn char_to_byte(s: &str, c: usize) -> usize {
    if c == 0 {
        return 0;
    }
    // ASCII fast path for the prefix.
    if s.len() >= c && s.as_bytes()[..c].is_ascii() {
        return c;
    }
    s.char_indices().nth(c).map_or(s.len(), |(b, _)| b)
}

/// The char index of byte offset `b` in `s` (rounded down to a char boundary, clamped to the end).
pub fn byte_to_char(s: &str, b: usize) -> usize {
    let b = floor_boundary(s, b.min(s.len()));
    let prefix = &s.as_bytes()[..b];
    if prefix.is_ascii() {
        return b;
    }
    s[..b].chars().count()
}

/// `b` moved back to the nearest char boundary.
pub fn floor_boundary(s: &str, mut b: usize) -> usize {
    if b >= s.len() {
        return s.len();
    }
    while !s.is_char_boundary(b) {
        b -= 1;
    }
    b
}

/// The difference between two texts as one replaced range: `old[range]` became `new[range.start..
/// range.start + inserted_len]`. `None` when they are equal. Offsets are on char boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diff {
    pub start: usize,
    pub old_end: usize,
    pub new_end: usize,
}

pub fn diff(old: &str, new: &str) -> Option<Diff> {
    if old.len() == new.len() && old == new {
        return None;
    }
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let max = a.len().min(b.len());
    let mut p = common_prefix(a, b);
    // Snap to a char boundary (both strings share these bytes, so one check suffices).
    while p > 0 && !new.is_char_boundary(p) {
        p -= 1;
    }
    let mut s = common_suffix(&a[p..], &b[p..]).min(max - p);
    while s > 0 && !old.is_char_boundary(old.len() - s) {
        s -= 1;
    }
    Some(Diff { start: p, old_end: old.len() - s, new_end: new.len() - s })
}

impl Diff {
    pub fn old_range(&self) -> Range<usize> {
        self.start..self.old_end
    }
    pub fn new_range(&self) -> Range<usize> {
        self.start..self.new_end
    }
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    const CHUNK: usize = 128;
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + CHUNK <= n && a[i..i + CHUNK] == b[i..i + CHUNK] {
        i += CHUNK;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    const CHUNK: usize = 128;
    let n = a.len().min(b.len());
    let (la, lb) = (a.len(), b.len());
    let mut i = 0;
    while i + CHUNK <= n && a[la - i - CHUNK..la - i] == b[lb - i - CHUNK..lb - i] {
        i += CHUNK;
    }
    while i < n && a[la - i - 1] == b[lb - i - 1] {
        i += 1;
    }
    i
}

/// A fast, non-cryptographic hash (FxHash-style) for cache keys.
#[derive(Default, Clone, Copy)]
pub(crate) struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.add(u64::from_le_bytes(*c));
        }
        if !rest.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(buf) ^ (rest.len() as u64) << 56);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }
}

impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

pub(crate) fn hash_of(v: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher as _;
    let mut h = FxHasher::default();
    v.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_ascii_and_unicode() {
        let s = "aé日🎉b";
        // a(1) é(2) 日(3) 🎉(4) b(1)
        assert_eq!(char_to_byte(s, 0), 0);
        assert_eq!(char_to_byte(s, 1), 1);
        assert_eq!(char_to_byte(s, 2), 3);
        assert_eq!(char_to_byte(s, 3), 6);
        assert_eq!(char_to_byte(s, 4), 10);
        assert_eq!(char_to_byte(s, 5), 11);
        assert_eq!(char_to_byte(s, 99), 11);
        assert_eq!(byte_to_char(s, 0), 0);
        assert_eq!(byte_to_char(s, 3), 2);
        assert_eq!(byte_to_char(s, 4), 2, "inside a char rounds down");
        assert_eq!(byte_to_char(s, 10), 4);
        assert_eq!(byte_to_char(s, 11), 5);
        assert_eq!(byte_to_char(s, 99), 5);
        for c in 0..=5 {
            assert_eq!(byte_to_char(s, char_to_byte(s, c)), c);
        }
        assert_eq!(char_to_byte("abc", 2), 2);
        assert_eq!(byte_to_char("abc", 2), 2);
    }

    #[test]
    fn diffs() {
        assert_eq!(diff("abc", "abc"), None);
        let d = diff("select 1", "select 12").unwrap();
        assert_eq!((d.start, d.old_end, d.new_end), (8, 8, 9));
        let d = diff("abcdef", "abXdef").unwrap();
        assert_eq!((d.start, d.old_end, d.new_end), (2, 3, 3));
        let d = diff("aaaa", "aa").unwrap();
        assert_eq!(d.old_end - d.start, 2);
        assert_eq!(d.new_end, d.start);
        // Multi-byte: é (c3 a9) vs è (c3 a8) share a first byte, but the diff starts at the char.
        let d = diff("xéy", "xèy").unwrap();
        assert_eq!((d.start, d.old_end, d.new_end), (1, 3, 3));
        // Long texts with chunked comparison.
        let old = "x".repeat(1000) + "middle" + &"y".repeat(1000);
        let new = "x".repeat(1000) + "MID" + &"y".repeat(1000);
        let d = diff(&old, &new).unwrap();
        assert_eq!(&old[d.old_range()], "middle");
        assert_eq!(&new[d.new_range()], "MID");
    }
}
