//! A mongosh subset, parsed in Rust (no JavaScript engine).
//!
//! Statements are `show dbs|collections`, `use <db>`, or an expression: a chain of member accesses and
//! calls starting at `db` (`db.users.find({…}).sort({…}).limit(5)`, `db.getCollection('x')`, `db['x']`...).
//! Arguments are relaxed JavaScript object literals evaluated straight to BSON: unquoted keys, single,
//! double or back quotes, trailing commas, comments, `ObjectId("…")`, `ISODate("…")`, `new Date(…)`,
//! `NumberLong`/`NumberInt`/`NumberDecimal`, `UUID("…")`, `/regex/flags`, Extended JSON wrappers
//! (`{"$oid": "…"}`)...
//!
//! Errors carry the byte offset they refer to.

use mongodb::bson::spec::BinarySubtype;
use mongodb::bson::{
    Binary, Bson, DateTime, Decimal128, Document, JavaScriptCodeWithScope, Regex, Timestamp, oid::ObjectId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    /// Byte offset in the source.
    pub pos: usize,
}

impl ParseError {
    pub fn new(message: impl Into<String>, pos: usize) -> Self {
        ParseError { message: message.into(), pos }
    }

    /// As a [`sag_core::DbError`] with a 1-based character position in `src`.
    pub fn into_db(self, src: &str) -> sag_core::DbError {
        let pos = self.pos.min(src.len());
        let mut p = pos;
        while p > 0 && !src.is_char_boundary(p) {
            p -= 1;
        }
        let chars = src[..p].chars().count();
        let line = src[..p].matches('\n').count() + 1;
        let col = src[..p].rsplit('\n').next().map(|l| l.chars().count()).unwrap_or(0) + 1;
        let mut e = sag_core::DbError::new(format!("{} (line {line}, column {col})", self.message));
        e.position = Some(chars + 1);
        e
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at offset {}", self.message, self.pos)
    }
}

impl std::error::Error for ParseError {}

type PResult<T> = Result<T, ParseError>;

/// An unevaluated expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Lit(Bson, usize),
    Ident(String, usize),
    Member(Box<Expr>, String, usize),
    Index(Box<Expr>, Box<Expr>, usize),
    Call(Box<Expr>, Vec<Expr>, usize),
    New(Box<Expr>, Vec<Expr>, usize),
    Object(Vec<(String, Expr)>, usize),
    Array(Vec<Expr>, usize),
    Neg(Box<Expr>, usize),
}

