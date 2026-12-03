//! A hand-written, linear-time lexer for highlighting, one line at a time.
//!
//! Lexing works line by line with a small [`LexState`] carried from one line to the next (an open block
//! comment, string, quoted identifier or dollar-quoted body), so the editor can re-lex only the lines an
//! edit touches and stop as soon as the state at a line start matches what it was before.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::OnceLock;

use sag_core::Dialect;
use sag_core::dialect::{MONGO_WORDS, SQL_KEYWORDS};

/// What a highlighted run of text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Keyword,
    Identifier,
    /// `"name"`, `` `name` `` or `[name]`.
    QuotedIdentifier,
    String,
    Number,
    Comment,
    /// An identifier followed by `(`.
    Function,
    Operator,
    /// `( ) , ; .` and other brackets.
    Punctuation,
    /// Bind parameters and variables: `$1`, `:name`, `@var`, `@@global`, Mongo `$field`.
    Variable,
}

/// A token within one line, with byte offsets relative to the line start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tok {
    pub start: u32,
    pub end: u32,
    pub kind: TokenKind,
}

/// What is still open at the end of a line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum LexState {
    #[default]
    Normal,
    /// Inside `/* … */`, `depth` levels deep (nesting only in dialects that allow it).
    BlockComment { depth: u32 },
    /// Inside a string closed by `quote`; `backslash` when backslash escapes apply.
    Str { quote: u8, backslash: bool },
    /// Inside a quoted identifier closed by `close`.
    Ident { close: u8 },
    /// Inside a `$tag$ … $tag$` string; `tag` includes both dollars.
    Dollar { tag: Box<str> },
    /// Inside the `$tag$ … $tag$` body of a function or `DO` block, which is code: highlighted as SQL,
    /// with `inner` what is open within it.
    Body { tag: Box<str>, inner: Box<LexState> },
}

