//! Splitting scripts into statements.
//!
//! The splitter understands each dialect's strings, quoted identifiers and comments, PostgreSQL dollar
//! quoting and nested comments, MySQL `DELIMITER`, T-SQL `GO`, and `BEGIN … END` bodies of triggers and
//! routines, so semicolons inside any of those do not end a statement. MongoDB commands split on `;` or at
//! a new `db.` line; Redis commands are one per line.

use std::ops::Range;

use crate::dialect::Dialect;

/// A statement's byte range in the script, without surrounding whitespace or its terminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub range: Range<usize>,
}

impl Statement {
    pub fn text<'a>(&self, script: &'a str) -> &'a str {
        &script[self.range.clone()]
    }
}

/// Splits `script` into statements, leaving out ones that are only comments or whitespace.
pub fn split(script: &str, dialect: Dialect) -> Vec<Statement> {
    let raw = match dialect {
        Dialect::Redis => split_lines(script),
        Dialect::Mongo => split_mongo(script),
        _ => split_sql(script, dialect),
    };
    raw.into_iter()
        .filter_map(|r| {
            let (s, e) = trim_range(script, r.start, r.end);
            if s < e && !is_blank(&script[s..e], dialect) { Some(Statement { range: s..e }) } else { None }
        })
        .collect()
}

/// The statements to run for a press of Run at `cursor`: the block of non-blank lines around it (or the
/// block above when the cursor is on a blank line), split into statements.
pub fn block_at(script: &str, cursor: usize) -> Option<Range<usize>> {
    let cursor = cursor.min(script.len());
    // Line starts.
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    for (i, b) in script.bytes().enumerate() {
        if b == b'\n' {
            lines.push((start, i));
            start = i + 1;
        }
    }
    lines.push((start, script.len()));
    let blank = |i: usize| script[lines[i].0..lines[i].1].trim().is_empty();
    let mut cur = lines.iter().position(|&(_, e)| cursor <= e).unwrap_or(lines.len() - 1);
    if blank(cur) {
        let mut up = cur;
        while up > 0 && blank(up) {
            up -= 1;
        }
        if !blank(up) {
            cur = up;
        } else {
            let mut down = cur;
            while down < lines.len() - 1 && blank(down) {
                down += 1;
            }
            if blank(down) {
                return None;
            }
            cur = down;
        }
    }
    let (mut a, mut b) = (cur, cur);
    while a > 0 && !blank(a - 1) {
        a -= 1;
    }
    while b < lines.len() - 1 && !blank(b + 1) {
        b += 1;
    }
    Some(lines[a].0..lines[b].1)
}

/// `block` (from [`block_at`]) widened so a routine whose body has blank lines in it runs whole: any
/// `CREATE PROCEDURE`, `FUNCTION`, `TRIGGER` or `EVENT` statement that the block cuts into is taken in full.
pub fn widen_to_routines(script: &str, block: Range<usize>, dialect: Dialect) -> Range<usize> {
    if !dialect.is_sql() {
        return block;
    }
    let mut r = block.clone();
    for s in split(script, dialect) {
        if s.range.end <= block.start {
            continue;
        }
        if s.range.start >= block.end {
            break;
        }
        let cut = s.range.start < block.start || s.range.end > block.end;
        if cut && has_body(s.text(script), dialect) {
            r.start = r.start.min(s.range.start);
            r.end = r.end.max(s.range.end);
        }
    }
    r
}

/// True when the text holds nothing but whitespace and comments.
pub fn is_blank(sql: &str, dialect: Dialect) -> bool {
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() || c == b';' {
            i += 1;
        } else if (c == b'-' && b.get(i + 1) == Some(&b'-'))
            || (c == b'#' && matches!(dialect, Dialect::MySql | Dialect::Redis))
            || (c == b'/' && b.get(i + 1) == Some(&b'/') && matches!(dialect, Dialect::Mongo | Dialect::Snowflake))
        {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            match sql[i + 2..].find("*/") {
                Some(p) => i = i + 2 + p + 2,
                None => return true,
            }
        } else {
            return false;
        }
    }
    true
}

