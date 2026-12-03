//! Completion that follows the shape of the statement (a port of the original app's `sql-complete.ts`):
//! table names after FROM and JOIN, column names after SELECT, WHERE and the like (from the tables the
//! statement names, aliases resolved), `alias.` and `table.` complete that table's columns, `schema.` its
//! tables, and keywords only where one can follow. MongoDB and Redis get simpler rules of their own.

use std::collections::HashSet;
use std::ops::Range;

use sag_core::dialect::{MONGO_WORDS, REDIS_COMMANDS};
use sag_core::{Dialect, TableRef};

use crate::lexer::{LexState, Lexer, TokenKind};

/// Where the editor gets schema names from. Called on the UI thread while the popup is open, so answer
/// from memory; `columns` returns `None` for a table whose columns are not loaded yet, and the editor
/// then calls `request_columns` (once per table per popup) and keeps asking on later frames: load them
/// in the background and request a repaint.
pub trait CompletionSource {
    /// Schema (or database) names.
    fn schemas(&self) -> Vec<String>;
    /// `None`: every table and view to offer after FROM, labelled as it should be written: bare for
    /// the default schema, `schema.table` for others (MongoDB: collections; Redis: keys).
    /// `Some(schema)`: the tables of that schema, labelled bare.
    fn tables(&self, schema: Option<&str>) -> Vec<CompletionItem>;
    /// A table's columns, or `None` when they are not loaded yet. `table.schema` is `None` for a table
    /// written without a schema (the default schema). Answer `Some(vec![])` for a table that turned out
    /// not to exist, so it is not requested again.
    fn columns(&self, table: &TableRef) -> Option<Vec<CompletionItem>>;
    /// Start loading a table's columns; repaint when they are in.
    fn request_columns(&self, table: &TableRef);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionKind {
    Keyword,
    Schema,
    Table,
    View,
    Column,
    Function,
    Snippet,
}

/// One suggestion: what is shown and inserted (`label`, quoted as the dialect needs), and an optional
/// note shown beside it (a column's type, a table's schema).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
}

impl CompletionItem {
    pub fn new(label: impl Into<String>, kind: CompletionKind) -> Self {
        CompletionItem { label: label.into(), kind, detail: None }
    }
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
    pub fn table(label: impl Into<String>) -> Self {
        Self::new(label, CompletionKind::Table)
    }
    pub fn view(label: impl Into<String>) -> Self {
        Self::new(label, CompletionKind::View)
    }
    pub fn column(label: impl Into<String>) -> Self {
        Self::new(label, CompletionKind::Column)
    }
}

/// A suggestion ready to show: the item and the text accepting it inserts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Candidate {
    pub item: CompletionItem,
    pub insert: String,
    boost: i32,
}

/// What to offer at a position.
#[derive(Debug, Default)]
pub(crate) struct Completions {
    /// Byte offset where the word being completed starts; accepting replaces `from..cursor`.
    pub from: usize,
    pub items: Vec<Candidate>,
    /// Columns for an `alias.` are being loaded.
    pub loading: bool,
    /// Tables whose columns are needed but not loaded.
    pub requests: Vec<TableRef>,
}

pub(crate) const MAX_ITEMS: usize = 50;

// --- Keywords ------------------------------------------------------------------------------------------

/// What can start a statement.
const STATEMENT_KEYWORDS: &[&str] = &[
    "SELECT",
    "INSERT INTO",
    "UPDATE",
    "DELETE FROM",
    "WITH",
    "CREATE TABLE",
    "CREATE INDEX",
    "CREATE VIEW",
    "ALTER TABLE",
    "DROP TABLE",
    "DROP INDEX",
    "DROP VIEW",
    "EXPLAIN",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "VALUES",
];
/// What can follow a finished name, value or clause.
const CLAUSE_KEYWORDS: &[&str] = &[
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS NULL",
    "IS NOT NULL",
    "LIKE",
    "BETWEEN",
    "EXISTS",
    "NOT EXISTS",
    "AS",
    "ON",
    "USING",
    "JOIN",
    "INNER JOIN",
    "LEFT JOIN",
    "RIGHT JOIN",
    "FULL JOIN",
    "CROSS JOIN",
    "OUTER JOIN",
    "ORDER BY",
    "GROUP BY",
    "PARTITION BY",
    "BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "ASC",
    "DESC",
    "UNION",
    "UNION ALL",
    "EXCEPT",
    "INTERSECT",
    "DISTINCT",
    "SET",
    "VALUES",
    "RETURNING",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "OVER",
    "NULL",
    "TRUE",
    "FALSE",
    "DEFAULT",
    "INTO",
    "TABLE",
    "INDEX",
    "VIEW",
    "KEY",
    "IF EXISTS",
    "IF NOT EXISTS",
    "PRIMARY KEY",
    "NOT NULL",
    "UNIQUE",
    "REFERENCES",
];

/// The keywords most likely to come next in a clause, offered first.
fn likely_after(clause: Option<&str>) -> &'static [&'static str] {
    match clause {
        Some("select") => &["FROM", "AS", "DISTINCT", "CASE"],
        Some("from" | "join" | "update" | "into" | "using") => {
            &["WHERE", "JOIN", "LEFT JOIN", "INNER JOIN", "ON", "AS", "GROUP BY", "ORDER BY", "LIMIT", "SET", "VALUES"]
        }
        Some("where" | "on" | "having" | "when") => {
            &["AND", "OR", "NOT", "IN", "IS NULL", "IS NOT NULL", "LIKE", "BETWEEN", "GROUP BY", "ORDER BY", "LIMIT"]
        }
        Some("by") => &["ASC", "DESC", "LIMIT", "HAVING", "ORDER BY"],
        Some("set") => &["WHERE", "FROM", "RETURNING"],
        Some("limit" | "offset") => &["OFFSET"],
        _ => &[],
    }
}

