//! Local SQLite files, on a bundled SQLite.
//!
//! Statements run on a blocking thread and stream straight from `sqlite3_step` into the columnar result
//! storage. Cancelling interrupts the running statement (`sqlite3_interrupt`). While a statement runs, the
//! sidebar reads through a second, read-only connection, so it never waits on a long query.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use parking_lot::Mutex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, InterruptHandle, OpenFlags};
use sag_core::*;

/// Names SQLite answers to for the rowid, in order of preference (a real column can shadow each).
const ROWID_NAMES: [&str; 3] = ["rowid", "oid", "_rowid_"];

/// Opens the SQLite file named by `config.path` (`:memory:` for a scratch database).
pub async fn open(config: &ConnectionConfig) -> anyhow::Result<Arc<dyn Driver>> {
    let path = config.path.trim().to_string();
    let read_only = config.read_only;
    let create = config.option_bool(opt::CREATE);
    let fks = config.option_bool(opt::FOREIGN_KEYS);
    let d = tokio::task::spawn_blocking(move || SqliteDriver::open(&path, read_only, create, fks)).await??;
    Ok(Arc::new(d))
}

pub struct SqliteDriver {
    path: String,
    memory: bool,
    read_only: bool,
    main: Arc<Mutex<Connection>>,
    interrupt: Arc<InterruptHandle>,
    /// Read-only connection for metadata while `main` is busy. Opened on first use.
    meta: Arc<Mutex<Option<Connection>>>,
    in_tx: Arc<AtomicBool>,
    info: ServerInfo,
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return Path::new(&home).join(rest).to_string_lossy().into_owned();
    }
    path.to_string()
}

fn open_conn(path: &str, read_only: bool, create: bool) -> anyhow::Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    flags |= if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else if create {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let conn = Connection::open_with_flags(path, flags).map_err(|e| db_error(e, None))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

impl SqliteDriver {
    pub fn open(path: &str, read_only: bool, create: bool, foreign_keys: bool) -> anyhow::Result<SqliteDriver> {
        if path.is_empty() {
            bail!("Choose a database file");
        }
        let memory = path == ":memory:" || path.starts_with("file::memory:");
        let path = if memory { path.to_string() } else { expand_home(path) };
        if !memory && !path.starts_with("file:") {
            let p = Path::new(&path);
            if p.is_dir() {
                bail!("{path} is a folder, not a database file");
            }
            if !p.exists() && (read_only || !create) {
                bail!("No such file: {path}");
            }
        }
        let conn = open_conn(&path, read_only, create)?;
        // Touch the file: a non-database file fails here rather than on the first query.
        let (version, journal, page_size, page_count, encoding): (String, String, i64, i64, String) = conn
            .query_row(
                "SELECT sqlite_version(), (SELECT journal_mode FROM pragma_journal_mode), \
                 (SELECT page_size FROM pragma_page_size), (SELECT page_count FROM pragma_page_count), \
                 (SELECT encoding FROM pragma_encoding)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(|e| anyhow::anyhow!("{path} is not a valid SQLite database: {e}"))?;
        if foreign_keys {
            conn.execute_batch("PRAGMA foreign_keys = ON")?;
        }
        if read_only {
            let _ = conn.execute_batch("PRAGMA query_only = ON");
        }
        let file_size = if memory { None } else { std::fs::metadata(&path).ok().map(|m| m.len()) };
        let mut details = vec![("Path".to_string(), path.clone())];
        if let Some(sz) = file_size {
            details.push(("File size".into(), format::bytes(sz)));
        }
        details.push((
            "Pages".into(),
            format!("{} × {}", format::group_digits(page_count as u64), format::bytes(page_size as u64)),
        ));
        details.push(("Journal mode".into(), journal));
        details.push(("Encoding".into(), encoding));
        if foreign_keys {
            details.push(("Foreign keys".into(), "Enforced".into()));
        }
        if read_only {
            details.push(("Mode".into(), "Read only".into()));
        }
        let name = if memory {
            "In-memory database".to_string()
        } else {
            Path::new(&path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| path.clone())
        };
        let info = ServerInfo {
            version: format!("SQLite {version}"),
            label: name.clone(),
            details,
            read_only,
            database: Some(name),
        };
        let interrupt = Arc::new(conn.get_interrupt_handle());
        Ok(SqliteDriver {
            path,
            memory,
            read_only,
            main: Arc::new(Mutex::new(conn)),
            interrupt,
            meta: Arc::new(Mutex::new(None)),
            in_tx: Arc::new(AtomicBool::new(false)),
            info,
        })
    }

    /// Runs `f` on a connection for metadata: the main one when it is idle (it sees attached databases, temp
    /// objects and the user's uncommitted changes), else a read-only second connection.
    async fn meta<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let main = self.main.clone();
        let meta = self.meta.clone();
        let path = self.path.clone();
        let separate_ok = !self.memory && !self.in_tx.load(Ordering::Acquire);
        tokio::task::spawn_blocking(move || {
            if let Some(c) = main.try_lock() {
                return f(&c);
            }
            if !separate_ok {
                return f(&main.lock());
            }
            let mut m = meta.lock();
            if m.is_none() {
                let c = open_conn(&path, true, false)?;
                *m = Some(c);
            }
            f(m.as_ref().unwrap())
        })
        .await?
    }

    async fn on_main<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let main = self.main.clone();
        let in_tx = self.in_tx.clone();
        tokio::task::spawn_blocking(move || {
            let c = main.lock();
            let r = f(&c);
            in_tx.store(!c.is_autocommit(), Ordering::Release);
            r
        })
        .await?
    }
}