impl LexState {
    /// True inside a string, quoted identifier or comment (a function body is code, unless something is
    /// open within it).
    pub fn is_open(&self) -> bool {
        match self {
            LexState::Normal => false,
            LexState::Body { inner, .. } => inner.is_open(),
            _ => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Sql,
    Mongo,
    Redis,
}

/// Per-dialect lexing rules.
#[derive(Clone, Copy)]
pub(crate) struct Lexer {
    family: Family,
    dialect: Dialect,
    /// `'…'` takes backslash escapes.
    backslash: bool,
    /// `"…"` is a string rather than an identifier.
    dq_string: bool,
    hash_comments: bool,
    slash_comments: bool,
    nested_comments: bool,
    dollar_quotes: bool,
    brackets: bool,
    backticks: bool,
    /// `@name` is a variable.
    at_vars: bool,
    /// `#name` is an identifier (T-SQL temporary tables).
    hash_idents: bool,
}

impl Lexer {
    pub fn new(dialect: Dialect) -> Self {
        let family = match dialect {
            Dialect::Mongo => Family::Mongo,
            Dialect::Redis => Family::Redis,
            _ => Family::Sql,
        };
        Lexer {
            family,
            dialect,
            backslash: matches!(dialect, Dialect::MySql | Dialect::ClickHouse | Dialect::Snowflake)
                || family != Family::Sql,
            dq_string: matches!(dialect, Dialect::MySql) || family != Family::Sql,
            hash_comments: matches!(dialect, Dialect::MySql),
            slash_comments: matches!(dialect, Dialect::Snowflake) || family == Family::Mongo,
            nested_comments: matches!(dialect, Dialect::Postgres | Dialect::DuckDb),
            dollar_quotes: matches!(dialect, Dialect::Postgres | Dialect::DuckDb | Dialect::Snowflake),
            brackets: matches!(dialect, Dialect::TSql | Dialect::Sqlite),
            backticks: matches!(dialect, Dialect::MySql | Dialect::Sqlite | Dialect::ClickHouse | Dialect::Generic),
            at_vars: matches!(dialect, Dialect::TSql | Dialect::MySql | Dialect::Snowflake),
            hash_idents: matches!(dialect, Dialect::TSql),
        }
    }

    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// Lexes one line (without its `\n`), continuing from `state` and leaving the state at its end there.
    pub fn lex_line(&self, line: &str, state: &mut LexState, out: &mut Vec<Tok>) {
        let b = line.as_bytes();
        let n = b.len();
        let mut i = 0;

        // Continue whatever the previous line left open.
        match std::mem::take(state) {
            LexState::Normal => {}
            LexState::BlockComment { depth } => {
                let (end, depth) = self.scan_block_comment(b, 0, depth);
                push(out, 0, end, TokenKind::Comment);
                if depth > 0 {
                    *state = LexState::BlockComment { depth };
                    return;
                }
                i = end;
            }
            LexState::Str { quote, backslash } => {
                let (end, closed) = scan_quoted(b, 0, quote, backslash);
                push(out, 0, end, TokenKind::String);
                if !closed {
                    *state = LexState::Str { quote, backslash };
                    return;
                }
                i = end;
            }
            LexState::Ident { close } => {
                let (end, closed) = scan_quoted(b, 0, close, false);
                push(out, 0, end, TokenKind::QuotedIdentifier);
                if !closed {
                    *state = LexState::Ident { close };
                    return;
                }
                i = end;
            }
            LexState::Body { tag, inner } => {
                if !self.body(line, 0, tag, *inner, state, out, &mut i) {
                    return;
                }
            }
            LexState::Dollar { tag } => match find(b, 0, tag.as_bytes()) {
                Some(p) => {
                    let end = p + tag.len();
                    push(out, 0, end, TokenKind::String);
                    i = end;
                }
                None => {
                    push(out, 0, n, TokenKind::String);
                    *state = LexState::Dollar { tag };
                    return;
                }
            },
        }

        match self.family {
            Family::Redis => self.lex_redis(line, i, state, out),
            _ => self.lex_code(line, i, state, out),
        }
    }

    /// Lexes a function body from `from` to its closing `tag` (or the end of the line), with `inner` what was
    /// open inside it. Returns false when the line ends inside the body, leaving that in `state`.
    #[allow(clippy::too_many_arguments)]
    fn body(
        &self,
        line: &str,
        from: usize,
        tag: Box<str>,
        mut inner: LexState,
        state: &mut LexState,
        out: &mut Vec<Tok>,
        i: &mut usize,
    ) -> bool {
        // The body ends at the first closing tag, whatever surrounds it (as PostgreSQL reads it).
        let close = find(line.as_bytes(), from, tag.as_bytes());
        let mut toks = Vec::new();
        self.lex_line(&line[from..close.unwrap_or(line.len())], &mut inner, &mut toks);
        let at = from as u32;
        out.extend(toks.into_iter().map(|t| Tok { start: t.start + at, end: t.end + at, kind: t.kind }));
        match close {
            Some(p) => {
                push(out, p, p + tag.len(), TokenKind::String);
                *i = p + tag.len();
                true
            }
            None => {
                *state = LexState::Body { tag, inner: Box::new(inner) };
                false
            }
        }
    }

    /// SQL and the JavaScript-like Mongo shell.
    fn lex_code(&self, line: &str, mut i: usize, state: &mut LexState, out: &mut Vec<Tok>) {
        let b = line.as_bytes();
        let n = b.len();
        let mongo = self.family == Family::Mongo;
        // The upper-cased keyword just before, for telling `INSERT INTO t(` from a function call. It
        // survives a `schema.` prefix.
        let mut prev_keyword: Option<&'static str> = None;
        let mut after_dot = false;

        while i < n {
            let c = b[i];
            let start = i;
            let next = b.get(i + 1).copied();
            // What the token just lexed leaves behind for the next one.
            let mut keep_keyword = false;
            let mut dot = false;
            match c {
                b' ' | b'\t' | b'\r' | 0x0b | 0x0c => {
                    i += 1;
                    continue;
                }
                b'-' if next == Some(b'-') && !mongo => {
                    push(out, i, n, TokenKind::Comment);
                    return;
                }
                b'#' if self.hash_comments => {
                    push(out, i, n, TokenKind::Comment);
                    return;
                }
                b'/' if next == Some(b'/') && self.slash_comments => {
                    push(out, i, n, TokenKind::Comment);
                    return;
                }
                b'/' if next == Some(b'*') => {
                    let (end, depth) = self.scan_block_comment(b, i + 2, 1);
                    push(out, i, end, TokenKind::Comment);
                    if depth > 0 {
                        *state = LexState::BlockComment { depth };
                        return;
                    }
                    i = end;
                    // Comments are transparent to what came before.
                    continue;
                }
                b'\'' => {
                    if !self.string(b, i, i, b'\'', self.backslash, state, out, &mut i) {
                        return;
                    }
                }
                b'"' => {
                    if self.dq_string {
                        if !self.string(b, i, i, b'"', self.backslash, state, out, &mut i) {
                            return;
                        }
                    } else {
                        if !self.quoted_ident(b, i, b'"', state, out, &mut i) {
                            return;
                        }
                        keep_keyword = b.get(i) == Some(&b'.');
                    }
                }
                b'`' if mongo => {
                    if !self.string(b, i, i, b'`', true, state, out, &mut i) {
                        return;
                    }
                }
                b'`' if self.backticks => {
                    if !self.quoted_ident(b, i, b'`', state, out, &mut i) {
                        return;
                    }
                    keep_keyword = b.get(i) == Some(&b'.');
                }
                b'[' if self.brackets && !is_index_bracket(b, i) => {
                    if !self.quoted_ident(b, i, b']', state, out, &mut i) {
                        return;
                    }
                    keep_keyword = b.get(i) == Some(&b'.');
                }
                b'$' if mongo => {
                    // `$match` and friends.
                    let end = word_end(b, i + 1);
                    if end > i + 1 {
                        let word = &line[i..end];
                        let kind = if mongo_words().contains(word) { TokenKind::Keyword } else { TokenKind::Variable };
                        push(out, i, end, kind);
                        i = end;
                    } else {
                        push(out, i, i + 1, TokenKind::Operator);
                        i += 1;
                    }
                }
                b'$' => {
                    let rest = &b[i + 1..];
                    let tag_len = rest.iter().take_while(|&&x| x.is_ascii_alphanumeric() || x == b'_').count();
                    if self.dollar_quotes
                        && rest.get(tag_len) == Some(&b'$')
                        && !(tag_len > 0 && rest[0].is_ascii_digit())
                    {
                        let tag_end = i + tag_len + 2;
                        let tag = &b[i..tag_end];
                        // `AS $$` and `DO $$` (or a tag opening a line, after `AS` on the line before) start
                        // a body of code; anywhere else it is a string.
                        let body = matches!(prev_keyword, Some("AS" | "DO")) || line[..i].trim().is_empty();
                        if body && !mongo {
                            push(out, i, tag_end, TokenKind::String);
                            if !self.body(line, tag_end, line[i..tag_end].into(), LexState::Normal, state, out, &mut i)
                            {
                                return;
                            }
                            prev_keyword = None;
                            after_dot = false;
                            continue;
                        }
                        match find(b, tag_end, tag) {
                            Some(p) => {
                                push(out, i, p + tag.len(), TokenKind::String);
                                i = p + tag.len();
                            }
                            None => {
                                push(out, i, n, TokenKind::String);
                                *state = LexState::Dollar { tag: line[i..tag_end].into() };
                                return;
                            }
                        }
                    } else if tag_len > 0 {
                        // `$1` or `$name`.
                        push(out, i, i + 1 + tag_len, TokenKind::Variable);
                        i += 1 + tag_len;
                    } else {
                        push(out, i, i + 1, TokenKind::Operator);
                        i += 1;
                    }
                }
                b'@' if self.at_vars && !mongo => {
                    let mut end = i + 1;
                    while end < n && b[end] == b'@' {
                        end += 1;
                    }
                    let wend = word_end(b, end);
                    if wend > end {
                        push(out, i, wend, TokenKind::Variable);
                        i = wend;
                    } else {
                        push(out, i, end, TokenKind::Operator);
                        i = end;
                    }
                }
                b'#' if self.hash_idents && next.is_some_and(is_word_start) => {
                    let end = word_end(b, i + 1);
                    push(out, i, end, TokenKind::Identifier);
                    i = end;
                }
                b':' if !mongo && next.is_some_and(is_word_start) && (i == 0 || b[i - 1] != b':') => {
                    let end = word_end(b, i + 1);
                    push(out, i, end, TokenKind::Variable);
                    i = end;
                }
                b'0'..=b'9' => {
                    i = scan_number(b, i);
                    push(out, start, i, TokenKind::Number);
                }
                b'.' if next.is_some_and(|d| d.is_ascii_digit()) && !prev_is_name(b, i) => {
                    i = scan_number(b, i);
                    push(out, start, i, TokenKind::Number);
                }
                b'(' | b')' | b',' | b';' | b'.' | b'[' | b']' | b'{' | b'}' => {
                    push(out, i, i + 1, TokenKind::Punctuation);
                    i += 1;
                    dot = c == b'.';
                    keep_keyword = dot;
                }
                _ if is_word_start(c) => {
                    let end = word_end(b, i);
                    let word = &line[i..end];
                    if !mongo && b.get(end) == Some(&b'\'') && is_string_prefix(word) {
                        // Prefixed strings: E'…' (backslash escapes), N'…', X'…', B'…'.
                        let escapes =
                            self.backslash || (self.dialect == Dialect::Postgres && word.eq_ignore_ascii_case("e"));
                        if !self.string(b, start, end, b'\'', escapes, state, out, &mut i) {
                            return;
                        }
                    } else if !mongo
                        && word.eq_ignore_ascii_case("u")
                        && b.get(end) == Some(&b'&')
                        && b.get(end + 1) == Some(&b'\'')
                    {
                        // U&'…'
                        if !self.string(b, start, end + 1, b'\'', false, state, out, &mut i) {
                            return;
                        }
                    } else if mongo {
                        let kind = if mongo_words().contains(word) || JS_WORDS.contains(&word) {
                            TokenKind::Keyword
                        } else if followed_by_paren(b, end) {
                            TokenKind::Function
                        } else {
                            TokenKind::Identifier
                        };
                        push(out, i, end, kind);
                        i = end;
                    } else if let Some(k) = (!after_dot).then(|| keyword(word)).flatten() {
                        push(out, i, end, TokenKind::Keyword);
                        i = end;
                        prev_keyword = Some(k);
                        after_dot = false;
                        continue;
                    } else {
                        let table_position = prev_keyword.is_some_and(|k| TABLE_INTRO.contains(&k));
                        let kind = if followed_by_paren(b, end) && !table_position {
                            TokenKind::Function
                        } else {
                            TokenKind::Identifier
                        };
                        push(out, i, end, kind);
                        i = end;
                        keep_keyword = b.get(end) == Some(&b'.');
                    }
                }
                _ => {
                    let end = if is_operator_byte(c) {
                        // A run of operator characters, stopping before a comment start.
                        let mut end = i + 1;
                        while end < n && is_operator_byte(b[end]) {
                            let at = &b[end..];
                            if (at.starts_with(b"--") && !mongo)
                                || at.starts_with(b"/*")
                                || (self.slash_comments && at.starts_with(b"//"))
                            {
                                break;
                            }
                            end += 1;
                        }
                        end
                    } else {
                        // Anything unexpected (a backslash, a stray control character): one character.
                        (i + utf8_len(c)).min(n)
                    };
                    push(out, i, end, TokenKind::Operator);
                    i = end;
                }
            }
            if !keep_keyword {
                prev_keyword = None;
            }
            after_dot = dot;
        }
    }

    /// Redis: the first word of a command is the command, the rest are arguments.
    fn lex_redis(&self, line: &str, mut i: usize, state: &mut LexState, out: &mut Vec<Tok>) {
        let b = line.as_bytes();
        let n = b.len();
        // A command starts at the first word of a line that does not continue a string.
        let mut first = i == 0;
        while i < n {
            let c = b[i];
            match c {
                b' ' | b'\t' | b'\r' => i += 1,
                b'#' if first => {
                    push(out, i, n, TokenKind::Comment);
                    return;
                }
                b'"' | b'\'' => {
                    let backslash = c == b'"';
                    let (end, closed) = scan_quoted(b, i + 1, c, backslash);
                    push(out, i, end, TokenKind::String);
                    if !closed {
                        *state = LexState::Str { quote: c, backslash };
                        return;
                    }
                    i = end;
                    first = false;
                }
                _ => {
                    let mut end = i;
                    while end < n && !matches!(b[end], b' ' | b'\t' | b'\r' | b'"' | b'\'') {
                        end += 1;
                    }
                    let word = &line[i..end];
                    let kind = if first {
                        TokenKind::Keyword
                    } else if is_number(word) {
                        TokenKind::Number
                    } else {
                        TokenKind::Identifier
                    };
                    push(out, i, end, kind);
                    i = end;
                    first = false;
                }
            }
        }
    }

    /// Scans a block comment body from `i` (just past an opening `/*`), returning where it ends on this
    /// line and the depth still open there (0 when closed).
    fn scan_block_comment(&self, b: &[u8], mut i: usize, mut depth: u32) -> (usize, u32) {
        let n = b.len();
        while i < n {
            if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return (i, 0);
                }
            } else if self.nested_comments && b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                depth += 1;
                i += 2;
            } else {
                i += 1;
            }
        }
        (n, depth)
    }

    /// Lexes a string token starting at `start` whose opening quote is at `quote_at`; sets `*i` past it.
    /// Returns false when the string runs past the end of the line (the state is set).
    #[allow(clippy::too_many_arguments)]
    fn string(
        &self,
        b: &[u8],
        start: usize,
        quote_at: usize,
        quote: u8,
        backslash: bool,
        state: &mut LexState,
        out: &mut Vec<Tok>,
        i: &mut usize,
    ) -> bool {
        let (end, closed) = scan_quoted(b, quote_at + 1, quote, backslash);
        push(out, start, end, TokenKind::String);
        *i = end;
        if !closed {
            *state = LexState::Str { quote, backslash };
        }
        closed
    }

    fn quoted_ident(
        &self,
        b: &[u8],
        start: usize,
        close: u8,
        state: &mut LexState,
        out: &mut Vec<Tok>,
        i: &mut usize,
    ) -> bool {
        let (end, closed) = scan_quoted(b, start + 1, close, false);
        push(out, start, end, TokenKind::QuotedIdentifier);
        *i = end;
        if !closed {
            *state = LexState::Ident { close };
        }
        closed
    }
}