fn dialect_keywords(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Postgres => &["ILIKE", "NULLS FIRST", "NULLS LAST", "FOR UPDATE", "TRUNCATE TABLE", "ON CONFLICT"],
        Dialect::Sqlite => &["GLOB", "PRAGMA", "REPLACE INTO", "WITHOUT ROWID"],
        Dialect::MySql => &["REPLACE INTO", "ON DUPLICATE KEY UPDATE", "SHOW TABLES", "DESCRIBE"],
        Dialect::TSql => &["TOP", "OUTPUT", "WITH (NOLOCK)"],
        Dialect::DuckDb => &["ILIKE", "QUALIFY", "DESCRIBE", "SUMMARIZE"],
        Dialect::ClickHouse => &["FINAL", "PREWHERE", "SETTINGS", "FORMAT"],
        Dialect::Snowflake => &["ILIKE", "QUALIFY", "SHOW TABLES"],
        _ => &[],
    }
}

/// Offered among columns once a couple of letters are typed.
const FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "CAST",
    "ROUND",
    "ABS",
    "LOWER",
    "UPPER",
    "LENGTH",
    "SUBSTR",
    "TRIM",
    "NULLIF",
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
];

// --- Reading the statement ----------------------------------------------------------------------------

/// Words that can follow a table reference and are therefore never aliases.
const NOT_ALIAS: &[&str] = &[
    "where",
    "on",
    "join",
    "left",
    "right",
    "inner",
    "outer",
    "cross",
    "full",
    "natural",
    "using",
    "group",
    "order",
    "limit",
    "offset",
    "set",
    "values",
    "select",
    "having",
    "union",
    "except",
    "intersect",
    "window",
    "with",
    "as",
    "returning",
    "into",
    "from",
    "and",
    "or",
    "not",
    "in",
    "is",
    "null",
    "asc",
    "desc",
    "fetch",
    "for",
    "update",
    "share",
    "nowait",
    "lateral",
    "tablesample",
];
const CLAUSE_WORDS: &[&str] = &[
    "select",
    "from",
    "where",
    "join",
    "on",
    "set",
    "by",
    "having",
    "into",
    "update",
    "values",
    "using",
    "returning",
    "limit",
    "offset",
    "when",
    "then",
    "else",
    "case",
];
const TABLE_INTRO: &[&str] = &["from", "join", "into", "update", "table"];
const COLUMN_INTRO: &[&str] = &[
    "select",
    "distinct",
    "where",
    "and",
    "or",
    "not",
    "on",
    "by",
    "having",
    "set",
    "when",
    "then",
    "else",
    "case",
    "returning",
    "like",
    "ilike",
    "glob",
    "between",
    "=",
    "<>",
    "!=",
    "<",
    ">",
    "<=",
    ">=",
    "+",
    "-",
    "/",
    "||",
    "any",
    "some",
    "filter",
];
const NOTHING_AFTER: &[&str] = &[
    "as",
    "limit",
    "offset",
    "fetch",
    "with",
    "recursive",
    "in",
    "exists",
    "using",
    "values",
    "over",
    "window",
    "::",
    "transaction",
];

/// A token of the statement, for reading its shape.
#[derive(Debug, Clone)]
struct STok {
    /// Lower-cased text (strings become `''`).
    lower: String,
    /// The original text.
    raw: String,
    kind: TokenKind,
}

fn tokens_of(text: &str, dialect: Dialect) -> (Vec<STok>, LexState) {
    let lexer = Lexer::new(dialect);
    let mut state = LexState::Normal;
    let mut out = Vec::new();
    let mut toks = Vec::new();
    for line in text.split('\n') {
        toks.clear();
        let was_open = state.is_open();
        lexer.lex_line(line, &mut state, &mut toks);
        for (k, t) in toks.iter().enumerate() {
            let raw = &line[t.start as usize..t.end as usize];
            match t.kind {
                TokenKind::Comment => {}
                // The rest of a string begun on an earlier line.
                TokenKind::String if k == 0 && was_open => {}
                TokenKind::String => out.push(STok { lower: "''".into(), raw: raw.into(), kind: t.kind }),
                _ => out.push(STok { lower: raw.to_lowercase(), raw: raw.into(), kind: t.kind }),
            }
        }
    }
    (out, state)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Statement,
    Tables,
    Columns,
    Keywords,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Situation {
    pub mode: Mode,
    /// A subquery could start here too, so statement keywords are offered as well.
    pub also_statements: bool,
    /// The clause the cursor is in, e.g. "from" or "where".
    pub clause: Option<String>,
    /// Inside parentheses opened within the clause.
    pub in_parens: bool,
    /// The only words that fit here, e.g. NULL after IS NOT.
    pub only: Option<&'static [&'static str]>,
}