impl Expr {
    pub fn pos(&self) -> usize {
        match self {
            Expr::Lit(_, p)
            | Expr::Ident(_, p)
            | Expr::Member(_, _, p)
            | Expr::Index(_, _, p)
            | Expr::Call(_, _, p)
            | Expr::New(_, _, p)
            | Expr::Object(_, p)
            | Expr::Array(_, p)
            | Expr::Neg(_, p) => *p,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// `show <what>`.
    Show(String, usize),
    /// `use <db>`.
    Use(String, usize),
    Expr(Expr),
}

pub fn parse_statement(src: &str) -> PResult<Statement> {
    let mut p = Parser { s: src, b: src.as_bytes(), i: 0 };
    p.ws()?;
    if p.i >= p.b.len() {
        return Err(ParseError::new("Empty statement", 0));
    }
    // `show x` / `use x`: a keyword followed by a word, not by `.` or `(`.
    let save = p.i;
    if let Some(word) = p.peek_ident() {
        if word == "show" || word == "use" {
            let kw_pos = p.i;
            p.i += word.len();
            let after_kw = p.i;
            p.ws()?;
            let rest_start = p.i;
            if p.i > after_kw && p.i < p.b.len() && !matches!(p.b[p.i], b'.' | b'(' | b'[' | b'=') {
                // The argument runs to the end of the line (database names may contain '-').
                let end = src[rest_start..].find(['\n', ';']).map(|e| rest_start + e).unwrap_or(src.len());
                let arg = src[rest_start..end].trim().trim_matches(['"', '\'']).to_string();
                p.i = end;
                p.ws()?;
                while p.i < p.b.len() && p.b[p.i] == b';' {
                    p.i += 1;
                    p.ws()?;
                }
                if p.i < p.b.len() {
                    return Err(ParseError::new("Unexpected text after the command", p.i));
                }
                if arg.is_empty() {
                    return Err(ParseError::new(format!("`{word}` needs an argument"), kw_pos));
                }
                return Ok(if word == "show" {
                    Statement::Show(arg, rest_start)
                } else {
                    Statement::Use(arg, rest_start)
                });
            }
        }
        if matches!(word, "var" | "let" | "const") {
            return Err(ParseError::new("Variables are not supported; write one command per statement", p.i));
        }
    }
    p.i = save;
    let e = p.expr()?;
    p.ws()?;
    while p.i < p.b.len() && p.b[p.i] == b';' {
        p.i += 1;
        p.ws()?;
    }
    if p.i < p.b.len() {
        return Err(ParseError::new(
            "Unexpected text after the command (one command per statement; separate commands with ';' or new lines)",
            p.i,
        ));
    }
    Ok(Statement::Expr(e))
}

/// Parses relaxed JSON / a JavaScript literal (a filter typed in a data tab, an edited cell) into BSON.
pub fn parse_value(src: &str) -> PResult<Bson> {
    let mut p = Parser { s: src, b: src.as_bytes(), i: 0 };
    p.ws()?;
    if p.i >= p.b.len() {
        return Err(ParseError::new("Empty value", 0));
    }
    let e = p.expr()?;
    p.ws()?;
    if p.i < p.b.len() {
        return Err(ParseError::new("Unexpected text after the value", p.i));
    }
    eval(&e)
}

/// Parses a document (a filter): `{…}`; empty text is `{}`.
pub fn parse_document(src: &str) -> PResult<Document> {
    if src.trim().is_empty() {
        return Ok(Document::new());
    }
    match parse_value(src)? {
        Bson::Document(d) => Ok(d),
        _ => Err(ParseError::new("Expected a document such as { field: value }", src.len() - src.trim_start().len())),
    }
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

impl<'a> Parser<'a> {
    fn err<T>(&self, msg: impl Into<String>) -> PResult<T> {
        Err(ParseError::new(msg, self.i))
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    /// Skips white space and comments.
    fn ws(&mut self) -> PResult<()> {
        loop {
            match self.peek() {
                Some(c) if c.is_ascii_whitespace() => self.i += 1,
                Some(b'/') if self.b.get(self.i + 1) == Some(&b'/') => {
                    while self.i < self.b.len() && self.b[self.i] != b'\n' {
                        self.i += 1;
                    }
                }
                Some(b'/') if self.b.get(self.i + 1) == Some(&b'*') => {
                    let start = self.i;
                    match self.s[self.i + 2..].find("*/") {
                        Some(e) => self.i += 2 + e + 2,
                        None => return Err(ParseError::new("Unterminated comment", start)),
                    }
                }
                Some(0xC2) if self.b.get(self.i + 1) == Some(&0xA0) => self.i += 2, // nbsp
                _ => return Ok(()),
            }
        }
    }

    fn peek_ident(&self) -> Option<&'a str> {
        let rest = &self.s[self.i..];
        let mut chars = rest.char_indices();
        let (_, c0) = chars.next()?;
        if !is_ident_start(c0) {
            return None;
        }
        let end = chars.find(|(_, c)| !is_ident_char(*c)).map(|(i, _)| i).unwrap_or(rest.len());
        Some(&rest[..end])
    }

    fn ident(&mut self) -> PResult<String> {
        match self.peek_ident() {
            Some(w) => {
                self.i += w.len();
                Ok(w.to_string())
            }
            None => self.err("Expected a name"),
        }
    }

    fn expect(&mut self, c: u8) -> PResult<()> {
        self.ws()?;
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            self.err(format!("Expected '{}'", c as char))
        }
    }

    fn expr(&mut self) -> PResult<Expr> {
        self.ws()?;
        let mut e = self.unary()?;
        // Postfix: .name ?.name [expr] (args)
        loop {
            let save = self.i;
            self.ws()?;
            match self.peek() {
                Some(b'.') if !self.b.get(self.i + 1).is_some_and(|c| c.is_ascii_digit()) => {
                    let pos = self.i;
                    self.i += 1;
                    self.ws()?;
                    let name = self.ident().map_err(|_| ParseError::new("Expected a name after '.'", self.i))?;
                    e = Expr::Member(Box::new(e), name, pos);
                }
                Some(b'?') if self.b.get(self.i + 1) == Some(&b'.') => {
                    let pos = self.i;
                    self.i += 2;
                    self.ws()?;
                    let name = self.ident()?;
                    e = Expr::Member(Box::new(e), name, pos);
                }
                Some(b'[') => {
                    let pos = self.i;
                    self.i += 1;
                    let idx = self.expr()?;
                    self.expect(b']')?;
                    e = match idx {
                        Expr::Lit(Bson::String(s), _) => Expr::Member(Box::new(e), s, pos),
                        other => Expr::Index(Box::new(e), Box::new(other), pos),
                    };
                }
                Some(b'(') => {
                    let pos = self.i;
                    self.i += 1;
                    let args = self.list(b')')?;
                    e = Expr::Call(Box::new(e), args, pos);
                }
                _ => {
                    self.i = save;
                    return Ok(e);
                }
            }
        }
    }

    fn unary(&mut self) -> PResult<Expr> {
        self.ws()?;
        let pos = self.i;
        match self.peek() {
            Some(b'-') => {
                self.i += 1;
                let inner = self.unary()?;
                Ok(Expr::Neg(Box::new(inner), pos))
            }
            Some(b'+') => {
                self.i += 1;
                self.unary()
            }
            _ => self.primary(),
        }
    }

    /// Comma-separated expressions up to `close` (trailing comma allowed).
    fn list(&mut self, close: u8) -> PResult<Vec<Expr>> {
        let mut out = Vec::new();
        loop {
            self.ws()?;
            if self.peek() == Some(close) {
                self.i += 1;
                return Ok(out);
            }
            if self.peek().is_none() {
                return self.err(format!("Missing '{}'", close as char));
            }
            out.push(self.expr()?);
            self.ws()?;
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(c) if c == close => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'=') if self.b.get(self.i + 1) == Some(&b'>') => {
                    return self.err("JavaScript functions are not supported");
                }
                None => return self.err(format!("Missing '{}'", close as char)),
                Some(_) => return self.err(format!("Expected ',' or '{}'", close as char)),
            }
        }
    }

    fn primary(&mut self) -> PResult<Expr> {
        self.ws()?;
        let pos = self.i;
        let Some(c) = self.peek() else { return self.err("Unexpected end of input") };
        match c {
            b'{' => {
                self.i += 1;
                self.object(pos)
            }
            b'[' => {
                self.i += 1;
                Ok(Expr::Array(self.list(b']')?, pos))
            }
            b'(' => {
                self.i += 1;
                let e = self.expr()?;
                self.ws()?;
                if self.peek() == Some(b',') || (self.peek() == Some(b'=') && self.b.get(self.i + 1) == Some(&b'>')) {
                    return self.err("JavaScript functions are not supported");
                }
                self.expect(b')')?;
                Ok(e)
            }
            b'"' | b'\'' | b'`' => Ok(Expr::Lit(Bson::String(self.string()?), pos)),
            b'/' => self.regex(),
            b'0'..=b'9' | b'.' => self.number(),
            _ => {
                let Some(word) = self.peek_ident() else {
                    return self.err(format!("Unexpected character '{}'", self.s[self.i..].chars().next().unwrap()));
                };
                self.i += word.len();
                match word {
                    "true" => Ok(Expr::Lit(Bson::Boolean(true), pos)),
                    "false" => Ok(Expr::Lit(Bson::Boolean(false), pos)),
                    "null" => Ok(Expr::Lit(Bson::Null, pos)),
                    "undefined" => Ok(Expr::Lit(Bson::Undefined, pos)),
                    "NaN" => Ok(Expr::Lit(Bson::Double(f64::NAN), pos)),
                    "Infinity" => Ok(Expr::Lit(Bson::Double(f64::INFINITY), pos)),
                    "function" | "async" => Err(ParseError::new("JavaScript functions are not supported", pos)),
                    "new" => {
                        self.ws()?;
                        let name_pos = self.i;
                        let name = self.ident()?;
                        let mut callee = Expr::Ident(name, name_pos);
                        self.ws()?;
                        while self.peek() == Some(b'.') {
                            let p = self.i;
                            self.i += 1;
                            let n = self.ident()?;
                            callee = Expr::Member(Box::new(callee), n, p);
                            self.ws()?;
                        }
                        let args = if self.peek() == Some(b'(') {
                            self.i += 1;
                            self.list(b')')?
                        } else {
                            Vec::new()
                        };
                        Ok(Expr::New(Box::new(callee), args, pos))
                    }
                    w => {
                        // `x => …`
                        let save = self.i;
                        self.ws()?;
                        if self.peek() == Some(b'=') && self.b.get(self.i + 1) == Some(&b'>') {
                            return Err(ParseError::new("JavaScript functions are not supported", pos));
                        }
                        self.i = save;
                        Ok(Expr::Ident(w.to_string(), pos))
                    }
                }
            }
        }
    }

