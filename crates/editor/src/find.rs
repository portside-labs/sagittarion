//! Finding every occurrence of a string, for the find bar.

use std::ops::Range;

/// More matches than this are not counted.
pub(crate) const MAX_MATCHES: usize = 100_000;

/// Byte ranges of the non-overlapping occurrences of `query` in `text`.
pub(crate) fn find_all(text: &str, query: &str, case_sensitive: bool) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    if query.is_empty() {
        return out;
    }
    if case_sensitive {
        out.extend(text.match_indices(query).take(MAX_MATCHES).map(|(i, m)| i..i + m.len()));
    } else if query.is_ascii() {
        // ASCII bytes never occur inside a multi-byte character, so byte matches are char-aligned.
        let (t, q) = (text.as_bytes(), query.as_bytes());
        let first = q[0].to_ascii_lowercase();
        let mut i = 0;
        while i + q.len() <= t.len() && out.len() < MAX_MATCHES {
            if t[i].to_ascii_lowercase() == first && t[i..i + q.len()].eq_ignore_ascii_case(q) {
                out.push(i..i + q.len());
                i += q.len();
            } else {
                i += 1;
            }
        }
    } else {
        let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        let mut starts = text.char_indices().peekable();
        while let Some((i, _)) = starts.next() {
            if out.len() >= MAX_MATCHES {
                break;
            }
            let mut matched = 0;
            let mut end = i;
            for (j, c) in text[i..].char_indices() {
                if matched == q.len() {
                    break;
                }
                let lower: Vec<char> = c.to_lowercase().collect();
                if q.get(matched..matched + lower.len()) != Some(&lower[..]) {
                    break;
                }
                matched += lower.len();
                end = i + j + c.len_utf8();
            }
            if matched == q.len() {
                out.push(i..end);
                while starts.peek().is_some_and(|&(k, _)| k < end) {
                    starts.next();
                }
            }
        }
    }
    out
}

/// The index of the first match starting at or after `pos` (wrapping to the first).
pub(crate) fn next_from(matches: &[Range<usize>], pos: usize) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let i = matches.partition_point(|m| m.start < pos);
    Some(if i == matches.len() { 0 } else { i })
}

/// The index of the last match ending at or before `pos` (wrapping to the last).
pub(crate) fn prev_from(matches: &[Range<usize>], pos: usize) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let i = matches.partition_point(|m| m.end <= pos);
    Some(if i == 0 { matches.len() - 1 } else { i - 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds() {
        assert_eq!(find_all("select Sel sElect", "sel", true), vec![0..3]);
        assert_eq!(find_all("select Sel sElect", "sel", false), vec![0..3, 7..10, 11..14]);
        assert_eq!(find_all("aaaa", "aa", false), vec![0..2, 2..4]);
        assert_eq!(find_all("x", "", false), vec![]);
        // Non-ASCII text with an ASCII query: offsets are bytes.
        assert_eq!(find_all("日本 ab AB", "ab", false), vec![7..9, 10..12]);
        // Non-ASCII query, case-insensitive.
        assert_eq!(find_all("Ünïcode ünÏ", "ÜNÏ", false), vec![0..5, 10..15]);
        assert_eq!(find_all("Ünïcode ünÏ", "ün", true), vec![10..13]);
    }

    #[test]
    fn stepping() {
        let m = vec![2..4, 10..12, 20..22];
        assert_eq!(next_from(&m, 0), Some(0));
        assert_eq!(next_from(&m, 3), Some(1));
        assert_eq!(next_from(&m, 21), Some(0));
        assert_eq!(prev_from(&m, 10), Some(0));
        assert_eq!(prev_from(&m, 12), Some(1));
        assert_eq!(prev_from(&m, 1), Some(2));
        assert_eq!(next_from(&[], 1), None);
    }
}