/// What the word at the cursor could be, judged from the tokens before it within the statement.
fn situation(toks: &[STok]) -> Situation {
    let lower = |i: usize| toks.get(i).map(|t| t.lower.as_str());
    let last = toks.len().checked_sub(1).and_then(lower);
    let prev = toks.len().checked_sub(2).and_then(lower);
    let mut depth = 0;
    let mut clause: Option<String> = None;
    let mut in_parens = false;
    for t in toks.iter().rev() {
        let t = t.lower.as_str();
        if t == ")" {
            depth += 1;
            continue;
        }
        if t == "(" {
            if depth == 0 {
                in_parens = true;
            } else {
                depth -= 1;
            }
            continue;
        }
        if depth > 0 {
            continue;
        }
        if t == ";" {
            break;
        }
        if CLAUSE_WORDS.contains(&t) {
            clause = Some(t.to_string());
            break;
        }
    }
    let sit =
        |mode, also_statements, only| Situation { mode, also_statements, clause: clause.clone(), in_parens, only };
    let Some(last) = last else { return sit(Mode::Statement, false, None) };
    if last == ";" {
        return sit(Mode::Statement, false, None);
    }
    // After IS and IS NOT only a null or boolean test can follow.
    if last == "is" {
        return sit(Mode::Keywords, false, Some(&["NULL", "NOT NULL", "TRUE", "FALSE", "DISTINCT FROM"]));
    }
    if last == "not" && prev == Some("is") {
        return sit(Mode::Keywords, false, Some(&["NULL", "TRUE", "FALSE", "DISTINCT FROM"]));
    }
    if last == "all" {
        return if matches!(prev, Some("union" | "except" | "intersect")) {
            sit(Mode::Statement, false, None)
        } else {
            sit(Mode::Columns, false, None)
        };
    }
    if matches!(last, "union" | "except" | "intersect" | "explain") {
        return sit(Mode::Statement, false, None);
    }
    if TABLE_INTRO.contains(&last) {
        return sit(Mode::Tables, false, None);
    }
    if last == "," {
        let c = clause.as_deref();
        if !in_parens && matches!(c, Some("from" | "update")) {
            return sit(Mode::Tables, false, None);
        }
        if c == Some("values") {
            return sit(Mode::None, false, None);
        }
        return sit(Mode::Columns, false, None);
    }
    if last == "(" {
        return match clause.as_deref() {
            Some("values") => sit(Mode::None, false, None),
            Some("into") => sit(Mode::Columns, false, None),
            _ => sit(Mode::Columns, true, None),
        };
    }
    if last == "*" {
        let after_value = prev.is_some_and(|p| {
            let c = p.chars().next().unwrap_or(' ');
            (c.is_alphanumeric() || c == '_' || c == '$' || c == '"' || c == ')')
                && !matches!(p, "select" | "distinct" | ",")
        });
        return if after_value { sit(Mode::Columns, false, None) } else { sit(Mode::Keywords, false, None) };
    }
    if COLUMN_INTRO.contains(&last) {
        return sit(Mode::Columns, false, None);
    }
    if NOTHING_AFTER.contains(&last) {
        return sit(Mode::None, false, None);
    }
    sit(Mode::Keywords, false, None)
}

/// A table the statement names, with the alias it goes by.
#[derive(Debug, Clone, PartialEq)]
struct Ref {
    alias: String,
    table: TableRef,
}

fn unquote(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2 && matches!((b[0], b[b.len() - 1]), (b'"', b'"') | (b'`', b'`') | (b'[', b']')) {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn is_name(t: &STok) -> bool {
    matches!(t.kind, TokenKind::Identifier | TokenKind::QuotedIdentifier | TokenKind::Keyword | TokenKind::Function)
}

/// The tables in the source's list, for resolving names.
struct Catalog<'a> {
    src: &'a dyn CompletionSource,
    tables: Vec<CompletionItem>,
}

impl Catalog<'_> {
    /// Finds `name` or `schema.name`, case-insensitively, preferring bare (default-schema) labels.
    fn find(&self, schema: Option<&str>, name: &str) -> Option<TableRef> {
        let name_l = name.to_lowercase();
        let is_table = |i: &CompletionItem| matches!(i.kind, CompletionKind::Table | CompletionKind::View);
        match schema {
            Some(s) => {
                let s_l = s.to_lowercase();
                let want = format!("{s_l}.{name_l}");
                if let Some(i) = self.tables.iter().find(|i| is_table(i) && i.label.to_lowercase() == want) {
                    return Some(split_label(&i.label));
                }
                self.src
                    .tables(Some(s))
                    .into_iter()
                    .find(|i| i.label.to_lowercase() == name_l)
                    .map(|i| TableRef::new(Some(s), i.label))
            }
            None => {
                let bare = self.tables.iter().find(|i| is_table(i) && i.label.to_lowercase() == name_l);
                if let Some(i) = bare {
                    return Some(split_label(&i.label));
                }
                self.tables
                    .iter()
                    .find(|i| is_table(i) && i.label.to_lowercase().rsplit('.').next() == Some(name_l.as_str()))
                    .map(|i| split_label(&i.label))
            }
        }
    }
}

/// `schema.table` labels become qualified references; bare ones have no schema.
fn split_label(label: &str) -> TableRef {
    match label.split_once('.') {
        Some((s, n)) => TableRef::new(Some(s), n),
        None => TableRef::bare(label),
    }
}

/// Tables named in FROM, JOIN, UPDATE and INTO clauses, with their aliases.
fn referenced_tables(toks: &[STok], cat: &Catalog) -> Vec<Ref> {
    let mut out: Vec<Ref> = Vec::new();
    let mut clause = "";
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i].lower.as_str();
        if CLAUSE_WORDS.contains(&t) {
            clause = CLAUSE_WORDS[CLAUSE_WORDS.iter().position(|w| *w == t).unwrap()];
        }
        let intro = matches!(t, "from" | "join" | "update" | "into" | "table") || (t == "," && clause == "from");
        if !intro {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let Some(first) = toks.get(j).filter(|t| is_name(t)) else {
            i += 1;
            continue;
        };
        let mut schema = None;
        let mut name = unquote(&first.raw).to_string();
        if toks.get(j + 1).is_some_and(|t| t.lower == ".") && toks.get(j + 2).is_some_and(is_name) {
            schema = Some(name);
            name = unquote(&toks[j + 2].raw).to_string();
            j += 2;
        }
        let mut alias = None;
        let mut k = j + 1;
        if toks.get(k).is_some_and(|t| t.lower == "as") {
            k += 1;
        }
        if let Some(a) = toks.get(k).filter(|t| {
            matches!(t.kind, TokenKind::Identifier | TokenKind::QuotedIdentifier | TokenKind::Keyword)
                && !NOT_ALIAS.contains(&t.lower.as_str())
        }) {
            alias = Some(unquote(&a.raw).to_string());
        }
        if let Some(table) = cat.find(schema.as_deref(), &name) {
            let alias = alias.unwrap_or_else(|| table.name.clone());
            if !out.iter().any(|r| r.table == table && r.alias == alias) {
                out.push(Ref { alias, table });
            }
        }
        i = j + 1;
    }
    out
}