fn trim_range(s: &str, mut a: usize, mut b: usize) -> (usize, usize) {
    let bytes = s.as_bytes();
    while a < b && bytes[a].is_ascii_whitespace() {
        a += 1;
    }
    while b > a && bytes[b - 1].is_ascii_whitespace() {
        b -= 1;
    }
    (a, b)
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

fn split_sql(s: &str, dialect: Dialect) -> Vec<Range<usize>> {
    let b = s.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut stmt_start = 0;
    let mut i = 0;
    let mut delimiter: Vec<u8> = b";".to_vec();
    // BEGIN…END / CASE…END depth.
    let mut depth: i32 = 0;
    // First words of the current statement, upper-cased, to recognise routine bodies.
    let mut head: Vec<String> = Vec::new();
    let mut prev_word = String::new();
    let mut at_line_start = true;
    // T-SQL: `CREATE PROCEDURE` and the like take the rest of their batch (up to `GO`) as their body.
    let mut to_go = false;

    let backslash_strings = matches!(dialect, Dialect::MySql | Dialect::ClickHouse | Dialect::Snowflake);
    let hash_comments = matches!(dialect, Dialect::MySql);
    let slash_comments = matches!(dialect, Dialect::Snowflake);
    let nested_comments = matches!(dialect, Dialect::Postgres | Dialect::DuckDb);
    let dollar_quotes = matches!(dialect, Dialect::Postgres | Dialect::DuckDb | Dialect::Snowflake);
    let brackets = matches!(dialect, Dialect::TSql | Dialect::Sqlite);
    let backticks = matches!(dialect, Dialect::MySql | Dialect::Sqlite | Dialect::ClickHouse | Dialect::Generic);

    while i < n {
        let c = b[i];

        // Line-start directives.
        if at_line_start {
            let line_end = memchr::memchr(b'\n', &b[i..]).map(|p| i + p).unwrap_or(n);
            let line = s[i..line_end].trim();
            if dialect == Dialect::MySql && line.len() > 9 && line[..9].eq_ignore_ascii_case("DELIMITER") {
                let d = line[9..].trim();
                if !d.is_empty() {
                    out.push(stmt_start..i);
                    delimiter = d.as_bytes().to_vec();
                    i = line_end;
                    stmt_start = i;
                    depth = 0;
                    head.clear();
                    continue;
                }
            }
            if dialect == Dialect::TSql {
                let mut parts = line.split_whitespace();
                if parts.next().is_some_and(|w| w.eq_ignore_ascii_case("GO"))
                    && parts.next().is_none_or(|w| w.chars().all(|c| c.is_ascii_digit()))
                    && parts.next().is_none()
                {
                    out.push(stmt_start..i);
                    i = line_end;
                    stmt_start = i;
                    depth = 0;
                    head.clear();
                    to_go = false;
                    continue;
                }
            }
        }
        at_line_start = false;

        match c {
            b'\n' => {
                at_line_start = true;
                i += 1;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = memchr::memchr(b'\n', &b[i..]).map(|p| i + p).unwrap_or(n);
            }
            b'#' if hash_comments => {
                i = memchr::memchr(b'\n', &b[i..]).map(|p| i + p).unwrap_or(n);
            }
            b'/' if slash_comments && b.get(i + 1) == Some(&b'/') => {
                i = memchr::memchr(b'\n', &b[i..]).map(|p| i + p).unwrap_or(n);
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut d = 1;
                i += 2;
                while i < n && d > 0 {
                    if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                        d -= 1;
                        i += 2;
                    } else if nested_comments && b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                        d += 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                // PostgreSQL E'' strings take backslash escapes.
                let escapes = backslash_strings
                    || (dialect == Dialect::Postgres
                        && i > 0
                        && (b[i - 1] == b'E' || b[i - 1] == b'e')
                        && (i < 2 || !is_word_byte(b[i - 2])));
                i = skip_quoted(b, i, b'\'', escapes);
            }
            b'"' => i = skip_quoted(b, i, b'"', backslash_strings && dialect == Dialect::MySql),
            b'`' if backticks => i = skip_quoted(b, i, b'`', false),
            b'[' if brackets => {
                i = memchr::memchr(b']', &b[i + 1..]).map(|p| i + 1 + p + 1).unwrap_or(n);
            }
            b'$' if dollar_quotes => {
                // $tag$ … $tag$ (tag may be empty). Not a positional parameter like $1.
                let rest = &b[i + 1..];
                let tag_len = rest.iter().take_while(|&&x| x.is_ascii_alphanumeric() || x == b'_').count();
                if rest.get(tag_len) == Some(&b'$') && !(tag_len > 0 && rest[0].is_ascii_digit()) {
                    let tag = &b[i..i + tag_len + 2];
                    let body_start = i + tag_len + 2;
                    i = memchr::memmem::find(&b[body_start..], tag).map(|p| body_start + p + tag.len()).unwrap_or(n);
                } else {
                    i += 1;
                }
            }
            _ if is_word_byte(c) && !c.is_ascii_digit() => {
                let start = i;
                while i < n && is_word_byte(b[i]) {
                    i += 1;
                }
                let word = s[start..i].to_ascii_uppercase();
                if head.len() < 8 {
                    head.push(word.clone());
                    if dialect == Dialect::TSql && !to_go {
                        to_go = tsql_batch_body(&head);
                    }
                }
                let routine = head.first().is_some_and(|w| w == "CREATE")
                    && head.iter().any(|w| matches!(w.as_str(), "TRIGGER" | "PROCEDURE" | "FUNCTION" | "EVENT"));
                match word.as_str() {
                    "BEGIN" => {
                        let next = next_word(s, i);
                        let is_tx = matches!(
                            next.as_deref(),
                            Some("TRANSACTION")
                                | Some("TRAN")
                                | Some("WORK")
                                | Some("DEFERRED")
                                | Some("IMMEDIATE")
                                | Some("EXCLUSIVE")
                                | Some("DISTRIBUTED")
                                | Some("ISOLATION")
                        ) || next.is_none();
                        let block = match dialect {
                            Dialect::TSql => !is_tx,
                            _ => routine && !(head.len() == 1),
                        };
                        if block {
                            depth += 1;
                        }
                    }
                    "CASE" if prev_word != "END" => {
                        if depth > 0 || routine {
                            depth += 1;
                        }
                    }
                    "END" if depth > 0 => {
                        let next = next_word(s, i);
                        if !matches!(
                            next.as_deref(),
                            Some("IF") | Some("LOOP") | Some("WHILE") | Some("REPEAT") | Some("FOR")
                        ) {
                            depth -= 1;
                        }
                    }
                    _ => {}
                }
                prev_word = word;
            }
            _ => {
                if depth == 0 && !to_go && b[i..].starts_with(&delimiter) {
                    out.push(stmt_start..i);
                    i += delimiter.len();
                    stmt_start = i;
                    head.clear();
                    prev_word.clear();
                } else {
                    i += 1;
                }
            }
        }
    }
    out.push(stmt_start..n);
    out
}

/// The next word after `i`, upper-cased, skipping whitespace (not comments).
fn next_word(s: &str, mut i: usize) -> Option<String> {
    let b = s.as_bytes();
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    while i < b.len() && is_word_byte(b[i]) {
        i += 1;
    }
    if i > start { Some(s[start..i].to_ascii_uppercase()) } else { None }
}

/// True when a T-SQL statement starting with `head` creates or alters a module, whose body is the rest of
/// the batch: `CREATE [OR ALTER] PROCEDURE | PROC | FUNCTION | TRIGGER | VIEW`, `ALTER PROCEDURE` and so on.
fn tsql_batch_body(head: &[String]) -> bool {
    let module = |w: &String| matches!(w.as_str(), "PROC" | "PROCEDURE" | "FUNCTION" | "TRIGGER" | "VIEW");
    match head {
        [c, w] => (c == "CREATE" || c == "ALTER") && module(w),
        [c, o, a, w] => c == "CREATE" && o == "OR" && a == "ALTER" && module(w),
        _ => false,
    }
}

/// True when `stmt` creates or alters a routine, trigger or event (or, in T-SQL, a view): statements with
/// bodies, which may have blank lines in them.
fn has_body(stmt: &str, dialect: Dialect) -> bool {
    let mut words = Vec::new();
    let b = stmt.as_bytes();
    let mut i = 0;
    while i < b.len() && words.len() < 8 {
        if b[i] == b'-' && b.get(i + 1) == Some(&b'-') {
            i = memchr::memchr(b'\n', &b[i..]).map(|p| i + p).unwrap_or(b.len());
        } else if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            i = memchr::memmem::find(&b[i + 2..], b"*/").map(|p| i + 2 + p + 2).unwrap_or(b.len());
        } else if is_word_byte(b[i]) {
            let start = i;
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            words.push(stmt[start..i].to_ascii_uppercase());
        } else if b[i] == b'(' {
            break;
        } else {
            i += 1;
        }
    }
    matches!(words.first().map(String::as_str), Some("CREATE" | "ALTER"))
        && words.iter().skip(1).any(|w| {
            matches!(w.as_str(), "PROCEDURE" | "PROC" | "FUNCTION" | "TRIGGER" | "EVENT")
                || (dialect == Dialect::TSql && w == "VIEW")
        })
}