    fn object(&mut self, pos: usize) -> PResult<Expr> {
        let mut fields = Vec::new();
        loop {
            self.ws()?;
            let key_pos = self.i;
            let key = match self.peek() {
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Expr::Object(fields, pos));
                }
                None => return Err(ParseError::new("Missing '}'", pos)),
                Some(b'"' | b'\'' | b'`') => self.string()?,
                Some(b'0'..=b'9') => {
                    let start = self.i;
                    while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == b'.') {
                        self.i += 1;
                    }
                    self.s[start..self.i].to_string()
                }
                Some(b'[') => return self.err("Computed keys are not supported"),
                Some(b'.') if self.s[self.i..].starts_with("...") => return self.err("Spread syntax is not supported"),
                _ => self.ident().map_err(|_| ParseError::new("Expected a field name", key_pos))?,
            };
            self.ws()?;
            match self.peek() {
                Some(b':') => self.i += 1,
                Some(b',' | b'}') => {
                    return Err(ParseError::new(
                        format!(
                            "Field '{key}' has no value (shorthand properties need variables, which are not supported)"
                        ),
                        key_pos,
                    ));
                }
                Some(b'(') => return Err(ParseError::new("Methods in objects are not supported", self.i)),
                _ => return self.err(format!("Expected ':' after '{key}'")),
            }
            let value = self.expr()?;
            fields.push((key, value));
            self.ws()?;
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Expr::Object(fields, pos));
                }
                None => return Err(ParseError::new("Missing '}'", pos)),
                _ => return self.err("Expected ',' or '}'"),
            }
        }
    }

    fn string(&mut self) -> PResult<String> {
        let start = self.i;
        let q = self.b[self.i];
        self.i += 1;
        let mut out = String::new();
        let mut run = self.i;
        loop {
            let Some(c) = self.peek() else {
                return Err(ParseError::new("Unterminated string", start));
            };
            if c == q {
                out.push_str(&self.s[run..self.i]);
                self.i += 1;
                return Ok(out);
            }
            match c {
                b'\\' => {
                    out.push_str(&self.s[run..self.i]);
                    self.i += 1;
                    let Some(e) = self.peek() else {
                        return Err(ParseError::new("Unterminated string", start));
                    };
                    self.i += 1;
                    match e {
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'v' => out.push('\u{b}'),
                        b'0' if !self.peek().is_some_and(|c| c.is_ascii_digit()) => out.push('\0'),
                        b'\n' => {}
                        b'\r' => {
                            if self.peek() == Some(b'\n') {
                                self.i += 1;
                            }
                        }
                        b'x' => {
                            let h = self.s.get(self.i..self.i + 2).and_then(|h| u32::from_str_radix(h, 16).ok());
                            match h.and_then(char::from_u32) {
                                Some(ch) => {
                                    out.push(ch);
                                    self.i += 2;
                                }
                                None => return self.err("Invalid \\x escape"),
                            }
                        }
                        b'u' => {
                            let ch = self.unicode_escape()?;
                            out.push(ch);
                        }
                        _ => {
                            // Any other escaped character stands for itself (\" \' \\ \/ \`).
                            let ch = self.s[self.i - 1..].chars().next().unwrap();
                            out.push(ch);
                            self.i += ch.len_utf8() - 1;
                        }
                    }
                    run = self.i;
                }
                b'$' if q == b'`' && self.b.get(self.i + 1) == Some(&b'{') => {
                    return self.err("Template substitutions are not supported");
                }
                b'\n' if q != b'`' => return Err(ParseError::new("Unterminated string", start)),
                _ => self.i += 1,
            }
        }
    }

    fn unicode_escape(&mut self) -> PResult<char> {
        let read_hex4 = |p: &mut Parser| -> PResult<u32> {
            let h = p.s.get(p.i..p.i + 4).and_then(|h| u32::from_str_radix(h, 16).ok());
            match h {
                Some(v) => {
                    p.i += 4;
                    Ok(v)
                }
                None => p.err("Invalid \\u escape"),
            }
        };
        if self.peek() == Some(b'{') {
            let end = self.s[self.i..].find('}').map(|e| self.i + e);
            let Some(end) = end else { return self.err("Invalid \\u{…} escape") };
            let v = u32::from_str_radix(&self.s[self.i + 1..end], 16).ok().and_then(char::from_u32);
            self.i = end + 1;
            return v.ok_or_else(|| ParseError::new("Invalid \\u{…} escape", self.i));
        }
        let hi = read_hex4(self)?;
        if (0xD800..0xDC00).contains(&hi) && self.s[self.i..].starts_with("\\u") {
            let save = self.i;
            self.i += 2;
            let lo = read_hex4(self)?;
            if (0xDC00..0xE000).contains(&lo) {
                let c = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                return char::from_u32(c).ok_or_else(|| ParseError::new("Invalid surrogate pair", save));
            }
            self.i = save;
        }
        Ok(char::from_u32(hi).unwrap_or('\u{fffd}'))
    }

    fn regex(&mut self) -> PResult<Expr> {
        let start = self.i;
        self.i += 1;
        let mut in_class = false;
        let mut pattern = String::new();
        let mut run = self.i;
        loop {
            let Some(c) = self.peek() else { return Err(ParseError::new("Unterminated regular expression", start)) };
            match c {
                b'\\' => {
                    self.i += 2;
                }
                b'[' => {
                    in_class = true;
                    self.i += 1;
                }
                b']' => {
                    in_class = false;
                    self.i += 1;
                }
                b'/' if !in_class => {
                    pattern.push_str(&self.s[run..self.i]);
                    self.i += 1;
                    break;
                }
                b'\n' => return Err(ParseError::new("Unterminated regular expression", start)),
                _ => self.i += 1,
            }
            if self.i > self.b.len() {
                return Err(ParseError::new("Unterminated regular expression", start));
            }
        }
        run = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.i += 1;
        }
        let flags = &self.s[run..self.i];
        for f in flags.chars() {
            if !"imsxlgyu".contains(f) {
                return Err(ParseError::new(format!("Unsupported regular expression flag '{f}'"), run));
            }
        }
        // `g`, `y` and `u` mean nothing to the server.
        let flags: String = flags.chars().filter(|c| "imsxl".contains(*c)).collect();
        Ok(Expr::Lit(Bson::RegularExpression(regex(pattern, flags)), start))
    }

    fn number(&mut self) -> PResult<Expr> {
        let start = self.i;
        let rest = &self.s[self.i..];
        if rest.starts_with("0x") || rest.starts_with("0X") {
            self.i += 2;
            let h = self.i;
            while self.peek().is_some_and(|c| c.is_ascii_hexdigit() || c == b'_') {
                self.i += 1;
            }
            let digits = self.s[h..self.i].replace('_', "");
            let v =
                i64::from_str_radix(&digits, 16).map_err(|_| ParseError::new("Invalid hexadecimal number", start))?;
            return Ok(Expr::Lit(int_bson(v), start));
        }
        let mut float = false;
        while let Some(c) = self.peek() {
            match c {
                b'0'..=b'9' | b'_' => self.i += 1,
                b'.' if !float
                    && self.b.get(self.i + 1).is_none_or(|c| c.is_ascii_digit() || !c.is_ascii_alphabetic()) =>
                {
                    float = true;
                    self.i += 1;
                }
                b'e' | b'E' => {
                    float = true;
                    self.i += 1;
                    if matches!(self.peek(), Some(b'+' | b'-')) {
                        self.i += 1;
                    }
                }
                _ => break,
            }
        }
        let text = self.s[start..self.i].replace('_', "");
        if self.peek() == Some(b'n') {
            // BigInt literal.
            self.i += 1;
            let v: i64 = text.parse().map_err(|_| ParseError::new("Invalid integer", start))?;
            return Ok(Expr::Lit(Bson::Int64(v), start));
        }
        if self.peek().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_' || c == b'$') {
            return self.err("Invalid number");
        }
        if !float && let Ok(v) = text.parse::<i64>() {
            return Ok(Expr::Lit(int_bson(v), start));
        }
        let v: f64 = text.parse().map_err(|_| ParseError::new(format!("Invalid number '{text}'"), start))?;
        Ok(Expr::Lit(Bson::Double(v), start))
    }
}