fn by_alias<'r>(refs: &'r [Ref], name: &str) -> Option<&'r TableRef> {
    let l = name.to_lowercase();
    refs.iter()
        .find(|r| r.alias.to_lowercase() == l)
        .or_else(|| refs.iter().find(|r| r.table.name.to_lowercase() == l))
        .map(|r| &r.table)
}

// --- Matching and ranking -----------------------------------------------------------------------------

/// How well `label` matches what was typed: 0 is best, `None` is no match. Exact-case prefix, then any
/// prefix (also of the part after a schema), then the start of a word inside it (`id` in `user_id`,
/// `Id` in `userId`, initials), then a substring, then the letters in order.
pub(crate) fn match_tier(label: &str, typed: &str) -> Option<u8> {
    if typed.is_empty() {
        return Some(0);
    }
    if label.starts_with(typed) {
        return Some(0);
    }
    let l = label.to_lowercase();
    let t = typed.to_lowercase();
    if l.starts_with(&t) {
        return Some(1);
    }
    if let Some(p) = l.rfind('.')
        && l[p + 1..].starts_with(&t)
    {
        return Some(1);
    }
    let starts = word_starts(label);
    if starts.iter().any(|&i| l.get(i..).is_some_and(|s| s.starts_with(&t))) {
        return Some(2);
    }
    let initials: String = starts.iter().filter_map(|&i| l[i..].chars().next()).collect();
    if t.chars().count() >= 2 && initials.starts_with(&t) {
        return Some(2);
    }
    if l.contains(&t) {
        return Some(3);
    }
    if t.chars().count() >= 3 && is_subsequence(&t, &l) {
        return Some(4);
    }
    None
}

/// Byte offsets where words start inside an identifier: after `_`, `.`, ` ` or `$`, and at lower→upper
/// case changes.
fn word_starts(s: &str) -> Vec<usize> {
    let mut out = vec![0];
    let mut prev: Option<char> = None;
    for (i, c) in s.char_indices() {
        if let Some(p) = prev
            && i > 0
            && ((matches!(p, '_' | '.' | ' ' | '$') && c.is_alphanumeric()) || (p.is_lowercase() && c.is_uppercase()))
        {
            out.push(i);
        }
        prev = Some(c);
    }
    out
}

fn is_subsequence(needle: &str, hay: &str) -> bool {
    let mut it = hay.chars();
    needle.chars().all(|c| it.any(|h| h == c))
}

/// Filters by `typed`, ranks and caps the list.
fn rank(items: Vec<Candidate>, typed: &str, keep_order: bool) -> Vec<Candidate> {
    let mut seen = HashSet::new();
    let mut scored: Vec<(u8, usize, Candidate)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let tier = match_tier(&c.item.label, typed)?;
            seen.insert((c.item.label.to_lowercase(), c.item.kind)).then_some((tier, i, c))
        })
        .collect();
    if keep_order {
        scored.sort_by_key(|(tier, i, _)| (*tier, *i));
    } else {
        scored.sort_by(|(ta, _, a), (tb, _, b)| {
            (ta, -a.boost, a.item.label.to_lowercase()).cmp(&(tb, -b.boost, b.item.label.to_lowercase()))
        });
    }
    scored.into_iter().take(MAX_ITEMS).map(|(_, _, c)| c).collect()
}

// --- The completion source ----------------------------------------------------------------------------

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Start of the word that ends at `cursor`.
fn word_start(text: &str, cursor: usize, redis: bool) -> usize {
    let mut from = cursor;
    for (i, c) in text[..cursor].char_indices().rev() {
        let ok = if redis { !c.is_whitespace() && c != '"' && c != '\'' } else { is_word_char(c) };
        if !ok {
            break;
        }
        from = i;
    }
    from
}

fn keyword(word: &str, boost: i32) -> Candidate {
    Candidate { item: CompletionItem::new(word, CompletionKind::Keyword), insert: word.to_string(), boost }
}

/// The text inserted for an item.
fn insert_text(item: &CompletionItem, dialect: Dialect) -> String {
    match (item.kind, dialect) {
        (_, Dialect::Mongo | Dialect::Redis) => item.label.clone(),
        (CompletionKind::Column | CompletionKind::Schema, _) => dialect.ident(&item.label),
        (CompletionKind::Table | CompletionKind::View, _) => {
            if item.label.contains('.') {
                dialect.qualified(&split_label(&item.label))
            } else {
                dialect.ident(&item.label)
            }
        }
        _ => item.label.clone(),
    }
}

fn candidates(items: Vec<CompletionItem>, dialect: Dialect, boost: i32) -> impl Iterator<Item = Candidate> {
    items.into_iter().map(move |item| Candidate { insert: insert_text(&item, dialect), item, boost })
}

/// The statement around `from` within `block`: its start, and its end (at least `from`).
fn statement_bounds(text: &str, block: &Range<usize>, from: usize, dialect: Dialect) -> Range<usize> {
    let block_text = &text[block.clone()];
    let rel = from - block.start;
    let stmts = sag_core::split::split(block_text, dialect);
    match stmts.iter().rev().find(|s| s.range.start <= rel) {
        Some(s) if !block_text[s.range.end.min(rel)..rel].contains(';') => {
            block.start + s.range.start..block.start + s.range.end.max(rel)
        }
        _ => from..from,
    }
}

