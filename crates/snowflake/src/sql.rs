//! Small SQL helpers: statement classification, `USE`, identifiers, error positions and the edit script.

use sag_core::{Change, Dialect};

/// Skips whitespace and comments.
pub fn skip_trivia(s: &str) -> &str {
    let mut s = s;
    loop {
        let t = s.trim_start();
        if let Some(r) = t.strip_prefix("--").or_else(|| t.strip_prefix("//")) {
            s = r.find('\n').map(|i| &r[i + 1..]).unwrap_or("");
        } else if let Some(r) = t.strip_prefix("/*") {
            s = r.find("*/").map(|i| &r[i + 2..]).unwrap_or("");
        } else {
            return t;
        }
    }
}

/// The first keyword, upper-cased (`SELECT`, `INSERT`...). `(` counts as a query.
pub fn first_keyword(sql: &str) -> String {
    let s = skip_trivia(sql);
    if s.starts_with('(') {
        return "SELECT".into();
    }
    s.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<String>().to_ascii_uppercase()
}

pub fn is_dml(kw: &str) -> bool {
    matches!(kw, "INSERT" | "UPDATE" | "DELETE" | "MERGE")
}

/// Statements whose single `status` row is better shown as a message.
pub fn is_status_statement(kw: &str) -> bool {
    matches!(
        kw,
        "CREATE"
            | "DROP"
            | "ALTER"
            | "USE"
            | "GRANT"
            | "REVOKE"
            | "TRUNCATE"
            | "UNDROP"
            | "COMMENT"
            | "BEGIN"
            | "START"
            | "COMMIT"
            | "ROLLBACK"
            | "SET"
            | "UNSET"
    )
}

/// Statements a read-only connection may run.
pub fn is_read_only_statement(sql: &str) -> bool {
    matches!(
        first_keyword(sql).as_str(),
        "SELECT" | "WITH" | "SHOW" | "DESC" | "DESCRIBE" | "EXPLAIN" | "USE" | "LIST" | "LS" | "VALUES"
    )
}

/// One identifier as Snowflake resolves it: unquoted folds to upper case, quoted is verbatim.
/// Returns the name and the rest of the input.
fn ident(s: &str) -> Option<(String, &str)> {
    if let Some(r) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = r.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == '"' {
                if r[i + 1..].starts_with('"') {
                    out.push('"');
                    chars.next();
                } else {
                    return Some((out, &r[i + 1..]));
                }
            } else {
                out.push(c);
            }
        }
        None
    } else {
        let end = s.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((s[..end].to_uppercase(), &s[end..]))
    }
}

/// A dotted name: `a`, `a.b`, `"A"."b"`.
fn path(s: &str) -> Option<(Vec<String>, &str)> {
    let mut parts = Vec::new();
    let (first, mut rest) = ident(s)?;
    parts.push(first);
    while let Some(r) = rest.strip_prefix('.') {
        let (p, r) = ident(r)?;
        parts.push(p);
        rest = r;
    }
    Some((parts, rest))
}