/// Lexes a whole text, returning each token's byte range and kind. Tokens that span lines (block
/// comments, multi-line strings) come back as one range.
pub fn highlight(text: &str, dialect: Dialect) -> Vec<(Range<usize>, TokenKind)> {
    let lexer = Lexer::new(dialect);
    let mut out: Vec<(Range<usize>, TokenKind)> = Vec::new();
    let mut state = LexState::Normal;
    let mut toks = Vec::new();
    // The token left open at the end of the previous line, which this line continues.
    let mut carry: Option<usize> = None;
    let mut line_start = 0;
    loop {
        let line_end = text[line_start..].find('\n').map_or(text.len(), |p| line_start + p);
        toks.clear();
        lexer.lex_line(&text[line_start..line_end], &mut state, &mut toks);
        for (k, t) in toks.iter().enumerate() {
            let range = line_start + t.start as usize..line_start + t.end as usize;
            if k == 0
                && t.start == 0
                && let Some(ci) = carry
                && out[ci].1 == t.kind
            {
                out[ci].0.end = range.end;
                continue;
            }
            out.push((range, t.kind));
        }
        if state.is_open() {
            if toks.is_empty() {
                if let Some(ci) = carry {
                    out[ci].0.end = line_end;
                }
            } else {
                carry = Some(out.len() - 1);
            }
        } else {
            carry = None;
        }
        if line_end == text.len() {
            break;
        }
        // A token left open across the newline swallows it.
        if let Some(ci) = carry {
            out[ci].0.end = line_end + 1;
        }
        line_start = line_end + 1;
    }
    out
}