/// What to offer at byte `cursor`. `block` is the run block around it (blank-line delimited), `explicit`
/// when asked for with Ctrl+Space.
pub(crate) fn complete(
    text: &str,
    cursor: usize,
    block: Option<Range<usize>>,
    dialect: Dialect,
    src: Option<&dyn CompletionSource>,
    explicit: bool,
) -> Option<Completions> {
    match dialect {
        Dialect::Redis => return complete_redis(text, cursor, src),
        Dialect::Mongo => return complete_mongo(text, cursor, block, src),
        _ => {}
    }
    let from = word_start(text, cursor, false);
    let typed = &text[from..cursor];
    let block = block.filter(|b| b.start <= from && from <= b.end).unwrap_or(0..text.len());
    let stmt = statement_bounds(text, &block, from, dialect);
    let head = &text[stmt.start..from];
    let (head_toks, state) = tokens_of(head, dialect);
    if state.is_open() || ends_in_line_comment(head, dialect) {
        return None;
    }
    let mut out = Completions { from, ..Default::default() };
    let empty = NoSource;
    let src: &dyn CompletionSource = src.unwrap_or(&empty);
    let cat = Catalog { src, tables: src.tables(None) };
    let (stmt_toks, _) = tokens_of(&text[stmt.clone()], dialect);
    let refs = referenced_tables(&stmt_toks, &cat);

    // "orders." or "o.": columns of that table or alias; "analytics.": tables of that schema.
    if head.ends_with('.') && head_toks.len() >= 2 && is_name(&head_toks[head_toks.len() - 2]) {
        let q = unquote(&head_toks[head_toks.len() - 2].raw).to_string();
        let table = by_alias(&refs, &q).cloned().or_else(|| cat.find(None, &q));
        if let Some(table) = table {
            match src.columns(&table) {
                Some(cols) => out.items = rank(candidates(cols, dialect, 2).collect(), typed, false),
                None => {
                    out.loading = true;
                    out.requests.push(table);
                }
            }
            return Some(out);
        }
        let tables = src.tables(Some(&q));
        if tables.is_empty() {
            return None;
        }
        out.items = rank(candidates(tables, dialect, 0).collect(), typed, false);
        return Some(out);
    }

    let sit = situation(&head_toks);
    let mut items: Vec<Candidate> = Vec::new();
    match sit.mode {
        Mode::None => return None,
        Mode::Tables => {
            items.extend(candidates(cat.tables.clone(), dialect, 0));
            items.extend(candidates(
                src.schemas().into_iter().map(|s| CompletionItem::new(s, CompletionKind::Schema)).collect(),
                dialect,
                -1,
            ));
        }
        Mode::Columns => {
            // Inside an INSERT's column list only that table's columns apply; elsewhere every referenced
            // table's.
            let scope: &[Ref] = if sit.clause.as_deref() == Some("into") && sit.in_parens {
                &refs[refs.len().saturating_sub(1)..]
            } else {
                &refs
            };
            for r in scope {
                match src.columns(&r.table) {
                    Some(cols) => {
                        for mut c in cols {
                            if scope.len() > 1 && c.detail.is_none() {
                                c.detail = Some(r.alias.clone());
                            }
                            items.push(Candidate { insert: insert_text(&c, dialect), item: c, boost: 3 });
                        }
                    }
                    None => out.requests.push(r.table.clone()),
                }
            }
            // Aliases, so `u.` can be typed from a suggestion.
            for r in &refs {
                if refs.len() > 1 || r.alias.to_lowercase() != r.table.name.to_lowercase() {
                    let item = CompletionItem::new(&r.alias, CompletionKind::Table).with_detail(r.table.display());
                    items.push(Candidate { insert: r.alias.clone(), item, boost: 1 });
                }
            }
            if typed.chars().count() >= 2 {
                items.extend(FUNCTIONS.iter().map(|f| Candidate {
                    item: CompletionItem::new(*f, CompletionKind::Function),
                    insert: f.to_string(),
                    boost: -1,
                }));
            }
            if sit.also_statements && !typed.is_empty() {
                items.extend(STATEMENT_KEYWORDS.iter().map(|k| keyword(k, -2)));
            }
        }
        Mode::Statement | Mode::Keywords => {
            // Keywords only while a word is being typed or asked for, except where just a few words fit.
            if typed.is_empty() && !explicit && sit.only.is_none() {
                return None;
            }
            // Keyword lists are in order of likelihood, so keep it within a match tier.
            let words: Vec<Candidate> = match (sit.only, sit.mode) {
                (Some(only), _) => only.iter().map(|k| keyword(k, 0)).collect(),
                (None, Mode::Statement) => STATEMENT_KEYWORDS.iter().map(|k| keyword(k, 0)).collect(),
                _ => likely_after(sit.clause.as_deref())
                    .iter()
                    .chain(CLAUSE_KEYWORDS)
                    .chain(dialect_keywords(dialect))
                    .map(|k| keyword(k, 0))
                    .collect(),
            };
            out.items = rank(words, typed, true);
            return Some(out);
        }
    }
    out.items = rank(items, typed, false);
    Some(out)
}

fn ends_in_line_comment(head: &str, dialect: Dialect) -> bool {
    let line = &head[head.rfind('\n').map_or(0, |p| p + 1)..];
    let mut toks = Vec::new();
    let mut state = LexState::Normal;
    Lexer::new(dialect).lex_line(line, &mut state, &mut toks);
    toks.last().is_some_and(|t| t.kind == TokenKind::Comment && t.end as usize == line.len())
}