/// Converts a SQLite error, pointing at the offending token when SQLite says where it is.
fn db_error(e: rusqlite::Error, _sql: Option<&str>) -> anyhow::Error {
    match e {
        rusqlite::Error::SqlInputError { error, msg, sql, offset } => {
            let position = usize::try_from(offset).ok().filter(|o| *o <= sql.len()).map(|o| {
                let o = (0..=o).rev().find(|i| sql.is_char_boundary(*i)).unwrap_or(0);
                sql[..o].chars().count() + 1
            });
            DbError { message: msg, code: Some(format!("{}", error.extended_code)), position, ..Default::default() }
                .into()
        }
        rusqlite::Error::SqliteFailure(err, msg) => {
            let message = msg.unwrap_or_else(|| err.to_string());
            DbError { message, code: Some(format!("{}", err.extended_code)), ..Default::default() }.into()
        }
        other => anyhow::Error::new(other),
    }
}

fn first_word(sql: &str) -> String {
    let mut s = sql.trim_start();
    // Skip leading comments.
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map(|x| x.1).unwrap_or("").trim_start();
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map(|x| x.1).unwrap_or("").trim_start();
        } else {
            break;
        }
    }
    s.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("").to_ascii_uppercase()
}

/// Runs one statement on `conn`, streaming its rows into `ctx`.
fn run_sql(conn: &Connection, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
    let t0 = Instant::now();
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(rusqlite::Error::MultipleStatement) => {
            // Several statements in one string: run them one by one.
            for st in split::split(sql, Dialect::Sqlite) {
                let text = st.text(sql);
                if !split::is_blank(text, Dialect::Sqlite) {
                    run_sql(conn, text, ctx)?;
                }
            }
            return Ok(());
        }
        Err(e) => return Err(db_error(e, Some(sql))),
    };
    if ctx.read_only && !stmt.readonly() {
        bail!("This connection is read only");
    }
    let n = stmt.column_count();
    if n == 0 {
        stmt.raw_execute().map_err(|e| db_error(e, Some(sql)))?;
        let verb = first_word(sql);
        let affected =
            matches!(verb.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH").then(|| conn.changes());
        let message = match verb.as_str() {
            "BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => Some(verb),
            _ => None,
        };
        ctx.done(affected, message, t0.elapsed());
        return Ok(());
    }

    // Column names, declared types and the table each column comes from.
    let decls: Vec<Option<String>> = stmt.columns().iter().map(|c| c.decl_type().map(str::to_string)).collect();
    let mut cols: Vec<ColumnMeta> = stmt
        .columns_with_metadata()
        .iter()
        .zip(&decls)
        .map(|(m, decl)| {
            let mut c = match decl {
                Some(d) => ColumnMeta::typed(m.name(), d.clone()),
                None => ColumnMeta::new(m.name(), "", ValueKind::Text),
            };
            if let (Some(t), Some(o)) = (m.table_name(), m.origin_name()) {
                let db = m.database_name().filter(|d| *d != "main");
                c.source = Some(ColumnSource { table: TableRef::new(db, t.to_string()), column: o.to_string() });
            }
            c
        })
        .collect();
    let bool_cols: Vec<bool> = cols.iter().map(|c| c.kind == ValueKind::Bool).collect();

    let mut rows = stmt.raw_query();
    let mut writer: Option<RowWriter> = None;
    let mut truncated = false;
    loop {
        let row = match rows.next() {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => {
                if let Some(w) = writer.take() {
                    w.finish(false);
                }
                if ctx.is_cancelled() {
                    bail!("Cancelled");
                }
                return Err(db_error(e, Some(sql)));
            }
        };
        let w = match writer.as_mut() {
            Some(w) => {
                if w.is_full() {
                    truncated = true;
                    break;
                }
                w
            }
            None => {
                // Expressions have no declared type: classify them by their first value.
                for (i, c) in cols.iter_mut().enumerate() {
                    if c.type_name.is_empty() {
                        c.kind = match row.get_ref_unwrap(i) {
                            ValueRef::Integer(_) => ValueKind::Int,
                            ValueRef::Real(_) => ValueKind::Float,
                            ValueRef::Blob(_) => ValueKind::Binary,
                            _ => ValueKind::Text,
                        };
                    }
                }
                writer = Some(ctx.rows(std::mem::take(&mut cols)));
                writer.as_mut().unwrap()
            }
        };
        for (i, &is_bool) in bool_cols.iter().enumerate() {
            let col = w.col(i);
            match row.get_ref_unwrap(i) {
                ValueRef::Null => col.push_null(),
                ValueRef::Integer(v) if is_bool && (v == 0 || v == 1) => col.push_bool(v == 1),
                ValueRef::Integer(v) => col.push_i64(v),
                ValueRef::Real(f) => col.push_f64(f),
                ValueRef::Text(t) => col.push_text_bytes(t),
                ValueRef::Blob(b) => col.push_bytes(b),
            }
        }
        if !w.end_row() && !w.is_full() {
            // Cancelled.
            break;
        }
    }
    match writer {
        Some(w) => w.finish(truncated),
        None => {
            // No rows: still show the (empty) result with its columns.
            ctx.rows(cols).finish(false);
        }
    }
    Ok(())
}