fn push(out: &mut Vec<Tok>, start: usize, end: usize, kind: TokenKind) {
    if end > start {
        out.push(Tok { start: start as u32, end: end as u32, kind });
    }
}

/// Scans a quoted run from `i` (just past the opening quote). Doubled quotes always escape; backslashes
/// escape when `backslash`. Returns the end (past the closing quote) and whether it closed on this line.
fn scan_quoted(b: &[u8], mut i: usize, q: u8, backslash: bool) -> (usize, bool) {
    let n = b.len();
    while i < n {
        let c = b[i];
        if backslash && c == b'\\' {
            i += 2;
            continue;
        }
        if c == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return (i + 1, true);
        }
        i += 1;
    }
    (n, false)
}

fn find(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from > hay.len() {
        return None;
    }
    hay[from..].windows(needle.len()).position(|w| w == needle).map(|p| from + p)
}

fn scan_number(b: &[u8], mut i: usize) -> usize {
    let n = b.len();
    if b[i] == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X')) && b.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit())
    {
        i += 2;
        while i < n && b[i].is_ascii_hexdigit() {
            i += 1;
        }
        return i;
    }
    while i < n && (b[i].is_ascii_digit() || b[i] == b'_') {
        i += 1;
    }
    if i < n && b[i] == b'.' && b.get(i + 1).is_none_or(|c| c.is_ascii_digit() || !is_word_start(*c)) {
        i += 1;
        while i < n && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < n && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < n && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if j < n && b[j].is_ascii_digit() {
            while j < n && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    i
}

pub(crate) fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

pub(crate) fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 || c == b'$'
}

fn word_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && is_word_byte(b[i]) {
        i += 1;
    }
    i
}