fn complete_mongo(
    text: &str,
    cursor: usize,
    block: Option<Range<usize>>,
    src: Option<&dyn CompletionSource>,
) -> Option<Completions> {
    let from = word_start(text, cursor, false);
    let typed = &text[from..cursor];
    let start = block.map_or(0, |b| b.start.min(from));
    let head = &text[start..from];
    let (_, state) = tokens_of(head, Dialect::Mongo);
    if state.is_open() || ends_in_line_comment(head, Dialect::Mongo) {
        return None;
    }
    let mut out = Completions { from, ..Default::default() };
    let before = head.trim_end_matches(' ');
    let collection_method = {
        // `db.name.` → methods.
        let b = before.strip_suffix('.');
        b.and_then(|b| {
            let name_start = b.rfind(|c: char| !is_word_char(c)).map_or(0, |p| p + 1);
            b[..name_start].ends_with("db.").then_some(())
        })
        .is_some()
    };
    let items: Vec<Candidate> = if before.ends_with("db.") && !before.ends_with(".db.") {
        let mut v: Vec<Candidate> = src
            .map(|s| s.tables(None))
            .unwrap_or_default()
            .into_iter()
            .map(|item| {
                let plain =
                    item.label.chars().all(is_word_char) && !item.label.starts_with(|c: char| c.is_ascii_digit());
                let insert = if plain {
                    item.label.clone()
                } else {
                    format!("getCollection({})", sag_core::dialect::json_string(&item.label))
                };
                Candidate { item, insert, boost: 1 }
            })
            .collect();
        v.extend(["getCollection", "runCommand"].iter().map(|w| Candidate {
            item: CompletionItem::new(*w, CompletionKind::Function),
            insert: w.to_string(),
            boost: 0,
        }));
        v
    } else if collection_method {
        MONGO_WORDS
            .iter()
            .filter(|w| {
                !w.starts_with('$')
                    && !matches!(**w, "db" | "use" | "show" | "collections" | "dbs" | "getCollection" | "runCommand")
            })
            .map(|w| Candidate {
                item: CompletionItem::new(*w, CompletionKind::Function),
                insert: w.to_string(),
                boost: 0,
            })
            .collect()
    } else if typed.starts_with('$') {
        MONGO_WORDS.iter().filter(|w| w.starts_with('$')).map(|w| keyword(w, 0)).collect()
    } else if !typed.is_empty() {
        ["db", "use", "show", "collections", "dbs"].iter().map(|w| keyword(w, 0)).collect()
    } else {
        return None;
    };
    out.items = rank(items, typed, false);
    Some(out)
}

fn complete_redis(text: &str, cursor: usize, src: Option<&dyn CompletionSource>) -> Option<Completions> {
    let from = word_start(text, cursor, true);
    let typed = &text[from..cursor];
    let line_start = text[..from].rfind('\n').map_or(0, |p| p + 1);
    let line_head = &text[line_start..from];
    let mut toks = Vec::new();
    let mut state = LexState::Normal;
    Lexer::new(Dialect::Redis).lex_line(line_head, &mut state, &mut toks);
    if state.is_open() || toks.last().is_some_and(|t| t.kind == TokenKind::Comment) {
        return None;
    }
    let mut out = Completions { from, ..Default::default() };
    let items: Vec<Candidate> = if line_head.trim().is_empty() {
        if typed.is_empty() {
            return None;
        }
        REDIS_COMMANDS.iter().map(|c| keyword(c, 0)).collect()
    } else {
        src.map(|s| s.tables(None))
            .unwrap_or_default()
            .into_iter()
            .map(|item| Candidate { insert: sag_core::dialect::redis_quote(&item.label), item, boost: 0 })
            .collect()
    };
    out.items = rank(items, typed, false);
    Some(out)
}

struct NoSource;