/// A configured name (database, warehouse...) as the API expects it: `"x"` verbatim, a plain identifier
/// upper-cased, anything else as typed.
pub fn resolve_name(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if let Some((name, rest)) = ident(t)
        && rest.is_empty()
    {
        return Some(name);
    }
    Some(t.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UseTarget {
    Database(String),
    Schema { database: Option<String>, schema: String },
    Warehouse(String),
    Role(String),
}

/// `USE [DATABASE|SCHEMA|WAREHOUSE|ROLE] name` and `USE db[.schema]`. `None` for anything else (including
/// `USE SECONDARY ROLES`), which then simply runs.
pub fn parse_use(sql: &str) -> Option<UseTarget> {
    let s = skip_trivia(sql);
    let kw = |s: &str, k: &str| -> Option<usize> {
        let n = k.len();
        if s.len() > n && s[..n].eq_ignore_ascii_case(k) && s[n..].starts_with(|c: char| c.is_whitespace()) {
            Some(n)
        } else {
            None
        }
    };
    let n = kw(s, "USE")?;
    let s = s[n..].trim_start();
    let mut kind = None;
    let mut s = s;
    for k in ["DATABASE", "SCHEMA", "WAREHOUSE", "ROLE", "SECONDARY"] {
        if let Some(n) = kw(s, k) {
            kind = Some(k);
            s = s[n..].trim_start();
            break;
        }
    }
    if kind == Some("SECONDARY") {
        return None;
    }
    let (parts, rest) = path(s)?;
    let rest = skip_trivia(rest).trim_end_matches(';');
    if !skip_trivia(rest).is_empty() {
        return None;
    }
    let mut parts = parts.into_iter();
    let (a, b) = (parts.next()?, parts.next());
    if parts.next().is_some() {
        return None;
    }
    match (kind, b) {
        (None | Some("DATABASE"), None) => Some(UseTarget::Database(a)),
        (None | Some("SCHEMA"), Some(b)) => Some(UseTarget::Schema { database: Some(a), schema: b }),
        (Some("SCHEMA"), None) => Some(UseTarget::Schema { database: None, schema: a }),
        (Some("WAREHOUSE"), None) => Some(UseTarget::Warehouse(a)),
        (Some("ROLE"), None) => Some(UseTarget::Role(a)),
        _ => None,
    }
}

/// `... line 3 at position 14 ...` → the 1-based character position in `sql`.
pub fn error_position(message: &str, sql: &str) -> Option<usize> {
    let i = message.find("line ")?;
    let rest = &message[i + 5..];
    let line_end = rest.find(|c: char| !c.is_ascii_digit())?;
    let line: usize = rest[..line_end].parse().ok()?;
    let rest = rest[line_end..].strip_prefix(" at position ")?;
    let pos_end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let pos: usize = rest[..pos_end].parse().ok()?;
    if line == 0 {
        return None;
    }
    // Character offset of the start of `line`.
    let mut offset = 0usize;
    let mut cur = 1usize;
    for c in sql.chars() {
        if cur == line {
            break;
        }
        offset += 1;
        if c == '\n' {
            cur += 1;
        }
    }
    if cur != line {
        return None;
    }
    Some(offset + pos + 1)
}

/// Splits `DB.SCHEMA` (the names the catalog uses when no database is configured) into its parts. The
/// database part is double-quoted when it contains a dot.
pub fn split_qualified(s: &str) -> Option<(String, String)> {
    if s.starts_with('"') {
        let (db, rest) = ident(s)?;
        let schema = rest.strip_prefix('.')?;
        return Some((db, schema.to_string()));
    }
    let i = s.find('.')?;
    Some((s[..i].to_string(), s[i + 1..].to_string()))
}

/// The catalog name for `db` + `schema` when no database is configured.
pub fn join_qualified(db: &str, schema: &str) -> String {
    if db.contains('.') || db.starts_with('"') {
        format!("\"{}\".{schema}", db.replace('"', "\"\""))
    } else {
        format!("{db}.{schema}")
    }
}

/// `"DB"."SCH"."NAME"`.
pub fn fq(parts: &[&str]) -> String {
    parts.iter().map(|p| Dialect::Snowflake.quote_ident(p)).collect::<Vec<_>>().join(".")
}

/// The argument types of a `SHOW FUNCTIONS` `arguments` value, e.g. `F(NUMBER, VARCHAR) RETURN NUMBER` →
/// `(NUMBER, VARCHAR)`; argument names and optional-argument brackets are dropped.
pub fn arg_types(arguments: &str) -> Option<String> {
    let open = arguments.find('(')?;
    let mut depth = 0i32;
    let mut close = None;
    for (i, c) in arguments[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let inner = &arguments[open + 1..close?];
    let inner: String = inner.chars().filter(|c| *c != '[' && *c != ']').collect();
    let mut args = Vec::new();
    let mut depth = 0;
    let mut cur = String::new();
    for c in inner.chars() {
        match c {
            '(' => {
                depth += 1;
                cur.push(c)
            }
            ')' => {
                depth -= 1;
                cur.push(c)
            }
            ',' if depth == 0 => args.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        args.push(cur);
    }
    let types: Vec<String> = args
        .iter()
        .map(|a| {
            let a = a.trim();
            let mut words = a.splitn(2, char::is_whitespace);
            let first = words.next().unwrap_or("");
            let rest = words.next().map(str::trim).unwrap_or("");
            let base = first.split('(').next().unwrap_or("").to_ascii_uppercase();
            if !rest.is_empty() && !is_type_word(&base) { rest.to_string() } else { a.to_string() }
        })
        .filter(|a| !a.is_empty())
        .collect();
    Some(format!("({})", types.join(", ")))
}

fn is_type_word(w: &str) -> bool {
    matches!(
        w,
        "NUMBER"
            | "DECIMAL"
            | "NUMERIC"
            | "INT"
            | "INTEGER"
            | "BIGINT"
            | "SMALLINT"
            | "TINYINT"
            | "BYTEINT"
            | "FLOAT"
            | "FLOAT4"
            | "FLOAT8"
            | "DOUBLE"
            | "REAL"
            | "VARCHAR"
            | "CHAR"
            | "CHARACTER"
            | "STRING"
            | "TEXT"
            | "NCHAR"
            | "NVARCHAR"
            | "BINARY"
            | "VARBINARY"
            | "BOOLEAN"
            | "DATE"
            | "DATETIME"
            | "TIME"
            | "TIMESTAMP"
            | "TIMESTAMP_LTZ"
            | "TIMESTAMP_NTZ"
            | "TIMESTAMP_TZ"
            | "VARIANT"
            | "OBJECT"
            | "ARRAY"
            | "GEOGRAPHY"
            | "GEOMETRY"
            | "VECTOR"
            | "TABLE"
            | "FILE"
    )
}

/// How staged edits are applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyScript {
    pub sql: String,
}

/// One Snowflake Scripting block that applies every change inside a transaction, checking that each touched
/// exactly one row (`SQLROWCOUNT`), rolling back and returning a message otherwise; any error rolls back
/// and is re-raised. It returns `ok` on success.
///
/// The block is passed to `EXECUTE IMMEDIATE` between `$$`; when a change itself contains `$$` (a literal),
/// the block is passed as an escaped string literal instead, which is just as atomic.
pub fn apply_script(changes: &[Change]) -> ApplyScript {
    let d = Dialect::Snowflake;
    let mut body = String::from("BEGIN\n  BEGIN TRANSACTION;\n");
    for (i, c) in changes.iter().enumerate() {
        let n = i + 1;
        body.push_str("  ");
        body.push_str(&d.change_sql(c));
        body.push_str(";\n");
        body.push_str(&format!(
            "  IF (SQLROWCOUNT != 1) THEN\n    ROLLBACK;\n    RETURN 'change {n} affected ' || SQLROWCOUNT || ' rows';\n  END IF;\n"
        ));
    }
    body.push_str("  COMMIT;\n  RETURN 'ok';\nEXCEPTION\n  WHEN OTHER THEN\n    ROLLBACK;\n    RAISE;\nEND;\n");
    let sql = if body.contains("$$") {
        format!("EXECUTE IMMEDIATE {}", d.string_literal(&body))
    } else {
        format!("EXECUTE IMMEDIATE $$\n{body}$$")
    };
    ApplyScript { sql }
}

/// `k=v;k=v` extra connection properties.
pub fn parse_extra(s: &str) -> Vec<(String, String)> {
    s.split(';')
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            let (k, v) = (k.trim(), v.trim());
            if k.is_empty() { None } else { Some((k.to_string(), v.to_string())) }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag_core::{TableRef, Value};

    #[test]
    fn keywords() {
        assert_eq!(first_keyword("  -- hi\n /* x */ select 1"), "SELECT");
        assert_eq!(first_keyword("(select 1)"), "SELECT");
        assert_eq!(first_keyword("insert into t values (1)"), "INSERT");
        assert!(is_read_only_statement("with a as (select 1) select * from a"));
        assert!(!is_read_only_statement("drop table t"));
        assert!(!is_read_only_statement("call p()"));
    }

    #[test]
    fn use_statements() {
        assert_eq!(parse_use("USE DATABASE mydb"), Some(UseTarget::Database("MYDB".into())));
        assert_eq!(parse_use("use \"My Db\";"), Some(UseTarget::Database("My Db".into())));
        assert_eq!(
            parse_use("use schema a.\"b\"\"c\""),
            Some(UseTarget::Schema { database: Some("A".into()), schema: "b\"c".into() })
        );
        assert_eq!(parse_use("USE SCHEMA public"), Some(UseTarget::Schema { database: None, schema: "PUBLIC".into() }));
        assert_eq!(
            parse_use("use db1.s1"),
            Some(UseTarget::Schema { database: Some("DB1".into()), schema: "S1".into() })
        );
        assert_eq!(parse_use("USE WAREHOUSE compute_wh -- go"), Some(UseTarget::Warehouse("COMPUTE_WH".into())));
        assert_eq!(parse_use("use role sysadmin"), Some(UseTarget::Role("SYSADMIN".into())));
        assert_eq!(parse_use("USE SECONDARY ROLES ALL"), None);
        assert_eq!(parse_use("USE ROLE IDENTIFIER('x')"), None);
        assert_eq!(parse_use("useful"), None);
        assert_eq!(parse_use("select 1"), None);
        assert_eq!(parse_use("use a.b.c"), None);
    }

    #[test]
    fn names() {
        assert_eq!(resolve_name("my_db"), Some("MY_DB".into()));
        assert_eq!(resolve_name("\"myDb\""), Some("myDb".into()));
        assert_eq!(resolve_name("  "), None);
        assert_eq!(resolve_name("odd-name"), Some("odd-name".into()));
        assert_eq!(split_qualified("DB.SCH"), Some(("DB".into(), "SCH".into())));
        assert_eq!(split_qualified("DB.S.X"), Some(("DB".into(), "S.X".into())));
        assert_eq!(split_qualified("\"a.b\".S"), Some(("a.b".into(), "S".into())));
        assert_eq!(split_qualified("PLAIN"), None);
        assert_eq!(split_qualified(&join_qualified("a.b", "S")), Some(("a.b".into(), "S".into())));
        assert_eq!(fq(&["DB", "s", "T"]), "\"DB\".\"s\".\"T\"");
    }

    #[test]
    fn positions() {
        let sql = "select *\nfrom t\nwher x";
        let msg = "SQL compilation error:\nsyntax error line 3 at position 0 unexpected 'wher'.";
        assert_eq!(error_position(msg, sql), Some(17));
        assert_eq!(&sql[16..20], "wher");
        let msg = "SQL compilation error: error line 1 at position 7\ninvalid identifier 'X'";
        assert_eq!(error_position(msg, "select x from t"), Some(8));
        assert_eq!(error_position("Object does not exist", "select 1"), None);
        assert_eq!(error_position("syntax error line 9 at position 1", "select 1"), None);
    }

    #[test]
    fn function_args() {
        assert_eq!(arg_types("AREA(FLOAT) RETURN FLOAT").as_deref(), Some("(FLOAT)"));
        assert_eq!(arg_types("F(NUMBER, VARCHAR) RETURN NUMBER").as_deref(), Some("(NUMBER, VARCHAR)"));
        assert_eq!(arg_types("F() RETURN NUMBER").as_deref(), Some("()"));
        assert_eq!(
            arg_types("F(A NUMBER(38,0), B VARCHAR) RETURN TABLE (X NUMBER)").as_deref(),
            Some("(NUMBER(38,0), VARCHAR)")
        );
        assert_eq!(arg_types("F(NUMBER [, VARCHAR]) RETURN NUMBER").as_deref(), Some("(NUMBER, VARCHAR)"));
        assert_eq!(arg_types("F(DOUBLE PRECISION)").as_deref(), Some("(DOUBLE PRECISION)"));
        assert_eq!(arg_types("nothing"), None);
    }

    #[test]
    fn edit_script() {
        let t = TableRef { catalog: Some("DB".into()), schema: Some("PUBLIC".into()), name: "T".into() };
        let changes = vec![
            Change::Update {
                table: t.clone(),
                key: vec![("ID".into(), Value::Int(1))],
                values: vec![("NAME".into(), Value::Text("it's".into()))],
            },
            Change::Delete { table: t.clone(), key: vec![("ID".into(), Value::Int(2))] },
        ];
        let s = apply_script(&changes).sql;
        assert!(s.starts_with("EXECUTE IMMEDIATE $$\nBEGIN\n  BEGIN TRANSACTION;\n"));
        assert!(s.contains("  UPDATE DB.PUBLIC.T SET NAME = 'it''s' WHERE ID = 1;\n  IF (SQLROWCOUNT != 1) THEN"));
        assert!(s.contains("RETURN 'change 2 affected ' || SQLROWCOUNT || ' rows';"));
        assert!(
            s.contains("  COMMIT;\n  RETURN 'ok';\nEXCEPTION\n  WHEN OTHER THEN\n    ROLLBACK;\n    RAISE;\nEND;\n$$")
        );

        let changes = vec![Change::Insert { table: t, values: vec![("NAME".into(), Value::Text("a$$b".into()))] }];
        let s = apply_script(&changes).sql;
        assert!(s.starts_with("EXECUTE IMMEDIATE 'BEGIN\n"));
        assert!(s.contains("VALUES (''a$$b'')"));
        assert!(s.ends_with("END;\n'"));
    }

    #[test]
    fn extra() {
        assert_eq!(
            parse_extra("timeout=60; TIMEZONE = UTC;;bad"),
            vec![("timeout".into(), "60".into()), ("TIMEZONE".into(), "UTC".into())]
        );
    }
}