/// Whether the byte before `i` ends a name, so a `.` there is a qualifier rather than a decimal point.
fn prev_is_name(b: &[u8], i: usize) -> bool {
    i > 0 && (is_word_byte(b[i - 1]) || matches!(b[i - 1], b')' | b'"' | b'`' | b']'))
}

/// `[` right after a name or a closing bracket indexes an array rather than opening a quoted name.
fn is_index_bracket(b: &[u8], i: usize) -> bool {
    i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b']' || b[i - 1] == b')')
}

fn followed_by_paren(b: &[u8], mut i: usize) -> bool {
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    b.get(i) == Some(&b'(')
}

fn is_operator_byte(c: u8) -> bool {
    matches!(
        c,
        b'+' | b'-'
            | b'*'
            | b'/'
            | b'%'
            | b'='
            | b'<'
            | b'>'
            | b'!'
            | b'|'
            | b'&'
            | b'^'
            | b'~'
            | b':'
            | b'?'
            | b'@'
            | b'#'
    )
}

fn utf8_len(first: u8) -> usize {
    match first {
        0xf0.. => 4,
        0xe0.. => 3,
        0xc0.. => 2,
        _ => 1,
    }
}

fn is_string_prefix(word: &str) -> bool {
    matches!(word, "E" | "e" | "N" | "n" | "X" | "x" | "B" | "b")
}