impl CompletionSource for NoSource {
    fn schemas(&self) -> Vec<String> {
        Vec::new()
    }
    fn tables(&self, _: Option<&str>) -> Vec<CompletionItem> {
        Vec::new()
    }
    fn columns(&self, _: &TableRef) -> Option<Vec<CompletionItem>> {
        Some(Vec::new())
    }
    fn request_columns(&self, _: &TableRef) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        requested: RefCell<Vec<String>>,
        loaded: bool,
    }

    impl Fake {
        fn new() -> Self {
            Fake { requested: RefCell::new(Vec::new()), loaded: true }
        }
    }

    impl CompletionSource for Fake {
        fn schemas(&self) -> Vec<String> {
            vec!["public".into(), "analytics".into()]
        }
        fn tables(&self, schema: Option<&str>) -> Vec<CompletionItem> {
            match schema {
                None => vec![
                    CompletionItem::table("users"),
                    CompletionItem::table("orders"),
                    CompletionItem::view("active_users"),
                    CompletionItem::table("analytics.events"),
                    CompletionItem::table("Order Items"),
                ],
                Some("analytics") => vec![CompletionItem::table("events"), CompletionItem::table("sessions")],
                Some(_) => vec![],
            }
        }
        fn columns(&self, t: &TableRef) -> Option<Vec<CompletionItem>> {
            if !self.loaded {
                return None;
            }
            let cols: &[&str] = match (t.schema.as_deref(), t.name.as_str()) {
                (None, "users") => &["id", "email", "created_at", "userName"],
                (None, "orders") => &["id", "user_id", "total"],
                (Some("analytics"), "events") => &["id", "kind", "payload"],
                (Some("analytics"), "sessions") => &["id", "started"],
                _ => &[],
            };
            Some(cols.iter().map(|c| CompletionItem::column(*c)).collect())
        }
        fn request_columns(&self, t: &TableRef) {
            self.requested.borrow_mut().push(t.display());
        }
    }

    /// Completes at `|` in `marked`.
    fn at(marked: &str, d: Dialect, src: &Fake, explicit: bool) -> Option<(Vec<String>, Vec<String>)> {
        let cursor = marked.find('|').unwrap();
        let text = marked.replace('|', "");
        let block = sag_core::split::block_at(&text, cursor);
        complete(&text, cursor, block, d, Some(src), explicit).map(|c| {
            let labels = c.items.iter().map(|i| i.item.label.clone()).collect();
            let inserts = c.items.iter().map(|i| i.insert.clone()).collect();
            (labels, inserts)
        })
    }

    fn labels(marked: &str) -> Vec<String> {
        at(marked, Dialect::Postgres, &Fake::new(), false).map(|x| x.0).unwrap_or_default()
    }

    fn toks(s: &str) -> Vec<STok> {
        tokens_of(s, Dialect::Postgres).0
    }

    #[test]
    fn situations() {
        assert_eq!(situation(&toks("")).mode, Mode::Statement);
        assert_eq!(situation(&toks("select 1;")).mode, Mode::Statement);
        assert_eq!(situation(&toks("select a from")).mode, Mode::Tables);
        assert_eq!(situation(&toks("select a from t join")).mode, Mode::Tables);
        assert_eq!(situation(&toks("select a from t,")).mode, Mode::Tables);
        assert_eq!(situation(&toks("select a,")).mode, Mode::Columns);
        assert_eq!(situation(&toks("select")).mode, Mode::Columns);
        assert_eq!(situation(&toks("select a from t where")).mode, Mode::Columns);
        assert_eq!(situation(&toks("select a from t where x =")).mode, Mode::Columns);
        assert_eq!(situation(&toks("select a from t order by")).mode, Mode::Columns);
        assert_eq!(situation(&toks("select a from t group by")).mode, Mode::Columns);
        assert_eq!(situation(&toks("select a from t join u on")).mode, Mode::Columns);
        assert_eq!(situation(&toks("select a from t")).mode, Mode::Keywords);
        assert_eq!(situation(&toks("select a as")).mode, Mode::None);
        assert_eq!(situation(&toks("insert into t values (")).mode, Mode::None);
        let s = situation(&toks("insert into t ("));
        assert_eq!((s.mode, s.clause.as_deref(), s.in_parens), (Mode::Columns, Some("into"), true));
        assert_eq!(situation(&toks("select a from t where x is")).only.unwrap()[0], "NULL");
        assert_eq!(situation(&toks("select a from t where x is not")).only.unwrap()[0], "NULL");
        assert_eq!(situation(&toks("select a from t union")).mode, Mode::Statement);
        assert_eq!(situation(&toks("select count(*")).mode, Mode::Keywords);
        let s = situation(&toks("select * from t where a in ("));
        assert!(s.also_statements);
        assert_eq!(situation(&toks("update t set")).mode, Mode::Columns);
        assert_eq!(situation(&toks("delete from")).mode, Mode::Tables);
    }

    #[test]
    fn tables_after_from_and_join() {
        let l = labels("select * from |");
        assert!(l.contains(&"users".to_string()) && l.contains(&"analytics.events".to_string()));
        assert!(l.contains(&"analytics".to_string()), "schemas offered too: {l:?}");
        // Typed prefix ranks, and matches the part after the schema.
        let l = labels("select * from us|");
        assert_eq!(l[0], "users");
        assert!(l.contains(&"active_users".to_string()));
        let l = labels("select * from ev|");
        assert_eq!(l[0], "analytics.events");
        let l = labels("select * from users u join or|");
        assert_eq!(l[0], "orders");
    }

    #[test]
    fn qualified_and_quoted_inserts() {
        let (labels, inserts) = at("select * from ev|", Dialect::Postgres, &Fake::new(), false).unwrap();
        assert_eq!(labels[0], "analytics.events");
        assert_eq!(inserts[0], "analytics.events");
        let (_, inserts) = at("select * from Order|", Dialect::Postgres, &Fake::new(), false).unwrap();
        assert_eq!(inserts[0], "\"Order Items\"");
        let (_, inserts) = at("select * from Order|", Dialect::MySql, &Fake::new(), false).unwrap();
        assert_eq!(inserts[0], "`Order Items`");
        // Keywords are inserted upper-case.
        let (_, inserts) = at("select * from t wh|", Dialect::Postgres, &Fake::new(), false).unwrap();
        assert_eq!(inserts[0], "WHERE");
    }

    #[test]
    fn columns_of_the_statement_tables() {
        let l = labels("select | from users");
        assert!(l.contains(&"email".to_string()) && l.contains(&"created_at".to_string()), "{l:?}");
        let l = labels("select * from users where em|");
        assert_eq!(l[0], "email");
        // Columns of every joined table, plus aliases.
        let l = labels("select | from users u join orders o on o.user_id = u.id");
        assert!(l.contains(&"total".to_string()) && l.contains(&"email".to_string()), "{l:?}");
        assert!(l.contains(&"u".to_string()) && l.contains(&"o".to_string()), "{l:?}");
        // Word-start and substring matches rank below prefixes.
        let l = labels("select * from orders where id|");
        assert_eq!(l[0], "id");
        assert!(l.contains(&"user_id".to_string()));
        // camelCase word start.
        let l = labels("select name| from users");
        assert_eq!(l[0], "userName");
    }

    #[test]
    fn alias_and_table_dot() {
        let l = labels("select u.| from users u");
        assert_eq!(l, vec!["created_at", "email", "id", "userName"]);
        let l = labels("select o.to| from users u join orders as o on true");
        assert_eq!(l, vec!["total"]);
        let l = labels("select users.em| from users");
        assert_eq!(l, vec!["email"]);
        // A table not in the statement still completes by name.
        let l = labels("select orders.| from x");
        assert!(l.contains(&"user_id".to_string()));
        // schema. -> its tables; schema.table alias resolves too.
        let l = labels("select * from analytics.|");
        assert_eq!(l, vec!["events", "sessions"]);
        let l = labels("select e.| from analytics.events e");
        assert_eq!(l, vec!["id", "kind", "payload"]);
        let l = labels("select s.| from analytics.sessions s");
        assert_eq!(l, vec!["id", "started"]);
    }

    #[test]
    fn columns_not_loaded_yet_are_requested() {
        let src = Fake { requested: RefCell::new(Vec::new()), loaded: false };
        let cursor = "select u.".len();
        let text = "select u. from users u";
        let c = complete(text, cursor, Some(0..text.len()), Dialect::Postgres, Some(&src), false).unwrap();
        assert!(c.loading);
        assert_eq!(c.requests, vec![TableRef::bare("users")]);
        let text = "select  from users u join orders o";
        let c = complete(text, 7, Some(0..text.len()), Dialect::Postgres, Some(&src), false).unwrap();
        assert_eq!(c.requests.len(), 2);
    }

    #[test]
    fn keywords_only_while_typing_or_asked() {
        assert!(at("select a from t |", Dialect::Postgres, &Fake::new(), false).is_none());
        let (l, _) = at("select a from t |", Dialect::Postgres, &Fake::new(), true).unwrap();
        assert_eq!(l[..2], ["WHERE", "JOIN"]);
        let (l, _) = at("select a |", Dialect::Postgres, &Fake::new(), true).unwrap();
        assert_eq!(l[0], "FROM");
        let (l, _) = at("select a from t where a = 1 |", Dialect::Postgres, &Fake::new(), true).unwrap();
        assert_eq!(l[0], "AND");
        let l = labels("sel|");
        assert_eq!(l[0], "SELECT");
        let l = labels("select a from t where x is |");
        assert_eq!(l[0], "NULL");
        assert_eq!(l[1], "NOT NULL");
        // Dialect keywords.
        let (l, _) = at("select a from t where x il|", Dialect::Postgres, &Fake::new(), false).unwrap();
        assert_eq!(l[0], "ILIKE");
    }

    #[test]
    fn nothing_inside_strings_or_comments() {
        assert!(labels("select 'fro|").is_empty());
        assert!(labels("select a -- fro|").is_empty());
        assert!(labels("select /* fro|").is_empty());
        // But after a closed one.
        assert!(!labels("select 'x' fro|").is_empty());
    }

    #[test]
    fn statement_is_cut_at_semicolons() {
        // The second statement has no FROM: no columns from the first.
        let l = labels("select * from users;\nselect em|");
        assert!(!l.contains(&"email".to_string()), "{l:?}");
        let l = labels("select * from users; sel|");
        assert_eq!(l[0], "SELECT");
        let l = labels("select * from users;\n\nselect | from orders");
        assert!(l.contains(&"total".to_string()));
    }

    #[test]
    fn ranking() {
        assert_eq!(match_tier("users", "us"), Some(0));
        assert_eq!(match_tier("Users", "us"), Some(1));
        assert_eq!(match_tier("analytics.events", "ev"), Some(1));
        assert_eq!(match_tier("user_id", "id"), Some(2));
        assert_eq!(match_tier("userId", "id"), Some(2));
        assert_eq!(match_tier("user_id", "ui"), Some(2));
        assert_eq!(match_tier("customers", "tom"), Some(3));
        assert_eq!(match_tier("created_at", "crat"), Some(4));
        assert_eq!(match_tier("email", "xyz"), None);
        assert_eq!(match_tier("ünïcode", "ÜN"), Some(1));
    }

    #[test]
    fn caps_the_list() {
        struct Many;
        impl CompletionSource for Many {
            fn schemas(&self) -> Vec<String> {
                vec![]
            }
            fn tables(&self, _: Option<&str>) -> Vec<CompletionItem> {
                (0..500).map(|i| CompletionItem::table(format!("t{i}"))).collect()
            }
            fn columns(&self, _: &TableRef) -> Option<Vec<CompletionItem>> {
                Some(vec![])
            }
            fn request_columns(&self, _: &TableRef) {}
        }
        let c = complete("select * from t", 15, None, Dialect::Postgres, Some(&Many), false).unwrap();
        assert_eq!(c.items.len(), MAX_ITEMS);
    }

    #[test]
    fn mongo_and_redis() {
        let src = Fake::new();
        let (l, _) = at("db.|", Dialect::Mongo, &src, false).unwrap();
        assert!(l.contains(&"users".to_string()));
        let (l, ins) = at("db.Order|", Dialect::Mongo, &src, false).unwrap();
        assert_eq!(l[0], "Order Items");
        assert_eq!(ins[0], "getCollection(\"Order Items\")");
        let (l, _) = at("db.users.fi|", Dialect::Mongo, &src, false).unwrap();
        assert_eq!(l[0], "find");
        let (l, _) = at("db.users.find({ age: { $g| } })", Dialect::Mongo, &src, false).unwrap();
        assert_eq!(l[0], "$group");
        assert!(l.contains(&"$gt".to_string()));
        assert!(at("db.users.find({ name: \"$g| })", Dialect::Mongo, &src, false).is_none());

        let (l, _) = at("hg|", Dialect::Redis, &src, false).unwrap();
        assert_eq!(l[0], "HGET");
        let (l, ins) = at("GET Or|", Dialect::Redis, &src, false).unwrap();
        assert_eq!(l[0], "Order Items");
        assert_eq!(ins[0], "\"Order Items\"");
    }
}