fn query_strings(conn: &Connection, sql: &str, params: &[&str]) -> anyhow::Result<Vec<Vec<Option<String>>>> {
    let mut stmt = conn.prepare(sql).map_err(|e| db_error(e, Some(sql)))?;
    let n = stmt.column_count();
    let p: Vec<&dyn rusqlite::ToSql> = params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let mut rows = stmt.query(p.as_slice())?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            v.push(match r.get_ref_unwrap(i) {
                ValueRef::Null => None,
                ValueRef::Integer(x) => Some(x.to_string()),
                ValueRef::Real(f) => Some(format::float_to_string(f)),
                ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => Some(format::bytes_to_hex(b)),
            });
        }
        out.push(v);
    }
    Ok(out)
}

fn q(s: &str) -> String {
    Dialect::Sqlite.quote_ident(s)
}

fn schema_of(t: &TableRef) -> String {
    t.schema.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "main".into())
}

fn trigger_timing(sql: &str) -> Option<String> {
    let words: Vec<&str> = sql.split_whitespace().collect();
    let is = |w: &str, k: &str| w.eq_ignore_ascii_case(k);
    let i = words.iter().position(|w| is(w, "BEFORE") || is(w, "AFTER") || is(w, "INSTEAD"))?;
    let end = words[i..].iter().position(|w| is(w, "ON")).map(|p| p + i)?;
    Some(
        words[i..end]
            .iter()
            .enumerate()
            .map(
                |(j, w)| {
                    if j == 0 || !w.chars().any(|c| c.is_lowercase()) { w.to_ascii_uppercase() } else { w.to_string() }
                },
            )
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn details(conn: &Connection, t: &TableRef) -> anyhow::Result<TableDetails> {
    let db = schema_of(t);
    let rows = query_strings(
        conn,
        &format!(
            "SELECT type, sql, name FROM {}.sqlite_schema WHERE name = ?1 COLLATE NOCASE AND type IN ('table','view')",
            q(&db)
        ),
        &[&t.name],
    )?;
    let Some(r) = rows.first() else { bail!("No such table or view: {}", t.display()) };
    let typ = r[0].clone().unwrap_or_default();
    let sql = r[1].clone().unwrap_or_default();
    let name = r[2].clone().unwrap_or_else(|| t.name.clone());
    let up = sql.to_ascii_uppercase();
    let is_view = typ == "view";
    let is_virtual = up.starts_with("CREATE VIRTUAL TABLE");
    let without_rowid = up.contains("WITHOUT ROWID");
    let mut d = TableDetails {
        table: TableRef::new((db != "main").then_some(db.as_str()), name.clone()),
        kind: Some(if is_view { ObjectKind::View } else { ObjectKind::Table }),
        ..Default::default()
    };
    let cols = query_strings(
        conn,
        &format!("SELECT cid, name, type, \"notnull\", dflt_value, pk, hidden FROM {}.pragma_table_xinfo(?1)", q(&db)),
        &[&name],
    )
    .or_else(|_| {
        query_strings(
            conn,
            &format!("SELECT cid, name, type, \"notnull\", dflt_value, pk, 0 FROM {}.pragma_table_info(?1)", q(&db)),
            &[&name],
        )
    })?;
    let mut pk: Vec<(u32, String)> = Vec::new();
    for c in cols {
        let g = |i: usize| c.get(i).cloned().flatten();
        let hidden: i64 = g(6).and_then(|s| s.parse().ok()).unwrap_or(0);
        if hidden == 1 {
            continue;
        }
        let cname = g(1).unwrap_or_default();
        let data_type = g(2).unwrap_or_default();
        let pkpos: u32 = g(5).and_then(|s| s.parse().ok()).unwrap_or(0);
        if pkpos > 0 {
            pk.push((pkpos, cname.clone()));
        }
        let generated = hidden == 2 || hidden == 3;
        let mut extra = None;
        if generated {
            extra = Some(if hidden == 3 { "generated (stored)" } else { "generated (virtual)" }.to_string());
        } else if pkpos > 0 && data_type.eq_ignore_ascii_case("INTEGER") && !without_rowid {
            extra = Some(
                if up.contains("AUTOINCREMENT") { "rowid alias, autoincrement" } else { "rowid alias" }.to_string(),
            );
        }
        d.columns.push(ColumnInfo {
            kind: ValueKind::from_type_name(&data_type),
            name: cname,
            data_type,
            nullable: g(3).as_deref() != Some("1") && pkpos == 0,
            default: g(4),
            pk: (pkpos > 0).then_some(pkpos),
            extra,
            read_only: generated,
            comment: None,
        });
    }
    pk.sort();
    d.primary_key = pk.into_iter().map(|(_, n)| n).collect();
    if !is_view && !without_rowid && !is_virtual {
        d.rowid = ROWID_NAMES
            .iter()
            .find(|r| !d.columns.iter().any(|c| c.name.eq_ignore_ascii_case(r)))
            .map(|s| s.to_string());
    }
    if without_rowid {
        d.extra.push(("Rowid".into(), "WITHOUT ROWID".into()));
    }
    if up.contains(") STRICT") || up.ends_with(" STRICT") || up.contains(" STRICT,") {
        d.extra.push(("Typing".into(), "STRICT".into()));
    }
    if is_virtual {
        let module = sql
            .split_whitespace()
            .skip_while(|w| !w.eq_ignore_ascii_case("USING"))
            .nth(1)
            .unwrap_or("")
            .split('(')
            .next()
            .unwrap_or("");
        d.extra.push(("Virtual table".into(), module.to_string()));
    }

    let mut ddl = format!("{};", sql.trim_end_matches(';'));
    if !is_view {
        let idx = query_strings(
            conn,
            &format!(
                "SELECT name, \"unique\", origin, partial FROM {}.pragma_index_list(?1) ORDER BY seq DESC",
                q(&db)
            ),
            &[&name],
        )?;
        for r in idx {
            let iname = r[0].clone().unwrap_or_default();
            let cols = query_strings(
                conn,
                &format!("SELECT cid, name FROM {}.pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno", q(&db)),
                &[&iname],
            )?;
            let columns = cols
                .into_iter()
                .map(|c| match c[0].as_deref() {
                    Some("-2") => "<expression>".to_string(),
                    Some("-1") => "rowid".to_string(),
                    _ => c[1].clone().unwrap_or_default(),
                })
                .collect();
            let def = query_strings(
                conn,
                &format!("SELECT sql FROM {}.sqlite_schema WHERE type = 'index' AND name = ?1", q(&db)),
                &[&iname],
            )?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten());
            if let Some(def) = &def {
                ddl.push_str(&format!("\n{};", def.trim_end_matches(';')));
            }
            let origin = r[2].clone().unwrap_or_default();
            d.indexes.push(IndexInfo {
                name: iname,
                columns,
                unique: r[1].as_deref() == Some("1"),
                primary: origin == "pk",
                method: Some(match origin.as_str() {
                    "pk" => "primary key".to_string(),
                    "u" => "unique constraint".to_string(),
                    _ if r[3].as_deref() == Some("1") => "partial".to_string(),
                    _ => "btree".to_string(),
                }),
                definition: def,
            });
        }
        d.indexes.reverse();
        let fks = query_strings(
            conn,
            &format!(
                "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete FROM {}.pragma_foreign_key_list(?1) ORDER BY id, seq",
                q(&db)
            ),
            &[&name],
        )?;
        let mut cur: Option<(String, ForeignKeyInfo)> = None;
        for r in fks {
            let g = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            let id = g(0);
            if cur.as_ref().map(|(i, _)| i != &id).unwrap_or(true) {
                if let Some((_, fk)) = cur.take() {
                    d.foreign_keys.push(fk);
                }
                cur = Some((
                    id.clone(),
                    ForeignKeyInfo {
                        name: format!("fk_{}_{}", name, id),
                        columns: Vec::new(),
                        ref_table: TableRef::new((db != "main").then_some(db.as_str()), g(1)),
                        ref_columns: Vec::new(),
                        on_update: Some(g(4)),
                        on_delete: Some(g(5)),
                    },
                ));
            }
            let fk = &mut cur.as_mut().unwrap().1;
            fk.columns.push(g(2));
            // `to` is NULL when the reference is to the parent's primary key.
            fk.ref_columns.push(r.get(3).cloned().flatten().unwrap_or_default());
        }
        if let Some((_, fk)) = cur {
            d.foreign_keys.push(fk);
        }
    }
    let trg = query_strings(
        conn,
        &format!(
            "SELECT name, sql FROM {}.sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 COLLATE NOCASE ORDER BY name",
            q(&db)
        ),
        &[&name],
    )?;
    for r in trg {
        let def = r[1].clone();
        if let Some(def) = &def {
            ddl.push_str(&format!("\n{};", def.trim_end_matches(';')));
        }
        d.triggers.push(TriggerInfo {
            name: r[0].clone().unwrap_or_default(),
            timing: def.as_deref().and_then(trigger_timing),
            definition: def,
        });
    }
    d.ddl = Some(ddl);
    Ok(d)
}

#[async_trait]
impl Driver for SqliteDriver {
    fn kind(&self) -> DbKind {
        DbKind::Sqlite
    }

    fn info(&self) -> ServerInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Sqlite,
            object_kinds: vec![ObjectKind::Table, ObjectKind::View, ObjectKind::Index, ObjectKind::Trigger],
            edit: !self.read_only,
            transactions: true,
            explain: Some("EXPLAIN QUERY PLAN "),
            sql_filter: true,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        self.meta(|c| {
            let dbs = query_strings(c, "SELECT name FROM pragma_database_list ORDER BY seq", &[])?;
            let mut schemas = Vec::new();
            for r in dbs {
                let name = r[0].clone().unwrap_or_default();
                let counts = query_strings(
                    c,
                    &format!("SELECT type, count(*) FROM {}.sqlite_schema WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\' GROUP BY type", q(&name)),
                    &[],
                )?;
                let get = |t: &str| counts.iter().find(|r| r[0].as_deref() == Some(t)).and_then(|r| r[1].as_deref()?.parse().ok()).unwrap_or(0u64);
                let total = get("table") + get("view") + get("index") + get("trigger");
                if name == "temp" && total == 0 {
                    continue;
                }
                schemas.push(SchemaSummary {
                    counts: vec![
                        (ObjectKind::Table, Some(get("table"))),
                        (ObjectKind::View, Some(get("view"))),
                        (ObjectKind::Index, Some(get("index"))),
                        (ObjectKind::Trigger, Some(get("trigger"))),
                    ],
                    system: false,
                    name,
                });
            }
            let flat = schemas.len() == 1;
            Ok(Catalog { schemas, default_schema: Some("main".into()), flat })
        })
        .await
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        let req = req.clone();
        self.meta(move |c| {
            let db = req.schema.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "main".into());
            let kind = req.kind.unwrap_or(ObjectKind::Table);
            let typ = match kind {
                ObjectKind::Table => "table",
                ObjectKind::View => "view",
                ObjectKind::Index => "index",
                ObjectKind::Trigger => "trigger",
                _ => return Ok(Vec::new()),
            };
            let filter = req.filter.as_deref().filter(|f| !f.is_empty()).map(|f| format!("%{f}%"));
            let mut sql = format!(
                "SELECT name, tbl_name, substr(sql, 1, 40) FROM {}.sqlite_schema WHERE type = '{typ}' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
                q(&db)
            );
            if filter.is_some() {
                sql.push_str(" AND name LIKE ?1");
            }
            sql.push_str(" ORDER BY name COLLATE NOCASE");
            if let Some(l) = req.limit {
                sql.push_str(&format!(" LIMIT {l}"));
            }
            let params: Vec<&str> = filter.as_deref().into_iter().collect();
            let rows = query_strings(c, &sql, &params)?;
            let schema = (db != "main").then_some(db.as_str());
            Ok(rows
                .into_iter()
                .map(|r| {
                    let mut o = ObjectSummary::new(kind, schema, r[0].clone().unwrap_or_default());
                    if matches!(kind, ObjectKind::Index | ObjectKind::Trigger) {
                        o.table = r[1].clone();
                    }
                    if kind == ObjectKind::Table && r[2].as_deref().is_some_and(|s| s.to_ascii_uppercase().starts_with("CREATE VIRTUAL")) {
                        o.detail = Some("virtual".into());
                    }
                    o
                })
                .collect())
        })
        .await
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        let t = table.clone();
        self.meta(move |c| details(c, &t)).await
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        let obj = obj.clone();
        if matches!(obj.kind, Some(ObjectKind::Table) | Some(ObjectKind::View)) {
            let t = TableRef::new(obj.schema.as_deref(), obj.name.clone());
            return Ok(self.meta(move |c| details(c, &t)).await?.ddl);
        }
        self.meta(move |c| {
            let db = obj.schema.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "main".into());
            let rows =
                query_strings(c, &format!("SELECT sql FROM {}.sqlite_schema WHERE name = ?1", q(&db)), &[&obj.name])?;
            Ok(rows
                .into_iter()
                .next()
                .and_then(|r| r.into_iter().next().flatten())
                .map(|s| format!("{};", s.trim_end_matches(';'))))
        })
        .await
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let token = ctx.cancel_token().clone();
        let interrupt = self.interrupt.clone();
        let watcher = tokio::spawn(async move {
            token.cancelled().await;
            interrupt.interrupt();
        });
        let sql = sql.to_string();
        let ctx = ctx.clone();
        let res = self.on_main(move |c| run_sql(c, &sql, &ctx)).await;
        watcher.abort();
        res
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.read_only {
            bail!("This connection is read only");
        }
        let changes = changes.to_vec();
        self.on_main(move |c| {
            let nested = !c.is_autocommit();
            c.execute_batch(if nested { "SAVEPOINT sag_apply" } else { "BEGIN" })?;
            let mut failure: Option<anyhow::Error> = None;
            for (i, ch) in changes.iter().enumerate() {
                let sql = Dialect::Sqlite.change_sql(ch);
                match c.execute(&sql, []) {
                    Ok(n) if n == 1 || matches!(ch, Change::Insert { .. }) => {}
                    Ok(n) => {
                        failure = Some(anyhow::anyhow!(
                            "Change {} of {} would affect {n} rows instead of one; nothing was applied.\n{sql}",
                            i + 1,
                            changes.len()
                        ));
                        break;
                    }
                    Err(e) => {
                        failure = Some(db_error(e, Some(&sql)).context(format!(
                            "Change {} of {} failed; nothing was applied.\n{sql}",
                            i + 1,
                            changes.len()
                        )));
                        break;
                    }
                }
            }
            match (failure, nested) {
                (None, false) => c.execute_batch("COMMIT").context("Commit failed")?,
                (None, true) => c.execute_batch("RELEASE sag_apply")?,
                (Some(f), false) => {
                    let _ = c.execute_batch("ROLLBACK");
                    return Err(f);
                }
                (Some(f), true) => {
                    let _ = c.execute_batch("ROLLBACK TO sag_apply; RELEASE sag_apply");
                    return Err(f);
                }
            }
            Ok(changes.len() as u64)
        })
        .await
    }

    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.interrupt.interrupt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        assert_eq!(first_word("  -- hi\n /* x */ insert into t"), "INSERT");
        assert_eq!(
            trigger_timing("CREATE TRIGGER t AFTER UPDATE OF a ON x BEGIN SELECT 1; END").as_deref(),
            Some("AFTER UPDATE OF a")
        );
    }
}