/// A BSON regular expression (options sorted, as the server stores them).
pub fn regex(pattern: impl Into<String>, options: impl AsRef<str>) -> Regex {
    let mut chars: Vec<char> = options.as_ref().chars().collect();
    chars.sort_unstable();
    chars.dedup();
    Regex { pattern: pattern.into(), options: chars.into_iter().collect() }
}

/// An integer as Int32 when it fits, Int64 otherwise.
pub fn int_bson(v: i64) -> Bson {
    match i32::try_from(v) {
        Ok(i) => Bson::Int32(i),
        Err(_) => Bson::Int64(v),
    }
}

// ---------------------------------------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------------------------------------

/// Evaluates a literal expression to BSON.
pub fn eval(e: &Expr) -> PResult<Bson> {
    match e {
        Expr::Lit(b, _) => Ok(b.clone()),
        Expr::Object(fields, _) => {
            let mut d = Document::new();
            for (k, v) in fields {
                d.insert(k.clone(), eval(v)?);
            }
            match ext_json(&d) {
                Some(r) => r.map_err(|m| ParseError::new(m, e.pos())),
                None => Ok(Bson::Document(d)),
            }
        }
        Expr::Array(items, _) => Ok(Bson::Array(items.iter().map(eval).collect::<PResult<_>>()?)),
        Expr::Neg(inner, pos) => match eval(inner)? {
            Bson::Int32(i) => Ok(int_bson(-(i as i64))),
            Bson::Int64(i) => {
                Ok(int_bson(i.checked_neg().ok_or_else(|| ParseError::new("Number out of range", *pos))?))
            }
            Bson::Double(f) => Ok(Bson::Double(-f)),
            Bson::Decimal128(d) => {
                let s = d.to_string();
                let neg = if let Some(rest) = s.strip_prefix('-') { rest.to_string() } else { format!("-{s}") };
                neg.parse::<Decimal128>().map(Bson::Decimal128).map_err(|_| ParseError::new("Invalid decimal", *pos))
            }
            _ => Err(ParseError::new("'-' applies to numbers only", *pos)),
        },
        Expr::Ident(name, pos) => match name.as_str() {
            "MinKey" => Ok(Bson::MinKey),
            "MaxKey" => Ok(Bson::MaxKey),
            _ => Err(ParseError::new(
                format!("Unknown name '{name}' (variables are not supported; quote strings)"),
                *pos,
            )),
        },
        Expr::Call(callee, args, pos) | Expr::New(callee, args, pos) => {
            let is_new = matches!(e, Expr::New(..));
            match callee.as_ref() {
                Expr::Ident(name, _) => construct(name, args, *pos, is_new),
                Expr::Member(obj, method, _) => match (obj.as_ref(), method.as_str()) {
                    (Expr::Ident(o, _), "now") if o == "Date" => Ok(Bson::Int64(DateTime::now().timestamp_millis())),
                    (Expr::Ident(o, _), "createFromHexString") if o == "ObjectId" => {
                        construct("ObjectId", args, *pos, true)
                    }
                    (Expr::Ident(o, _), "createFromTime") if o == "ObjectId" => {
                        let secs = num_arg(args, 0, *pos)? as u32;
                        let mut bytes = [0u8; 12];
                        bytes[..4].copy_from_slice(&secs.to_be_bytes());
                        Ok(Bson::ObjectId(ObjectId::from_bytes(bytes)))
                    }
                    (Expr::Ident(o, _), "fromString" | "fromNumber" | "fromInt")
                        if o == "Long" || o == "NumberLong" =>
                    {
                        construct("NumberLong", args, *pos, true)
                    }
                    (Expr::Ident(o, _), "fromString") if o == "Decimal128" => construct("Decimal128", args, *pos, true),
                    _ => Err(ParseError::new(format!("Unsupported function '{method}'"), *pos)),
                },
                other => Err(ParseError::new("Unsupported expression", other.pos())),
            }
        }
        Expr::Member(obj, name, pos) => match (obj.as_ref(), name.as_str()) {
            (Expr::Ident(o, _), "MAX_SAFE_INTEGER") if o == "Number" => Ok(Bson::Int64(9_007_199_254_740_991)),
            (Expr::Ident(o, _), "MIN_SAFE_INTEGER") if o == "Number" => Ok(Bson::Int64(-9_007_199_254_740_991)),
            _ => Err(ParseError::new(format!("Unsupported expression '.{name}'"), *pos)),
        },
        Expr::Index(_, _, pos) => Err(ParseError::new("Unsupported expression", *pos)),
    }
}