fn is_number(word: &str) -> bool {
    let w = word.strip_prefix('-').unwrap_or(word);
    !w.is_empty() && w.bytes().all(|c| c.is_ascii_digit() || c == b'.') && w.bytes().any(|c| c.is_ascii_digit())
}

/// Keywords after which `name(` is a table with a column list, not a function call.
const TABLE_INTRO: &[&str] = &["INTO", "TABLE", "REFERENCES", "JOIN", "FROM", "UPDATE", "ON", "EXISTS", "VIEW"];

const JS_WORDS: &[&str] =
    &["true", "false", "null", "undefined", "new", "var", "let", "const", "function", "return", "this"];

/// The keyword `word` spells (as its upper-case `'static` form), if any.
fn keyword(word: &str) -> Option<&'static str> {
    if word.len() > 32 || !word.is_ascii() {
        return None;
    }
    let mut buf = [0u8; 32];
    let up = &mut buf[..word.len()];
    up.copy_from_slice(word.as_bytes());
    up.make_ascii_uppercase();
    let up = std::str::from_utf8(up).ok()?;
    sql_keywords().get(up).copied()
}

fn sql_keywords() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| SQL_KEYWORDS.iter().copied().collect())
}

fn mongo_words() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| MONGO_WORDS.iter().copied().collect())
}

