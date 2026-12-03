//! SQL dialects: quoting, literals, and the statements the app writes for the user (browse, count, edits).

use serde::{Deserialize, Serialize};

use crate::driver::{BrowseRequest, Change, SortDir};
use crate::schema::TableRef;
use crate::value::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Dialect {
    Postgres,
    MySql,
    Sqlite,
    DuckDb,
    ClickHouse,
    TSql,
    Snowflake,
    /// ODBC and anything else: ANSI quoting, `LIMIT` assumed absent.
    Generic,
    /// MongoDB shell syntax.
    Mongo,
    /// Redis commands.
    Redis,
}

impl Dialect {
    pub fn is_sql(self) -> bool {
        !matches!(self, Dialect::Mongo | Dialect::Redis)
    }

    /// Quotes an identifier when it needs quoting (reserved word, upper case where folding matters,
    /// anything but letters, digits and `_`).
    pub fn ident(self, name: &str) -> String {
        if self.is_plain_ident(name) { name.to_string() } else { self.quote_ident(name) }
    }

    /// Always quotes.
    pub fn quote_ident(self, name: &str) -> String {
        match self {
            Dialect::MySql | Dialect::ClickHouse => format!("`{}`", name.replace('`', "``")),
            Dialect::TSql => format!("[{}]", name.replace(']', "]]")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    fn is_plain_ident(self, name: &str) -> bool {
        let mut chars = name.chars();
        let Some(first) = chars.next() else { return false };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        // Case folding: Postgres folds to lower, Snowflake to upper; a name in the other case must be quoted.
        match self {
            Dialect::Postgres | Dialect::DuckDb if name.chars().any(|c| c.is_ascii_uppercase()) => return false,
            Dialect::Snowflake if name.chars().any(|c| c.is_ascii_lowercase()) => return false,
            _ => {}
        }
        !is_reserved(name)
    }

    /// `schema.table`, quoted as needed.
    pub fn qualified(self, t: &TableRef) -> String {
        let mut s = String::new();
        if let Some(c) = &t.catalog {
            s.push_str(&self.ident(c));
            s.push('.');
        }
        if let Some(sc) = &t.schema
            && !sc.is_empty()
        {
            s.push_str(&self.ident(sc));
            s.push('.');
        }
        s.push_str(&self.ident(&t.name));
        s
    }

    /// A string literal.
    pub fn string_literal(self, s: &str) -> String {
        match self {
            Dialect::MySql => {
                let mut out = String::with_capacity(s.len() + 2);
                out.push('\'');
                for ch in s.chars() {
                    match ch {
                        '\'' => out.push_str("''"),
                        '\\' => out.push_str("\\\\"),
                        '\0' => out.push_str("\\0"),
                        c => out.push(c),
                    }
                }
                out.push('\'');
                out
            }
            Dialect::ClickHouse => {
                let mut out = String::with_capacity(s.len() + 2);
                out.push('\'');
                for ch in s.chars() {
                    match ch {
                        '\'' => out.push_str("\\'"),
                        '\\' => out.push_str("\\\\"),
                        c => out.push(c),
                    }
                }
                out.push('\'');
                out
            }
            Dialect::TSql => format!("N'{}'", s.replace('\'', "''")),
            Dialect::Snowflake => {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
            }
            _ => format!("'{}'", s.replace('\'', "''")),
        }
    }

    /// A literal for any value.
    pub fn literal(self, v: &Value) -> String {
        match v {
            Value::Null => "NULL".into(),
            Value::Default => "DEFAULT".into(),
            Value::Bool(b) => match self {
                Dialect::TSql => if *b { "1" } else { "0" }.into(),
                Dialect::Sqlite => if *b { "1" } else { "0" }.into(),
                _ => if *b { "TRUE" } else { "FALSE" }.into(),
            },
            Value::Int(i) => i.to_string(),
            Value::UInt(u) => u.to_string(),
            Value::Float(f) => {
                if f.is_finite() {
                    crate::format::float_to_string(*f)
                } else {
                    let t = if f.is_nan() {
                        "NaN"
                    } else if *f > 0.0 {
                        "Infinity"
                    } else {
                        "-Infinity"
                    };
                    match self {
                        Dialect::Postgres => format!("'{t}'::float8"),
                        Dialect::Sqlite => {
                            if f.is_nan() {
                                "NULL".into()
                            } else if *f > 0.0 {
                                "9e999".into()
                            } else {
                                "-9e999".into()
                            }
                        }
                        _ => self.string_literal(t),
                    }
                }
            }
            Value::Text(s) => self.string_literal(s),
            Value::Bytes(b) => {
                let hex = crate::format::bytes_to_hex_plain(b);
                match self {
                    Dialect::Postgres => format!("'\\x{hex}'::bytea"),
                    Dialect::TSql => format!("0x{hex}"),
                    Dialect::DuckDb => format!("unhex('{hex}')"),
                    Dialect::ClickHouse => format!("unhex('{hex}')"),
                    Dialect::Snowflake => format!("TO_BINARY('{hex}', 'HEX')"),
                    _ => format!("X'{hex}'"),
                }
            }
        }
    }

    /// `LIMIT`/`OFFSET` (or the dialect's equivalent) for a browse; `order` is the ORDER BY clause or empty.
    fn page_clause(self, order: &str, offset: u64, limit: Option<u64>) -> (String, String) {
        match self {
            Dialect::TSql => {
                // OFFSET/FETCH needs an ORDER BY.
                let order = if order.is_empty() { " ORDER BY (SELECT NULL)".to_string() } else { order.to_string() };
                let mut tail = format!(" OFFSET {offset} ROWS");
                if let Some(l) = limit {
                    tail.push_str(&format!(" FETCH NEXT {l} ROWS ONLY"));
                }
                (order, tail)
            }
            Dialect::Generic => (order.to_string(), String::new()),
            _ => {
                let mut tail = String::new();
                if let Some(l) = limit {
                    tail.push_str(&format!(" LIMIT {l}"));
                } else if offset > 0 && matches!(self, Dialect::Sqlite) {
                    tail.push_str(" LIMIT -1");
                } else if offset > 0 && matches!(self, Dialect::MySql) {
                    tail.push_str(" LIMIT 18446744073709551615");
                }
                if offset > 0 {
                    tail.push_str(&format!(" OFFSET {offset}"));
                }
                (order.to_string(), tail)
            }
        }
    }

    /// The SELECT for a page of a table, and where each key column lands in its result.
    pub fn browse_sql(self, req: &BrowseRequest) -> (String, Vec<(String, usize)>) {
        let table = self.qualified(&req.table);
        let mut select = String::from("SELECT ");
        let mut key = Vec::new();
        // A rowid key is selected as a hidden first column, named as itself.
        let rowid = req.rowid.as_ref().filter(|r| req.key_columns.contains(r));
        if let Some(r) = rowid {
            select.push_str(&format!("{r} AS {}, ", self.quote_ident(&hidden_key_name(r))));
            key.push((r.clone(), 0));
        }
        select.push('*');
        let mut sql = format!("{select} FROM {table}");
        if let Some(f) = req.filter.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
            sql.push_str(" WHERE ");
            sql.push_str(f);
        }
        let order = if req.order_by.is_empty() {
            String::new()
        } else {
            let parts: Vec<String> = req
                .order_by
                .iter()
                .map(|(c, d)| format!("{} {}", self.ident(c), if *d == SortDir::Desc { "DESC" } else { "ASC" }))
                .collect();
            format!(" ORDER BY {}", parts.join(", "))
        };
        let (order, tail) = self.page_clause(&order, req.offset, req.limit);
        sql.push_str(&order);
        sql.push_str(&tail);
        (sql, key)
    }

    pub fn count_sql(self, table: &TableRef, filter: Option<&str>) -> String {
        let mut sql = format!("SELECT COUNT(*) FROM {}", self.qualified(table));
        if let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) {
            sql.push_str(" WHERE ");
            sql.push_str(f);
        }
        sql
    }

    fn where_key(self, key: &[(String, Value)]) -> String {
        key.iter()
            .map(|(c, v)| {
                if v.is_null() {
                    format!("{} IS NULL", self.ident(c))
                } else {
                    format!("{} = {}", self.ident(c), self.literal(v))
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// The statement for one staged edit.
    pub fn change_sql(self, change: &Change) -> String {
        match change {
            Change::Update { table, key, values } => {
                let sets: Vec<String> =
                    values.iter().map(|(c, v)| format!("{} = {}", self.ident(c), self.literal(v))).collect();
                format!("UPDATE {} SET {} WHERE {}", self.qualified(table), sets.join(", "), self.where_key(key))
            }
            Change::Insert { table, values } => {
                let values: Vec<&(String, Value)> = values.iter().filter(|(_, v)| *v != Value::Default).collect();
                if values.is_empty() {
                    return match self {
                        Dialect::MySql => format!("INSERT INTO {} () VALUES ()", self.qualified(table)),
                        _ => format!("INSERT INTO {} DEFAULT VALUES", self.qualified(table)),
                    };
                }
                let cols: Vec<String> = values.iter().map(|(c, _)| self.ident(c)).collect();
                let vals: Vec<String> = values.iter().map(|(_, v)| self.literal(v)).collect();
                format!("INSERT INTO {} ({}) VALUES ({})", self.qualified(table), cols.join(", "), vals.join(", "))
            }
            Change::Delete { table, key } => {
                format!("DELETE FROM {} WHERE {}", self.qualified(table), self.where_key(key))
            }
        }
    }

    /// `SELECT * FROM table` with a row limit, for "open in query tab" and the sidebar's quick query.
    pub fn select_star(self, table: &TableRef, limit: u64) -> String {
        match self {
            Dialect::TSql => format!("SELECT TOP {limit} * FROM {}", self.qualified(table)),
            Dialect::Mongo => format!("db.getCollection({}).find({{}}).limit({limit})", json_string(&table.name)),
            Dialect::Redis => format!("TYPE {}", redis_quote(&table.name)),
            Dialect::Generic => format!("SELECT * FROM {}", self.qualified(table)),
            _ => format!("SELECT * FROM {} LIMIT {limit}", self.qualified(table)),
        }
    }

    /// Keywords for highlighting and completion.
    pub fn keywords(self) -> &'static [&'static str] {
        match self {
            Dialect::Mongo => MONGO_WORDS,
            Dialect::Redis => REDIS_COMMANDS,
            _ => SQL_KEYWORDS,
        }
    }

    /// Line comment prefix for "toggle comment".
    pub fn line_comment(self) -> &'static str {
        match self {
            Dialect::Mongo => "//",
            Dialect::Redis => "#",
            _ => "--",
        }
    }
}

/// How the editor writes SQL keywords as they are typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeywordCase {
    /// Left as typed.
    AsTyped,
    #[default]
    Upper,
    Lower,
}

impl KeywordCase {
    pub fn apply(self, word: &str) -> String {
        match self {
            KeywordCase::AsTyped => word.to_string(),
            KeywordCase::Upper => word.to_ascii_uppercase(),
            KeywordCase::Lower => word.to_ascii_lowercase(),
        }
    }
}

/// Whether `word`, just typed and followed by `next`, should be recased as a keyword. Only words that are
/// keywords wherever they appear count, so names like `name`, `type`, `date` or `key` are left alone; a few
/// count after the word that makes them one (`PRIMARY KEY`, `NULLS FIRST`, `CREATE TYPE`), and words that
/// are also functions (`left`, `replace`, `if`) don't count right before a `(`.
pub fn is_typed_keyword(word: &str, prev: Option<&str>, next: char) -> bool {
    if word.len() > 20 || !word.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_') {
        return false;
    }
    let up = word.to_ascii_uppercase();
    let up = up.as_str();
    if TYPED_KEYWORDS.binary_search(&up).is_ok() {
        return true;
    }
    if FUNCTION_KEYWORDS.contains(&up) {
        return next != '(';
    }
    let prev = prev.map(str::to_ascii_uppercase);
    AFTER_KEYWORDS.iter().any(|(w, after)| *w == up && prev.as_deref().is_some_and(|p| after.contains(&p)))
}

/// Recased wherever they are typed. Sorted.
const TYPED_KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CALL",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DECLARE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DESCRIBE",
    "DISTINCT",
    "DO",
    "DROP",
    "ELSE",
    "ELSIF",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCEPTION",
    "EXEC",
    "EXECUTE",
    "EXISTS",
    "EXPLAIN",
    "EXTENSION",
    "FALSE",
    "FETCH",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "FUNCTION",
    "GRANT",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "JOIN",
    "LATERAL",
    "LIKE",
    "LIMIT",
    "LOOP",
    "MATERIALIZED",
    "MERGE",
    "NATURAL",
    "NOT",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PERFORM",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "PROCEDURE",
    "RAISE",
    "RECURSIVE",
    "REFERENCES",
    "RENAME",
    "RETURN",
    "RETURNING",
    "RETURNS",
    "REVOKE",
    "ROLLBACK",
    "SAVEPOINT",
    "SCHEMA",
    "SELECT",
    "SEQUENCE",
    "SET",
    "SHOW",
    "SOME",
    "TABLE",
    "TEMPORARY",
    "THEN",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "TRUNCATE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WHILE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

/// Keywords that are also functions: not recased right before `(`.
const FUNCTION_KEYWORDS: &[&str] = &["IF", "LEFT", "REPLACE", "RIGHT"];

/// Words that are keywords only after one of the given words.
const AFTER_KEYWORDS: &[(&str, &[&str])] = &[
    ("EACH", &["FOR"]),
    ("FIRST", &["NULLS"]),
    ("INDEX", &["CREATE", "DROP", "ALTER", "UNIQUE"]),
    ("KEY", &["PRIMARY", "FOREIGN"]),
    ("LAST", &["NULLS"]),
    ("NOTHING", &["DO"]),
    ("ROW", &["EACH", "CURRENT"]),
    ("TOP", &["SELECT", "DISTINCT"]),
    ("TYPE", &["CREATE", "ALTER", "DROP"]),
];

/// The alias a hidden rowid key column is selected as.
pub fn hidden_key_name(column: &str) -> String {
    format!("__sag_{column}")
}

pub fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

pub fn redis_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| !c.is_whitespace() && c != '"' && c != '\'' && c != '\\') {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn is_reserved(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    RESERVED.binary_search(&up.as_str()).is_ok()
}

/// Words that need quoting as identifiers in at least one dialect. Sorted.
const RESERVED: &[&str] = &[
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "BETWEEN",
    "BOTH",
    "BY",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "DATABASE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DO",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEADING",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NATURAL",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "RIGHT",
    "ROW",
    "ROWS",
    "SELECT",
    "SESSION_USER",
    "SET",
    "SOME",
    "TABLE",
    "THEN",
    "TO",
    "TOP",
    "TRAILING",
    "TRUE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USER",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

pub const SQL_KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEGIN",
    "BETWEEN",
    "BIGINT",
    "BOOLEAN",
    "BOTH",
    "BY",
    "CALL",
    "CASCADE",
    "CASE",
    "CAST",
    "CHAR",
    "CHECK",
    "COALESCE",
    "COLLATE",
    "COLUMN",
    "COMMENT",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "COPY",
    "COUNT",
    "CREATE",
    "CROSS",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DATE",
    "DECIMAL",
    "DECLARE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DESCRIBE",
    "DISTINCT",
    "DO",
    "DOUBLE",
    "DROP",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXEC",
    "EXECUTE",
    "EXISTS",
    "EXPLAIN",
    "EXTENSION",
    "FALSE",
    "FETCH",
    "FILTER",
    "FIRST",
    "FLOAT",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "FUNCTION",
    "GRANT",
    "GROUP",
    "HAVING",
    "IF",
    "ILIKE",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INT",
    "INTEGER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "JOIN",
    "JSON",
    "JSONB",
    "KEY",
    "LANGUAGE",
    "LAST",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATERIALIZED",
    "MERGE",
    "NATURAL",
    "NOT",
    "NOTHING",
    "NULL",
    "NULLS",
    "NUMERIC",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "PROCEDURE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RETURNING",
    "RETURNS",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SCHEMA",
    "SELECT",
    "SEQUENCE",
    "SET",
    "SHOW",
    "SMALLINT",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "TEXT",
    "THEN",
    "TIME",
    "TIMESTAMP",
    "TO",
    "TOP",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "TRUNCATE",
    "TYPE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USE",
    "USING",
    "VACUUM",
    "VALUES",
    "VARCHAR",
    "VIEW",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
    // PL/pgSQL and trigger words, for function bodies.
    "AFTER",
    "BEFORE",
    "CONTINUE",
    "EACH",
    "ELSIF",
    "EXCEPTION",
    "EXIT",
    "FOREACH",
    "IMMUTABLE",
    "INOUT",
    "LOOP",
    "NOTICE",
    "PERFORM",
    "RAISE",
    "RETURN",
    "SETOF",
    "STABLE",
    "VOLATILE",
    "WHILE",
];

pub const MONGO_WORDS: &[&str] = &[
    "db",
    "find",
    "findOne",
    "aggregate",
    "countDocuments",
    "estimatedDocumentCount",
    "distinct",
    "insertOne",
    "insertMany",
    "updateOne",
    "updateMany",
    "replaceOne",
    "deleteOne",
    "deleteMany",
    "createIndex",
    "dropIndex",
    "getIndexes",
    "drop",
    "sort",
    "limit",
    "skip",
    "project",
    "getCollection",
    "runCommand",
    "use",
    "show",
    "collections",
    "dbs",
    "$match",
    "$group",
    "$sort",
    "$project",
    "$limit",
    "$skip",
    "$lookup",
    "$unwind",
    "$count",
    "$set",
    "$unset",
    "$inc",
    "$push",
    "$pull",
    "$in",
    "$nin",
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$ne",
    "$eq",
    "$and",
    "$or",
    "$not",
    "$exists",
    "$regex",
    "$sum",
    "$avg",
    "$min",
    "$max",
    "$first",
    "$last",
    "$addFields",
];

pub const REDIS_COMMANDS: &[&str] = &[
    "APPEND",
    "AUTH",
    "BITCOUNT",
    "CLIENT",
    "CONFIG",
    "COPY",
    "DBSIZE",
    "DECR",
    "DECRBY",
    "DEL",
    "DUMP",
    "ECHO",
    "EXISTS",
    "EXPIRE",
    "EXPIREAT",
    "FLUSHDB",
    "GET",
    "GETDEL",
    "GETRANGE",
    "HDEL",
    "HEXISTS",
    "HGET",
    "HGETALL",
    "HINCRBY",
    "HKEYS",
    "HLEN",
    "HMGET",
    "HSCAN",
    "HSET",
    "HVALS",
    "INCR",
    "INCRBY",
    "INFO",
    "JSON.GET",
    "JSON.SET",
    "KEYS",
    "LINDEX",
    "LLEN",
    "LPOP",
    "LPUSH",
    "LRANGE",
    "LREM",
    "LSET",
    "MEMORY",
    "MGET",
    "MSET",
    "OBJECT",
    "PERSIST",
    "PEXPIRE",
    "PING",
    "PTTL",
    "PUBLISH",
    "RANDOMKEY",
    "RENAME",
    "RPOP",
    "RPUSH",
    "SADD",
    "SCAN",
    "SCARD",
    "SELECT",
    "SET",
    "SETEX",
    "SETNX",
    "SINTER",
    "SISMEMBER",
    "SLOWLOG",
    "SMEMBERS",
    "SREM",
    "SSCAN",
    "STRLEN",
    "SUNION",
    "TIME",
    "TTL",
    "TYPE",
    "UNLINK",
    "XADD",
    "XLEN",
    "XRANGE",
    "XREVRANGE",
    "ZADD",
    "ZCARD",
    "ZCOUNT",
    "ZINCRBY",
    "ZRANGE",
    "ZRANGEBYSCORE",
    "ZRANK",
    "ZREM",
    "ZREVRANGE",
    "ZSCAN",
    "ZSCORE",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_when_needed() {
        assert_eq!(Dialect::Postgres.ident("users"), "users");
        assert_eq!(Dialect::Postgres.ident("Users"), "\"Users\"");
        assert_eq!(Dialect::Postgres.ident("order"), "\"order\"");
        assert_eq!(Dialect::MySql.ident("my table"), "`my table`");
        assert_eq!(Dialect::TSql.ident("a]b"), "[a]]b]");
        assert_eq!(Dialect::Snowflake.ident("users"), "\"users\"");
        assert_eq!(Dialect::Snowflake.ident("USERS"), "USERS");
    }

    #[test]
    fn literals() {
        assert_eq!(Dialect::Postgres.literal(&Value::Text("it's".into())), "'it''s'");
        assert_eq!(Dialect::MySql.literal(&Value::Text("a\\b'".into())), "'a\\\\b'''");
        assert_eq!(Dialect::TSql.literal(&Value::Text("x".into())), "N'x'");
        assert_eq!(Dialect::Postgres.literal(&Value::Bytes(vec![0xde, 0xad])), "'\\xdead'::bytea");
        assert_eq!(Dialect::Sqlite.literal(&Value::Bool(true)), "1");
    }

    #[test]
    fn browse_sql_per_dialect() {
        let req = BrowseRequest {
            table: TableRef::new(Some("public"), "users"),
            offset: 200,
            limit: Some(100),
            order_by: vec![("id".into(), SortDir::Desc)],
            filter: Some("age > 3".into()),
            ..Default::default()
        };
        let (sql, _) = Dialect::Postgres.browse_sql(&req);
        assert_eq!(sql, "SELECT * FROM public.users WHERE age > 3 ORDER BY id DESC LIMIT 100 OFFSET 200");
        let (sql, _) = Dialect::TSql.browse_sql(&req);
        assert_eq!(
            sql,
            "SELECT * FROM public.users WHERE age > 3 ORDER BY id DESC OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY"
        );
        let req = BrowseRequest {
            table: TableRef::bare("t"),
            limit: Some(10),
            key_columns: vec!["rowid".into()],
            rowid: Some("rowid".into()),
            ..Default::default()
        };
        let (sql, key) = Dialect::Sqlite.browse_sql(&req);
        assert_eq!(sql, "SELECT rowid AS \"__sag_rowid\", * FROM t LIMIT 10");
        assert_eq!(key, vec![("rowid".to_string(), 0)]);
    }

    #[test]
    fn change_sql() {
        let t = TableRef::new(Some("public"), "users");
        let c = Change::Update {
            table: t.clone(),
            key: vec![("id".into(), Value::Int(3))],
            values: vec![("name".into(), Value::Text("Bo".into())), ("age".into(), Value::Null)],
        };
        assert_eq!(Dialect::Postgres.change_sql(&c), "UPDATE public.users SET name = 'Bo', age = NULL WHERE id = 3");
        let c = Change::Insert { table: t.clone(), values: vec![] };
        assert_eq!(Dialect::Postgres.change_sql(&c), "INSERT INTO public.users DEFAULT VALUES");
        let c = Change::Delete { table: t, key: vec![("id".into(), Value::Int(3))] };
        assert_eq!(Dialect::Postgres.change_sql(&c), "DELETE FROM public.users WHERE id = 3");
    }

    #[test]
    fn reserved_list_is_sorted() {
        let mut s = RESERVED.to_vec();
        s.sort();
        assert_eq!(s, RESERVED);
        let mut s = TYPED_KEYWORDS.to_vec();
        s.sort();
        s.dedup();
        assert_eq!(s, TYPED_KEYWORDS);
    }

    #[test]
    fn keywords_recased_as_typed() {
        assert!(is_typed_keyword("select", None, ' '));
        assert!(is_typed_keyword("From", Some("x"), '\n'));
        assert!(!is_typed_keyword("name", Some("select"), ','));
        assert!(!is_typed_keyword("type", Some("select"), ','));
        assert!(is_typed_keyword("type", Some("create"), ' '));
        assert!(is_typed_keyword("key", Some("primary"), ','));
        assert!(!is_typed_keyword("key", Some("select"), ','));
        assert!(is_typed_keyword("replace", Some("or"), ' '));
        assert!(!is_typed_keyword("replace", Some("select"), '('));
        assert!(!is_typed_keyword("selected", None, ' '));
        assert_eq!(KeywordCase::Upper.apply("select"), "SELECT");
        assert_eq!(KeywordCase::Lower.apply("SELECT"), "select");
    }
}