fn str_arg(args: &[Expr], i: usize, pos: usize, what: &str) -> PResult<String> {
    match args.get(i).map(eval).transpose()? {
        Some(Bson::String(s)) => Ok(s),
        Some(_) => Err(ParseError::new(format!("{what} expects a string"), args[i].pos())),
        None => Err(ParseError::new(format!("{what} expects a string argument"), pos)),
    }
}

fn num_arg(args: &[Expr], i: usize, pos: usize) -> PResult<f64> {
    match args.get(i).map(eval).transpose()? {
        Some(Bson::Int32(v)) => Ok(v as f64),
        Some(Bson::Int64(v)) => Ok(v as f64),
        Some(Bson::Double(v)) => Ok(v),
        Some(Bson::String(s)) => s.trim().parse().map_err(|_| ParseError::new("Expected a number", args[i].pos())),
        _ => Err(ParseError::new("Expected a number", args.get(i).map(Expr::pos).unwrap_or(pos))),
    }
}

/// `ObjectId(…)`, `ISODate(…)`, `NumberLong(…)`...
fn construct(name: &str, args: &[Expr], pos: usize, is_new: bool) -> PResult<Bson> {
    let arg_pos = |i: usize| args.get(i).map(Expr::pos).unwrap_or(pos);
    match name {
        "ObjectId" | "ObjectID" => {
            if args.is_empty() {
                return Ok(Bson::ObjectId(ObjectId::new()));
            }
            match eval(&args[0])? {
                Bson::ObjectId(o) => Ok(Bson::ObjectId(o)),
                Bson::String(s) => ObjectId::parse_str(s.trim()).map(Bson::ObjectId).map_err(|_| {
                    ParseError::new(format!("Invalid ObjectId \"{s}\": expected 24 hex digits"), arg_pos(0))
                }),
                _ => Err(ParseError::new("ObjectId expects a hex string", arg_pos(0))),
            }
        }
        "ISODate" | "Date" => {
            if args.is_empty() {
                return Ok(Bson::DateTime(DateTime::now()));
            }
            if name == "Date" && !is_new {
                // `Date()` without `new` is a string in JavaScript; a date is what people mean.
                return Ok(Bson::DateTime(DateTime::now()));
            }
            if args.len() >= 2 {
                let mut parts = [0i64, 0, 1, 0, 0, 0, 0];
                for (i, p) in parts.iter_mut().enumerate().take(args.len().min(7)) {
                    *p = num_arg(args, i, pos)? as i64;
                }
                let days = days_from_civil(parts[0], parts[1] + 1, parts[2]);
                let ms = days * 86_400_000 + parts[3] * 3_600_000 + parts[4] * 60_000 + parts[5] * 1000 + parts[6];
                return Ok(Bson::DateTime(DateTime::from_millis(ms)));
            }
            match eval(&args[0])? {
                Bson::String(s) => {
                    parse_iso_date(&s).map(|ms| Bson::DateTime(DateTime::from_millis(ms))).ok_or_else(|| {
                        ParseError::new(
                            format!("Invalid date \"{s}\": expected ISO-8601 such as 2024-01-31T12:00:00Z"),
                            arg_pos(0),
                        )
                    })
                }
                Bson::Int32(v) => Ok(Bson::DateTime(DateTime::from_millis(v as i64))),
                Bson::Int64(v) => Ok(Bson::DateTime(DateTime::from_millis(v))),
                Bson::Double(v) => Ok(Bson::DateTime(DateTime::from_millis(v as i64))),
                Bson::DateTime(d) => Ok(Bson::DateTime(d)),
                _ => Err(ParseError::new("Date expects a string or milliseconds", arg_pos(0))),
            }
        }
        "NumberLong" | "Long" | "Int64" => {
            if args.is_empty() {
                return Ok(Bson::Int64(0));
            }
            match eval(&args[0])? {
                Bson::String(s) => s
                    .trim()
                    .parse::<i64>()
                    .map(Bson::Int64)
                    .map_err(|_| ParseError::new(format!("Invalid NumberLong \"{s}\""), arg_pos(0))),
                Bson::Int32(v) => Ok(Bson::Int64(v as i64)),
                Bson::Int64(v) => Ok(Bson::Int64(v)),
                Bson::Double(v) if v.fract() == 0.0 => Ok(Bson::Int64(v as i64)),
                _ => Err(ParseError::new("NumberLong expects an integer", arg_pos(0))),
            }
        }
        "NumberInt" | "Int32" => {
            if args.is_empty() {
                return Ok(Bson::Int32(0));
            }
            let v = match eval(&args[0])? {
                Bson::String(s) => s.trim().parse::<i64>().ok(),
                Bson::Int32(v) => Some(v as i64),
                Bson::Int64(v) => Some(v),
                Bson::Double(v) => Some(v.trunc() as i64),
                _ => None,
            };
            v.and_then(|v| i32::try_from(v).ok())
                .map(Bson::Int32)
                .ok_or_else(|| ParseError::new("NumberInt expects a 32-bit integer", arg_pos(0)))
        }
        "NumberDecimal" | "Decimal128" => {
            let text = match args.first().map(eval).transpose()? {
                None => "0".to_string(),
                Some(Bson::String(s)) => s,
                Some(Bson::Int32(v)) => v.to_string(),
                Some(Bson::Int64(v)) => v.to_string(),
                Some(Bson::Double(v)) => v.to_string(),
                Some(_) => return Err(ParseError::new("NumberDecimal expects a string", arg_pos(0))),
            };
            text.trim()
                .parse::<Decimal128>()
                .map(Bson::Decimal128)
                .map_err(|_| ParseError::new(format!("Invalid decimal \"{text}\""), arg_pos(0)))
        }
        "Double" | "Number" => Ok(Bson::Double(num_arg(args, 0, pos)?)),
        "String" => Ok(Bson::String(match args.first().map(eval).transpose()? {
            Some(Bson::String(s)) => s,
            Some(other) => other.to_string(),
            None => String::new(),
        })),
        "Boolean" => Ok(Bson::Boolean(match args.first().map(eval).transpose()? {
            Some(Bson::Boolean(b)) => b,
            Some(Bson::Null) | None => false,
            Some(Bson::String(s)) => !s.is_empty(),
            Some(Bson::Int32(v)) => v != 0,
            Some(Bson::Int64(v)) => v != 0,
            Some(Bson::Double(v)) => v != 0.0 && !v.is_nan(),
            Some(_) => true,
        })),
        "UUID" => {
            if args.is_empty() {
                return Ok(uuid_bson(uuid::Uuid::new_v4()));
            }
            let s = str_arg(args, 0, pos, "UUID")?;
            uuid::Uuid::parse_str(s.trim())
                .map(uuid_bson)
                .map_err(|_| ParseError::new(format!("Invalid UUID \"{s}\""), arg_pos(0)))
        }
        "BinData" => {
            let sub = num_arg(args, 0, pos)? as u8;
            let b64 = str_arg(args, 1, pos, "BinData")?;
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|_| ParseError::new("Invalid base64", arg_pos(1)))?;
            Ok(Bson::Binary(Binary { subtype: BinarySubtype::from(sub), bytes }))
        }
        "HexData" => {
            let sub = num_arg(args, 0, pos)? as u8;
            let hex = str_arg(args, 1, pos, "HexData")?;
            let bytes =
                sag_core::format::hex_to_bytes(&hex).ok_or_else(|| ParseError::new("Invalid hex", arg_pos(1)))?;
            Ok(Bson::Binary(Binary { subtype: BinarySubtype::from(sub), bytes }))
        }
        "Timestamp" => {
            if let Some(Bson::Document(d)) = args.first().map(eval).transpose()? {
                let t = d.get("t").and_then(bson_u32).unwrap_or(0);
                let i = d.get("i").and_then(bson_u32).unwrap_or(0);
                return Ok(Bson::Timestamp(Timestamp { time: t, increment: i }));
            }
            let t = if args.is_empty() { 0.0 } else { num_arg(args, 0, pos)? };
            let i = if args.len() > 1 { num_arg(args, 1, pos)? } else { 0.0 };
            Ok(Bson::Timestamp(Timestamp { time: t as u32, increment: i as u32 }))
        }
        "MinKey" => Ok(Bson::MinKey),
        "MaxKey" => Ok(Bson::MaxKey),
        "RegExp" => {
            let pat = match args.first().map(eval).transpose()? {
                Some(Bson::String(s)) => s,
                Some(Bson::RegularExpression(r)) => r.pattern,
                _ => return Err(ParseError::new("RegExp expects a pattern", arg_pos(0))),
            };
            let flags = if args.len() > 1 { str_arg(args, 1, pos, "RegExp")? } else { String::new() };
            let flags: String = flags.chars().filter(|c| "imsxl".contains(*c)).collect();
            Ok(Bson::RegularExpression(regex(pat, flags)))
        }
        "Code" => {
            let code = str_arg(args, 0, pos, "Code")?;
            match args.get(1).map(eval).transpose()? {
                Some(Bson::Document(scope)) => {
                    Ok(Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope { code, scope }))
                }
                _ => Ok(Bson::JavaScriptCode(code)),
            }
        }
        "DBRef" => {
            let ns = str_arg(args, 0, pos, "DBRef")?;
            let id = args.get(1).map(eval).transpose()?.unwrap_or(Bson::Null);
            let mut d = Document::new();
            d.insert("$ref", ns);
            d.insert("$id", id);
            if let Some(db) = args.get(2).map(eval).transpose()? {
                d.insert("$db", db);
            }
            Ok(Bson::Document(d))
        }
        _ => Err(ParseError::new(format!("Unknown function '{name}'"), pos)),
    }
}