/// Whether `word` is a Redis command (case-insensitive).
#[cfg(test)]
pub(crate) fn is_redis_command(word: &str) -> bool {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| sag_core::dialect::REDIS_COMMANDS.iter().map(|s| s.to_string()).collect())
        .contains(&word.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use TokenKind::*;

    fn kinds(text: &str, d: Dialect) -> Vec<(&str, TokenKind)> {
        highlight(text, d).into_iter().map(|(r, k)| (&text[r], k)).collect()
    }

    fn kind_of(text: &str, d: Dialect, piece: &str) -> Option<TokenKind> {
        kinds(text, d).into_iter().find(|(t, _)| *t == piece).map(|(_, k)| k)
    }

    #[test]
    fn basic_sql() {
        let k = kinds("select a, count(*) from t where x >= 1.5e10 -- hi", Dialect::Postgres);
        assert_eq!(
            k,
            vec![
                ("select", Keyword),
                ("a", Identifier),
                (",", Punctuation),
                ("count", Keyword),
                ("(", Punctuation),
                ("*", Operator),
                (")", Punctuation),
                ("from", Keyword),
                ("t", Identifier),
                ("where", Keyword),
                ("x", Identifier),
                (">=", Operator),
                ("1.5e10", Number),
                ("-- hi", Comment),
            ]
        );
    }

    #[test]
    fn functions_and_tables_with_column_lists() {
        let s = "insert into users(id) values (lower(x), my_fn (1))";
        assert_eq!(kind_of(s, Dialect::Sqlite, "users"), Some(Identifier));
        assert_eq!(kind_of(s, Dialect::Sqlite, "lower"), Some(Function));
        assert_eq!(kind_of(s, Dialect::Sqlite, "my_fn"), Some(Function));
        // A qualified function, and a keyword after a dot is a name.
        let s = "select pg_catalog.now(), t.select from t";
        assert_eq!(kind_of(s, Dialect::Postgres, "now"), Some(Function));
        assert_eq!(kind_of(s, Dialect::Postgres, "pg_catalog"), Some(Identifier));
        assert_eq!(kinds(s, Dialect::Postgres)[9], ("select", Identifier));
    }

    #[test]
    fn numbers() {
        assert_eq!(kind_of("select 0xFF", Dialect::MySql, "0xFF"), Some(Number));
        assert_eq!(kind_of("select .5", Dialect::MySql, ".5"), Some(Number));
        assert_eq!(kind_of("select 1e-3", Dialect::MySql, "1e-3"), Some(Number));
        assert_eq!(kind_of("select 42", Dialect::MySql, "42"), Some(Number));
        // A digit inside a name is not a number.
        assert_eq!(kinds("select t1", Dialect::MySql)[1], ("t1", Identifier));
    }

    #[test]
    fn strings_with_escapes() {
        assert_eq!(kinds("select 'it''s' x", Dialect::Postgres)[1], ("'it''s'", String));
        // Backslash escapes only in MySQL (and E'' strings).
        assert_eq!(kinds(r"select 'a\'b' x", Dialect::MySql)[1], (r"'a\'b'", String));
        assert_eq!(kinds(r"select 'a\' x", Dialect::Postgres)[1], (r"'a\'", String));
        assert_eq!(kinds(r"select E'a\'b' x", Dialect::Postgres)[1], (r"E'a\'b'", String));
        assert_eq!(kinds("select N'x'", Dialect::TSql)[1], ("N'x'", String));
        assert_eq!(kinds("select X'ff'", Dialect::Sqlite)[1], ("X'ff'", String));
    }

    #[test]
    fn mysql_quotes_and_hash_comments() {
        let k = kinds("select \"a\\\"b\", `my col` # note", Dialect::MySql);
        assert_eq!(k[1], ("\"a\\\"b\"", String));
        assert_eq!(k[3], ("`my col`", QuotedIdentifier));
        assert_eq!(k[4], ("# note", Comment));
        // In Postgres "" is an identifier and # is an operator.
        assert_eq!(kinds("select \"Name\"", Dialect::Postgres)[1], ("\"Name\"", QuotedIdentifier));
        assert_eq!(kind_of("select a # b", Dialect::Postgres, "#"), Some(Operator));
    }

    #[test]
    fn tsql_brackets_and_variables() {
        let k = kinds("select [my col], @x, @@rowcount from #tmp", Dialect::TSql);
        assert_eq!(k[1], ("[my col]", QuotedIdentifier));
        assert_eq!(k[3], ("@x", Variable));
        assert_eq!(k[5], ("@@rowcount", Variable));
        assert_eq!(k[7], ("#tmp", Identifier));
    }

    #[test]
    fn dollar_quotes() {
        // A function or DO body is code between its tags.
        let s = "create function f() returns int as $$ select 1; $$ language sql";
        let k = kinds(s, Dialect::Postgres);
        let at = k.iter().position(|t| t.0 == "$$").unwrap();
        assert_eq!(
            &k[at..at + 5],
            &[("$$", String), ("select", Keyword), ("1", Number), (";", Punctuation), ("$$", String)]
        );
        assert_eq!(k[at + 5], ("language", Keyword));
        let s = "do $body$\nbegin\n  raise 'x';\nend\n$body$; select $1, $q$it's$q$";
        let k = kinds(s, Dialect::Postgres);
        assert_eq!(k[1], ("$body$", String));
        assert_eq!(k[2], ("begin", Keyword));
        assert_eq!(k[3], ("raise", Keyword));
        assert_eq!(k[4], ("'x'", String));
        assert_eq!(k[7], ("$body$", String));
        assert_eq!(k[9], ("select", Keyword));
        assert_eq!(k[10], ("$1", Variable));
        // Elsewhere it is a string.
        assert_eq!(k[12], ("$q$it's$q$", String));
        // Not a dollar quote in SQLite.
        assert_eq!(kind_of("select $$", Dialect::Sqlite, "$$"), None);
    }

    #[test]
    fn nested_comments() {
        let s = "/* a /* b */ still */ select";
        let k = kinds(s, Dialect::Postgres);
        assert_eq!(k[0], ("/* a /* b */ still */", Comment));
        assert_eq!(k[1], ("select", Keyword));
        // MySQL does not nest: the comment ends at the first */.
        let k = kinds(s, Dialect::MySql);
        assert_eq!(k[0], ("/* a /* b */", Comment));
        // Multi-line, one token.
        let s = "select /* one\ntwo\nthree */ 1";
        assert_eq!(kinds(s, Dialect::Sqlite)[1], ("/* one\ntwo\nthree */", Comment));
    }

    #[test]
    fn unterminated_at_eof() {
        assert_eq!(kinds("select 'abc", Dialect::Postgres)[1], ("'abc", String));
        assert_eq!(kinds("select 'abc\ndef", Dialect::Postgres)[1], ("'abc\ndef", String));
        assert_eq!(kinds("select /* abc\n", Dialect::Postgres)[1], ("/* abc\n", Comment));
        assert_eq!(kinds("select \"abc", Dialect::Postgres)[1], ("\"abc", QuotedIdentifier));
        assert_eq!(kinds("select $x$ abc", Dialect::Postgres)[1], ("$x$ abc", String));
        assert_eq!(kinds("select [abc", Dialect::TSql)[1], ("[abc", QuotedIdentifier));
        assert_eq!(kinds("x 'a\\", Dialect::MySql)[1], ("'a\\", String));
    }

    #[test]
    fn line_state_carries_over() {
        let lexer = Lexer::new(Dialect::Postgres);
        let mut st = LexState::Normal;
        let mut out = Vec::new();
        lexer.lex_line("select 'a", &mut st, &mut out);
        assert_eq!(st, LexState::Str { quote: b'\'', backslash: false });
        out.clear();
        lexer.lex_line("b' from t", &mut st, &mut out);
        assert_eq!(st, LexState::Normal);
        assert_eq!(out[0], Tok { start: 0, end: 2, kind: String });
        assert_eq!(out[1].kind, Keyword);
    }

    #[test]
    fn snowflake_and_clickhouse() {
        assert_eq!(kind_of("select 1 // note", Dialect::Snowflake, "// note"), Some(Comment));
        assert_eq!(kinds(r"select 'a\'b'", Dialect::ClickHouse)[1], (r"'a\'b'", String));
        assert_eq!(kinds("select `x`", Dialect::ClickHouse)[1], ("`x`", QuotedIdentifier));
        assert_eq!(kind_of("select $$a$$", Dialect::Snowflake, "$$a$$"), Some(String));
    }

    #[test]
    fn casts_and_params() {
        let k = kinds("select x::int, :name, ?", Dialect::Postgres);
        assert_eq!(k[2], ("::", Operator));
        assert_eq!(k[3], ("int", Keyword));
        assert_eq!(k[5], (":name", Variable));
        assert_eq!(k[7], ("?", Operator));
        // Comment start right after an operator.
        let k = kinds("a=--x", Dialect::Postgres);
        assert_eq!(k, vec![("a", Identifier), ("=", Operator), ("--x", Comment)]);
    }

    #[test]
    fn mongo() {
        let s = "db.users.find({ age: { $gt: 3 }, name: \"bo\\\"b\" }).limit(5) // c";
        let k = kinds(s, Dialect::Mongo);
        assert_eq!(k[0], ("db", Keyword));
        assert_eq!(k[2], ("users", Identifier));
        assert_eq!(k[4], ("find", Keyword));
        assert!(k.contains(&("$gt", Keyword)));
        assert!(k.contains(&("3", Number)));
        assert!(k.contains(&("\"bo\\\"b\"", String)));
        assert!(k.contains(&("limit", Keyword)));
        assert_eq!(k.last().unwrap(), &("// c", Comment));
        assert_eq!(kind_of("ObjectId(\"x\")", Dialect::Mongo, "ObjectId"), Some(Function));
        assert_eq!(kind_of("{$myField: 1}", Dialect::Mongo, "$myField"), Some(Variable));
        assert_eq!(kind_of("x = `a\nb`", Dialect::Mongo, "`a\nb`"), Some(String));
    }

    #[test]
    fn redis() {
        let s = "SET user:1 \"hello world\" EX 60\n# a comment\nget user:1\nHSET h f 'multi\nline'";
        let k = kinds(s, Dialect::Redis);
        assert_eq!(k[0], ("SET", Keyword));
        assert_eq!(k[1], ("user:1", Identifier));
        assert_eq!(k[2], ("\"hello world\"", String));
        assert_eq!(k[3], ("EX", Identifier));
        assert_eq!(k[4], ("60", Number));
        assert_eq!(k[5], ("# a comment", Comment));
        assert_eq!(k[6], ("get", Keyword));
        assert_eq!(k[8], ("HSET", Keyword));
        assert_eq!(k.last().unwrap(), &("'multi\nline'", String));
        assert!(is_redis_command("hgetall"));
        assert!(!is_redis_command("nope"));
    }

    #[test]
    fn non_ascii() {
        let s = "select 'héllo', naïve, \"日本\" from café -- ünï";
        let k = kinds(s, Dialect::Postgres);
        assert_eq!(k[1], ("'héllo'", String));
        assert_eq!(k[3], ("naïve", Identifier));
        assert_eq!(k[5], ("\"日本\"", QuotedIdentifier));
        assert_eq!(k[7], ("café", Identifier));
        assert_eq!(k[8], ("-- ünï", Comment));
        // Every range is on char boundaries.
        for (r, _) in highlight(s, Dialect::Postgres) {
            assert!(s.is_char_boundary(r.start) && s.is_char_boundary(r.end));
        }
    }

    #[test]
    fn every_dialect_lexes_a_mixed_script_on_boundaries() {
        let s =
            "select 'a''b', \"q\", `b`, [c], $$d$$, E'\\n', 1.5, x::int /* c /* n */ */ -- l\n# h\n// s\n@v :p $1 ünï";
        for d in [
            Dialect::Postgres,
            Dialect::MySql,
            Dialect::Sqlite,
            Dialect::DuckDb,
            Dialect::ClickHouse,
            Dialect::TSql,
            Dialect::Snowflake,
            Dialect::Generic,
            Dialect::Mongo,
            Dialect::Redis,
        ] {
            let toks = highlight(s, d);
            let mut last = 0;
            for (r, _) in &toks {
                assert!(r.start >= last, "{d:?}: overlapping tokens {toks:?}");
                assert!(s.is_char_boundary(r.start) && s.is_char_boundary(r.end), "{d:?}");
                last = r.end;
            }
            assert!(!toks.is_empty());
        }
    }
}
