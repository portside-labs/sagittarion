//! T-SQL text helpers: statement classification and server error mapping.

use sag_core::DbError;

/// Words of a statement outside comments, string literals and quoted identifiers, upper-cased, in order.
/// `limit` stops early once that many words were found.
pub fn words(sql: &str, limit: usize) -> Vec<String> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() && out.len() < limit {
        let c = b[i];
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            // T-SQL block comments nest.
            let mut depth = 0usize;
            while i < b.len() {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == b'\'' || c == b'"' || c == b'[' {
            let close = if c == b'[' { b']' } else { c };
            i += 1;
            while i < b.len() {
                if b[i] == close {
                    if b.get(i + 1) == Some(&close) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else if c.is_ascii_alphabetic() || c == b'_' || c == b'@' || c == b'#' {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'@' | b'#' | b'$')) {
                i += 1;
            }
            // `N'…'` is a string literal, not a word.
            if i - s == 1 && (c == b'N' || c == b'n') && b.get(i) == Some(&b'\'') {
                continue;
            }
            out.push(sql[s..i].to_ascii_uppercase());
        } else if c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The first keyword of a statement.
pub fn first_keyword(sql: &str) -> String {
    words(sql, 1).into_iter().next().unwrap_or_default()
}

/// Words that mean a statement changes data or schema (or may: `EXEC` of an unknown procedure).
const WRITE_WORDS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "INTO",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "DENY",
    "BULK",
    "DBCC",
    "BACKUP",
    "RESTORE",
    "KILL",
    "SHUTDOWN",
    "RECONFIGURE",
    "ENABLE",
    "DISABLE",
    "UPDATETEXT",
    "WRITETEXT",
    "CHECKPOINT",
    "RENAME",
    "OPENROWSET",
    "OPENQUERY",
    "OPENDATASOURCE",
    "SEND",
    "RECEIVE",
    "MOVE",
];

/// System procedures that only read.
const READ_PROCS: &[&str] = &[
    "SP_HELP",
    "SP_HELPTEXT",
    "SP_HELPINDEX",
    "SP_HELPDB",
    "SP_HELPCONSTRAINT",
    "SP_HELPTRIGGER",
    "SP_HELPUSER",
    "SP_HELPROLE",
    "SP_HELPLOGINS",
    "SP_WHO",
    "SP_WHO2",
    "SP_COLUMNS",
    "SP_TABLES",
    "SP_STORED_PROCEDURES",
    "SP_DATABASES",
    "SP_LOCK",
    "SP_SPACEUSED",
    "SP_SERVER_INFO",
    "SP_DESCRIBE_FIRST_RESULT_SET",
    "SP_PKEYS",
    "SP_FKEYS",
    "SP_STATISTICS",
    "SP_DEPENDS",
];

/// Whether a statement may write. Deliberately strict: used to refuse statements on read-only connections,
/// and to decide whether a result may be abandoned half-read.
pub fn is_write(sql: &str) -> bool {
    let w = words(sql, usize::MAX);
    let mut i = 0;
    while i < w.len() {
        let word = w[i].as_str();
        if word == "EXEC" || word == "EXECUTE" {
            // `EXEC sp_help …` reads; anything else may write. `EXEC (@sql)` is dynamic: a write.
            let mut j = i + 1;
            // `master.sys.sp_who`, `dbo.sp_help`: skip the qualifiers.
            while matches!(w.get(j).map(String::as_str), Some("MASTER" | "SYS" | "DBO")) {
                j += 1;
            }
            let name = w.get(j).map(String::as_str).unwrap_or("");
            if !READ_PROCS.contains(&name) {
                return true;
            }
            i = j + 1;
            continue;
        }
        if word.starts_with("SP_") || word.starts_with("XP_") {
            // A bare procedure call at the start of a batch runs it.
            if i == 0 && !READ_PROCS.contains(&word) {
                return true;
            }
        }
        if WRITE_WORDS.contains(&word) {
            return true;
        }
        i += 1;
    }
    false
}

/// `SET` options that stay with the session.
const SESSION_OPTIONS: &[&str] = &[
    "NOCOUNT",
    "XACT_ABORT",
    "IMPLICIT_TRANSACTIONS",
    "TRANSACTION",
    "LANGUAGE",
    "DATEFORMAT",
    "DATEFIRST",
    "LOCK_TIMEOUT",
    "DEADLOCK_PRIORITY",
    "IDENTITY_INSERT",
    "ROWCOUNT",
    "TEXTSIZE",
    "ARITHABORT",
    "ARITHIGNORE",
    "ANSI_NULLS",
    "ANSI_PADDING",
    "ANSI_WARNINGS",
    "ANSI_NULL_DFLT_ON",
    "ANSI_NULL_DFLT_OFF",
    "ANSI_DEFAULTS",
    "QUOTED_IDENTIFIER",
    "CONCAT_NULL_YIELDS_NULL",
    "NUMERIC_ROUNDABORT",
    "CURSOR_CLOSE_ON_COMMIT",
    "CONTEXT_INFO",
    "STATISTICS",
    "SHOWPLAN_ALL",
    "SHOWPLAN_TEXT",
    "SHOWPLAN_XML",
    "NOEXEC",
    "FMTONLY",
    "PARSEONLY",
    "FORCEPLAN",
    "QUERY_GOVERNOR_COST_LIMIT",
];

/// Whether a statement leaves state in the session that re-opening the connection would lose: a transaction,
/// temporary tables, `SET` options, an impersonation, session context, an opened key.
pub fn keeps_session_state(sql: &str) -> bool {
    let w = words(sql, usize::MAX);
    w.iter().enumerate().any(|(i, word)| {
        let next = w.get(i + 1).map(String::as_str).unwrap_or("");
        match word.as_str() {
            "BEGIN" => matches!(next, "TRAN" | "TRANSACTION" | "DISTRIBUTED"),
            "SET" => SESSION_OPTIONS.contains(&next),
            "EXEC" | "EXECUTE" => next == "AS",
            "OPEN" => matches!(next, "SYMMETRIC" | "MASTER"),
            "SETUSER" | "SP_SET_SESSION_CONTEXT" => true,
            w => w.starts_with('#'),
        }
    })
}

/// Statements whose row count is worth showing.
pub fn is_dml(sql: &str) -> bool {
    let w = words(sql, 64);
    match w.first().map(String::as_str) {
        Some("INSERT" | "UPDATE" | "DELETE" | "MERGE") => true,
        Some("WITH") => w.iter().any(|x| matches!(x.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE")),
        _ => false,
    }
}

/// A procedure call, whose last statement's row count is worth showing.
pub fn is_exec(sql: &str) -> bool {
    matches!(first_keyword(sql).as_str(), "EXEC" | "EXECUTE")
}

/// 1-based character position of the first non-blank character of 1-based `line` in `sql`.
pub fn line_position(sql: &str, line: u32) -> Option<usize> {
    if line == 0 {
        return None;
    }
    let mut chars_before = 0usize;
    for (n, l) in sql.split('\n').enumerate() {
        if n as u32 + 1 == line {
            let indent = l.chars().take_while(|c| c.is_whitespace()).count();
            let len = l.chars().count();
            return Some(chars_before + indent.min(len.saturating_sub(1)) + 1);
        }
        chars_before += l.chars().count() + 1;
    }
    None
}

/// A server error as the app shows it: the message, the number as the code, and SSMS's `Msg … Line …` header.
pub fn server_error(e: &tiberius::error::TokenError, sql: &str) -> DbError {
    let mut detail = format!("Msg {}, Level {}, State {}", e.code(), e.class(), e.state());
    if !e.procedure().is_empty() {
        detail.push_str(&format!(", Procedure {}", e.procedure()));
    }
    detail.push_str(&format!(", Line {}", e.line()));
    let mut d = DbError::new(e.message().to_string()).with_code(e.code().to_string());
    d.detail = Some(detail);
    // Inside a procedure the line is the procedure's, not the batch's.
    if e.procedure().is_empty() {
        d.position = line_position(sql, e.line());
    }
    if e.code() == 18456 {
        d.hint = Some("Check the user name and password, and that SQL Server authentication is enabled.".into());
    }
    d
}

/// Maps a driver error, keeping server errors structured.
pub fn map_error(e: tiberius::error::Error, sql: &str) -> anyhow::Error {
    use tiberius::error::Error as E;
    match e {
        E::Server(t) => server_error(&t, sql).into(),
        E::Tls(m) => anyhow::anyhow!(
            "TLS handshake with SQL Server failed: {m}\nSet the CA certificate, choose TLS \"Require\", or tick \"Trust the \
             server certificate\" for a self-signed server certificate."
        ),
        E::Io { message, .. } => anyhow::anyhow!("Connection to SQL Server failed: {message}"),
        other => anyhow::anyhow!("SQL Server: {other}"),
    }
}

/// Errors after which the connection cannot be trusted.
pub fn is_fatal(e: &tiberius::error::Error) -> bool {
    use tiberius::error::Error as E;
    match e {
        E::Server(t) => t.class() >= 20,
        E::Io { .. } | E::Protocol(_) | E::Tls(_) | E::Routing { .. } | E::Utf8 | E::Utf16 => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_writes() {
        assert!(!is_write("select * from t"));
        assert!(!is_write("SELECT [into], 'delete' FROM t -- update\n/* insert /* nested */ drop */"));
        assert!(is_write("select a into #t from b"));
        assert!(is_write("WITH x AS (SELECT 1 AS a) UPDATE t SET a = 1"));
        assert!(!is_write("WITH x AS (SELECT 1 AS a) SELECT * FROM x"));
        assert!(is_write("insert t values (1)"));
        assert!(is_write("exec dbo.do_things"));
        assert!(!is_write("EXEC sp_help 'dbo.t'"));
        assert!(!is_write("exec sys.sp_who2"));
        assert!(is_write("sp_rename 'a', 'b'"));
        assert!(!is_write("sp_who"));
        assert!(!is_write("BEGIN TRANSACTION"));
        assert!(!is_write("SET NOCOUNT ON"));
        assert!(!is_write("DECLARE @x int = 1; SELECT @x"));
        assert!(is_write("DECLARE @x int = 1 UPDATE t SET a = @x"));
        assert!(!is_write("SELECT N'drop table x'"));
        assert!(!is_write("SELECT update_date, @update FROM t"));
        assert!(is_write("TRUNCATE TABLE t"));
        assert!(is_write("ALTER INDEX ALL ON t REBUILD"));
    }

    #[test]
    fn session_state() {
        assert!(keeps_session_state("SELECT * FROM #t"));
        assert!(keeps_session_state("select * into ##g from t"));
        assert!(keeps_session_state("SET NOCOUNT ON; SELECT 1"));
        assert!(keeps_session_state("set transaction isolation level snapshot"));
        assert!(keeps_session_state("BEGIN TRAN"));
        assert!(keeps_session_state("EXECUTE AS USER = 'x'"));
        assert!(keeps_session_state("EXEC sp_set_session_context N'k', 1"));
        assert!(!keeps_session_state("UPDATE t SET a = 1"));
        assert!(!keeps_session_state("SELECT '#x', [#y] FROM t -- #z"));
        assert!(!keeps_session_state("BEGIN SELECT 1 END"));
        assert!(!keeps_session_state("DECLARE @x int = 1; SELECT @x"));
    }

    #[test]
    fn dml_and_keywords() {
        assert!(is_dml("  -- c\n delete from t"));
        assert!(is_dml("with c as (select 1 a) merge t using c on 1=0 when not matched then insert (a) values (c.a);"));
        assert!(!is_dml("select 1"));
        assert!(is_exec("EXECUTE p"));
        assert_eq!(first_keyword("/* x */ select 1"), "SELECT");
        assert_eq!(words("SELECT N'a' AS [b c], 1.5e3 FROM t", 10), vec!["SELECT", "AS", "FROM", "T"]);
    }

    #[test]
    fn positions() {
        assert_eq!(line_position("select 1", 1), Some(1));
        assert_eq!(line_position("select 1\n  frm x", 2), Some(12));
        assert_eq!(line_position("é\nx", 2), Some(3));
        assert_eq!(line_position("select 1", 3), None);
    }
}