fn bson_u32(b: &Bson) -> Option<u32> {
    match b {
        Bson::Int32(v) => u32::try_from(*v).ok(),
        Bson::Int64(v) => u32::try_from(*v).ok(),
        Bson::Double(v) => Some(*v as u32),
        _ => None,
    }
}

pub fn uuid_bson(u: uuid::Uuid) -> Bson {
    Bson::Binary(Binary { subtype: BinarySubtype::Uuid, bytes: u.as_bytes().to_vec() })
}

/// Recognises Extended JSON wrappers (`{"$oid": "…"}`, `{"$date": …}`...). `None`: an ordinary document.
pub fn ext_json(d: &Document) -> Option<Result<Bson, String>> {
    let first = d.keys().next()?;
    if !first.starts_with('$') {
        return None;
    }
    if d.len() == 2 && d.contains_key("$code") && d.contains_key("$scope") {
        let code = d.get_str("$code").ok()?.to_string();
        let scope = d.get_document("$scope").ok()?.clone();
        return Some(Ok(Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope { code, scope })));
    }
    if d.len() == 2 && d.contains_key("$binary") && d.contains_key("$type") {
        // Extended JSON v1.
        let b64 = d.get_str("$binary").ok()?;
        let ty = d.get_str("$type").ok()?;
        return Some(binary_from(b64, ty));
    }
    if d.len() != 1 {
        return None;
    }
    let v = d.get(first)?;
    let s = || match v {
        Bson::String(s) => Ok(s.as_str()),
        _ => Err(format!("{first} expects a string")),
    };
    Some(match first.as_str() {
        "$oid" => s()
            .and_then(|s| ObjectId::parse_str(s).map(Bson::ObjectId).map_err(|_| format!("Invalid ObjectId \"{s}\""))),
        "$date" => match v {
            Bson::String(t) => parse_iso_date(t)
                .map(|ms| Bson::DateTime(DateTime::from_millis(ms)))
                .ok_or_else(|| format!("Invalid date \"{t}\"")),
            Bson::Int32(ms) => Ok(Bson::DateTime(DateTime::from_millis(*ms as i64))),
            Bson::Int64(ms) => Ok(Bson::DateTime(DateTime::from_millis(*ms))),
            Bson::Double(ms) => Ok(Bson::DateTime(DateTime::from_millis(*ms as i64))),
            Bson::DateTime(dt) => Ok(Bson::DateTime(*dt)),
            _ => Err("$date expects a string or milliseconds".into()),
        },
        "$numberLong" => match v {
            Bson::Int64(i) => Ok(Bson::Int64(*i)),
            _ => s().and_then(|s| {
                s.trim().parse::<i64>().map(Bson::Int64).map_err(|_| format!("Invalid $numberLong \"{s}\""))
            }),
        },
        "$numberInt" => s()
            .and_then(|s| s.trim().parse::<i32>().map(Bson::Int32).map_err(|_| format!("Invalid $numberInt \"{s}\""))),
        "$numberDouble" => s().and_then(|s| {
            match s.trim() {
                "Infinity" => Ok(f64::INFINITY),
                "-Infinity" => Ok(f64::NEG_INFINITY),
                "NaN" => Ok(f64::NAN),
                t => t.parse::<f64>().map_err(|_| format!("Invalid $numberDouble \"{s}\"")),
            }
            .map(Bson::Double)
        }),
        "$numberDecimal" => s().and_then(|s| {
            s.trim().parse::<Decimal128>().map(Bson::Decimal128).map_err(|_| format!("Invalid $numberDecimal \"{s}\""))
        }),
        "$uuid" => s()
            .and_then(|s| uuid::Uuid::parse_str(s.trim()).map(uuid_bson).map_err(|_| format!("Invalid $uuid \"{s}\""))),
        "$binary" => match v {
            Bson::Document(b) => {
                let b64 = b.get_str("base64").unwrap_or("");
                let ty = b.get_str("subType").unwrap_or("00");
                binary_from(b64, ty)
            }
            _ => Err("$binary expects { base64, subType }".into()),
        },
        "$timestamp" => match v {
            Bson::Document(t) => Ok(Bson::Timestamp(Timestamp {
                time: t.get("t").and_then(bson_u32).unwrap_or(0),
                increment: t.get("i").and_then(bson_u32).unwrap_or(0),
            })),
            _ => Err("$timestamp expects { t, i }".into()),
        },
        "$regularExpression" => match v {
            Bson::Document(r) => Ok(Bson::RegularExpression(regex(
                r.get_str("pattern").unwrap_or(""),
                r.get_str("options").unwrap_or(""),
            ))),
            _ => Err("$regularExpression expects { pattern, options }".into()),
        },
        "$minKey" => Ok(Bson::MinKey),
        "$maxKey" => Ok(Bson::MaxKey),
        "$undefined" => Ok(Bson::Undefined),
        "$symbol" => s().map(|s| Bson::Symbol(s.to_string())),
        "$code" => s().map(|s| Bson::JavaScriptCode(s.to_string())),
        _ => return None,
    })
}