/// Index just past the closing quote of the quoted run starting at `i`.
fn skip_quoted(b: &[u8], i: usize, q: u8, backslash: bool) -> usize {
    let n = b.len();
    let mut j = i + 1;
    while j < n {
        let c = b[j];
        if backslash && c == b'\\' {
            j += 2;
            continue;
        }
        if c == q {
            if b.get(j + 1) == Some(&q) {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    n
}

fn split_mongo(s: &str) -> Vec<Range<usize>> {
    let b = s.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth: i32 = 0;
    let mut i = 0;
    while i < n {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                i = memchr::memchr(b'\n', &b[i..]).map(|p| i + p).unwrap_or(n);
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = memchr::memmem::find(&b[i + 2..], b"*/").map(|p| i + 2 + p + 2).unwrap_or(n);
            }
            q @ (b'\'' | b'"' | b'`') => i = skip_quoted(b, i, q, true),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1;
            }
            b';' if depth <= 0 => {
                out.push(start..i);
                i += 1;
                start = i;
                depth = 0;
            }
            b'\n' if depth <= 0 => {
                // A new command on the next line ends this one.
                let rest = s[i + 1..].trim_start();
                let starts_command = ["db.", "db[", "use ", "show ", "sh.", "rs."].iter().any(|p| rest.starts_with(p));
                if starts_command && !s[start..i].trim().is_empty() && !s[start..i].trim_end().ends_with('.') {
                    out.push(start..i);
                    start = i + 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    out.push(start..n);
    out
}

fn split_lines(s: &str) -> Vec<Range<usize>> {
    let b = s.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < n {
        match b[i] {
            q @ (b'\'' | b'"') => i = skip_quoted(b, i, q, q == b'"'),
            b'\n' => {
                out.push(start..i);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    out.push(start..n);
    // Comment lines are dropped by `is_blank`.
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(s: &str, d: Dialect) -> Vec<String> {
        split(s, d).iter().map(|st| st.text(s).to_string()).collect()
    }

    #[test]
    fn basic() {
        assert_eq!(texts("select 1; select 2;", Dialect::Postgres), vec!["select 1", "select 2"]);
        assert_eq!(texts("  select ';' ;\n-- c;\nselect 2", Dialect::Postgres), vec!["select ';'", "-- c;\nselect 2"]);
        assert_eq!(texts("-- only a comment;\n", Dialect::Postgres), Vec::<String>::new());
    }

    #[test]
    fn dollar_quotes_and_nested_comments() {
        let s = "create function f() returns int as $$ select 1; $$ language sql; /* a /* b; */ c; */ select 2";
        assert_eq!(texts(s, Dialect::Postgres).len(), 2);
        let s = "select $1; select 'x'";
        assert_eq!(texts(s, Dialect::Postgres), vec!["select $1", "select 'x'"]);
        let s = "do $body$ begin raise notice 'a;'; end $body$; select 1";
        assert_eq!(texts(s, Dialect::Postgres).len(), 2);
    }

    #[test]
    fn sqlite_trigger_body() {
        let s = "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE b SET x = 1; INSERT INTO c VALUES (CASE WHEN 1 THEN 2 END); END; SELECT 1;";
        let t = texts(s, Dialect::Sqlite);
        assert_eq!(t.len(), 2, "{t:?}");
        assert!(t[0].ends_with("END"));
    }

    #[test]
    fn begin_transaction_is_not_a_block() {
        let s = "BEGIN; UPDATE a SET x = 1; COMMIT;";
        assert_eq!(texts(s, Dialect::Sqlite).len(), 3);
        assert_eq!(texts(s, Dialect::Postgres).len(), 3);
        assert_eq!(texts("BEGIN TRANSACTION; SELECT 1; COMMIT", Dialect::TSql).len(), 3);
    }

    #[test]
    fn mysql_delimiter_and_strings() {
        let s = "select 'a\\';b';\nDELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; END //\nDELIMITER ;\nselect 2;";
        let t = texts(s, Dialect::MySql);
        assert_eq!(t.len(), 3, "{t:?}");
        assert_eq!(t[1], "CREATE PROCEDURE p() BEGIN SELECT 1; END");
        assert_eq!(texts("select 1 # c;\n; select 2", Dialect::MySql).len(), 2);
    }

    #[test]
    fn mysql_procedure_with_if() {
        let s = "CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; END IF; SELECT 2; END; SELECT 3";
        let t = texts(s, Dialect::MySql);
        assert_eq!(t.len(), 2, "{t:?}");
    }

    #[test]
    fn tsql_go() {
        let s = "select 1\nGO\nselect [a;b] from t\ngo 2\nselect 3";
        assert_eq!(texts(s, Dialect::TSql), vec!["select 1", "select [a;b] from t", "select 3"]);
        let s = "IF 1=1 BEGIN SELECT 1; SELECT 2; END; SELECT 3";
        assert_eq!(texts(s, Dialect::TSql).len(), 2);
    }

    #[test]
    fn mongo() {
        let s = "db.users.find({a: ';'})\ndb.orders.aggregate([\n  {$match: {x: 1}}\n])\ndb.c.countDocuments({})";
        let t = texts(s, Dialect::Mongo);
        assert_eq!(t.len(), 3, "{t:?}");
        let s = "db.users\n  .find({})\n  .limit(5); db.x.find()";
        assert_eq!(texts(s, Dialect::Mongo).len(), 2);
    }

    #[test]
    fn redis() {
        let s = "SET a \"multi\nline\"\n# comment\nGET a\n\n";
        assert_eq!(texts(s, Dialect::Redis), vec!["SET a \"multi\nline\"", "GET a"]);
    }

    #[test]
    fn blocks() {
        let s = "select 1;\nselect 2;\n\n\nselect 3;";
        assert_eq!(&s[block_at(s, 0).unwrap()], "select 1;\nselect 2;");
        assert_eq!(&s[block_at(s, s.len()).unwrap()], "select 3;");
        // On a blank line: the block above.
        assert_eq!(&s[block_at(s, 21).unwrap()], "select 1;\nselect 2;");
        assert_eq!(block_at("\n\n", 1), None);
    }

    #[test]
    fn tsql_modules_take_their_batch() {
        let s = "CREATE PROCEDURE dbo.p AS\nSET NOCOUNT ON;\nSELECT 1;\nSELECT 2;\nGO\nEXEC dbo.p; SELECT 3";
        assert_eq!(
            texts(s, Dialect::TSql),
            vec!["CREATE PROCEDURE dbo.p AS\nSET NOCOUNT ON;\nSELECT 1;\nSELECT 2;", "EXEC dbo.p", "SELECT 3"]
        );
        let s = "create or alter trigger t on x after insert as\nupdate x set a = 1; print 'done';";
        assert_eq!(texts(s, Dialect::TSql).len(), 1);
        // Not a module: a table with a column called view.
        assert_eq!(texts("CREATE TABLE t (view int); SELECT 1", Dialect::TSql).len(), 2);
    }

    #[test]
    fn run_block_widens_to_whole_routines() {
        let s = "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n\n  SELECT 2;\nEND;\n\nSELECT 3;\n\nSELECT 4\n\nSELECT 5";
        // The cursor in the second half of the body: the whole procedure.
        let at = s.find("SELECT 2").unwrap();
        let block = block_at(s, at).unwrap();
        let r = widen_to_routines(s, block, Dialect::MySql);
        let text = &s[r];
        assert!(text.starts_with("CREATE PROCEDURE") && text.ends_with("END;"), "{text:?}");
        // Plain statements stay as their blocks, even without a semicolon between them.
        let at = s.find("SELECT 4").unwrap();
        let block = block_at(s, at).unwrap();
        assert_eq!(&s[widen_to_routines(s, block, Dialect::MySql)], "SELECT 4");
        let at = s.find("SELECT 3").unwrap();
        let block = block_at(s, at).unwrap();
        assert_eq!(&s[widen_to_routines(s, block, Dialect::MySql)], "SELECT 3;");
    }
}