fn binary_from(b64: &str, subtype_hex: &str) -> Result<Bson, String> {
    use base64::Engine;
    let bytes =
        base64::engine::general_purpose::STANDARD.decode(b64.trim()).map_err(|_| "Invalid base64".to_string())?;
    let sub =
        u8::from_str_radix(subtype_hex.trim(), 16).map_err(|_| format!("Invalid binary subtype \"{subtype_hex}\""))?;
    Ok(Bson::Binary(Binary { subtype: BinarySubtype::from(sub), bytes }))
}

// ---------------------------------------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------------------------------------

/// Days since 1970-01-01 of a proleptic Gregorian date (month 1–12; out-of-range months and days roll over).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let (y, m) = {
        let m0 = m - 1;
        (y + m0.div_euclid(12), m0.rem_euclid(12) + 1)
    };
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `(year, month, day)` of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Parses ISO-8601 (`2024-01-31`, `2024-01-31T12:00`, `2024-01-31 12:00:00.5+02:00`, `…Z`) to Unix
/// milliseconds. A missing offset means UTC.
pub fn parse_iso_date(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let t = s.get(from..from + len)?;
        if t.bytes().all(|c| c.is_ascii_digit()) { t.parse().ok() } else { None }
    };
    let y = num(0, 4)?;
    if b.get(4) != Some(&b'-') {
        return None;
    }
    let m = num(5, 2)?;
    if b.get(7) != Some(&b'-') {
        return None;
    }
    let d = num(8, 2)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut ms = days_from_civil(y, m, d) * 86_400_000;
    let mut i = 10;
    if i == b.len() {
        return Some(ms);
    }
    if !matches!(b[i], b'T' | b't' | b' ') {
        return None;
    }
    i += 1;
    let h = num(i, 2)?;
    if b.get(i + 2) != Some(&b':') {
        return None;
    }
    let mi = num(i + 3, 2)?;
    i += 5;
    let mut sec = 0;
    let mut frac_ms = 0;
    if b.get(i) == Some(&b':') {
        sec = num(i + 1, 2)?;
        i += 3;
        if matches!(b.get(i), Some(b'.' | b',')) {
            i += 1;
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == start {
                return None;
            }
            let digits = &s[start..i];
            let mut v: i64 = digits.get(..3.min(digits.len()))?.parse().ok()?;
            for _ in digits.len()..3 {
                v *= 10;
            }
            frac_ms = v;
        }
    }
    if h > 24 || mi > 59 || sec > 60 {
        return None;
    }
    ms += h * 3_600_000 + mi * 60_000 + sec * 1000 + frac_ms;
    match b.get(i) {
        None => Some(ms),
        Some(b'Z' | b'z') if i + 1 == b.len() => Some(ms),
        Some(&sign @ (b'+' | b'-')) => {
            let oh = num(i + 1, 2)?;
            let rest = &s[i + 3..];
            let om = match rest.len() {
                0 => 0,
                2 => rest.parse::<i64>().ok()?,
                3 if rest.starts_with(':') => rest[1..].parse::<i64>().ok()?,
                _ => return None,
            };
            let off = (oh * 60 + om) * 60_000;
            Some(if sign == b'+' { ms - off } else { ms + off })
        }
        _ => None,
    }
}

/// Formats Unix milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ` (years 0–9999), into `out`.
pub fn format_iso_date(ms: i64, out: &mut String) -> bool {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    if !(0..=9999).contains(&y) {
        return false;
    }
    let (h, mi, s, milli) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000);
    let mut buf = [0u8; 24];
    let w = |buf: &mut [u8], at: usize, v: i64, n: usize| {
        let mut v = v;
        for k in (0..n).rev() {
            buf[at + k] = b'0' + (v % 10) as u8;
            v /= 10;
        }
    };
    w(&mut buf, 0, y, 4);
    buf[4] = b'-';
    w(&mut buf, 5, m as i64, 2);
    buf[7] = b'-';
    w(&mut buf, 8, d as i64, 2);
    buf[10] = b'T';
    w(&mut buf, 11, h, 2);
    buf[13] = b':';
    w(&mut buf, 14, mi, 2);
    buf[16] = b':';
    w(&mut buf, 17, s, 2);
    buf[19] = b'.';
    w(&mut buf, 20, milli, 3);
    buf[23] = b'Z';
    out.push_str(std::str::from_utf8(&buf).unwrap_or(""));
    true
}

#[cfg(test)]
mod tests {
    use mongodb::bson::doc;

    use super::*;

    fn v(s: &str) -> Bson {
        parse_value(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn relaxed_objects() {
        assert_eq!(
            v("{a: 1, 'b': \"two\", c: [true, null,], }"),
            Bson::Document(doc! {"a": 1, "b": "two", "c": [true, Bson::Null]})
        );
        assert_eq!(v("{$gt: 5}"), Bson::Document(doc! {"$gt": 5}));
        assert_eq!(v("{ 'a.b': -1.5 }"), Bson::Document(doc! {"a.b": -1.5}));
        assert_eq!(v("/* c */ { // x\n a: 1 }"), Bson::Document(doc! {"a": 1}));
        assert_eq!(v("{n: 3000000000}"), Bson::Document(doc! {"n": 3_000_000_000i64}));
        assert_eq!(v("{n: -2147483648}"), Bson::Document(doc! {"n": i32::MIN}));
        assert_eq!(v("{n: 1e3}"), Bson::Document(doc! {"n": 1000.0}));
        assert_eq!(v("{n: 0x1F}"), Bson::Document(doc! {"n": 31}));
        assert_eq!(v("{s: 'it\\'s \\u00e9\\n'}"), Bson::Document(doc! {"s": "it's é\n"}));
    }

    #[test]
    fn constructors() {
        let oid = "65a1b2c3d4e5f60718293a4b";
        assert_eq!(v(&format!("ObjectId('{oid}')")), Bson::ObjectId(ObjectId::parse_str(oid).unwrap()));
        assert_eq!(
            v(&format!("{{_id: {{\"$oid\": \"{oid}\"}}}}")),
            Bson::Document(doc! {"_id": ObjectId::parse_str(oid).unwrap()})
        );
        assert_eq!(v("ISODate('2024-01-31T12:00:00Z')"), Bson::DateTime(DateTime::from_millis(1_706_702_400_000)));
        assert_eq!(v("new Date('2024-01-31')"), Bson::DateTime(DateTime::from_millis(1_706_659_200_000)));
        assert_eq!(v("new Date(0)"), Bson::DateTime(DateTime::from_millis(0)));
        assert_eq!(v("new Date(2024, 0, 31)"), Bson::DateTime(DateTime::from_millis(1_706_659_200_000)));
        assert_eq!(
            v("{\"$date\": \"2024-01-31T14:00:00+02:00\"}"),
            Bson::DateTime(DateTime::from_millis(1_706_702_400_000))
        );
        assert_eq!(v("NumberLong('42')"), Bson::Int64(42));
        assert_eq!(v("NumberLong(42)"), Bson::Int64(42));
        assert_eq!(v("NumberInt(7)"), Bson::Int32(7));
        assert_eq!(v("NumberDecimal('1.10')").to_string(), "1.10");
        assert!(
            matches!(v("UUID('3b241101-e2bb-4255-8caf-4136c566a962')"), Bson::Binary(b) if b.subtype == BinarySubtype::Uuid)
        );
        assert_eq!(v("/ab+c/i"), Bson::RegularExpression(regex("ab+c", "i")));
        assert_eq!(v("{a: /x[/]y/}"), Bson::Document(doc! {"a": regex("x[/]y", "")}));
        assert_eq!(v("Timestamp(5, 2)"), Bson::Timestamp(Timestamp { time: 5, increment: 2 }));
        assert_eq!(v("{\"$numberLong\": \"9\"}"), Bson::Int64(9));
        assert_eq!(v("MinKey"), Bson::MinKey);
    }

    #[test]
    fn errors_have_positions() {
        let e = parse_value("{a: 1,, }").unwrap_err();
        assert_eq!(e.pos, 6);
        let e = parse_value("{a: ObjectId('zz')}").unwrap_err();
        assert!(e.message.contains("Invalid ObjectId"));
        assert_eq!(e.pos, 13);
        let e = parse_value("{a: foo}").unwrap_err();
        assert!(e.message.contains("Unknown name 'foo'"));
        let e = parse_value("{a: 'x}").unwrap_err();
        assert!(e.message.contains("Unterminated string"));
        let e = parse_value("{a: x => 1}").unwrap_err();
        assert!(e.message.contains("functions"));
        let db = parse_value("{\n  a: 1,\n  b: ?\n}").unwrap_err().into_db("{\n  a: 1,\n  b: ?\n}");
        assert!(db.message.contains("line 3, column 6"), "{}", db.message);
        assert_eq!(db.position, Some(16));
    }

    #[test]
    fn statements() {
        assert_eq!(parse_statement("show dbs").unwrap(), Statement::Show("dbs".into(), 5));
        assert_eq!(parse_statement("use my-db;").unwrap(), Statement::Use("my-db".into(), 4));
        let Statement::Expr(e) = parse_statement("db.users.find({a: 1})\n  .sort({b: -1})\n  .limit(5);").unwrap()
        else {
            panic!()
        };
        assert!(matches!(e, Expr::Call(..)));
        assert!(parse_statement("db.users.find({}) db.x.find()").is_err());
        assert!(parse_statement("db['my coll'].find()").is_ok());
        assert!(parse_statement("var x = 1").is_err());
        // `show` as a collection name is still an expression.
        assert!(matches!(parse_statement("db.show.find()").unwrap(), Statement::Expr(_)));
    }

    #[test]
    fn dates_round_trip() {
        for ms in [0i64, 1_706_702_400_123, -86_400_000, 253_402_300_799_999] {
            let mut s = String::new();
            assert!(format_iso_date(ms, &mut s));
            assert_eq!(parse_iso_date(&s), Some(ms), "{s}");
        }
        assert_eq!(parse_iso_date("2024-02-30"), Some(days_from_civil(2024, 3, 1) * 86_400_000));
        assert_eq!(parse_iso_date("2024-01-31T12:00"), Some(1_706_702_400_000));
        assert_eq!(parse_iso_date("nope"), None);
        assert_eq!(parse_iso_date("2024-01-31T12:00:00Zx"), None);
    }
}
